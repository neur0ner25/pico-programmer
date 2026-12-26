use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread;

use eframe::egui::{self, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, RichText, Stroke, Vec2};

use crate::backend::{
    BackendBinary, BackendResolution, CMD_ARCH_FLASHPROG, CMD_ARCH_FLASHROM, CMD_DEB_FLASHPROG,
    CMD_DEB_FLASHROM, CMD_MSYS2_FLASHROM, ChipInfo, FLASHPROG_GITHUB_URL, FLASHPROG_URL,
    FLASHROM_WIN_RELEASES_URL, InstallHint, MSYS2_URL, ProgressEvent, Stage,
    detect_linux_install_hint, resolve_backend,
};
use crate::config::{BackendKind, Config};
use crate::control::{
    ControlClient, ControlError, MockControlClient, PingInfo, SerialControlClient,
    TEST_HOLD_TIMEOUT_SECS, Voltage,
};
use crate::discovery::{DevicePorts, enumerate_devices};
use crate::i18n::I18n;
use crate::session::{
    ALLOWED_SPI_SPEEDS, BatchProgress, DetectOutcome, FileChecksums, MockMode, OpStats,
    PROBE_SPI_SPEEDS, ProgrammerTarget, SelectedChip, SessionError, batch_flash, compute_checksums,
    detect_step_1v8, detect_step_3v3, erase_flash, format_freq_mhz, format_size, prog_flash,
    query_flash_size, read_flash, verify_flash,
};

const FONT_SANS: &[u8] = include_bytes!("../assets/font-sans.ttf");
const APP_ICON_RGBA: &[u8] = include_bytes!("../assets/icon-64x64.rgba");

// Hardware-matching status colors (mirrors the RP2040-Zero WS2812 LED)
// plus warm charcoal + copper palette sampled from `RP2040_Case` v2 lid.
const COLOR_PANEL_BG: Color32 = Color32::from_rgb(24, 24, 27);
const COLOR_CARD_BG: Color32 = Color32::from_rgb(36, 33, 31);
const COLOR_CARD_BORDER: Color32 = Color32::from_rgb(68, 59, 52);
const COLOR_COPPER: Color32 = Color32::from_rgb(232, 121, 18);
const COLOR_LED_IDLE: Color32 = Color32::from_rgb(173, 210, 206);
const COLOR_MUTED_BTN: Color32 = Color32::from_rgb(44, 41, 39);
const COLOR_OFF: Color32 = Color32::from_rgb(138, 134, 130);
const COLOR_1V8: Color32 = Color32::from_rgb(227, 179, 65);
const COLOR_3V3: Color32 = Color32::from_rgb(88, 166, 255);
const COLOR_DANGER: Color32 = Color32::from_rgb(220, 72, 68);
const COLOR_OK: Color32 = Color32::from_rgb(63, 185, 80);

enum WorkerEvent {
    Log(String),
    Progress(ProgressEvent),
    BatchProgress(BatchProgress),
    DetectDone(Result<DetectOutcome, OpError>),
    SizeDone(Result<Option<u64>, OpError>),
    OpDone {
        op: OpKind,
        result: Result<(OpStats, Option<FileChecksums>), OpError>,
    },
    InstallFinished(String),
}

#[derive(Debug, Clone)]
struct OpError {
    message: String,
    power_rejected: bool,
    verify_mismatch: bool,
}

impl OpError {
    fn from_session(i18n: &I18n, err: SessionError) -> Self {
        match err {
            SessionError::PowerRejected => Self {
                message: i18n.t("errors.power_rejected").to_string(),
                power_rejected: true,
                verify_mismatch: false,
            },
            SessionError::VerifyMismatch { detail, .. } => Self {
                message: detail.unwrap_or_else(|| i18n.t("result.verify_mismatch_title").to_string()),
                power_rejected: false,
                verify_mismatch: true,
            },
            SessionError::SafeOffFailed(msg) => Self {
                message: format!("{}\n({msg})", i18n.t("errors.safe_off_warning")),
                power_rejected: false,
                verify_mismatch: false,
            },
            SessionError::EmptyFile => Self {
                message: i18n.t("errors.empty_file").to_string(),
                power_rejected: false,
                verify_mismatch: false,
            },
            SessionError::FileTooLarge {
                file_size,
                chip_size,
            } => Self {
                message: i18n.fmt(
                    "errors.file_too_large",
                    &[
                        ("file_size", &file_size.to_string()),
                        ("chip_size", &chip_size.to_string()),
                    ],
                ),
                power_rejected: false,
                verify_mismatch: false,
            },
            SessionError::Control(ControlError::PowerOnAborted) => Self {
                message: i18n.t("errors.power_on_aborted").to_string(),
                power_rejected: false,
                verify_mismatch: false,
            },
            other => Self {
                message: other.to_string(),
                power_rejected: false,
                verify_mismatch: false,
            },
        }
    }

    fn plain(msg: String) -> Self {
        Self {
            message: msg,
            power_rejected: false,
            verify_mismatch: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpKind {
    Read,
    Prog,
    Verify,
    Batch,
    Erase,
}

#[derive(Debug, Clone)]
enum ModalState {
    Warn3v3,
    SelectChip {
        voltage: Voltage,
        chips: Vec<ChipInfo>,
        selected_idx: usize,
    },
    MissingFlashprog {
        flashrom_available: Option<BackendBinary>,
        pending_action: PendingAction,
    },
    ConfirmErase,
    ConfirmBatch {
        path: PathBuf,
        file_size: u64,
    },
    SizeError {
        title_key: &'static str,
        message: String,
    },
    Error {
        title_key: &'static str,
        message: String,
    },
}

#[derive(Debug, Clone, Copy)]
enum PendingAction {
    None,
    Detect,
}

#[derive(Debug, Clone)]
struct OpContext {
    target_name: String,
    file_size: Option<u64>,
    chip_size: Option<u64>,
    with_verify: bool,
}

#[derive(Debug, Clone)]
enum TaskStatus {
    Idle,
    Running {
        label_key: &'static str,
        batch_step: Option<(u8, u8)>,
        percent: Option<f32>,
    },
    Done {
        badge_key: &'static str,
        summary: String,
    },
    Cancelled(String),
    Error {
        badge_key: &'static str,
        summary: String,
    },
}

pub fn run(initial_mock: Option<MockMode>) -> eframe::Result {
    let icon = egui::IconData {
        rgba: APP_ICON_RGBA.to_vec(),
        width: 64,
        height: 64,
    };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("pico-programmer")
            .with_icon(icon)
            .with_inner_size([920.0, 490.0])
            .with_min_inner_size([920.0, 490.0]),
        ..Default::default()
    };

    eframe::run_native(
        "pico-programmer",
        options,
        Box::new(move |cc| Ok(Box::new(PicoProgrammerApp::new(cc, initial_mock)))),
    )
}

struct PicoProgrammerApp {
    config: Config,
    i18n: I18n,
    session_use_flashrom: bool,
    cached_backend: BackendResolution,
    cached_install_hint: Option<InstallHint>,

    devices: Vec<DevicePorts>,
    selected_device_idx: usize,
    device_ping: Option<PingInfo>,
    has_isolation: bool,
    last_isol: Option<bool>,
    last_actual_freq_hz: Option<u32>,
    mock_mode: Option<MockMode>,

    selected_chip: Option<SelectedChip>,
    selected_file: Option<PathBuf>,
    file_checksums: Option<FileChecksums>,
    file_hash_gen: u64,
    file_hash_rx: Option<Receiver<(u64, Result<FileChecksums, String>)>>,
    dump_checksums: Option<FileChecksums>,
    verify_after_write: bool,
    copied_tag: Option<(String, std::time::Instant)>,

    active_voltage: Voltage,
    status: TaskStatus,
    active_op: Option<OpContext>,
    worker_rx: Option<Receiver<WorkerEvent>>,
    cancel_flag: Option<Arc<AtomicBool>>,

    log_expanded: bool,
    log_lines: Vec<String>,

    modal: Option<ModalState>,
    show_settings: bool,
    custom_fp_input: String,
    custom_fr_input: String,
    settings_probe_speed: String,
    settings_suppress_prompt: bool,
    settings_error: Option<String>,

    test_board_disconnected: bool,
    test_active: Option<(Voltage, std::time::Instant)>,

    chip_file_row_key: u64,
    chip_file_min_inner_h: f32,
}

impl PicoProgrammerApp {
    fn new(cc: &eframe::CreationContext<'_>, initial_mock: Option<MockMode>) -> Self {
        install_fonts(&cc.egui_ctx);
        apply_theme(&cc.egui_ctx);

        let config = Config::load().unwrap_or_default();
        let i18n = I18n::new(config.language.as_deref());
        let custom_fp_input = config
            .custom_flashprog_path
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let custom_fr_input = config
            .custom_flashrom_path
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();

        let cached_backend = resolve_backend(&config, false);
        let cached_install_hint = detect_linux_install_hint();
        let settings_probe_speed = config.probe_speed.clone();
        let settings_suppress_prompt = config.suppress_flashprog_prompt;

        let mut app = Self {
            config,
            i18n,
            session_use_flashrom: false,
            cached_backend,
            cached_install_hint,
            devices: Vec::new(),
            selected_device_idx: 0,
            device_ping: None,
            has_isolation: false,
            last_isol: None,
            last_actual_freq_hz: None,
            mock_mode: initial_mock,
            selected_chip: None,
            selected_file: None,
            file_checksums: None,
            file_hash_gen: 0,
            file_hash_rx: None,
            dump_checksums: None,
            verify_after_write: true,
            copied_tag: None,
            active_voltage: Voltage::Off,
            status: TaskStatus::Idle,
            active_op: None,
            worker_rx: None,
            cancel_flag: None,
            log_expanded: false,
            log_lines: Vec::new(),
            modal: None,
            show_settings: false,
            custom_fp_input,
            custom_fr_input,
            settings_probe_speed,
            settings_suppress_prompt,
            settings_error: None,
            test_board_disconnected: false,
            test_active: None,
            chip_file_row_key: 0,
            chip_file_min_inner_h: 0.0,
        };

        app.refresh_devices();
        // While developing without hardware on hand, default to a fast 128 KB dummy chip
        // (1.8 V miss -> warning dialog -> 3.3 V -> M25P10) when no USB programmer is found.
        if app.mock_mode.is_none() && app.devices.is_empty() {
            app.mock_mode = Some(MockMode::V33);
            app.device_ping = Some(PingInfo {
                hw: "DUMMY".to_string(),
                fw: MockMode::V33.name().to_string(),
            });
            app.has_isolation = true;
            app.last_isol = Some(false);
            app.push_log(app.i18n.fmt("cli.mock_notice", &[("name", MockMode::V33.name())]));
        } else if let Some(mode) = initial_mock {
            app.has_isolation = true;
            app.last_isol = Some(false);
            app.push_log(app.i18n.fmt("cli.mock_notice", &[("name", mode.name())]));
        }
        app.check_backend_on_startup();
        app
    }

    fn is_busy(&self) -> bool {
        self.worker_rx.is_some()
    }

    fn push_log(&mut self, line: impl Into<String>) {
        self.log_lines.push(line.into());
        if self.log_lines.len() > 2000 {
            let drain = self.log_lines.len() - 2000;
            self.log_lines.drain(0..drain);
        }
    }

    fn save_config(&mut self) {
        if let Err(e) = self.config.save() {
            self.push_log(format!("config save error: {e}"));
        }
    }

    fn refresh_devices(&mut self) {
        self.devices = enumerate_devices();
        if self.selected_device_idx >= self.devices.len() {
            self.selected_device_idx = 0;
        }
        self.device_ping = None;
        self.has_isolation = false;
        self.last_isol = None;
        self.last_actual_freq_hz = None;

        if let Some(mode) = self.mock_mode {
            self.device_ping = Some(PingInfo {
                hw: "DUMMY".to_string(),
                fw: mode.name().to_string(),
            });
            self.has_isolation = true;
            self.last_isol = Some(self.test_active.is_some());
            return;
        }

        if let Some(dev) = self.devices.get(self.selected_device_idx)
            && let Ok(mut client) = SerialControlClient::open(&dev.ctrl_port)
        {
            if let Ok(ping) = client.ping() {
                self.device_ping = Some(ping);
            }
            if let Ok(st) = client.status() {
                self.has_isolation = st.has_isolation_support();
                self.last_isol = st.isolated;
                self.active_voltage = st.active;
                if st.freq_hz > 0 {
                    self.last_actual_freq_hz = Some(st.freq_hz);
                }
            }
        }
    }

    fn mock_backing_path(mode: MockMode) -> Option<PathBuf> {
        match mode {
            MockMode::None => None,
            _ => Some(
                std::env::temp_dir()
                    .join(format!("pico-programmer-{}.bin", mode.name().to_ascii_lowercase())),
            ),
        }
    }

    fn current_target(&self) -> Option<ProgrammerTarget> {
        if let Some(mode) = self.mock_mode {
            return Some(ProgrammerTarget::Mock {
                mode,
                backing_image: Self::mock_backing_path(mode),
            });
        }
        self.devices
            .get(self.selected_device_idx)
            .cloned()
            .map(ProgrammerTarget::Hardware)
    }

    fn refresh_backend_cache(&mut self) {
        self.cached_backend = resolve_backend(&self.config, self.session_use_flashrom);
    }

    fn open_settings(&mut self) {
        self.settings_probe_speed = self.config.probe_speed.clone();
        self.settings_suppress_prompt = self.config.suppress_flashprog_prompt;
        self.custom_fp_input = self
            .config
            .custom_flashprog_path
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.custom_fr_input = self
            .config
            .custom_flashrom_path
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.settings_error = None;
        self.show_settings = true;
    }

    fn check_backend_on_startup(&mut self) {
        self.refresh_backend_cache();
        if let BackendResolution::PromptInstallFlashprog { flashrom_available } =
            self.cached_backend.clone()
        {
            self.modal = Some(ModalState::MissingFlashprog {
                flashrom_available,
                pending_action: PendingAction::None,
            });
        }
    }

    fn ensure_backend(&mut self, pending_action: PendingAction) -> Option<BackendBinary> {
        self.refresh_backend_cache();
        match self.cached_backend.clone() {
            BackendResolution::Ready {
                binary,
                is_fallback,
            } => {
                if is_fallback {
                    self.push_log(self.i18n.t("cli.using_fallback_flashrom").to_string());
                }
                Some(binary)
            }
            BackendResolution::PromptInstallFlashprog { flashrom_available } => {
                self.modal = Some(ModalState::MissingFlashprog {
                    flashrom_available,
                    pending_action,
                });
                None
            }
            BackendResolution::MissingBoth => {
                self.modal = Some(ModalState::Error {
                    title_key: "status.error",
                    message: self.i18n.t("errors.no_backend").to_string(),
                });
                None
            }
            BackendResolution::MissingSelected { kind } => {
                let msg = self
                    .i18n
                    .fmt("errors.backend_missing", &[("backend", kind.display_name())]);
                self.modal = Some(ModalState::Error {
                    title_key: "status.error",
                    message: msg,
                });
                None
            }
        }
    }

    fn ensure_selected_chip_matches_target(&mut self) -> Option<(SelectedChip, ProgrammerTarget)> {
        let selected = self.selected_chip.clone()?;
        let target = self.current_target()?;
        if selected.device_serial != target.serial() {
            let msg = self.i18n.fmt(
                "errors.device_changed",
                &[
                    ("expected", &selected.device_serial),
                    ("actual", target.serial()),
                ],
            );
            self.reset_selected_chip();
            self.status = TaskStatus::Error {
                badge_key: "result.badge_error",
                summary: msg.clone(),
            };
            self.push_log(msg.clone());
            self.modal = Some(ModalState::Error {
                title_key: "status.error",
                message: msg,
            });
            return None;
        }
        Some((selected, target))
    }

    fn reset_selected_chip(&mut self) {
        self.selected_chip = None;
        self.dump_checksums = None;
        self.recompute_file_checksums();
    }

    fn set_selected_file(&mut self, ctx: &egui::Context, path: Option<PathBuf>) {
        self.file_hash_gen = self.file_hash_gen.wrapping_add(1);
        let hash_gen = self.file_hash_gen;
        self.selected_file = path.clone();
        self.file_checksums = None;
        self.file_hash_rx = None;

        let Some(path) = path else {
            return;
        };
        let chip_size = self.selected_chip.as_ref().and_then(|c| c.info.size_bytes);
        let (tx, rx) = mpsc::channel();
        let ctx_bg = ctx.clone();
        thread::spawn(move || {
            let res = compute_checksums(&path, chip_size).map_err(|e| e.to_string());
            let _ = tx.send((hash_gen, res));
            ctx_bg.request_repaint();
        });
        self.file_hash_rx = Some(rx);
    }

    /// Updates full-chip `0xFF`-padded Dediprog checksums in O(1) without re-reading disk.
    fn recompute_file_checksums(&mut self) {
        let chip_size = self.selected_chip.as_ref().and_then(|c| c.info.size_bytes);
        if let Some(cs) = &self.file_checksums {
            self.file_checksums = Some(cs.with_chip_size(chip_size));
        }
    }

    fn validate_file_for_chip(&mut self, path: &PathBuf) -> Option<u64> {
        let file_size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        if file_size == 0 {
            self.modal = Some(ModalState::SizeError {
                title_key: "dialog.size_mismatch.title",
                message: self.i18n.t("dialog.size_mismatch.empty_body").to_string(),
            });
            return None;
        }
        if let Some(chip) = &self.selected_chip
            && let Some(chip_size) = chip.info.size_bytes
            && file_size > chip_size
        {
            self.modal = Some(ModalState::SizeError {
                title_key: "dialog.size_mismatch.title",
                message: self.i18n.fmt(
                    "dialog.size_mismatch.too_large_body",
                    &[
                        ("file_size", &file_size.to_string()),
                        ("chip", &chip.info.name),
                        ("chip_size", &chip_size.to_string()),
                    ],
                ),
            });
            return None;
        }
        Some(file_size)
    }

    fn pick_or_get_selected_file(&mut self, ctx: &egui::Context) -> Option<PathBuf> {
        if let Some(p) = &self.selected_file
            && p.is_file()
        {
            return Some(p.clone());
        }
        let picked = rfd::FileDialog::new()
            .add_filter("Binary", &["bin", "rom"])
            .pick_file()?;
        self.set_selected_file(ctx, Some(picked.clone()));
        Some(picked)
    }

    fn open_control(target: &ProgrammerTarget) -> Result<Box<dyn ControlClient>, String> {
        match target {
            ProgrammerTarget::Hardware(ports) => SerialControlClient::open(&ports.ctrl_port)
                .map(|c| Box::new(c) as Box<dyn ControlClient>)
                .map_err(|e| e.to_string()),
            ProgrammerTarget::Mock { .. } => Ok(Box::new(MockControlClient::default())),
        }
    }

    fn start_detect_1v8(&mut self, ctx: &egui::Context) {
        if self.is_busy() {
            return;
        }
        let Some(target) = self.current_target() else {
            self.modal = Some(ModalState::Error {
                title_key: "status.error",
                message: self.i18n.t("errors.no_device").to_string(),
            });
            return;
        };
        let Some(backend) = self.ensure_backend(PendingAction::Detect) else {
            return;
        };

        self.test_active = None;
        self.reset_selected_chip();
        self.active_voltage = Voltage::V18;
        self.status = TaskStatus::Running {
            label_key: "status.detecting_1v8",
            batch_step: None,
            percent: None,
        };
        self.push_log(self.i18n.t("status.detecting_1v8").to_string());

        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let probe_speed = self.config.probe_speed.clone();
        let i18n_bg = self.i18n.clone();
        let ctx_bg = ctx.clone();

        thread::spawn(move || {
            let res = (|| {
                let mut ctrl = Self::open_control(&target).map_err(OpError::plain)?;
                detect_step_1v8(
                    &backend,
                    &target,
                    ctrl.as_mut(),
                    &probe_speed,
                    cancel_bg,
                    |line| {
                        let _ = tx.send(WorkerEvent::Log(line.to_string()));
                        ctx_bg.request_repaint();
                    },
                )
                .map_err(|e| OpError::from_session(&i18n_bg, e))
            })();
            let _ = tx.send(WorkerEvent::DetectDone(res));
            ctx_bg.request_repaint();
        });

        self.worker_rx = Some(rx);
        self.cancel_flag = Some(cancel);
    }

    fn start_detect_3v3(&mut self, ctx: &egui::Context) {
        if self.is_busy() {
            return;
        }
        let Some(target) = self.current_target() else {
            return;
        };
        let Some(backend) = self.ensure_backend(PendingAction::None) else {
            return;
        };

        self.test_active = None;
        self.active_voltage = Voltage::V33;
        self.status = TaskStatus::Running {
            label_key: "status.detecting_3v3",
            batch_step: None,
            percent: None,
        };
        self.push_log(self.i18n.t("status.detecting_3v3").to_string());

        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let probe_speed = self.config.probe_speed.clone();
        let i18n_bg = self.i18n.clone();
        let ctx_bg = ctx.clone();

        thread::spawn(move || {
            let res = (|| {
                let mut ctrl = Self::open_control(&target).map_err(OpError::plain)?;
                detect_step_3v3(
                    &backend,
                    &target,
                    ctrl.as_mut(),
                    &probe_speed,
                    cancel_bg,
                    |line| {
                        let _ = tx.send(WorkerEvent::Log(line.to_string()));
                        ctx_bg.request_repaint();
                    },
                )
                .map_err(|e| OpError::from_session(&i18n_bg, e))
            })();
            let _ = tx.send(WorkerEvent::DetectDone(res));
            ctx_bg.request_repaint();
        });

        self.worker_rx = Some(rx);
        self.cancel_flag = Some(cancel);
    }

    fn start_query_size(&mut self, ctx: &egui::Context, selected: SelectedChip) {
        let Some(target) = self.current_target() else {
            return;
        };
        let Some(backend) = self.ensure_backend(PendingAction::None) else {
            return;
        };

        self.test_active = None;
        self.active_voltage = selected.voltage;
        self.status = TaskStatus::Running {
            label_key: "gui.querying_size",
            batch_step: None,
            percent: None,
        };
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let probe_speed = self.config.probe_speed.clone();
        let i18n_bg = self.i18n.clone();
        let ctx_bg = ctx.clone();

        thread::spawn(move || {
            let res = (|| {
                let mut ctrl = Self::open_control(&target).map_err(OpError::plain)?;
                query_flash_size(
                    &backend,
                    &target,
                    ctrl.as_mut(),
                    selected.voltage,
                    &selected.info.name,
                    &probe_speed,
                    cancel_bg,
                    |line| {
                        let _ = tx.send(WorkerEvent::Log(line.to_string()));
                        ctx_bg.request_repaint();
                    },
                )
                .map_err(|e| OpError::from_session(&i18n_bg, e))
            })();
            let _ = tx.send(WorkerEvent::SizeDone(res));
            ctx_bg.request_repaint();
        });

        self.worker_rx = Some(rx);
        self.cancel_flag = Some(cancel);
    }

    fn start_read(&mut self, ctx: &egui::Context, path: PathBuf) {
        let Some((selected, target)) = self.ensure_selected_chip_matches_target() else {
            return;
        };
        let Some(backend) = self.ensure_backend(PendingAction::None) else {
            return;
        };

        self.test_active = None;
        self.active_voltage = selected.voltage;
        self.dump_checksums = None;
        self.active_op = Some(OpContext {
            target_name: file_display_name(&path),
            file_size: None,
            chip_size: selected.info.size_bytes,
            with_verify: false,
        });
        self.status = TaskStatus::Running {
            label_key: "status.reading",
            batch_step: None,
            percent: Some(0.0),
        };
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let speed = self.config.spi_speed.clone();
        let i18n_bg = self.i18n.clone();
        let ctx_bg = ctx.clone();

        thread::spawn(move || {
            let res = (|| {
                let mut ctrl = Self::open_control(&target).map_err(OpError::plain)?;
                let stats = read_flash(
                    &backend,
                    &target,
                    ctrl.as_mut(),
                    &selected,
                    &path,
                    &speed,
                    cancel_bg,
                    |ev| {
                        let _ = tx.send(WorkerEvent::Progress(ev));
                        ctx_bg.request_repaint();
                    },
                    |line| {
                        let _ = tx.send(WorkerEvent::Log(line.to_string()));
                        ctx_bg.request_repaint();
                    },
                )
                .map_err(|e| OpError::from_session(&i18n_bg, e))?;
                let cksum = compute_checksums(&path, selected.info.size_bytes).ok();
                Ok((stats, cksum))
            })();
            let _ = tx.send(WorkerEvent::OpDone {
                op: OpKind::Read,
                result: res,
            });
            ctx_bg.request_repaint();
        });

        self.worker_rx = Some(rx);
        self.cancel_flag = Some(cancel);
    }

    fn start_prog(&mut self, ctx: &egui::Context, path: PathBuf) {
        let Some((selected, target)) = self.ensure_selected_chip_matches_target() else {
            return;
        };
        let Some(backend) = self.ensure_backend(PendingAction::None) else {
            return;
        };

        self.test_active = None;
        let fsize = std::fs::metadata(&path).ok().map(|m| m.len());
        self.active_voltage = selected.voltage;
        self.active_op = Some(OpContext {
            target_name: file_display_name(&path),
            file_size: fsize,
            chip_size: selected.info.size_bytes,
            with_verify: self.verify_after_write,
        });
        self.status = TaskStatus::Running {
            label_key: "status.writing",
            batch_step: None,
            percent: Some(0.0),
        };
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let speed = self.config.spi_speed.clone();
        let verify = self.verify_after_write;
        let i18n_bg = self.i18n.clone();
        let ctx_bg = ctx.clone();

        thread::spawn(move || {
            let res = (|| {
                let mut ctrl = Self::open_control(&target).map_err(OpError::plain)?;
                let stats = prog_flash(
                    &backend,
                    &target,
                    ctrl.as_mut(),
                    &selected,
                    &path,
                    verify,
                    &speed,
                    cancel_bg,
                    |ev| {
                        let _ = tx.send(WorkerEvent::Progress(ev));
                        ctx_bg.request_repaint();
                    },
                    |line| {
                        let _ = tx.send(WorkerEvent::Log(line.to_string()));
                        ctx_bg.request_repaint();
                    },
                )
                .map_err(|e| OpError::from_session(&i18n_bg, e))?;
                Ok((stats, None))
            })();
            let _ = tx.send(WorkerEvent::OpDone {
                op: OpKind::Prog,
                result: res,
            });
            ctx_bg.request_repaint();
        });

        self.worker_rx = Some(rx);
        self.cancel_flag = Some(cancel);
    }

    fn start_verify(&mut self, ctx: &egui::Context, path: PathBuf) {
        let Some((selected, target)) = self.ensure_selected_chip_matches_target() else {
            return;
        };
        let Some(backend) = self.ensure_backend(PendingAction::None) else {
            return;
        };

        self.test_active = None;
        let fsize = std::fs::metadata(&path).ok().map(|m| m.len());
        self.active_voltage = selected.voltage;
        self.active_op = Some(OpContext {
            target_name: file_display_name(&path),
            file_size: fsize,
            chip_size: selected.info.size_bytes,
            with_verify: false,
        });
        self.status = TaskStatus::Running {
            label_key: "status.verifying",
            batch_step: None,
            percent: Some(0.0),
        };
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let speed = self.config.spi_speed.clone();
        let i18n_bg = self.i18n.clone();
        let ctx_bg = ctx.clone();

        thread::spawn(move || {
            let res = (|| {
                let mut ctrl = Self::open_control(&target).map_err(OpError::plain)?;
                let stats = verify_flash(
                    &backend,
                    &target,
                    ctrl.as_mut(),
                    &selected,
                    &path,
                    &speed,
                    cancel_bg,
                    |ev| {
                        let _ = tx.send(WorkerEvent::Progress(ev));
                        ctx_bg.request_repaint();
                    },
                    |line| {
                        let _ = tx.send(WorkerEvent::Log(line.to_string()));
                        ctx_bg.request_repaint();
                    },
                )
                .map_err(|e| OpError::from_session(&i18n_bg, e))?;
                Ok((stats, None))
            })();
            let _ = tx.send(WorkerEvent::OpDone {
                op: OpKind::Verify,
                result: res,
            });
            ctx_bg.request_repaint();
        });

        self.worker_rx = Some(rx);
        self.cancel_flag = Some(cancel);
    }

    fn start_batch(&mut self, ctx: &egui::Context, path: PathBuf) {
        let Some((selected, target)) = self.ensure_selected_chip_matches_target() else {
            return;
        };
        let Some(backend) = self.ensure_backend(PendingAction::None) else {
            return;
        };

        self.test_active = None;
        let fsize = std::fs::metadata(&path).ok().map(|m| m.len());
        self.active_voltage = selected.voltage;
        self.dump_checksums = None;
        self.active_op = Some(OpContext {
            target_name: file_display_name(&path),
            file_size: fsize,
            chip_size: selected.info.size_bytes,
            with_verify: true,
        });
        self.status = TaskStatus::Running {
            label_key: "status.erasing",
            batch_step: Some((1, 3)),
            percent: Some(0.0),
        };
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let speed = self.config.spi_speed.clone();
        let i18n_bg = self.i18n.clone();
        let ctx_bg = ctx.clone();

        thread::spawn(move || {
            let res = (|| {
                let mut ctrl = Self::open_control(&target).map_err(OpError::plain)?;
                let stats = batch_flash(
                    &backend,
                    &target,
                    ctrl.as_mut(),
                    &selected,
                    &path,
                    &speed,
                    cancel_bg,
                    |bp| {
                        let _ = tx.send(WorkerEvent::BatchProgress(bp));
                        ctx_bg.request_repaint();
                    },
                    |line| {
                        let _ = tx.send(WorkerEvent::Log(line.to_string()));
                        ctx_bg.request_repaint();
                    },
                )
                .map_err(|e| OpError::from_session(&i18n_bg, e))?;
                Ok((stats, None))
            })();
            let _ = tx.send(WorkerEvent::OpDone {
                op: OpKind::Batch,
                result: res,
            });
            ctx_bg.request_repaint();
        });

        self.worker_rx = Some(rx);
        self.cancel_flag = Some(cancel);
    }

    fn start_erase(&mut self, ctx: &egui::Context) {
        let Some((selected, target)) = self.ensure_selected_chip_matches_target() else {
            return;
        };
        let Some(backend) = self.ensure_backend(PendingAction::None) else {
            return;
        };

        self.test_active = None;
        self.active_voltage = selected.voltage;
        self.dump_checksums = None;
        self.active_op = Some(OpContext {
            target_name: selected.info.name.clone(),
            file_size: None,
            chip_size: selected.info.size_bytes,
            with_verify: false,
        });
        self.status = TaskStatus::Running {
            label_key: "status.erasing",
            batch_step: None,
            percent: Some(0.0),
        };
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let speed = self.config.spi_speed.clone();
        let i18n_bg = self.i18n.clone();
        let ctx_bg = ctx.clone();

        thread::spawn(move || {
            let res = (|| {
                let mut ctrl = Self::open_control(&target).map_err(OpError::plain)?;
                let stats = erase_flash(
                    &backend,
                    &target,
                    ctrl.as_mut(),
                    &selected,
                    &speed,
                    cancel_bg,
                    |ev| {
                        let _ = tx.send(WorkerEvent::Progress(ev));
                        ctx_bg.request_repaint();
                    },
                    |line| {
                        let _ = tx.send(WorkerEvent::Log(line.to_string()));
                        ctx_bg.request_repaint();
                    },
                )
                .map_err(|e| OpError::from_session(&i18n_bg, e))?;
                Ok((stats, None))
            })();
            let _ = tx.send(WorkerEvent::OpDone {
                op: OpKind::Erase,
                result: res,
            });
            ctx_bg.request_repaint();
        });

        self.worker_rx = Some(rx);
        self.cancel_flag = Some(cancel);
    }

    fn request_cancel(&mut self) {
        if let Some(flag) = &self.cancel_flag {
            flag.store(true, Ordering::Relaxed);
        }
        // PowerGuard in the worker thread cleanly sends `off` on CDC 1 right after
        // killing the subprocess, avoiding concurrent double-open on exclusive Windows COM ports.
    }

    fn send_force_off(&mut self) {
        if self.is_busy() {
            return;
        }
        self.test_active = None;
        match self.current_target() {
            Some(ProgrammerTarget::Hardware(ports)) => match SerialControlClient::open(&ports.ctrl_port) {
                Ok(mut ctrl) => match ctrl.off() {
                    Ok(()) => {
                        self.active_voltage = Voltage::Off;
                        if let Ok(st) = ctrl.status() {
                            self.has_isolation = st.has_isolation_support();
                            self.last_isol = st.isolated;
                        } else {
                            self.last_isol = Some(false);
                        }
                        self.push_log(self.i18n.t("cli.power_off_ok").to_string());
                    }
                    Err(e) => {
                        self.push_log(self.i18n.fmt("errors.control_error", &[("msg", &e.to_string())]));
                    }
                },
                Err(e) => {
                    self.push_log(self.i18n.fmt("errors.control_error", &[("msg", &e.to_string())]));
                }
            },
            Some(ProgrammerTarget::Mock { .. }) => {
                self.active_voltage = Voltage::Off;
                self.last_isol = Some(false);
                self.push_log(self.i18n.t("cli.power_off_ok").to_string());
            }
            None => {}
        }
    }

    fn start_test_mode(&mut self, voltage: Voltage) {
        if self.is_busy() || !self.test_board_disconnected {
            return;
        }
        match self.current_target() {
            Some(ProgrammerTarget::Hardware(ports)) => match SerialControlClient::open(&ports.ctrl_port) {
                Ok(mut ctrl) => match ctrl.test_mode(voltage) {
                    Ok(st) => {
                        self.active_voltage = st.active;
                        self.has_isolation = st.has_isolation_support();
                        self.last_isol = st.isolated;
                        self.test_active = Some((voltage, std::time::Instant::now()));
                        self.push_log(self.i18n.fmt(
                            "gui.test_active_log",
                            &[("voltage", self.i18n.t(voltage.label_key()))],
                        ));
                    }
                    Err(ControlError::PowerOnAborted) => {
                        self.active_voltage = Voltage::Off;
                        self.test_active = None;
                        self.push_log(self.i18n.t("errors.power_on_aborted").to_string());
                    }
                    Err(e) => {
                        self.push_log(self.i18n.fmt("errors.control_error", &[("msg", &e.to_string())]));
                    }
                },
                Err(e) => {
                    self.push_log(self.i18n.fmt("errors.control_error", &[("msg", &e.to_string())]));
                }
            },
            Some(ProgrammerTarget::Mock { .. }) => {
                self.active_voltage = voltage;
                self.last_isol = Some(true);
                self.test_active = Some((voltage, std::time::Instant::now()));
                self.push_log(self.i18n.fmt(
                    "gui.test_active_log",
                    &[("voltage", self.i18n.t(voltage.label_key()))],
                ));
            }
            None => {}
        }
    }

    fn stop_test_mode(&mut self) {
        if self.is_busy() {
            return;
        }
        self.test_active = None;
        match self.current_target() {
            Some(ProgrammerTarget::Hardware(ports)) => {
                if let Ok(mut ctrl) = SerialControlClient::open(&ports.ctrl_port) {
                    if let Ok(st) = ctrl.test_off() {
                        self.active_voltage = st.active;
                        self.last_isol = st.isolated;
                    } else {
                        self.active_voltage = Voltage::Off;
                    }
                }
            }
            Some(ProgrammerTarget::Mock { .. }) => {
                self.active_voltage = Voltage::Off;
                self.last_isol = Some(false);
            }
            None => {}
        }
        self.push_log(self.i18n.t("gui.test_stopped_log").to_string());
    }

    fn launch_linux_install(&mut self, ctx: &egui::Context) {
        let Some(hint) = self.cached_install_hint.clone() else {
            self.push_log(self.i18n.t("gui.install_no_pm").to_string());
            return;
        };
        let cmd_display = hint.command_display.clone();
        self.push_log(format!(
            "{}: {cmd_display}",
            self.i18n.t("gui.install_hint_prefix")
        ));

        let (tx, rx) = mpsc::channel();
        let ctx_bg = ctx.clone();
        thread::spawn(move || {
            let status = Command::new("pkexec").args(&hint.command).status();
            let msg = match status {
                Ok(st) if st.success() => format!("installed: {cmd_display}"),
                Ok(st) => format!("installer exited ({st}) — try: {cmd_display}"),
                Err(_) => format!("pkexec unavailable — run manually: {cmd_display}"),
            };
            let _ = tx.send(WorkerEvent::InstallFinished(msg));
            ctx_bg.request_repaint();
        });

        self.status = TaskStatus::Running {
            label_key: "gui.install_started",
            batch_step: None,
            percent: None,
        };
        self.worker_rx = Some(rx);
    }

    fn poll_worker(&mut self, ctx: &egui::Context) {
        // Poll background file checksum computation without blocking the UI thread.
        if let Some(rx) = &self.file_hash_rx
            && let Ok((hash_gen, res)) = rx.try_recv()
        {
            self.file_hash_rx = None;
            if hash_gen == self.file_hash_gen {
                match res {
                    Ok(cs) => {
                        let chip_size = self.selected_chip.as_ref().and_then(|c| c.info.size_bytes);
                        self.file_checksums = Some(cs.with_chip_size(chip_size));
                    }
                    Err(e) => {
                        self.file_checksums = None;
                        self.push_log(format!("checksum error: {e}"));
                    }
                }
            }
            ctx.request_repaint();
        }

        // Keep the 30 s multimeter test countdown live only when no operation is active.
        if !self.is_busy()
            && let Some((_, started)) = self.test_active
        {
            if started.elapsed().as_secs() >= TEST_HOLD_TIMEOUT_SECS {
                self.test_active = None;
                self.active_voltage = Voltage::Off;
                self.last_isol = Some(false);
                self.push_log(self.i18n.t("gui.test_stopped_log").to_string());
            } else {
                ctx.request_repaint_after(std::time::Duration::from_millis(250));
            }
        }

        let mut finished = false;
        let mut events = Vec::new();
        if let Some(rx) = &self.worker_rx {
            while let Ok(ev) = rx.try_recv() {
                events.push(ev);
            }
        }

        for ev in events {
            match ev {
                WorkerEvent::Log(line) => self.push_log(line),
                WorkerEvent::Progress(p) => {
                    let key = match p.stage {
                        Stage::Probing => "status.detecting_1v8",
                        Stage::Reading => "status.reading",
                        Stage::Erasing => "status.erasing",
                        Stage::Writing => "status.writing",
                        Stage::Verifying => "status.verifying",
                    };
                    self.status = TaskStatus::Running {
                        label_key: key,
                        batch_step: None,
                        percent: Some((p.percent as f32) / 100.0),
                    };
                }
                WorkerEvent::BatchProgress(bp) => {
                    let key = match bp.event.stage {
                        Stage::Probing => "status.detecting_1v8",
                        Stage::Reading => "status.reading",
                        Stage::Erasing => "status.erasing",
                        Stage::Writing => "status.writing",
                        Stage::Verifying => "status.verifying",
                    };
                    self.status = TaskStatus::Running {
                        label_key: key,
                        batch_step: Some((bp.step, bp.total_steps)),
                        percent: Some((bp.event.percent as f32) / 100.0),
                    };
                }
                WorkerEvent::DetectDone(res) => {
                    finished = true;
                    self.active_voltage = Voltage::Off;
                    if self.has_isolation {
                        self.last_isol = Some(false);
                    }
                    match res {
                        Ok(DetectOutcome::Found { voltage, chips }) => {
                            self.status = TaskStatus::Idle;
                            self.modal = Some(ModalState::SelectChip {
                                voltage,
                                chips,
                                selected_idx: 0,
                            });
                        }
                        Ok(DetectOutcome::Need3v3Confirm) => {
                            self.status = TaskStatus::Idle;
                            self.modal = Some(ModalState::Warn3v3);
                        }
                        Ok(DetectOutcome::NotFound) => {
                            self.status = TaskStatus::Error {
                                badge_key: "result.badge_detect_fail",
                                summary: self.i18n.t("result.detect_not_found").to_string(),
                            };
                            self.modal = Some(ModalState::Error {
                                title_key: "status.error",
                                message: self.i18n.t("chip.not_found").to_string(),
                            });
                        }
                        Ok(DetectOutcome::Cancelled) => {
                            self.status = TaskStatus::Cancelled(
                                self.i18n.fmt("result.cancelled", &[("op", "Detect")]),
                            );
                        }
                        Err(err) => {
                            if err.power_rejected {
                                self.reset_selected_chip();
                            }
                            self.status = TaskStatus::Error {
                                badge_key: "result.badge_detect_fail",
                                summary: self
                                    .i18n
                                    .fmt("result.failed", &[("op", "Detect"), ("msg", &err.message)]),
                            };
                            self.push_log(err.message.clone());
                            self.modal = Some(ModalState::Error {
                                title_key: "status.error",
                                message: err.message,
                            });
                        }
                    }
                }
                WorkerEvent::SizeDone(res) => {
                    finished = true;
                    self.active_voltage = Voltage::Off;
                    if self.has_isolation {
                        self.last_isol = Some(false);
                    }
                    match res {
                        Ok(Some(bytes)) => {
                            if let Some(chip) = &mut self.selected_chip {
                                chip.info.size_bytes = Some(bytes);
                                let chip_name = chip.info.name.clone();
                                let voltage_lbl = self.i18n.t(chip.voltage.label_key()).to_owned();
                                self.status = TaskStatus::Done {
                                    badge_key: "result.badge_detect_ok",
                                    summary: self.i18n.fmt(
                                        "result.detect_ok",
                                        &[
                                            ("chip", &chip_name),
                                            ("size", &format_size(Some(bytes))),
                                            ("voltage", &voltage_lbl),
                                        ],
                                    ),
                                };
                            } else {
                                self.status = TaskStatus::Idle;
                            }
                            self.recompute_file_checksums();
                        }
                        Ok(None) => {
                            let msg = self.i18n.t("errors.invalid_size").to_string();
                            self.reset_selected_chip();
                            self.status = TaskStatus::Error {
                                badge_key: "result.badge_detect_fail",
                                summary: msg.clone(),
                            };
                            self.push_log(msg.clone());
                            self.modal = Some(ModalState::Error {
                                title_key: "status.error",
                                message: msg,
                            });
                        }
                        Err(err) => {
                            self.reset_selected_chip();
                            self.status = TaskStatus::Error {
                                badge_key: "result.badge_detect_fail",
                                summary: self.i18n.fmt(
                                    "result.failed",
                                    &[("op", "Size"), ("msg", &err.message)],
                                ),
                            };
                            self.push_log(err.message.clone());
                            self.modal = Some(ModalState::Error {
                                title_key: "status.error",
                                message: err.message,
                            });
                        }
                    }
                }
                WorkerEvent::OpDone { op, result } => {
                    finished = true;
                    self.active_voltage = Voltage::Off;
                    let op_ctx = self.active_op.take();
                    let was_cancelled = self
                        .cancel_flag
                        .as_ref()
                        .is_some_and(|f| f.load(Ordering::Relaxed));
                    let op_name = op_kind_label(op);
                    match result {
                        Ok((stats, dump_cksum)) => {
                            if let Some(ck) = dump_cksum {
                                self.dump_checksums = Some(ck);
                            }
                            if stats.actual_freq_hz.is_some() {
                                self.last_actual_freq_hz = stats.actual_freq_hz;
                            }
                            if stats.post_status_isolated.is_some() {
                                self.has_isolation = true;
                                self.last_isol = stats.post_status_isolated;
                            } else if self.has_isolation {
                                self.last_isol = Some(false);
                            }
                            match op {
                                OpKind::Erase => self.push_log("Erase complete."),
                                OpKind::Verify => self.push_log("Verify complete (VERIFIED)."),
                                OpKind::Batch => self.push_log("Batch complete (Erase -> Program -> Verify)."),
                                _ => {}
                            }
                            let secs = format!("{:.1}", stats.duration.as_secs_f64());
                            let sec_unit = if self.i18n.active_code() == "ru" { "с" } else { "s" };
                            let timing = if let Some(rate) = stats.format_throughput() {
                                format!("{secs} {sec_unit} · {rate}")
                            } else {
                                format!("{secs} {sec_unit}")
                            };
                            let (badge_key, summary) =
                                format_op_success(&self.i18n, op, op_ctx.as_ref(), &timing);
                            self.push_log(summary.clone());
                            if let Some(hz) = stats.actual_freq_hz {
                                self.push_log(
                                    self.i18n
                                        .fmt("gui.freq_actual", &[("freq", &format_freq_mhz(hz))]),
                                );
                            }
                            if stats.safe_off_warning {
                                let warn = self.i18n.t("errors.safe_off_warning").to_string();
                                self.push_log(warn.clone());
                                self.modal = Some(ModalState::Error {
                                    title_key: "status.error",
                                    message: warn,
                                });
                            }
                            self.status = TaskStatus::Done { badge_key, summary };
                        }
                        Err(_) if was_cancelled => {
                            if self.has_isolation {
                                self.last_isol = Some(false);
                            }
                            let msg = self.i18n.fmt("result.cancelled", &[("op", op_name)]);
                            self.status = TaskStatus::Cancelled(msg);
                            self.push_log(self.i18n.t("errors.cancelled").to_string());
                        }
                        Err(err) => {
                            if self.has_isolation {
                                self.last_isol = Some(false);
                            }
                            if err.power_rejected {
                                self.reset_selected_chip();
                            }
                            let (badge_key, title_key, summary) =
                                if op == OpKind::Verify && err.verify_mismatch {
                                    let msg = format_verify_mismatch(&self.i18n, op_ctx.as_ref());
                                    (
                                        "result.badge_verify_fail",
                                        "result.verify_mismatch_title",
                                        msg,
                                    )
                                } else {
                                    (
                                        "result.badge_error",
                                        "status.error",
                                        self.i18n.fmt(
                                            "result.failed",
                                            &[("op", op_name), ("msg", &err.message)],
                                        ),
                                    )
                                };
                            self.status = TaskStatus::Error {
                                badge_key,
                                summary: summary.clone(),
                            };
                            self.push_log(summary.clone());
                            let modal_msg = if op == OpKind::Verify && err.verify_mismatch {
                                format!("{summary}\n\n{}", err.message)
                            } else {
                                err.message
                            };
                            self.modal = Some(ModalState::Error {
                                title_key,
                                message: modal_msg,
                            });
                        }
                    }
                }
                WorkerEvent::InstallFinished(msg) => {
                    finished = true;
                    self.push_log(msg);
                    self.status = TaskStatus::Idle;
                    self.refresh_backend_cache();
                    if let BackendResolution::Ready { .. } = &self.cached_backend {
                        self.modal = None;
                    }
                }
            }
        }

        if finished {
            self.worker_rx = None;
            self.cancel_flag = None;
            ctx.request_repaint();
        }
    }

    fn draw_header(&mut self, ui: &mut egui::Ui) {
        let led_color = match (self.active_voltage, &self.status) {
            (Voltage::V18, _) => COLOR_1V8,
            (Voltage::V33, _) => COLOR_3V3,
            (_, TaskStatus::Error { .. }) => COLOR_DANGER,
            (_, TaskStatus::Done { .. }) => COLOR_OK,
            _ => COLOR_LED_IDLE,
        };

        // Pre-reserve header rect painter layers via Frame::show + foreground/background shapes.
        let mut header_frame = card_frame();
        header_frame.stroke = Stroke::new(1.0, blend_opaque(COLOR_CARD_BORDER, COLOR_COPPER, 0.35));

        header_frame.show(ui, |ui| {
            let full_w = ui.available_width();
            ui.set_width(full_w);
            let avail_w = ui.available_width();

            // Paint subtle copper v2 lid traces strictly behind Row 1/Row 2 content.
            let card_inner_min = ui.cursor().min - Vec2::new(10.0, 7.0);
            let approx_rect = egui::Rect::from_min_size(card_inner_min, Vec2::new(full_w + 20.0, 68.0));
            draw_header_lid_accent(ui.painter(), approx_rect);

            // Row 1: Measure emblem + title/subtitle and status pills so they align cleanly left/right
            // with zero right_to_left bugs and zero overlap in any language or window width.
            let title_text = self.i18n.t("app.title").to_owned();
            let subtitle_text = self.i18n.t("app.subtitle").to_owned();
            let emblem_w = 24.0;
            let left_w = emblem_w
                + 8.0
                + measure_small_width(ui, &title_text, 17.0)
                + 8.0
                + measure_small_width(ui, &subtitle_text, 11.0);

            let (v_color, v_label) = voltage_badge(&self.i18n, self.active_voltage);
            let v_label = v_label.to_owned();
            let v_tip = self.i18n.t("tooltip.voltage_badge").to_owned();
            let isol_badge = self.last_isol.map(|isolated| {
                if isolated {
                    (COLOR_1V8, self.i18n.t("gui.isol_on").to_owned())
                } else {
                    (COLOR_OK, self.i18n.t("gui.isol_off").to_owned())
                }
            });
            let isol_tip = self.i18n.t("tooltip.isol_badge").to_owned();
            let hw_fw_text = self.device_ping.as_ref().map(|ping| {
                let rev = if self.has_isolation && self.mock_mode.is_none() {
                    " (V1.2)"
                } else {
                    ""
                };
                format!("HW: {}{rev}  FW: {}", ping.hw, ping.fw)
            });

            let badge_gap = 6.0;
            let mut right_w = pill_badge_width(ui, &v_label, true);
            if let Some((_, it)) = &isol_badge {
                right_w += badge_gap + pill_badge_width(ui, it, false);
            }
            if let Some(hw) = &hw_fw_text {
                right_w += badge_gap + pill_badge_width(ui, hw, false);
            }

            let draw_pills = |ui: &mut egui::Ui| {
                pill_badge(ui, v_color, &v_label, true).on_hover_text(&v_tip);
                if let Some((i_color, i_text)) = &isol_badge {
                    pill_badge(ui, *i_color, i_text, false).on_hover_text(&isol_tip);
                }
                if let Some(hw_fw) = &hw_fw_text {
                    pill_badge(ui, Color32::from_rgb(138, 128, 120), hw_fw, false);
                }
            };

            if left_w + right_w + 16.0 <= avail_w {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    draw_case_emblem(ui, led_color).on_hover_text(&v_tip);
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new(&title_text)
                            .size(17.0)
                            .strong()
                            .color(Color32::from_rgb(245, 240, 234)),
                    );
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new(&subtitle_text)
                            .size(11.0)
                            .color(Color32::from_rgb(176, 166, 156)),
                    );
                    let spacer = (avail_w - left_w - right_w).max(16.0);
                    ui.add_space(spacer);
                    ui.spacing_mut().item_spacing.x = badge_gap;
                    draw_pills(ui);
                });
            } else {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(8.0, 2.0);
                    draw_case_emblem(ui, led_color).on_hover_text(&v_tip);
                    ui.label(
                        RichText::new(&title_text)
                            .size(17.0)
                            .strong()
                            .color(Color32::from_rgb(245, 240, 234)),
                    );
                    ui.label(
                        RichText::new(&subtitle_text)
                            .size(11.0)
                            .color(Color32::from_rgb(176, 166, 156)),
                    );
                });
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(badge_gap, 4.0);
                    draw_pills(ui);
                });
            }

            ui.add_space(2.0);
            let (sep_rect, _) = ui.allocate_exact_size(Vec2::new(avail_w, 3.0), egui::Sense::hover());
            ui.painter().line_segment(
                [
                    egui::pos2(sep_rect.left(), sep_rect.center().y),
                    egui::pos2(sep_rect.right(), sep_rect.center().y),
                ],
                Stroke::new(1.0, blend_opaque(COLOR_CARD_BORDER, COLOR_COPPER, 0.30)),
            );
            ui.add_space(2.0);

            // Row 2: Measure every control group so ANY language packs cleanly into 1 row when it fits
            // and wraps strictly between complete groups (no split label/combo, no dangling separator).
            let inner_gap = 4.0;
            let group_gap = 12.0;

            let prev_idx = self.selected_device_idx;
            let prev_mock = self.mock_mode;
            let selected_label = if let Some(mode) = self.mock_mode {
                match mode {
                    MockMode::V18 => "Dummy: 1.8 V (W25Q128FV)".to_string(),
                    MockMode::V33 => "Dummy: 3.3 V (M25P10)".to_string(),
                    MockMode::Multi => "Dummy: Multi (MX25L6436)".to_string(),
                    MockMode::None => "Dummy: Empty (no chip)".to_string(),
                }
            } else if let Some(dev) = self.devices.get(self.selected_device_idx) {
                format!("{}  ({} / {})", dev.serial, dev.data_port, dev.ctrl_port)
            } else {
                self.i18n.t("app.no_device").to_string()
            };

            let refresh_label = self.i18n.t("app.refresh").to_owned();
            let refresh_w = measure_button_width(ui, &refresh_label);
            let dev_max_w = (avail_w - refresh_w - inner_gap - 8.0).clamp(130.0, 320.0);
            let combo_w = snug_combo_width(ui, &selected_label, 130.0, dev_max_w);
            let g0_w = combo_w + inner_gap + refresh_w;

            let backend_text = match &self.cached_backend {
                BackendResolution::Ready {
                    binary,
                    is_fallback,
                } => {
                    if *is_fallback {
                        format!(
                            "{} ({})",
                            binary.kind.display_name(),
                            self.i18n.t("status.fallback_badge")
                        )
                    } else {
                        binary.kind.display_name().to_string()
                    }
                }
                _ => self.config.backend.display_name().to_string(),
            };
            let backend_lbl = self.i18n.t("app.backend").to_owned();
            let backend_w = snug_combo_width(ui, &backend_text, 74.0, 170.0);
            let g1_w = measure_label_width(ui, &backend_lbl) + inner_gap + backend_w;

            let locales = I18n::available_locales();
            let current_name = locales
                .iter()
                .find(|l| l.code == self.i18n.active_code())
                .map(|l| l.name)
                .unwrap_or("English");
            let lang_lbl = self.i18n.t("app.language").to_owned();
            let lang_w = snug_combo_width(ui, current_name, 68.0, 140.0);
            let g2_w = measure_label_width(ui, &lang_lbl) + inner_gap + lang_w;

            let spi_lbl = self.i18n.t("app.spi_speed").to_owned();
            let spi_text = format!("{}Hz", self.config.spi_speed);
            let spi_w = snug_combo_width(ui, &spi_text, 58.0, 92.0);
            let actual_freq_text = self
                .last_actual_freq_hz
                .filter(|_| self.mock_mode.is_none())
                .map(|hz| {
                    self.i18n
                        .fmt("gui.freq_actual", &[("freq", &format_freq_mhz(hz))])
                });
            let actual_freq_w = actual_freq_text
                .as_deref()
                .map(|t| inner_gap + measure_small_width(ui, t, 11.0))
                .unwrap_or(0.0);
            let g3_w = measure_label_width(ui, &spi_lbl) + inner_gap + spi_w + actual_freq_w;

            let settings_label = self.i18n.t("app.settings").to_owned();
            let g4_w = measure_button_width(ui, &settings_label);

            let group_widths = [g0_w, g1_w, g2_w, g3_w, g4_w];
            let mut rows: Vec<Vec<usize>> = Vec::new();
            let mut cur_w = 0.0_f32;
            for (idx, &gw) in group_widths.iter().enumerate() {
                if let Some(last_row) = rows.last_mut()
                    && cur_w + group_gap + gw <= avail_w
                {
                    last_row.push(idx);
                    cur_w += group_gap + gw;
                } else {
                    rows.push(vec![idx]);
                    cur_w = gw;
                }
            }

            let mut device_changed = false;
            let mut backend_changed = false;
            let mut chosen_lang = self.i18n.active_code().to_string();
            let mut speed_changed = false;

            for (row_i, row) in rows.iter().enumerate() {
                if row_i > 0 {
                    ui.add_space(3.0);
                }
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    for (pos, &gid) in row.iter().enumerate() {
                        if pos > 0 {
                            inline_divider(ui, group_gap);
                        }
                        match gid {
                            0 => {
                                ui.spacing_mut().item_spacing.x = inner_gap;
                                let dev_resp = egui::ComboBox::from_id_salt("device_combo")
                                    .width(combo_w)
                                    .selected_text(selected_label.as_str())
                                    .show_ui(ui, |ui| {
                                        if self.devices.is_empty() {
                                            ui.label(
                                                RichText::new(self.i18n.t("app.no_device"))
                                                    .size(11.5)
                                                    .color(Color32::from_rgb(150, 158, 172)),
                                            );
                                        }
                                        for (i, dev) in self.devices.iter().enumerate() {
                                            let label = format!(
                                                "{} ({} / {})",
                                                dev.serial, dev.data_port, dev.ctrl_port
                                            );
                                            if ui
                                                .selectable_value(
                                                    &mut self.selected_device_idx,
                                                    i,
                                                    label,
                                                )
                                                .clicked()
                                            {
                                                self.mock_mode = None;
                                            }
                                        }
                                        ui.separator();
                                        ui.label(
                                            RichText::new(self.i18n.t("gui.mock_device"))
                                                .size(11.0)
                                                .color(Color32::from_rgb(150, 158, 172)),
                                        );
                                        ui.selectable_value(
                                            &mut self.mock_mode,
                                            Some(MockMode::V33),
                                            "Dummy: 3.3 V (M25P10, 128 kB)",
                                        );
                                        ui.selectable_value(
                                            &mut self.mock_mode,
                                            Some(MockMode::V18),
                                            "Dummy: 1.8 V (W25Q128FV, 16 MB)",
                                        );
                                        ui.selectable_value(
                                            &mut self.mock_mode,
                                            Some(MockMode::Multi),
                                            "Dummy: Multi (MX25L6436, 4x)",
                                        );
                                        ui.selectable_value(
                                            &mut self.mock_mode,
                                            Some(MockMode::None),
                                            "Dummy: Empty (no chip)",
                                        );
                                    });
                                dev_resp
                                    .response
                                    .on_hover_text(self.i18n.t("tooltip.device"));

                                if ui
                                    .add_enabled(
                                        !self.is_busy(),
                                        egui::Button::new(&refresh_label),
                                    )
                                    .on_hover_text(self.i18n.t("tooltip.refresh"))
                                    .clicked()
                                {
                                    self.refresh_devices();
                                    self.reset_selected_chip();
                                }
                                if prev_idx != self.selected_device_idx
                                    || prev_mock != self.mock_mode
                                {
                                    device_changed = true;
                                }
                                ui.spacing_mut().item_spacing.x = 0.0;
                            }
                            1 => {
                                ui.spacing_mut().item_spacing.x = inner_gap;
                                ui.label(&backend_lbl)
                                    .on_hover_text(self.i18n.t("tooltip.backend"));
                                let prev_backend = self.config.backend;
                                egui::ComboBox::from_id_salt("backend_combo")
                                    .width(backend_w)
                                    .selected_text(backend_text.as_str())
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(
                                            &mut self.config.backend,
                                            BackendKind::Flashprog,
                                            "flashprog",
                                        );
                                        ui.selectable_value(
                                            &mut self.config.backend,
                                            BackendKind::Flashrom,
                                            "flashrom",
                                        );
                                    })
                                    .response
                                    .on_hover_text(self.i18n.t("tooltip.backend"));
                                if self.config.backend != prev_backend {
                                    backend_changed = true;
                                }
                                ui.spacing_mut().item_spacing.x = 0.0;
                            }
                            2 => {
                                ui.spacing_mut().item_spacing.x = inner_gap;
                                ui.label(&lang_lbl)
                                    .on_hover_text(self.i18n.t("tooltip.language"));
                                egui::ComboBox::from_id_salt("lang_combo")
                                    .width(lang_w)
                                    .selected_text(current_name)
                                    .show_ui(ui, |ui| {
                                        for loc in &locales {
                                            ui.selectable_value(
                                                &mut chosen_lang,
                                                loc.code.to_string(),
                                                loc.name,
                                            );
                                        }
                                    })
                                    .response
                                    .on_hover_text(self.i18n.t("tooltip.language"));
                                ui.spacing_mut().item_spacing.x = 0.0;
                            }
                            3 => {
                                ui.spacing_mut().item_spacing.x = inner_gap;
                                ui.label(&spi_lbl)
                                    .on_hover_text(self.i18n.t("tooltip.spi_speed"));
                                let prev_speed = self.config.spi_speed.clone();
                                egui::ComboBox::from_id_salt("spi_combo")
                                    .width(spi_w)
                                    .selected_text(spi_text.as_str())
                                    .show_ui(ui, |ui| {
                                        for &spd in ALLOWED_SPI_SPEEDS {
                                            ui.selectable_value(
                                                &mut self.config.spi_speed,
                                                spd.to_string(),
                                                format!("{spd}Hz"),
                                            );
                                        }
                                    })
                                    .response
                                    .on_hover_text(self.i18n.t("tooltip.spi_speed"));
                                if self.config.spi_speed != prev_speed {
                                    speed_changed = true;
                                }
                                if let Some(txt) = &actual_freq_text {
                                    ui.label(
                                        RichText::new(txt)
                                            .size(11.0)
                                            .color(Color32::from_rgb(150, 160, 175)),
                                    );
                                }
                                ui.spacing_mut().item_spacing.x = 0.0;
                            }
                            _ => {
                                if ui
                                    .button(&settings_label)
                                    .on_hover_text(self.i18n.t("tooltip.settings"))
                                    .clicked()
                                {
                                    self.open_settings();
                                }
                            }
                        }
                    }
                });
            }

            if device_changed {
                self.reset_selected_chip();
                self.refresh_devices();
                if let Some(m) = self.mock_mode {
                    self.push_log(self.i18n.fmt("cli.mock_notice", &[("name", m.name())]));
                }
            }
            if backend_changed {
                self.session_use_flashrom = false;
                self.save_config();
                self.check_backend_on_startup();
            }
            if chosen_lang != self.i18n.active_code() {
                self.i18n.set_language(&chosen_lang);
                self.config.language = Some(chosen_lang);
                self.save_config();
            }
            if speed_changed {
                self.save_config();
            }
        });
    }

    fn draw_chip_and_file_row(&mut self, ui: &mut egui::Ui) {
        let avail_w = ui.available_width();

        if avail_w >= 640.0 {
            let gap = 8.0;
            let col_w = ((avail_w - gap) * 0.5).floor();

            // Key cached row height by state + language + column width so both cards always
            // match heights when side-by-side and shrink back immediately when content clears.
            use std::hash::{Hash, Hasher};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            self.i18n.active_code().hash(&mut hasher);
            ((col_w / 2.0).round() as i32).hash(&mut hasher);
            self.selected_chip.as_ref().map(|c| (&c.info.name, c.info.size_bytes, c.voltage as u8)).hash(&mut hasher);
            self.selected_file.as_ref().map(|p| p.as_os_str()).hash(&mut hasher);
            self.dump_checksums.as_ref().map(|cs| (cs.file_size, cs.padded_byte_acc.is_some())).hash(&mut hasher);
            self.file_checksums.as_ref().map(|cs| (cs.file_size, cs.padded_byte_acc.is_some())).hash(&mut hasher);
            let row_key = hasher.finish();
            if row_key != self.chip_file_row_key {
                self.chip_file_row_key = row_key;
                self.chip_file_min_inner_h = 0.0;
            }
            let min_inner_h = self.chip_file_min_inner_h;

            let mut chip_h = 0.0_f32;
            let mut file_h = 0.0_f32;
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                ui.allocate_ui_with_layout(
                    Vec2::new(col_w, 0.0),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.set_min_width(col_w);
                        ui.set_max_width(col_w);
                        chip_h = self.draw_chip_card(ui, min_inner_h);
                    },
                );
                ui.allocate_ui_with_layout(
                    Vec2::new(col_w, 0.0),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.set_min_width(col_w);
                        ui.set_max_width(col_w);
                        file_h = self.draw_file_card(ui, min_inner_h);
                    },
                );
            });

            let max_h = chip_h.max(file_h);
            if (chip_h - file_h).abs() > 0.5 || max_h > self.chip_file_min_inner_h + 0.5 {
                self.chip_file_min_inner_h = max_h;
                ui.ctx().request_repaint();
            }
        } else {
            // Stack cleanly on narrow windows so nothing clips or collides.
            self.draw_chip_card(ui, 0.0);
            self.draw_file_card(ui, 0.0);
        }
    }

    fn draw_chip_card(&mut self, ui: &mut egui::Ui, min_inner_h: f32) -> f32 {
        card_frame()
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                if min_inner_h > 0.0 {
                    ui.set_min_height(min_inner_h);
                }
                ui.spacing_mut().item_spacing.y = 3.0;

            ui.horizontal_wrapped(|ui| {
                draw_pin1_triangle(ui);
                ui.label(
                    RichText::new(self.i18n.t("chip.label"))
                        .size(11.0)
                        .color(Color32::from_rgb(176, 166, 156)),
                );
                if let Some(chip) = &self.selected_chip {
                    let (color, text) = voltage_badge(&self.i18n, chip.voltage);
                    pill_badge(ui, color, text, true);
                }
            });

            if let Some(chip) = &self.selected_chip {
                ui.add(
                    egui::Label::new(
                        RichText::new(&chip.info.name)
                            .size(15.5)
                            .strong()
                            .color(Color32::WHITE),
                    )
                    .wrap(),
                );
                let vendor = chip.info.vendor.as_deref().unwrap_or("-");
                let size_text = match chip.info.size_bytes {
                    Some(b) => self.i18n.fmt(
                        "gui.chip_bytes",
                        &[
                            ("size", &format_size(Some(b))),
                            ("bytes", &b.to_string()),
                        ],
                    ),
                    None => self.i18n.t("chip.size_unknown").to_string(),
                };
                let bus = chip.info.bus.as_deref().unwrap_or("SPI");
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("{vendor}  ·  {size_text}  ·  {bus}"))
                            .size(11.5)
                            .color(Color32::from_rgb(190, 198, 210)),
                    )
                    .wrap(),
                );
            } else {
                ui.add(
                    egui::Label::new(
                        RichText::new(self.i18n.t("chip.none"))
                            .size(12.5)
                            .color(Color32::from_rgb(140, 150, 165)),
                    )
                    .wrap(),
                )
                .on_hover_text(self.i18n.t("chip.locked_hint"));
            }

            if let Some(cs) = self.dump_checksums.clone() {
                ui.add_space(3.0);
                ui.separator();
                self.draw_checksum_block(ui, "gui.checksum_dump", "dump", &cs);
            }
            ui.min_rect().height()
        })
        .inner
    }

    fn draw_file_card(&mut self, ui: &mut egui::Ui, min_inner_h: f32) -> f32 {
        card_frame()
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                if min_inner_h > 0.0 {
                    ui.set_min_height(min_inner_h);
                }
                ui.spacing_mut().item_spacing.y = 3.0;

            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(self.i18n.t("gui.file_label"))
                        .size(11.0)
                        .color(Color32::from_rgb(155, 165, 180)),
                )
                .on_hover_text(self.i18n.t("tooltip.file_label"));
                if let (Some(cs), Some(chip)) = (&self.file_checksums, &self.selected_chip)
                    && let Some(chip_size) = chip.info.size_bytes
                {
                    let (badge_col, badge_text) = if cs.file_size > chip_size {
                        (
                            COLOR_DANGER,
                            self.i18n.fmt(
                                "gui.file_too_large_badge",
                                &[
                                    ("file_size", &format_size(Some(cs.file_size))),
                                    ("chip_size", &format_size(Some(chip_size))),
                                ],
                            ),
                        )
                    } else if cs.file_size < chip_size {
                        (
                            COLOR_1V8,
                            self.i18n.fmt(
                                "gui.file_partial_badge",
                                &[
                                    ("file_size", &format_size(Some(cs.file_size))),
                                    ("chip_size", &format_size(Some(chip_size))),
                                ],
                            ),
                        )
                    } else {
                        (
                            COLOR_OK,
                            self.i18n.fmt(
                                "gui.file_full_badge",
                                &[("size", &format_size(Some(cs.file_size)))],
                            ),
                        )
                    };
                    pill_badge(ui, badge_col, &badge_text, false);
                }
            });

            let full_path = self
                .selected_file
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned());
            let display_name = self
                .selected_file
                .as_ref()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned())
                .or_else(|| full_path.clone())
                .unwrap_or_else(|| self.i18n.t("gui.file_none").to_string());
            let name_color = if self.selected_file.is_some() {
                Color32::WHITE
            } else {
                Color32::from_rgb(140, 150, 165)
            };

            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                if ui
                    .add_enabled(
                        !self.is_busy(),
                        egui::Button::new(self.i18n.t("actions.open_file")),
                    )
                    .on_hover_text(self.i18n.t("tooltip.open_file"))
                    .clicked()
                    && let Some(p) = rfd::FileDialog::new()
                        .add_filter("Binary", &["bin", "rom"])
                        .pick_file()
                {
                    let ctx = ui.ctx().clone();
                    self.set_selected_file(&ctx, Some(p));
                }
                if ui
                    .add_enabled(
                        !self.is_busy() && self.selected_file.is_some(),
                        egui::Button::new(self.i18n.t("actions.clear_file")),
                    )
                    .on_hover_text(self.i18n.t("tooltip.clear_file"))
                    .clicked()
                {
                    let ctx = ui.ctx().clone();
                    self.set_selected_file(&ctx, None);
                }

                let name_resp = ui.add(
                    egui::Label::new(
                        RichText::new(display_name)
                            .size(if self.selected_file.is_some() { 13.5 } else { 12.5 })
                            .strong()
                            .color(name_color),
                    )
                    .truncate(),
                );
                if let Some(fp) = &full_path {
                    name_resp.on_hover_text(fp);
                }
            });

            if let Some(fp) = &full_path {
                ui.add(
                    egui::Label::new(
                        RichText::new(fp)
                            .monospace()
                            .size(10.5)
                            .color(Color32::from_rgb(145, 155, 170)),
                    )
                    .truncate(),
                )
                .on_hover_text(fp);
            }

            if self.file_hash_rx.is_some() {
                ui.add_space(2.0);
                ui.label(
                    RichText::new(self.i18n.t("gui.hashing_file"))
                        .size(11.0)
                        .color(Color32::from_rgb(155, 175, 205)),
                );
            } else if let Some(cs) = self.file_checksums.clone() {
                ui.add_space(3.0);
                ui.separator();
                self.draw_checksum_block(ui, "gui.checksum_file", "file", &cs);
            }
            ui.min_rect().height()
        })
        .inner
    }

    fn draw_checksum_block(
        &mut self,
        ui: &mut egui::Ui,
        title_key: &str,
        tag_prefix: &str,
        cs: &FileChecksums,
    ) {
        ui.label(
            RichText::new(self.i18n.t(title_key))
                .size(11.0)
                .color(Color32::from_rgb(155, 165, 180)),
        );

        let acc_hex = FileChecksums::format_hex32(cs.dediprog_byte_acc);
        let twos_hex = FileChecksums::format_hex32(cs.dediprog_twos_comp);
        let lbl_acc = self.i18n.t("gui.byte_acc").to_owned();
        let lbl_twos = self.i18n.t("gui.twos_comp").to_owned();
        let lbl_sha = self.i18n.t("gui.sha256_label").to_owned();

        self.draw_checksum_entry(
            ui,
            &lbl_acc,
            &acc_hex,
            cs.padded_byte_acc.map(FileChecksums::format_hex32).as_deref(),
            &format!("{tag_prefix}_acc"),
            Color32::from_rgb(230, 195, 110),
        );
        self.draw_checksum_entry(
            ui,
            &lbl_twos,
            &twos_hex,
            cs.padded_twos_comp.map(FileChecksums::format_hex32).as_deref(),
            &format!("{tag_prefix}_twos"),
            Color32::from_rgb(215, 185, 130),
        );

        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new(&lbl_sha)
                    .size(11.0)
                    .color(Color32::from_rgb(170, 178, 190)),
            );
            self.draw_copy_btn(ui, &cs.sha256, &format!("{tag_prefix}_sha"));
        });
        ui.add(
            egui::Label::new(
                RichText::new(&cs.sha256)
                    .monospace()
                    .size(10.5)
                    .color(Color32::from_rgb(155, 200, 165)),
            )
            .wrap(),
        );
    }

    fn draw_checksum_entry(
        &mut self,
        ui: &mut egui::Ui,
        label: &str,
        value: &str,
        padded_value: Option<&str>,
        tag: &str,
        color: Color32,
    ) {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            ui.label(
                RichText::new(label)
                    .size(11.0)
                    .color(Color32::from_rgb(170, 178, 190)),
            );
            ui.label(RichText::new(value).monospace().size(11.0).color(color));
            self.draw_copy_btn(ui, value, tag);
        });
        if let Some(pv) = padded_value {
            let txt = self.i18n.fmt("gui.padded_suffix", &[("sum", pv)]);
            ui.label(
                RichText::new(format!("  {txt}"))
                    .monospace()
                    .size(10.0)
                    .color(Color32::from_rgb(150, 158, 172)),
            );
        }
    }

    fn draw_copy_btn(&mut self, ui: &mut egui::Ui, copy_val: &str, tag: &str) {
        let recently_copied = self
            .copied_tag
            .as_ref()
            .is_some_and(|(t, at)| t == tag && at.elapsed().as_secs_f32() < 1.5);
        let btn_text = if recently_copied {
            self.i18n.t("gui.copied")
        } else {
            self.i18n.t("gui.copy")
        };
        if ui.small_button(btn_text).clicked() {
            ui.ctx().copy_text(copy_val.to_string());
            self.copied_tag = Some((tag.to_string(), std::time::Instant::now()));
        }
    }

    fn draw_actions(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let busy = self.is_busy();
        let has_device = self.current_target().is_some();
        let has_chip = self.selected_chip.is_some();

        card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 5.0;
            let avail_w = ui.available_width();
            let locked_tip = self.i18n.t("chip.locked_hint").to_owned();
            let gap = 6.0;

            let draw_other_buttons = |app: &mut Self, ui: &mut egui::Ui, btn_size: Vec2| {
                if ui
                    .add_enabled(
                        !busy && has_chip,
                        egui::Button::new(RichText::new(app.i18n.t("actions.read")).size(12.5))
                            .min_size(btn_size),
                    )
                    .on_hover_text(app.i18n.t("tooltip.read"))
                    .on_disabled_hover_text(&locked_tip)
                    .clicked()
                    && let Some(path) = rfd::FileDialog::new()
                        .add_filter("Binary", &["bin", "rom"])
                        .set_file_name("dump.bin")
                        .save_file()
                {
                    app.start_read(ctx, path);
                }

                if ui
                    .add_enabled(
                        !busy && has_chip,
                        egui::Button::new(RichText::new(app.i18n.t("actions.prog")).size(12.5))
                            .min_size(btn_size),
                    )
                    .on_hover_text(app.i18n.t("tooltip.prog"))
                    .on_disabled_hover_text(&locked_tip)
                    .clicked()
                    && let Some(path) = app.pick_or_get_selected_file(ctx)
                    && app.validate_file_for_chip(&path).is_some()
                {
                    app.start_prog(ctx, path);
                }

                if ui
                    .add_enabled(
                        !busy && has_chip,
                        egui::Button::new(RichText::new(app.i18n.t("actions.verify")).size(12.5))
                            .min_size(btn_size),
                    )
                    .on_hover_text(app.i18n.t("tooltip.verify"))
                    .on_disabled_hover_text(&locked_tip)
                    .clicked()
                    && let Some(path) = app.pick_or_get_selected_file(ctx)
                    && app.validate_file_for_chip(&path).is_some()
                {
                    app.start_verify(ctx, path);
                }

                let batch_btn = egui::Button::new(
                    RichText::new(app.i18n.t("actions.batch"))
                        .size(12.5)
                        .strong()
                        .color(if !busy && has_chip {
                            Color32::WHITE
                        } else {
                            Color32::from_rgb(130, 130, 135)
                        }),
                )
                .fill(if !busy && has_chip {
                    Color32::from_rgb(44, 102, 170)
                } else {
                    COLOR_MUTED_BTN
                })
                .min_size(btn_size);

                if ui
                    .add_enabled(!busy && has_chip, batch_btn)
                    .on_disabled_hover_text(&locked_tip)
                    .on_hover_text(app.i18n.t("tooltip.batch"))
                    .clicked()
                    && let Some(path) = app.pick_or_get_selected_file(ctx)
                    && let Some(file_size) = app.validate_file_for_chip(&path)
                {
                    app.modal = Some(ModalState::ConfirmBatch { path, file_size });
                }

                let erase_btn = egui::Button::new(
                    RichText::new(app.i18n.t("actions.erase"))
                        .size(12.5)
                        .color(if !busy && has_chip {
                            Color32::from_rgb(255, 160, 155)
                        } else {
                            Color32::from_rgb(130, 130, 135)
                        }),
                )
                .min_size(btn_size);

                if ui
                    .add_enabled(!busy && has_chip, erase_btn)
                    .on_hover_text(app.i18n.t("tooltip.erase"))
                    .on_disabled_hover_text(&locked_tip)
                    .clicked()
                {
                    app.modal = Some(ModalState::ConfirmErase);
                }

                let cancel_btn = egui::Button::new(
                    RichText::new(app.i18n.t("app.cancel"))
                        .size(12.5)
                        .color(if busy {
                            Color32::WHITE
                        } else {
                            Color32::from_rgb(130, 130, 135)
                        }),
                )
                .fill(if busy {
                    COLOR_DANGER
                } else {
                    COLOR_MUTED_BTN
                })
                .min_size(btn_size);

                if ui
                    .add_enabled(busy, cancel_btn)
                    .on_hover_text(app.i18n.t("tooltip.cancel"))
                    .on_disabled_hover_text(app.i18n.t("tooltip.cancel_idle"))
                    .clicked()
                {
                    app.request_cancel();
                }
            };

            let detect_tip = self.i18n.t("tooltip.detect").to_owned();
            let detect_disabled_tip = self.i18n.t("app.no_device").to_owned();
            if avail_w >= 620.0 {
                // Single compact 7-button row: Detect + Read/Prog/Verify/Batch/Erase/Cancel.
                let btn_w = ((avail_w - gap * 6.0) / 7.0).floor().max(76.0);
                let row_h = 30.0;

                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    let detect_btn = egui::Button::new(
                        RichText::new(self.i18n.t("actions.detect"))
                            .size(12.5)
                            .strong()
                            .color(if !busy && has_device {
                                Color32::WHITE
                            } else {
                                Color32::from_rgb(130, 130, 135)
                            }),
                    )
                    .fill(if !busy && has_device {
                        Color32::from_rgb(36, 98, 72)
                    } else {
                        COLOR_MUTED_BTN
                    })
                    .min_size(Vec2::new(btn_w, row_h));

                    if ui
                        .add_enabled(!busy && has_device, detect_btn)
                        .on_hover_text(&detect_tip)
                        .on_disabled_hover_text(&detect_disabled_tip)
                        .clicked()
                    {
                        self.start_detect_1v8(ctx);
                    }

                    draw_other_buttons(self, ui, Vec2::new(btn_w, row_h));
                });
            } else {
                // Compact stacked layout on narrower windows: slim Detect above 3x2 or 2x3 grid.
                let detect_w = avail_w.min(240.0);
                ui.horizontal(|ui| {
                    let pad = ((avail_w - detect_w) * 0.5).max(0.0);
                    if pad > 0.0 {
                        ui.add_space(pad);
                    }
                    let detect_btn = egui::Button::new(
                        RichText::new(self.i18n.t("actions.detect"))
                            .size(12.5)
                            .strong()
                            .color(if !busy && has_device {
                                Color32::WHITE
                            } else {
                                Color32::from_rgb(130, 130, 135)
                            }),
                    )
                    .fill(if !busy && has_device {
                        Color32::from_rgb(36, 98, 72)
                    } else {
                        COLOR_MUTED_BTN
                    })
                    .min_size(Vec2::new(detect_w, 30.0));

                    if ui
                        .add_enabled(!busy && has_device, detect_btn)
                        .on_hover_text(&detect_tip)
                        .on_disabled_hover_text(&detect_disabled_tip)
                        .clicked()
                    {
                        self.start_detect_1v8(ctx);
                    }
                });

                let cols: usize = if avail_w >= 500.0 {
                    6
                } else if avail_w >= 340.0 {
                    3
                } else {
                    2
                };
                let btn_w = ((avail_w - gap * (cols as f32 - 1.0)) / cols as f32).floor().max(76.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(gap, gap);
                    draw_other_buttons(self, ui, Vec2::new(btn_w, 28.0));
                });
            }

            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 12.0;
                ui.checkbox(
                    &mut self.verify_after_write,
                    self.i18n.t("gui.verify_after_write"),
                )
                .on_hover_text(self.i18n.t("tooltip.verify_after_write"));
                ui.label(
                    RichText::new(self.i18n.t("gui.power_limit_short"))
                        .size(11.0)
                        .color(Color32::from_rgb(145, 155, 170)),
                )
                .on_hover_text(self.i18n.t("gui.power_limit_note"));
            });
        });
    }

    fn draw_progress(&mut self, ui: &mut egui::Ui) {
        let (badge, label, frac, color, is_indeterminate) = match &self.status {
            TaskStatus::Idle => (None, self.i18n.t("status.idle").to_string(), 0.0, COLOR_3V3, false),
            TaskStatus::Running {
                label_key,
                batch_step,
                percent,
            } => {
                let stage_text = self.i18n.t(label_key);
                let title = match batch_step {
                    Some((step, total)) => self.i18n.fmt(
                        "gui.batch_step",
                        &[
                            ("step", &step.to_string()),
                            ("total", &total.to_string()),
                            ("stage", stage_text),
                        ],
                    ),
                    None => stage_text.to_string(),
                };
                let text = match percent {
                    Some(p) => format!("{title}  {}%", (p * 100.0).round() as u32),
                    None => title,
                };
                let overall = match (batch_step, percent) {
                    (Some((step, total)), Some(p)) if *total > 0 => {
                        (((*step - 1) as f32) + p) / (*total as f32)
                    }
                    (_, Some(p)) => *p,
                    (_, None) => 0.3,
                };
                (None, text, overall, COLOR_3V3, percent.is_none())
            }
            TaskStatus::Done { badge_key, summary } => {
                (Some(self.i18n.t(badge_key).to_owned()), summary.clone(), 1.0, COLOR_OK, false)
            }
            TaskStatus::Cancelled(summary) => (
                Some(self.i18n.t("result.badge_cancelled").to_owned()),
                summary.clone(),
                0.0,
                COLOR_1V8,
                false,
            ),
            TaskStatus::Error { badge_key, summary } => (
                Some(self.i18n.t(badge_key).to_owned()),
                summary.clone(),
                1.0,
                COLOR_DANGER,
                false,
            ),
        };

        let tint = if badge.is_some() { 0.10 } else { 0.0 };
        let fill = if tint > 0.0 {
            blend_opaque(COLOR_CARD_BG, color, tint)
        } else {
            COLOR_CARD_BG
        };
        let stroke_col = if badge.is_some() { color } else { COLOR_CARD_BORDER };

        egui::Frame::new()
            .fill(fill)
            .stroke(Stroke::new(1.0, stroke_col))
            .corner_radius(CornerRadius::same(7))
            .inner_margin(egui::Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 4.0;
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(8.0, 3.0);
                    if let Some(b) = &badge {
                        pill_badge(ui, color, b, false);
                    }
                    ui.add(
                        egui::Label::new(
                            RichText::new(label).size(12.0).strong().color(if badge.is_some() {
                                Color32::WHITE
                            } else {
                                color
                            }),
                        )
                        .wrap(),
                    );
                });
                let bar = egui::ProgressBar::new(frac)
                    .animate(is_indeterminate)
                    .fill(color)
                    .desired_height(6.0);
                ui.add(bar);
            });
    }

    fn draw_log(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let toggle_text = format!("{} ({})", self.i18n.t("app.log"), self.log_lines.len());
            if log_toggle_button(ui, self.log_expanded, &toggle_text).clicked() {
                self.log_expanded = !self.log_expanded;
            }
            if ui
                .small_button(self.i18n.t("gui.copy_log"))
                .on_hover_text(self.i18n.t("tooltip.copy_log"))
                .clicked()
            {
                ui.ctx().copy_text(self.log_lines.join("\n"));
            }
            if ui
                .small_button(self.i18n.t("gui.clear_log"))
                .on_hover_text(self.i18n.t("tooltip.clear_log"))
                .clicked()
            {
                self.log_lines.clear();
            }
        });

        if self.log_expanded {
            let log_h = ui.available_height().max(96.0);
            let inner_h = (log_h - 14.0).max(80.0);
            egui::Frame::new()
                .fill(Color32::from_rgb(20, 19, 19))
                .stroke(Stroke::new(1.0, COLOR_CARD_BORDER))
                .corner_radius(CornerRadius::same(6))
                .inner_margin(6.0)
                .show(ui, |ui| {
                    ui.set_min_height(inner_h);
                    ui.set_width(ui.available_width());
                    egui::ScrollArea::vertical()
                        .id_salt("log_scroll")
                        .auto_shrink([false, false])
                        .max_height(inner_h)
                        .stick_to_bottom(true)
                        .show(ui, |ui| {
                            for line in &self.log_lines {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(line)
                                            .monospace()
                                            .size(11.5)
                                            .color(Color32::from_rgb(198, 206, 218)),
                                    )
                                    .wrap(),
                                );
                            }
                        });
                });
        }
    }

    fn draw_settings_modal(&mut self, ctx: &egui::Context) {
        if !self.show_settings {
            return;
        }
        let mut open = self.show_settings;
        let screen = ctx.content_rect();
        let win_w = (screen.width() - 40.0).clamp(320.0, 560.0);
        let max_h = (screen.height() - 90.0).max(200.0);
        egui::Window::new(self.i18n.t("app.settings"))
            .order(egui::Order::Foreground)
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .default_width(win_w)
            .max_width(win_w)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("settings_scroll")
                    .max_height(max_h)
                    .show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(self.i18n.t("gui.probe_speed"));
                            egui::ComboBox::from_id_salt("probe_speed_combo")
                                .selected_text(format!("{}Hz", self.settings_probe_speed))
                                .show_ui(ui, |ui| {
                                    for &s in PROBE_SPI_SPEEDS {
                                        ui.selectable_value(
                                            &mut self.settings_probe_speed,
                                            s.to_string(),
                                            format!("{s}Hz"),
                                        );
                                    }
                                });
                        });

                        ui.add_space(6.0);
                        ui.checkbox(
                            &mut self.settings_suppress_prompt,
                            self.i18n.t("gui.suppress_prompt"),
                        );

                        let edit_w = (ui.available_width() - 160.0).clamp(140.0, 340.0);
                        ui.add_space(6.0);
                        ui.label(self.i18n.t("gui.custom_flashprog"));
                        ui.horizontal_wrapped(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut self.custom_fp_input)
                                    .desired_width(edit_w),
                            );
                            if ui.button(self.i18n.t("gui.browse")).clicked()
                                && let Some(p) = rfd::FileDialog::new().pick_file()
                            {
                                self.custom_fp_input = p.to_string_lossy().into_owned();
                            }
                            if ui.button(self.i18n.t("gui.clear")).clicked() {
                                self.custom_fp_input.clear();
                            }
                        });

                        ui.add_space(4.0);
                        ui.label(self.i18n.t("gui.custom_flashrom"));
                        ui.horizontal_wrapped(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut self.custom_fr_input)
                                    .desired_width(edit_w),
                            );
                            if ui.button(self.i18n.t("gui.browse")).clicked()
                                && let Some(p) = rfd::FileDialog::new().pick_file()
                            {
                                self.custom_fr_input = p.to_string_lossy().into_owned();
                            }
                            if ui.button(self.i18n.t("gui.clear")).clicked() {
                                self.custom_fr_input.clear();
                            }
                        });

                        ui.add_space(6.0);
                        let install_title = self.i18n.t("gui.install_links_title").to_owned();
                        ui.collapsing(install_title, |ui| {
                            self.draw_install_links_box(ui, ctx);
                        });

                        ui.add_space(8.0);
                        ui.separator();
                        ui.horizontal_wrapped(|ui| {
                            ui.label(self.i18n.t("gui.mock_device"));
                            let cur = self
                                .mock_mode
                                .map(|m| m.name().to_string())
                                .unwrap_or_else(|| self.i18n.t("gui.mock_off").to_string());
                            let prev_mock = self.mock_mode;
                            egui::ComboBox::from_id_salt("mock_combo")
                                .selected_text(cur)
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(
                                        &mut self.mock_mode,
                                        None,
                                        self.i18n.t("gui.mock_off"),
                                    );
                                    ui.selectable_value(
                                        &mut self.mock_mode,
                                        Some(MockMode::V18),
                                        "MOCK-1V8 (W25Q128FV)",
                                    );
                                    ui.selectable_value(
                                        &mut self.mock_mode,
                                        Some(MockMode::V33),
                                        "MOCK-3V3 (M25P10 on 3.3V)",
                                    );
                                    ui.selectable_value(
                                        &mut self.mock_mode,
                                        Some(MockMode::Multi),
                                        "MOCK-MULTI (MX25L6436)",
                                    );
                                    ui.selectable_value(
                                        &mut self.mock_mode,
                                        Some(MockMode::None),
                                        "MOCK-EMPTY (not found)",
                                    );
                                });
                            if self.mock_mode != prev_mock {
                                self.reset_selected_chip();
                                self.refresh_devices();
                                if let Some(m) = self.mock_mode {
                                    self.push_log(
                                        self.i18n.fmt("cli.mock_notice", &[("name", m.name())]),
                                    );
                                }
                            }
                        });

                        ui.add_space(10.0);
                        ui.separator();
                        ui.label(RichText::new(self.i18n.t("gui.test_title")).strong());
                        ui.add(
                            egui::Label::new(
                                RichText::new(self.i18n.t("gui.test_warning"))
                                    .size(11.5)
                                    .color(Color32::from_rgb(245, 210, 130)),
                            )
                            .wrap(),
                        );
                        ui.checkbox(
                            &mut self.test_board_disconnected,
                            self.i18n.t("gui.test_board_disconnected"),
                        );
                        ui.horizontal_wrapped(|ui| {
                            let can_start_test = !self.is_busy()
                                && self.current_target().is_some()
                                && self.test_board_disconnected;
                            if ui
                                .add_enabled(
                                    can_start_test,
                                    egui::Button::new(self.i18n.t("gui.test_1v8")),
                                )
                                .clicked()
                            {
                                self.start_test_mode(Voltage::V18);
                            }
                            if ui
                                .add_enabled(
                                    can_start_test,
                                    egui::Button::new(self.i18n.t("gui.test_3v3")),
                                )
                                .clicked()
                            {
                                self.start_test_mode(Voltage::V33);
                            }
                            let can_stop_test = !self.is_busy() && self.test_active.is_some();
                            if ui
                                .add_enabled(
                                    can_stop_test,
                                    egui::Button::new(self.i18n.t("gui.test_off")),
                                )
                                .clicked()
                            {
                                self.stop_test_mode();
                            }
                            let can_force_off =
                                !self.is_busy() && self.current_target().is_some();
                            if ui
                                .add_enabled(
                                    can_force_off,
                                    egui::Button::new(self.i18n.t("gui.force_off")),
                                )
                                .on_hover_text(self.i18n.t("gui.force_off_hint"))
                                .clicked()
                            {
                                self.send_force_off();
                            }
                        });
                        if let Some((v, started)) = self.test_active {
                            let left =
                                TEST_HOLD_TIMEOUT_SECS.saturating_sub(started.elapsed().as_secs());
                            ui.label(
                                RichText::new(self.i18n.fmt(
                                    "gui.test_countdown",
                                    &[
                                        ("voltage", self.i18n.t(v.label_key())),
                                        ("secs", &left.to_string()),
                                    ],
                                ))
                                .color(if v == Voltage::V18 {
                                    COLOR_1V8
                                } else {
                                    COLOR_3V3
                                })
                                .strong(),
                            );
                        }

                        if let Some(err) = &self.settings_error {
                            ui.add_space(6.0);
                            ui.add(
                                egui::Label::new(RichText::new(err).size(11.5).color(COLOR_DANGER))
                                    .wrap(),
                            );
                        }

                        ui.add_space(10.0);
                        ui.horizontal_wrapped(|ui| {
                            if ui.button(self.i18n.t("gui.save_settings")).clicked() {
                                let fp_trim = self.custom_fp_input.trim();
                                let fr_trim = self.custom_fr_input.trim();
                                let fp_path = (!fp_trim.is_empty()).then(|| PathBuf::from(fp_trim));
                                let fr_path = (!fr_trim.is_empty()).then(|| PathBuf::from(fr_trim));
                                if let Some(p) = &fp_path
                                    && !p.is_file()
                                {
                                    self.settings_error = Some(self.i18n.fmt(
                                        "errors.invalid_custom_path",
                                        &[("path", fp_trim)],
                                    ));
                                } else if let Some(p) = &fr_path
                                    && !p.is_file()
                                {
                                    self.settings_error = Some(self.i18n.fmt(
                                        "errors.invalid_custom_path",
                                        &[("path", fr_trim)],
                                    ));
                                } else {
                                    self.settings_error = None;
                                    self.config.probe_speed = self.settings_probe_speed.clone();
                                    self.config.suppress_flashprog_prompt =
                                        self.settings_suppress_prompt;
                                    self.config.custom_flashprog_path = fp_path;
                                    self.config.custom_flashrom_path = fr_path;
                                    self.save_config();
                                    self.refresh_backend_cache();
                                    if self.test_active.is_some() {
                                        self.stop_test_mode();
                                    }
                                    self.show_settings = false;
                                }
                            }
                            if ui.button(self.i18n.t("app.close")).clicked() {
                                self.settings_error = None;
                                if self.test_active.is_some() {
                                    self.stop_test_mode();
                                }
                                self.show_settings = false;
                            }
                        });
                    });
            });

        if !open {
            self.settings_error = None;
            if self.test_active.is_some() {
                self.stop_test_mode();
            }
            self.show_settings = false;
        }
    }

    fn draw_install_links_box(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.spacing_mut().item_spacing.y = 3.0;

        ui.label(RichText::new(self.i18n.t("gui.install_arch")).size(11.5).strong());
        self.draw_cmd_copy_row(ui, ctx, CMD_ARCH_FLASHPROG, "cmd_arch_fp");
        self.draw_cmd_copy_row(ui, ctx, CMD_ARCH_FLASHROM, "cmd_arch_fr");

        ui.add_space(4.0);
        ui.label(RichText::new(self.i18n.t("gui.install_deb")).size(11.5).strong());
        self.draw_cmd_copy_row(ui, ctx, CMD_DEB_FLASHPROG, "cmd_deb_fp");
        self.draw_cmd_copy_row(ui, ctx, CMD_DEB_FLASHROM, "cmd_deb_fr");

        ui.add_space(4.0);
        ui.label(RichText::new(self.i18n.t("gui.install_windows")).size(11.5).strong());
        ui.hyperlink_to(
            self.i18n.t("gui.install_win_flashrom_link"),
            FLASHROM_WIN_RELEASES_URL,
        );
        ui.horizontal_wrapped(|ui| {
            ui.hyperlink_to(self.i18n.t("gui.install_win_msys2_link"), MSYS2_URL);
            ui.label(RichText::new(":").size(11.0));
            self.draw_cmd_copy_row(ui, ctx, CMD_MSYS2_FLASHROM, "cmd_msys2_fr");
        });
        ui.horizontal_wrapped(|ui| {
            ui.hyperlink_to(self.i18n.t("gui.install_flashprog_link"), FLASHPROG_URL);
            ui.label("·");
            ui.hyperlink_to(
                self.i18n.t("gui.install_flashprog_src_link"),
                FLASHPROG_GITHUB_URL,
            );
        });
        ui.add(
            egui::Label::new(
                RichText::new(self.i18n.t("gui.install_win_note"))
                    .size(10.5)
                    .color(Color32::from_rgb(165, 175, 190)),
            )
            .wrap(),
        );
    }

    fn draw_cmd_copy_row(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, cmd: &str, tag: &str) {
        ui.horizontal_wrapped(|ui| {
            ui.add(
                egui::Label::new(
                    RichText::new(cmd)
                        .monospace()
                        .size(11.0)
                        .color(Color32::from_rgb(160, 200, 255)),
                )
                .wrap(),
            );
            let recently_copied = self
                .copied_tag
                .as_ref()
                .is_some_and(|(t, at)| t == tag && at.elapsed().as_secs_f32() < 1.5);
            let lbl = if recently_copied {
                self.i18n.t("gui.copied")
            } else {
                self.i18n.t("gui.copy")
            };
            if ui.small_button(lbl).clicked() {
                ctx.copy_text(cmd.to_string());
                self.copied_tag = Some((tag.to_string(), std::time::Instant::now()));
            }
        });
    }

    fn draw_modal(&mut self, ctx: &egui::Context) {
        let Some(modal) = self.modal.clone() else {
            return;
        };
        let mut next_modal = Some(modal.clone());
        let mut action_try_3v3 = false;
        let mut action_chip_selected: Option<SelectedChip> = None;
        let mut action_confirm_erase = false;
        let mut action_confirm_batch: Option<PathBuf> = None;
        let mut action_install_fp = false;
        let mut action_retry_detect = false;

        match modal {
            ModalState::Warn3v3 => {
                egui::Window::new(self.i18n.t("dialog.warn_3v3.title"))
                    .order(egui::Order::Foreground)
                    .collapsible(false)
                    .resizable(false)
                    .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                    .max_width(470.0)
                    .show(ctx, |ui| {
                        ui.label(
                            RichText::new(self.i18n.t("dialog.warn_3v3.body"))
                                .color(Color32::from_rgb(245, 210, 130)),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(self.i18n.t("gui.power_limit_note"))
                                .size(11.0)
                                .color(Color32::from_rgb(165, 175, 190)),
                        );
                        ui.add_space(12.0);
                        ui.horizontal(|ui| {
                            // Safe default button first/emphasized.
                            let cancel_btn = egui::Button::new(
                                RichText::new(self.i18n.t("dialog.warn_3v3.cancel")).strong(),
                            )
                            .min_size(Vec2::new(110.0, 30.0));
                            if ui.add(cancel_btn).clicked() {
                                next_modal = None;
                            }
                            let proceed_btn = egui::Button::new(
                                RichText::new(self.i18n.t("dialog.warn_3v3.proceed"))
                                    .color(Color32::BLACK)
                                    .strong(),
                            )
                            .fill(COLOR_1V8)
                            .min_size(Vec2::new(140.0, 30.0));
                            if ui.add(proceed_btn).clicked() {
                                next_modal = None;
                                action_try_3v3 = true;
                            }
                        });
                    });
            }
            ModalState::SelectChip {
                voltage,
                chips,
                mut selected_idx,
            } => {
                egui::Window::new(self.i18n.t("chip.select_title"))
                    .order(egui::Order::Foreground)
                    .collapsible(false)
                    .resizable(true)
                    .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                    .min_width(460.0)
                    .show(ctx, |ui| {
                        let (v_col, v_lbl) = voltage_badge(&self.i18n, voltage);
                        ui.horizontal(|ui| {
                            ui.label(
                                self.i18n
                                    .fmt("chip.select_body", &[("voltage", v_lbl)]),
                            );
                            pill_badge(ui, v_col, v_lbl, true);
                        });
                        ui.add_space(6.0);

                        egui::ScrollArea::vertical().max_height(220.0).show(ui, |ui| {
                            for (i, chip) in chips.iter().enumerate() {
                                let vendor = chip.vendor.as_deref().unwrap_or("-");
                                let size = format_size(chip.size_bytes);
                                let text = format!("{}  ({vendor}, {size})", chip.name);
                                ui.radio_value(&mut selected_idx, i, text);
                            }
                        });

                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            if ui
                                .button(RichText::new(self.i18n.t("chip.use_selected")).strong())
                                .clicked()
                                && let Some(info) = chips.get(selected_idx).cloned()
                            {
                                let serial = self
                                    .current_target()
                                    .map(|t| t.serial().to_string())
                                    .unwrap_or_default();
                                action_chip_selected = Some(SelectedChip {
                                    info,
                                    voltage,
                                    device_serial: serial,
                                });
                                next_modal = None;
                            }
                            if ui.button(self.i18n.t("app.cancel")).clicked() {
                                next_modal = None;
                            }
                        });

                        if let Some(ModalState::SelectChip {
                            selected_idx: idx_ref,
                            ..
                        }) = &mut next_modal
                        {
                            *idx_ref = selected_idx;
                        }
                    });
            }
            ModalState::MissingFlashprog {
                flashrom_available,
                pending_action,
            } => {
                let has_fr = flashrom_available.is_some();
                let screen = ctx.content_rect();
                let win_w = (screen.width() - 40.0).clamp(320.0, 540.0);
                let max_h = (screen.height() - 90.0).max(200.0);
                egui::Window::new(self.i18n.t("dialog.missing_flashprog.title"))
                    .order(egui::Order::Foreground)
                    .collapsible(false)
                    .resizable(false)
                    .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                    .max_width(win_w)
                    .show(ctx, |ui| {
                        egui::ScrollArea::vertical()
                            .id_salt("missing_fp_scroll")
                            .max_height(max_h)
                            .show(ui, |ui| {
                        let body = if has_fr {
                            self.i18n.t("dialog.missing_flashprog.body_with_flashrom")
                        } else {
                            self.i18n.t("dialog.missing_flashprog.body_no_fallback")
                        };
                        ui.add(egui::Label::new(body).wrap());

                        if let Some(hint) = &self.cached_install_hint {
                            ui.add_space(6.0);
                            ui.horizontal_wrapped(|ui| {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&hint.command_display)
                                            .monospace()
                                            .color(Color32::from_rgb(160, 200, 255)),
                                    )
                                    .wrap(),
                                );
                                if ui
                                    .small_button(self.i18n.t("dialog.missing_flashprog.copy_command"))
                                    .clicked()
                                {
                                    ctx.copy_text(hint.command_display.clone());
                                }
                            });
                        } else if cfg!(windows) {
                            ui.add_space(6.0);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(self.i18n.t("cli.install_windows_hint"))
                                        .size(12.0)
                                        .color(Color32::from_rgb(180, 190, 205)),
                                )
                                .wrap(),
                            );
                        }

                        ui.add_space(6.0);
                        let install_title = self.i18n.t("gui.install_links_title").to_owned();
                        ui.collapsing(install_title, |ui| {
                            self.draw_install_links_box(ui, ctx);
                        });

                        ui.add_space(12.0);
                        ui.horizontal_wrapped(|ui| {
                            // Exact 3 required buttons:
                            if ui
                                .button(
                                    RichText::new(self.i18n.t("dialog.missing_flashprog.install"))
                                        .strong(),
                                )
                                .clicked()
                            {
                                action_install_fp = true;
                            }

                            if ui
                                .button(self.i18n.t("dialog.missing_flashprog.dont_remind"))
                                .clicked()
                            {
                                self.config.suppress_flashprog_prompt = true;
                                self.save_config();
                                self.refresh_backend_cache();
                                next_modal = None;
                                if has_fr && matches!(pending_action, PendingAction::Detect) {
                                    action_retry_detect = true;
                                }
                            }

                            if ui
                                .add_enabled(
                                    has_fr,
                                    egui::Button::new(
                                        self.i18n.t("dialog.missing_flashprog.use_flashrom"),
                                    ),
                                )
                                .clicked()
                            {
                                self.session_use_flashrom = true;
                                self.refresh_backend_cache();
                                next_modal = None;
                                if matches!(pending_action, PendingAction::Detect) {
                                    action_retry_detect = true;
                                }
                            }

                            if ui
                                .button(self.i18n.t("dialog.missing_flashprog.custom_path"))
                                .clicked()
                                && let Some(p) = rfd::FileDialog::new().pick_file()
                            {
                                let s = p.to_string_lossy().into_owned();
                                self.custom_fp_input = s;
                                self.config.custom_flashprog_path = Some(p);
                                self.save_config();
                                self.refresh_backend_cache();
                                next_modal = None;
                            }
                        });
                        });
                    });
            }
            ModalState::ConfirmErase => {
                if let Some(chip) = &self.selected_chip {
                    let body = self.i18n.fmt(
                        "dialog.erase.body",
                        &[
                            ("chip", &chip.info.name),
                            ("size", &format_size(chip.info.size_bytes)),
                            ("voltage", self.i18n.t(chip.voltage.label_key())),
                        ],
                    );
                    egui::Window::new(self.i18n.t("dialog.erase.title"))
                        .order(egui::Order::Foreground)
                        .collapsible(false)
                        .resizable(false)
                        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                        .max_width(450.0)
                        .show(ctx, |ui| {
                            ui.label(RichText::new(body).color(Color32::from_rgb(255, 190, 185)));
                            ui.add_space(12.0);
                            ui.horizontal(|ui| {
                                if ui.button(self.i18n.t("app.cancel")).clicked() {
                                    next_modal = None;
                                }
                                let confirm = egui::Button::new(
                                    RichText::new(self.i18n.t("dialog.erase.confirm"))
                                        .color(Color32::WHITE)
                                        .strong(),
                                )
                                .fill(COLOR_DANGER);
                                if ui.add(confirm).clicked() {
                                    next_modal = None;
                                    action_confirm_erase = true;
                                }
                            });
                        });
                } else {
                    next_modal = None;
                }
            }
            ModalState::ConfirmBatch { path, file_size } => {
                if let Some(chip) = &self.selected_chip {
                    let is_partial = chip.info.size_bytes.is_some_and(|cs| file_size < cs);
                    let body_key = if is_partial {
                        "dialog.batch.body_partial"
                    } else {
                        "dialog.batch.body"
                    };
                    let file_name = path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| path.to_string_lossy().into_owned());
                    let body = self.i18n.fmt(
                        body_key,
                        &[
                            ("chip", &chip.info.name),
                            ("size", &format_size(chip.info.size_bytes)),
                            ("voltage", self.i18n.t(chip.voltage.label_key())),
                            ("file", &file_name),
                            ("file_size", &format_size(Some(file_size))),
                        ],
                    );
                    egui::Window::new(self.i18n.t("dialog.batch.title"))
                        .order(egui::Order::Foreground)
                        .collapsible(false)
                        .resizable(false)
                        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                        .max_width(470.0)
                        .show(ctx, |ui| {
                            ui.label(RichText::new(body).color(Color32::from_rgb(245, 210, 130)));
                            ui.add_space(12.0);
                            ui.horizontal(|ui| {
                                if ui.button(self.i18n.t("app.cancel")).clicked() {
                                    next_modal = None;
                                }
                                let confirm = egui::Button::new(
                                    RichText::new(self.i18n.t("dialog.batch.confirm"))
                                        .color(Color32::WHITE)
                                        .strong(),
                                )
                                .fill(Color32::from_rgb(44, 102, 170));
                                if ui.add(confirm).clicked() {
                                    next_modal = None;
                                    action_confirm_batch = Some(path.clone());
                                }
                            });
                        });
                } else {
                    next_modal = None;
                }
            }
            ModalState::SizeError { title_key, message } => {
                egui::Window::new(self.i18n.t(title_key))
                    .order(egui::Order::Foreground)
                    .collapsible(false)
                    .resizable(false)
                    .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                    .max_width(450.0)
                    .show(ctx, |ui| {
                        ui.label(message);
                        ui.add_space(10.0);
                        if ui.button(self.i18n.t("app.ok")).clicked() {
                            next_modal = None;
                        }
                    });
            }
            ModalState::Error { title_key, message } => {
                egui::Window::new(self.i18n.t(title_key))
                    .order(egui::Order::Foreground)
                    .collapsible(false)
                    .resizable(false)
                    .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                    .max_width(460.0)
                    .show(ctx, |ui| {
                        ui.label(message);
                        ui.add_space(10.0);
                        if ui.button(self.i18n.t("app.ok")).clicked() {
                            next_modal = None;
                        }
                    });
            }
        }

        self.modal = next_modal;

        if action_try_3v3 {
            self.start_detect_3v3(ctx);
        }
        if let Some(selected) = action_chip_selected {
            let needs_size = selected.info.size_bytes.is_none();
            self.selected_chip = Some(selected.clone());
            self.dump_checksums = None;
            self.recompute_file_checksums();
            self.status = TaskStatus::Done {
                badge_key: "result.badge_detect_ok",
                summary: self.i18n.fmt(
                    "result.detect_ok",
                    &[
                        ("chip", &selected.info.name),
                        ("size", &format_size(selected.info.size_bytes)),
                        ("voltage", self.i18n.t(selected.voltage.label_key())),
                    ],
                ),
            };
            if needs_size {
                self.start_query_size(ctx, selected);
            }
        }
        if action_confirm_erase {
            self.start_erase(ctx);
        }
        if let Some(batch_path) = action_confirm_batch {
            self.start_batch(ctx, batch_path);
        }
        if action_install_fp {
            if cfg!(target_os = "linux") {
                self.launch_linux_install(ctx);
            } else if let Some(p) = rfd::FileDialog::new().pick_file() {
                self.config.custom_flashprog_path = Some(p);
                self.save_config();
                self.modal = None;
            }
        }
        if action_retry_detect {
            self.start_detect_1v8(ctx);
        }
    }
}

impl eframe::App for PicoProgrammerApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll_worker(&ctx);

        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical()
                .id_salt("main_scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 6.0;
                    self.draw_header(ui);
                    self.draw_chip_and_file_row(ui);
                    self.draw_actions(ui, &ctx);
                    self.draw_progress(ui);
                    self.draw_log(ui);
                });
        });

        if self.show_settings || self.modal.is_some() {
            draw_backdrop(&ctx);
        }
        self.draw_settings_modal(&ctx);
        self.draw_modal(&ctx);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if self.is_busy() {
            self.request_cancel();
        } else {
            self.send_force_off();
        }
    }
}

fn file_display_name(path: &std::path::Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

fn op_kind_label(op: OpKind) -> &'static str {
    match op {
        OpKind::Read => "Read",
        OpKind::Prog => "Prog",
        OpKind::Verify => "Verify",
        OpKind::Batch => "Batch",
        OpKind::Erase => "Erase",
    }
}

fn format_op_success(
    i18n: &I18n,
    op: OpKind,
    ctx: Option<&OpContext>,
    timing: &str,
) -> (&'static str, String) {
    let file = ctx.map(|c| c.target_name.as_str()).unwrap_or("-");
    let fsize = ctx.and_then(|c| c.file_size);
    let csize = ctx.and_then(|c| c.chip_size);
    let is_partial = matches!((fsize, csize), (Some(f), Some(c)) if f < c);
    let fsize_s = format_size(fsize);
    let csize_s = format_size(csize);
    let (badge_key, msg) = match op {
        OpKind::Read => (
            "result.badge_read_ok",
            i18n.fmt("result.read_ok", &[("file", file), ("size", &csize_s)]),
        ),
        OpKind::Prog => {
            let verified = ctx.is_some_and(|c| c.with_verify);
            let msg = match (is_partial, verified) {
                (true, true) => i18n.fmt(
                    "result.prog_ok_partial_verified",
                    &[("file", file), ("file_size", &fsize_s), ("chip_size", &csize_s)],
                ),
                (false, true) => i18n.fmt("result.prog_ok_verified", &[("file", file), ("size", &csize_s)]),
                (true, false) => i18n.fmt(
                    "result.prog_ok_partial",
                    &[("file", file), ("file_size", &fsize_s), ("chip_size", &csize_s)],
                ),
                (false, false) => i18n.fmt("result.prog_ok", &[("file", file), ("size", &csize_s)]),
            };
            ("result.badge_prog_ok", msg)
        }
        OpKind::Verify => {
            let msg = if is_partial {
                i18n.fmt(
                    "result.verify_ok_partial",
                    &[("file", file), ("file_size", &fsize_s), ("chip_size", &csize_s)],
                )
            } else {
                i18n.fmt("result.verify_ok", &[("file", file), ("size", &csize_s)])
            };
            ("result.badge_verify_ok", msg)
        }
        OpKind::Batch => {
            let msg = if is_partial {
                i18n.fmt(
                    "result.batch_ok_partial",
                    &[("file", file), ("file_size", &fsize_s), ("chip_size", &csize_s)],
                )
            } else {
                i18n.fmt("result.batch_ok", &[("file", file), ("size", &csize_s)])
            };
            ("result.badge_batch_ok", msg)
        }
        OpKind::Erase => (
            "result.badge_erase_ok",
            i18n.fmt("result.erase_ok", &[("chip", file), ("size", &csize_s)]),
        ),
    };
    (badge_key, format!("{msg}  ·  {timing}"))
}

fn format_verify_mismatch(i18n: &I18n, ctx: Option<&OpContext>) -> String {
    let file = ctx.map(|c| c.target_name.as_str()).unwrap_or("-");
    let fsize = ctx.and_then(|c| c.file_size);
    let csize = ctx.and_then(|c| c.chip_size);
    let is_partial = matches!((fsize, csize), (Some(f), Some(c)) if f < c);
    let fsize_s = format_size(fsize);
    let csize_s = format_size(csize);
    if is_partial {
        i18n.fmt(
            "result.verify_mismatch_partial",
            &[("file", file), ("file_size", &fsize_s), ("chip_size", &csize_s)],
        )
    } else {
        i18n.fmt("result.verify_mismatch", &[("file", file), ("size", &csize_s)])
    }
}

fn voltage_badge<'a>(i18n: &'a I18n, v: Voltage) -> (Color32, &'a str) {
    let color = match v {
        Voltage::Off => COLOR_OFF,
        Voltage::V18 => COLOR_1V8,
        Voltage::V33 => COLOR_3V3,
    };
    (color, i18n.t(v.label_key()))
}

fn card_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(COLOR_CARD_BG)
        .stroke(Stroke::new(1.0, COLOR_CARD_BORDER))
        .corner_radius(CornerRadius::same(7))
        .inner_margin(egui::Margin::symmetric(10, 7))
}

fn log_toggle_button(ui: &mut egui::Ui, expanded: bool, text: &str) -> egui::Response {
    let galley = ui.painter().layout_no_wrap(
        text.to_string(),
        egui::FontId::proportional(12.0),
        ui.visuals().text_color(),
    );
    let pad = Vec2::new(8.0, 3.0);
    let icon_w = 10.0;
    let gap = 5.0;
    let desired = Vec2::new(
        pad.x * 2.0 + icon_w + gap + galley.size().x,
        galley.size().y.max(12.0) + pad.y * 2.0,
    );
    let (rect, response) = ui.allocate_exact_size(desired, egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let visuals = ui.style().interact(&response);
        ui.painter().rect(
            rect,
            visuals.corner_radius,
            visuals.bg_fill,
            visuals.bg_stroke,
            egui::StrokeKind::Inside,
        );
        let cx = rect.left() + pad.x + icon_w * 0.5;
        let cy = rect.center().y;
        let pts = if expanded {
            vec![
                egui::pos2(cx - 4.0, cy - 2.0),
                egui::pos2(cx + 4.0, cy - 2.0),
                egui::pos2(cx, cy + 3.0),
            ]
        } else {
            vec![
                egui::pos2(cx - 2.5, cy - 4.0),
                egui::pos2(cx + 3.0, cy),
                egui::pos2(cx - 2.5, cy + 4.0),
            ]
        };
        ui.painter()
            .add(egui::Shape::convex_polygon(pts, visuals.fg_stroke.color, Stroke::NONE));
        let text_pos = egui::pos2(
            rect.left() + pad.x + icon_w + gap,
            cy - galley.size().y * 0.5,
        );
        ui.painter().galley(text_pos, galley, visuals.text_color());
    }
    response
}

fn snug_combo_width(ui: &egui::Ui, text: &str, min_w: f32, max_w: f32) -> f32 {
    let font = egui::TextStyle::Button.resolve(ui.style());
    let text_w = ui
        .painter()
        .layout_no_wrap(text.to_owned(), font, Color32::WHITE)
        .size()
        .x;
    (text_w + 34.0).clamp(min_w, max_w)
}

fn measure_button_width(ui: &egui::Ui, text: &str) -> f32 {
    let font = egui::TextStyle::Button.resolve(ui.style());
    let text_w = ui
        .painter()
        .layout_no_wrap(text.to_owned(), font, Color32::WHITE)
        .size()
        .x;
    text_w + ui.spacing().button_padding.x * 2.0 + 2.0
}

fn measure_label_width(ui: &egui::Ui, text: &str) -> f32 {
    let font = egui::TextStyle::Body.resolve(ui.style());
    ui.painter()
        .layout_no_wrap(text.to_owned(), font, Color32::WHITE)
        .size()
        .x
}

fn measure_small_width(ui: &egui::Ui, text: &str, size: f32) -> f32 {
    ui.painter()
        .layout_no_wrap(
            text.to_owned(),
            egui::FontId::proportional(size),
            Color32::WHITE,
        )
        .size()
        .x
}

fn inline_divider(ui: &mut egui::Ui, total_w: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(total_w, 16.0), egui::Sense::hover());
    ui.painter().line_segment(
        [
            egui::pos2(rect.center().x, rect.top() + 2.0),
            egui::pos2(rect.center().x, rect.bottom() - 2.0),
        ],
        ui.visuals().widgets.noninteractive.bg_stroke,
    );
}

fn blend_opaque(bg: Color32, fg: Color32, alpha: f32) -> Color32 {
    let ch = |b: u8, f: u8| -> u8 {
        ((b as f32) * (1.0 - alpha) + (f as f32) * alpha)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    Color32::from_rgb(ch(bg.r(), fg.r()), ch(bg.g(), fg.g()), ch(bg.b(), fg.b()))
}

fn pill_badge_width(ui: &egui::Ui, text: &str, dot: bool) -> f32 {
    let text_w = measure_small_width(ui, text, 11.0);
    let dot_w = if dot { 7.0 + 5.0 } else { 0.0 };
    text_w + dot_w + 16.0
}

fn pill_badge(ui: &mut egui::Ui, color: Color32, text: &str, dot: bool) -> egui::Response {
    let galley = ui.painter().layout_no_wrap(
        text.to_owned(),
        egui::FontId::proportional(11.0),
        color,
    );
    let pad_x = 8.0;
    let dot_d = 7.0;
    let dot_gap = 5.0;
    let dot_w = if dot { dot_d + dot_gap } else { 0.0 };
    let desired = Vec2::new(
        pad_x * 2.0 + dot_w + galley.size().x,
        galley.size().y.max(dot_d) + 7.0,
    );
    let (rect, response) = ui.allocate_exact_size(desired, egui::Sense::hover());
    if ui.is_rect_visible(rect) {
        // Opaque pre-blended fill + corner radius strictly below h/2 + Middle stroke avoids the
        // horizontal triangle-fan alpha seam egui/glow can produce across rect.center().y.
        let radius = ((rect.height() * 0.5) - 2.0).clamp(4.0, 8.0) as u8;
        let fill = blend_opaque(COLOR_CARD_BG, color, 0.14);
        ui.painter().rect(
            rect,
            CornerRadius::same(radius),
            fill,
            Stroke::new(1.0, color),
            egui::StrokeKind::Middle,
        );
        let mut x = rect.left() + pad_x;
        if dot {
            ui.painter()
                .circle_filled(egui::pos2(x + dot_d * 0.5, rect.center().y), dot_d * 0.5, color);
            x += dot_d + dot_gap;
        }
        let text_pos = egui::pos2(x, rect.center().y - galley.size().y * 0.5);
        ui.painter().galley(text_pos, galley, color);
    }
    response
}

fn draw_backdrop(ctx: &egui::Context) {
    let screen = ctx.content_rect();
    egui::Area::new(egui::Id::unique("modal_backdrop"))
        .order(egui::Order::Middle)
        .fixed_pos(screen.min)
        .show(ctx, |ui| {
            let (rect, _) = ui.allocate_exact_size(screen.size(), egui::Sense::click());
            ui.painter()
                .rect_filled(rect, 0.0, Color32::from_black_alpha(150));
        });
}

fn install_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    fonts.font_data.insert(
        "noto_sans".to_owned(),
        Arc::new(FontData::from_static(FONT_SANS)),
    );
    fonts
        .families
        .entry(FontFamily::Proportional)
        .or_default()
        .insert(0, "noto_sans".to_owned());
    fonts
        .families
        .entry(FontFamily::Monospace)
        .or_default()
        .push("noto_sans".to_owned());
    ctx.set_fonts(fonts);
}

fn draw_case_emblem(ui: &mut egui::Ui, led_color: Color32) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(24.0), egui::Sense::hover());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let c = rect.center();
        // Rounded dark lid tile with subtle copper bezel.
        p.rect(
            rect,
            CornerRadius::same(5),
            Color32::from_rgb(40, 36, 33),
            Stroke::new(1.3, COLOR_COPPER),
            egui::StrokeKind::Inside,
        );
        // Radiating copper trace stubs mimicking the v2 lid around the QFN chip.
        let stub = Stroke::new(1.2, COLOR_COPPER);
        for d in [-3.5_f32, 0.0, 3.5] {
            p.line_segment([egui::pos2(c.x + d, c.y - 6.0), egui::pos2(c.x + d, rect.top() + 2.0)], stub);
            p.line_segment([egui::pos2(c.x + d, c.y + 6.0), egui::pos2(c.x + d, rect.bottom() - 2.0)], stub);
            p.line_segment([egui::pos2(c.x - 6.0, c.y + d), egui::pos2(rect.left() + 2.0, c.y + d)], stub);
            p.line_segment([egui::pos2(c.x + 6.0, c.y + d), egui::pos2(rect.right() - 2.0, c.y + d)], stub);
        }
        // Chamfered QFN octagon in copper.
        let r = 6.2_f32;
        let k = 2.4_f32;
        let oct = vec![
            egui::pos2(c.x - r + k, c.y - r),
            egui::pos2(c.x + r - k, c.y - r),
            egui::pos2(c.x + r, c.y - r + k),
            egui::pos2(c.x + r, c.y + r - k),
            egui::pos2(c.x + r - k, c.y + r),
            egui::pos2(c.x - r + k, c.y + r),
            egui::pos2(c.x - r, c.y + r - k),
            egui::pos2(c.x - r, c.y - r + k),
        ];
        p.add(egui::Shape::convex_polygon(
            oct,
            Color32::from_rgb(40, 36, 33),
            Stroke::new(1.3, COLOR_COPPER),
        ));
        // Central live WS2812 lightpipe LED.
        p.circle_filled(c, 3.2, led_color);
        p.circle_filled(c, 1.5, blend_opaque(led_color, Color32::WHITE, 0.55));
    }
    response
}

fn draw_header_lid_accent(painter: &egui::Painter, rect: egui::Rect) {
    let p = painter.with_clip_rect(rect.shrink(1.5));
    let trace_col = blend_opaque(COLOR_CARD_BG, COLOR_COPPER, 0.14);
    let stroke = Stroke::new(1.8, trace_col);
    let rx = rect.right();
    let ty = rect.top();
    // Subtle 45-degree radiating PCB traces inspired by v2/RP2040_Case_Lid.stl
    let paths: &[&[(f32, f32)]] = &[
        &[(-290.0, 68.0), (-262.0, 40.0), (-210.0, 40.0), (-196.0, 26.0)],
        &[(-250.0, 68.0), (-224.0, 42.0), (-170.0, 42.0)],
        &[(-145.0, 0.0), (-145.0, 18.0), (-125.0, 38.0), (-82.0, 38.0)],
        &[(-118.0, 0.0), (-118.0, 16.0), (-102.0, 32.0), (-42.0, 32.0)],
        &[(-88.0, 0.0), (-88.0, 14.0), (-64.0, 38.0), (-12.0, 38.0)],
        &[(-48.0, 68.0), (-26.0, 46.0), (0.0, 46.0)],
    ];
    for pts in paths {
        let screen_pts: Vec<egui::Pos2> = pts
            .iter()
            .map(|(dx, dy)| egui::pos2(rx + dx, ty + dy))
            .collect();
        p.add(egui::Shape::line(screen_pts, stroke));
    }
    // Via pads mirroring the enclosure lid
    for (dx, dy) in [(-196.0, 26.0), (-170.0, 42.0), (-82.0, 38.0), (-42.0, 32.0)] {
        let center = egui::pos2(rx + dx, ty + dy);
        p.circle_filled(center, 3.6, trace_col);
        p.circle_filled(center, 1.4, COLOR_CARD_BG);
    }
}

fn draw_pin1_triangle(ui: &mut egui::Ui) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(7.0, 11.0), egui::Sense::hover());
    if ui.is_rect_visible(rect) {
        let cy = rect.center().y;
        let pts = vec![
            egui::pos2(rect.left(), cy + 3.0),
            egui::pos2(rect.right(), cy + 3.0),
            egui::pos2(rect.center().x, cy - 3.0),
        ];
        ui.painter()
            .add(egui::Shape::convex_polygon(pts, COLOR_COPPER, Stroke::NONE));
    }
}

fn apply_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = COLOR_PANEL_BG;
    visuals.window_fill = Color32::from_rgb(33, 30, 28);
    visuals.window_stroke = Stroke::new(1.0, blend_opaque(COLOR_CARD_BORDER, COLOR_COPPER, 0.30));
    visuals.extreme_bg_color = Color32::from_rgb(20, 19, 19);
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, COLOR_CARD_BORDER);
    visuals.widgets.inactive.bg_fill = Color32::from_rgb(49, 45, 42);
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, Color32::from_rgb(76, 66, 58));
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(66, 58, 52);
    visuals.widgets.hovered.bg_stroke =
        Stroke::new(1.0, blend_opaque(COLOR_CARD_BORDER, COLOR_COPPER, 0.60));
    visuals.widgets.active.bg_fill = Color32::from_rgb(78, 66, 56);
    visuals.widgets.active.bg_stroke = Stroke::new(1.0, COLOR_COPPER);
    visuals.selection.bg_fill = blend_opaque(COLOR_CARD_BG, COLOR_COPPER, 0.35);
    visuals.selection.stroke = Stroke::new(1.0, COLOR_COPPER);
    ctx.set_visuals(visuals);
}
