//! Which physical device an hwmon folder belongs to (`HID-a`, DEC-518).
//!
//! `/sys/class/hwmon/hwmonN` names a slot, not a device. The kernel hands `N`
//! out on registration and takes it back when the driver lets go, so after a
//! driver reload or a re-plug the same link can lead to another chip. A header
//! or sensor addressed through it then silently becomes a different one.
//!
//! So everything found in an hwmon folder is addressed by the folder's real path
//! under `/sys/devices`, and carries a [`HwmonDevice`]:
//!
//! * [`HwmonDevice::is_present`] says whether that very folder is still there.
//!   For a USB, PCI or platform device the path alone names the device, so a
//!   late write meets "no such file", never a stranger. An I2C client's path
//!   holds a bus number, which is reused like `N` is, and there the folder's
//!   `(device, inode)` pair is what tells the two apart: sysfs gives a folder
//!   that is made again a new one.
//! * [`HwmonDevice::key`] is what the same device still answers to after it has
//!   gone and come back, by which [`header_watch`](crate::hwmon::header_watch)
//!   finds it.

use std::path::{Path, PathBuf};

use crate::serial::adoption::NodeId;

/// The device behind one hwmon folder, as it was when it was looked at.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HwmonDevice {
    dir: PathBuf,
    node: NodeId,
    key: Option<String>,
}

impl HwmonDevice {
    /// The device behind `hwmon_dir`, which may be the `/sys/class/hwmon` link.
    pub fn at(hwmon_dir: &Path) -> std::io::Result<Self> {
        let dir = std::fs::canonicalize(hwmon_dir)?;
        let node = node_of(&dir)?;
        let key = device_key(&dir);
        Ok(Self { dir, node, key })
    }

    /// The folder's real path, which every path below it is built from.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// What this device is found by when it comes back: its path with every
    /// number the kernel assigns on the way taken out. `None` when nothing
    /// names it that surely, and then it is never found again.
    pub fn key(&self) -> Option<&str> {
        self.key.as_deref()
    }

    /// Whether the same folder is still there. One `stat`, which asks the
    /// kernel's own tables and never the device.
    pub fn is_present(&self) -> bool {
        node_of(&self.dir).is_ok_and(|node| node == self.node)
    }

    /// Whether another device is at this one's path now. Not so while nothing is
    /// there, or when this device itself is back there.
    pub fn is_replaced(&self) -> bool {
        !self.is_present()
            && Self::at(&self.dir).is_ok_and(|now| self.key.is_none() || now.key != self.key)
    }
}

fn node_of(dir: &Path) -> std::io::Result<NodeId> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(dir)?;
    Ok(NodeId {
        dev: m.dev(),
        ino: m.ino(),
    })
}

/// [`HwmonDevice::key`] for the hwmon folder at `dir`.
///
/// * **USB HID:** the controller, the port path, the interface and VID:PID. The
///   USB bus number and the HID instance counter are taken out: both change on a
///   re-plug or a reboot. A device moved to another port is another device.
/// * **I2C/SMBus:** the controller, the adapter's port and the address, by the
///   rule that already names memory modules ([`crate::hwmon::memory_id`]), and
///   nothing where that rule cannot tell two adapters apart.
/// * **Anything else** (a Super-I/O chip's platform device, a PCI card): the
///   path as it is, which holds the I/O or PCI address.
fn device_key(dir: &Path) -> Option<String> {
    let device = std::fs::canonicalize(dir.join("device")).ok()?;
    let parts: Vec<&str> = device
        .iter()
        .map(|c| c.to_str())
        .collect::<Option<Vec<_>>>()?;

    if parts.iter().any(|p| is_numbered(p, "i2c-")) {
        return crate::hwmon::memory_id::stable_device_id(dir).map(|id| format!("i2c/{id}"));
    }

    let (mut on_usb, mut is_hid) = (false, false);
    let mut key = String::new();
    for part in parts {
        let named = if is_numbered(part, "usb") {
            on_usb = true;
            "usb"
        } else if let Some(model) = hid_model(part) {
            is_hid = true;
            model
        } else if let Some(port) = on_usb.then(|| usb_port(part)).flatten() {
            port
        } else {
            part
        };
        if !key.ends_with('/') {
            key.push('/');
        }
        key.push_str(named.trim_start_matches('/'));
    }
    // A HID device with no port (Bluetooth, `uhid`) has only its counter.
    (on_usb || !is_hid).then_some(key)
}

/// `<prefix><digits>`, such as `usb3` or `i2c-8`.
fn is_numbered(part: &str, prefix: &str) -> bool {
    part.strip_prefix(prefix)
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// `0003:1E71:2007` of a HID device's `0003:1E71:2007.000A`.
fn hid_model(part: &str) -> Option<&str> {
    let (model, instance) = part.split_once('.')?;
    let is_hex = |s: &str| s.len() == 4 && s.bytes().all(|b| b.is_ascii_hexdigit());
    (model.split(':').count() == 3
        && model.split(':').all(is_hex)
        && !instance.is_empty()
        && instance.bytes().all(|b| b.is_ascii_hexdigit()))
    .then_some(model)
}

/// The port path of a USB device or interface without its bus number: `4.2` of
/// `1-4.2`, `4.2:1.0` of `1-4.2:1.0`.
fn usb_port(part: &str) -> Option<&str> {
    let (bus, port) = part.split_once('-')?;
    (!bus.is_empty()
        && bus.bytes().all(|b| b.is_ascii_digit())
        && port.starts_with(|c: char| c.is_ascii_digit())
        && port
            .bytes()
            .all(|b| b.is_ascii_digit() || b == b'.' || b == b':'))
    .then_some(port)
}

/// A fake `/sys` in which hwmon devices come and go as the kernel makes them,
/// for every test that is about which device a path leads to.
#[cfg(test)]
pub(crate) mod fake_sys {
    use std::os::unix::fs::symlink;
    use std::path::{Path, PathBuf};

    pub(crate) struct FakeSys {
        tmp: tempfile::TempDir,
    }

    /// Where one USB cooler sits: bus number, port path, HID instance counter.
    pub(crate) fn usb_cooler(bus: u32, port: &str, instance: u32) -> String {
        format!(
            "pci0000:00/0000:00:02.1/0000:15:00.0/usb{bus}/{bus}-{port}/{bus}-{port}:1.0/\
             0003:1E71:2007.{instance:04X}"
        )
    }

    impl FakeSys {
        pub(crate) fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(tmp.path().join("class/hwmon")).unwrap();
            std::fs::create_dir_all(tmp.path().join("devices")).unwrap();
            // Gone folders are parked here rather than deleted: a real one's
            // inode number is not handed out again, and a tmpfs one's can be.
            std::fs::create_dir_all(tmp.path().join("gone")).unwrap();
            Self { tmp }
        }

        pub(crate) fn root(&self) -> &Path {
            self.tmp.path()
        }

        pub(crate) fn class(&self) -> PathBuf {
            self.tmp.path().join("class/hwmon")
        }

        /// The real folder of `hwmon<n>` on `device`.
        pub(crate) fn dir(&self, device: &str, n: u32) -> PathBuf {
            self.tmp
                .path()
                .join("devices")
                .join(device)
                .join(format!("hwmon/hwmon{n}"))
        }

        /// Register `device` as `hwmon<n>`, holding `files`.
        pub(crate) fn plug(
            &self,
            device: &str,
            n: u32,
            chip: &str,
            files: &[(&str, &str)],
        ) -> PathBuf {
            let dir = self.dir(device, n);
            std::fs::create_dir_all(&dir).unwrap();
            // As sysfs spells it: relative, and ending in the device's own name.
            let name = Path::new(device).file_name().unwrap();
            symlink(Path::new("../../..").join(name), dir.join("device")).unwrap();
            std::fs::write(dir.join("name"), chip).unwrap();
            for (file, value) in files {
                std::fs::write(dir.join(file), value).unwrap();
            }
            symlink(&dir, self.class().join(format!("hwmon{n}"))).unwrap();
            dir
        }

        /// Take `hwmon<n>` on `device` away, as its driver letting go does.
        pub(crate) fn unplug(&self, device: &str, n: u32) {
            std::fs::remove_file(self.class().join(format!("hwmon{n}"))).unwrap();
            let gone = self.tmp.path().join("gone");
            let count = std::fs::read_dir(&gone).unwrap().count();
            std::fs::rename(self.dir(device, n), gone.join(count.to_string())).unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake_sys::{usb_cooler, FakeSys};
    use super::*;

    fn key_of(sys: &FakeSys, device: &str, n: u32) -> Option<String> {
        let dir = sys.plug(device, n, "chip", &[]);
        let key = HwmonDevice::at(&dir).unwrap().key().map(str::to_string);
        sys.unplug(device, n);
        key
    }

    /// A cooler keeps its key across everything a re-plug or a reboot renumbers,
    /// and has another one on another port.
    #[test]
    fn a_usb_device_is_named_by_its_port_and_not_by_a_counter() {
        let sys = FakeSys::new();
        let key = key_of(&sys, &usb_cooler(1, "4.2", 1), 3).unwrap();
        assert!(key.ends_with("/usb/4.2/4.2:1.0/0003:1E71:2007"), "{key}");
        assert_eq!(
            key_of(&sys, &usb_cooler(7, "4.2", 0xA), 9).as_ref(),
            Some(&key)
        );
        assert_ne!(
            key_of(&sys, &usb_cooler(1, "4.3", 1), 3).as_ref(),
            Some(&key)
        );
    }

    #[test]
    fn platform_and_pci_devices_are_named_by_their_address() {
        let sys = FakeSys::new();
        for (one, other) in [
            ("platform/it87.2624", "platform/it87.2656"),
            ("platform/it87.2624", "platform/nct6775.2624"),
            (
                "pci0000:00/0000:00:01.1/0000:03:00.0",
                "pci0000:00/0000:00:01.1/0000:04:00.0",
            ),
        ] {
            let key = key_of(&sys, one, 2).unwrap();
            assert_eq!(key_of(&sys, one, 5).as_ref(), Some(&key), "{one}");
            assert_ne!(key_of(&sys, other, 2).as_ref(), Some(&key), "{other}");
        }
    }

    /// An SMBus chip's folder holds a bus number the kernel reassigns; its key
    /// is the controller and the adapter's port.
    #[test]
    fn an_i2c_chip_is_named_by_its_controller_and_port() {
        let sys = FakeSys::new();
        let plug = |bus: u32, port: u32| {
            let adapter = format!("pci0000:00/0000:00:14.0/i2c-{bus}");
            let client = format!("{adapter}/{bus}-002e");
            let dir = sys.plug(&client, 4, "w83795g", &[]);
            let name = format!("SMBus PIIX4 adapter port {port} at 0b00");
            std::fs::write(sys.root().join("devices").join(&adapter).join("name"), name).unwrap();
            let key = HwmonDevice::at(&dir).unwrap().key().map(str::to_string);
            sys.unplug(&client, 4);
            std::fs::rename(
                sys.root().join("devices").join(&adapter),
                sys.root().join(format!("adapter-{bus}-{port}")),
            )
            .unwrap();
            key
        };
        let key = plug(8, 0);
        assert_eq!(key.as_deref(), Some("i2c/0000:00:14.0-p0-002e"));
        assert_eq!(plug(11, 0), key, "another bus number, the same chip");
        assert_ne!(plug(8, 2), key, "the same bus number, another port");
    }

    /// Nothing surer than a counter or a slot number names these, so they are
    /// never taken for a device that went.
    #[test]
    fn a_device_nothing_names_has_no_key() {
        let sys = FakeSys::new();
        assert_eq!(
            key_of(&sys, "virtual/misc/uhid/0005:054C:0CE6.0003", 1),
            None
        );
        let orphan = sys.root().join("devices/virtual/hwmon/hwmon7");
        std::fs::create_dir_all(&orphan).unwrap();
        assert_eq!(HwmonDevice::at(&orphan).unwrap().key(), None);
    }

    /// The same path is not the same device: the folder was made again.
    #[test]
    fn a_folder_that_is_made_again_is_not_the_one_that_was_there() {
        let sys = FakeSys::new();
        let chip = "platform/it87.2624";
        sys.plug(chip, 2, "it8696", &[]);
        let device = HwmonDevice::at(&sys.class().join("hwmon2")).unwrap();
        assert_eq!(
            device.dir(),
            std::fs::canonicalize(sys.dir(chip, 2)).unwrap(),
            "the link is resolved"
        );
        assert!(device.is_present());

        sys.unplug(chip, 2);
        assert!(!device.is_present());
        sys.plug(chip, 2, "it8696", &[]);
        assert!(!device.is_present());
        let again = HwmonDevice::at(&sys.class().join("hwmon2")).unwrap();
        assert_eq!((again.dir(), again.key()), (device.dir(), device.key()));
    }
}
