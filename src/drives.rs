//! The computer's drives and how healthy they are, read without administrator rights.
//!
//! Linux: the disks come from sysfs and their health from the UDisks2 service (which has the
//! rights to ask the drive), with the kernel's sensor for the temperature. Windows: both come
//! from storage queries that any user may send: the NVMe health log, or for SATA drives the
//! SMART table that comes with the failure prediction.

use crate::i18n::t;

/// An SSD that has used this much of its rated life (percent) counts as worn.
const WORN_AT: u32 = 80;

#[derive(Clone, Debug)]
pub struct Drive {
    pub name: String,
    pub bytes: u64,
    /// "NVMe SSD", "SSD", "HDD", "eMMC", "USB" or "".
    pub kind: &'static str,
    /// None: the drive or the system doesn't say.
    pub health: Option<Health>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Health {
    /// Percent of the rated life used. Can pass 100: the drive outlived its rating.
    pub used: Option<u32>,
    pub temperature_c: Option<f32>,
    pub hours: Option<u64>,
    pub written_bytes: Option<u64>,
    pub power_cycles: Option<u64>,
    /// Data the drive couldn't read back or store correctly (NVMe).
    pub media_errors: Option<u64>,
    /// Sectors replaced or waiting to be (SATA).
    pub bad_sectors: Option<u64>,
    /// The drive itself says it's failing.
    pub failing: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Good,
    Worn,
    Errors,
    Failing,
    /// Nothing that says whether it's healthy (a temperature alone doesn't).
    Unknown,
}

impl Verdict {
    pub fn text(self) -> &'static str {
        match self {
            Verdict::Good => t("Good"),
            Verdict::Worn => t("Worn"),
            Verdict::Errors => t("Has errors"),
            Verdict::Failing => t("Failing: back up now"),
            Verdict::Unknown => t("Not reported"),
        }
    }

    pub fn bad(self) -> bool {
        matches!(self, Verdict::Worn | Verdict::Errors | Verdict::Failing)
    }
}

impl Health {
    pub fn life_left(&self) -> Option<u32> {
        self.used.map(|u| 100u32.saturating_sub(u))
    }

    fn verdict(&self) -> Verdict {
        if self.failing {
            Verdict::Failing
        } else if self.media_errors.unwrap_or(0) > 0 || self.bad_sectors.unwrap_or(0) > 0 {
            Verdict::Errors
        } else if self.used.is_some_and(|u| u >= WORN_AT) {
            Verdict::Worn
        } else if self.used.is_some() || self.media_errors.is_some() || self.bad_sectors.is_some() {
            Verdict::Good
        } else {
            Verdict::Unknown
        }
    }
}

impl Drive {
    pub fn verdict(&self) -> Verdict {
        self.health.as_ref().map_or(Verdict::Unknown, Health::verdict)
    }

    /// "INTEL SSDPEKNW512G8 · 512 GB NVMe SSD"
    pub fn text(&self) -> String {
        format!("{} · {} {}", self.name, size_text(self.bytes), self.kind).trim_end().to_string()
    }

    /// The report's line about its health (None if nothing is known).
    pub fn report_line(&self) -> Option<String> {
        let h = self.health.as_ref()?;
        let verdict = self.verdict();
        if verdict == Verdict::Unknown {
            return None;
        }
        let mut parts = vec![verdict.text().to_string()];
        if let Some(l) = h.life_left() {
            parts.push(tr!("{0}% life left", l));
        }
        if let Some(n) = h.hours {
            parts.push(tr!("{0} hours of use", n));
        }
        if let Some(b) = h.written_bytes {
            parts.push(tr!("{0} written", size_text(b)));
        }
        if let Some(n) = h.media_errors.filter(|n| *n > 0) {
            parts.push(tr!("{0} data errors", n));
        }
        if let Some(n) = h.bad_sectors.filter(|n| *n > 0) {
            parts.push(tr!("{0} bad sectors", n));
        }
        Some(tr!("Drive health ({0}): {1}", self.name, parts.join(" · ")))
    }
}

/// Drive sizes the way makers label them (decimal GB/TB).
pub fn size_text(bytes: u64) -> String {
    let gb = bytes as f64 / 1e9;
    if gb >= 1000.0 { format!("{:.1} TB", gb / 1000.0) } else { format!("{gb:.0} GB") }
}

/// Every drive with its health. Can take a moment: call it from a background thread.
pub fn read() -> Vec<Drive> {
    // Dev: NYANSPECT_DRIVE_DEMO=1 shows made-up drives in every state.
    if std::env::var("NYANSPECT_DRIVE_DEMO").is_ok() {
        return demo();
    }
    platform::read()
}

fn demo() -> Vec<Drive> {
    let drive = |name: &str, gb: u64, kind, health| Drive { name: name.into(), bytes: gb * 1_000_000_000, kind, health };
    let nvme = Health { used: Some(4), temperature_c: Some(31.0), hours: Some(7745), written_bytes: Some(12_490_696_704_000), power_cycles: Some(2292), media_errors: Some(0), ..Default::default() };
    vec![
        drive("Demo NVMe", 512, "NVMe SSD", Some(nvme.clone())),
        drive("Demo worn SSD", 256, "SSD", Some(Health { used: Some(91), media_errors: None, bad_sectors: Some(0), ..nvme.clone() })),
        drive("Demo hard drive", 1000, "HDD", Some(Health { hours: Some(31_204), temperature_c: Some(38.0), bad_sectors: Some(24), ..Default::default() })),
        drive("Demo failing SSD", 1000, "NVMe SSD", Some(Health { used: Some(103), failing: true, media_errors: Some(12), ..nvme })),
        drive("Demo USB stick", 64, "USB", None),
    ]
}

/// How worn a SATA SSD is, from its SMART attributes' normalised values (100 = new, counting
/// down). Which attribute holds it depends on the maker, and the same number means something
/// else on other brands, so unknown brands give None rather than a wrong figure.
fn sata_wear(model: &str, value_of: impl Fn(u8) -> Option<u8>) -> Option<u32> {
    let m = model.to_ascii_uppercase();
    let id = if m.starts_with("SAMSUNG") {
        177
    } else if m.starts_with("CT") || m.starts_with("CRUCIAL") || m.starts_with("MICRON") || m.starts_with("MTFD") {
        202
    } else if m.starts_with("INTEL") {
        233
    } else if m.starts_with("KINGSTON") {
        231
    } else {
        return None;
    };
    value_of(id).filter(|v| (1..=100).contains(v)).map(|v| 100 - u32::from(v))
}

/// A temperature worth showing (drives report 0 or nonsense when they have no sensor).
fn sane_temp(c: f32) -> Option<f32> {
    (1.0..=120.0).contains(&c).then_some(c)
}

/// More running hours than this (about 23 years) is a counter in some other unit.
fn sane_hours(h: u64) -> Option<u64> {
    (h < 200_000).then_some(h)
}

/// The NVMe "SMART / Health Information" log page.
#[cfg(any(windows, test))]
fn parse_nvme_log(log: &[u8]) -> Option<Health> {
    if log.len() < 512 || log[..512].iter().all(|b| *b == 0) {
        return None;
    }
    // 128-bit counters; the low 64 bits are plenty.
    let count = |at: usize| u64::from_le_bytes(log[at..at + 8].try_into().unwrap_or_default());
    let (warning, spare, spare_min) = (log[0], log[3], log[4]);
    Some(Health {
        used: Some(u32::from(log[5])),
        temperature_c: sane_temp(f32::from(u16::from_le_bytes([log[1], log[2]])) - 273.15),
        hours: sane_hours(count(128)),
        // Counted in units of 1000 × 512 bytes.
        written_bytes: Some(count(48).saturating_mul(512_000)),
        power_cycles: Some(count(112)),
        media_errors: Some(count(160)),
        bad_sectors: None,
        // Spare blocks running out, unreliable, or read-only. (Bit 1 is only "too hot now".)
        failing: warning & 0b1101 != 0 || spare < spare_min,
    })
}

/// A SATA drive's 512-byte SMART attribute table.
#[cfg(any(windows, test))]
fn parse_ata_smart(table: &[u8], model: &str, failing: bool) -> Option<Health> {
    // 30 slots of 12 bytes: id, flags (2), value, worst, raw (6), reserved.
    let slots: Vec<&[u8]> = table.get(2..362)?.chunks_exact(12).filter(|s| s[0] != 0).collect();
    let find = |id: u8| slots.iter().find(|s| s[0] == id);
    let raw = |id: u8| find(id).map(|s| u64::from(u32::from_le_bytes([s[5], s[6], s[7], s[8]])));
    // Every drive counts its hours: without that, this isn't a SMART table.
    let hours = raw(9)?;
    Some(Health {
        used: sata_wear(model, |id| find(id).map(|s| s[3])),
        temperature_c: find(194).or_else(|| find(190)).and_then(|s| sane_temp(f32::from(s[5]))),
        hours: sane_hours(hours),
        written_bytes: None,
        power_cycles: raw(12),
        media_errors: None,
        bad_sectors: raw(5).map(|n| n + raw(197).unwrap_or(0)),
        failing,
    })
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use std::collections::HashMap;
    use zbus::blocking::{connection::Builder, Connection, Proxy};
    use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

    const SERVICE: &str = "org.freedesktop.UDisks2";

    pub fn read() -> Vec<Drive> {
        let mut out = Vec::new();
        let Ok(dir) = std::fs::read_dir("/sys/block") else { return out };
        let mut names: Vec<String> = dir.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        // Not there on every system: then only the temperature is known.
        let bus = Builder::system().ok().and_then(|b| b.method_timeout(std::time::Duration::from_secs(5)).build().ok());
        for name in names {
            if ["loop", "ram", "zram", "dm-", "md", "sr", "fd", "nbd"].iter().any(|p| name.starts_with(p)) {
                continue;
            }
            // The small boot and key-storage areas of an eMMC chip aren't drives of their own.
            if name.starts_with("mmcblk") && (name.contains("boot") || name.contains("rpmb")) {
                continue;
            }
            let read = |f: &str| std::fs::read_to_string(format!("/sys/block/{name}/{f}")).map(|s| s.trim().to_string()).unwrap_or_default();
            let bytes = read("size").parse::<u64>().unwrap_or(0) * 512;
            if bytes == 0 {
                continue;
            }
            let model = read("device/model");
            let kind = if read("removable") == "1" || std::fs::canonicalize(format!("/sys/block/{name}")).is_ok_and(|p| p.to_string_lossy().contains("/usb")) {
                "USB"
            } else if name.starts_with("nvme") {
                "NVMe SSD"
            } else if name.starts_with("mmcblk") {
                "eMMC"
            } else if read("queue/rotational") == "1" {
                "HDD"
            } else {
                "SSD"
            };
            let mut health = bus.as_ref().and_then(|b| udisks_health(b, &name, &model));
            // The kernel's own sensor is live; UDisks2 only asks the drive every 10 minutes.
            if let Some(c) = sensor(&name) {
                health.get_or_insert_default().temperature_c = Some(c);
            }
            out.push(Drive { name: if model.is_empty() { name } else { model }, bytes, kind, health });
        }
        out
    }

    /// NVMe: device/hwmonN; SATA (drivetemp module): device/hwmon/hwmonN.
    fn sensor(name: &str) -> Option<f32> {
        ["device", "device/hwmon"].iter().find_map(|d| {
            std::fs::read_dir(format!("/sys/block/{name}/{d}")).ok()?.flatten().find_map(|e| {
                if !e.file_name().to_string_lossy().starts_with("hwmon") {
                    return None;
                }
                let milli: f32 = std::fs::read_to_string(e.path().join("temp1_input")).ok()?.trim().parse().ok()?;
                sane_temp(milli / 1000.0)
            })
        })
    }

    fn number(v: &OwnedValue) -> Option<u64> {
        match &**v {
            Value::U8(n) => Some(u64::from(*n)),
            Value::U16(n) => Some(u64::from(*n)),
            Value::U32(n) => Some(u64::from(*n)),
            Value::U64(n) => Some(*n),
            _ => None,
        }
    }

    type Options = HashMap<&'static str, Value<'static>>;
    /// id, name, flags, value, worst, threshold, pretty value, its unit, extra.
    type AtaAttribute = (u8, String, u16, i32, i32, i32, i64, i32, HashMap<String, OwnedValue>);

    fn udisks_health(bus: &Connection, name: &str, model: &str) -> Option<Health> {
        let block = Proxy::new(bus, SERVICE, format!("/org/freedesktop/UDisks2/block_devices/{name}"), "org.freedesktop.UDisks2.Block").ok()?;
        let drive: OwnedObjectPath = block.get_property("Drive").ok()?;
        if name.starts_with("nvme") {
            let p = Proxy::new(bus, SERVICE, drive, "org.freedesktop.UDisks2.NVMe.Controller").ok()?;
            // 0: the drive hasn't been asked yet.
            if p.get_property::<u64>("SmartUpdated").ok()? == 0 {
                return None;
            }
            let more: HashMap<String, OwnedValue> = p.call("SmartGetAttributes", &(Options::new(),)).unwrap_or_default();
            let get = |k: &str| more.get(k).and_then(number);
            let warnings: Vec<String> = p.get_property("SmartCriticalWarning").unwrap_or_default();
            let low_spare = matches!((get("avail_spare"), get("spare_thresh")), (Some(s), Some(min)) if s < min);
            return Some(Health {
                used: get("percent_used").map(|n| n as u32),
                temperature_c: p.get_property::<u16>("SmartTemperature").ok().and_then(|k| sane_temp(f32::from(k) - 273.15)),
                hours: p.get_property("SmartPowerOnHours").ok().and_then(sane_hours),
                written_bytes: get("total_data_written"),
                power_cycles: get("power_cycles"),
                media_errors: get("media_errors"),
                bad_sectors: None,
                failing: low_spare || warnings.iter().any(|w| ["spare", "degraded", "readonly"].contains(&w.as_str())),
            });
        }
        let p = Proxy::new(bus, SERVICE, drive, "org.freedesktop.UDisks2.Drive.Ata").ok()?;
        if p.get_property::<u64>("SmartUpdated").ok()? == 0 {
            return None;
        }
        let attributes: Vec<AtaAttribute> = p.call("SmartGetAttributes", &(Options::new(),)).unwrap_or_default();
        let find = |id: u8| attributes.iter().find(|a| a.0 == id);
        Some(Health {
            used: sata_wear(model, |id| find(id).and_then(|a| u8::try_from(a.3).ok())),
            temperature_c: p.get_property::<f64>("SmartTemperature").ok().and_then(|k| sane_temp(k as f32 - 273.15)),
            hours: p.get_property::<u64>("SmartPowerOnSeconds").ok().filter(|s| *s > 0).and_then(|s| sane_hours(s / 3600)),
            written_bytes: None,
            power_cycles: find(12).and_then(|a| u64::try_from(a.6).ok()),
            media_errors: None,
            // -1: unknown.
            bad_sectors: p.get_property::<i64>("SmartNumBadSectors").ok().and_then(|n| u64::try_from(n).ok()),
            failing: p.get_property("SmartFailing").unwrap_or(false),
        })
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        BusTypeFileBackedVirtual, BusTypeMmc, BusTypeNvme, BusTypeRAID, BusTypeSd, BusTypeUsb, BusTypeVirtual, CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Ioctl::{
        NVMeDataTypeLogPage, PropertyStandardQuery, ProtocolTypeNvme, StorageDeviceProperty, StorageDeviceProtocolSpecificProperty, StorageDeviceSeekPenaltyProperty,
        IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, IOCTL_STORAGE_PREDICT_FAILURE, IOCTL_STORAGE_QUERY_PROPERTY,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;

    /// A disk opened for questions only (no read or write access, so no administrator rights).
    struct Disk(HANDLE);

    impl Drop for Disk {
        fn drop(&mut self) {
            // SAFETY: the handle came from CreateFileW and is closed once.
            unsafe { CloseHandle(self.0) };
        }
    }

    impl Disk {
        fn open(n: u32) -> Option<Self> {
            let path: Vec<u16> = format!(r"\\.\PhysicalDrive{n}").encode_utf16().chain([0]).collect();
            // SAFETY: `path` is NUL-terminated and outlives the call.
            let h = unsafe { CreateFileW(path.as_ptr(), 0, FILE_SHARE_READ | FILE_SHARE_WRITE, std::ptr::null(), OPEN_EXISTING, 0, std::ptr::null_mut()) };
            (h != INVALID_HANDLE_VALUE).then_some(Self(h))
        }

        /// Send a request; the answer comes back in 4-byte words so it's aligned for the driver.
        fn ask(&self, code: u32, input: &[u32]) -> Option<Vec<u8>> {
            let mut out = [0u32; 512];
            let mut got = 0u32;
            // SAFETY: both buffers are valid for the sizes given, and the call is synchronous.
            let ok = unsafe {
                DeviceIoControl(
                    self.0,
                    code,
                    if input.is_empty() { std::ptr::null() } else { input.as_ptr().cast() },
                    std::mem::size_of_val(input) as u32,
                    out.as_mut_ptr().cast(),
                    std::mem::size_of_val(&out) as u32,
                    &mut got,
                    std::ptr::null_mut(),
                )
            };
            (ok != 0).then(|| out.iter().flat_map(|w| w.to_le_bytes()).take(got as usize).collect())
        }

        /// STORAGE_PROPERTY_QUERY: property, query type, then room for its parameters.
        fn property(&self, id: i32) -> Option<Vec<u8>> {
            self.ask(IOCTL_STORAGE_QUERY_PROPERTY, &[id as u32, PropertyStandardQuery as u32, 0])
        }

        fn nvme_log(&self) -> Option<Vec<u8>> {
            // The parameters are a STORAGE_PROTOCOL_SPECIFIC_DATA (10 words, 40 bytes), and the
            // log is to be put right after it.
            const LOG: u32 = 2;
            const SPECIFIC: u32 = 40;
            let mut query = [0u32; 12 + 128];
            query[..8].copy_from_slice(&[
                StorageDeviceProtocolSpecificProperty as u32,
                PropertyStandardQuery as u32,
                ProtocolTypeNvme as u32,
                NVMeDataTypeLogPage as u32,
                LOG,
                0,
                SPECIFIC,
                512,
            ]);
            let out = self.ask(IOCTL_STORAGE_QUERY_PROPERTY, &query)?;
            // The answer: version, size, then the same structure saying where the log is.
            let at = 8 + word(&out, 8 + 16)? as usize;
            out.get(at..at.checked_add(512)?).map(<[u8]>::to_vec)
        }
    }

    fn word(b: &[u8], at: usize) -> Option<u32> {
        Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
    }

    /// The text at the offset stored at `at` in a device descriptor (0 = none).
    fn text(b: &[u8], at: usize) -> String {
        let start = word(b, at).unwrap_or(0) as usize;
        if start == 0 {
            return String::new();
        }
        let bytes: Vec<u8> = b.get(start..).unwrap_or_default().iter().copied().take_while(|c| *c != 0).collect();
        String::from_utf8_lossy(&bytes).split_whitespace().collect::<Vec<_>>().join(" ")
    }

    pub fn read() -> Vec<Drive> {
        let drives: Vec<Drive> = (0..32).filter_map(|n| drive(&Disk::open(n)?)).collect();
        if drives.is_empty() { volumes() } else { drives }
    }

    fn drive(disk: &Disk) -> Option<Drive> {
        // STORAGE_DEVICE_DESCRIPTOR
        let d = disk.property(StorageDeviceProperty)?;
        let bus = word(&d, 28)? as i32;
        if bus == BusTypeVirtual || bus == BusTypeFileBackedVirtual {
            return None;
        }
        // DISK_GEOMETRY_EX: the size follows a 24-byte DISK_GEOMETRY. 0 = an empty card reader.
        let geometry = disk.ask(IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, &[])?;
        let bytes = u64::from_le_bytes(geometry.get(24..32)?.try_into().ok()?);
        if bytes == 0 {
            return None;
        }
        let (vendor, product) = (text(&d, 12), text(&d, 16));
        // SATA and NVMe drives have no vendor, or a placeholder.
        let name = if vendor.is_empty() || ["ATA", "NVMe"].contains(&vendor.as_str()) { product } else { format!("{vendor} {product}").trim().to_string() };
        let removable = d.get(10).is_some_and(|b| *b != 0);
        // RAID: Intel's storage driver hides both NVMe and SATA drives behind it.
        let log = if bus == BusTypeNvme || bus == BusTypeRAID { disk.nvme_log().and_then(|l| parse_nvme_log(&l)) } else { None };
        // DEVICE_SEEK_PENALTY_DESCRIPTOR: true for a disk that spins.
        let spins = disk.property(StorageDeviceSeekPenaltyProperty).and_then(|p| p.get(8).map(|b| *b != 0));
        let kind = if bus == BusTypeUsb || removable {
            "USB"
        } else if bus == BusTypeNvme || log.is_some() {
            "NVMe SSD"
        } else if bus == BusTypeMmc || bus == BusTypeSd {
            "eMMC"
        } else {
            match spins {
                Some(true) => "HDD",
                Some(false) => "SSD",
                None => "",
            }
        };
        let health = log.or_else(|| {
            if ["USB", "eMMC", "NVMe SSD"].contains(&kind) {
                return None;
            }
            // STORAGE_PREDICT_FAILURE: the verdict, then the drive's SMART table.
            let p = disk.ask(IOCTL_STORAGE_PREDICT_FAILURE, &[])?;
            parse_ata_smart(p.get(4..)?, &name, word(&p, 0)? != 0)
        });
        Some(Drive { name: if name.is_empty() { t("unknown").to_string() } else { name }, bytes, kind, health })
    }

    /// Drive letters, if the disks themselves can't be asked.
    fn volumes() -> Vec<Drive> {
        use sysinfo::{DiskKind, Disks};
        let Ok(disks) = Disks::new_with_refreshed_list() else { return Vec::new() };
        disks
            .iter()
            .filter(|d| d.total_space() > 0)
            .map(|d| Drive {
                name: d.mount_point().display().to_string(),
                bytes: d.total_space(),
                kind: if d.is_removable() {
                    "USB"
                } else {
                    match d.kind() {
                        DiskKind::SSD => "SSD",
                        DiskKind::HDD => "HDD",
                        _ => "",
                    }
                },
                health: None,
            })
            .collect()
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
mod platform {
    pub fn read() -> Vec<super::Drive> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nvme_log() -> Vec<u8> {
        let mut l = vec![0u8; 512];
        l[1..3].copy_from_slice(&304u16.to_le_bytes());
        (l[3], l[4], l[5]) = (100, 10, 4);
        l[48..56].copy_from_slice(&24_395_892u64.to_le_bytes());
        l[112..120].copy_from_slice(&2292u64.to_le_bytes());
        l[128..136].copy_from_slice(&7745u64.to_le_bytes());
        l
    }

    #[test]
    fn nvme_health_is_read_from_the_log() {
        let h = parse_nvme_log(&nvme_log()).unwrap();
        assert_eq!((h.life_left(), h.hours, h.power_cycles, h.media_errors), (Some(96), Some(7745), Some(2292), Some(0)));
        assert_eq!(size_text(h.written_bytes.unwrap()), "12.5 TB");
        assert!((h.temperature_c.unwrap() - 30.85).abs() < 0.01);
        assert_eq!(h.verdict(), Verdict::Good);
        assert_eq!(parse_nvme_log(&[0; 512]), None, "an empty answer isn't a healthy drive");
        assert_eq!(parse_nvme_log(&[1; 100]), None);
    }

    #[test]
    fn nvme_warnings() {
        let with = |at: usize, v: u8| {
            let mut l = nvme_log();
            l[at] = v;
            parse_nvme_log(&l).unwrap().verdict()
        };
        assert_eq!(with(0, 0b0010), Verdict::Good, "hot right now isn't failing");
        assert_eq!(with(0, 0b0100), Verdict::Failing);
        assert_eq!(with(3, 9), Verdict::Failing, "spare blocks below the drive's own limit");
        assert_eq!(with(5, 79), Verdict::Good);
        assert_eq!(with(5, 80), Verdict::Worn);
        assert_eq!(with(160, 3), Verdict::Errors);
        let mut l = nvme_log();
        l[5] = 130;
        assert_eq!(parse_nvme_log(&l).unwrap().life_left(), Some(0));
    }

    fn smart(rows: &[(u8, u8, u32)]) -> Vec<u8> {
        let mut table = vec![0u8; 512];
        for (i, (id, value, raw)) in rows.iter().enumerate() {
            let s = &mut table[2 + i * 12..][..12];
            (s[0], s[3]) = (*id, *value);
            s[5..9].copy_from_slice(&raw.to_le_bytes());
        }
        table
    }

    #[test]
    fn sata_health_is_read_from_the_smart_table() {
        let rows = [(5, 100, 0), (9, 97, 12_000), (12, 99, 800), (177, 93, 70), (190, 66, 34)];
        let h = parse_ata_smart(&smart(&rows), "Samsung SSD 860 EVO", false).unwrap();
        assert_eq!((h.life_left(), h.hours, h.power_cycles, h.bad_sectors), (Some(93), Some(12_000), Some(800), Some(0)));
        assert_eq!(h.temperature_c, Some(34.0));
        // The same attribute on an unknown brand could mean anything.
        assert_eq!(parse_ata_smart(&smart(&rows), "NoName SSD", false).unwrap().used, None);
        let bad = parse_ata_smart(&smart(&[(5, 90, 16), (9, 50, 100), (197, 100, 8)]), "ST1000", false).unwrap();
        assert_eq!((bad.bad_sectors, bad.verdict()), (Some(24), Verdict::Errors));
        assert_eq!(parse_ata_smart(&smart(&[(9, 50, 100)]), "ST1000", true).unwrap().verdict(), Verdict::Failing);
        assert_eq!(parse_ata_smart(&[0; 512], "ST1000", false), None);
        assert_eq!(parse_ata_smart(&[1; 40], "ST1000", false), None);
    }

    #[test]
    fn a_temperature_alone_says_nothing_about_health() {
        let h = Health { temperature_c: Some(35.0), ..Default::default() };
        let d = Drive { name: "X".into(), bytes: 1, kind: "SSD", health: Some(h) };
        assert_eq!(d.verdict(), Verdict::Unknown);
        assert_eq!(d.report_line(), None);
    }

    #[test]
    fn odd_values_are_left_out() {
        assert_eq!(sane_temp(-273.15), None);
        assert_eq!(sane_hours(5_000_000), None);
    }
}
