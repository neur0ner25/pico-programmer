//! Cross-platform discovery of `pico-serprog` dual-CDC composite USB devices.
//!
//! Matches `VID:PID 0xCafe:0x4021` (from `pico-serprog/usb_descriptors.c`):
//! - Interface 0 (`if 00` / `MI_00`): `"Serprog Data"` (binary `serprog`)
//! - Interface 2 (`if 02` / `MI_02`): `"Serprog Control"` (ASCII CLI)
//!
//! We deliberately resolve both ports using OS USB metadata (Linux sysfs / Windows SetupAPI)
//! instead of probing unknown ports with `ping`, so binary CDC 0 is never polluted.

pub const USB_VID: u16 = 0xCAFE;
pub const USB_PID: u16 = 0x4021;
pub const DATA_INTERFACE_NUM: u8 = 0;
pub const CTRL_INTERFACE_NUM: u8 = 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DevicePorts {
    pub serial: String,
    pub data_port: String,
    pub ctrl_port: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawCdcInterface {
    pub group_key: String,
    pub serial: String,
    pub interface_num: u8,
    pub port_name: String,
}

/// Groups raw USB-CDC interfaces into paired `(Data = if 0, Control = if 2)` programmers.
pub fn pair_interfaces(interfaces: Vec<RawCdcInterface>) -> Vec<DevicePorts> {
    use std::collections::BTreeMap;

    #[derive(Default)]
    struct Partial {
        serial: String,
        data: Option<String>,
        ctrl: Option<String>,
    }

    let mut groups: BTreeMap<String, Partial> = BTreeMap::new();
    for item in interfaces {
        let entry = groups.entry(item.group_key).or_default();
        if entry.serial.is_empty() && !item.serial.is_empty() {
            entry.serial = item.serial;
        }
        match item.interface_num {
            DATA_INTERFACE_NUM => entry.data = Some(item.port_name),
            CTRL_INTERFACE_NUM => entry.ctrl = Some(item.port_name),
            _ => {}
        }
    }

    let mut out = Vec::new();
    for (group_key, p) in groups {
        if let (Some(data_port), Some(ctrl_port)) = (p.data, p.ctrl) {
            let serial = if p.serial.is_empty() {
                group_key
            } else {
                p.serial
            };
            out.push(DevicePorts {
                serial,
                data_port,
                ctrl_port,
            });
        }
    }
    out.sort_by(|a, b| a.serial.cmp(&b.serial).then(a.data_port.cmp(&b.data_port)));
    out
}

/// Extracts `MI_XX` interface index from a Windows PnP device instance ID (case-insensitive).
pub fn parse_windows_mi_number(instance_id: &str) -> Option<u8> {
    let upper = instance_id.to_ascii_uppercase();
    let idx = upper.find("&MI_")?;
    let hex = upper.get(idx + 4..idx + 6)?;
    u8::from_str_radix(hex, 16).ok()
}

/// Returns `true` if a Windows PnP device instance ID matches our `VID:PID`.
pub fn matches_windows_vid_pid(instance_id: &str, vid: u16, pid: u16) -> bool {
    let upper = instance_id.to_ascii_uppercase();
    let vid_pat = format!("VID_{vid:04X}");
    let pid_pat = format!("PID_{pid:04X}");
    upper.contains(&vid_pat) && upper.contains(&pid_pat)
}

/// Extracts the serial / instance suffix from a parent USB device ID like `USB\VID_CAFE&PID_4021\E661...`.
pub fn extract_windows_serial(parent_id: &str) -> Option<String> {
    let last = parent_id.rsplit('\\').next()?.trim();
    (!last.is_empty()).then(|| last.to_string())
}

#[cfg(target_os = "linux")]
pub fn enumerate_devices() -> Vec<DevicePorts> {
    use std::fs;
    use std::path::Path;

    let tty_root = Path::new("/sys/class/tty");
    let Ok(entries) = fs::read_dir(tty_root) else {
        return Vec::new();
    };

    let mut found = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with("ttyACM") && !name_str.starts_with("ttyUSB") {
            continue;
        }

        let dev_link = entry.path().join("device");
        let Ok(iface_dir) = fs::canonicalize(&dev_link) else {
            continue;
        };
        let Ok(iface_hex) = fs::read_to_string(iface_dir.join("bInterfaceNumber")) else {
            continue;
        };
        let Ok(interface_num) = u8::from_str_radix(iface_hex.trim(), 16) else {
            continue;
        };
        let Some(usb_dir) = iface_dir.parent() else {
            continue;
        };

        let Ok(vid_str) = fs::read_to_string(usb_dir.join("idVendor")) else {
            continue;
        };
        let Ok(pid_str) = fs::read_to_string(usb_dir.join("idProduct")) else {
            continue;
        };
        let Ok(vid) = u16::from_str_radix(vid_str.trim(), 16) else {
            continue;
        };
        let Ok(pid) = u16::from_str_radix(pid_str.trim(), 16) else {
            continue;
        };
        if vid != USB_VID || pid != USB_PID {
            continue;
        }

        let serial = fs::read_to_string(usb_dir.join("serial"))
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        let group_key = usb_dir.to_string_lossy().into_owned();
        let port_name = format!("/dev/{name_str}");

        found.push(RawCdcInterface {
            group_key,
            serial,
            interface_num,
            port_name,
        });
    }

    pair_interfaces(found)
}

#[cfg(target_os = "windows")]
pub fn enumerate_devices() -> Vec<DevicePorts> {
    use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
        DIGCF_PRESENT, DICS_FLAG_GLOBAL, DIREG_DEV, GUID_DEVCLASS_PORTS, HDEVINFO,
        SP_DEVINFO_DATA, SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo,
        SetupDiGetDeviceInstanceIdW, SetupDiGetDevicePropertyW, SetupDiOpenDevRegKey,
        SetupDiGetClassDevsW,
    };
    use windows_sys::Win32::Devices::Properties::DEVPKEY_Device_Parent;
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        HKEY, KEY_READ, REG_VALUE_TYPE, RegCloseKey, RegQueryValueExW,
    };

    const INVALID_HDEV: HDEVINFO = -1isize as HDEVINFO;
    const INVALID_HKEY: HKEY = -1isize as HKEY;

    fn utf16_to_string(buf: &[u16]) -> String {
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..len])
    }

    let mut found: Vec<RawCdcInterface> = Vec::new();

    unsafe {
        let hdev = SetupDiGetClassDevsW(
            &GUID_DEVCLASS_PORTS,
            std::ptr::null(),
            std::ptr::null_mut(),
            DIGCF_PRESENT,
        );
        if hdev == INVALID_HDEV {
            return Vec::new();
        }

        let mut index: u32 = 0;
        loop {
            let mut info: SP_DEVINFO_DATA = std::mem::zeroed();
            info.cbSize = std::mem::size_of::<SP_DEVINFO_DATA>() as u32;
            if SetupDiEnumDeviceInfo(hdev, index, &mut info) == 0 {
                break;
            }
            index += 1;

            let mut id_buf = [0u16; 512];
            let mut req_len: u32 = 0;
            if SetupDiGetDeviceInstanceIdW(
                hdev,
                &info,
                id_buf.as_mut_ptr(),
                id_buf.len() as u32,
                &mut req_len,
            ) == 0
            {
                continue;
            }
            let instance_id = utf16_to_string(&id_buf);
            if !matches_windows_vid_pid(&instance_id, USB_VID, USB_PID) {
                continue;
            }
            let Some(interface_num) = parse_windows_mi_number(&instance_id) else {
                continue;
            };

            let mut parent_buf = [0u16; 512];
            let mut prop_type: u32 = 0;
            let mut parent_bytes: u32 = 0;
            let parent_id = if SetupDiGetDevicePropertyW(
                hdev,
                &info,
                &DEVPKEY_Device_Parent,
                &mut prop_type,
                parent_buf.as_mut_ptr().cast(),
                (parent_buf.len() * 2) as u32,
                &mut parent_bytes,
                0,
            ) != 0
            {
                utf16_to_string(&parent_buf)
            } else {
                instance_id.clone()
            };

            let hkey = SetupDiOpenDevRegKey(
                hdev,
                &info,
                DICS_FLAG_GLOBAL,
                0,
                DIREG_DEV,
                KEY_READ,
            );
            if hkey.is_null() || hkey == INVALID_HKEY {
                continue;
            }

            let val_name: Vec<u16> = "PortName\0".encode_utf16().collect();
            let mut port_buf = [0u16; 64];
            let mut data_len = (port_buf.len() * 2) as u32;
            let mut reg_type: REG_VALUE_TYPE = 0;
            let rc = RegQueryValueExW(
                hkey,
                val_name.as_ptr(),
                std::ptr::null(),
                &mut reg_type,
                port_buf.as_mut_ptr().cast(),
                &mut data_len,
            );
            RegCloseKey(hkey);

            if rc != ERROR_SUCCESS {
                continue;
            }
            let port_name = utf16_to_string(&port_buf);
            if port_name.is_empty() {
                continue;
            }

            let serial = extract_windows_serial(&parent_id).unwrap_or_default();
            found.push(RawCdcInterface {
                group_key: parent_id.to_ascii_uppercase(),
                serial,
                interface_num,
                port_name,
            });
        }

        SetupDiDestroyDeviceInfoList(hdev);
    }

    pair_interfaces(found)
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub fn enumerate_devices() -> Vec<DevicePorts> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairs_multiple_devices_by_group_key() {
        let items = vec![
            RawCdcInterface {
                group_key: "usb/1-1".into(),
                serial: "SER_B".into(),
                interface_num: 2,
                port_name: "/dev/ttyACM3".into(),
            },
            RawCdcInterface {
                group_key: "usb/1-1".into(),
                serial: "SER_B".into(),
                interface_num: 0,
                port_name: "/dev/ttyACM2".into(),
            },
            RawCdcInterface {
                group_key: "usb/1-2".into(),
                serial: "SER_A".into(),
                interface_num: 0,
                port_name: "/dev/ttyACM0".into(),
            },
            RawCdcInterface {
                group_key: "usb/1-2".into(),
                serial: "SER_A".into(),
                interface_num: 2,
                port_name: "/dev/ttyACM1".into(),
            },
            // Incomplete device missing control interface should be ignored
            RawCdcInterface {
                group_key: "usb/1-3".into(),
                serial: "INCOMPLETE".into(),
                interface_num: 0,
                port_name: "/dev/ttyACM9".into(),
            },
        ];

        let paired = pair_interfaces(items);
        assert_eq!(paired.len(), 2);
        assert_eq!(paired[0].serial, "SER_A");
        assert_eq!(paired[0].data_port, "/dev/ttyACM0");
        assert_eq!(paired[0].ctrl_port, "/dev/ttyACM1");
        assert_eq!(paired[1].serial, "SER_B");
        assert_eq!(paired[1].data_port, "/dev/ttyACM2");
        assert_eq!(paired[1].ctrl_port, "/dev/ttyACM3");
    }

    #[test]
    fn parses_windows_instance_ids() {
        let id0 = r"USB\VID_CAFE&PID_4021&MI_00\6&1A2B3C&0&0000";
        let id2 = r"usb\vid_cafe&pid_4021&mi_02\6&1a2b3c&0&0002";
        assert!(matches_windows_vid_pid(id0, USB_VID, USB_PID));
        assert!(matches_windows_vid_pid(id2, USB_VID, USB_PID));
        assert!(!matches_windows_vid_pid(r"USB\VID_1234&PID_5678\0", USB_VID, USB_PID));
        assert_eq!(parse_windows_mi_number(id0), Some(0));
        assert_eq!(parse_windows_mi_number(id2), Some(2));
        assert_eq!(
            extract_windows_serial(r"USB\VID_CAFE&PID_4021\E6614103E72A3924"),
            Some("E6614103E72A3924".into())
        );
    }
}
