use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread;

use eframe::egui::{self, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, RichText, Stroke, Vec2};

use crate::backend::{
    BackendBinary, BackendResolution, ChipInfo, ProgressEvent, Stage, detect_linux_install_hint,
    resolve_backend,
};
use crate::config::{BackendKind, Config};
use crate::control::{
    ControlClient, ControlError, MockControlClient, PingInfo, SerialControlClient,
    TEST_HOLD_TIMEOUT_SECS, Voltage,
};
use crate::discovery::{DevicePorts, enumerate_devices};
use crate::i18n::I18n;
use crate::session::{
    ALLOWED_SPI_SPEEDS, DetectOutcome, MockMode, OpStats, PROBE_SPI_SPEEDS, ProgrammerTarget,
    SelectedChip, SessionError, detect_step_1v8, detect_step_3v3, erase_flash, format_freq_mhz,
    format_size, prog_flash, query_flash_size, read_flash, sha256_file,
};

const FONT_SANS: &[u8] = include_bytes!("../assets/font-sans.ttf");

// Hardware-matching status colors (mirrors the RP2040-Zero WS2812 LED).
const COLOR_OFF: Color32 = Color32::from_rgb(125, 133, 144);
const COLOR_1V8: Color32 = Color32::from_rgb(227, 179, 65);
const COLOR_3V3: Color32 = Color32::from_rgb(88, 166, 255);
const COLOR_DANGER: Color32 = Color32::from_rgb(220, 72, 68);
const COLOR_OK: Color32 = Color32::from_rgb(63, 185, 80);
const COLOR_CARD_BG: Color32 = Color32::from_rgb(28, 33, 42);
const COLOR_CARD_BORDER: Color32 = Color32::from_rgb(52, 60, 74);

enum WorkerEvent {
    Log(String),
    Progress(ProgressEvent),
    DetectDone(Result<DetectOutcome, OpError>),
    SizeDone(Result<Option<u64>, OpError>),
    OpDone {
        op: OpKind,
        result: Result<(OpStats, Option<String>), OpError>,
    },
    InstallFinished(String),
}

#[derive(Debug, Clone)]
struct OpError {
    message: String,
    power_rejected: bool,
}

impl OpError {
    fn from_session(i18n: &I18n, err: SessionError) -> Self {
        match err {
            SessionError::PowerRejected => Self {
                message: i18n.t("errors.power_rejected").to_string(),
                power_rejected: true,
            },
            SessionError::Control(ControlError::PowerOnAborted) => Self {
                message: i18n.t("errors.power_on_aborted").to_string(),
                power_rejected: false,
            },
            other => Self {
                message: other.to_string(),
                power_rejected: false,
            },
        }
    }

    fn plain(msg: String) -> Self {
        Self {
            message: msg,
            power_rejected: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpKind {
    Read,
    Prog,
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
    SizeMismatch {
        file_size: u64,
        chip_size: u64,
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
enum TaskStatus {
    Idle,
    Running { label_key: &'static str, percent: Option<f32> },
    Done(String),
    Cancelled,
    Error,
}

pub fn run(initial_mock: Option<MockMode>) -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("pico-programmer")
            .with_inner_size([780.0, 560.0])
            .with_min_inner_size([660.0, 480.0]),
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

    devices: Vec<DevicePorts>,
    selected_device_idx: usize,
    device_ping: Option<PingInfo>,
    has_isolation: bool,
    last_isol: Option<bool>,
    last_actual_freq_hz: Option<u32>,
    mock_mode: Option<MockMode>,

    selected_chip: Option<SelectedChip>,
    verify_after_write: bool,
    last_sha256: Option<String>,
    copied_feedback: Option<std::time::Instant>,

    active_voltage: Voltage,
    status: TaskStatus,
    worker_rx: Option<Receiver<WorkerEvent>>,
    cancel_flag: Option<Arc<AtomicBool>>,

    log_expanded: bool,
    log_lines: Vec<String>,

    modal: Option<ModalState>,
    show_settings: bool,
    custom_fp_input: String,
    custom_fr_input: String,

    test_board_disconnected: bool,
    test_active: Option<(Voltage, std::time::Instant)>,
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

        let mut app = Self {
            config,
            i18n,
            session_use_flashrom: false,
            devices: Vec::new(),
            selected_device_idx: 0,
            device_ping: None,
            has_isolation: false,
            last_isol: None,
            last_actual_freq_hz: None,
            mock_mode: initial_mock,
            selected_chip: None,
            verify_after_write: true,
            last_sha256: None,
            copied_feedback: None,
            active_voltage: Voltage::Off,
            status: TaskStatus::Idle,
            worker_rx: None,
            cancel_flag: None,
            log_expanded: true,
            log_lines: Vec::new(),
            modal: None,
            show_settings: false,
            custom_fp_input,
            custom_fr_input,
            test_board_disconnected: false,
            test_active: None,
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

    fn check_backend_on_startup(&mut self) {
        if let BackendResolution::PromptInstallFlashprog { flashrom_available } =
            resolve_backend(&self.config, self.session_use_flashrom)
        {
            self.modal = Some(ModalState::MissingFlashprog {
                flashrom_available,
                pending_action: PendingAction::None,
            });
        }
    }

    fn ensure_backend(&mut self, pending_action: PendingAction) -> Option<BackendBinary> {
        match resolve_backend(&self.config, self.session_use_flashrom) {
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

    fn reset_selected_chip(&mut self) {
        self.selected_chip = None;
        self.last_sha256 = None;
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

        self.reset_selected_chip();
        self.active_voltage = Voltage::V18;
        self.status = TaskStatus::Running {
            label_key: "status.detecting_1v8",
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

        self.active_voltage = Voltage::V33;
        self.status = TaskStatus::Running {
            label_key: "status.detecting_3v3",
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

        self.active_voltage = selected.voltage;
        self.status = TaskStatus::Running {
            label_key: "gui.querying_size",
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
        let (Some(selected), Some(target)) = (self.selected_chip.clone(), self.current_target())
        else {
            return;
        };
        let Some(backend) = self.ensure_backend(PendingAction::None) else {
            return;
        };

        self.active_voltage = selected.voltage;
        self.last_sha256 = None;
        self.status = TaskStatus::Running {
            label_key: "status.reading",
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
                Ok((stats, sha256_file(&path).ok()))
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
        let (Some(selected), Some(target)) = (self.selected_chip.clone(), self.current_target())
        else {
            return;
        };
        let Some(backend) = self.ensure_backend(PendingAction::None) else {
            return;
        };

        self.active_voltage = selected.voltage;
        self.status = TaskStatus::Running {
            label_key: "status.writing",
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
                Ok((stats, sha256_file(&path).ok()))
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

    fn start_erase(&mut self, ctx: &egui::Context) {
        let (Some(selected), Some(target)) = (self.selected_chip.clone(), self.current_target())
        else {
            return;
        };
        let Some(backend) = self.ensure_backend(PendingAction::None) else {
            return;
        };

        self.active_voltage = selected.voltage;
        self.last_sha256 = None;
        self.status = TaskStatus::Running {
            label_key: "status.erasing",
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
        let Some(hint) = detect_linux_install_hint() else {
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
            percent: None,
        };
        self.worker_rx = Some(rx);
    }

    fn poll_worker(&mut self, ctx: &egui::Context) {
        // Keep the 30 s multimeter test countdown live and auto-reset UI state when it expires.
        if let Some((_, started)) = self.test_active {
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
                        percent: Some((p.percent as f32) / 100.0),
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
                            self.status = TaskStatus::Error;
                            self.modal = Some(ModalState::Error {
                                title_key: "status.error",
                                message: self.i18n.t("chip.not_found").to_string(),
                            });
                        }
                        Ok(DetectOutcome::Cancelled) => {
                            self.status = TaskStatus::Cancelled;
                        }
                        Err(err) => {
                            if err.power_rejected {
                                self.reset_selected_chip();
                            }
                            self.status = TaskStatus::Error;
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
                    self.status = TaskStatus::Idle;
                    if let Ok(Some(bytes)) = res
                        && let Some(chip) = &mut self.selected_chip
                    {
                        chip.info.size_bytes = Some(bytes);
                    }
                }
                WorkerEvent::OpDone { op, result } => {
                    finished = true;
                    self.active_voltage = Voltage::Off;
                    let was_cancelled = self
                        .cancel_flag
                        .as_ref()
                        .is_some_and(|f| f.load(Ordering::Relaxed));
                    match result {
                        Ok((stats, hash)) => {
                            self.last_sha256 = hash;
                            if stats.actual_freq_hz.is_some() {
                                self.last_actual_freq_hz = stats.actual_freq_hz;
                            }
                            if stats.post_status_isolated.is_some() {
                                self.has_isolation = true;
                                self.last_isol = stats.post_status_isolated;
                            } else if self.has_isolation {
                                self.last_isol = Some(false);
                            }
                            if matches!(op, OpKind::Erase) {
                                self.push_log("Erase complete.");
                            }
                            let secs = format!("{:.1}", stats.duration.as_secs_f64());
                            let done_text = if let Some(rate) = stats.format_throughput() {
                                self.i18n.fmt(
                                    "gui.op_done_stats",
                                    &[("secs", &secs), ("rate", &rate)],
                                )
                            } else {
                                self.i18n.fmt("gui.op_done_time", &[("secs", &secs)])
                            };
                            self.push_log(done_text.clone());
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
                            self.status = TaskStatus::Done(done_text);
                        }
                        Err(_) if was_cancelled => {
                            if self.has_isolation {
                                self.last_isol = Some(false);
                            }
                            self.status = TaskStatus::Cancelled;
                            self.push_log(self.i18n.t("errors.cancelled").to_string());
                        }
                        Err(err) => {
                            if self.has_isolation {
                                self.last_isol = Some(false);
                            }
                            if err.power_rejected {
                                self.reset_selected_chip();
                            }
                            self.status = TaskStatus::Error;
                            self.push_log(err.message.clone());
                            self.modal = Some(ModalState::Error {
                                title_key: "status.error",
                                message: err.message,
                            });
                        }
                    }
                }
                WorkerEvent::InstallFinished(msg) => {
                    finished = true;
                    self.push_log(msg);
                    self.status = TaskStatus::Idle;
                    if let BackendResolution::Ready { .. } =
                        resolve_backend(&self.config, self.session_use_flashrom)
                    {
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
        card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(
                        RichText::new(self.i18n.t("app.title"))
                            .size(19.0)
                            .strong()
                            .color(Color32::WHITE),
                    );
                    ui.label(
                        RichText::new(self.i18n.t("app.subtitle"))
                            .size(11.5)
                            .color(Color32::from_rgb(160, 170, 185)),
                    );
                });

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    // Voltage LED status pill
                    let (v_color, v_label) = voltage_badge(&self.i18n, self.active_voltage);
                    pill_badge(ui, v_color, v_label, true);

                    // PCB V1.2 GP8 (SPI_PROG#) isolation badge when supported by firmware
                    if let Some(isolated) = self.last_isol {
                        let (i_color, i_text) = if isolated {
                            (COLOR_1V8, self.i18n.t("gui.isol_on"))
                        } else {
                            (COLOR_OK, self.i18n.t("gui.isol_off"))
                        };
                        pill_badge(ui, i_color, i_text, false);
                    }

                    if let Some(ping) = &self.device_ping {
                        let rev = if self.has_isolation && self.mock_mode.is_none() {
                            " (V1.2)"
                        } else {
                            ""
                        };
                        let hw_fw = format!("HW: {}{rev}  FW: {}", ping.hw, ping.fw);
                        pill_badge(ui, Color32::from_rgb(99, 110, 123), &hw_fw, false);
                    }

                    if ui
                        .add_enabled(!self.is_busy(), egui::Button::new("⟳"))
                        .on_hover_text(self.i18n.t("app.refresh"))
                        .clicked()
                    {
                        self.refresh_devices();
                        self.reset_selected_chip();
                    }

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

                    egui::ComboBox::from_id_salt("device_combo")
                        .width(230.0)
                        .selected_text(selected_label)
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
                                    .selectable_value(&mut self.selected_device_idx, i, label)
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
                    if prev_idx != self.selected_device_idx || prev_mock != self.mock_mode {
                        self.reset_selected_chip();
                        self.refresh_devices();
                        if let Some(m) = self.mock_mode {
                            self.push_log(self.i18n.fmt("cli.mock_notice", &[("name", m.name())]));
                        }
                    }
                });
            });
        });
    }

    fn draw_toolbar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 10.0;

            // Backend selector
            ui.label(self.i18n.t("app.backend"));
            let active_res = resolve_backend(&self.config, self.session_use_flashrom);
            let backend_text = match &active_res {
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
            let prev_backend = self.config.backend;
            egui::ComboBox::from_id_salt("backend_combo")
                .width(145.0)
                .selected_text(backend_text)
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
                });
            if self.config.backend != prev_backend {
                self.session_use_flashrom = false;
                self.save_config();
                self.check_backend_on_startup();
            }

            ui.separator();

            // Language selector
            ui.label(self.i18n.t("app.language"));
            let locales = I18n::available_locales();
            let current_name = locales
                .iter()
                .find(|l| l.code == self.i18n.active_code())
                .map(|l| l.name)
                .unwrap_or("English");
            let mut chosen_lang = self.i18n.active_code().to_string();
            egui::ComboBox::from_id_salt("lang_combo")
                .width(115.0)
                .selected_text(current_name)
                .show_ui(ui, |ui| {
                    for loc in &locales {
                        ui.selectable_value(&mut chosen_lang, loc.code.to_string(), loc.name);
                    }
                });
            if chosen_lang != self.i18n.active_code() {
                self.i18n.set_language(&chosen_lang);
                self.config.language = Some(chosen_lang);
                self.save_config();
            }

            ui.separator();

            // SPI Clock
            ui.label(self.i18n.t("app.spi_speed"));
            let prev_speed = self.config.spi_speed.clone();
            egui::ComboBox::from_id_salt("spi_combo")
                .width(80.0)
                .selected_text(format!("{}Hz", self.config.spi_speed))
                .show_ui(ui, |ui| {
                    for &spd in ALLOWED_SPI_SPEEDS {
                        ui.selectable_value(
                            &mut self.config.spi_speed,
                            spd.to_string(),
                            format!("{spd}Hz"),
                        );
                    }
                });
            if self.config.spi_speed != prev_speed {
                self.save_config();
            }
            if let Some(hz) = self.last_actual_freq_hz
                && self.mock_mode.is_none()
            {
                ui.label(
                    RichText::new(
                        self.i18n
                            .fmt("gui.freq_actual", &[("freq", &format_freq_mhz(hz))]),
                    )
                    .size(11.0)
                    .color(Color32::from_rgb(150, 160, 175)),
                );
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button(self.i18n.t("app.settings")).clicked() {
                    self.show_settings = true;
                }
            });
        });
    }

    fn draw_chip_card(&mut self, ui: &mut egui::Ui) {
        card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(
                        RichText::new(self.i18n.t("chip.label"))
                            .size(11.5)
                            .color(Color32::from_rgb(155, 165, 180)),
                    );
                    if let Some(chip) = &self.selected_chip {
                        ui.label(
                            RichText::new(&chip.info.name)
                                .size(18.0)
                                .strong()
                                .color(Color32::WHITE),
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
                        ui.label(
                            RichText::new(format!("{vendor}  ·  {size_text}  ·  {bus}"))
                                .size(12.5)
                                .color(Color32::from_rgb(190, 198, 210)),
                        );
                    } else {
                        ui.label(
                            RichText::new(self.i18n.t("chip.none"))
                                .size(14.5)
                                .color(Color32::from_rgb(140, 150, 165)),
                        );
                    }
                });

                if let Some(chip) = &self.selected_chip {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let (color, text) = voltage_badge(&self.i18n, chip.voltage);
                        pill_badge(ui, color, text, true);
                    });
                }
            });

            if let Some(hash) = &self.last_sha256 {
                ui.add_space(4.0);
                ui.separator();
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(self.i18n.fmt("cli.sha256", &[("hash", hash)]))
                            .monospace()
                            .size(11.0)
                            .color(Color32::from_rgb(155, 200, 165)),
                    );
                    let recently_copied = self
                        .copied_feedback
                        .is_some_and(|t| t.elapsed().as_secs_f32() < 1.5);
                    let btn_text = if recently_copied {
                        self.i18n.t("gui.copied")
                    } else {
                        self.i18n.t("gui.copy_hash")
                    };
                    if ui.small_button(btn_text).clicked() {
                        ui.ctx().copy_text(hash.clone());
                        self.copied_feedback = Some(std::time::Instant::now());
                    }
                });
            }
        });
    }

    fn draw_actions(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let busy = self.is_busy();
        let has_device = self.current_target().is_some();
        let has_chip = self.selected_chip.is_some();

        card_frame().show(ui, |ui| {
            ui.vertical_centered(|ui| {
                let detect_btn = egui::Button::new(
                    RichText::new(self.i18n.t("actions.detect"))
                        .size(15.0)
                        .strong(),
                )
                .min_size(Vec2::new(260.0, 38.0));

                if ui
                    .add_enabled(!busy && has_device, detect_btn)
                    .on_disabled_hover_text(self.i18n.t("app.no_device"))
                    .clicked()
                {
                    self.start_detect_1v8(ctx);
                }

                ui.add_space(8.0);

                ui.horizontal(|ui| {
                    let btn_size = Vec2::new(130.0, 34.0);
                    let locked_tip = self.i18n.t("chip.locked_hint").to_owned();

                    if ui
                        .add_enabled(
                            !busy && has_chip,
                            egui::Button::new(RichText::new(self.i18n.t("actions.read")).size(14.0))
                                .min_size(btn_size),
                        )
                        .on_disabled_hover_text(&locked_tip)
                        .clicked()
                        && let Some(path) = rfd::FileDialog::new()
                            .add_filter("Binary", &["bin", "rom"])
                            .set_file_name("dump.bin")
                            .save_file()
                    {
                        self.start_read(ctx, path);
                    }

                    if ui
                        .add_enabled(
                            !busy && has_chip,
                            egui::Button::new(RichText::new(self.i18n.t("actions.prog")).size(14.0))
                                .min_size(btn_size),
                        )
                        .on_disabled_hover_text(&locked_tip)
                        .clicked()
                        && let Some(path) = rfd::FileDialog::new()
                            .add_filter("Binary", &["bin", "rom"])
                            .pick_file()
                    {
                        let file_size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                        if let Some(chip_size) =
                            self.selected_chip.as_ref().and_then(|c| c.info.size_bytes)
                            && file_size != chip_size
                        {
                            self.modal = Some(ModalState::SizeMismatch {
                                file_size,
                                chip_size,
                            });
                        } else {
                            self.start_prog(ctx, path);
                        }
                    }

                    let erase_btn = egui::Button::new(
                        RichText::new(self.i18n.t("actions.erase"))
                            .size(14.0)
                            .color(if !busy && has_chip {
                                Color32::from_rgb(255, 160, 155)
                            } else {
                                Color32::from_rgb(130, 130, 135)
                            }),
                    )
                    .min_size(btn_size);

                    if ui
                        .add_enabled(!busy && has_chip, erase_btn)
                        .on_disabled_hover_text(&locked_tip)
                        .clicked()
                    {
                        self.modal = Some(ModalState::ConfirmErase);
                    }

                    ui.add_space(12.0);

                    let cancel_btn = egui::Button::new(
                        RichText::new(self.i18n.t("app.cancel"))
                            .size(13.0)
                            .color(if busy {
                                Color32::WHITE
                            } else {
                                Color32::from_rgb(130, 130, 135)
                            }),
                    )
                    .fill(if busy {
                        COLOR_DANGER
                    } else {
                        Color32::from_rgb(38, 43, 53)
                    })
                    .min_size(Vec2::new(120.0, 34.0));

                    if ui.add_enabled(busy, cancel_btn).clicked() {
                        self.request_cancel();
                    }
                });

                ui.add_space(4.0);
                ui.checkbox(
                    &mut self.verify_after_write,
                    self.i18n.t("gui.verify_after_write"),
                );
                ui.label(
                    RichText::new(self.i18n.t("gui.power_limit_note"))
                        .size(11.0)
                        .color(Color32::from_rgb(145, 155, 170)),
                );
            });
        });
    }

    fn draw_progress(&mut self, ui: &mut egui::Ui) {
        let (label, frac, color) = match &self.status {
            TaskStatus::Idle => (self.i18n.t("status.idle").to_string(), 0.0, COLOR_3V3),
            TaskStatus::Running { label_key, percent } => {
                let text = match percent {
                    Some(p) => format!("{}  {}%", self.i18n.t(label_key), (p * 100.0).round() as u32),
                    None => self.i18n.t(label_key).to_string(),
                };
                (text, percent.unwrap_or(0.3), COLOR_3V3)
            }
            TaskStatus::Done(msg) => (msg.clone(), 1.0, COLOR_OK),
            TaskStatus::Cancelled => (self.i18n.t("status.cancelled").to_string(), 0.0, COLOR_1V8),
            TaskStatus::Error => (self.i18n.t("status.error").to_string(), 0.0, COLOR_DANGER),
        };

        let is_indeterminate = matches!(
            self.status,
            TaskStatus::Running { percent: None, .. }
        );

        ui.horizontal(|ui| {
            ui.label(RichText::new(label).strong().color(color));
        });
        let bar = egui::ProgressBar::new(frac)
            .animate(is_indeterminate)
            .fill(color)
            .desired_height(10.0);
        ui.add(bar);
    }

    fn draw_log(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let arrow = if self.log_expanded { "▾" } else { "▸" };
            if ui
                .button(format!("{arrow} {} ({})", self.i18n.t("app.log"), self.log_lines.len()))
                .clicked()
            {
                self.log_expanded = !self.log_expanded;
            }
            if ui.small_button(self.i18n.t("gui.copy_log")).clicked() {
                ui.ctx().copy_text(self.log_lines.join("\n"));
            }
            if ui.small_button(self.i18n.t("gui.clear_log")).clicked() {
                self.log_lines.clear();
            }
        });

        if self.log_expanded {
            egui::Frame::new()
                .fill(Color32::from_rgb(18, 21, 27))
                .stroke(Stroke::new(1.0, COLOR_CARD_BORDER))
                .corner_radius(CornerRadius::same(6))
                .inner_margin(8.0)
                .show(ui, |ui| {
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .stick_to_bottom(true)
                        .show(ui, |ui| {
                            for line in &self.log_lines {
                                ui.label(
                                    RichText::new(line)
                                        .monospace()
                                        .size(11.5)
                                        .color(Color32::from_rgb(198, 206, 218)),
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
        draw_backdrop(ctx);

        let mut open = self.show_settings;
        egui::Window::new(self.i18n.t("app.settings"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .min_width(480.0)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(self.i18n.t("gui.probe_speed"));
                    egui::ComboBox::from_id_salt("probe_speed_combo")
                        .selected_text(format!("{}Hz", self.config.probe_speed))
                        .show_ui(ui, |ui| {
                            for &s in PROBE_SPI_SPEEDS {
                                ui.selectable_value(
                                    &mut self.config.probe_speed,
                                    s.to_string(),
                                    format!("{s}Hz"),
                                );
                            }
                        });
                });

                ui.add_space(6.0);
                ui.checkbox(
                    &mut self.config.suppress_flashprog_prompt,
                    self.i18n.t("gui.suppress_prompt"),
                );

                ui.add_space(6.0);
                ui.label(self.i18n.t("gui.custom_flashprog"));
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.custom_fp_input).desired_width(300.0));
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
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.custom_fr_input).desired_width(300.0));
                    if ui.button(self.i18n.t("gui.browse")).clicked()
                        && let Some(p) = rfd::FileDialog::new().pick_file()
                    {
                        self.custom_fr_input = p.to_string_lossy().into_owned();
                    }
                    if ui.button(self.i18n.t("gui.clear")).clicked() {
                        self.custom_fr_input.clear();
                    }
                });

                ui.add_space(8.0);
                ui.separator();
                ui.horizontal(|ui| {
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
                            ui.selectable_value(&mut self.mock_mode, Some(MockMode::V18), "MOCK-1V8 (W25Q128FV)");
                            ui.selectable_value(&mut self.mock_mode, Some(MockMode::V33), "MOCK-3V3 (M25P10 on 3.3V)");
                            ui.selectable_value(&mut self.mock_mode, Some(MockMode::Multi), "MOCK-MULTI (MX25L6436)");
                            ui.selectable_value(&mut self.mock_mode, Some(MockMode::None), "MOCK-EMPTY (not found)");
                        });
                    if self.mock_mode != prev_mock {
                        self.reset_selected_chip();
                        self.refresh_devices();
                        if let Some(m) = self.mock_mode {
                            self.push_log(self.i18n.fmt("cli.mock_notice", &[("name", m.name())]));
                        }
                    }
                });

                ui.add_space(10.0);
                ui.separator();
                ui.label(RichText::new(self.i18n.t("gui.test_title")).strong());
                ui.label(
                    RichText::new(self.i18n.t("gui.test_warning"))
                        .size(11.5)
                        .color(Color32::from_rgb(245, 210, 130)),
                );
                ui.checkbox(
                    &mut self.test_board_disconnected,
                    self.i18n.t("gui.test_board_disconnected"),
                );
                ui.horizontal(|ui| {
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
                    let can_force_off = !self.is_busy() && self.current_target().is_some();
                    if ui
                        .add_enabled(can_force_off, egui::Button::new(self.i18n.t("gui.force_off")))
                        .on_hover_text(self.i18n.t("gui.force_off_hint"))
                        .clicked()
                    {
                        self.send_force_off();
                    }
                });
                if let Some((v, started)) = self.test_active {
                    let left = TEST_HOLD_TIMEOUT_SECS.saturating_sub(started.elapsed().as_secs());
                    ui.label(
                        RichText::new(self.i18n.fmt(
                            "gui.test_countdown",
                            &[
                                ("voltage", self.i18n.t(v.label_key())),
                                ("secs", &left.to_string()),
                            ],
                        ))
                        .color(if v == Voltage::V18 { COLOR_1V8 } else { COLOR_3V3 })
                        .strong(),
                    );
                }

                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui.button(self.i18n.t("gui.save_settings")).clicked() {
                        self.config.custom_flashprog_path =
                            (!self.custom_fp_input.trim().is_empty())
                                .then(|| PathBuf::from(self.custom_fp_input.trim()));
                        self.config.custom_flashrom_path =
                            (!self.custom_fr_input.trim().is_empty())
                                .then(|| PathBuf::from(self.custom_fr_input.trim()));
                        self.save_config();
                        self.show_settings = false;
                    }
                    if ui.button(self.i18n.t("app.close")).clicked() {
                        self.show_settings = false;
                    }
                });
            });

        if !open {
            self.show_settings = false;
        }
    }

    fn draw_modal(&mut self, ctx: &egui::Context) {
        let Some(modal) = self.modal.clone() else {
            return;
        };
        draw_backdrop(ctx);

        let mut next_modal = Some(modal.clone());
        let mut action_try_3v3 = false;
        let mut action_chip_selected: Option<SelectedChip> = None;
        let mut action_confirm_erase = false;
        let mut action_install_fp = false;
        let mut action_retry_detect = false;

        match modal {
            ModalState::Warn3v3 => {
                egui::Window::new(self.i18n.t("dialog.warn_3v3.title"))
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
                egui::Window::new(self.i18n.t("dialog.missing_flashprog.title"))
                    .collapsible(false)
                    .resizable(false)
                    .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                    .max_width(510.0)
                    .show(ctx, |ui| {
                        let body = if has_fr {
                            self.i18n.t("dialog.missing_flashprog.body_with_flashrom")
                        } else {
                            self.i18n.t("dialog.missing_flashprog.body_no_fallback")
                        };
                        ui.label(body);

                        if let Some(hint) = detect_linux_install_hint() {
                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(&hint.command_display)
                                        .monospace()
                                        .color(Color32::from_rgb(160, 200, 255)),
                                );
                                if ui
                                    .small_button(self.i18n.t("dialog.missing_flashprog.copy_command"))
                                    .clicked()
                                {
                                    ctx.copy_text(hint.command_display);
                                }
                            });
                        } else if cfg!(windows) {
                            ui.add_space(6.0);
                            ui.label(
                                RichText::new(self.i18n.t("cli.install_windows_hint"))
                                    .size(12.0)
                                    .color(Color32::from_rgb(180, 190, 205)),
                            );
                        }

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
                                next_modal = None;
                            }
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
            ModalState::SizeMismatch {
                file_size,
                chip_size,
            } => {
                let chip_name = self
                    .selected_chip
                    .as_ref()
                    .map(|c| c.info.name.as_str())
                    .unwrap_or("?");
                let body = self.i18n.fmt(
                    "dialog.size_mismatch.body",
                    &[
                        ("file_size", &file_size.to_string()),
                        ("chip", chip_name),
                        ("chip_size", &chip_size.to_string()),
                    ],
                );
                egui::Window::new(self.i18n.t("dialog.size_mismatch.title"))
                    .collapsible(false)
                    .resizable(false)
                    .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                    .max_width(450.0)
                    .show(ctx, |ui| {
                        ui.label(body);
                        ui.add_space(10.0);
                        if ui.button(self.i18n.t("app.ok")).clicked() {
                            next_modal = None;
                        }
                    });
            }
            ModalState::Error { title_key, message } => {
                egui::Window::new(self.i18n.t(title_key))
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
            self.last_sha256 = None;
            if needs_size {
                self.start_query_size(ctx, selected);
            }
        }
        if action_confirm_erase {
            self.start_erase(ctx);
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
            ui.spacing_mut().item_spacing.y = 10.0;
            self.draw_header(ui);
            self.draw_toolbar(ui);
            self.draw_chip_card(ui);
            self.draw_actions(ui, &ctx);
            self.draw_progress(ui);
            self.draw_log(ui);
        });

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
        .corner_radius(CornerRadius::same(8))
        .inner_margin(12.0)
}

fn pill_badge(ui: &mut egui::Ui, color: Color32, text: &str, dot: bool) {
    egui::Frame::new()
        .fill(Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 36))
        .stroke(Stroke::new(1.0, color))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(egui::Margin::symmetric(10, 4))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                if dot {
                    let (rect, _) = ui.allocate_exact_size(Vec2::splat(8.0), egui::Sense::hover());
                    ui.painter().circle_filled(rect.center(), 4.0, color);
                }
                ui.label(RichText::new(text).size(12.0).strong().color(color));
            });
        });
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

fn apply_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = Color32::from_rgb(20, 24, 31);
    visuals.window_fill = Color32::from_rgb(30, 35, 45);
    visuals.window_stroke = Stroke::new(1.0, COLOR_CARD_BORDER);
    visuals.widgets.inactive.bg_fill = Color32::from_rgb(42, 49, 61);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(56, 66, 82);
    ctx.set_visuals(visuals);
}
