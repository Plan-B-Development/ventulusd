//! Notice a fan header's device going, and find it again (`HID-a`, DEC-518).
//!
//! The controller refuses to write a header whose device is not the one it was
//! discovered on ([`HwmonDevice::is_present`]). [`header_watch_loop`] is what
//! brings such a header back: once a second it checks each device, and only
//! while one is missing looks through `/sys/class/hwmon` for the same one, by
//! [`HwmonDevice::key`]. Nothing is ever taken on a guess: no key, two candidates
//! or a header that no longer looks the same all leave it missing.
//!
//! [`HeaderRegistry`] is how everyone else learns of it. Each reader of header
//! facts takes the current list from there, so nobody is left with the paths a
//! device had before it moved.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::{Mutex, RwLock};
use tokio::sync::{watch, Notify};

use crate::hwmon::device_identity::HwmonDevice;
use crate::hwmon::handback::HandBackLedger;
use crate::hwmon::pwm_control::{header_order, HwmonPwmController};
use crate::hwmon::pwm_discovery::PwmHeaderDescriptor;

/// How often the devices are checked.
const CHECK_INTERVAL: Duration = Duration::from_secs(1);

/// The longest one check waits for the controller. A write that does not return
/// holds its lock, and the next check tries again.
const CONTROLLER_WAIT: Duration = Duration::from_secs(1);

/// Checks in a row a returned device must be refused before the journal says so:
/// its folder is visible a moment before the driver has put its files in.
const REFUSALS_BEFORE_WARNING: u32 = 3;

/// The controller's headers as they are now, and which of them have no device.
#[derive(Debug, Clone)]
pub struct HeaderView {
    /// In [`header_order`]. The set of ids never changes while the daemon runs;
    /// the paths do, when a device comes back elsewhere.
    pub headers: Arc<[PwmHeaderDescriptor]>,
    /// The headers whose device the last check did not find. For reporting: what
    /// keeps a write from a missing device is the controller's own check.
    pub missing: Arc<HashSet<String>>,
}

#[derive(Debug)]
struct Shared {
    view: RwLock<HeaderView>,
    check_now: Notify,
}

/// The current [`HeaderView`], shared by everything that reads header facts. A
/// lock nothing holds across any I/O, so a tokio worker may read it.
#[derive(Debug, Clone)]
pub struct HeaderRegistry(Arc<Shared>);

impl From<Vec<PwmHeaderDescriptor>> for HeaderRegistry {
    fn from(mut headers: Vec<PwmHeaderDescriptor>) -> Self {
        headers.sort_by(|a, b| header_order(a).cmp(&header_order(b)));
        Self(Arc::new(Shared {
            view: RwLock::new(HeaderView {
                headers: headers.into(),
                missing: Arc::default(),
            }),
            check_now: Notify::new(),
        }))
    }
}

impl Default for HeaderRegistry {
    fn default() -> Self {
        Vec::new().into()
    }
}

impl HeaderRegistry {
    pub fn view(&self) -> HeaderView {
        self.0.view.read().clone()
    }

    pub fn headers(&self) -> Arc<[PwmHeaderDescriptor]> {
        self.0.view.read().headers.clone()
    }

    /// Put `returned` in place of the headers with the same ids, which are no
    /// longer missing. Only for the controller, which calls it under its lock.
    pub(crate) fn replace(&self, returned: &[PwmHeaderDescriptor]) {
        let mut view = self.0.view.write();
        let by_id: HashMap<&str, &PwmHeaderDescriptor> =
            returned.iter().map(|h| (h.id.as_str(), h)).collect();
        view.headers = view
            .headers
            .iter()
            .map(|h| (*by_id.get(h.id.as_str()).unwrap_or(&h)).clone())
            .collect();
        view.missing = Arc::new(
            view.missing
                .iter()
                .filter(|id| !by_id.contains_key(id.as_str()))
                .cloned()
                .collect(),
        );
    }

    fn set_missing(&self, missing: HashSet<String>) {
        if *self.0.view.read().missing != missing {
            self.0.view.write().missing = Arc::new(missing);
        }
    }

    /// Ask [`header_watch_loop`] to check now rather than at its next second.
    pub fn request_check(&self) {
        self.0.check_now.notify_one();
    }
}

/// Check the headers' devices for as long as the daemon runs.
///
/// [SAFETY] A task of its own, with at most one check outstanding. It waits for
/// the controller's lock, which a wedged write can hold, and reads other chips'
/// folders, so neither the engine's tick nor the sensor passes may wait for it.
/// It writes no hardware: a header it brings back is driven by the engine's next
/// tick, and handed back by whoever hands back the rest.
pub async fn header_watch_loop(
    controller: Arc<Mutex<HwmonPwmController>>,
    registry: HeaderRegistry,
    ledger: Arc<HandBackLedger>,
    hwmon_root: &Path,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut tick = tokio::time::interval(CHECK_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut watch = HeaderWatch::new(registry.clone(), ledger.clone());

    loop {
        tokio::select! {
            biased;
            _ = shutdown.changed() => return,
            _ = registry.0.check_now.notified() => {}
            _ = tick.tick() => {}
        }

        let (controller, root) = (controller.clone(), hwmon_root.to_path_buf());
        let mut pass = tokio::task::spawn_blocking(move || {
            watch.check(&controller, &root);
            watch
        });
        let joined = tokio::select! {
            biased;
            _ = shutdown.changed() => return,
            joined = &mut pass => joined,
        };
        match joined {
            Ok(checked) => watch = checked,
            Err(e) => {
                log::error!("fan header check panicked: {e}");
                watch = HeaderWatch::new(registry.clone(), ledger.clone());
            }
        }
    }
}

/// What one refused device has been refused for, and for how many checks.
#[derive(Debug, Default)]
struct Refusal {
    why: String,
    checks: u32,
}

/// The checks' memory: which devices are missing, and what has been logged.
struct HeaderWatch {
    registry: HeaderRegistry,
    ledger: Arc<HandBackLedger>,
    /// By device and not by path: one can take the path another had.
    missing: HashSet<HwmonDevice>,
    refusals: HashMap<HwmonDevice, Refusal>,
}

impl HeaderWatch {
    fn new(registry: HeaderRegistry, ledger: Arc<HandBackLedger>) -> Self {
        Self {
            registry,
            ledger,
            missing: HashSet::new(),
            refusals: HashMap::new(),
        }
    }

    /// One check: publish which headers have no device, and bring back each one
    /// whose device is there again.
    fn check(&mut self, controller: &Mutex<HwmonPwmController>, hwmon_root: &Path) {
        let headers = self.registry.headers();
        // [SAFETY] By device and not by path: an I2C chip can come back at the
        // path another had, and their headers would then move together.
        let mut devices: Vec<(&Arc<HwmonDevice>, Vec<&PwmHeaderDescriptor>)> = Vec::new();
        for h in headers.iter() {
            let Some(device) = &h.device else { continue };
            match devices.iter_mut().find(|(d, _)| *d == device) {
                Some((_, on_it)) => on_it.push(h),
                None => devices.push((device, vec![h])),
            }
        }
        let (here, gone): (Vec<_>, Vec<_>) = devices
            .into_iter()
            .partition(|(device, _)| device.is_present());

        self.registry.set_missing(
            gone.iter()
                .flat_map(|(_, on_it)| on_it.iter().map(|h| h.id.clone()))
                .collect(),
        );
        for (device, on_it) in &gone {
            if self.missing.insert(HwmonDevice::clone(device)) {
                log::warn!(
                    "{} at {}: the device is gone, so its {} fan header(s) cannot be set, by the \
                     thermal emergency either, {}: {}",
                    on_it[0].chip_name,
                    device.dir().display(),
                    on_it.len(),
                    if device.key().is_some() {
                        "until it is back"
                    } else {
                        "and nothing identifies it if it comes back, so it needs a daemon restart"
                    },
                    ids(on_it)
                );
            }
        }
        if gone.is_empty() {
            return;
        }
        self.ledger.refresh_record();

        let bound: HashSet<&Path> = here.iter().map(|(device, _)| device.dir()).collect();
        let found: Vec<(PathBuf, HwmonDevice)> = live_devices(hwmon_root)
            .into_iter()
            .filter(|(_, d)| !bound.contains(d.dir()))
            .collect();
        for (device, on_it) in &gone {
            let Some(key) = device.key() else { continue };
            let chip = on_it[0].chip_name.as_str();
            let is_it = |d: &HwmonDevice| d.key() == Some(key) && chip_name_is(d.dir(), chip);
            let mut candidates = found.iter().filter(|(_, d)| is_it(d));
            let Some((link, candidate)) = candidates.next() else {
                continue;
            };
            let twins = gone
                .iter()
                .filter(|(d, h)| d.key() == Some(key) && h[0].chip_name == chip)
                .count();
            let result = if candidates.next().is_some() || twins > 1 {
                Err("more than one device answers to it".to_string())
            } else {
                let to = Arc::new(candidate.clone());
                on_it
                    .iter()
                    .map(|h| relocate(h, &to))
                    .collect::<Result<Vec<_>, _>>()
            };
            match result {
                Err(why) => self.refuse(device, on_it, why),
                Ok(returned) => {
                    // Busy, or stopping: the next check, or the stop, sees to it.
                    let Some(mut ctrl) = controller.try_lock_for(CONTROLLER_WAIT) else {
                        continue;
                    };
                    if !ctrl.rebind(returned) {
                        continue;
                    }
                    drop(ctrl);
                    self.missing.remove(device.as_ref());
                    self.refusals.remove(device.as_ref());
                    log::info!(
                        "{chip} is back, as {}: its {} fan header(s) can be set again: {}",
                        link.display(),
                        on_it.len(),
                        ids(on_it)
                    );
                }
            }
        }
    }

    fn refuse(&mut self, device: &HwmonDevice, on_it: &[&PwmHeaderDescriptor], why: String) {
        let refusal = self.refusals.entry(device.clone()).or_default();
        if refusal.why != why {
            *refusal = Refusal { why, checks: 0 };
        }
        refusal.checks += 1;
        if refusal.checks == REFUSALS_BEFORE_WARNING {
            log::warn!(
                "{} is back, but {}: its {} fan header(s) stay out of use until that \
                 changes or the daemon is restarted: {}",
                on_it[0].chip_name,
                refusal.why,
                on_it.len(),
                ids(on_it)
            );
        }
    }
}

fn ids(headers: &[&PwmHeaderDescriptor]) -> String {
    let ids: Vec<&str> = headers.iter().map(|h| h.id.as_str()).collect();
    ids.join(", ")
}

fn chip_name_is(dir: &Path, chip: &str) -> bool {
    crate::hwmon::chip_name::read_chip_name(dir).is_ok_and(|n| n.canonical == chip)
}

/// Every device under `hwmon_root` now, with its `hwmonN` link. One that goes
/// while this looks is left out.
pub(crate) fn live_devices(hwmon_root: &Path) -> Vec<(PathBuf, HwmonDevice)> {
    let Ok(entries) = std::fs::read_dir(hwmon_root) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|e| Some((e.path(), HwmonDevice::at(&e.path()).ok()?)))
        .collect()
}

/// `header` on the folder its device has now, or why that folder cannot stand in
/// for the one it had. Everything discovery decided about the header stays as it
/// was: its id, its role, and so its pump protection.
fn relocate(
    header: &PwmHeaderDescriptor,
    to: &Arc<HwmonDevice>,
) -> Result<PwmHeaderDescriptor, String> {
    let n = header.pwm_index;
    let path = |file: String| to.dir().join(file);
    let text = |p: PathBuf| p.to_string_lossy().into_owned();

    let pwm = path(format!("pwm{n}"));
    let Ok(meta) = std::fs::metadata(&pwm) else {
        return Err(format!("it has no pwm{n}"));
    };
    if header.is_writable && meta.permissions().readonly() {
        return Err(format!("its pwm{n} is read-only now"));
    }
    let enable = path(format!("pwm{n}_enable"));
    if enable.exists() != header.supports_enable {
        return Err(format!("its pwm{n}_enable came or went"));
    }
    let tach = path(format!("fan{n}_input"));
    if header.rpm_path.is_some() && !tach.exists() {
        return Err(format!("it has no fan{n}_input"));
    }
    // [SAFETY] A pump on a DC header has the higher floor. Becoming DC raises it
    // at once; no longer being DC would lower it, which waits for a restart.
    let mode = match header.pwm_mode {
        dc @ Some(crate::profile::PWM_MODE_DC) => dc,
        before => {
            let now = std::fs::read_to_string(path(format!("pwm{n}_mode")))
                .ok()
                .and_then(|s| s.trim().parse().ok());
            if before.is_some() && now.is_none() {
                return Err(format!("its pwm{n}_mode cannot be read"));
            }
            now
        }
    };
    Ok(PwmHeaderDescriptor {
        pwm_path: text(pwm),
        enable_path: header.supports_enable.then(|| text(enable)),
        rpm_path: header.rpm_path.is_some().then(|| text(tach)),
        alarm_path: header
            .alarm_path
            .is_some()
            .then(|| text(path(format!("fan{n}_alarm")))),
        pwm_mode: mode,
        device: Some(to.clone()),
        ..header.clone()
    })
}

/// Give each freshly discovered header the id the running controller knows the
/// same output by. They differ where the device's place cannot be named
/// ([`device_id`](crate::hwmon::device_id)) or the driver labels the output
/// differently now, and a client that saved the new one would name a header nothing
/// drives.
///
/// Then add the headers of the controller that were not found, whose device is
/// away. A client that took them for gone would see one device where the daemon
/// knows of two identical ones, and move a saved id to it (DEC-519).
pub fn match_running(found: &mut Vec<PwmHeaderDescriptor>, running: &[PwmHeaderDescriptor]) {
    fn output(h: &PwmHeaderDescriptor) -> Option<(&str, &str, u8)> {
        Some((h.device.as_ref()?.key()?, &h.chip_name, h.pwm_index))
    }
    let mut ids: HashMap<(&str, &str, u8), Option<&str>> = HashMap::new();
    for h in running {
        if let Some(key) = output(h) {
            ids.entry(key)
                .and_modify(|id| *id = None)
                .or_insert(Some(&h.id));
        }
    }
    for h in found.iter_mut() {
        if let Some(Some(id)) = output(h).and_then(|key| ids.get(&key)) {
            h.id = id.to_string();
        }
    }
    let away: Vec<_> = running
        .iter()
        .filter(|h| !found.iter().any(|f| f.id == h.id))
        .cloned()
        .collect();
    found.extend(away);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::health::cache::StateCache;
    use crate::hwmon::board_catalogue::BoardContext;
    use crate::hwmon::device_identity::fake_sys::{usb_cooler, FakeSys};
    use crate::hwmon::handback::HandBackOutcome;
    use crate::hwmon::lease::{HwmonWriter, LeaseManager};
    use crate::hwmon::pwm_control::{HwmonControlError, RealSysfsWriter};
    use crate::hwmon::pwm_discovery::discover_pwm_headers;

    const CHIP: &str = "platform/it87.2624";
    const OTHER: &str = "platform/it87.2656";
    /// Automatic mode at 40 %, with a tach.
    const FAN: &[(&str, &str)] = &[("pwm1", "102"), ("pwm1_enable", "2"), ("fan1_input", "900")];

    /// The daemon as `main.rs` builds it on what `sys` holds now, checked by hand.
    struct Daemon {
        sys: FakeSys,
        ctrl: Arc<Mutex<HwmonPwmController>>,
        watch: HeaderWatch,
        lease: String,
    }

    impl Daemon {
        fn start(sys: FakeSys) -> Self {
            let headers = discover_pwm_headers(&sys.class(), &BoardContext::default()).unwrap();
            let mut ctrl = HwmonPwmController::new(
                headers,
                LeaseManager::new(),
                Box::new(RealSysfsWriter),
                Arc::new(StateCache::new()),
            );
            ctrl.handback()
                .set_record_path(sys.root().join("hwmon-handback"));
            let lease = ctrl
                .lease_manager_mut()
                .take_lease(HwmonWriter::Engine)
                .unwrap()
                .lease_id;
            let watch = HeaderWatch::new(ctrl.registry(), ctrl.handback().clone());
            Self {
                sys,
                ctrl: Arc::new(Mutex::new(ctrl)),
                watch,
                lease,
            }
        }

        fn check(&mut self) {
            self.watch.check(&self.ctrl, &self.sys.class());
        }

        /// The one header of the chip named `chip`.
        fn id(&self, chip: &str) -> String {
            let headers = self.watch.registry.headers();
            let mut on_it = headers.iter().filter(|h| h.chip_name == chip);
            let id = on_it.next().expect("discovered").id.clone();
            assert!(on_it.next().is_none(), "one header on {chip}");
            id
        }

        fn set(&self, id: &str, pct: u8) -> Result<(), HwmonControlError> {
            self.ctrl.lock().set_pwm(id, pct, &self.lease).map(|_| ())
        }

        fn is_missing(&self, id: &str) -> bool {
            self.watch.registry.view().missing.contains(id)
        }

        fn record(&self) -> String {
            std::fs::read_to_string(self.sys.root().join("hwmon-handback")).unwrap()
        }
    }

    fn read(dir: &Path, file: &str) -> String {
        std::fs::read_to_string(dir.join(file)).unwrap()
    }

    fn duty(pct: u8) -> String {
        crate::pwm::percent_to_raw(pct).to_string()
    }

    fn is_gone(r: Result<(), HwmonControlError>) -> bool {
        use crate::error::HwmonError::Missing;
        matches!(r, Err(HwmonControlError::Hardware(Missing { .. })))
    }

    /// [SAFETY] `HID-a`: two chips that swap numbers keep their own fans. Through
    /// `/sys/class/hwmon` each command would drive the other chip.
    #[test]
    fn two_chips_that_swap_numbers_keep_their_own_fans() {
        let sys = FakeSys::new();
        sys.plug(CHIP, 2, "it8696", FAN);
        sys.plug(OTHER, 3, "it87952", FAN);
        let mut d = Daemon::start(sys);
        let (a, b) = (d.id("it8696"), d.id("it87952"));
        d.set(&a, 50).unwrap();
        d.set(&b, 60).unwrap();

        d.sys.unplug(CHIP, 2);
        d.sys.unplug(OTHER, 3);
        let b_dir = d.sys.plug(OTHER, 2, "it87952", FAN);
        let a_dir = d.sys.plug(CHIP, 3, "it8696", FAN);

        assert!(is_gone(d.set(&a, 70)) && is_gone(d.set(&b, 80)));
        assert_eq!(
            (read(&a_dir, "pwm1"), read(&b_dir, "pwm1")),
            ("102".to_string(), "102".to_string()),
            "nothing is written before each is found again"
        );

        d.check();
        d.set(&a, 70).unwrap();
        d.set(&b, 80).unwrap();
        assert_eq!(
            (read(&a_dir, "pwm1"), read(&b_dir, "pwm1")),
            (duty(70), duty(80))
        );
        assert!(!d.is_missing(&a) && !d.is_missing(&b));
    }

    /// [SAFETY] A chip that goes for good leaves its number to another: its
    /// command fails for as long as it is away, and the other is not touched.
    #[test]
    fn a_header_that_never_returns_fails_and_drives_nothing_else() {
        let sys = FakeSys::new();
        sys.plug(CHIP, 2, "it8696", FAN);
        sys.plug(OTHER, 3, "it87952", FAN);
        let mut d = Daemon::start(sys);
        let (a, b) = (d.id("it8696"), d.id("it87952"));
        d.set(&a, 50).unwrap();

        d.sys.unplug(CHIP, 2);
        d.sys.unplug(OTHER, 3);
        let b_dir = d.sys.plug(OTHER, 2, "it87952", FAN);
        for _ in 0..5 {
            d.check();
            assert!(is_gone(d.set(&a, 50)), "the steady command fails too");
        }
        assert_eq!(read(&b_dir, "pwm1"), "102");
        assert!(d.is_missing(&a) && !d.is_missing(&b));
        let role = |id: &str| d.ctrl.lock().header(id).map(|h| h.role);
        assert!(role(&a).is_some(), "the header, and its role, stay");
        d.set(&b, 60).unwrap();
    }

    /// A driver loaded again under the same number is a new device to write to:
    /// it came back in the firmware's hands, and a command that had settled must
    /// take it and write, not coalesce.
    #[test]
    fn a_header_back_under_the_same_number_is_taken_again() {
        let sys = FakeSys::new();
        sys.plug(CHIP, 2, "it8696", FAN);
        let mut d = Daemon::start(sys);
        let id = d.id("it8696");
        d.set(&id, 50).unwrap();

        d.sys.unplug(CHIP, 2);
        let dir = d.sys.plug(CHIP, 2, "it8696", FAN);
        assert!(is_gone(d.set(&id, 50)), "until it has been looked at again");
        d.check();
        d.set(&id, 50).unwrap();
        assert_eq!(
            (read(&dir, "pwm1_enable"), read(&dir, "pwm1")),
            ("1".to_string(), duty(50))
        );
    }

    /// A device that is back before the next command leaves no trace but the take:
    /// the firmware did not reclaim the header, and nothing else moved its duty.
    #[test]
    fn a_quick_return_is_not_mistaken_for_a_reclaim_or_a_second_writer() {
        let sys = FakeSys::new();
        sys.plug(CHIP, 2, "it8696", FAN);
        let mut d = Daemon::start(sys);
        let id = d.id("it8696");
        d.set(&id, 50).unwrap();
        d.sys.unplug(CHIP, 2);
        let dir = d.sys.plug(CHIP, 2, "it8696", FAN);
        d.check();
        d.set(&id, 50).unwrap();
        assert_eq!(
            (read(&dir, "pwm1_enable"), read(&dir, "pwm1")),
            ("1".to_string(), duty(50))
        );
        assert!(d.ctrl.lock().enable_revert_counts().is_empty());
    }

    /// [SAFETY] `it87` and `nct6775` leave the chip in manual mode at the last
    /// duty when they are unloaded. What the header is given back to is what it
    /// was doing before the daemon first took it, and the crash record names
    /// where it is now before anything is written there.
    #[test]
    fn a_returned_header_is_given_back_what_it_first_had() {
        let sys = FakeSys::new();
        let old = sys.plug(CHIP, 2, "it8696", FAN);
        let mut d = Daemon::start(sys);
        let id = d.id("it8696");
        d.set(&id, 50).unwrap();
        assert!(d.record().contains(&old.display().to_string()));

        d.sys.unplug(CHIP, 2);
        let ours = duty(50);
        let left: &[(&str, &str)] = &[("pwm1", &ours), ("pwm1_enable", "1"), ("fan1_input", "900")];
        let dir = d.sys.plug(CHIP, 5, "it8696", left);
        d.check();
        let record = d.record();
        assert!(
            record.contains(&format!(
                "{0}/pwm1_enable\t{0}/pwm1\tmode\t2",
                dir.display()
            )),
            "{record}"
        );
        assert!(!record.contains(&old.display().to_string()), "{record}");

        d.set(&id, 60).unwrap();
        let outcome = d.ctrl.lock().hand_back(&id, &d.lease).unwrap();
        assert_eq!(outcome, Some(HandBackOutcome::Restored));
        assert_eq!(read(&dir, "pwm1_enable"), "2");
    }

    /// A USB cooler comes back with another bus number, HID counter and `hwmonN`.
    /// On another port it is another cooler.
    #[test]
    fn a_usb_cooler_is_found_on_its_own_port_only() {
        let sys = FakeSys::new();
        sys.plug(&usb_cooler(1, "4.2", 1), 4, "kraken2023", FAN);
        let mut d = Daemon::start(sys);
        let id = d.id("kraken2023");
        d.sys.unplug(&usb_cooler(1, "4.2", 1), 4);

        let elsewhere = d.sys.plug(&usb_cooler(1, "4.3", 2), 4, "kraken2023", FAN);
        d.check();
        assert!(is_gone(d.set(&id, 70)) && d.is_missing(&id));
        assert_eq!(read(&elsewhere, "pwm1"), "102");

        let back = d.sys.plug(&usb_cooler(3, "4.2", 0xB), 9, "kraken2023", FAN);
        d.check();
        d.set(&id, 70).unwrap();
        assert_eq!(read(&back, "pwm1"), duty(70));
        assert_eq!(read(&elsewhere, "pwm1"), "102");
    }

    /// Two of the same hub are told apart by their ports, whatever their numbers
    /// do; and a device two others answer to is left alone.
    #[test]
    fn identical_devices_are_never_guessed_between() {
        let sys = FakeSys::new();
        let (left, right) = (usb_cooler(1, "1", 1), usb_cooler(1, "2", 2));
        sys.plug(&left, 4, "nzxtsmart2", FAN);
        sys.plug(&right, 5, "nzxtsmart2", FAN);
        let mut d = Daemon::start(sys);
        let on = |d: &Daemon, dir: &Path| {
            let headers = d.watch.registry.headers();
            let of = |h: &&PwmHeaderDescriptor| h.pwm_path.starts_with(dir.to_str().unwrap());
            headers.iter().find(of).map(|h| h.id.clone())
        };
        let left_id = on(&d, &d.sys.dir(&left, 4)).unwrap();
        let right_id = on(&d, &d.sys.dir(&right, 5)).unwrap();
        d.sys.unplug(&left, 4);
        d.sys.unplug(&right, 5);
        let (left, right) = (usb_cooler(1, "1", 4), usb_cooler(1, "2", 3));
        let right_dir = d.sys.plug(&right, 4, "nzxtsmart2", FAN);
        let left_dir = d.sys.plug(&left, 5, "nzxtsmart2", FAN);
        d.check();
        assert_eq!(on(&d, &left_dir).as_ref(), Some(&left_id));
        assert_eq!(on(&d, &right_dir).as_ref(), Some(&right_id));

        // The same port twice: one of them is not the cooler that went.
        d.sys.unplug(&left, 5);
        let (one, two) = (usb_cooler(1, "1", 6), usb_cooler(2, "1", 7));
        let dirs = [
            d.sys.plug(&one, 5, "nzxtsmart2", FAN),
            d.sys.plug(&two, 6, "nzxtsmart2", FAN),
        ];
        d.check();
        assert!(d.is_missing(&left_id) && is_gone(d.set(&left_id, 80)));
        for dir in dirs {
            assert_eq!(read(&dir, "pwm1"), "102");
        }
    }

    /// [SAFETY] An SMBus chip's path holds two numbers the kernel hands out again,
    /// so one can come back at the path another had. Each keeps its own headers,
    /// whichever is listed first, and the crash record, which has only paths to go
    /// by, leaves out the one whose path another has.
    #[test]
    fn a_chip_that_takes_anothers_path_is_not_taken_for_it() {
        for (first, second) in [("adt7475", "w83795g"), ("w83795g", "adt7475")] {
            let sys = FakeSys::new();
            let adapter = |bus: u32| format!("pci0000:00/0000:00:14.0/i2c-{bus}");
            let plug = |sys: &FakeSys, bus: u32, port: u32, n: u32, chip: &str| {
                let dir = sys.plug(&format!("{}/{bus}-002e", adapter(bus)), n, chip, FAN);
                let name = format!("SMBus PIIX4 adapter port {port} at 0b00");
                let at = sys.root().join("devices").join(adapter(bus)).join("name");
                std::fs::write(at, name).unwrap();
                dir
            };
            plug(&sys, 8, 0, 4, first);
            let second_was = plug(&sys, 9, 2, 5, second);
            let mut d = Daemon::start(sys);
            let (a, b) = (d.id(first), d.id(second));
            d.set(&b, 50).unwrap();
            let line = format!("{0}/pwm1_enable\t{0}/pwm1\t", second_was.display());
            assert!(d.record().contains(&line), "precondition");

            d.sys.unplug(&format!("{}/8-002e", adapter(8)), 4);
            d.sys.unplug(&format!("{}/9-002e", adapter(9)), 5);
            d.check();
            assert!(d.record().contains(&line), "nothing is there: it stays");
            plug(&d.sys, 8, 4, 7, "another");
            let a_dir = plug(&d.sys, 9, 0, 5, first);
            assert_eq!(a_dir, second_was);
            d.check();
            assert!(!d.is_missing(&a) && d.is_missing(&b), "{first} first");
            assert!(!d.record().contains(&line), "{}", d.record());

            let b_dir = plug(&d.sys, 10, 2, 6, second);
            d.check();
            assert!(!d.is_missing(&a) && !d.is_missing(&b), "{first} first");
            d.set(&a, 70).unwrap();
            d.set(&b, 80).unwrap();
            assert_eq!(
                (read(&a_dir, "pwm1"), read(&b_dir, "pwm1")),
                (duty(70), duty(80)),
                "{first} first"
            );
            assert!(d.record().contains(&b_dir.display().to_string()));
        }
    }

    /// [SAFETY] A chip that is back at its own path but not looked at yet stays on
    /// the crash record: `it87` left it in manual mode, and the path is right.
    #[test]
    fn a_device_back_at_its_own_path_stays_on_the_record() {
        let sys = FakeSys::new();
        sys.plug(CHIP, 2, "it8696", FAN);
        let d = Daemon::start(sys);
        d.set(&d.id("it8696"), 50).unwrap();
        let record = d.record();
        d.sys.unplug(CHIP, 2);
        d.sys.plug(CHIP, 2, "it8696", FAN);
        d.ctrl.lock().handback().refresh_record();
        assert_eq!(d.record(), record);
    }

    /// A test reads a header's paths before it holds the controller. If the
    /// device comes back in between, it does not start.
    #[tokio::test]
    async fn a_diagnostic_does_not_start_on_paths_from_before_a_return() {
        use crate::api::handlers::{begin_verify_pause, take_verify_lease};
        let sys = FakeSys::new();
        sys.plug(CHIP, 2, "it8696", FAN);
        let headers = discover_pwm_headers(&sys.class(), &BoardContext::default()).unwrap();
        let id = headers[0].id.clone();
        let cache = Arc::new(StateCache::new());
        let ctrl = HwmonPwmController::new(
            headers,
            LeaseManager::new(),
            Box::new(RealSysfsWriter),
            cache.clone(),
        );
        let ledger = ctrl.handback().clone();
        let handle = crate::api::hwmon_handle::HwmonHandle::new(ctrl);
        let mut watch = HeaderWatch::new(handle.registry().clone(), ledger);
        let pause = || begin_verify_pause(&cache, Duration::from_secs(30)).expect("free");

        let before = handle.header(&id).unwrap();
        sys.unplug(CHIP, 2);
        sys.plug(CHIP, 5, "it8696", FAN);
        watch.check(handle.controller(), &sys.class());
        let Err((status, _)) = take_verify_lease(&handle, pause(), before).await else {
            panic!("started on the old paths");
        };
        assert_eq!(status, axum::http::StatusCode::SERVICE_UNAVAILABLE);
        let active = handle
            .controller()
            .lock()
            .lease_manager()
            .active_lease()
            .is_some();
        assert!(!active, "and it took nothing");

        let now = handle.header(&id).unwrap();
        assert!(take_verify_lease(&handle, pause(), now).await.is_ok());
    }

    /// Another chip at the same I/O address is another chip.
    #[test]
    fn another_chip_at_the_same_address_is_not_taken_for_it() {
        let sys = FakeSys::new();
        sys.plug(CHIP, 2, "it8696", FAN);
        let mut d = Daemon::start(sys);
        let id = d.id("it8696");
        d.sys.unplug(CHIP, 2);
        let dir = d.sys.plug(CHIP, 2, "it8689", FAN);
        d.check();
        assert!(d.is_missing(&id) && is_gone(d.set(&id, 70)));
        assert_eq!(read(&dir, "pwm1"), "102");
    }

    /// A driver's folder is visible before it has put its files in, so a device
    /// is taken back whole or not at all, and looked at again.
    #[test]
    fn a_device_is_taken_back_only_once_it_is_complete() {
        let files: Vec<(&str, &str)> = FAN.iter().copied().chain([("pwm1_mode", "1")]).collect();
        for late in &files {
            let sys = FakeSys::new();
            sys.plug(CHIP, 2, "it8696", &files);
            let mut d = Daemon::start(sys);
            let id = d.id("it8696");
            d.sys.unplug(CHIP, 2);
            let others: Vec<_> = files.iter().copied().filter(|f| f != late).collect();
            let dir = d.sys.plug(CHIP, 2, "it8696", &others);
            d.check();
            assert!(d.is_missing(&id), "taken back without {}", late.0);
            std::fs::write(dir.join(late.0), late.1).unwrap();
            d.check();
            assert!(!d.is_missing(&id), "{} is there now", late.0);
        }
    }

    /// [SAFETY] The DC pump floor is the higher one: a header that comes back DC
    /// gets it at once, and one that comes back PWM keeps it.
    #[test]
    fn a_returned_header_can_only_raise_its_pump_floor() {
        for (before, after, expected) in [("1", "0", 0), ("0", "1", 0), ("1", "1", 1)] {
            let sys = FakeSys::new();
            let with = |mode| -> Vec<(&str, &str)> {
                FAN.iter().copied().chain([("pwm1_mode", mode)]).collect()
            };
            sys.plug(CHIP, 2, "it8696", &with(before));
            let mut d = Daemon::start(sys);
            let id = d.id("it8696");
            d.sys.unplug(CHIP, 2);
            d.sys.plug(CHIP, 2, "it8696", &with(after));
            d.check();
            assert!(!d.is_missing(&id));
            assert_eq!(
                d.watch.registry.headers()[0].pwm_mode,
                Some(expected),
                "{before} then {after}"
            );
        }
    }

    /// [SAFETY] `PTR-s`: the stop's hand-back may already have read the old
    /// paths, so from then on no header moves and nothing is written.
    #[test]
    fn nothing_is_brought_back_once_the_stop_hands_back() {
        let sys = FakeSys::new();
        sys.plug(CHIP, 2, "it8696", FAN);
        let mut d = Daemon::start(sys);
        let id = d.id("it8696");
        d.set(&id, 50).unwrap();
        d.sys.unplug(CHIP, 2);
        let dir = d.sys.plug(CHIP, 3, "it8696", FAN);
        d.ctrl.lock().handback().begin_shutdown_hand_back();
        let record = d.record();

        d.check();
        assert!(d.is_missing(&id) && d.set(&id, 90).is_err());
        assert_eq!(read(&dir, "pwm1"), "102");
        assert_eq!(d.record(), record);
    }

    /// The stop gives a missing header nothing, and never what is there instead.
    #[test]
    fn a_hand_back_does_not_write_to_the_device_that_took_the_path() {
        let sys = FakeSys::new();
        sys.plug(CHIP, 2, "it8696", FAN);
        let d = Daemon::start(sys);
        d.set(&d.id("it8696"), 50).unwrap();
        d.sys.unplug(CHIP, 2);
        let dir = d
            .sys
            .plug(CHIP, 2, "another", &[("pwm1", "7"), ("pwm1_enable", "1")]);

        let taken = d.ctrl.lock().handback().try_taken(Duration::ZERO).unwrap();
        assert_eq!(taken.len(), 1);
        assert_eq!(
            taken[0].give_back(&mut RealSysfsWriter),
            HandBackOutcome::Failed
        );
        assert_eq!(
            (read(&dir, "pwm1_enable"), read(&dir, "pwm1")),
            ("1".to_string(), "7".to_string())
        );
    }

    /// [SAFETY] The duty of a header with no mode switch is known only from the
    /// daemon's own writes. After a return it is unknown, which an exit raises.
    #[test]
    fn the_exit_floor_does_not_trust_a_duty_from_before_the_device_went() {
        let sys = FakeSys::new();
        let files = &[("pwm1", "102"), ("fan1_input", "900")];
        sys.plug(CHIP, 2, "it8696", files);
        let mut d = Daemon::start(sys);
        let id = d.id("it8696");
        d.set(&id, 80).unwrap();
        d.sys.unplug(CHIP, 2);
        let dir = d.sys.plug(CHIP, 2, "it8696", files);
        d.check();
        d.ctrl.lock().apply_exit_floor(50);
        assert_eq!(
            read(&dir, "pwm1"),
            "255",
            "80 % is no longer what it runs at"
        );
    }

    /// DEC-512: the driver's lease is armed where its chip is now.
    #[test]
    fn the_driver_lease_moves_with_its_chip() {
        use crate::hwmon::driver_lease::{DriverLeases, LEASE_ATTR, LEASE_SECONDS};
        let sys = FakeSys::new();
        let chip = "platform/nct6687.2592";
        let files: Vec<(&str, &str)> = FAN.iter().copied().chain([(LEASE_ATTR, "0")]).collect();
        sys.plug(chip, 2, "nct6687", &files);
        let driver = sys.root().join("devices").join(chip).join("driver");
        std::os::unix::fs::symlink("../../bus/platform/drivers/nct6687", driver).unwrap();
        let mut d = Daemon::start(sys);
        let id = d.id("nct6687");
        let ledger = d.ctrl.lock().handback().clone();
        let leases = DriverLeases::discover(&d.watch.registry.headers(), ledger).expect("a lease");
        d.ctrl.lock().set_driver_leases(Some(leases.clone()));
        d.set(&id, 50).unwrap();

        d.sys.unplug(chip, 2);
        let dir = d.sys.plug(chip, 5, "nct6687", &files);
        d.check();
        leases.renew_tick(&mut RealSysfsWriter, &std::time::Instant::now);
        assert_eq!(read(&dir, LEASE_ATTR), LEASE_SECONDS.to_string());
    }

    /// A test that was running when its fan went reads the old paths, so it must
    /// not go on to its next duty on the new one. One refusal ends the run; the
    /// restore that follows lands.
    #[test]
    fn a_diagnostic_stops_when_its_device_comes_back() {
        let sys = FakeSys::new();
        sys.plug(CHIP, 2, "it8696", FAN);
        let mut d = Daemon::start(sys);
        let id = d.id("it8696");
        let force = |d: &Daemon, owner| {
            let mut ctrl = d.ctrl.lock();
            ctrl.lease_manager_mut().force_take_lease(owner).lease_id
        };
        let come_back = |d: &mut Daemon| {
            d.sys.unplug(CHIP, 2);
            let dir = d.sys.plug(CHIP, 2, "it8696", FAN);
            d.check();
            dir
        };
        d.lease = force(&d, HwmonWriter::Verify);
        d.set(&id, 30).unwrap();
        let dir = come_back(&mut d);
        assert!(d.set(&id, 20).is_err(), "the next duty of the sweep");
        assert_eq!(read(&dir, "pwm1"), "102");
        d.set(&id, 60).expect("its restore");
        assert_eq!(read(&dir, "pwm1"), duty(60));

        // [SAFETY] Nothing holds the emergency back, whose first write this is.
        d.lease = force(&d, HwmonWriter::Verify);
        let dir = come_back(&mut d);
        d.lease = force(&d, HwmonWriter::ThermalSafety);
        d.set(&id, 100).unwrap();
        assert_eq!(read(&dir, "pwm1"), "255");
    }

    /// One driver can run two chips, and both come back in one check. The test on
    /// either of them ends.
    #[test]
    fn a_diagnostic_stops_when_two_devices_come_back_at_once() {
        for chip in ["it8696", "it87952"] {
            let sys = FakeSys::new();
            sys.plug(CHIP, 2, "it8696", FAN);
            sys.plug(OTHER, 3, "it87952", FAN);
            let mut d = Daemon::start(sys);
            let id = d.id(chip);
            d.lease = {
                let mut ctrl = d.ctrl.lock();
                let owner = HwmonWriter::Verify;
                ctrl.lease_manager_mut().force_take_lease(owner).lease_id
            };
            d.set(&id, 30).unwrap();
            d.sys.unplug(CHIP, 2);
            d.sys.unplug(OTHER, 3);
            d.sys.plug(CHIP, 2, "it8696", FAN);
            d.sys.plug(OTHER, 3, "it87952", FAN);
            d.check();
            d.set(&id, 100)
                .expect("a stall probe's kick, which must start the fan");
            assert!(
                d.set(&id, 20).is_err(),
                "{chip}: the next duty of the sweep"
            );
            d.set(&id, 60).expect("its restore");
        }
    }

    /// A returned cooler has the id it had. Where a rescan would still name one
    /// otherwise, as when its driver labels the output now, `/hwmon/rescan` names
    /// it as the daemon does.
    #[test]
    fn a_rescan_publishes_the_ids_the_daemon_is_using() {
        let sys = FakeSys::new();
        sys.plug(&usb_cooler(1, "1", 1), 4, "nzxtsmart2", FAN);
        sys.plug(&usb_cooler(1, "2", 2), 5, "nzxtsmart2", FAN);
        let running = discover_pwm_headers(&sys.class(), &BoardContext::default()).unwrap();
        sys.unplug(&usb_cooler(1, "1", 1), 4);
        let back = sys.plug(&usb_cooler(1, "1", 9), 4, "nzxtsmart2", FAN);
        sys.plug(CHIP, 7, "it8696", FAN);

        let found = discover_pwm_headers(&sys.class(), &BoardContext::default()).unwrap();
        for h in &running {
            assert!(found.iter().any(|f| f.id == h.id), "{} came back", h.id);
        }

        std::fs::write(back.join("fan1_label"), "FAN 1").unwrap();
        let mut found = discover_pwm_headers(&sys.class(), &BoardContext::default()).unwrap();
        let id_of = |headers: &[PwmHeaderDescriptor], port: &str| {
            let on = format!("/1-{port}/");
            let h = headers.iter().find(|h| h.pwm_path.contains(&on)).unwrap();
            h.id.clone()
        };
        assert_ne!(id_of(&found, "1"), id_of(&running, "1"), "precondition");
        match_running(&mut found, &running);
        assert_eq!(id_of(&found, "1"), id_of(&running, "1"));
        assert_eq!(id_of(&found, "2"), id_of(&running, "2"));
        assert!(
            found.iter().any(|h| h.chip_name == "it8696"),
            "a new one stays"
        );

        sys.unplug(&usb_cooler(1, "2", 2), 5);
        let mut found = discover_pwm_headers(&sys.class(), &BoardContext::default()).unwrap();
        let gone = id_of(&running, "2");
        assert!(!found.iter().any(|h| h.id == gone), "precondition");
        match_running(&mut found, &running);
        let listed = |id: &str| found.iter().filter(|h| h.id == id).count();
        assert_eq!(listed(&gone), 1, "its device is away, not gone");
        assert_eq!(
            listed(&id_of(&running, "1")),
            1,
            "and nothing is listed twice"
        );
    }

    /// The loop itself: it notices, brings back, and ends on shutdown.
    #[tokio::test(start_paused = true)]
    async fn the_loop_brings_a_header_back() {
        let sys = FakeSys::new();
        sys.plug(CHIP, 2, "it8696", FAN);
        let d = Daemon::start(sys);
        let id = d.id("it8696");
        let registry = d.watch.registry.clone();
        let (stop, stopped) = watch::channel(false);
        let (ctrl, reg, root) = (d.ctrl.clone(), registry.clone(), d.sys.class());
        let ledger = d.ctrl.lock().handback().clone();
        let task =
            tokio::spawn(async move { header_watch_loop(ctrl, reg, ledger, &root, stopped).await });
        let becomes = |missing: bool| {
            let (registry, id) = (registry.clone(), id.clone());
            async move {
                for _ in 0..30 {
                    if registry.view().missing.contains(&id) == missing {
                        return true;
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                false
            }
        };
        d.sys.unplug(CHIP, 2);
        assert!(becomes(true).await);
        let dir = d.sys.plug(CHIP, 6, "it8696", FAN);
        registry.request_check();
        assert!(becomes(false).await);
        d.set(&id, 70).unwrap();
        assert_eq!(read(&dir, "pwm1"), duty(70));
        stop.send(true).unwrap();
        task.await.unwrap();
    }
}
