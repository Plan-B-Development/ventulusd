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
        }
    }

    /// Whether anything points at a BMC.
    pub fn is_present(&self) -> bool {
        !self.ipmi_interfaces.is_empty() || !self.aspeed_pci_ids.is_empty()
    }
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
/// all, so an ordinary machine pays for two directory listings and no chip I/O.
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
