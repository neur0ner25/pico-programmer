# Packaging & Release Builds

## Linux `udev` rules

Install `99-pico-serprog.rules` to get non-root access, prevent `ModemManager`
from probing the USB CDC ports with AT commands, and create stable symlinks
`/dev/pico-serprog-data` and `/dev/pico-serprog-ctrl`:

```bash
sudo cp packaging/99-pico-serprog.rules /etc/udev/rules.d/
sudo udevadm control --reload-rules && sudo udevadm trigger
```

Unplug and replug the programmer after installing the rules.

## Manual terminal usage with symlinks

```bash
echo 1v8 > /dev/pico-serprog-ctrl
flashprog --progress -p serprog:dev=/dev/pico-serprog-data,spispeed=16M -r dump.bin
echo off > /dev/pico-serprog-ctrl
```

## Single-binary release builds

### Linux (`x86_64`)

```bash
cargo build --release
# Output: target/release/pico-programmer
```

### Windows (`x86_64` `.exe`, cross-compiled from Linux)

```bash
RUSTFLAGS="-C target-feature=+crt-static" cargo build --release --target x86_64-pc-windows-gnu
# Output: target/x86_64-pc-windows-gnu/release/pico-programmer.exe
```

On Windows 10/11, both CDC interfaces bind automatically to built-in `usbser.sys`
(do **not** replace the driver with WinUSB/Zadig).
