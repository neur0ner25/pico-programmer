//! Safe flashing session orchestrator.
//!
//! Enforces:
//! - explicit voltage selection (`1.8 V` first on detect; `3.3 V` only after confirmation);
//! - guaranteed `off` via RAII [`PowerGuard`] on success, error, cancellation, or panic;
//! - no `CDC 1` status polling during active SPI transfers (`ctrl_cdc_task` runs only
//!   between `serprog` commands in firmware);
//! - post-operation verification that `ACTIVE=OFF` and `ISOL=0` (PCB rev `V1.2`);
//! - explicit `-c <chip_name>` on `read`, `prog`, and `erase`.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::backend::{
    BackendBinary, BackendError, ChipInfo, ProbeResult, ProgressEvent, ProgressParser,
    build_erase_args, build_flash_size_args, build_probe_args, build_read_args, build_write_args,
    format_command_display, format_serprog_param, parse_flash_size, parse_probe_output,
    run_streaming,
};
use crate::control::{ControlClient, ControlError, CtrlStatus, Voltage};
use crate::discovery::DevicePorts;

/// Supported target SPI clocks for `pico_norspi_prog_ver2` (capped at target `16M`).
pub const ALLOWED_SPI_SPEEDS: &[&str] = &["1M", "2M", "4M", "8M", "10M", "16M"];
/// Conservative SPI clocks for initial `detect` probing.
pub const PROBE_SPI_SPEEDS: &[&str] = &["1M", "2M", "4M", "8M"];

pub fn is_valid_spi_speed(speed: &str) -> bool {
    let norm = speed.trim().to_ascii_uppercase();
    ALLOWED_SPI_SPEEDS.iter().any(|&s| s == norm)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedChip {
    pub info: ChipInfo,
    pub voltage: Voltage,
    pub device_serial: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpStats {
    pub duration: Duration,
    pub bytes: Option<u64>,
    pub actual_freq_hz: Option<u32>,
    pub post_status_isolated: Option<bool>,
    pub safe_off_warning: bool,
}

impl OpStats {
    pub fn bytes_per_sec(&self) -> Option<f64> {
        let b = self.bytes?;
        let secs = self.duration.as_secs_f64();
        (secs > 0.001).then(|| b as f64 / secs)
    }

    pub fn format_throughput(&self) -> Option<String> {
        let bps = self.bytes_per_sec()?;
        if bps >= 1024.0 * 1024.0 {
            Some(format!("{:.2} MB/s", bps / (1024.0 * 1024.0)))
        } else if bps >= 1024.0 {
            Some(format!("{:.0} kB/s", bps / 1024.0))
        } else {
            Some(format!("{:.0} B/s", bps))
        }
    }
}

pub fn format_freq_mhz(freq_hz: u32) -> String {
    format!("{:.2} MHz", freq_hz as f64 / 1_000_000.0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MockMode {
    /// Emulates a 1.8 V chip (`W25Q128FV` via `-p dummy`).
    V18,
    /// Emulates nothing on 1.8 V and a 3.3 V chip (`M25P10.RES` via `-p dummy`).
    V33,
    /// Emulates multiple matching definitions on 1.8 V (`MX25L6436` via `-p dummy`).
    Multi,
    /// Emulates no chip found on either rail.
    None,
}

impl MockMode {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "1v8" | "1.8v" | "1.8" => Some(Self::V18),
            "3v3" | "3.3v" | "3.3" => Some(Self::V33),
            "multi" => Some(Self::Multi),
            "none" | "empty" => Some(Self::None),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::V18 => "MOCK-1V8",
            Self::V33 => "MOCK-3V3",
            Self::Multi => "MOCK-MULTI",
            Self::None => "MOCK-EMPTY",
        }
    }

    pub fn dummy_param(self, voltage: Voltage, backing_image: Option<&Path>) -> String {
        let base = match (self, voltage) {
            (Self::V18, Voltage::V18) => "dummy:emulate=W25Q128FV".to_string(),
            (Self::V33, Voltage::V33) => "dummy:emulate=M25P10.RES".to_string(),
            (Self::Multi, Voltage::V18) => "dummy:emulate=MX25L6436".to_string(),
            _ => "dummy:bus=spi".to_string(),
        };
        if let Some(img) = backing_image
            && base.contains("emulate=")
        {
            format!("{base},image={}", img.display())
        } else {
            base
        }
    }
}

#[derive(Debug, Clone)]
pub enum ProgrammerTarget {
    Hardware(DevicePorts),
    Mock {
        mode: MockMode,
        backing_image: Option<PathBuf>,
    },
}

impl ProgrammerTarget {
    pub fn serial(&self) -> &str {
        match self {
            Self::Hardware(p) => &p.serial,
            Self::Mock { mode, .. } => mode.name(),
        }
    }

    pub fn is_hardware(&self) -> bool {
        matches!(self, Self::Hardware(_))
    }

    pub fn programmer_param(&self, voltage: Voltage, spi_speed: &str) -> String {
        match self {
            Self::Hardware(ports) => {
                format_serprog_param(&ports.data_port, spi_speed, cfg!(windows))
            }
            Self::Mock {
                mode,
                backing_image,
            } => mode.dummy_param(voltage, backing_image.as_deref()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DetectOutcome {
    Found {
        voltage: Voltage,
        chips: Vec<ChipInfo>,
    },
    Need3v3Confirm,
    NotFound,
    Cancelled,
}

#[derive(Debug, Error)]
pub enum SessionError {
    #[error("control port error: {0}")]
    Control(#[from] ControlError),
    #[error("backend error: {0}")]
    Backend(#[from] BackendError),
    #[error("invalid target voltage: {0:?}")]
    InvalidVoltage(Voltage),
    #[error("{backend} failed with exit code {code:?}")]
    CommandFailed {
        backend: String,
        code: Option<i32>,
    },
    #[error("programmer rejected SPI command (MODE=OFF / S_NAK — white LED flash)")]
    PowerRejected,
    #[error("probe error: {0}")]
    ProbeFailed(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("operation cancelled")]
    Cancelled,
}

/// Checks if backend output indicates the firmware rejected an SPI command with `S_NAK`
/// (typically because `MODE=OFF` after USB suspend/reset or an external `off` command).
pub fn looks_like_power_rejected(lines: &[String]) -> bool {
    lines.iter().any(|l| {
        let low = l.to_ascii_lowercase();
        low.contains("command failed") && low.contains("nak")
            || low.contains("received nak")
            || low.contains("s_cmd_s_pin_state")
            || low.contains("programmer rejected")
    })
}

/// RAII guard that guarantees `off` is sent to CDC 1 when leaving any powered scope.
pub struct PowerGuard<'a> {
    ctrl: &'a mut dyn ControlClient,
    active: bool,
}

impl<'a> PowerGuard<'a> {
    pub fn arm(ctrl: &'a mut dyn ControlClient, voltage: Voltage) -> Result<Self, SessionError> {
        if !matches!(voltage, Voltage::V18 | Voltage::V33) {
            return Err(SessionError::InvalidVoltage(voltage));
        }
        ctrl.set_mode(voltage)?;
        Ok(Self { ctrl, active: true })
    }

    pub fn disarm(mut self) -> Result<Option<CtrlStatus>, ControlError> {
        self.active = false;
        self.ctrl.off()?;
        Ok(self.ctrl.status().ok())
    }
}

impl Drop for PowerGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let _ = self.ctrl.off();
        }
    }
}

pub fn probe_at_voltage(
    backend: &BackendBinary,
    target: &ProgrammerTarget,
    ctrl: &mut dyn ControlClient,
    voltage: Voltage,
    probe_speed: &str,
    cancel: Arc<AtomicBool>,
    mut on_line: impl FnMut(&str),
) -> Result<ProbeResult, SessionError> {
    let param = target.programmer_param(voltage, probe_speed);
    let args = build_probe_args(&param);
    on_line(&format!("$ {}", format_command_display(&backend.path, &args)));

    let guard = PowerGuard::arm(ctrl, voltage)?;
    let out = run_streaming(&backend.path, &args, cancel, &mut on_line);
    let _post_status = guard.disarm();

    let out = out?;
    if out.cancelled {
        return Err(SessionError::Cancelled);
    }
    if looks_like_power_rejected(&out.lines) {
        return Err(SessionError::PowerRejected);
    }

    Ok(parse_probe_output(&out.lines.join("\n")))
}

/// First phase of `detect`: probes at 1.8 V only. Never escalates to 3.3 V without caller consent.
pub fn detect_step_1v8(
    backend: &BackendBinary,
    target: &ProgrammerTarget,
    ctrl: &mut dyn ControlClient,
    probe_speed: &str,
    cancel: Arc<AtomicBool>,
    on_line: impl FnMut(&str),
) -> Result<DetectOutcome, SessionError> {
    match probe_at_voltage(
        backend,
        target,
        ctrl,
        Voltage::V18,
        probe_speed,
        cancel,
        on_line,
    ) {
        Ok(ProbeResult::Single(chip)) => Ok(DetectOutcome::Found {
            voltage: Voltage::V18,
            chips: vec![chip],
        }),
        Ok(ProbeResult::Multiple(chips)) => Ok(DetectOutcome::Found {
            voltage: Voltage::V18,
            chips,
        }),
        Ok(ProbeResult::NotFound) => Ok(DetectOutcome::Need3v3Confirm),
        Ok(ProbeResult::Error(msg)) => Err(SessionError::ProbeFailed(msg)),
        Err(SessionError::Cancelled) => Ok(DetectOutcome::Cancelled),
        Err(e) => Err(e),
    }
}

/// Second phase of `detect`: called only after explicit user confirmation to probe at 3.3 V.
pub fn detect_step_3v3(
    backend: &BackendBinary,
    target: &ProgrammerTarget,
    ctrl: &mut dyn ControlClient,
    probe_speed: &str,
    cancel: Arc<AtomicBool>,
    on_line: impl FnMut(&str),
) -> Result<DetectOutcome, SessionError> {
    match probe_at_voltage(
        backend,
        target,
        ctrl,
        Voltage::V33,
        probe_speed,
        cancel,
        on_line,
    ) {
        Ok(ProbeResult::Single(chip)) => Ok(DetectOutcome::Found {
            voltage: Voltage::V33,
            chips: vec![chip],
        }),
        Ok(ProbeResult::Multiple(chips)) => Ok(DetectOutcome::Found {
            voltage: Voltage::V33,
            chips,
        }),
        Ok(ProbeResult::NotFound) => Ok(DetectOutcome::NotFound),
        Ok(ProbeResult::Error(msg)) => Err(SessionError::ProbeFailed(msg)),
        Err(SessionError::Cancelled) => Ok(DetectOutcome::Cancelled),
        Err(e) => Err(e),
    }
}

pub fn query_flash_size(
    backend: &BackendBinary,
    target: &ProgrammerTarget,
    ctrl: &mut dyn ControlClient,
    voltage: Voltage,
    chip_name: &str,
    probe_speed: &str,
    cancel: Arc<AtomicBool>,
    mut on_line: impl FnMut(&str),
) -> Result<Option<u64>, SessionError> {
    let param = target.programmer_param(voltage, probe_speed);
    let args = build_flash_size_args(&param, chip_name);
    on_line(&format!("$ {}", format_command_display(&backend.path, &args)));

    let guard = PowerGuard::arm(ctrl, voltage)?;
    let out = run_streaming(&backend.path, &args, cancel, &mut on_line);
    let _post_status = guard.disarm();

    let out = out?;
    if out.cancelled {
        return Err(SessionError::Cancelled);
    }
    if looks_like_power_rejected(&out.lines) {
        return Err(SessionError::PowerRejected);
    }
    Ok(parse_flash_size(&out.lines.join("\n")))
}

pub fn read_flash(
    backend: &BackendBinary,
    target: &ProgrammerTarget,
    ctrl: &mut dyn ControlClient,
    selected: &SelectedChip,
    output_path: &Path,
    spi_speed: &str,
    cancel: Arc<AtomicBool>,
    mut on_progress: impl FnMut(ProgressEvent),
    mut on_line: impl FnMut(&str),
) -> Result<OpStats, SessionError> {
    let param = target.programmer_param(selected.voltage, spi_speed);
    let args = build_read_args(&param, &selected.info.name, output_path);
    let mut stats = run_powered_operation(
        backend,
        ctrl,
        selected.voltage,
        target.is_hardware(),
        &args,
        cancel,
        &mut on_progress,
        &mut on_line,
    )?;
    stats.bytes = std::fs::metadata(output_path)
        .ok()
        .map(|m| m.len())
        .or(selected.info.size_bytes);
    Ok(stats)
}

pub fn prog_flash(
    backend: &BackendBinary,
    target: &ProgrammerTarget,
    ctrl: &mut dyn ControlClient,
    selected: &SelectedChip,
    input_path: &Path,
    verify: bool,
    spi_speed: &str,
    cancel: Arc<AtomicBool>,
    mut on_progress: impl FnMut(ProgressEvent),
    mut on_line: impl FnMut(&str),
) -> Result<OpStats, SessionError> {
    let param = target.programmer_param(selected.voltage, spi_speed);
    let args = build_write_args(&param, &selected.info.name, input_path, verify);
    let mut stats = run_powered_operation(
        backend,
        ctrl,
        selected.voltage,
        target.is_hardware(),
        &args,
        cancel,
        &mut on_progress,
        &mut on_line,
    )?;
    stats.bytes = std::fs::metadata(input_path)
        .ok()
        .map(|m| m.len())
        .or(selected.info.size_bytes);
    Ok(stats)
}

pub fn erase_flash(
    backend: &BackendBinary,
    target: &ProgrammerTarget,
    ctrl: &mut dyn ControlClient,
    selected: &SelectedChip,
    spi_speed: &str,
    cancel: Arc<AtomicBool>,
    mut on_progress: impl FnMut(ProgressEvent),
    mut on_line: impl FnMut(&str),
) -> Result<OpStats, SessionError> {
    let param = target.programmer_param(selected.voltage, spi_speed);
    let args = build_erase_args(&param, &selected.info.name);
    let mut stats = run_powered_operation(
        backend,
        ctrl,
        selected.voltage,
        target.is_hardware(),
        &args,
        cancel,
        &mut on_progress,
        &mut on_line,
    )?;
    stats.bytes = selected.info.size_bytes;
    Ok(stats)
}

#[allow(clippy::too_many_arguments)]
fn run_powered_operation(
    backend: &BackendBinary,
    ctrl: &mut dyn ControlClient,
    voltage: Voltage,
    check_hw_status: bool,
    args: &[String],
    cancel: Arc<AtomicBool>,
    on_progress: &mut impl FnMut(ProgressEvent),
    on_line: &mut impl FnMut(&str),
) -> Result<OpStats, SessionError> {
    on_line(&format!("$ {}", format_command_display(&backend.path, args)));

    let started = Instant::now();
    let mut parser = ProgressParser::new();
    let guard = PowerGuard::arm(ctrl, voltage)?;
    let out = run_streaming(&backend.path, args, cancel, |line| {
        for ev in parser.feed_line(line) {
            on_progress(ev);
        }
        on_line(line);
    });
    let duration = started.elapsed();
    let post_status = guard.disarm().ok().flatten();

    let (actual_freq_hz, post_status_isolated, safe_off_warning) = match post_status {
        Some(st) => {
            let warn = check_hw_status && !st.is_safe_idle();
            if warn {
                on_line(&format!(
                    "WARN: device post-off status is ACTIVE={:?} ISOL={:?}",
                    st.active, st.isolated
                ));
            }
            (
                (check_hw_status && st.freq_hz > 0).then_some(st.freq_hz),
                st.isolated,
                warn,
            )
        }
        None => (None, None, false),
    };

    let out = out?;
    if out.cancelled {
        return Err(SessionError::Cancelled);
    }
    if looks_like_power_rejected(&out.lines) {
        return Err(SessionError::PowerRejected);
    }
    if !out.success {
        return Err(SessionError::CommandFailed {
            backend: backend.kind.display_name().to_string(),
            code: out.exit_code,
        });
    }

    Ok(OpStats {
        duration,
        bytes: None,
        actual_freq_hz,
        post_status_isolated,
        safe_off_warning,
    })
}

pub fn format_size(bytes: Option<u64>) -> String {
    match bytes {
        None => "?".to_string(),
        Some(b) if b >= 1024 * 1024 && b % (1024 * 1024) == 0 => {
            format!("{} MB", b / (1024 * 1024))
        }
        Some(b) if b >= 1024 && b % 1024 == 0 => format!("{} kB", b / 1024),
        Some(b) => format!("{b} B"),
    }
}

pub fn sha256_file(path: &Path) -> Result<String, std::io::Error> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok(hex)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::find_backend;
    use crate::config::{BackendKind, Config};
    use crate::control::MockControlClient;

    #[test]
    fn validates_allowed_spi_speeds() {
        assert!(is_valid_spi_speed("1M"));
        assert!(is_valid_spi_speed("10m"));
        assert!(is_valid_spi_speed("16M"));
        assert!(!is_valid_spi_speed("24M"));
        assert!(!is_valid_spi_speed("0"));
    }

    #[test]
    fn formats_op_stats_and_freq() {
        let st = OpStats {
            duration: Duration::from_secs(2),
            bytes: Some(1024 * 1024),
            actual_freq_hz: Some(15_625_000),
            post_status_isolated: Some(false),
            safe_off_warning: false,
        };
        assert_eq!(st.format_throughput().as_deref(), Some("512 kB/s"));
        assert_eq!(format_freq_mhz(15_625_000), "15.62 MHz");
    }

    #[test]
    fn detects_power_rejected_nak_lines() {
        assert!(looks_like_power_rejected(&[
            "Error: received NAK for command".to_string()
        ]));
        assert!(looks_like_power_rejected(&[
            "S_CMD_S_PIN_STATE failed".to_string()
        ]));
        assert!(!looks_like_power_rejected(&[
            "No EEPROM/flash device found.".to_string()
        ]));
    }

    #[test]
    fn detect_1v8_hit_never_touches_3v3_and_powers_off() {
        let cfg = Config::default();
        let Some(bin) = find_backend(BackendKind::Flashprog, &cfg) else {
            return;
        };
        let target = ProgrammerTarget::Mock {
            mode: MockMode::V18,
            backing_image: None,
        };
        let mut ctrl = MockControlClient::default();
        let outcome = detect_step_1v8(
            &bin,
            &target,
            &mut ctrl,
            "4M",
            Arc::new(AtomicBool::new(false)),
            |_| {},
        )
        .expect("detect 1v8");

        match outcome {
            DetectOutcome::Found { voltage, chips } => {
                assert_eq!(voltage, Voltage::V18);
                assert_eq!(chips[0].name, "W25Q128.V");
            }
            other => panic!("expected Found(V18), got {other:?}"),
        }

        let snap = ctrl.snapshot();
        assert_eq!(snap.history, vec![Voltage::V18, Voltage::Off]);
        assert_eq!(snap.current_mode, Voltage::Off);
        assert!(!snap.isolated);
    }

    #[test]
    fn detect_1v8_miss_requires_explicit_3v3_step_and_always_powers_off() {
        let cfg = Config::default();
        let Some(bin) = find_backend(BackendKind::Flashprog, &cfg) else {
            return;
        };
        let target = ProgrammerTarget::Mock {
            mode: MockMode::V33,
            backing_image: None,
        };
        let mut ctrl = MockControlClient::default();

        let step1 = detect_step_1v8(
            &bin,
            &target,
            &mut ctrl,
            "4M",
            Arc::new(AtomicBool::new(false)),
            |_| {},
        )
        .expect("detect 1v8");
        assert_eq!(step1, DetectOutcome::Need3v3Confirm);
        assert_eq!(ctrl.snapshot().current_mode, Voltage::Off);

        let step2 = detect_step_3v3(
            &bin,
            &target,
            &mut ctrl,
            "4M",
            Arc::new(AtomicBool::new(false)),
            |_| {},
        )
        .expect("detect 3v3");
        match step2 {
            DetectOutcome::Found { voltage, chips } => {
                assert_eq!(voltage, Voltage::V33);
                assert_eq!(chips[0].name, "M25P10");
            }
            other => panic!("expected Found(V33), got {other:?}"),
        }
        assert_eq!(
            ctrl.snapshot().history,
            vec![Voltage::V18, Voltage::Off, Voltage::V33, Voltage::Off]
        );
    }

    #[test]
    fn detect_none_returns_not_found_and_powers_off() {
        let cfg = Config::default();
        let Some(bin) = find_backend(BackendKind::Flashprog, &cfg) else {
            return;
        };
        let target = ProgrammerTarget::Mock {
            mode: MockMode::None,
            backing_image: None,
        };
        let mut ctrl = MockControlClient::default();
        assert_eq!(
            detect_step_1v8(
                &bin,
                &target,
                &mut ctrl,
                "4M",
                Arc::new(AtomicBool::new(false)),
                |_| {}
            )
            .unwrap(),
            DetectOutcome::Need3v3Confirm
        );
        assert_eq!(
            detect_step_3v3(
                &bin,
                &target,
                &mut ctrl,
                "4M",
                Arc::new(AtomicBool::new(false)),
                |_| {}
            )
            .unwrap(),
            DetectOutcome::NotFound
        );
        assert_eq!(ctrl.snapshot().current_mode, Voltage::Off);
    }
}
