use std::env;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use thiserror::Error;

use crate::config::{BackendKind, Config};

/// Official / community references for installing `flashprog` and `flashrom`.
pub const FLASHPROG_URL: &str = "https://flashprog.org/";
pub const FLASHPROG_GITHUB_URL: &str = "https://github.com/SourceArcade/flashprog";
pub const FLASHROM_WIN_RELEASES_URL: &str =
    "https://github.com/therealdreg/flashrom_build_windows_x64/releases/latest";
pub const MSYS2_URL: &str = "https://www.msys2.org/";

pub const CMD_ARCH_FLASHPROG: &str = "sudo pacman -S --needed flashprog";
pub const CMD_ARCH_FLASHROM: &str = "sudo pacman -S --needed flashrom";
pub const CMD_DEB_FLASHPROG: &str = "sudo apt update && sudo apt install flashprog";
pub const CMD_DEB_FLASHROM: &str = "sudo apt update && sudo apt install flashrom";
pub const CMD_MSYS2_FLASHROM: &str = "pacman -S mingw-w64-ucrt-x86_64-flashrom";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinarySource {
    Custom,
    Path,
    Adjacent,
    LocalInstall,
    #[cfg(feature = "embed-flashprog")]
    Embedded,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendBinary {
    pub kind: BackendKind,
    pub path: PathBuf,
    pub version: Option<String>,
    pub source: BinarySource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendResolution {
    Ready {
        binary: BackendBinary,
        is_fallback: bool,
    },
    PromptInstallFlashprog {
        flashrom_available: Option<BackendBinary>,
    },
    MissingBoth,
    MissingSelected {
        kind: BackendKind,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChipInfo {
    pub vendor: Option<String>,
    pub name: String,
    pub size_bytes: Option<u64>,
    pub bus: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeResult {
    Single(ChipInfo),
    Multiple(Vec<ChipInfo>),
    NotFound,
    Error(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Probing,
    Reading,
    Erasing,
    Writing,
    Verifying,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgressEvent {
    pub stage: Stage,
    pub percent: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallHint {
    pub manager: String,
    pub command: Vec<String>,
    pub command_display: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub exit_code: Option<i32>,
    pub success: bool,
    pub lines: Vec<String>,
    pub cancelled: bool,
    pub power_rejected: bool,
    pub verify_failed: bool,
    pub verify_detail: Option<String>,
}

#[derive(Debug, Error)]
pub enum BackendError {
    #[error("failed to launch {program}: {source}")]
    Spawn {
        program: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("I/O error while reading {program} output: {source}")]
    Io {
        program: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("operation cancelled")]
    Cancelled,
}

fn executable_name(stem: &str) -> String {
    if cfg!(windows) {
        format!("{stem}.exe")
    } else {
        stem.to_string()
    }
}

fn find_in_path(stem: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    let exe_name = executable_name(stem);
    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(&exe_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn find_adjacent(stem: &str) -> Option<PathBuf> {
    let current = env::current_exe().ok()?;
    let dir = current.parent()?;
    let exe_name = executable_name(stem);
    for sub in [dir.to_path_buf(), dir.join("bin")] {
        let candidate = sub.join(&exe_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn find_local_install(stem: &str) -> Option<PathBuf> {
    let dir = Config::local_bin_dir()?;
    let candidate = dir.join(executable_name(stem));
    candidate.is_file().then_some(candidate)
}

pub fn detect_version(path: &Path) -> Option<String> {
    let out = Command::new(path).arg("-R").output().ok()?;
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    text.lines()
        .find(|l| !l.trim().is_empty())
        .map(|l| l.trim().to_string())
}

pub fn find_backend(kind: BackendKind, config: &Config) -> Option<BackendBinary> {
    let stem = kind.binary_stem();
    if let Some(custom) = config.custom_path_for(kind)
        && custom.is_file()
    {
        return Some(BackendBinary {
            kind,
            path: custom.to_path_buf(),
            version: detect_version(custom),
            source: BinarySource::Custom,
        });
    }

    if let Some(path) = find_in_path(stem) {
        return Some(BackendBinary {
            kind,
            version: detect_version(&path),
            path,
            source: BinarySource::Path,
        });
    }

    if let Some(path) = find_adjacent(stem) {
        return Some(BackendBinary {
            kind,
            version: detect_version(&path),
            path,
            source: BinarySource::Adjacent,
        });
    }

    if let Some(path) = find_local_install(stem) {
        return Some(BackendBinary {
            kind,
            version: detect_version(&path),
            path,
            source: BinarySource::LocalInstall,
        });
    }

    None
}

pub fn resolve_backend(config: &Config, session_use_flashrom: bool) -> BackendResolution {
    if session_use_flashrom || config.backend == BackendKind::Flashrom {
        return match find_backend(BackendKind::Flashrom, config) {
            Some(binary) => BackendResolution::Ready {
                binary,
                is_fallback: session_use_flashrom && config.backend == BackendKind::Flashprog,
            },
            None => BackendResolution::MissingSelected {
                kind: BackendKind::Flashrom,
            },
        };
    }

    if let Some(binary) = find_backend(BackendKind::Flashprog, config) {
        return BackendResolution::Ready {
            binary,
            is_fallback: false,
        };
    }

    let flashrom = find_backend(BackendKind::Flashrom, config);
    if config.suppress_flashprog_prompt {
        match flashrom {
            Some(binary) => BackendResolution::Ready {
                binary,
                is_fallback: true,
            },
            None => BackendResolution::MissingBoth,
        }
    } else {
        BackendResolution::PromptInstallFlashprog {
            flashrom_available: flashrom,
        }
    }
}

/// Detect the Linux package manager install command for `flashprog`.
pub fn detect_linux_install_hint() -> Option<InstallHint> {
    if !cfg!(target_os = "linux") {
        return None;
    }

    let candidates: &[(&str, &[&str])] = &[
        ("pacman", &["pacman", "-S", "--needed", "--noconfirm", "flashprog"]),
        ("apt", &["apt", "install", "-y", "flashprog"]),
        ("dnf", &["dnf", "install", "-y", "flashprog"]),
        ("zypper", &["zypper", "install", "-y", "flashprog"]),
        ("xbps-install", &["xbps-install", "-S", "flashprog"]),
        ("emerge", &["emerge", "sys-apps/flashprog"]),
    ];

    for (manager, args) in candidates {
        if find_in_path(manager).is_some() {
            let cmd_vec: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
            let display = format!("sudo {}", cmd_vec.join(" "));
            return Some(InstallHint {
                manager: (*manager).to_string(),
                command: cmd_vec,
                command_display: display,
            });
        }
    }
    None
}

/// Format `-p serprog:...` parameter safely for both Linux and Windows (including `COM10+`).
pub fn format_serprog_param(port: &str, spi_speed: &str, is_windows: bool) -> String {
    let dev = if is_windows {
        let normalized = normalize_windows_com_port(port);
        // pico-serprog runs native USB CDC and ignores baudrate; 115200 is accepted by usbser.sys.
        if normalized.contains(':') {
            normalized
        } else {
            format!("{normalized}:115200")
        }
    } else {
        port.to_string()
    };

    if spi_speed.trim().is_empty() {
        format!("serprog:dev={dev}")
    } else {
        format!("serprog:dev={dev},spispeed={}", spi_speed.trim())
    }
}

pub fn normalize_windows_com_port(port: &str) -> String {
    let trimmed = port.trim();
    if trimmed.starts_with(r"\\.\") {
        return trimmed.to_string();
    }
    let upper = trimmed.to_ascii_uppercase();
    if let Some(rest) = upper.strip_prefix("COM") {
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(num) = digits.parse::<u32>()
            && num >= 10
        {
            return format!(r"\\.\{trimmed}");
        }
    }
    trimmed.to_string()
}

pub fn build_probe_args(programmer: &str) -> Vec<String> {
    vec!["-p".to_string(), programmer.to_string()]
}

pub fn build_flash_size_args(programmer: &str, chip: &str) -> Vec<String> {
    vec![
        "-p".to_string(),
        programmer.to_string(),
        "-c".to_string(),
        chip.to_string(),
        "--flash-size".to_string(),
    ]
}

pub fn build_read_args(programmer: &str, chip: &str, output: &Path) -> Vec<String> {
    vec![
        "--progress".to_string(),
        "-p".to_string(),
        programmer.to_string(),
        "-c".to_string(),
        chip.to_string(),
        "-r".to_string(),
        output.to_string_lossy().to_string(),
    ]
}

pub fn build_write_args(programmer: &str, chip: &str, input: &Path, verify: bool) -> Vec<String> {
    build_write_args_with_layout(programmer, chip, input, None, verify)
}

pub fn build_write_args_with_layout(
    programmer: &str,
    chip: &str,
    input: &Path,
    layout: Option<(&Path, &str)>,
    verify: bool,
) -> Vec<String> {
    let mut args = vec![
        "--progress".to_string(),
        "-p".to_string(),
        programmer.to_string(),
        "-c".to_string(),
        chip.to_string(),
    ];
    if let Some((layout_path, region)) = layout {
        args.push("-l".to_string());
        args.push(layout_path.to_string_lossy().to_string());
        args.push("-i".to_string());
        args.push(region.to_string());
        args.push("-N".to_string());
    }
    args.push("-w".to_string());
    args.push(input.to_string_lossy().to_string());
    if !verify {
        args.push("-n".to_string());
    }
    args
}

pub fn build_verify_args(programmer: &str, chip: &str, input: &Path) -> Vec<String> {
    build_verify_args_with_layout(programmer, chip, input, None)
}

pub fn build_verify_args_with_layout(
    programmer: &str,
    chip: &str,
    input: &Path,
    layout: Option<(&Path, &str)>,
) -> Vec<String> {
    let mut args = vec![
        "--progress".to_string(),
        "-p".to_string(),
        programmer.to_string(),
        "-c".to_string(),
        chip.to_string(),
    ];
    if let Some((layout_path, region)) = layout {
        args.push("-l".to_string());
        args.push(layout_path.to_string_lossy().to_string());
        args.push("-i".to_string());
        args.push(region.to_string());
        args.push("-N".to_string());
    }
    args.push("-v".to_string());
    args.push(input.to_string_lossy().to_string());
    args
}

pub fn build_erase_args(programmer: &str, chip: &str) -> Vec<String> {
    vec![
        "--progress".to_string(),
        "-p".to_string(),
        programmer.to_string(),
        "-c".to_string(),
        chip.to_string(),
        "-E".to_string(),
    ]
}

/// Format an exact shell-friendly command string for UI log / copy-paste.
pub fn format_command_display(program: &Path, args: &[String]) -> String {
    let mut parts = vec![quote_arg(&program.to_string_lossy())];
    for a in args {
        parts.push(quote_arg(a));
    }
    parts.join(" ")
}

fn quote_arg(s: &str) -> String {
    if s.chars()
        .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '\\' | '$' | '&'))
    {
        format!("\"{}\"", s.replace('"', "\\\""))
    } else {
        s.to_string()
    }
}

/// Parse `flashprog` v1.6+ and `flashrom` v1.8+ probe output into structured chip matches.
pub fn parse_probe_output(output: &str) -> ProbeResult {
    let mut detailed: Vec<ChipInfo> = Vec::new();
    let mut multi_names: Vec<String> = Vec::new();
    let mut saw_not_found = false;

    for raw_line in output.split(['\n', '\r']) {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line.contains("No EEPROM/flash device found") {
            saw_not_found = true;
            continue;
        }
        if let Some(chip) = parse_chip_line(line) {
            if !detailed.iter().any(|c| c.name == chip.name) {
                detailed.push(chip);
            }
            continue;
        }
        if let Some(names) = parse_multiple_match_line(line) {
            multi_names = names;
        }
    }

    if !multi_names.is_empty() {
        let chips: Vec<ChipInfo> = multi_names
            .into_iter()
            .map(|name| {
                detailed
                    .iter()
                    .find(|c| c.name == name)
                    .cloned()
                    .unwrap_or(ChipInfo {
                        vendor: None,
                        name,
                        size_bytes: None,
                        bus: None,
                    })
            })
            .collect();
        return ProbeResult::Multiple(chips);
    }

    if detailed.len() == 1 {
        return ProbeResult::Single(detailed.remove(0));
    }
    if detailed.len() > 1 {
        return ProbeResult::Multiple(detailed);
    }
    if saw_not_found {
        return ProbeResult::NotFound;
    }

    let summary = output
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("unknown probe output")
        .trim()
        .to_string();
    ProbeResult::Error(summary)
}

/// Parses both:
/// - `Using Winbond flash chip "W25Q128.V" (16384 kB, SPI) on dummy.` (flashprog v1.6)
/// - `Found Winbond flash chip "W25Q128.V" (16384 kB, SPI) on dummy.` (flashrom v1.8)
fn parse_chip_line(line: &str) -> Option<ChipInfo> {
    let rest = line
        .strip_prefix("Found ")
        .or_else(|| line.strip_prefix("Using "))?;
    let marker = " flash chip \"";
    let idx = rest.find(marker)?;
    let vendor = rest[..idx].trim();
    let after_marker = &rest[idx + marker.len()..];
    let name_end = after_marker.find('"')?;
    let name = after_marker[..name_end].to_string();
    let tail = &after_marker[name_end + 1..];

    let mut size_bytes = None;
    let mut bus = None;
    if let (Some(p_start), Some(p_end)) = (tail.find('('), tail.find(')'))
        && p_end > p_start
    {
        let inside = &tail[p_start + 1..p_end];
        let mut parts = inside.split(',').map(|s| s.trim());
        if let Some(size_part) = parts.next() {
            size_bytes = parse_size_kb(size_part);
        }
        if let Some(bus_part) = parts.next() {
            bus = Some(bus_part.to_string());
        }
    }

    Some(ChipInfo {
        vendor: (!vendor.is_empty()).then(|| vendor.to_string()),
        name,
        size_bytes,
        bus,
    })
}

fn parse_size_kb(token: &str) -> Option<u64> {
    let mut iter = token.split_whitespace();
    let num: u64 = iter.next()?.parse().ok()?;
    let unit = iter.next().unwrap_or("").to_ascii_lowercase();
    match unit.as_str() {
        "b" | "bytes" => Some(num),
        "kb" | "kib" => Some(num.checked_mul(1024)?),
        "mb" | "mib" => Some(num.checked_mul(1024 * 1024)?),
        _ => None,
    }
}

/// Parses `Multiple flash chip definitions match the detected chip(s): "A", "B", "C"`
fn parse_multiple_match_line(line: &str) -> Option<Vec<String>> {
    let prefix = "Multiple flash chip definitions match the detected chip(s):";
    let rest = line.strip_prefix(prefix)?;
    let mut names = Vec::new();
    let mut s = rest;
    while let Some(open) = s.find('"') {
        let after = &s[open + 1..];
        let close = after.find('"')?;
        let name = after[..close].trim();
        if !name.is_empty() {
            names.push(name.to_string());
        }
        s = &after[close + 1..];
    }
    (!names.is_empty()).then_some(names)
}

/// Extracts exact byte count printed by `--flash-size`.
pub fn parse_flash_size(output: &str) -> Option<u64> {
    output
        .split(['\n', '\r'])
        .rev()
        .map(str::trim)
        .find_map(|line| {
            if !line.is_empty() && line.chars().all(|c| c.is_ascii_digit()) {
                line.parse::<u64>().ok()
            } else {
                None
            }
        })
}

/// Stateful progress parser supporting both `flashprog` v1.6+ and `flashrom` v1.8+ formats.
#[derive(Debug, Default)]
pub struct ProgressParser {
    verifying_context: bool,
}

impl ProgressParser {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed_line(&mut self, raw_line: &str) -> Vec<ProgressEvent> {
        let line = raw_line.trim();
        let mut events = Vec::new();
        if line.is_empty() {
            return events;
        }

        if line.contains("Verifying flash") {
            self.verifying_context = true;
            return events;
        }
        if line.contains("Reading flash") {
            self.verifying_context = false;
            return events;
        }
        if line.contains("Erasing flash") || line.contains("Erasing and writing flash") {
            self.verifying_context = false;
            return events;
        }

        // Format 1: flashrom v1.8 bracket tags, potentially concatenated:
        // `[READ: 100%][ERASE: 100%]...`
        let mut scan = line;
        let mut matched_flashrom = false;
        while let Some(open) = scan.find('[') {
            let after = &scan[open + 1..];
            let Some(close) = after.find(']') else {
                break;
            };
            let inside = after[..close].trim();
            if let Some((tag, val)) = inside.split_once(':') {
                let stage = match tag.trim().to_ascii_uppercase().as_str() {
                    "READ" => {
                        if self.verifying_context {
                            Some(Stage::Verifying)
                        } else {
                            Some(Stage::Reading)
                        }
                    }
                    "WRITE" => Some(Stage::Writing),
                    "ERASE" => Some(Stage::Erasing),
                    "VERIFY" => Some(Stage::Verifying),
                    _ => None,
                };
                if let (Some(stage), Some(pct)) = (stage, parse_percent(val)) {
                    events.push(ProgressEvent {
                        stage,
                        percent: pct,
                    });
                    matched_flashrom = true;
                }
            }
            scan = &after[close + 1..];
        }
        if matched_flashrom {
            return events;
        }

        // Format 2: flashprog v1.6 progress bar:
        // `Reading... [====>   ]  50% `
        // `Writing... [========] 100% Erase/write done.`
        // `Erasing... [====>   ]  75% `
        let stage = if line.starts_with("Reading...") {
            Some(if self.verifying_context {
                Stage::Verifying
            } else {
                Stage::Reading
            })
        } else if line.starts_with("Writing...") {
            Some(Stage::Writing)
        } else if line.starts_with("Erasing...") {
            Some(Stage::Erasing)
        } else if line.starts_with("Verifying...") {
            Some(Stage::Verifying)
        } else {
            None
        };

        if let (Some(stage), Some(close)) = (stage, line.rfind(']'))
            && let Some(pct) = parse_percent_prefix(&line[close + 1..])
        {
            events.push(ProgressEvent {
                stage,
                percent: pct,
            });
        }

        events
    }
}

fn parse_percent(s: &str) -> Option<u8> {
    let digits = s.trim().strip_suffix('%')?.trim();
    let v: u16 = digits.parse().ok()?;
    Some(v.min(100) as u8)
}

fn parse_percent_prefix(s: &str) -> Option<u8> {
    let token = s.split_whitespace().next()?;
    parse_percent(token)
}

/// Strips repetitive `flashrom v1.8` partial-region progress resize warnings
/// (`Current progress value ... exceeds total value ... Increasing total to ...`)
/// while preserving any embedded progress tags (`[READ: 100%]`) and status messages.
pub fn sanitize_backend_line(line: &str) -> String {
    let marker = "Current progress value ";
    if !line.contains(marker) {
        return line.to_string();
    }
    let mut out = String::with_capacity(line.len().min(256));
    let mut rest = line;
    while let Some(idx) = rest.find(marker) {
        out.push_str(&rest[..idx]);
        let after = &rest[idx..];
        let inc = "Increasing total to ";
        if let Some(inc_pos) = after.find(inc) {
            let digits_start = inc_pos + inc.len();
            let tail = &after[digits_start..];
            let digit_len = tail.bytes().take_while(|b| b.is_ascii_digit()).count();
            let mut skip = digits_start + digit_len;
            if after.as_bytes().get(skip) == Some(&b'.') {
                skip += 1;
            }
            while after.as_bytes().get(skip) == Some(&b' ') {
                skip += 1;
            }
            rest = &after[skip..];
        } else {
            // Incomplete fragment split at chunk boundary — drop noisy tail.
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    out.trim().to_string()
}

/// Returns `true` if a single backend output line indicates `S_NAK` rejection (typically `MODE=OFF`).
pub fn is_power_rejected_line(line: &str) -> bool {
    let low = line.to_ascii_lowercase();
    (low.contains("command failed") && low.contains("nak"))
        || low.contains("received nak")
        || low.contains("s_cmd_s_pin_state")
        || low.contains("programmer rejected")
}

/// Returns `true` if a single backend output line indicates a flash verify data mismatch.
pub fn is_verify_mismatch_line(line: &str) -> bool {
    let low = line.to_ascii_lowercase();
    (low.contains("failed at 0x") && low.contains("expected="))
        || low.contains("failed byte count")
        || low.contains("contents differ")
        || low.contains("verify failed")
}

/// Runs `program` with `args`, splitting merged stdout/stderr on both `\n` and `\r`.
/// Retains all lines in memory (suitable for short commands like probe / `--flash-size`).
pub fn run_streaming<F>(
    program: &Path,
    args: &[String],
    cancel: Arc<AtomicBool>,
    on_line: F,
) -> Result<CommandOutput, BackendError>
where
    F: FnMut(&str),
{
    run_streaming_bounded(program, args, cancel, None, on_line)
}

/// Like [`run_streaming`], but optionally keeps only the last `max_lines` sanitized lines
/// while still tracking `power_rejected` and `verify_failed` across every emitted line.
pub fn run_streaming_bounded<F>(
    program: &Path,
    args: &[String],
    cancel: Arc<AtomicBool>,
    max_lines: Option<usize>,
    mut on_line: F,
) -> Result<CommandOutput, BackendError>
where
    F: FnMut(&str),
{
    let mut child = Command::new(program)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|source| BackendError::Spawn {
            program: program.to_path_buf(),
            source,
        })?;

    let (tx, rx) = std::sync::mpsc::channel::<Result<String, std::io::Error>>();

    if let Some(stdout) = child.stdout.take() {
        let tx_out = tx.clone();
        thread::spawn(move || pump_chunks(stdout, tx_out));
    }
    if let Some(stderr) = child.stderr.take() {
        let tx_err = tx.clone();
        thread::spawn(move || pump_chunks(stderr, tx_err));
    }
    drop(tx);

    let mut lines = Vec::new();
    let mut cancelled = false;
    let mut power_rejected = false;
    let mut verify_failed = false;
    let mut verify_detail: Option<String> = None;

    loop {
        if cancel.load(Ordering::Relaxed) && !cancelled {
            cancelled = true;
            let _ = child.kill();
        }
        match rx.recv_timeout(std::time::Duration::from_millis(50)) {
            Ok(Ok(line)) => {
                let clean = sanitize_backend_line(&line);
                if !clean.is_empty() {
                    if is_power_rejected_line(&clean) {
                        power_rejected = true;
                    }
                    if is_verify_mismatch_line(&clean) {
                        verify_failed = true;
                        verify_detail = Some(clean.clone());
                    }
                    on_line(&clean);
                    if let Some(limit) = max_lines {
                        if limit > 0 {
                            if lines.len() >= limit {
                                let drop_n = lines.len() + 1 - limit;
                                lines.drain(0..drop_n);
                            }
                            lines.push(clean);
                        }
                    } else {
                        lines.push(clean);
                    }
                }
            }
            Ok(Err(source)) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(BackendError::Io {
                    program: program.to_path_buf(),
                    source,
                });
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    let status = child.wait().map_err(|source| BackendError::Io {
        program: program.to_path_buf(),
        source,
    })?;

    Ok(CommandOutput {
        exit_code: status.code(),
        success: !cancelled && status.success(),
        lines,
        cancelled,
        power_rejected,
        verify_failed,
        verify_detail,
    })
}

fn pump_chunks<R: std::io::Read>(
    reader: R,
    tx: std::sync::mpsc::Sender<Result<String, std::io::Error>>,
) {
    let mut br = BufReader::new(reader);
    let mut buf = Vec::with_capacity(256);
    loop {
        let available = match br.fill_buf() {
            Ok([]) => break,
            Ok(data) => data,
            Err(e) => {
                let _ = tx.send(Err(e));
                break;
            }
        };

        let mut consumed = 0;
        let mut emit = false;
        for &byte in available {
            consumed += 1;
            if byte == b'\n' || byte == b'\r' {
                emit = true;
                break;
            }
            buf.push(byte);
            // Guard against multi-megabyte single lines emitted without CR/LF.
            if buf.len() >= 4096 && (byte == b'.' || byte == b' ') {
                emit = true;
                break;
            }
        }
        br.consume(consumed);

        if emit && !buf.is_empty() {
            let line = String::from_utf8_lossy(&buf).into_owned();
            buf.clear();
            if tx.send(Ok(line)).is_err() {
                break;
            }
        }
    }

    if !buf.is_empty() {
        let line = String::from_utf8_lossy(&buf).into_owned();
        let _ = tx.send(Ok(line));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FP_NO_CHIP: &str = "\
flashprog v1.6-dirty on Linux 7.3.9-1-cachyos (x86_64)
flashprog is free software, get the source code at https://flashprog.org

Using clock_gettime for delay loops (clk_id: 1, resolution: 1ns).
No EEPROM/flash device found.
Note: flashprog can never write if the flash chip isn't found automatically.";

    const FP_SINGLE_W25Q128: &str = "\
flashprog v1.6-dirty on Linux 7.3.9-1-cachyos (x86_64)
Using Winbond flash chip \"W25Q128.V\" (16384 kB, SPI) on dummy.
No operations were specified.";

    const FR_SINGLE_W25Q128: &str = "\
flashrom v1.8.0 (git:v1.8.0) on Linux 7.3.9-1-cachyos (x86_64)
Found Winbond flash chip \"W25Q128.V\" (16384 kB, SPI) on dummy.
No operations were specified.";

    const FP_MULTI_MX25L6436: &str = "\
flashprog v1.6-dirty on Linux 7.3.9-1-cachyos (x86_64)
Multiple flash chip definitions match the detected chip(s): \"MX25L6436E/MX25L6445E/MX25L6465E/MX25L6473E/MX25L6473F\", \"MX25L6406E/MX25L6408E\", \"MX25L6405D\", \"MX25L6405\"
Please specify which chip definition to use with the -c <chipname> option.";

    const FR_MULTI_MX25L6436: &str = "\
flashrom v1.8.0 (git:v1.8.0) on Linux 7.3.9-1-cachyos (x86_64)
Found Macronix flash chip \"MX25L6405\" (8192 kB, SPI) on dummy.
Found Macronix flash chip \"MX25L6405D\" (8192 kB, SPI) on dummy.
Found Macronix flash chip \"MX25L6406E/MX25L6408E\" (8192 kB, SPI) on dummy.
Multiple flash chip definitions match the detected chip(s): \"MX25L6405\", \"MX25L6405D\", \"MX25L6406E/MX25L6408E\"
Please specify which chip definition to use with the -c <chipname> option.";

    #[test]
    fn parses_not_found_for_both_backends() {
        assert_eq!(parse_probe_output(FP_NO_CHIP), ProbeResult::NotFound);
    }

    #[test]
    fn parses_single_chip_using_and_found() {
        let expected = ProbeResult::Single(ChipInfo {
            vendor: Some("Winbond".to_string()),
            name: "W25Q128.V".to_string(),
            size_bytes: Some(16 * 1024 * 1024),
            bus: Some("SPI".to_string()),
        });
        assert_eq!(parse_probe_output(FP_SINGLE_W25Q128), expected);
        assert_eq!(parse_probe_output(FR_SINGLE_W25Q128), expected);
    }

    #[test]
    fn parses_multiple_matches_flashprog_and_flashrom() {
        match parse_probe_output(FP_MULTI_MX25L6436) {
            ProbeResult::Multiple(chips) => {
                assert_eq!(chips.len(), 4);
                assert_eq!(chips[2].name, "MX25L6405D");
                assert_eq!(chips[2].size_bytes, None);
            }
            other => panic!("expected Multiple, got {other:?}"),
        }

        match parse_probe_output(FR_MULTI_MX25L6436) {
            ProbeResult::Multiple(chips) => {
                assert_eq!(chips.len(), 3);
                assert_eq!(chips[1].vendor.as_deref(), Some("Macronix"));
                assert_eq!(chips[1].size_bytes, Some(8 * 1024 * 1024));
            }
            other => panic!("expected Multiple, got {other:?}"),
        }
    }

    #[test]
    fn parses_flashprog_progress_including_verify_context() {
        let mut parser = ProgressParser::new();
        assert_eq!(parser.feed_line("Reading flash... "), vec![]);
        assert_eq!(
            parser.feed_line("Reading... [=========================>                        ]  50% "),
            vec![ProgressEvent {
                stage: Stage::Reading,
                percent: 50
            }]
        );
        assert_eq!(
            parser.feed_line("Writing... [==================================================] 100% Erase/write done."),
            vec![ProgressEvent {
                stage: Stage::Writing,
                percent: 100
            }]
        );
        assert_eq!(parser.feed_line("Verifying flash... "), vec![]);
        assert_eq!(
            parser.feed_line("Reading... [=========================>                        ]  50% "),
            vec![ProgressEvent {
                stage: Stage::Verifying,
                percent: 50
            }]
        );
        assert_eq!(
            parser.feed_line("Erasing... [======================================>           ]  75% "),
            vec![ProgressEvent {
                stage: Stage::Erasing,
                percent: 75
            }]
        );
    }

    #[test]
    fn parses_flashrom_progress_including_concatenated_tags() {
        let mut parser = ProgressParser::new();
        assert_eq!(
            parser.feed_line("[WRITE: 82%]..."),
            vec![ProgressEvent {
                stage: Stage::Writing,
                percent: 82
            }]
        );
        assert_eq!(
            parser.feed_line("[READ: 100%][ERASE: 100%]...Erase/write done from 0 to 1ffff"),
            vec![
                ProgressEvent {
                    stage: Stage::Reading,
                    percent: 100
                },
                ProgressEvent {
                    stage: Stage::Erasing,
                    percent: 100
                }
            ]
        );
        assert_eq!(parser.feed_line("Verifying flash..."), vec![]);
        assert_eq!(
            parser.feed_line("[READ: 100%]...VERIFIED."),
            vec![ProgressEvent {
                stage: Stage::Verifying,
                percent: 100
            }]
        );
    }

    #[test]
    fn parses_flash_size_output() {
        let sample = "\
Using Macronix flash chip \"MX25L6405D\" (8192 kB, SPI) on dummy.
8388608
";
        assert_eq!(parse_flash_size(sample), Some(8_388_608));
    }

    #[test]
    fn sanitizes_flashrom_partial_progress_spam() {
        let noisy = "[READ: 100%]... Current progress value 49152 exceeds total value 16384 for stage [0]. Increasing total to 49152. Current progress value 32768 exceeds total value 16384 for stage [2]. Increasing total to 32768.Erase/write done from 0 to 7fff";
        let clean = sanitize_backend_line(noisy);
        assert_eq!(clean, "[READ: 100%]... Erase/write done from 0 to 7fff");
        assert_eq!(
            sanitize_backend_line("Verifying flash..."),
            "Verifying flash..."
        );
    }

    #[test]
    fn normalizes_windows_com_ports_and_serprog_param() {
        assert_eq!(normalize_windows_com_port("COM3"), "COM3");
        assert_eq!(normalize_windows_com_port("COM10"), r"\\.\COM10");
        assert_eq!(normalize_windows_com_port(r"\\.\COM12"), r"\\.\COM12");
        assert_eq!(
            format_serprog_param("COM10", "10M", true),
            r"serprog:dev=\\.\COM10:115200,spispeed=10M"
        );
        assert_eq!(
            format_serprog_param("/dev/ttyACM0", "4M", false),
            "serprog:dev=/dev/ttyACM0,spispeed=4M"
        );
    }
}
