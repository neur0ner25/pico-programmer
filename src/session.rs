//! Safe flashing session orchestrator.
//!
//! Enforces:
//! - explicit voltage selection (`1.8 V` first on detect; `3.3 V` only after confirmation);
//! - guaranteed `off` via RAII [`PowerGuard`] on success, error, cancellation, or panic;
//! - no `CDC 1` status polling during active SPI transfers (`ctrl_cdc_task` runs only
//!   between `serprog` commands in firmware);
//! - post-operation verification that `ACTIVE=OFF` and `ISOL=0` (PCB rev `V1.2`);
//! - explicit `-c <chip_name>` on `read`, `prog`, `verify`, `batch`, and `erase`;
//! - seamless flashing/verifying of files smaller than the flash chip via a temporary
//!   `0xFF`-padded image and layout region (`-l`, `-i partial`, `-N`).

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::backend::{
    BackendBinary, BackendError, ChipInfo, ProbeResult, ProgressEvent, ProgressParser, Stage,
    build_erase_args, build_flash_size_args, build_probe_args, build_read_args,
    build_verify_args_with_layout, build_write_args_with_layout, format_command_display,
    format_serprog_param, is_power_rejected_line, parse_flash_size, parse_probe_output,
    run_streaming, run_streaming_bounded,
};
use crate::control::{ControlClient, ControlError, CtrlStatus, Voltage};
use crate::discovery::DevicePorts;

/// Supported target SPI clocks for `pico_norspi_prog_ver2` (capped at target `16M`).
pub const ALLOWED_SPI_SPEEDS: &[&str] = &["1M", "2M", "4M", "8M", "10M", "16M"];
/// Conservative SPI clocks for initial `detect` probing.
pub const PROBE_SPI_SPEEDS: &[&str] = &["1M", "2M", "4M", "8M"];

const PARTIAL_REGION_NAME: &str = "partial";
const WRITE_GRANULARITY_BYTES: u64 = 256;
const MAX_OP_OUTPUT_LINES: usize = 256;
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChecksums {
    pub file_size: u64,
    /// Dediprog default checksum: 32-bit unsigned wrapping byte sum (`ByteACC`).
    pub dediprog_byte_acc: u32,
    /// Dediprog alternative checksum: 2's complement of `ByteACC` (`~sum + 1`).
    pub dediprog_twos_comp: u32,
    /// Full-chip `ByteACC` assuming remaining `chip_size - file_size` bytes are `0xFF`.
    pub padded_chip_size: Option<u64>,
    pub padded_byte_acc: Option<u32>,
    pub padded_twos_comp: Option<u32>,
    /// Lowercase hex SHA-256 of the file contents.
    pub sha256: String,
}

impl FileChecksums {
    pub fn format_hex32(val: u32) -> String {
        format!("0x{val:08X}")
    }

    /// Recomputes full-chip `0xFF`-padded Dediprog checksums in O(1) without re-reading disk.
    pub fn with_chip_size(&self, chip_size: Option<u64>) -> Self {
        let (padded_chip_size, padded_byte_acc, padded_twos_comp) = match chip_size {
            Some(cs) if self.file_size < cs => {
                let remaining = cs - self.file_size;
                let ff_sum = remaining.wrapping_mul(0xFF) as u32;
                let padded_acc = self.dediprog_byte_acc.wrapping_add(ff_sum);
                (Some(cs), Some(padded_acc), Some(padded_acc.wrapping_neg()))
            }
            _ => (None, None, None),
        };
        Self {
            file_size: self.file_size,
            dediprog_byte_acc: self.dediprog_byte_acc,
            dediprog_twos_comp: self.dediprog_twos_comp,
            padded_chip_size,
            padded_byte_acc,
            padded_twos_comp,
            sha256: self.sha256.clone(),
        }
    }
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

/// Progress update emitted by `batch_flash` (`step`: 1..=3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatchProgress {
    pub step: u8,
    pub total_steps: u8,
    pub event: ProgressEvent,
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
            let img_str = img.to_string_lossy();
            // flashprog/flashrom split `-p` arguments on ',', so omit `image=` if path contains ','.
            if !img_str.contains(',') {
                return format!("{base},image={img_str}");
            }
        }
        base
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
    #[error("selected file is empty (0 bytes)")]
    EmptyFile,
    #[error("file ({file_size} B) is larger than flash chip ({chip_size} B)")]
    FileTooLarge { file_size: u64, chip_size: u64 },
    #[error("{backend} failed with exit code {code:?}")]
    CommandFailed {
        backend: String,
        code: Option<i32>,
    },
    #[error("verification failed: contents differ from file")]
    VerifyMismatch {
        backend: String,
        detail: Option<String>,
    },
    #[error("safe power-off could not be confirmed: {0}")]
    SafeOffFailed(String),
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
    lines.iter().any(|l| is_power_rejected_line(l))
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
        if let Err(_first_err) = self.ctrl.off() {
            std::thread::sleep(Duration::from_millis(100));
            self.ctrl.off()?;
        }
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

/// Temporary `0xFF`-padded image and layout files cleaned up automatically on `Drop`.
pub struct TempPartialFiles {
    dir: PathBuf,
    pub padded_image: PathBuf,
    pub write_layout: PathBuf,
    pub verify_layout: PathBuf,
}

impl Drop for TempPartialFiles {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

pub enum PreparedImage {
    Full {
        path: PathBuf,
        file_size: u64,
    },
    Partial {
        file_size: u64,
        chip_size: u64,
        /// End byte count (`align_up(file_size, 256).min(chip_size)`) used for `-w` layout.
        write_len_aligned: u64,
        temp: TempPartialFiles,
    },
}

impl PreparedImage {
    pub fn file_size(&self) -> u64 {
        match self {
            Self::Full { file_size, .. } | Self::Partial { file_size, .. } => *file_size,
        }
    }

    pub fn image_path(&self) -> &Path {
        match self {
            Self::Full { path, .. } => path,
            Self::Partial { temp, .. } => &temp.padded_image,
        }
    }

    pub fn write_layout(&self) -> Option<(&Path, &str)> {
        match self {
            Self::Full { .. } => None,
            Self::Partial { temp, .. } => Some((&temp.write_layout, PARTIAL_REGION_NAME)),
        }
    }

    pub fn verify_layout(&self) -> Option<(&Path, &str)> {
        match self {
            Self::Full { .. } => None,
            Self::Partial { temp, .. } => Some((&temp.verify_layout, PARTIAL_REGION_NAME)),
        }
    }

    pub fn is_partial(&self) -> bool {
        matches!(self, Self::Partial { .. })
    }
}

fn align_up(value: u64, gran: u64) -> u64 {
    let rem = value % gran;
    if rem == 0 {
        value
    } else {
        value.saturating_add(gran - rem)
    }
}

/// Validates `input_path` against `chip_size` and prepares a temporary padded copy
/// plus `write_layout` (256 B-aligned for `flashprog`) and exact `verify_layout` when smaller.
///
/// When `pad_tail_with_ff` is `true` (used by `batch_flash`, which runs `-w` without `-l`),
/// the entire tail `file_size..chip_size` is filled with real `0xFF` bytes.
/// When `false` (used by partial `prog_flash` and `verify_flash` with `-l -i partial -N`),
/// only the aligned gap `file_size..write_len_aligned` (<= 255 B) is written as `0xFF` and
/// the rest of the file is extended instantaneously with `set_len(chip_size)`.
pub fn prepare_image_for_chip(
    input_path: &Path,
    chip_size: Option<u64>,
    pad_tail_with_ff: bool,
) -> Result<PreparedImage, SessionError> {
    let file_size = fs::metadata(input_path)?.len();
    if file_size == 0 {
        return Err(SessionError::EmptyFile);
    }

    let Some(chip_size) = chip_size else {
        return Ok(PreparedImage::Full {
            path: input_path.to_path_buf(),
            file_size,
        });
    };

    if file_size > chip_size {
        return Err(SessionError::FileTooLarge {
            file_size,
            chip_size,
        });
    }

    if file_size == chip_size {
        return Ok(PreparedImage::Full {
            path: input_path.to_path_buf(),
            file_size,
        });
    }

    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "pico-programmer-partial-{}-{seq}",
        std::process::id()
    ));
    fs::create_dir_all(&dir)?;

    let padded_image = dir.join("padded.bin");
    let write_layout = dir.join("write.layout");
    let verify_layout = dir.join("verify.layout");
    let write_len_aligned = align_up(file_size, WRITE_GRANULARITY_BYTES).min(chip_size);

    // Stream input file and pad either the full tail (Batch) or only the <=255 B alignment gap.
    let mut src = File::open(input_path)?;
    let mut dst = File::create(&padded_image)?;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = src.read(&mut buf)?;
        if n == 0 {
            break;
        }
        dst.write_all(&buf[..n])?;
    }

    let ff_target = if pad_tail_with_ff {
        chip_size
    } else {
        write_len_aligned
    };
    let ff_buf = vec![0xFFu8; 64 * 1024];
    let mut remaining = ff_target.saturating_sub(file_size);
    while remaining > 0 {
        let step = remaining.min(ff_buf.len() as u64) as usize;
        dst.write_all(&ff_buf[..step])?;
        remaining -= step as u64;
    }
    dst.flush()?;
    if !pad_tail_with_ff && ff_target < chip_size {
        dst.set_len(chip_size)?;
    }

    fs::write(
        &write_layout,
        format!("00000000:{:08x} {PARTIAL_REGION_NAME}\n", write_len_aligned - 1),
    )?;
    fs::write(
        &verify_layout,
        format!("00000000:{:08x} {PARTIAL_REGION_NAME}\n", file_size - 1),
    )?;

    Ok(PreparedImage::Partial {
        file_size,
        chip_size,
        write_len_aligned,
        temp: TempPartialFiles {
            dir,
            padded_image,
            write_layout,
            verify_layout,
        },
    })
}

fn check_disarm_result(
    disarm: Result<Option<CtrlStatus>, ControlError>,
    check_hw_status: bool,
    on_line: &mut impl FnMut(&str),
) -> (Option<u32>, Option<bool>, bool, Option<String>) {
    match disarm {
        Ok(Some(st)) => {
            let warn = check_hw_status && !st.is_safe_idle();
            let msg = warn.then(|| {
                let m = format!(
                    "WARN: device post-off status is ACTIVE={:?} ISOL={:?}",
                    st.active, st.isolated
                );
                on_line(&m);
                m
            });
            (
                (check_hw_status && st.freq_hz > 0).then_some(st.freq_hz),
                st.isolated,
                warn,
                msg,
            )
        }
        Ok(None) => {
            if check_hw_status {
                let m = "WARN: could not read post-off status from device".to_string();
                on_line(&m);
                (None, None, true, Some(m))
            } else {
                (None, None, false, None)
            }
        }
        Err(e) => {
            let m = format!("WARN: failed to send OFF command: {e}");
            on_line(&m);
            (None, None, true, Some(m))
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
    let (_, _, safe_off_warn, safe_off_msg) =
        check_disarm_result(guard.disarm(), target.is_hardware(), &mut on_line);

    let out = out?;
    if safe_off_warn {
        return Err(SessionError::SafeOffFailed(
            safe_off_msg.unwrap_or_default(),
        ));
    }
    if out.cancelled {
        return Err(SessionError::Cancelled);
    }
    if out.power_rejected {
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
    let (_, _, safe_off_warn, safe_off_msg) =
        check_disarm_result(guard.disarm(), target.is_hardware(), &mut on_line);

    let out = out?;
    if safe_off_warn {
        return Err(SessionError::SafeOffFailed(
            safe_off_msg.unwrap_or_default(),
        ));
    }
    if out.cancelled {
        return Err(SessionError::Cancelled);
    }
    if out.power_rejected {
        return Err(SessionError::PowerRejected);
    }
    Ok(parse_flash_size(&out.lines.join("\n")))
}

#[allow(clippy::too_many_arguments)]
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
    let mut stats = run_powered_steps(
        backend,
        ctrl,
        selected.voltage,
        target.is_hardware(),
        &[(Stage::Reading, args)],
        cancel,
        |_step, ev| on_progress(ev),
        &mut on_line,
    )?;
    stats.bytes = fs::metadata(output_path)
        .ok()
        .map(|m| m.len())
        .or(selected.info.size_bytes);
    Ok(stats)
}

#[allow(clippy::too_many_arguments)]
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
    let prepared = prepare_image_for_chip(input_path, selected.info.size_bytes, false)?;
    let param = target.programmer_param(selected.voltage, spi_speed);

    if let PreparedImage::Partial {
        file_size,
        chip_size,
        write_len_aligned,
        ..
    } = &prepared
    {
        if *write_len_aligned != *file_size {
            on_line(&format!(
                "Partial write: {file_size} / {chip_size} B (region aligned to {write_len_aligned} B, 0xFF-padded gap)"
            ));
        } else {
            on_line(&format!(
                "Partial write: {file_size} / {chip_size} B (tail untouched)"
            ));
        }
    }

    // Single backend invocation keeps VCC_SW and GP8 (SPI_PROG#) asserted continuously
    // across write and verify without releasing target isolation mid-operation.
    let steps = vec![(
        Stage::Writing,
        build_write_args_with_layout(
            &param,
            &selected.info.name,
            prepared.image_path(),
            prepared.write_layout(),
            verify,
        ),
    )];

    let mut stats = run_powered_steps(
        backend,
        ctrl,
        selected.voltage,
        target.is_hardware(),
        &steps,
        cancel,
        |_step, ev| on_progress(ev),
        &mut on_line,
    )?;
    stats.bytes = Some(prepared.file_size());
    Ok(stats)
}

#[allow(clippy::too_many_arguments)]
pub fn verify_flash(
    backend: &BackendBinary,
    target: &ProgrammerTarget,
    ctrl: &mut dyn ControlClient,
    selected: &SelectedChip,
    input_path: &Path,
    spi_speed: &str,
    cancel: Arc<AtomicBool>,
    mut on_progress: impl FnMut(ProgressEvent),
    mut on_line: impl FnMut(&str),
) -> Result<OpStats, SessionError> {
    let prepared = prepare_image_for_chip(input_path, selected.info.size_bytes, false)?;
    let param = target.programmer_param(selected.voltage, spi_speed);

    if let PreparedImage::Partial {
        file_size,
        chip_size,
        ..
    } = &prepared
    {
        on_line(&format!(
            "Partial verify: checking first {file_size} / {chip_size} B"
        ));
    }

    let args = build_verify_args_with_layout(
        &param,
        &selected.info.name,
        prepared.image_path(),
        prepared.verify_layout(),
    );

    let mut stats = run_powered_steps(
        backend,
        ctrl,
        selected.voltage,
        target.is_hardware(),
        &[(Stage::Verifying, args)],
        cancel,
        |_step, ev| {
            let mut ev = ev;
            if ev.stage == Stage::Reading {
                ev.stage = Stage::Verifying;
            }
            on_progress(ev);
        },
        &mut on_line,
    )?;
    stats.bytes = Some(prepared.file_size());
    Ok(stats)
}

/// Runs **Erase -> Program -> Verify** in one continuous `PowerGuard` session.
/// Deliberately creates **no backup** of previous flash contents.
#[allow(clippy::too_many_arguments)]
pub fn batch_flash(
    backend: &BackendBinary,
    target: &ProgrammerTarget,
    ctrl: &mut dyn ControlClient,
    selected: &SelectedChip,
    input_path: &Path,
    spi_speed: &str,
    cancel: Arc<AtomicBool>,
    mut on_batch_progress: impl FnMut(BatchProgress),
    mut on_line: impl FnMut(&str),
) -> Result<OpStats, SessionError> {
    let prepared = prepare_image_for_chip(input_path, selected.info.size_bytes, true)?;
    let param = target.programmer_param(selected.voltage, spi_speed);

    if let PreparedImage::Partial {
        file_size,
        chip_size,
        ..
    } = &prepared
    {
        on_line(&format!(
            "Batch partial image: {file_size} / {chip_size} B (single-session erase/write/verify with 0xFF-padded full image)"
        ));
    }

    // Run as a single `-w <full_or_0xFF_padded_image>` invocation (with built-in verify) so
    // `VCC_SW` and `GP8` (`SPI_PROG#` isolation) stay asserted continuously without dropping
    // target isolation between Erase, Write, and Verify.
    let steps = vec![(
        Stage::Erasing,
        build_write_args_with_layout(
            &param,
            &selected.info.name,
            prepared.image_path(),
            None,
            true,
        ),
    )];

    let mut stats = run_powered_steps(
        backend,
        ctrl,
        selected.voltage,
        target.is_hardware(),
        &steps,
        cancel,
        |_step_idx, ev| {
            let step_num = match ev.stage {
                Stage::Probing | Stage::Reading | Stage::Erasing => 1,
                Stage::Writing => 2,
                Stage::Verifying => 3,
            };
            on_batch_progress(BatchProgress {
                step: step_num,
                total_steps: 3,
                event: ev,
            });
        },
        &mut on_line,
    )?;
    stats.bytes = Some(prepared.file_size());
    Ok(stats)
}

#[allow(clippy::too_many_arguments)]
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
    let mut stats = run_powered_steps(
        backend,
        ctrl,
        selected.voltage,
        target.is_hardware(),
        &[(Stage::Erasing, args)],
        cancel,
        |_step, ev| on_progress(ev),
        &mut on_line,
    )?;
    stats.bytes = selected.info.size_bytes;
    Ok(stats)
}

#[allow(clippy::too_many_arguments)]
fn run_powered_steps(
    backend: &BackendBinary,
    ctrl: &mut dyn ControlClient,
    voltage: Voltage,
    check_hw_status: bool,
    steps: &[(Stage, Vec<String>)],
    cancel: Arc<AtomicBool>,
    mut on_progress: impl FnMut(usize, ProgressEvent),
    on_line: &mut impl FnMut(&str),
) -> Result<OpStats, SessionError> {
    let started = Instant::now();
    let guard = PowerGuard::arm(ctrl, voltage)?;
    let mut step_result: Result<(), SessionError> = Ok(());

    for (idx, (initial_stage, args)) in steps.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            step_result = Err(SessionError::Cancelled);
            break;
        }
        on_line(&format!("$ {}", format_command_display(&backend.path, args)));
        on_progress(
            idx,
            ProgressEvent {
                stage: *initial_stage,
                percent: 0,
            },
        );

        let mut parser = ProgressParser::new();
        let mut saw_verify_stage = *initial_stage == Stage::Verifying;
        let out = match run_streaming_bounded(
            &backend.path,
            args,
            Arc::clone(&cancel),
            Some(MAX_OP_OUTPUT_LINES),
            |line| {
                for ev in parser.feed_line(line) {
                    if ev.stage == Stage::Verifying {
                        saw_verify_stage = true;
                    }
                    on_progress(idx, ev);
                }
                on_line(line);
            },
        ) {
            Ok(out) => out,
            Err(e) => {
                step_result = Err(e.into());
                break;
            }
        };

        if out.cancelled {
            step_result = Err(SessionError::Cancelled);
            break;
        }
        if out.power_rejected {
            step_result = Err(SessionError::PowerRejected);
            break;
        }
        if !out.success {
            if out.verify_failed || (saw_verify_stage && out.exit_code == Some(3)) {
                step_result = Err(SessionError::VerifyMismatch {
                    backend: backend.kind.display_name().to_string(),
                    detail: out.verify_detail,
                });
            } else {
                step_result = Err(SessionError::CommandFailed {
                    backend: backend.kind.display_name().to_string(),
                    code: out.exit_code,
                });
            }
            break;
        }
    }

    let duration = started.elapsed();
    let (actual_freq_hz, post_status_isolated, safe_off_warning, _) =
        check_disarm_result(guard.disarm(), check_hw_status, on_line);

    step_result?;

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

/// Computes Dediprog `ByteACC` (32-bit unsigned byte sum), its 2's complement (`~sum + 1`),
/// optional `0xFF`-padded full-chip variants (when `chip_size > file_size`), and `SHA-256`
/// in a single streaming pass.
pub fn compute_checksums(
    path: &Path,
    chip_size: Option<u64>,
) -> Result<FileChecksums, std::io::Error> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut byte_acc: u32 = 0;
    let mut file_size: u64 = 0;
    let mut buf = [0u8; 64 * 1024];

    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        file_size += n as u64;
        hasher.update(&buf[..n]);
        for &b in &buf[..n] {
            byte_acc = byte_acc.wrapping_add(b as u32);
        }
    }

    let digest = hasher.finalize();
    let mut sha256 = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut sha256, "{b:02x}");
    }

    let (padded_chip_size, padded_byte_acc, padded_twos_comp) = match chip_size {
        Some(cs) if file_size < cs => {
            let remaining = cs - file_size;
            let ff_sum = remaining.wrapping_mul(0xFF) as u32;
            let padded_acc = byte_acc.wrapping_add(ff_sum);
            (Some(cs), Some(padded_acc), Some(padded_acc.wrapping_neg()))
        }
        _ => (None, None, None),
    };

    Ok(FileChecksums {
        file_size,
        dediprog_byte_acc: byte_acc,
        dediprog_twos_comp: byte_acc.wrapping_neg(),
        padded_chip_size,
        padded_byte_acc,
        padded_twos_comp,
        sha256,
    })
}

pub fn sha256_file(path: &Path) -> Result<String, std::io::Error> {
    Ok(compute_checksums(path, None)?.sha256)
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
    fn computes_dediprog_byte_acc_twos_comp_padded_and_sha256() {
        let dir = std::env::temp_dir().join(format!(
            "pico-programmer-cksum-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("sample.bin");
        fs::write(&file, [0x01, 0x02, 0x03, 0xFF]).unwrap();

        let cs = compute_checksums(&file, Some(8)).unwrap();
        assert_eq!(cs.file_size, 4);
        // 0x01 + 0x02 + 0x03 + 0xFF = 0x00000105
        assert_eq!(cs.dediprog_byte_acc, 0x0000_0105);
        assert_eq!(cs.dediprog_twos_comp, (!0x0000_0105u32).wrapping_add(1));
        assert_eq!(FileChecksums::format_hex32(cs.dediprog_byte_acc), "0x00000105");
        // Padded with 4 more 0xFF bytes: 0x105 + 4*0xFF = 0x501
        assert_eq!(cs.padded_chip_size, Some(8));
        assert_eq!(cs.padded_byte_acc, Some(0x0000_0501));
        assert_eq!(cs.padded_twos_comp, Some((!0x0000_0501u32).wrapping_add(1)));
        assert_eq!(cs.sha256.len(), 64);

        // Test `O(1)` with_chip_size matches full recompute.
        let base_cs = compute_checksums(&file, None).unwrap();
        assert_eq!(base_cs.with_chip_size(Some(8)), cs);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn prepares_partial_and_rejects_empty_or_oversized_images() {
        let dir = std::env::temp_dir().join(format!(
            "pico-programmer-prep-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let empty = dir.join("empty.bin");
        fs::write(&empty, []).unwrap();
        assert!(matches!(
            prepare_image_for_chip(&empty, Some(1024), true),
            Err(SessionError::EmptyFile)
        ));

        let big = dir.join("big.bin");
        fs::write(&big, vec![0xAA; 2048]).unwrap();
        assert!(matches!(
            prepare_image_for_chip(&big, Some(1024), true),
            Err(SessionError::FileTooLarge {
                file_size: 2048,
                chip_size: 1024
            })
        ));

        let small = dir.join("small.bin");
        fs::write(&small, vec![0x55; 300]).unwrap();
        // Full 0xFF-padded mode (used by Batch)
        let prep_full = prepare_image_for_chip(&small, Some(1024), true).unwrap();
        let temp_dir_path = match &prep_full {
            PreparedImage::Partial {
                file_size,
                chip_size,
                write_len_aligned,
                temp,
            } => {
                assert_eq!(*file_size, 300);
                assert_eq!(*chip_size, 1024);
                assert_eq!(*write_len_aligned, 512);
                let padded = fs::read(&temp.padded_image).unwrap();
                assert_eq!(padded.len(), 1024);
                assert!(padded[..300].iter().all(|&b| b == 0x55));
                assert!(padded[300..].iter().all(|&b| b == 0xFF));
                assert_eq!(
                    fs::read_to_string(&temp.write_layout).unwrap(),
                    "00000000:000001ff partial\n"
                );
                assert_eq!(
                    fs::read_to_string(&temp.verify_layout).unwrap(),
                    "00000000:0000012b partial\n"
                );
                temp.dir.clone()
            }
            PreparedImage::Full { .. } => panic!("expected Partial"),
        };
        drop(prep_full);
        assert!(!temp_dir_path.exists(), "temp partial dir must be cleaned up on Drop");

        // Sparse tail mode (used by partial Prog/Verify with layout)
        let prep_sparse = prepare_image_for_chip(&small, Some(1024), false).unwrap();
        match &prep_sparse {
            PreparedImage::Partial { temp, .. } => {
                let padded = fs::read(&temp.padded_image).unwrap();
                assert_eq!(padded.len(), 1024);
                assert!(padded[..300].iter().all(|&b| b == 0x55));
                assert!(padded[300..512].iter().all(|&b| b == 0xFF));
            }
            PreparedImage::Full { .. } => panic!("expected Partial"),
        }
        drop(prep_sparse);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn power_guard_retries_off_and_reports_persistent_failure() {
        let mut ctrl = MockControlClient::default();
        // Succeeds on retry (1 transient error)
        ctrl.state.lock().unwrap().fail_off_count = 1;
        let guard = PowerGuard::arm(&mut ctrl, Voltage::V18).unwrap();
        assert!(guard.disarm().is_ok());
        assert_eq!(ctrl.snapshot().current_mode, Voltage::Off);

        // Fails both attempts -> returns Err and check_disarm_result warns
        ctrl.state.lock().unwrap().fail_off_count = 2;
        let guard = PowerGuard::arm(&mut ctrl, Voltage::V33).unwrap();
        let mut logs = Vec::new();
        let (_, _, warn, _) = check_disarm_result(guard.disarm(), true, &mut |l| {
            logs.push(l.to_string());
        });
        assert!(warn);
        assert!(logs.iter().any(|l| l.contains("WARN: failed to send OFF")));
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
