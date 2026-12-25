# pico-programmer

Cross-platform (**Linux + Windows**) single-binary **GUI and CLI** host application
for the [`pico-serprog`](https://github.com/neur0ner25/pico-serprog) (`pico_norspi_prog_ver2`,
PCB rev `V1.2`) **1.8 V / 3.3 V** SPI NOR flash programmer.

> [!NOTE]
> **Status: `v0.1.0-alpha`** — software is tested end-to-end against real `flashprog` / `flashrom`
> using the `-p dummy` software emulator and built-in simulator mode. Live hardware validation
> on PCB rev `V1.2` is pending board arrival.

## Features

- **Single standalone executable** (Rust + `eframe`/`egui` with embedded Cyrillic font):
  - launches the **GUI** by default when started without arguments;
  - provides a full **CLI** via subcommands (`detect`, `read`, `prog`, `erase`, `list`, `test`, `off`, `config`).
- **Safety-first voltage & isolation workflow (`pico-serprog` `v0.3-alpha` / PCB `V1.2`):**
  - separates dual USB-CDC ports (`VID:PID 0xCafe:0x4021`) by OS USB interface metadata (`if 00` / `MI_00` Data, `if 02` / `MI_02` Control) without probing binary `CDC 0`;
  - **`Detect` always tries `1.8 V` first**; if nothing responds, drops to `0 V` and asks for confirmation with an explicit warning before probing at `3.3 V`;
  - **`Read`, `Prog`, `Verify`, `Batch`, and `Erase` stay locked** until a chip is selected from the `Detect` results;
  - **`Batch` runs Erase → Program → Verify** in one session without creating a backup;
  - **Smaller-than-chip images supported** on `Prog`, `Verify`, and `Batch` (via temporary `0xFF`-padded image and layout region);
  - **Checksums:** Dediprog **`ByteACC`** (32-bit byte sum), **`2's Comp`** (`~sum + 1`, plus `0xFF`-padded chip values for partial files), and **`SHA-256`** for both the selected file and read dumps;
  - RAII `PowerGuard` guarantees `off` on completion, error, cancellation, or `Ctrl+C`, and verifies `ACTIVE=OFF` + `ISOL=0` (`GP8` / `SPI_PROG#`);
  - displays hardware-matched voltage status (`OFF 0 V` gray, `1.8 V` yellow, `3.3 V` blue) and `ISOL: Hi-Z` / `ISOL: ON` badge;
  - built-in **multimeter power self-test** (`test 1v8` / `test 3v3` / `test off`, 30 s auto-off) with disconnect-board confirmation.
- **Pluggable flashing backend:**
  - supports both **`flashprog`** (default) and **`flashrom`** as external subprocesses (`1M`–`16M` SPI clock);
  - when `flashprog` is missing, offers a 3-button dialog (**Install** / **Don't remind again** / **Use flashrom**);
  - parses real `--progress` output from both `flashprog v1.6+` and `flashrom v1.8+`, reports elapsed time, throughput (kB/s / MB/s), actual achieved SPI frequency, and `SHA-256`.
- **Built-in `Dummy` simulator** for testing the full `Detect → Read → Prog → Erase` flow without hardware (persisted in `/tmp/pico-programmer-mock-*.bin`).
- **Community localization:** English (`en`) and Russian (`ru`) embedded via `build.rs`. Adding a language only requires dropping a `locales/<code>.toml` file and rebuilding (see [`locales/README.md`](locales/README.md)).

## Quick Start

### GUI (default)

```bash
./pico-programmer
```

On Windows, double-click `pico-programmer.exe` (built with `windows_subsystem = "windows"` so no console window flashes).

If no USB programmer is connected, the GUI defaults to the software `Dummy` simulator so you can test the entire UI safely without touching any hardware.

### CLI

```bash
pico-programmer list
pico-programmer detect                         # 1.8 V -> prompt before 3.3 V -> choose chip
pico-programmer detect --allow-3v3             # non-interactive scripts
pico-programmer read -o dump.bin               # runs detect automatically if -c/-v omitted
pico-programmer prog -i bios.bin               # verifies after write by default; supports smaller files
pico-programmer verify -i bios.bin             # verify flash against selected file
pico-programmer batch -i bios.bin              # Erase -> Program -> Verify (NO backup)
pico-programmer erase
pico-programmer install-help                   # install commands & Windows download links
pico-programmer test 1v8                       # multimeter check (disconnect target board!)
pico-programmer off                            # emergency MODE=OFF (0 V)
pico-programmer --lang en --backend flashrom config --show
pico-programmer config --reset-prompts
```

## Installing `flashprog` / `flashrom`

| Platform | `flashprog` (default) | `flashrom` |
|---|---|---|
| **Arch Linux** | `sudo pacman -S --needed flashprog` | `sudo pacman -S --needed flashrom` |
| **Ubuntu / Debian** | `sudo apt update && sudo apt install flashprog` | `sudo apt update && sudo apt install flashrom` |
| **Windows (binaries)** | No official upstream `.exe` yet — see [flashprog.org](https://flashprog.org/) / [SourceArcade/flashprog](https://github.com/SourceArcade/flashprog) | [therealdreg/flashrom_build_windows_x64](https://github.com/therealdreg/flashrom_build_windows_x64/releases/latest) or [MSYS2](https://www.msys2.org/): `pacman -S mingw-w64-ucrt-x86_64-flashrom` |

## Platform Setup

### Linux (`udev` rules)

Install [`packaging/99-pico-serprog.rules`](packaging/99-pico-serprog.rules) for non-root access, `ModemManager` protection (`ID_MM_DEVICE_IGNORE=1`), and stable symlinks (`/dev/pico-serprog-data`, `/dev/pico-serprog-ctrl`):

```bash
sudo cp packaging/99-pico-serprog.rules /etc/udev/rules.d/
sudo udevadm control --reload-rules && sudo udevadm trigger
```

### Windows (10 / 11)

Both USB-CDC interfaces bind automatically to the built-in `usbser.sys` driver (do **not** replace it with WinUSB/Zadig). Ports `COM10` and higher are automatically normalized to `\\.\COM10`.

Place `flashprog.exe` (or `flashrom.exe`) in `PATH`, next to `pico-programmer.exe`, in `%LOCALAPPDATA%\pico-programmer\bin\`, or select its path in **Settings**.

## Building from Source

```bash
# Run unit tests (+ live -p dummy tests if flashprog/flashrom are installed)
cargo test

# Linux release binary
cargo build --release

# Windows cross-compile from Linux (requires mingw-w64-gcc & x86_64-pc-windows-gnu target)
RUSTFLAGS="-C target-feature=+crt-static" cargo build --release --target x86_64-pc-windows-gnu
```

## Localization

See [`locales/README.md`](locales/README.md) to add a new translation. Run `cargo test` to verify key and `{placeholder}` parity against `locales/en.toml`.

## Third-Party Assets

- Embedded UI font [`assets/font-sans.ttf`](assets/font-sans.ttf): **Noto Sans Regular** (SIL Open Font License 1.1).

## License

Licensed under **GPL-3.0-only** — see [`LICENSE`](LICENSE).
