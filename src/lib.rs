//! SigmaOS-mobile — mobile/phone device detection plus backend dispatch.
//!
//! Inventory comes from three sources, merged by USB vid:pid:
//! - sysfs `/sys/bus/usb/devices/*/idVendor:idProduct` (+ `bDeviceClass`)
//! - `adb devices -l` output when adb is installed
//! - `lsusb`/`usb-devices` fallback parsing
//!
//! Heuristics classify phone/tablet vs peripheral using known MTP/ADB
//! interface classes and vendor/product tables (Linux usb.ids subset).
#![forbid(unsafe_code)]
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

/// Locate a backend binary on PATH or in sbin dirs.
pub fn find_backend(name: &str) -> Option<String> {
    let mut cands = vec![name.to_string()];
    for d in [
        "/usr/sbin",
        "/sbin",
        "/usr/bin",
        "/usr/local/sbin",
        "/usr/local/bin",
    ] {
        cands.push(format!("{d}/{name}"));
    }
    cands.into_iter().find(|c| PathBuf::from(c).exists())
}

/// Run backend with args.
pub fn run_backend(name: &str, args: &[OsString]) -> std::io::Result<Option<ExitStatus>> {
    match find_backend(name) {
        Some(b) => Ok(Some(Command::new(b).args(args).status()?)),
        None => Ok(None),
    }
}

// ---------- device model ----------

/// Device kind classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceKind {
    /// Phone or tablet (MTP/ADB-capable).
    Phone,
    /// Other USB device of interest (e.g. tethering dongle).
    Accessory,
    /// Unknown.
    Unknown,
}

/// A detected USB/mobile device.
#[derive(Debug, Clone, PartialEq)]
pub struct MobileDevice {
    pub vid: String,
    pub pid: String,
    /// Human-friendly name if known (usb.ids / adb model).
    pub name: Option<String>,
    /// USB device class (hex, e.g. "ef" for misc).
    pub device_class: Option<String>,
    pub kind: DeviceKind,
    /// Source that reported it.
    pub source: &'static str,
}

// ---------- usb.ids knowledge ----------

/// Well-known phone/tablet USB IDs → (vendor, product) display names.
/// Subset of linux usb.ids; extend as needed.
const KNOWN_PHONES: &[(&str, &str, &str)] = &[
    ("18d1", "4ee7", "Google Nexus/Pixel (MTP+ADB)"),
    ("18d1", "4ee2", "Google Nexus/Pixel (MTP)"),
    ("04e8", "6860", "Samsung Galaxy (MTP)"),
    ("04e8", "685d", "Samsung Galaxy (ADB)"),
    ("2717", "ff40", "Xiaomi/Redmi (MTP)"),
    ("2717", "ff48", "Xiaomi/Redmi (ADB)"),
    ("0bb4", "0c03", "HTC (MTP)"),
    ("0fce", "516b", "Sony Xperia (MTP)"),
    ("12d1", "1038", "Huawei (MTP)"),
    ("2a70", "9011", "OnePlus (MTP)"),
    ("22b8", "2e81", "Motorola Moto (MTP)"),
    ("1004", "6310", "LG (MTP)"),
];

const KNOWN_VENDORS: &[(&str, &str)] = &[
    ("18d1", "Google"),
    ("04e8", "Samsung"),
    ("2717", "Xiaomi"),
    ("0bb4", "HTC"),
    ("0fce", "Sony"),
    ("12d1", "Huawei"),
    ("2a70", "OnePlus"),
    ("22b8", "Motorola"),
    ("1004", "LG"),
    ("05c6", "Qualcomm"),
];

/// Look up a known phone product name.
pub fn phone_name(vid: &str, pid: &str) -> Option<&'static str> {
    KNOWN_PHONES
        .iter()
        .find(|(v, p, _)| *v == vid && *p == pid)
        .map(|(_, _, n)| *n)
}

/// Vendor display name for a VID.
pub fn vendor_name(vid: &str) -> Option<&'static str> {
    KNOWN_VENDORS
        .iter()
        .find(|(v, _)| *v == vid)
        .map(|(_, n)| *n)
}

/// Classify by USB class + known IDs.
pub fn classify(vid: &str, pid: &str, class: Option<&str>) -> DeviceKind {
    if phone_name(vid, pid).is_some() {
        return DeviceKind::Phone;
    }
    // MTP interface class is 0x06 (Still Image); many phones also expose
    // 0xEF misc. ADB-only devices show as 0xFF vendor-specific.
    match class {
        Some("06") | Some("ef") | Some("ff") => DeviceKind::Accessory,
        _ => DeviceKind::Unknown,
    }
}

// ---------- sysfs scanner ----------

/// Read one sysfs attribute file (trimmed).
fn sysfs_read(dev: &Path, attr: &str) -> Option<String> {
    std::fs::read_to_string(dev.join(attr))
        .ok()
        .map(|s| s.trim().to_string())
}

/// Scan `/sys/bus/usb/devices` (or a test root) for USB devices.
/// Only leaf device dirs (containing idVendor) are returned.
pub fn scan_sysfs(root: &Path) -> Vec<MobileDevice> {
    let usb = root.join("sys/bus/usb/devices");
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(&usb) else {
        return out;
    };
    for e in entries.flatten() {
        let p = e.path();
        let Some(vid) = sysfs_read(&p, "idVendor") else {
            continue;
        };
        let Some(pid) = sysfs_read(&p, "idProduct") else {
            continue;
        };
        // skip USB hubs/interfaces — idVendor only exists on devices
        let class = sysfs_read(&p, "bDeviceClass").or_else(|| sysfs_read(&p, "bInterfaceClass"));
        let vid_l = vid.to_lowercase();
        let pid_l = pid.to_lowercase();
        let name = phone_name(&vid_l, &pid_l)
            .map(String::from)
            .or_else(|| vendor_name(&vid_l).map(|v| format!("{v} device")));
        let kind = classify(&vid_l, &pid_l, class.as_deref());
        out.push(MobileDevice {
            vid: vid_l,
            pid: pid_l,
            name,
            device_class: class,
            kind,
            source: "sysfs",
        });
    }
    out.sort_by(|a, b| (&a.vid, &a.pid).cmp(&(&b.vid, &b.pid)));
    out
}

// ---------- adb parser ----------

/// Parse `adb devices -l` output:
/// ```text
/// List of devices attached
/// 0123456789abcdef       device usb:1-2 product:fish model:Pixel_8 device:fish
/// emulator-5554          offline
/// ```
/// Returns (serial, state, model?) for non-empty, non-header lines.
pub fn parse_adb_devices(output: &str) -> Vec<(String, String, Option<String>)> {
    output
        .lines()
        .skip(1) // "List of devices attached"
        .filter_map(|l| {
            let mut t = l.split_whitespace();
            let serial = t.next()?;
            if serial.is_empty() {
                return None;
            }
            let state = t.next().unwrap_or("unknown").to_string();
            let model = l
                .split_whitespace()
                .find_map(|tok| tok.strip_prefix("model:"))
                .map(|m| m.replace('_', " "));
            Some((serial.to_string(), state, model))
        })
        .collect()
}

// ---------- lsusb parser ----------

/// Parse `lsusb` lines like `Bus 001 Device 012: ID 18d1:4ee7 Google Inc.`
pub fn parse_lsusb(output: &str) -> Vec<MobileDevice> {
    let mut out = Vec::new();
    for line in output.lines() {
        let Some(rest) = line.split("ID ").nth(1) else {
            continue;
        };
        let mut it = rest.splitn(2, ':');
        let (Some(vid), Some(rest2)) = (it.next(), it.next()) else {
            continue;
        };
        let pid = rest2.split_whitespace().next().unwrap_or("");
        let vid_l = vid.trim().to_lowercase();
        let pid_l = pid.trim().to_lowercase();
        if vid_l.is_empty() || pid_l.is_empty() {
            continue;
        }
        let tail = rest2.split_once(' ').map(|x| x.1).unwrap_or("").trim();
        let name = if tail.is_empty() {
            phone_name(&vid_l, &pid_l).map(String::from)
        } else {
            Some(tail.to_string())
        };
        let kind = classify(&vid_l, &pid_l, None);
        out.push(MobileDevice {
            vid: vid_l,
            pid: pid_l,
            name,
            device_class: None,
            kind,
            source: "lsusb",
        });
    }
    out
}

/// Merge device lists by (vid,pid); richer entries win.
pub fn merge(devices: Vec<MobileDevice>) -> Vec<MobileDevice> {
    let mut map: BTreeMap<(String, String), MobileDevice> = BTreeMap::new();
    for d in devices {
        let key = (d.vid.clone(), d.pid.clone());
        match map.get(&key) {
            None => {
                map.insert(key, d);
            }
            Some(existing) => {
                // prefer Phone kind, non-empty name, sysfs class info
                let mut merged = existing.clone();
                if d.kind == DeviceKind::Phone {
                    merged.kind = DeviceKind::Phone;
                }
                if merged.name.is_none() {
                    merged.name = d.name;
                }
                if merged.device_class.is_none() {
                    merged.device_class = d.device_class;
                }
                if d.source == "sysfs" {
                    merged.source = "sysfs";
                }
                map.insert(key, merged);
            }
        }
    }
    map.into_values().collect()
}

/// Phones/tablets only.
pub fn phones(devices: &[MobileDevice]) -> Vec<&MobileDevice> {
    devices
        .iter()
        .filter(|d| d.kind == DeviceKind::Phone)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_adb_output() {
        let out = "List of devices attached\n\
                    0123456789abcdef       device usb:1-2 product:fish model:Pixel_8 device:fish\n\
                    emulator-5554          offline transport_id:1\n\n";
        let devs = parse_adb_devices(out);
        assert_eq!(devs.len(), 2);
        assert_eq!(devs[0].0, "0123456789abcdef");
        assert_eq!(devs[0].1, "device");
        assert_eq!(devs[0].2.as_deref(), Some("Pixel 8"));
        assert_eq!(devs[1].1, "offline");
    }

    #[test]
    fn parses_lsusb() {
        let out = "Bus 001 Device 002: ID 1d6b:0002 Linux Foundation 2.0 root hub\n\
                   Bus 001 Device 012: ID 18d1:4ee7 Google Inc. Nexus/Pixel Device (MTP)\n";
        let devs = parse_lsusb(out);
        assert_eq!(devs.len(), 2);
        assert_eq!(devs[1].vid, "18d1");
        assert_eq!(devs[1].pid, "4ee7");
        assert_eq!(devs[1].kind, DeviceKind::Phone);
    }

    #[test]
    fn classify_known_phone() {
        assert_eq!(classify("18d1", "4ee7", Some("ef")), DeviceKind::Phone);
        assert_eq!(classify("05c6", "9008", Some("ff")), DeviceKind::Accessory);
        assert_eq!(classify("1d6b", "0002", Some("09")), DeviceKind::Unknown);
    }

    #[test]
    fn sysfs_scan_empty_when_missing() {
        let devs = scan_sysfs(Path::new("/nonexistent"));
        assert!(devs.is_empty());
    }

    #[test]
    fn merge_prefers_phone_kind() {
        let a = MobileDevice {
            vid: "18d1".into(),
            pid: "4ee7".into(),
            name: None,
            device_class: None,
            kind: DeviceKind::Unknown,
            source: "lsusb",
        };
        let b = MobileDevice {
            vid: "18d1".into(),
            pid: "4ee7".into(),
            name: Some("x".into()),
            device_class: Some("ef".into()),
            kind: DeviceKind::Phone,
            source: "sysfs",
        };
        let merged = merge(vec![a, b]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].kind, DeviceKind::Phone);
        assert_eq!(merged[0].name.as_deref(), Some("x"));
    }
}
