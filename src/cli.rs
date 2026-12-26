use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::process::{Command, ExitCode};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use clap::{Parser, Subcommand, ValueEnum};

use crate::backend::{
    BackendBinary, BackendResolution, CMD_ARCH_FLASHPROG, CMD_ARCH_FLASHROM, CMD_DEB_FLASHPROG,
    CMD_DEB_FLASHROM, CMD_MSYS2_FLASHROM, ChipInfo, FLASHPROG_GITHUB_URL, FLASHPROG_URL,
    FLASHROM_WIN_RELEASES_URL, MSYS2_URL, Stage, detect_linux_install_hint, resolve_backend,
};
use crate::config::{BackendKind, Config};
use crate::control::{
    ControlClient, ControlError, MockControlClient, SerialControlClient, TEST_HOLD_TIMEOUT_SECS,
    Voltage,
};
use crate::discovery::enumerate_devices;
use crate::i18n::I18n;
use crate::session::{
    DetectOutcome, FileChecksums, MockMode, OpStats, ProgrammerTarget, SelectedChip, SessionError,
    batch_flash, compute_checksums, detect_step_1v8, detect_step_3v3, erase_flash,
    format_freq_mhz, format_size, is_valid_spi_speed, prog_flash, query_flash_size, read_flash,
    verify_flash,
};

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum BackendArg {
    Flashprog,
    Flashrom,
}

impl From<BackendArg> for BackendKind {
    fn from(v: BackendArg) -> Self {
        match v {
            BackendArg::Flashprog => BackendKind::Flashprog,
            BackendArg::Flashrom => BackendKind::Flashrom,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum VoltageArg {
    #[value(name = "1v8", alias = "1.8v", alias = "1.8")]
    V18,
    #[value(name = "3v3", alias = "3.3v", alias = "3.3")]
    V33,
}

impl From<VoltageArg> for Voltage {
    fn from(v: VoltageArg) -> Self {
        match v {
            VoltageArg::V18 => Voltage::V18,
            VoltageArg::V33 => Voltage::V33,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum MockArg {
    #[value(name = "1v8")]
    V18,
    #[value(name = "3v3")]
    V33,
    Multi,
    None,
}

impl From<MockArg> for MockMode {
    fn from(v: MockArg) -> Self {
        match v {
            MockArg::V18 => MockMode::V18,
            MockArg::V33 => MockMode::V33,
            MockArg::Multi => MockMode::Multi,
            MockArg::None => MockMode::None,
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "pico-programmer",
    version,
    about = "1.8 V / 3.3 V SPI NOR flash programmer host (GUI by default, CLI via subcommands)"
)]
pub struct Cli {
    /// Override UI language (e.g. en, ru)
    #[arg(long, global = true)]
    pub lang: Option<String>,

    /// Override flashing backend
    #[arg(long, global = true, value_enum)]
    pub backend: Option<BackendArg>,

    /// Select specific programmer serial number
    #[arg(long, global = true)]
    pub serial: Option<String>,

    /// Override SPI clock for read/prog/erase (e.g. 4M, 10M, 16M)
    #[arg(long, global = true)]
    pub speed: Option<String>,

    /// Override conservative SPI clock for detect (default: 4M)
    #[arg(long, global = true)]
    pub probe_speed: Option<String>,

    /// Use an in-memory mock device backed by flashprog/flashrom dummy driver (no hardware touched)
    #[arg(long, global = true, value_enum)]
    pub mock: Option<MockArg>,

    #[command(subcommand)]
    pub command: Option<Commands>,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum TestArg {
    #[value(name = "1v8", alias = "1.8v", alias = "1.8")]
    V18,
    #[value(name = "3v3", alias = "3.3v", alias = "3.3")]
    V33,
    #[value(name = "off", alias = "0")]
    Off,
}

impl From<TestArg> for Voltage {
    fn from(v: TestArg) -> Self {
        match v {
            TestArg::V18 => Voltage::V18,
            TestArg::V33 => Voltage::V33,
            TestArg::Off => Voltage::Off,
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// List connected pico-serprog programmers
    List,
    /// Probe flash chip (1.8 V first, warns before trying 3.3 V)
    Detect {
        /// Allow falling back from 1.8 V to 3.3 V without interactive prompt
        #[arg(long)]
        allow_3v3: bool,
    },
    /// Read flash contents to a file
    Read {
        #[arg(short, long)]
        output: PathBuf,
        #[arg(short, long, value_enum)]
        voltage: Option<VoltageArg>,
        #[arg(short, long)]
        chip: Option<String>,
        #[arg(long)]
        allow_3v3: bool,
    },
    /// Write (and verify by default) a file to flash (files smaller than chip are supported)
    Prog {
        #[arg(short, long)]
        input: PathBuf,
        #[arg(short, long, value_enum)]
        voltage: Option<VoltageArg>,
        #[arg(short, long)]
        chip: Option<String>,
        #[arg(long)]
        no_verify: bool,
        #[arg(long)]
        allow_3v3: bool,
    },
    /// Verify flash contents against a file (supports files smaller than chip)
    Verify {
        #[arg(short, long)]
        input: PathBuf,
        #[arg(short, long, value_enum)]
        voltage: Option<VoltageArg>,
        #[arg(short, long)]
        chip: Option<String>,
        #[arg(long)]
        allow_3v3: bool,
    },
    /// Run Batch sequence: Erase -> Program -> Verify (NO backup is created)
    Batch {
        #[arg(short, long)]
        input: PathBuf,
        #[arg(short, long, value_enum)]
        voltage: Option<VoltageArg>,
        #[arg(short, long)]
        chip: Option<String>,
        /// Skip interactive erase confirmation
        #[arg(short, long)]
        yes: bool,
        #[arg(long)]
        allow_3v3: bool,
    },
    /// Show install commands (Arch, Ubuntu/Debian) and Windows download links for flashprog/flashrom
    InstallHelp,
    /// Erase the entire flash chip
    Erase {
        #[arg(short, long, value_enum)]
        voltage: Option<VoltageArg>,
        #[arg(short, long)]
        chip: Option<String>,
        #[arg(short, long)]
        yes: bool,
        #[arg(long)]
        allow_3v3: bool,
    },
    /// Immediately disarm target voltage (MODE=OFF, 0 V)
    Off,
    /// Hold output voltage ON for multimeter check (30 s auto-off; disconnect target board!)
    Test {
        #[arg(value_enum)]
        mode: TestArg,
        /// Skip interactive disconnect-board confirmation
        #[arg(short, long)]
        yes: bool,
    },
    /// View or modify persistent settings
    Config {
        #[arg(long)]
        reset_prompts: bool,
        #[arg(long, value_enum)]
        set_backend: Option<BackendArg>,
        #[arg(long)]
        set_lang: Option<String>,
        #[arg(long)]
        show: bool,
    },
}

pub enum CliAction {
    LaunchGui { mock: Option<MockMode> },
    Exit(ExitCode),
}

pub fn run_from_args() -> CliAction {
    let cli = Cli::parse();
    let mut config = Config::load().unwrap_or_default();
    if let Some(lang) = &cli.lang {
        config.language = Some(lang.clone());
    }
    if let Some(backend) = cli.backend {
        config.backend = backend.into();
    }
    let i18n = I18n::new(config.language.as_deref());
    if let Some(speed) = &cli.speed {
        let norm = speed.trim().to_ascii_uppercase();
        if !is_valid_spi_speed(&norm) {
            eprintln!(
                "{}: {}",
                i18n.t("status.error"),
                i18n.fmt("errors.invalid_speed", &[("speed", speed)])
            );
            return CliAction::Exit(ExitCode::FAILURE);
        }
        config.spi_speed = norm;
    }
    if let Some(probe_speed) = &cli.probe_speed {
        let norm = probe_speed.trim().to_ascii_uppercase();
        if !is_valid_spi_speed(&norm) {
            eprintln!(
                "{}: {}",
                i18n.t("status.error"),
                i18n.fmt("errors.invalid_speed", &[("speed", probe_speed)])
            );
            return CliAction::Exit(ExitCode::FAILURE);
        }
        config.probe_speed = norm;
    }
    let mock_mode = cli.mock.map(Into::into);

    let Some(command) = cli.command else {
        return CliAction::LaunchGui { mock: mock_mode };
    };

    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_clone = Arc::clone(&cancel);
    let _ = ctrlc::set_handler(move || {
        cancel_clone.store(true, Ordering::Relaxed);
    });

    match dispatch(command, &mut config, &i18n, cli.serial.as_deref(), mock_mode, cancel) {
        Ok(()) => CliAction::Exit(ExitCode::SUCCESS),
        Err(msg) => {
            eprintln!("{}: {msg}", i18n.t("status.error"));
            CliAction::Exit(ExitCode::FAILURE)
        }
    }
}

fn stage_label<'a>(i18n: &'a I18n, stage: Stage) -> &'a str {
    match stage {
        Stage::Probing => i18n.t("status.detecting_1v8"),
        Stage::Reading => i18n.t("status.reading"),
        Stage::Erasing => i18n.t("status.erasing"),
        Stage::Writing => i18n.t("status.writing"),
        Stage::Verifying => i18n.t("status.verifying"),
    }
}

fn dispatch(
    command: Commands,
    config: &mut Config,
    i18n: &I18n,
    serial_filter: Option<&str>,
    mock_mode: Option<MockMode>,
    cancel: Arc<AtomicBool>,
) -> Result<(), String> {
    match command {
        Commands::Config {
            reset_prompts,
            set_backend,
            set_lang,
            show,
        } => {
            let mut dirty = false;
            if reset_prompts {
                config.reset_prompts();
                dirty = true;
                println!("{}", i18n.t("cli.prompts_reset"));
            }
            if let Some(b) = set_backend {
                config.backend = b.into();
                dirty = true;
            }
            if let Some(lang) = set_lang {
                config.language = Some(lang);
                dirty = true;
            }
            if dirty {
                let path = config.save().map_err(|e| e.to_string())?;
                println!(
                    "{}",
                    i18n.fmt("cli.config_saved", &[("path", &path.to_string_lossy())])
                );
            }
            if show || !dirty {
                if let Ok(path) = Config::default_path() {
                    println!(
                        "{}",
                        i18n.fmt("cli.config_path", &[("path", &path.to_string_lossy())])
                    );
                }
                println!("backend: {}", config.backend.display_name());
                println!(
                    "language: {}",
                    config.language.as_deref().unwrap_or("auto")
                );
                println!(
                    "suppress_flashprog_prompt: {}",
                    config.suppress_flashprog_prompt
                );
                println!("spi_speed: {}", config.spi_speed);
                println!("probe_speed: {}", config.probe_speed);
            }
            Ok(())
        }
        Commands::List => {
            let devices = enumerate_devices();
            if devices.is_empty() {
                println!("{}", i18n.t("cli.no_devices"));
                return Ok(());
            }
            println!("{}", i18n.t("cli.found_devices"));
            for dev in devices {
                let info = SerialControlClient::open(&dev.ctrl_port)
                    .and_then(|mut c| {
                        let ping = c.ping()?;
                        let st = c.status().ok();
                        Ok((ping, st))
                    })
                    .map(|(p, st)| {
                        let rev = if st.as_ref().is_some_and(|s| s.has_isolation_support()) {
                            " (V1.2)"
                        } else {
                            ""
                        };
                        let isol = match st.and_then(|s| s.isolated) {
                            Some(true) => " ISOL=1",
                            Some(false) => " ISOL=0",
                            None => "",
                        };
                        format!("HW={}{rev} FW={}{isol}", p.hw, p.fw)
                    })
                    .unwrap_or_else(|e| format!("ctrl error: {e}"));
                println!(
                    "  serial={} data={} ctrl={} ({info})",
                    dev.serial, dev.data_port, dev.ctrl_port
                );
            }
            Ok(())
        }
        Commands::Off => {
            let (_target, mut ctrl) = open_target(serial_filter, mock_mode, i18n)?;
            ctrl.off()
                .map_err(|e| i18n.fmt("errors.control_error", &[("msg", &e.to_string())]))?;
            println!("{}", i18n.t("cli.power_off_ok"));
            Ok(())
        }
        Commands::Test { mode, yes } => {
            let voltage: Voltage = mode.into();
            let (_target, mut ctrl) = open_target(serial_filter, mock_mode, i18n)?;
            if voltage == Voltage::Off {
                ctrl.test_off().map_err(|e| format_control_err(i18n, e))?;
                println!("{}", i18n.t("gui.test_stopped_log"));
                return Ok(());
            }

            if !yes {
                if !io::stdin().is_terminal() {
                    return Err(i18n.t("errors.test_confirm_required").to_string());
                }
                eprintln!("{}", i18n.t("gui.test_title"));
                eprintln!("{}", i18n.t("gui.test_warning"));
                if !prompt_yes_no(&format!("{} [y/N]: ", i18n.t("gui.test_board_disconnected"))) {
                    return Err(i18n.t("errors.cancelled").to_string());
                }
            }

            ctrl.test_mode(voltage)
                .map_err(|e| format_control_err(i18n, e))?;
            println!(
                "{}",
                i18n.fmt(
                    "gui.test_active_log",
                    &[("voltage", i18n.t(voltage.label_key()))]
                )
            );
            for left in (1..=TEST_HOLD_TIMEOUT_SECS).rev() {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                eprint!(
                    "\r{}",
                    i18n.fmt(
                        "gui.test_countdown",
                        &[
                            ("voltage", i18n.t(voltage.label_key())),
                            ("secs", &left.to_string()),
                        ]
                    )
                );
                let _ = io::stderr().flush();
                std::thread::sleep(std::time::Duration::from_secs(1));
            }
            eprintln!();
            let _ = ctrl.test_off();
            println!("{}", i18n.t("gui.test_stopped_log"));
            Ok(())
        }
        Commands::Detect { allow_3v3 } => {
            let backend = resolve_backend_cli(config, i18n)?;
            let (target, mut ctrl) = open_target(serial_filter, mock_mode, i18n)?;
            let selected = run_detect_interactive(
                &backend,
                &target,
                ctrl.as_mut(),
                &config.probe_speed,
                allow_3v3,
                cancel,
                i18n,
            )?;
            print_selected_chip(&selected, i18n);
            Ok(())
        }
        Commands::Read {
            output,
            voltage,
            chip,
            allow_3v3,
        } => {
            let backend = resolve_backend_cli(config, i18n)?;
            let (target, mut ctrl) = open_target(serial_filter, mock_mode, i18n)?;
            let selected = resolve_chip(
                &backend,
                &target,
                ctrl.as_mut(),
                voltage.map(Into::into),
                chip,
                &config.probe_speed,
                allow_3v3,
                Arc::clone(&cancel),
                i18n,
            )?;
            print_selected_chip(&selected, i18n);

            let stats = read_flash(
                &backend,
                &target,
                ctrl.as_mut(),
                &selected,
                &output,
                &config.spi_speed,
                cancel,
                |ev| {
                    eprint!("\r{} {:>3}%", stage_label(i18n, ev.stage), ev.percent);
                    let _ = io::stderr().flush();
                },
                |_| {},
            )
            .map_err(|e| format_session_err(i18n, e))?;
            eprintln!();
            if let Ok(cs) = compute_checksums(&output, selected.info.size_bytes) {
                print_checksums(&cs, i18n);
            }
            print_op_stats(&stats, i18n);
            Ok(())
        }
        Commands::InstallHelp => {
            print_install_help(i18n);
            Ok(())
        }
        Commands::Prog {
            input,
            voltage,
            chip,
            no_verify,
            allow_3v3,
        } => {
            if !input.is_file() {
                return Err(i18n.fmt(
                    "errors.file_missing",
                    &[("path", &input.to_string_lossy())],
                ));
            }
            let backend = resolve_backend_cli(config, i18n)?;
            let (target, mut ctrl) = open_target(serial_filter, mock_mode, i18n)?;
            let selected = resolve_chip(
                &backend,
                &target,
                ctrl.as_mut(),
                voltage.map(Into::into),
                chip,
                &config.probe_speed,
                allow_3v3,
                Arc::clone(&cancel),
                i18n,
            )?;
            print_selected_chip(&selected, i18n);

            let file_len = validate_input_size(&input, &selected, i18n)?;
            if let Some(chip_size) = selected.info.size_bytes
                && file_len < chip_size
            {
                eprintln!(
                    "{}",
                    i18n.fmt(
                        "gui.partial_note",
                        &[
                            ("file_size", &file_len.to_string()),
                            ("chip_size", &chip_size.to_string()),
                        ],
                    )
                );
            }
            if let Ok(cs) = compute_checksums(&input, selected.info.size_bytes) {
                print_checksums(&cs, i18n);
            }

            let stats = prog_flash(
                &backend,
                &target,
                ctrl.as_mut(),
                &selected,
                &input,
                !no_verify,
                &config.spi_speed,
                cancel,
                |ev| {
                    eprint!("\r{} {:>3}%", stage_label(i18n, ev.stage), ev.percent);
                    let _ = io::stderr().flush();
                },
                |_| {},
            )
            .map_err(|e| format_session_err(i18n, e))?;
            eprintln!();
            print_op_stats(&stats, i18n);
            Ok(())
        }
        Commands::Verify {
            input,
            voltage,
            chip,
            allow_3v3,
        } => {
            if !input.is_file() {
                return Err(i18n.fmt(
                    "errors.file_missing",
                    &[("path", &input.to_string_lossy())],
                ));
            }
            let backend = resolve_backend_cli(config, i18n)?;
            let (target, mut ctrl) = open_target(serial_filter, mock_mode, i18n)?;
            let selected = resolve_chip(
                &backend,
                &target,
                ctrl.as_mut(),
                voltage.map(Into::into),
                chip,
                &config.probe_speed,
                allow_3v3,
                Arc::clone(&cancel),
                i18n,
            )?;
            print_selected_chip(&selected, i18n);
            let _ = validate_input_size(&input, &selected, i18n)?;
            if let Ok(cs) = compute_checksums(&input, selected.info.size_bytes) {
                print_checksums(&cs, i18n);
            }

            let stats = verify_flash(
                &backend,
                &target,
                ctrl.as_mut(),
                &selected,
                &input,
                &config.spi_speed,
                cancel,
                |ev| {
                    eprint!("\r{} {:>3}%", stage_label(i18n, ev.stage), ev.percent);
                    let _ = io::stderr().flush();
                },
                |_| {},
            )
            .map_err(|e| format_session_err(i18n, e))?;
            eprintln!();
            print_op_stats(&stats, i18n);
            Ok(())
        }
        Commands::Batch {
            input,
            voltage,
            chip,
            yes,
            allow_3v3,
        } => {
            if !input.is_file() {
                return Err(i18n.fmt(
                    "errors.file_missing",
                    &[("path", &input.to_string_lossy())],
                ));
            }
            let backend = resolve_backend_cli(config, i18n)?;
            let (target, mut ctrl) = open_target(serial_filter, mock_mode, i18n)?;
            let selected = resolve_chip(
                &backend,
                &target,
                ctrl.as_mut(),
                voltage.map(Into::into),
                chip,
                &config.probe_speed,
                allow_3v3,
                Arc::clone(&cancel),
                i18n,
            )?;
            print_selected_chip(&selected, i18n);

            let file_len = validate_input_size(&input, &selected, i18n)?;
            let is_partial = selected.info.size_bytes.is_some_and(|cs| file_len < cs);
            let file_name = input
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| input.to_string_lossy().into_owned());

            if !yes {
                if !io::stdin().is_terminal() {
                    return Err(i18n.t("errors.batch_confirm_required").to_string());
                }
                let body_key = if is_partial {
                    "dialog.batch.body_partial"
                } else {
                    "dialog.batch.body"
                };
                let warn = i18n.fmt(
                    body_key,
                    &[
                        ("chip", &selected.info.name),
                        ("size", &format_size(selected.info.size_bytes)),
                        ("voltage", i18n.t(selected.voltage.label_key())),
                        ("file", &file_name),
                        ("file_size", &format_size(Some(file_len))),
                    ],
                );
                eprintln!("{warn}");
                if !prompt_yes_no(i18n.t("cli.prompt_erase_question")) {
                    return Err(i18n.t("errors.cancelled").to_string());
                }
            }

            if let Ok(cs) = compute_checksums(&input, selected.info.size_bytes) {
                print_checksums(&cs, i18n);
            }

            let stats = batch_flash(
                &backend,
                &target,
                ctrl.as_mut(),
                &selected,
                &input,
                &config.spi_speed,
                cancel,
                |bp| {
                    let prefix = i18n.fmt(
                        "gui.batch_step",
                        &[
                            ("step", &bp.step.to_string()),
                            ("total", &bp.total_steps.to_string()),
                            ("stage", stage_label(i18n, bp.event.stage)),
                        ],
                    );
                    eprint!("\r{prefix} {:>3}%", bp.event.percent);
                    let _ = io::stderr().flush();
                },
                |_| {},
            )
            .map_err(|e| format_session_err(i18n, e))?;
            eprintln!();
            print_op_stats(&stats, i18n);
            Ok(())
        }
        Commands::Erase {
            voltage,
            chip,
            yes,
            allow_3v3,
        } => {
            let backend = resolve_backend_cli(config, i18n)?;
            let (target, mut ctrl) = open_target(serial_filter, mock_mode, i18n)?;
            let selected = resolve_chip(
                &backend,
                &target,
                ctrl.as_mut(),
                voltage.map(Into::into),
                chip,
                &config.probe_speed,
                allow_3v3,
                Arc::clone(&cancel),
                i18n,
            )?;
            print_selected_chip(&selected, i18n);

            if !yes {
                if !io::stdin().is_terminal() {
                    return Err(i18n.t("errors.erase_confirm_required").to_string());
                }
                let warn = i18n.fmt(
                    "dialog.erase.body",
                    &[
                        ("chip", &selected.info.name),
                        ("size", &format_size(selected.info.size_bytes)),
                        ("voltage", i18n.t(selected.voltage.label_key())),
                    ],
                );
                eprintln!("{warn}");
                if !prompt_yes_no(i18n.t("cli.prompt_erase_question")) {
                    return Err(i18n.t("errors.cancelled").to_string());
                }
            }

            let stats = erase_flash(
                &backend,
                &target,
                ctrl.as_mut(),
                &selected,
                &config.spi_speed,
                cancel,
                |ev| {
                    eprint!("\r{} {:>3}%", stage_label(i18n, ev.stage), ev.percent);
                    let _ = io::stderr().flush();
                },
                |_| {},
            )
            .map_err(|e| format_session_err(i18n, e))?;
            eprintln!();
            print_op_stats(&stats, i18n);
            Ok(())
        }
    }
}

fn open_target(
    serial_filter: Option<&str>,
    mock_mode: Option<MockMode>,
    i18n: &I18n,
) -> Result<(ProgrammerTarget, Box<dyn ControlClient>), String> {
    if let Some(mode) = mock_mode {
        eprintln!(
            "{}",
            i18n.fmt("cli.mock_notice", &[("name", mode.name())])
        );
        let backing_image = match mode {
            MockMode::None => None,
            _ => Some(
                std::env::temp_dir()
                    .join(format!("pico-programmer-{}.bin", mode.name().to_ascii_lowercase())),
            ),
        };
        return Ok((
            ProgrammerTarget::Mock {
                mode,
                backing_image,
            },
            Box::new(MockControlClient::default()),
        ));
    }

    let devices = enumerate_devices();
    if devices.is_empty() {
        return Err(i18n.t("errors.no_device").to_string());
    }

    let chosen = if let Some(serial) = serial_filter {
        devices
            .into_iter()
            .find(|d| d.serial == serial)
            .ok_or_else(|| i18n.fmt("errors.device_not_found", &[("serial", serial)]))?
    } else if devices.len() == 1 {
        devices.into_iter().next().expect("len == 1")
    } else {
        return Err(i18n.t("errors.multiple_devices").to_string());
    };

    let ctrl = SerialControlClient::open(&chosen.ctrl_port)
        .map_err(|e| i18n.fmt("errors.control_error", &[("msg", &e.to_string())]))?;
    Ok((ProgrammerTarget::Hardware(chosen), Box::new(ctrl)))
}

fn resolve_backend_cli(config: &mut Config, i18n: &I18n) -> Result<BackendBinary, String> {
    let mut session_use_flashrom = false;
    loop {
        match resolve_backend(config, session_use_flashrom) {
            BackendResolution::Ready {
                binary,
                is_fallback,
            } => {
                if is_fallback {
                    eprintln!("{}", i18n.t("cli.using_fallback_flashrom"));
                }
                return Ok(binary);
            }
            BackendResolution::MissingBoth => {
                print_install_help(i18n);
                return Err(i18n.t("errors.no_backend").to_string());
            }
            BackendResolution::MissingSelected { kind } => {
                print_install_help(i18n);
                return Err(i18n.fmt(
                    "errors.backend_missing",
                    &[("backend", kind.display_name())],
                ));
            }
            BackendResolution::PromptInstallFlashprog { flashrom_available } => {
                let has_fr = flashrom_available.is_some();
                if !io::stdin().is_terminal() {
                    print_install_help(i18n);
                    return if has_fr {
                        Err(i18n.t("dialog.missing_flashprog.body_with_flashrom").to_string())
                    } else {
                        Err(i18n.t("dialog.missing_flashprog.body_no_fallback").to_string())
                    };
                }

                eprintln!("{}", i18n.t("dialog.missing_flashprog.title"));
                eprintln!(
                    "{}",
                    if has_fr {
                        i18n.t("dialog.missing_flashprog.body_with_flashrom")
                    } else {
                        i18n.t("dialog.missing_flashprog.body_no_fallback")
                    }
                );
                print_install_help(i18n);
                let prompt = if has_fr {
                    i18n.t("cli.prompt_backend_choice")
                } else {
                    i18n.t("cli.prompt_backend_choice_no_fr")
                };
                match prompt_line(prompt).trim().to_ascii_lowercase().as_str() {
                    "i" | "install" => {
                        if let Some(hint) = detect_linux_install_hint() {
                            eprintln!("{}", i18n.t("cli.install_command_hint"));
                            eprintln!("  {}", hint.command_display);
                            let mut cmd = Command::new("sudo");
                            cmd.args(&hint.command);
                            let _ = cmd.status();
                        } else {
                            eprintln!("{}", i18n.t("cli.install_windows_hint"));
                            return Err(i18n.t("errors.no_backend").to_string());
                        }
                    }
                    "n" | "never" => {
                        config.suppress_flashprog_prompt = true;
                        let _ = config.save();
                        if !has_fr {
                            return Err(i18n.t("errors.no_backend").to_string());
                        }
                        session_use_flashrom = true;
                    }
                    "f" | "flashrom" if has_fr => {
                        session_use_flashrom = true;
                    }
                    "q" | "quit" | "" => {
                        return Err(i18n.t("errors.cancelled").to_string());
                    }
                    _ => {
                        eprintln!("{}", i18n.t("cli.invalid_choice"));
                    }
                }
            }
        }
    }
}

fn resolve_chip(
    backend: &BackendBinary,
    target: &ProgrammerTarget,
    ctrl: &mut dyn ControlClient,
    explicit_voltage: Option<Voltage>,
    explicit_chip: Option<String>,
    probe_speed: &str,
    allow_3v3: bool,
    cancel: Arc<AtomicBool>,
    i18n: &I18n,
) -> Result<SelectedChip, String> {
    if let (Some(voltage), Some(chip_name)) = (explicit_voltage, explicit_chip) {
        let size_bytes = query_flash_size(
            backend,
            target,
            ctrl,
            voltage,
            &chip_name,
            probe_speed,
            cancel,
            |_| {},
        )
        .map_err(|e| format_session_err(i18n, e))?
        .ok_or_else(|| i18n.t("errors.invalid_size").to_string())?;
        return Ok(SelectedChip {
            info: ChipInfo {
                vendor: None,
                name: chip_name,
                size_bytes: Some(size_bytes),
                bus: Some("SPI".to_string()),
            },
            voltage,
            device_serial: target.serial().to_string(),
        });
    }

    run_detect_interactive(backend, target, ctrl, probe_speed, allow_3v3, cancel, i18n)
}

fn run_detect_interactive(
    backend: &BackendBinary,
    target: &ProgrammerTarget,
    ctrl: &mut dyn ControlClient,
    probe_speed: &str,
    allow_3v3: bool,
    cancel: Arc<AtomicBool>,
    i18n: &I18n,
) -> Result<SelectedChip, String> {
    eprintln!("{}", i18n.t("status.detecting_1v8"));
    let first = detect_step_1v8(
        backend,
        target,
        ctrl,
        probe_speed,
        Arc::clone(&cancel),
        |_| {},
    )
    .map_err(|e| e.to_string())?;

    let (voltage, chips) = match first {
        DetectOutcome::Found { voltage, chips } => (voltage, chips),
        DetectOutcome::Cancelled => return Err(i18n.t("errors.cancelled").to_string()),
        DetectOutcome::NotFound => return Err(i18n.t("chip.not_found").to_string()),
        DetectOutcome::Need3v3Confirm => {
            if !allow_3v3 {
                if !io::stdin().is_terminal() {
                    return Err(i18n.t("errors.allow_3v3_required").to_string());
                }
                eprintln!();
                eprintln!("{}", i18n.t("dialog.warn_3v3.title"));
                eprintln!("{}", i18n.t("dialog.warn_3v3.body"));
                if !prompt_yes_no(i18n.t("cli.prompt_3v3_question")) {
                    return Err(i18n.t("errors.cancelled").to_string());
                }
            }
            eprintln!("{}", i18n.t("status.detecting_3v3"));
            match detect_step_3v3(backend, target, ctrl, probe_speed, Arc::clone(&cancel), |_| {})
                .map_err(|e| e.to_string())?
            {
                DetectOutcome::Found { voltage, chips } => (voltage, chips),
                DetectOutcome::Cancelled => return Err(i18n.t("errors.cancelled").to_string()),
                DetectOutcome::NotFound | DetectOutcome::Need3v3Confirm => {
                    return Err(i18n.t("chip.not_found").to_string());
                }
            }
        }
    };

    let mut chosen = choose_chip_interactive(chips, voltage, i18n)?;
    if chosen.size_bytes.is_none() {
        let bytes = query_flash_size(
            backend,
            target,
            ctrl,
            voltage,
            &chosen.name,
            probe_speed,
            cancel,
            |_| {},
        )
        .map_err(|e| format_session_err(i18n, e))?
        .ok_or_else(|| i18n.t("errors.invalid_size").to_string())?;
        chosen.size_bytes = Some(bytes);
    }

    Ok(SelectedChip {
        info: chosen,
        voltage,
        device_serial: target.serial().to_string(),
    })
}

fn choose_chip_interactive(
    mut chips: Vec<ChipInfo>,
    voltage: Voltage,
    i18n: &I18n,
) -> Result<ChipInfo, String> {
    if chips.len() == 1 {
        return Ok(chips.remove(0));
    }

    eprintln!(
        "{}",
        i18n.fmt(
            "chip.select_body",
            &[("voltage", i18n.t(voltage.label_key()))]
        )
    );
    for (idx, chip) in chips.iter().enumerate() {
        let vendor = chip.vendor.as_deref().unwrap_or("-");
        let size = format_size(chip.size_bytes);
        eprintln!("  [{}] {} ({vendor}, {size})", idx + 1, chip.name);
    }

    if !io::stdin().is_terminal() {
        return Err(i18n.t("errors.chip_required").to_string());
    }

    loop {
        let prompt = i18n.fmt("cli.prompt_chip_question", &[("max", &chips.len().to_string())]);
        let ans = prompt_line(&prompt);
        if let Ok(num) = ans.trim().parse::<usize>() {
            if num == 0 {
                return Err(i18n.t("errors.cancelled").to_string());
            }
            if (1..=chips.len()).contains(&num) {
                return Ok(chips.remove(num - 1));
            }
        }
        eprintln!("{}", i18n.t("cli.invalid_choice"));
    }
}

fn format_control_err(i18n: &I18n, err: ControlError) -> String {
    match err {
        ControlError::PowerOnAborted => i18n.t("errors.power_on_aborted").to_string(),
        other => i18n.fmt("errors.control_error", &[("msg", &other.to_string())]),
    }
}

fn format_session_err(i18n: &I18n, err: SessionError) -> String {
    match err {
        SessionError::PowerRejected => i18n.t("errors.power_rejected").to_string(),
        SessionError::EmptyFile => i18n.t("errors.empty_file").to_string(),
        SessionError::FileTooLarge {
            file_size,
            chip_size,
        } => i18n.fmt(
            "errors.file_too_large",
            &[
                ("file_size", &file_size.to_string()),
                ("chip_size", &chip_size.to_string()),
            ],
        ),
        SessionError::VerifyMismatch { detail, .. } => match detail {
            Some(d) => format!("{}: {d}", i18n.t("result.verify_mismatch_title")),
            None => i18n.t("result.verify_mismatch_title").to_string(),
        },
        SessionError::SafeOffFailed(msg) => {
            format!("{} ({msg})", i18n.t("errors.safe_off_warning"))
        }
        SessionError::Control(e) => format_control_err(i18n, e),
        SessionError::Cancelled => i18n.t("errors.cancelled").to_string(),
        other => other.to_string(),
    }
}

fn validate_input_size(
    input: &PathBuf,
    selected: &SelectedChip,
    i18n: &I18n,
) -> Result<u64, String> {
    let file_len = std::fs::metadata(input).map_err(|e| e.to_string())?.len();
    if file_len == 0 {
        return Err(i18n.t("errors.empty_file").to_string());
    }
    if let Some(chip_size) = selected.info.size_bytes
        && file_len > chip_size
    {
        return Err(i18n.fmt(
            "errors.file_too_large",
            &[
                ("file_size", &file_len.to_string()),
                ("chip_size", &chip_size.to_string()),
            ],
        ));
    }
    Ok(file_len)
}

fn print_checksums(cs: &FileChecksums, i18n: &I18n) {
    println!("{}", i18n.t("gui.checksums_header"));
    if let (Some(p_acc), Some(p_twos)) = (cs.padded_byte_acc, cs.padded_twos_comp) {
        println!(
            "  {}: {} ({})",
            i18n.t("gui.byte_acc"),
            FileChecksums::format_hex32(cs.dediprog_byte_acc),
            i18n.fmt("gui.padded_suffix", &[("sum", &FileChecksums::format_hex32(p_acc))])
        );
        println!(
            "  {}: {} ({})",
            i18n.t("gui.twos_comp"),
            FileChecksums::format_hex32(cs.dediprog_twos_comp),
            i18n.fmt("gui.padded_suffix", &[("sum", &FileChecksums::format_hex32(p_twos))])
        );
    } else {
        println!(
            "  {}: {}",
            i18n.t("gui.byte_acc"),
            FileChecksums::format_hex32(cs.dediprog_byte_acc)
        );
        println!(
            "  {}: {}",
            i18n.t("gui.twos_comp"),
            FileChecksums::format_hex32(cs.dediprog_twos_comp)
        );
    }
    println!("  {}", i18n.fmt("cli.sha256", &[("hash", &cs.sha256)]));
}

fn print_install_help(i18n: &I18n) {
    println!("{}", i18n.t("gui.install_links_title"));
    println!();
    println!("{}", i18n.t("gui.install_arch"));
    println!("  {CMD_ARCH_FLASHPROG}");
    println!("  {CMD_ARCH_FLASHROM}");
    println!();
    println!("{}", i18n.t("gui.install_deb"));
    println!("  {CMD_DEB_FLASHPROG}");
    println!("  {CMD_DEB_FLASHROM}");
    println!();
    println!("{}", i18n.t("gui.install_windows"));
    println!("  flashrom: {FLASHROM_WIN_RELEASES_URL}");
    println!("  MSYS2:    {MSYS2_URL}  ->  {CMD_MSYS2_FLASHROM}");
    println!("  flashprog: {FLASHPROG_URL} ({FLASHPROG_GITHUB_URL})");
    println!("  {}", i18n.t("gui.install_win_note"));
}

fn print_op_stats(stats: &OpStats, i18n: &I18n) {
    let secs = format!("{:.1}", stats.duration.as_secs_f64());
    if let Some(rate) = stats.format_throughput() {
        println!(
            "{}",
            i18n.fmt("gui.op_done_stats", &[("secs", &secs), ("rate", &rate)])
        );
    } else {
        println!("{}", i18n.fmt("gui.op_done_time", &[("secs", &secs)]));
    }
    if let Some(hz) = stats.actual_freq_hz {
        println!(
            "{}",
            i18n.fmt("gui.freq_actual", &[("freq", &format_freq_mhz(hz))])
        );
    }
    if stats.safe_off_warning {
        eprintln!("{}", i18n.t("errors.safe_off_warning"));
    }
}

fn print_selected_chip(selected: &SelectedChip, i18n: &I18n) {
    println!(
        "{}",
        i18n.fmt(
            "cli.selected_chip",
            &[
                ("chip", &selected.info.name),
                ("size", &format_size(selected.info.size_bytes)),
                ("voltage", i18n.t(selected.voltage.label_key())),
            ]
        )
    );
}

fn prompt_line(prompt: &str) -> String {
    eprint!("{prompt}");
    let _ = io::stderr().flush();
    let mut line = String::new();
    let _ = io::stdin().read_line(&mut line);
    line
}

fn prompt_yes_no(prompt: &str) -> bool {
    matches!(
        prompt_line(prompt).trim().to_ascii_lowercase().as_str(),
        "y" | "yes" | "д" | "да"
    )
}
