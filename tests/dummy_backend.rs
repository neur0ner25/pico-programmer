use std::fs;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use pico_programmer::backend::{
    ChipInfo, ProbeResult, ProgressParser, Stage, build_erase_args, build_flash_size_args,
    build_probe_args, build_read_args, build_write_args, find_backend, parse_flash_size,
    parse_probe_output, run_streaming,
};
use pico_programmer::config::{BackendKind, Config};
use pico_programmer::control::{MockControlClient, Voltage};
use pico_programmer::session::{
    MockMode, ProgrammerTarget, SelectedChip, SessionError, batch_flash, prog_flash, verify_flash,
};

fn run_dummy_roundtrip(kind: BackendKind) {
    let config = Config::default();
    let Some(bin) = find_backend(kind, &config) else {
        eprintln!("skipping {:?} dummy test (binary not installed)", kind);
        return;
    };

    // 1. No chip found
    let out = run_streaming(
        &bin.path,
        &build_probe_args("dummy:bus=spi"),
        Arc::new(AtomicBool::new(false)),
        |_| {},
    )
    .expect("probe no chip");
    assert_eq!(parse_probe_output(&out.lines.join("\n")), ProbeResult::NotFound);

    // 2. Single chip
    let out = run_streaming(
        &bin.path,
        &build_probe_args("dummy:emulate=W25Q128FV"),
        Arc::new(AtomicBool::new(false)),
        |_| {},
    )
    .expect("probe single chip");
    match parse_probe_output(&out.lines.join("\n")) {
        ProbeResult::Single(chip) => {
            assert_eq!(chip.name, "W25Q128.V");
            assert_eq!(chip.size_bytes, Some(16 * 1024 * 1024));
        }
        other => panic!("{kind:?}: expected Single, got {other:?}"),
    }

    // 3. Multiple matches + exact --flash-size query
    let out = run_streaming(
        &bin.path,
        &build_probe_args("dummy:emulate=MX25L6436"),
        Arc::new(AtomicBool::new(false)),
        |_| {},
    )
    .expect("probe multi match");
    match parse_probe_output(&out.lines.join("\n")) {
        ProbeResult::Multiple(chips) => {
            assert!(chips.iter().any(|c| c.name == "MX25L6405D"));
        }
        other => panic!("{kind:?}: expected Multiple, got {other:?}"),
    }

    let out = run_streaming(
        &bin.path,
        &build_flash_size_args("dummy:emulate=MX25L6436", "MX25L6405D"),
        Arc::new(AtomicBool::new(false)),
        |_| {},
    )
    .expect("flash-size query");
    assert!(out.success);
    assert_eq!(parse_flash_size(&out.lines.join("\n")), Some(8_388_608));

    // 4. Write -> Read -> Verify contents -> Erase on a 128 KB RAM/temp-file emulated chip
    let tmp = std::env::temp_dir().join(format!(
        "pico-programmer-dummy-{}-{}",
        kind.binary_stem(),
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).expect("create temp dir");

    let backing = tmp.join("chip.bin");
    let src = tmp.join("src.bin");
    let dst = tmp.join("dst.bin");
    let prog = format!("dummy:emulate=M25P10.RES,image={}", backing.display());

    let pattern: Vec<u8> = (0..(128 * 1024)).map(|i| ((i * 37 + 13) & 0xFF) as u8).collect();
    fs::write(&src, &pattern).expect("write src pattern");

    let mut write_parser = ProgressParser::new();
    let mut write_events = Vec::new();
    let out = run_streaming(
        &bin.path,
        &build_write_args(&prog, "M25P10", &src, true),
        Arc::new(AtomicBool::new(false)),
        |line| write_events.extend(write_parser.feed_line(line)),
    )
    .expect("write dummy");
    assert!(out.success, "{kind:?} write failed: {:?}", out.lines);
    assert!(write_events.iter().any(|e| e.stage == Stage::Writing));
    assert!(write_events.iter().any(|e| e.stage == Stage::Verifying));

    let mut read_parser = ProgressParser::new();
    let mut read_events = Vec::new();
    let out = run_streaming(
        &bin.path,
        &build_read_args(&prog, "M25P10", &dst),
        Arc::new(AtomicBool::new(false)),
        |line| read_events.extend(read_parser.feed_line(line)),
    )
    .expect("read dummy");
    assert!(out.success, "{kind:?} read failed: {:?}", out.lines);
    assert!(read_events.iter().any(|e| e.stage == Stage::Reading && e.percent == 100));
    assert_eq!(fs::read(&dst).expect("read dst"), pattern);

    let mut erase_parser = ProgressParser::new();
    let mut erase_events = Vec::new();
    let out = run_streaming(
        &bin.path,
        &build_erase_args(&prog, "M25P10"),
        Arc::new(AtomicBool::new(false)),
        |line| erase_events.extend(erase_parser.feed_line(line)),
    )
    .expect("erase dummy");
    assert!(out.success, "{kind:?} erase failed: {:?}", out.lines);
    assert!(erase_events.iter().any(|e| e.stage == Stage::Erasing));
    assert!(fs::read(&backing).expect("read backing").iter().all(|&b| b == 0xFF));

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn dummy_roundtrip_flashprog() {
    run_dummy_roundtrip(BackendKind::Flashprog);
}

#[test]
fn dummy_roundtrip_flashrom() {
    run_dummy_roundtrip(BackendKind::Flashrom);
}

fn run_partial_and_batch_roundtrip(kind: BackendKind) {
    let config = Config::default();
    let Some(bin) = find_backend(kind, &config) else {
        eprintln!("skipping {:?} partial/batch dummy test (binary not installed)", kind);
        return;
    };

    let tmp = std::env::temp_dir().join(format!(
        "pico-programmer-batch-{}-{}",
        kind.binary_stem(),
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).expect("create temp dir");

    let backing = tmp.join("chip.bin");
    let aligned_file = tmp.join("aligned_16k.bin");
    let unaligned_file = tmp.join("unaligned_12345.bin");

    // Pre-fill virtual 128 KB chip with 0xAA to prove partial Prog preserves untouched tail.
    fs::write(&backing, vec![0xAAu8; 128 * 1024]).expect("init chip");
    let aligned_data: Vec<u8> = (0..(16 * 1024)).map(|i| ((i * 19 + 5) & 0xFF) as u8).collect();
    fs::write(&aligned_file, &aligned_data).expect("write aligned");

    let unaligned_data: Vec<u8> = (0..12_345).map(|i| ((i * 31 + 7) & 0xFF) as u8).collect();
    fs::write(&unaligned_file, &unaligned_data).expect("write unaligned");

    let target = ProgrammerTarget::Mock {
        mode: MockMode::V33,
        backing_image: Some(backing.clone()),
    };
    let selected = SelectedChip {
        info: ChipInfo {
            vendor: Some("Micron".into()),
            name: "M25P10".into(),
            size_bytes: Some(128 * 1024),
            bus: Some("SPI".into()),
        },
        voltage: Voltage::V33,
        device_serial: "MOCK-3V3".into(),
    };
    let mut ctrl = MockControlClient::default();

    // 1. Partial aligned Prog (16 KB on 128 KB chip) + Verify
    prog_flash(
        &bin,
        &target,
        &mut ctrl,
        &selected,
        &aligned_file,
        true,
        "4M",
        Arc::new(AtomicBool::new(false)),
        |_| {},
        |_| {},
    )
    .expect("partial aligned prog");
    let chip_after_prog = fs::read(&backing).expect("read chip");
    assert_eq!(&chip_after_prog[..aligned_data.len()], aligned_data.as_slice());
    assert!(
        chip_after_prog[32 * 1024..].iter().all(|&b| b == 0xAA),
        "{kind:?}: tail beyond 32 KB sector must remain untouched 0xAA"
    );
    verify_flash(
        &bin,
        &target,
        &mut ctrl,
        &selected,
        &aligned_file,
        "4M",
        Arc::new(AtomicBool::new(false)),
        |_| {},
        |_| {},
    )
    .expect("partial aligned verify");

    // 2. Batch (Erase -> Program -> Verify, NO backup) with unaligned 12345 B file
    let mut batch_steps = Vec::new();
    let mut log_lines = Vec::new();
    batch_flash(
        &bin,
        &target,
        &mut ctrl,
        &selected,
        &unaligned_file,
        "4M",
        Arc::new(AtomicBool::new(false)),
        |bp| batch_steps.push(bp.step),
        |line| log_lines.push(line.to_string()),
    )
    .expect("batch unaligned");
    assert!(batch_steps.contains(&1));
    assert!(batch_steps.contains(&2));
    assert!(batch_steps.contains(&3));
    assert!(
        log_lines.iter().all(|l| !l.contains("exceeds total value")),
        "{kind:?}: noisy flashrom resize spam should be filtered"
    );
    assert_eq!(
        log_lines.iter().filter(|l| l.starts_with("$ ")).count(),
        1,
        "{kind:?}: Batch must run as a single backend invocation to hold VCC_SW/SPI_PROG# continuously"
    );
    let chip_after_batch = fs::read(&backing).expect("read chip after batch");
    assert_eq!(
        &chip_after_batch[..unaligned_data.len()],
        unaligned_data.as_slice()
    );
    assert!(
        chip_after_batch[unaligned_data.len()..].iter().all(|&b| b == 0xFF),
        "{kind:?}: entire tail after Batch erase must be 0xFF"
    );
    assert_eq!(ctrl.snapshot().current_mode, Voltage::Off);

    // 3. Verify mismatch must return VerifyMismatch (not generic CommandFailed)
    let mismatch_err = verify_flash(
        &bin,
        &target,
        &mut ctrl,
        &selected,
        &aligned_file,
        "4M",
        Arc::new(AtomicBool::new(false)),
        |_| {},
        |_| {},
    )
    .expect_err("expected VerifyMismatch");
    assert!(
        matches!(mismatch_err, SessionError::VerifyMismatch { .. }),
        "{kind:?}: expected VerifyMismatch, got {mismatch_err:?}"
    );
    assert_eq!(ctrl.snapshot().current_mode, Voltage::Off);

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn dummy_partial_and_batch_flashprog() {
    run_partial_and_batch_roundtrip(BackendKind::Flashprog);
}

#[test]
fn dummy_partial_and_batch_flashrom() {
    run_partial_and_batch_roundtrip(BackendKind::Flashrom);
}
