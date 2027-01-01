//! The device segment of an hwmon id, and how a saved id follows its device
//! (`HID-c`, DEC-519).
//!
//! A header or sensor id names its device between the chip and the output:
//! `hwmon:<chip>:<device>:pwm1:<label>`. For a Super-I/O chip or a PCI card that
//! is an address. For two buses it used to hold a number the kernel hands out:
//!
//! * a USB cooler's HID instance counter (`0003:1E71:2007.000A`), which rises on
//!   every re-plug;
//! * an SMBus chip's bus number (`8-002e`), which follows driver load order.
//!
//! Anything saved against such an id was lost when the number changed. The
//! stable forms hold what does not move:
//!
//! * `usb-1e71-2007-0000-15-00.0-p2.3-i1`: model, controller, port path and
//!   interface. A cooler moved to another port is another device;
//! * `i2c-0000-00-14.0-p0-002e`: controller, adapter port and address, by the
//!   rule that names memory modules ([`memory_id`]).
//!
//! Neither holds a `:`, so an id still splits on it. Where the topology cannot
//! be named the old form stays.
//!
//! Saved ids cross between the forms through two rules. Anything that **commands**
//! a fan or picks a reading uses [`resolve`]: exactly one live match of the other
//! form, or nothing. **Pump protection** uses [`may_name`]: every header the id
//! could mean, because a floor too many is harmless and one too few is not. The
//! GUI applies [`resolve`] to its own stores; both are pinned to the shared oracle
//! `tests/fixtures/usb_device_ids.json`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use crate::hwmon::memory_id::{self, is_addr4, is_digits};

/// What the device segment says about the device, the kernel's numbers aside.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Model {
    Usb { vendor: u16, product: u16 },
    I2c { address: u16 },
}

/// A parsed id of an output or reading on one of the two numbered buses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BusId<'a> {
    pub chip: &'a str,
    pub model: Model,
    /// The form that holds a number the kernel assigns.
    pub legacy: bool,
    /// Everything after the device: `pwm1:<label>`, `fan2:<label>`, `temp1`.
    pub tail: &'a str,
}

impl<'a> BusId<'a> {
    /// What two ids share that could name one output of one device.
    fn output(&self) -> (&'a str, Model, &'a str) {
        (self.chip, self.model, self.tail)
    }

    /// What two ids share that could name one device.
    fn device(&self) -> (&'a str, Model) {
        (self.chip, self.model)
    }
}

/// `hwmon:<chip>:<device>:`, the part of an id that names where its device sits.
fn place(id: &str) -> Option<&str> {
    Some(&id[..id.len() - parse(id)?.tail.len()])
}

fn hex4(s: &str, digit: impl Fn(&u8) -> bool) -> Option<u16> {
    (s.len() == 4 && s.as_bytes().iter().all(digit))
        .then(|| u16::from_str_radix(s, 16).ok())
        .flatten()
}

fn lower_hex4(s: &str) -> Option<u16> {
    hex4(s, |b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
}

/// `2` or `4.2.1`.
fn is_port_path(s: &str) -> bool {
    s.split('.').all(is_digits)
}

/// `0003:1E71:2007.000A` in three pieces: bus type, vendor, `<product>.<counter>`.
fn legacy_usb(bus: &str, vendor: &str, rest: &str) -> Option<Model> {
    let any = |b: &u8| b.is_ascii_hexdigit();
    let (product, counter) = rest.split_once('.')?;
    (bus == "0003" && counter.len() >= 4 && counter.as_bytes().iter().all(any)).then_some(())?;
    Some(Model::Usb {
        vendor: hex4(vendor, any)?,
        product: hex4(product, any)?,
    })
}

/// `usb-<vid>-<pid>-<controller>-p<port path>-i<interface>`.
fn stable_usb(device: &str) -> Option<Model> {
    let mut parts = device.strip_prefix("usb-")?.splitn(3, '-');
    let vendor = lower_hex4(parts.next()?)?;
    let product = lower_hex4(parts.next()?)?;
    let (rest, interface) = parts.next()?.rsplit_once("-i")?;
    let (controller, port) = rest.rsplit_once("-p")?;
    (is_digits(interface) && is_port_path(port) && !controller.is_empty())
        .then_some(Model::Usb { vendor, product })
}

/// `8-002e` or `i2c-<controller>…-002e`, and whether it is the first.
fn i2c(device: &str) -> Option<(Model, bool)> {
    let (head, addr) = device.rsplit_once('-')?;
    let model = Model::I2c {
        address: is_addr4(addr).then(|| u16::from_str_radix(addr, 16).ok())??,
    };
    if is_digits(head) {
        return Some((model, true));
    }
    let controller = head.strip_prefix("i2c-")?;
    (!controller.is_empty() && !is_digits(controller)).then_some((model, false))
}

/// Parse an id whose device is on USB or SMBus; `None` for any other, and for a
/// memory module, whose ids have a form of their own ([`memory_id::parse`]).
pub fn parse(id: &str) -> Option<BusId<'_>> {
    let (chip, rest) = id.strip_prefix("hwmon:")?.split_once(':')?;
    if memory_id::MEMORY_MODULE_CHIPS.contains(&chip) {
        return None;
    }
    let (device, tail) = rest.split_once(':')?;
    let (model, legacy, tail) = if let Some(model) = stable_usb(device) {
        (model, false, tail)
    } else if let Some((model, legacy)) = i2c(device) {
        (model, legacy, tail)
    } else {
        let (vendor, tail) = tail.split_once(':')?;
        let (product, tail) = tail.split_once(':')?;
        (legacy_usb(device, vendor, product)?, true, tail)
    };
    (!tail.is_empty()).then_some(BusId {
        chip,
        model,
        legacy,
        tail,
    })
}

/// The live id a saved header or sensor id refers to, or `None`.
///
/// A live id is itself. Otherwise every other id of the same chip, model and
/// output is a candidate, live or `unavailable`, in either form, and the id moves
/// only when there is exactly one, it is live and it is of the **other** form: of
/// two identical coolers neither is guessed at, and a cooler on another port is
/// not taken for the one that was saved. Memory modules follow the same rule by
/// their own forms.
///
/// `unavailable` are ids that are known but cannot be moved to. One that sits on
/// **another** device of the same kind stops the move whatever output it names, so
/// the headers are evidence for a sensor: they stay listed when their device goes,
/// where its sensors do not.
pub fn resolve<'a, 'b>(
    saved: &str,
    live: impl IntoIterator<Item = &'a str>,
    unavailable: impl IntoIterator<Item = &'b str>,
) -> Option<&'a str> {
    if memory_id::parse(saved).is_some() {
        return memory_id::resolve(saved, live, unavailable);
    }
    let Some(wanted) = parse(saved) else {
        return live.into_iter().find(|id| *id == saved);
    };
    let others: Vec<&str> = unavailable
        .into_iter()
        .filter(|id| parse(id).is_some_and(|p| p.device() == wanted.device()))
        .collect();
    let to = memory_id::only_other_form(saved, live, others.iter().copied(), |id| {
        let p = parse(id)?;
        (p.output() == wanted.output()).then_some(p.legacy != wanted.legacy)
    })?;
    (to == saved || others.iter().all(|id| place(id) == place(to))).then_some(to)
}

/// [SAFETY] Whether `id` is an output that `saved`, which names nothing live,
/// could have meant: the same chip, model and output, on any port and in either
/// form. Only ever a reason to protect a header, never to command one.
pub fn may_name(saved: &str, id: &str) -> bool {
    match (parse(saved), parse(id)) {
        (Some(saved), Some(id)) => saved.output() == id.output(),
        _ => false,
    }
}

/// [SAFETY] Every id of `live` that one of `saved` [`may_name`], leaving out the
/// saved ids that are live themselves. In one pass over each, because a profile
/// brings as many ids as its author likes.
pub fn could_mean<'s, 'l>(
    saved: impl IntoIterator<Item = &'s str>,
    live: impl IntoIterator<Item = &'l str>,
) -> Vec<&'l str> {
    let live: HashSet<&str> = live.into_iter().collect();
    let lost: HashSet<_> = saved
        .into_iter()
        .filter(|id| !live.contains(id))
        .filter_map(|id| Some(parse(id)?.output()))
        .collect();
    if lost.is_empty() {
        return Vec::new();
    }
    live.into_iter()
        .filter(|id| parse(id).is_some_and(|p| lost.contains(&p.output())))
        .collect()
}

/// The ids there are now, for following saved ones.
#[derive(Debug, Clone, Default)]
pub struct LiveIds {
    /// Every header the controller holds. Fixed from startup on: a header whose
    /// device went stays in it.
    pub headers: Vec<String>,
    pub sensors: Vec<String>,
    /// Sensors that do not read at present, which can only stop a move. So can a
    /// header on another device of the same kind (see [`resolve`]).
    pub unavailable: Vec<String>,
}

impl LiveIds {
    pub fn header(&self, saved: &str) -> Option<&str> {
        resolve(saved, self.headers.iter().map(String::as_str), [])
    }

    pub fn sensor(&self, saved: &str) -> Option<&str> {
        resolve(
            saved,
            self.sensors.iter().map(String::as_str),
            self.unavailable
                .iter()
                .chain(&self.headers)
                .map(String::as_str),
        )
    }
}

/// Every id in `saved` that [`resolve`] moves, with its live id. Two saved ids
/// that would meet on one live id, or one that would land on a live id that is
/// itself saved, stay where they are: a record belongs to one device.
pub fn moves<'s>(
    saved: impl IntoIterator<Item = &'s str>,
    live: &[String],
) -> HashMap<String, String> {
    let mut claims: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut seen = HashSet::new();
    for id in saved {
        if seen.insert(id) {
            if let Some(to) = resolve(id, live.iter().map(String::as_str), []) {
                claims.entry(to).or_default().push(id);
            }
        }
    }
    claims
        .into_iter()
        .filter_map(|(to, from)| match from.as_slice() {
            [one] if *one != to => Some((one.to_string(), to.to_string())),
            _ => None,
        })
        .collect()
}

/// Carry a store of per-header records onto the live ids, where it loads and
/// **before** it is pruned to them. `fix` gets the old id, the new one and the
/// record, so the record's own copies can follow.
pub fn rekey_to_live<V>(
    records: &mut BTreeMap<String, V>,
    live: &[String],
    mut fix: impl FnMut(&str, &str, &mut V),
) -> usize {
    let moves = moves(records.keys().map(String::as_str), live);
    for (from, to) in &moves {
        if let Some(mut record) = records.remove(from) {
            fix(from, to, &mut record);
            records.insert(to.clone(), record);
        }
    }
    moves.len()
}

/// `id` with its device taken along, when it is on the device that `from` was on
/// and that `to` now names.
pub fn carry(from: &str, to: &str, id: &str) -> Option<String> {
    let (from, to) = (place(from)?, place(to)?);
    id.strip_prefix(from).map(|tail| format!("{to}{tail}"))
}

/// The device segment of the chip at `hwmon_dir`, for every id built on it.
pub fn device_id(chip_name: &str, hwmon_dir: &Path) -> String {
    memory_id::device_id_for_memory_chip(chip_name, hwmon_dir)
        .or_else(|| stable_segment(hwmon_dir))
        .unwrap_or_else(|| link_segment(hwmon_dir))
}

/// The device segment from the `device` link alone: an address, or for a device
/// [`stable_segment`] cannot name, whatever the kernel calls it.
fn link_segment(hwmon_dir: &Path) -> String {
    let link = hwmon_dir.join("device");
    if !link.exists() {
        return "nodev".to_string();
    }
    let resolved = std::fs::read_link(&link)
        .or_else(|_| std::fs::canonicalize(&link))
        .unwrap_or_else(|e| {
            log::warn!(
                "Could not resolve device symlink for {}: {e}",
                hwmon_dir.display()
            );
            std::path::PathBuf::from("unknown")
        });
    super::util::device_id_from_path(&resolved)
}

/// The stable segment of a USB HID or SMBus device, or `None` where there is
/// nothing of the kind or its place cannot be named.
fn stable_segment(hwmon_dir: &Path) -> Option<String> {
    let device = std::fs::canonicalize(hwmon_dir.join("device")).ok()?;
    let segment = usb_segment(&device).or_else(|| {
        memory_id::stable_device_id(hwmon_dir).map(|id| format!("i2c-{}", id.replace(':', "-")))
    })?;
    // Never publish a form a saved id could not be followed by.
    (!segment.contains(':') && (stable_usb(&segment).is_some() || i2c(&segment).is_some()))
        .then_some(segment)
}

/// `…/0000:15:00.0/usb1/1-2/1-2.3/1-2.3:1.1/0003:1E71:2007.000A`, read from its
/// path: nothing is asked of the device.
fn usb_segment(device: &Path) -> Option<String> {
    let name = device.file_name()?.to_str()?;
    let mut pieces = name.splitn(3, ':');
    let Model::Usb { vendor, product } =
        legacy_usb(pieces.next()?, pieces.next()?, pieces.next()?)?
    else {
        return None;
    };
    // `1-2.3:1.1`: bus and port path, then configuration and interface.
    let interface = device.parent()?;
    let (port, function) = interface.file_name()?.to_str()?.split_once(':')?;
    let (bus, port) = port.split_once('-')?;
    let (_, function) = function.split_once('.')?;
    let root = format!("usb{bus}");
    let controller = interface
        .ancestors()
        .find(|a| a.file_name().is_some_and(|n| n == root.as_str()))?
        .parent()?
        .file_name()?
        .to_str()?
        .replace(':', "-");
    Some(format!(
        "usb-{vendor:04x}-{product:04x}-{controller}-p{port}-i{function}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hwmon::device_identity::fake_sys::{usb_cooler, FakeSys};

    fn strings(v: &serde_json::Value) -> Vec<String> {
        v.as_array()
            .map(|a| a.iter().map(|s| s.as_str().unwrap().into()).collect())
            .unwrap_or_default()
    }

    /// The cross-stack oracle (DEC-519). The GUI's `knowledge/device_id.py` runs
    /// the byte-identical copy: were the two rules to differ, the GUI would save
    /// a fan under one header while the engine drove another.
    #[test]
    fn device_ids_match_the_cross_stack_oracle() {
        let text = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/usb_device_ids.json"
        ))
        .expect("read device-id fixture");
        let v: serde_json::Value = serde_json::from_str(&text).expect("parse device-id fixture");

        let mut parsed = 0;
        for case in v["parse"].as_array().expect("parse array") {
            let (id, want) = (case["id"].as_str().unwrap(), &case["expect"]);
            let Some(got) = parse(id) else {
                assert!(want.is_null(), "{id:?} must parse");
                continue;
            };
            parsed += 1;
            let (bus, model) = match got.model {
                Model::Usb { vendor, product } => ("usb", format!("{vendor:04x}:{product:04x}")),
                Model::I2c { address } => ("i2c", format!("{address:04x}")),
            };
            assert_eq!(
                serde_json::json!({"chip": got.chip, "bus": bus, "legacy": got.legacy,
                                   "model": model, "tail": got.tail}),
                *want,
                "{id:?}"
            );
        }
        assert!(parsed >= 8, "the oracle must exercise every form");

        let mut moved = 0;
        for case in v["resolve"].as_array().expect("resolve array") {
            let saved = case["saved"].as_str().unwrap();
            let (live, gone) = (strings(&case["live"]), strings(&case["unavailable"]));
            let got = resolve(
                saved,
                live.iter().map(String::as_str),
                gone.iter().map(String::as_str),
            );
            assert_eq!(got, case["expect"].as_str(), "{}", case["why"]);
            moved += usize::from(got.is_some_and(|id| id != saved));
        }
        assert!(moved >= 4, "the oracle must contain real moves");

        // Two members of one control that meet on one header, saved in either order.
        for case in v["meet"].as_array().expect("meet array") {
            let member = |id: &str, label: &serde_json::Value| serde_json::json!({"source": "hwmon", "member_id": id, "member_label": label});
            let (moved, live) = (
                member(LEGACY, &case["moved"]),
                member(PORT_2, &case["live"]),
            );
            for pair in [[&moved, &live], [&live, &moved]] {
                let mut doc = serde_json::json!({"controls": [{"members": pair}]});
                let live = LiveIds {
                    headers: vec![PORT_2.into()],
                    ..Default::default()
                };
                crate::profile::follow_devices(&mut doc, &live);
                let kept = doc["controls"][0]["members"].as_array().unwrap();
                assert_eq!(kept.len(), 1, "{case}");
                assert_eq!(kept[0]["member_label"], case["keep"], "{case}");
            }
        }
    }

    const LEGACY: &str = "hwmon:nzxtsmart2:0003:1E71:2007.000A:pwm1:FAN 1";
    const PORT_2: &str = "hwmon:nzxtsmart2:usb-1e71-2007-0000-15-00.0-p2-i0:pwm1:FAN 1";
    const PORT_3: &str = "hwmon:nzxtsmart2:usb-1e71-2007-0000-15-00.0-p3-i0:pwm1:FAN 1";

    /// [SAFETY] Protection follows where a command does not: to every identical
    /// device, and to another port. Never to another output or model.
    #[test]
    fn a_saved_id_may_name_every_output_it_could_have_meant() {
        for (saved, id) in [(LEGACY, PORT_2), (LEGACY, PORT_3), (PORT_2, PORT_3)] {
            assert!(may_name(saved, id), "{saved} {id}");
            assert!(may_name(id, saved), "{id} {saved}");
            assert_eq!(could_mean([saved], [id]), [id]);
        }
        assert!(
            could_mean([PORT_2], [PORT_2, PORT_3]).is_empty(),
            "a live id means itself"
        );
        assert!(could_mean([LEGACY], [PORT_2.replace("pwm1", "pwm2").as_str()]).is_empty());
        assert!(!may_name(LEGACY, &PORT_2.replace("pwm1", "pwm2")));
        assert!(!may_name(LEGACY, &PORT_2.replace("2007", "2009")));
        assert!(!may_name(
            "hwmon:it8696:it87.2624:pwm1:x",
            "hwmon:it8696:it87.2624:pwm1:x"
        ));
    }

    #[test]
    fn records_that_would_meet_stay_where_they_are() {
        let live = [PORT_2.to_string()];
        let other = LEGACY.replace("000A", "0003");
        assert_eq!(
            moves([LEGACY, LEGACY], &live),
            [(LEGACY.to_string(), PORT_2.to_string())].into()
        );
        assert!(moves([LEGACY, other.as_str()], &live).is_empty());
        assert!(moves([LEGACY, PORT_2], &live).is_empty());
    }

    #[test]
    fn what_a_record_names_on_the_same_device_goes_along() {
        assert_eq!(
            carry(
                LEGACY,
                PORT_2,
                "hwmon:nzxtsmart2:0003:1E71:2007.000A:fan1:FAN 1"
            )
            .as_deref(),
            Some("hwmon:nzxtsmart2:usb-1e71-2007-0000-15-00.0-p2-i0:fan1:FAN 1")
        );
        assert_eq!(
            carry(LEGACY, PORT_2, "hwmon:it8696:it87.2624:fan1:x"),
            None,
            "another chip's fan"
        );
    }

    fn id_at(sys: &FakeSys, device: &str, n: u32) -> String {
        let dir = sys.plug(device, n, "nzxtsmart2", &[]);
        let id = device_id("nzxtsmart2", &dir);
        // By the class link too, which is how some walks reach it.
        assert_eq!(
            device_id("nzxtsmart2", &sys.class().join(format!("hwmon{n}"))),
            id
        );
        sys.unplug(device, n);
        id
    }

    /// The point of the change: everything a re-plug or a reboot renumbers is
    /// gone from the id, and the port is in it.
    #[test]
    fn a_usb_cooler_keeps_its_id_across_a_replug() {
        let sys = FakeSys::new();
        let id = id_at(&sys, &usb_cooler(1, "4.2", 1), 3);
        assert_eq!(id, "usb-1e71-2007-0000-15-00.0-p4.2-i0");
        assert_eq!(id_at(&sys, &usb_cooler(7, "4.2", 0xA), 9), id);
        assert_ne!(id_at(&sys, &usb_cooler(1, "4.3", 1), 3), id);
    }

    /// Nothing is named that the path does not say, and every other device keeps
    /// the id it always had.
    #[test]
    fn every_other_device_keeps_its_id() {
        let sys = FakeSys::new();
        for (device, id) in [
            ("platform/it87.2624", "it87.2624"),
            ("pci0000:00/0000:00:18.3", "0000:00:18.3"),
            (
                "virtual/misc/uhid/0005:054C:0CE6.0003",
                "0005:054C:0CE6.0003",
            ),
            (
                "virtual/misc/uhid/0003:1E71:2007.0003",
                "0003:1E71:2007.0003",
            ),
            // A receiver's child: its parent is a HID device, not an interface.
            (
                "pci0000:00/0000:15:00.0/usb1/1-2/1-2:1.0/0003:046D:C52B.0001/0003:046D:4055.0002",
                "0003:046D:4055.0002",
            ),
        ] {
            assert_eq!(id_at(&sys, device, 2), id);
        }
        let orphan = sys.root().join("devices/virtual/hwmon/hwmon7");
        std::fs::create_dir_all(&orphan).unwrap();
        assert_eq!(device_id("x", &orphan), "nodev");
    }

    /// An SMBus chip is named without its bus number, unless a second adapter
    /// could be the one meant.
    #[test]
    fn an_smbus_chip_is_named_by_its_controller_and_port() {
        let plug = |bus: u32, adapters: &[(u32, &str)]| {
            let sys = FakeSys::new();
            let pci = "pci0000:00/0000:00:14.0";
            let dir = sys.plug(&format!("{pci}/i2c-{bus}/{bus}-002e"), 4, "nct7802", &[]);
            for (n, name) in adapters {
                let adapter = sys.root().join("devices").join(format!("{pci}/i2c-{n}"));
                std::fs::create_dir_all(&adapter).unwrap();
                std::fs::write(adapter.join("name"), name).unwrap();
            }
            device_id("nct7802", &dir)
        };
        let port_0 = "SMBus PIIX4 adapter port 0 at 0b00";
        assert_eq!(plug(8, &[(8, port_0)]), "i2c-0000-00-14.0-p0-002e");
        assert_eq!(plug(11, &[(11, port_0)]), "i2c-0000-00-14.0-p0-002e");
        assert_eq!(plug(8, &[(8, port_0), (9, port_0)]), "8-002e");
    }
}
