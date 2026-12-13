//! USB transfer timeout estimation and bounded blocking I/O execution.
//!
//! `libefex` performs synchronous C FFI USB transfers whose underlying libusb
//! timeout is 60 seconds per bulk transfer (and unbounded on WinUSB). Running
//! FEL USB calls on a dedicated detached I/O thread with `tokio::time::timeout`
//! ensures a hung device (for example after a failed DDR initialization) fails
//! promptly without blocking Tokio worker threads or runtime shutdown.

use crate::utils::{FlashError, FlashResult};
use std::time::Duration;

/// Conservative lower-bound throughput used to estimate EFEX transfer time.
pub const ESTIMATED_TRANSFER_BYTES_PER_SECOND: u64 = 64 * 1024;
/// Minimum timeout floor for small transfers (accounts for USB open and protocol setup).
pub const MIN_TRANSFER_TIMEOUT: Duration = Duration::from_secs(3);
/// Default timeout for a FEL jump/execute command.
pub const FEL_EXEC_TIMEOUT: Duration = MIN_TRANSFER_TIMEOUT;
/// Minimum timeout floor for U-Boot bundle transfers.
pub const MIN_UBOOT_TRANSFER_TIMEOUT: Duration = Duration::from_secs(10);

/// Estimate a transfer timeout from a byte count and an operation-specific floor.
///
/// Partial transfer seconds are rounded up, and `minimum` preserves any longer
/// timeout floor selected by the caller.
pub fn transfer_timeout(byte_count: u64, minimum: Duration) -> Duration {
    if byte_count == 0 {
        return minimum.max(MIN_TRANSFER_TIMEOUT);
    }

    let estimated_secs = byte_count.div_ceil(ESTIMATED_TRANSFER_BYTES_PER_SECOND);

    minimum
        .max(MIN_TRANSFER_TIMEOUT)
        .max(Duration::from_secs(estimated_secs))
}

/// Estimate a transfer timeout directly from an in-memory buffer length.
pub fn transfer_timeout_for_len(byte_count: usize, minimum: Duration) -> Duration {
    transfer_timeout(u64::try_from(byte_count).unwrap_or(u64::MAX), minimum)
}

/// Run a synchronous USB I/O closure on a detached OS thread with a hard timeout.
///
/// Using a detached OS thread instead of `tokio::task::spawn_blocking` ensures
/// that if a C FFI USB transfer hangs indefinitely (such as WinUSB
/// `DeviceIoControl` when a device locks up during DDR init), the CLI process
/// can still return the timeout error and exit promptly instead of hanging in
/// Tokio runtime shutdown.
pub async fn run_blocking_with_timeout<T, F>(
    timeout: Duration,
    timeout_message: impl Into<String>,
    task: F,
) -> FlashResult<T>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, String> + Send + 'static,
{
    let timeout_message = timeout_message.into();
    let (tx, rx) = tokio::sync::oneshot::channel();

    std::thread::Builder::new()
        .name("efex-usb-io".to_string())
        .spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(task));
            let _ = tx.send(result);
        })
        .map_err(|error| {
            FlashError::UsbTransferError(format!("Failed to spawn USB I/O thread: {error}"))
        })?;

    match tokio::time::timeout(timeout, rx).await {
        Ok(Ok(Ok(Ok(value)))) => Ok(value),
        Ok(Ok(Ok(Err(error)))) => Err(FlashError::UsbTransferError(error)),
        Ok(Ok(Err(_panic))) => Err(FlashError::UsbTransferError(
            "USB I/O thread panicked".to_string(),
        )),
        Ok(Err(_closed)) => Err(FlashError::UsbTransferError(
            "USB I/O thread terminated unexpectedly".to_string(),
        )),
        Err(_elapsed) => Err(FlashError::Timeout(timeout_message)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_and_small_transfers_use_minimum_floor() {
        assert_eq!(transfer_timeout(0, Duration::ZERO), Duration::from_secs(3));
        assert_eq!(transfer_timeout(1, Duration::ZERO), Duration::from_secs(3));
        assert_eq!(
            transfer_timeout(ESTIMATED_TRANSFER_BYTES_PER_SECOND, Duration::ZERO),
            Duration::from_secs(3)
        );
    }

    #[test]
    fn estimate_rounds_up_partial_seconds_and_respects_caller_minimum() {
        assert_eq!(
            transfer_timeout(ESTIMATED_TRANSFER_BYTES_PER_SECOND * 3 + 1, Duration::ZERO),
            Duration::from_secs(4)
        );
        assert_eq!(
            transfer_timeout(1024, Duration::from_secs(10)),
            Duration::from_secs(10)
        );
        assert_eq!(
            transfer_timeout(10 * 1024 * 1024, Duration::from_secs(1)),
            Duration::from_secs(160)
        );
        assert!(transfer_timeout(u64::MAX, Duration::ZERO) >= MIN_TRANSFER_TIMEOUT);
        assert_eq!(
            transfer_timeout_for_len(1024 * 1024, Duration::ZERO),
            transfer_timeout(1024 * 1024, Duration::ZERO)
        );
    }

    #[tokio::test]
    async fn blocking_runner_handles_success_error_timeout_and_panic() {
        let value = run_blocking_with_timeout(Duration::from_secs(1), "unused", || Ok(42u32))
            .await
            .unwrap();
        assert_eq!(value, 42);

        let err = run_blocking_with_timeout::<(), _>(Duration::from_secs(1), "unused", || {
            Err("usb failed".to_string())
        })
        .await
        .unwrap_err();
        assert!(matches!(err, FlashError::UsbTransferError(msg) if msg == "usb failed"));

        let timeout_err =
            run_blocking_with_timeout::<(), _>(Duration::from_millis(20), "usb timed out", || {
                std::thread::sleep(Duration::from_millis(200));
                Ok(())
            })
            .await
            .unwrap_err();
        assert!(matches!(timeout_err, FlashError::Timeout(msg) if msg == "usb timed out"));

        let panic_err =
            run_blocking_with_timeout::<(), _>(Duration::from_secs(1), "unused", || {
                panic!("usb worker panic")
            })
            .await
            .unwrap_err();
        assert!(matches!(panic_err, FlashError::UsbTransferError(msg) if msg.contains("panicked")));
    }
}
