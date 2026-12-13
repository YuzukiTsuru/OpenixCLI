//! DRAM initialization handler
//!
//! Handles DRAM initialization for Allwinner devices in FEL mode

use crate::config::boot_header::Boot0Header;
use crate::config::sys_config::DramParamInfo;
use crate::flash::protocol::FelOps;
use crate::flash::timeout::{transfer_timeout_for_len, FEL_EXEC_TIMEOUT, MIN_TRANSFER_TIMEOUT};
use crate::utils::{FlashError, FlashResult, Logger};
use std::time::Duration;
use tokio::time::Instant;

/// Interval between DRAM initialization checks
const DRAM_INIT_CHECK_INTERVAL: Duration = Duration::from_secs(1);
/// Maximum wall-clock time to wait for DRAM initialization
const DRAM_INIT_TIMEOUT: Duration = Duration::from_secs(60);

fn dram_init_check_interval() -> Duration {
    if cfg!(test) {
        Duration::ZERO
    } else {
        DRAM_INIT_CHECK_INTERVAL
    }
}

fn format_timeout(timeout: Duration) -> String {
    if timeout >= Duration::from_secs(1) {
        format!("{}s", timeout.as_secs())
    } else {
        format!("{}ms", timeout.as_millis())
    }
}

fn dram_init_timeout_error(timeout: Duration) -> FlashError {
    FlashError::Timeout(format!(
        "Timed out while waiting for DRAM initialization ({})",
        format_timeout(timeout)
    ))
}

/// DRAM initialization handler
pub struct DramInit<'a> {
    logger: &'a Logger,
}

impl<'a> DramInit<'a> {
    /// Create a new DRAM initialization handler
    pub fn new(logger: &'a Logger) -> Self {
        Self { logger }
    }

    /// Execute DRAM initialization
    ///
    /// Downloads FES (Flash Eraser Script) to device and initializes DRAM
    pub async fn execute<C: FelOps>(&self, ctx: &mut C, fes_data: &[u8]) -> FlashResult<()> {
        self.logger.info("Initializing DRAM...");

        let fes_head = Boot0Header::parse(fes_data)
            .map_err(|e| FlashError::InvalidFirmwareFormat(e.to_string()))?;

        let run_addr = fes_head.run_addr;
        let ret_addr = fes_head.ret_addr;

        self.logger.debug(&format!(
            "FES magic: {}, run_addr: 0x{:x}, ret_addr: 0x{:x}",
            fes_head.magic_str(),
            run_addr,
            ret_addr
        ));

        let dram_param = DramParamInfo::create_empty();
        let dram_buffer = dram_param.serialize();
        let clear_timeout = transfer_timeout_for_len(dram_buffer.len(), MIN_TRANSFER_TIMEOUT);

        self.logger.debug(&format!(
            "Clearing DRAM param area at 0x{:x} (timeout: {}s)",
            ret_addr,
            clear_timeout.as_secs()
        ));
        ctx.fel_write_with_timeout(ret_addr, &dram_buffer, clear_timeout)
            .await?;

        let fes_timeout = transfer_timeout_for_len(fes_data.len(), MIN_TRANSFER_TIMEOUT);
        self.logger.debug(&format!(
            "Downloading {} bytes FES to device (timeout: {}s)...",
            fes_data.len(),
            fes_timeout.as_secs()
        ));

        ctx.fel_write_with_timeout(run_addr, fes_data, fes_timeout)
            .await?;

        self.logger.debug(&format!(
            "Executing FES at 0x{:x} (timeout: {}s)",
            run_addr,
            FEL_EXEC_TIMEOUT.as_secs()
        ));
        ctx.fel_exec_with_timeout(run_addr, FEL_EXEC_TIMEOUT)
            .await?;

        self.wait_for_dram_init(ctx, ret_addr, dram_init_check_interval(), DRAM_INIT_TIMEOUT)
            .await?;

        self.logger.info("DRAM initialized successfully");
        Ok(())
    }

    /// Wait for DRAM initialization to complete within a wall-clock deadline.
    ///
    /// Each FEL memory read is bounded by the remaining time before `deadline`
    /// so a hung DDR init payload cannot stall USB communication indefinitely.
    async fn wait_for_dram_init<C: FelOps>(
        &self,
        ctx: &mut C,
        ret_addr: u32,
        interval: Duration,
        timeout: Duration,
    ) -> FlashResult<()> {
        self.logger.info(&format!(
            "Waiting up to {} for DRAM initialization...",
            format_timeout(timeout)
        ));
        let start = Instant::now();
        let deadline = start + timeout;
        let mut attempt = 0usize;

        loop {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Err(dram_init_timeout_error(timeout));
            };
            if remaining.is_zero() {
                return Err(dram_init_timeout_error(timeout));
            }

            if !interval.is_zero() {
                tokio::time::sleep(interval.min(remaining)).await;
            }

            let Some(read_timeout) = deadline.checked_duration_since(Instant::now()) else {
                return Err(dram_init_timeout_error(timeout));
            };
            if read_timeout.is_zero() {
                return Err(dram_init_timeout_error(timeout));
            }

            attempt += 1;
            match ctx
                .fel_read_with_timeout(ret_addr, std::mem::size_of::<DramParamInfo>(), read_timeout)
                .await
            {
                Ok(dram_result) => {
                    let dram_info = DramParamInfo::parse(&dram_result)
                        .map_err(|e| FlashError::InvalidFirmwareFormat(e.to_string()))?;

                    let dram_init_flag = dram_info.dram_init_flag;
                    let dram_update_flag = dram_info.dram_update_flag;

                    self.logger.debug(&format!(
                        "DRAM init check #{}: init_flag={}, update_flag={}",
                        attempt, dram_init_flag, dram_update_flag
                    ));

                    match dram_init_flag {
                        0 => {}
                        1 => return Err(FlashError::DramInitFailed),
                        _ => {
                            self.logger.debug(&format!(
                                "DRAM init completed after {} attempts, {:?}",
                                attempt,
                                start.elapsed()
                            ));
                            return Ok(());
                        }
                    }
                }
                Err(FlashError::Timeout(msg)) => {
                    self.logger
                        .debug(&format!("DRAM init check #{} timed out: {}", attempt, msg));
                }
                Err(e) => {
                    self.logger
                        .debug(&format!("DRAM init check #{} failed: {}", attempt, e));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flash::protocol::tests::MockProtocol;

    fn fes_image(run_addr: u32, ret_addr: u32) -> Vec<u8> {
        let mut data = vec![0u8; std::mem::size_of::<Boot0Header>()];
        let header = Boot0Header::parse_mut(&mut data).unwrap();
        header.magic = *b"eGON.BT0";
        header.run_addr = run_addr;
        header.ret_addr = ret_addr;
        data
    }

    fn dram_response(flag: u32) -> Vec<u8> {
        let mut info = DramParamInfo::create_empty();
        info.dram_init_flag = flag;
        info.serialize()
    }

    #[tokio::test]
    async fn execute_writes_parameters_fes_and_executes_then_waits() {
        let logger = Logger::for_events(false, crate::flash::FlashEventSink::none());
        let handler = DramInit::new(&logger);
        let mut ctx = MockProtocol::default();
        ctx.fel_reads.borrow_mut().push_back(Ok(dram_response(2)));

        handler
            .execute(&mut ctx, &fes_image(0x1000, 0x2000))
            .await
            .unwrap();

        let writes = ctx.fel_writes.borrow();
        assert_eq!(writes.len(), 2);
        assert_eq!(writes[0].addr, 0x2000);
        assert_eq!(writes[1].addr, 0x1000);
        assert_eq!(&*ctx.fel_execs.borrow(), &[0x1000]);
        assert_eq!(
            &*ctx.fel_write_timeouts.borrow(),
            &[MIN_TRANSFER_TIMEOUT, MIN_TRANSFER_TIMEOUT]
        );
        assert_eq!(&*ctx.fel_exec_timeouts.borrow(), &[FEL_EXEC_TIMEOUT]);
        assert_eq!(ctx.fel_read_timeouts.borrow().len(), 1);
        assert!(ctx.fel_read_timeouts.borrow()[0] <= DRAM_INIT_TIMEOUT);
    }

    #[tokio::test]
    async fn execute_rejects_short_fes_and_propagates_transport_errors() {
        let logger = Logger::for_events(false, crate::flash::FlashEventSink::none());
        let handler = DramInit::new(&logger);
        let mut ctx = MockProtocol::default();
        assert!(matches!(
            handler.execute(&mut ctx, &[]).await,
            Err(FlashError::InvalidFirmwareFormat(_))
        ));

        *ctx.fail_fel_write.borrow_mut() = Some("write failed".to_string());
        assert!(matches!(
            handler.execute(&mut ctx, &fes_image(1, 2)).await,
            Err(FlashError::UsbTransferError(_))
        ));

        let mut ctx = MockProtocol::default();
        *ctx.fail_fel_exec.borrow_mut() = Some("exec failed".to_string());
        assert!(matches!(
            handler.execute(&mut ctx, &fes_image(1, 2)).await,
            Err(FlashError::UsbTransferError(_))
        ));
    }

    #[tokio::test]
    async fn wait_handles_read_errors_failure_success_and_timeout() {
        let logger = Logger::for_events(false, crate::flash::FlashEventSink::none());
        let handler = DramInit::new(&logger);

        let mut ctx = MockProtocol::default();
        ctx.fel_reads
            .borrow_mut()
            .extend([Err("temporary".to_string()), Ok(dram_response(2))]);
        handler
            .wait_for_dram_init(&mut ctx, 0, Duration::ZERO, Duration::from_secs(1))
            .await
            .unwrap();

        let mut failed = MockProtocol::default();
        failed
            .fel_reads
            .borrow_mut()
            .push_back(Ok(dram_response(1)));
        assert!(matches!(
            handler
                .wait_for_dram_init(&mut failed, 0, Duration::ZERO, Duration::from_secs(1))
                .await,
            Err(FlashError::DramInitFailed)
        ));

        let mut timeout = MockProtocol::default();
        assert!(matches!(
            handler
                .wait_for_dram_init(
                    &mut timeout,
                    0,
                    Duration::from_millis(5),
                    Duration::from_millis(25)
                )
                .await,
            Err(FlashError::Timeout(_))
        ));
    }

    #[tokio::test]
    async fn wait_times_out_promptly_when_usb_read_hangs() {
        let logger = Logger::for_events(false, crate::flash::FlashEventSink::none());
        let handler = DramInit::new(&logger);

        let mut hung = MockProtocol::default();
        hung.fel_read_delay.set(Some(Duration::from_secs(5)));

        let started = std::time::Instant::now();
        let err = handler
            .wait_for_dram_init(
                &mut hung,
                0x2000,
                Duration::from_millis(5),
                Duration::from_millis(40),
            )
            .await
            .unwrap_err();

        assert!(matches!(err, FlashError::Timeout(msg) if msg.contains("DRAM initialization")));
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "hung USB read should be interrupted at deadline, elapsed={:?}",
            started.elapsed()
        );
        let timeouts = hung.fel_read_timeouts.borrow();
        assert_eq!(timeouts.len(), 1);
        assert!(timeouts[0] <= Duration::from_millis(40));
    }

    #[tokio::test]
    async fn wait_shrinks_read_timeout_to_remaining_deadline_after_retries() {
        let logger = Logger::for_events(false, crate::flash::FlashEventSink::none());
        let handler = DramInit::new(&logger);

        let mut ctx = MockProtocol::default();
        ctx.fel_reads.borrow_mut().extend([
            Err("busy".to_string()),
            Ok(dram_response(0)),
            Ok(dram_response(2)),
        ]);

        handler
            .wait_for_dram_init(
                &mut ctx,
                0x2000,
                Duration::from_millis(10),
                Duration::from_millis(200),
            )
            .await
            .unwrap();

        let timeouts = ctx.fel_read_timeouts.borrow();
        assert_eq!(timeouts.len(), 3);
        assert!(timeouts[0] <= Duration::from_millis(200));
        assert!(timeouts[1] < timeouts[0]);
        assert!(timeouts[2] < timeouts[1]);
    }

    #[test]
    fn timeout_formatting_handles_subsecond_and_second_durations() {
        assert_eq!(format_timeout(Duration::from_millis(40)), "40ms");
        assert_eq!(format_timeout(Duration::from_secs(60)), "60s");
    }
}
