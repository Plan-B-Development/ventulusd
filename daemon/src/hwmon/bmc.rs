//! Is there a management controller (BMC) in this machine? (DEC-513.)
//!
//! On many server and workstation boards some or all fan headers belong to a
//! BMC, not to the Super-I/O chip Linux drives. The chip's `pwmN` files can
//! still exist and accept writes that change nothing, and fans plugged into an
//! add-in management card never reach Linux at all. The daemon therefore says a
//! BMC is present, and says more when a chip's fans all read 0 RPM.
//!
//! **Detected, never driven.** BMC fan commands are vendor-specific, and handing
//! a BMC's fans back safely would be a design of its own. Nothing here opens
//! `/dev/ipmi*`, sends a command or writes a file: these are sysfs reads, and no
//! control decision consumes them.
//!
//! # Evidence
//!
//! - `/sys/class/ipmi/ipmiN`: the kernel's `ipmi_devintf` registered an interface
//!   to a BMC. Needs the IPMI modules loaded, so its absence proves nothing.
//! - An ASPEED PCI device (vendor `1a03`): the bridge and graphics functions of
//!   the AST2400/2500/2600 parts most BMCs are built on. Present with no driver
//!   loaded, but it shows the part, not that its firmware manages fans.
//! - An SMBIOS "IPMI Device Information" record (type 38): the firmware says a BMC
//!   answers at an address (DEC-514). Needs no module and finds BMCs that are not
//!   ASPEED parts (Dell iDRAC, HPE iLO). Some boards sold with and without a BMC
//!   may carry it either way. Only this record is looked at: the table also holds
//!   serial numbers and service tags, which the daemon neither keeps nor publishes.

use std::path::Path;

use crate::hwmon::chip_name::read_chip_name;
use crate::hwmon::discovery::device_id_for_hwmon_dir;
use crate::hwmon::pwm_discovery::PwmHeaderDescriptor;
use crate::hwmon::util::read_sysfs_string;

/// ASPEED Technology's PCI vendor id, as sysfs prints it.
const ASPEED_PCI_VENDOR: &str = "0x1a03";

/// What was found, each list sorted and empty where there was nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BmcFacts {
    /// Kernel IPMI interfaces, e.g. `"ipmi0"`.
    pub ipmi_interfaces: Vec<String>,
    /// `vendor:device` of each distinct ASPEED PCI function, e.g. `"1a03:2000"`.
    pub aspeed_pci_ids: Vec<String>,
    /// The firmware's SMBIOS table declares an IPMI interface.
    pub smbios_ipmi: bool,
}

impl BmcFacts {
    /// Read this machine's facts.
    pub fn read() -> Self {
        Self::read_from(Path::new(crate::hwmon::kernel_security::SYS_ROOT))
    }

    /// [`Self::read`] against another sysfs root, for tests.
    pub fn read_from(sys: &Path) -> Self {
        Self {
            ipmi_interfaces: read_ipmi_interfaces(&sys.join("class/ipmi")),
            aspeed_pci_ids: read_aspeed_pci_ids(&sys.join("bus/pci/devices")),
            smbios_ipmi: read_smbios_table(&sys.join("firmware/dmi/tables/DMI"))
                .is_some_and(|t| smbios_declares_ipmi(&t)),
        }
    }

    /// Whether anything points at a BMC.
    pub fn is_present(&self) -> bool {
        !self.ipmi_interfaces.is_empty() || !self.aspeed_pci_ids.is_empty() || self.smbios_ipmi
    }
}

/// The most of an SMBIOS table that is read. Real ones are a few kilobytes; a
/// server with every memory slot described stays far below this.
const SMBIOS_TABLE_MAX_BYTES: u64 = 1024 * 1024;

fn read_smbios_table(path: &Path) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut table = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(SMBIOS_TABLE_MAX_BYTES)
        .read_to_end(&mut table)
        .ok()?;
    Some(table)
}

/// Whether an SMBIOS structure table holds a usable type 38 record.
///
/// The kernel's own test (`dmi_decode_ipmi`): at least 0x10 bytes, and a base
/// address that is not zero, which firmware writes for "no interface". Anything
/// malformed ends the walk.
fn smbios_declares_ipmi(table: &[u8]) -> bool {
    const IPMI_DEVICE: u8 = 38;
    const END_OF_TABLE: u8 = 127;
    let mut rest = table;
    // Each structure is a header (type, length, handle), the rest of `length`
    // bytes, then its strings, closed by two zero bytes.
    while let [kind, length, ..] = *rest {
        let length = usize::from(length);
        if kind == END_OF_TABLE || length < 4 || length > rest.len() {
            return false;
        }
        let (record, strings) = rest.split_at(length);
        if kind == IPMI_DEVICE
            && record
                .get(8..16)
                .is_some_and(|address| address.iter().any(|b| *b != 0))
        {
            return true;
        }
        let Some(end) = strings.windows(2).position(|w| w == [0, 0]) else {
            return false;
        };
        rest = &strings[end + 2..];
    }
    false
}

fn read_ipmi_interfaces(class_dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(class_dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| {
            n.strip_prefix("ipmi")
                .is_some_and(|i| !i.is_empty() && i.bytes().all(|b| b.is_ascii_digit()))
        })
        .collect();
    names.sort();
    names
}

fn read_aspeed_pci_ids(pci_root: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(pci_root) else {
        return Vec::new();
    };
    let mut ids: Vec<String> = entries
        .filter_map(|e| {
            let dir = e.ok()?.path();
            let vendor = read_sysfs_string(&dir.join("vendor")).ok()?;
            if vendor.trim() != ASPEED_PCI_VENDOR {
                return None;
            }
            let device = read_sysfs_string(&dir.join("device")).ok()?;
            let device = u16::from_str_radix(device.trim().strip_prefix("0x")?, 16).ok()?;
            Some(format!("1a03:{device:04x}"))
        })
        .collect();
    ids.sort();
    ids.dedup();
    ids
}

/// The facts, and the chips among `headers` whose fans all read 0 RPM
/// ([`chips_with_silent_fans`]). Without a BMC the fan files are not read at
/// all, so an ordinary machine pays for two directory listings, one read of the
/// SMBIOS table and no chip I/O.
pub fn assess(sys: &Path, headers: &[PwmHeaderDescriptor]) -> (BmcFacts, Vec<String>) {
    let facts = BmcFacts::read_from(sys);
    if !facts.is_present() {
        return (facts, Vec::new());
    }
    let writable: Vec<(String, String)> = headers
        .iter()
        .filter(|h| h.is_writable)
        .map(|h| (h.chip_name.clone(), h.device_id.clone()))
        .collect();
    let silent = chips_with_silent_fans(&sys.join("class/hwmon"), &writable);
    (facts, silent)
}

/// The board fan chips whose every fan reads 0 RPM, out of `writable` — the
/// `(chip name, device id)` of each chip with a header the daemon could write.
///
/// A chip counts only when at least one `fanN_input` was read and every one read
/// zero: a failed read is not a stopped fan, and a chip with no tachometer says
/// nothing. Read from sysfs, not the fan cache, so an assessment made before the
/// first poll does not mistake "not polled yet" for either answer. Restricted to
/// Super-I/O chips and the `nct7904` server fan controller (DEC-514)
/// because a USB fan hub with nothing plugged in reads 0 too, and no BMC has
/// anything to do with it.
fn chips_with_silent_fans(hwmon_root: &Path, writable: &[(String, String)]) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(hwmon_root) else {
        return Vec::new();
    };
    let mut silent: Vec<String> = entries
        .filter_map(|e| {
            let dir = e.ok()?.path();
            let chip = read_chip_name(&dir).ok()?.canonical;
            if !(crate::hwmon::chip_db::is_known_superio_chip(&chip)
                || crate::hwmon::chip_db::tachs_are_unpaired(&chip))
            {
                return None;
            }
            let device_id = device_id_for_hwmon_dir(&dir);
            let has_writable = writable.iter().any(|(c, d)| *c == chip && *d == device_id);
            (has_writable && every_fan_reads_zero(&dir)).then_some(chip)
        })
        .collect();
    silent.sort();
    silent.dedup();
    silent
}

fn every_fan_reads_zero(hwmon_dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(hwmon_dir) else {
        return false;
    };
    let mut fans = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_prefix("fan")?.strip_suffix("_input"))
                .is_some_and(|i| !i.is_empty() && i.bytes().all(|b| b.is_ascii_digit()))
        })
        .peekable();
    fans.peek().is_some()
        && fans.all(|p| read_sysfs_string(&p).is_ok_and(|v| v.trim().parse::<u32>() == Ok(0)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn pci(sys: &Path, bdf: &str, vendor: &str, device: &str) {
        let d = sys.join("bus/pci/devices").join(bdf);
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("vendor"), format!("{vendor}\n")).unwrap();
        fs::write(d.join("device"), format!("{device}\n")).unwrap();
    }

    #[test]
    fn an_ordinary_machine_has_no_bmc() {
        let tmp = tempfile::tempdir().unwrap();
        // Nothing at all, then a PCI bus with other vendors on it.
        assert!(!BmcFacts::read_from(tmp.path()).is_present());
        pci(tmp.path(), "0000:03:00.0", "0x1002", "0x744c");
        // An IPMI class directory with no interface in it: modules loaded, no BMC.
        fs::create_dir_all(tmp.path().join("class/ipmi")).unwrap();
        assert_eq!(BmcFacts::read_from(tmp.path()), BmcFacts::default());
    }

    #[test]
    fn either_kind_of_evidence_is_enough_and_both_are_reported() {
        // The W680-ACE's IPMI card with no IPMI module loaded: PCI alone.
        let tmp = tempfile::tempdir().unwrap();
        pci(tmp.path(), "0000:05:00.0", "0x1a03", "0x1150");
        pci(tmp.path(), "0000:06:00.0", "0x1a03", "0x2000");
        pci(tmp.path(), "0000:07:00.0", "0x1a03", "0x2000");
        let facts = BmcFacts::read_from(tmp.path());
        assert!(facts.is_present());
        assert!(facts.ipmi_interfaces.is_empty());
        assert_eq!(facts.aspeed_pci_ids, ["1a03:1150", "1a03:2000"]);

        // A BMC on another vendor's part: the kernel interface alone.
        let tmp = tempfile::tempdir().unwrap();
        for name in ["ipmi1", "ipmi0", "ipmi", "ipmi_si", "power"] {
            fs::create_dir_all(tmp.path().join("class/ipmi").join(name)).unwrap();
        }
        let facts = BmcFacts::read_from(tmp.path());
        assert!(facts.is_present());
        assert_eq!(facts.ipmi_interfaces, ["ipmi0", "ipmi1"]);
    }

    /// A chip directory with `name`, one `pwm1` and the given fan readings
    /// (`None` = a `fanN_input` that cannot be read as a file).
    fn chip(root: &Path, dir: &str, name: &str, fans: &[Option<&str>]) {
        let d = root.join(dir);
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("name"), format!("{name}\n")).unwrap();
        fs::write(d.join("pwm1"), "128\n").unwrap();
        for (i, rpm) in fans.iter().enumerate() {
            let p = d.join(format!("fan{}_input", i + 1));
            match rpm {
                Some(v) => fs::write(p, format!("{v}\n")).unwrap(),
                None => fs::create_dir_all(p).unwrap(),
            }
        }
    }

    fn writable(chips: &[&str]) -> Vec<(String, String)> {
        // A fixture chip has no `device` link, which discovery spells "nodev".
        chips
            .iter()
            .map(|c| (c.to_string(), "nodev".to_string()))
            .collect()
    }

    /// One SMBIOS structure: `body` follows the 4-byte header.
    fn smbios(kind: u8, body: &[u8], strings: &[u8]) -> Vec<u8> {
        let mut s = vec![kind, 4 + body.len() as u8, 0, 0];
        s.extend(body);
        s.extend(if strings.is_empty() {
            &[0][..]
        } else {
            strings
        });
        s.push(0);
        s
    }

    /// A type 38 body: KCS, IPMI 2.0, slave 0x20, then the base address.
    fn ipmi_body(address: u64) -> Vec<u8> {
        let mut b = vec![1, 0x20, 0x20, 0xff];
        b.extend(address.to_le_bytes());
        b.extend([0, 0]);
        b
    }

    #[test]
    fn an_smbios_ipmi_record_points_at_a_bmc() {
        let system = smbios(1, &[1, 2, 0, 3], b"Dell Inc.\0PowerEdge\0SERIAL38\0");
        let end = smbios(127, &[], b"");
        let ipmi = |a| smbios(38, &ipmi_body(a), b"");
        let table = |parts: &[&[u8]]| parts.concat();
        let cases: &[(&str, Vec<u8>, bool)] = &[
            ("declared", table(&[&system, &ipmi(0xca3), &end]), true),
            ("no address", table(&[&system, &ipmi(0), &end]), false),
            ("no record", table(&[&system, &end]), false),
            ("past the end", table(&[&system, &end, &ipmi(0xca3)]), false),
            (
                "too short",
                table(&[&smbios(38, &[1, 2, 3], b""), &end]),
                false,
            ),
            ("cut off", ipmi(0xca3)[..12].to_vec(), false),
            ("length below a header", vec![38, 0, 0, 0, 0, 0], false),
            ("no string end", vec![1, 4, 0, 0, b'x'], false),
            ("empty", vec![], false),
        ];
        for (name, bytes, expected) in cases {
            assert_eq!(smbios_declares_ipmi(bytes), *expected, "{name}");
            // And through the file the kernel publishes.
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("firmware/dmi/tables");
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("DMI"), bytes).unwrap();
            let facts = BmcFacts::read_from(tmp.path());
            assert_eq!(facts.smbios_ipmi, *expected, "{name}");
            assert_eq!(facts.is_present(), *expected, "{name}");
        }
    }

    #[test]
    fn a_chip_is_silent_only_when_every_fan_was_read_and_read_zero() {
        let cases: &[(&[Option<&str>], bool)] = &[
            // The WRX80E-SAGE's shape: seven tachometers, all zero.
            (&[Some("0"); 7], true),
            (&[Some("0"), Some("812"), Some("0")], false),
            // Unknown is not zero, and no tachometer is no evidence.
            (&[Some("0"), None], false),
            (&[], false),
        ];
        for (fans, expected) in cases {
            let tmp = tempfile::tempdir().unwrap();
            chip(tmp.path(), "hwmon2", "nct6798", fans);
            let silent = chips_with_silent_fans(tmp.path(), &writable(&["nct6798"]));
            assert_eq!(!silent.is_empty(), *expected, "{fans:?}");
        }
    }

    #[test]
    fn only_a_board_fan_chip_with_a_writable_header_can_be_silent() {
        let tmp = tempfile::tempdir().unwrap();
        chip(tmp.path(), "hwmon2", "nct6798", &[Some("0")]);
        chip(tmp.path(), "hwmon3", "arctic_fan", &[Some("0")]);
        chip(tmp.path(), "hwmon4", "nct7904", &[Some("0"); 12]);
        chip(tmp.path(), "hwmon5", "w83795g", &[Some("0"), Some("900")]);
        let all = writable(&["nct6798", "arctic_fan", "nct7904", "w83795g"]);
        // Presence first, so the empty answer below is the gate and not the tree.
        assert_eq!(
            chips_with_silent_fans(tmp.path(), &all),
            ["nct6798", "nct7904"]
        );
        assert!(chips_with_silent_fans(tmp.path(), &writable(&["arctic_fan"])).is_empty());
        assert!(chips_with_silent_fans(tmp.path(), &[]).is_empty());
    }

    /// `assess` over headers discovery really produced: a BMC and a silent chip
    /// give both answers; the same silent chip with no BMC, or with its header
    /// read-only, gives no silent chip.
    #[test]
    fn assess_needs_a_bmc_and_a_writable_header() {
        use std::os::unix::fs::PermissionsExt;
        let run = |bmc: bool, mode: u32| {
            let tmp = tempfile::tempdir().unwrap();
            let hwmon = tmp.path().join("class/hwmon");
            chip(&hwmon, "hwmon2", "nct6798", &[Some("0")]);
            fs::set_permissions(hwmon.join("hwmon2/pwm1"), fs::Permissions::from_mode(mode))
                .unwrap();
            if bmc {
                pci(tmp.path(), "0000:06:00.0", "0x1a03", "0x2000");
            }
            let headers =
                crate::hwmon::pwm_discovery::discover_pwm_headers(&hwmon, &Default::default())
                    .unwrap();
            assert_eq!(headers.len(), 1, "precondition: the header is discovered");
            let (facts, silent) = assess(tmp.path(), &headers);
            (facts.is_present(), silent)
        };
        assert_eq!(run(true, 0o644), (true, vec!["nct6798".to_string()]));
        assert_eq!(run(false, 0o644), (false, vec![]));
        assert_eq!(run(true, 0o444), (true, vec![]));
    }

    /// The module's promise: it reads, and leaves the tree as it found it.
    #[test]
    fn nothing_in_the_tree_is_written() {
        let tmp = tempfile::tempdir().unwrap();
        pci(tmp.path(), "0000:06:00.0", "0x1a03", "0x2000");
        let hwmon = tmp.path().join("class/hwmon");
        chip(&hwmon, "hwmon2", "nct6798", &[Some("0")]);
        fn snapshot(p: &Path, out: &mut Vec<(String, String)>) {
            let mut kids: Vec<_> = fs::read_dir(p)
                .unwrap()
                .map(|e| e.unwrap().path())
                .collect();
            kids.sort();
            for k in kids {
                if k.is_dir() {
                    snapshot(&k, out);
                } else {
                    out.push((k.display().to_string(), fs::read_to_string(&k).unwrap()));
                }
            }
        }
        let (mut before, mut after) = (Vec::new(), Vec::new());
        snapshot(tmp.path(), &mut before);
        assert!(BmcFacts::read_from(tmp.path()).is_present());
        assert_eq!(
            chips_with_silent_fans(&hwmon, &writable(&["nct6798"])),
            ["nct6798"]
        );
        snapshot(tmp.path(), &mut after);
        assert_eq!(before, after);
    }
}
