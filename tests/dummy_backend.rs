use std::fs;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use pico_programmer::backend::{
    ProbeResult, ProgressParser, Stage, build_erase_args, build_flash_size_args, build_probe_args,
    build_read_args, build_write_args, find_backend, parse_flash_size, parse_probe_output,
    run_streaming,
};
use pico_programmer::config::{BackendKind, Config};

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
