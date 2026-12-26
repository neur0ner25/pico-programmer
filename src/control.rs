//! ASCII control protocol client for `pico-serprog` CDC 1 (`"Serprog Control"`).
//!
//! Commands implemented in `pico-serprog/main.c` (`v0.3-alpha`, PCB rev `V1.2`):
//! - `ping`     -> `OK PONG HW=VER2 FW=0.2`
//! - `status`   -> `OK MODE=OFF ACTIVE=OFF SPI=0 FREQ=10000000 TEST=0 ISOL=0`
//!                 (`ISOL` is absent on older `v0.2` firmware — parsed as `Option<bool>`)
//! - `1v8`      -> `OK MODE=1V8 ACTIVE=OFF`
//! - `3v3`      -> `OK MODE=3V3 ACTIVE=OFF`
//! - `off`      -> `OK MODE=OFF ACTIVE=OFF`
//! - `test 1v8` -> `OK MODE=1V8 ACTIVE=1V8 TEST=1` (or `ERR POWER_ON_ABORTED`, 30 s auto-off)
//! - `test 3v3` -> `OK MODE=3V3 ACTIVE=3V3 TEST=1` (or `ERR POWER_ON_ABORTED`, 30 s auto-off)
//! - `test off` -> `OK MODE=... ACTIVE=OFF TEST=0`
//!
//! Note: `ctrl_cdc_task()` runs only between `serprog` commands (`service_idle_housekeeping`),
//! so do not poll `status` during active SPI transfers. Serial timeout is set to `2500 ms`
//! to safely cover `IO_TIMEOUT_MS` (2000 ms) + `RAIL_DISCHARGE_DELAY_MS` (75 ms) +
//! `SPI_ISOLATE_DELAY_MS` (10 ms) + `RAIL_SETTLE_DELAY_MS` (15 ms).

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use thiserror::Error;

use crate::backend::normalize_windows_com_port;

/// Covers firmware `IO_TIMEOUT_MS` (2000 ms) + power sequencing (75 + 10 + 15 ms) + USB margin.
pub const CTRL_SERIAL_TIMEOUT: Duration = Duration::from_millis(2500);
/// Matches firmware `TEST_HOLD_TIMEOUT_MS` (30 s auto-off during multimeter check).
pub const TEST_HOLD_TIMEOUT_SECS: u64 = 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Voltage {
    Off,
    V18,
    V33,
}

impl Voltage {
    pub fn ctrl_cmd(self) -> &'static str {
        match self {
            Voltage::Off => "off",
            Voltage::V18 => "1v8",
            Voltage::V33 => "3v3",
        }
    }

    pub fn test_cmd(self) -> &'static str {
        match self {
            Voltage::Off => "test off",
            Voltage::V18 => "test 1v8",
            Voltage::V33 => "test 3v3",
        }
    }

    pub fn cli_name(self) -> &'static str {
        match self {
            Voltage::Off => "off",
            Voltage::V18 => "1v8",
            Voltage::V33 => "3v3",
        }
    }

    pub fn label_key(self) -> &'static str {
        match self {
            Voltage::Off => "status.off",
            Voltage::V18 => "status.v18",
            Voltage::V33 => "status.v33",
        }
    }

    pub fn parse_token(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" | "0" | "0v" => Some(Voltage::Off),
            "1v8" | "1.8v" | "1.8" => Some(Voltage::V18),
            "3v3" | "3.3v" | "3.3" => Some(Voltage::V33),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PingInfo {
    pub hw: String,
    pub fw: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CtrlStatus {
    pub mode: Voltage,
    pub active: Voltage,
    pub spi_enabled: bool,
    pub freq_hz: u32,
    pub test_hold: bool,
    /// `GP8` (`SPI_PROG#` active-LOW isolation) state on PCB rev `V1.2`.
    /// `None` on older `v0.2` firmware that omits `ISOL=`.
    pub isolated: Option<bool>,
}

impl CtrlStatus {
    /// Returns `true` when firmware reports the `V1.2` `ISOL=` field.
    pub fn has_isolation_support(&self) -> bool {
        self.isolated.is_some()
    }

    /// Returns `true` only when `VCC_SW` is off and `SPI_PROG#` is not reported active.
    pub fn is_safe_idle(&self) -> bool {
        self.active == Voltage::Off && self.isolated != Some(true)
    }
}

#[derive(Debug, Error)]
pub enum ControlError {
    #[error("failed to open control port {port}: {source}")]
    Open {
        port: String,
        #[source]
        source: serialport::Error,
    },
    #[error("I/O error on control port: {0}")]
    Io(#[from] std::io::Error),
    #[error("device returned error: {0}")]
    Device(String),
    #[error("power-on aborted by device (USB suspend / reset / DTR drop)")]
    PowerOnAborted,
    #[error("unexpected response from device: {0}")]
    UnexpectedResponse(String),
}

pub trait ControlClient: Send {
    fn ping(&mut self) -> Result<PingInfo, ControlError>;
    fn status(&mut self) -> Result<CtrlStatus, ControlError>;
    fn set_mode(&mut self, voltage: Voltage) -> Result<Voltage, ControlError>;
    fn test_mode(&mut self, voltage: Voltage) -> Result<CtrlStatus, ControlError>;
    fn test_off(&mut self) -> Result<CtrlStatus, ControlError> {
        self.test_mode(Voltage::Off)
    }
    fn off(&mut self) -> Result<(), ControlError> {
        self.set_mode(Voltage::Off).map(|_| ())
    }
}

fn parse_kv_pairs(s: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for tok in s.split_whitespace() {
        if let Some((k, v)) = tok.split_once('=') {
            map.insert(k.to_ascii_uppercase(), v.to_string());
        }
    }
    map
}

fn map_device_err(err: &str) -> ControlError {
    if err.trim().eq_ignore_ascii_case("POWER_ON_ABORTED") {
        ControlError::PowerOnAborted
    } else {
        ControlError::Device(err.trim().to_string())
    }
}

pub fn parse_ping_response(line: &str) -> Result<PingInfo, ControlError> {
    let trimmed = line.trim();
    if let Some(err) = trimmed.strip_prefix("ERR ") {
        return Err(map_device_err(err));
    }
    let Some(rest) = trimmed.strip_prefix("OK PONG") else {
        return Err(ControlError::UnexpectedResponse(trimmed.to_string()));
    };
    let kv = parse_kv_pairs(rest);
    Ok(PingInfo {
        hw: kv.get("HW").cloned().unwrap_or_else(|| "?".to_string()),
        fw: kv.get("FW").cloned().unwrap_or_else(|| "?".to_string()),
    })
}

pub fn parse_status_response(line: &str) -> Result<CtrlStatus, ControlError> {
    let trimmed = line.trim();
    if let Some(err) = trimmed.strip_prefix("ERR ") {
        return Err(map_device_err(err));
    }
    let Some(rest) = trimmed.strip_prefix("OK ") else {
        return Err(ControlError::UnexpectedResponse(trimmed.to_string()));
    };
    let kv = parse_kv_pairs(rest);
    let mode = kv
        .get("MODE")
        .and_then(|v| Voltage::parse_token(v))
        .ok_or_else(|| ControlError::UnexpectedResponse(trimmed.to_string()))?;
    let active = kv
        .get("ACTIVE")
        .and_then(|v| Voltage::parse_token(v))
        .unwrap_or(Voltage::Off);
    let spi_enabled = kv.get("SPI").is_some_and(|v| v == "1");
    let freq_hz = kv.get("FREQ").and_then(|v| v.parse().ok()).unwrap_or(0);
    let test_hold = kv.get("TEST").is_some_and(|v| v == "1");
    let isolated = kv.get("ISOL").and_then(|v| match v.as_str() {
        "1" => Some(true),
        "0" => Some(false),
        _ => None,
    });

    Ok(CtrlStatus {
        mode,
        active,
        spi_enabled,
        freq_hz,
        test_hold,
        isolated,
    })
}

pub fn parse_mode_response(line: &str) -> Result<Voltage, ControlError> {
    let trimmed = line.trim();
    if let Some(err) = trimmed.strip_prefix("ERR ") {
        return Err(map_device_err(err));
    }
    let Some(rest) = trimmed.strip_prefix("OK ") else {
        return Err(ControlError::UnexpectedResponse(trimmed.to_string()));
    };
    let kv = parse_kv_pairs(rest);
    kv.get("MODE")
        .and_then(|v| Voltage::parse_token(v))
        .ok_or_else(|| ControlError::UnexpectedResponse(trimmed.to_string()))
}

pub struct SerialControlClient {
    port: Box<dyn serialport::SerialPort>,
}

impl SerialControlClient {
    pub fn open(port_name: &str) -> Result<Self, ControlError> {
        let open_name = if cfg!(windows) {
            normalize_windows_com_port(port_name)
        } else {
            port_name.to_string()
        };

        let mut port = serialport::new(&open_name, 115_200)
            .timeout(CTRL_SERIAL_TIMEOUT)
            .open()
            .map_err(|source| ControlError::Open {
                port: port_name.to_string(),
                source,
            })?;
        // Assert DTR on CDC 1 for reliable Windows usbser.sys handling.
        // Firmware `tud_cdc_line_state_cb` watches CDC 0 only, so this never affects SPI.
        let _ = port.write_data_terminal_ready(true);
        let _ = port.clear(serialport::ClearBuffer::All);
        Ok(Self { port })
    }

    fn send_command(&mut self, cmd: &str) -> Result<String, ControlError> {
        let payload = format!("{cmd}\r\n");
        self.port.write_all(payload.as_bytes())?;
        self.port.flush()?;

        // Read byte-by-byte until '\n' so no trailing bytes from multi-line replies
        // are ever swallowed and discarded by a temporary BufReader buffer.
        let mut buf = Vec::with_capacity(128);
        let mut byte = [0u8; 1];
        loop {
            match self.port.read(&mut byte) {
                Ok(0) => {
                    if buf.is_empty() {
                        return Err(ControlError::UnexpectedResponse(
                            "empty response (EOF)".to_string(),
                        ));
                    }
                    break;
                }
                Ok(_) => {
                    if byte[0] == b'\n' {
                        break;
                    }
                    if byte[0] != b'\r' && buf.len() < 1024 {
                        buf.push(byte[0]);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            }
        }
        Ok(String::from_utf8_lossy(&buf).trim().to_string())
    }
}

impl ControlClient for SerialControlClient {
    fn ping(&mut self) -> Result<PingInfo, ControlError> {
        let first = self.send_command("ping")?;
        if let Ok(info) = parse_ping_response(&first) {
            return Ok(info);
        }
        // Retry once after clearing stale bytes (e.g. leftover ModemManager probe or terminal input).
        let _ = self.port.clear(serialport::ClearBuffer::Input);
        let second = self.send_command("ping")?;
        parse_ping_response(&second)
    }

    fn status(&mut self) -> Result<CtrlStatus, ControlError> {
        let resp = self.send_command("status")?;
        parse_status_response(&resp)
    }

    fn set_mode(&mut self, voltage: Voltage) -> Result<Voltage, ControlError> {
        let resp = self.send_command(voltage.ctrl_cmd())?;
        let mode = parse_mode_response(&resp)?;
        if mode != voltage {
            return Err(ControlError::UnexpectedResponse(format!(
                "requested {}, device reported {resp}",
                voltage.ctrl_cmd()
            )));
        }
        Ok(mode)
    }

    fn test_mode(&mut self, voltage: Voltage) -> Result<CtrlStatus, ControlError> {
        let resp = self.send_command(voltage.test_cmd())?;
        let status = parse_status_response(&resp)?;
        if voltage != Voltage::Off && status.active != voltage {
            return Err(ControlError::UnexpectedResponse(format!(
                "requested {}, device reported {resp}",
                voltage.test_cmd()
            )));
        }
        Ok(status)
    }
}

/// In-memory fake control client used by unit tests and `--mock` / `Dummy` mode.
#[derive(Debug, Clone)]
pub struct MockControlState {
    pub current_mode: Voltage,
    pub active: Voltage,
    pub isolated: bool,
    pub test_hold: bool,
    pub has_isolation_field: bool,
    pub freq_hz: u32,
    pub fail_next_test: Option<ControlErrorKind>,
    pub fail_off_count: u32,
    pub history: Vec<Voltage>,
    pub hw: String,
    pub fw: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlErrorKind {
    PowerOnAborted,
}

impl Default for MockControlState {
    fn default() -> Self {
        Self {
            current_mode: Voltage::Off,
            active: Voltage::Off,
            isolated: false,
            test_hold: false,
            has_isolation_field: true,
            freq_hz: 10_000_000,
            fail_next_test: None,
            fail_off_count: 0,
            history: Vec::new(),
            hw: "MOCK".to_string(),
            fw: "0.2".to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct MockControlClient {
    pub state: Arc<Mutex<MockControlState>>,
}

impl Default for MockControlClient {
    fn default() -> Self {
        Self {
            state: Arc::new(Mutex::new(MockControlState::default())),
        }
    }
}

impl MockControlClient {
    pub fn snapshot(&self) -> MockControlState {
        self.state.lock().expect("mock lock").clone()
    }
}

impl ControlClient for MockControlClient {
    fn ping(&mut self) -> Result<PingInfo, ControlError> {
        let st = self.state.lock().expect("mock lock");
        Ok(PingInfo {
            hw: st.hw.clone(),
            fw: st.fw.clone(),
        })
    }

    fn status(&mut self) -> Result<CtrlStatus, ControlError> {
        let st = self.state.lock().expect("mock lock");
        Ok(CtrlStatus {
            mode: st.current_mode,
            active: st.active,
            spi_enabled: st.active != Voltage::Off,
            freq_hz: st.freq_hz,
            test_hold: st.test_hold,
            isolated: st.has_isolation_field.then_some(st.isolated),
        })
    }

    fn set_mode(&mut self, voltage: Voltage) -> Result<Voltage, ControlError> {
        let mut st = self.state.lock().expect("mock lock");
        if voltage == Voltage::Off && st.fail_off_count > 0 {
            st.fail_off_count -= 1;
            return Err(ControlError::Device("MOCK_OFF_FAILED".to_string()));
        }
        st.current_mode = voltage;
        st.test_hold = false;
        if voltage == Voltage::Off {
            st.active = Voltage::Off;
            st.isolated = false;
        }
        st.history.push(voltage);
        Ok(voltage)
    }

    fn test_mode(&mut self, voltage: Voltage) -> Result<CtrlStatus, ControlError> {
        let mut st = self.state.lock().expect("mock lock");
        if let Some(kind) = st.fail_next_test.take() {
            return match kind {
                ControlErrorKind::PowerOnAborted => Err(ControlError::PowerOnAborted),
            };
        }
        if voltage == Voltage::Off {
            st.active = Voltage::Off;
            st.isolated = false;
            st.test_hold = false;
        } else {
            st.current_mode = voltage;
            st.active = voltage;
            st.isolated = true;
            st.test_hold = true;
        }
        st.history.push(voltage);
        Ok(CtrlStatus {
            mode: st.current_mode,
            active: st.active,
            spi_enabled: st.active != Voltage::Off,
            freq_hz: st.freq_hz,
            test_hold: st.test_hold,
            isolated: st.has_isolation_field.then_some(st.isolated),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_exact_v02_and_v03_firmware_responses() {
        assert_eq!(
            parse_ping_response("OK PONG HW=VER2 FW=0.2\r\n").unwrap(),
            PingInfo {
                hw: "VER2".into(),
                fw: "0.2".into(),
            }
        );
        assert_eq!(
            parse_mode_response("OK MODE=1V8 ACTIVE=OFF\r\n").unwrap(),
            Voltage::V18
        );
        assert_eq!(
            parse_mode_response("OK MODE=3V3 ACTIVE=OFF\r\n").unwrap(),
            Voltage::V33
        );
        assert_eq!(
            parse_mode_response("OK MODE=OFF ACTIVE=OFF\r\n").unwrap(),
            Voltage::Off
        );

        // Older v0.2 status (no ISOL field)
        let st_v02 =
            parse_status_response("OK MODE=1V8 ACTIVE=1V8 SPI=1 FREQ=10000000 TEST=0\r\n").unwrap();
        assert_eq!(st_v02.isolated, None);
        assert!(!st_v02.has_isolation_support());
        assert!(!st_v02.is_safe_idle());

        // New v0.3-alpha (PCB V1.2) status with ISOL=1 even while ACTIVE=OFF (75 ms discharge window)
        let st_v12 =
            parse_status_response("OK MODE=OFF ACTIVE=OFF SPI=0 FREQ=15625000 TEST=0 ISOL=1\r\n")
                .unwrap();
        assert_eq!(st_v12.isolated, Some(true));
        assert!(st_v12.has_isolation_support());
        assert_eq!(st_v12.freq_hz, 15_625_000);
        assert!(!st_v12.is_safe_idle());

        let st_safe =
            parse_status_response("OK MODE=OFF ACTIVE=OFF SPI=0 FREQ=15625000 TEST=0 ISOL=0\r\n")
                .unwrap();
        assert!(st_safe.is_safe_idle());

        assert!(matches!(
            parse_mode_response("ERR UNKNOWN_CMD"),
            Err(ControlError::Device(msg)) if msg == "UNKNOWN_CMD"
        ));
        assert!(matches!(
            parse_status_response("ERR POWER_ON_ABORTED\r\n"),
            Err(ControlError::PowerOnAborted)
        ));
    }

    #[test]
    fn mock_test_mode_tracks_isolation_and_aborts() {
        let mut ctrl = MockControlClient::default();
        let st = ctrl.test_mode(Voltage::V18).unwrap();
        assert_eq!(st.active, Voltage::V18);
        assert_eq!(st.isolated, Some(true));
        assert!(st.test_hold);

        let st = ctrl.test_off().unwrap();
        assert_eq!(st.active, Voltage::Off);
        assert_eq!(st.isolated, Some(false));
        assert!(!st.test_hold);
        assert!(st.is_safe_idle());

        ctrl.state.lock().unwrap().fail_next_test = Some(ControlErrorKind::PowerOnAborted);
        assert!(matches!(
            ctrl.test_mode(Voltage::V33),
            Err(ControlError::PowerOnAborted)
        ));
    }
}
