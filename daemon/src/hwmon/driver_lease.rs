//! The out-of-tree `nct6687d` driver's fan-control lease (DEC-512, `DRV-e`).
//!
//! From `c779787` (2026-11-04) every build of Fred78290/nct6687d publishes
//! `fan_control_watchdog` in the hwmon device's folder: writing 1 to 300 arms
//! or refreshes a lease of that many seconds, `0` disarms it, and a value above
//! 300 is refused. When the lease runs out the driver restores every channel it
//! switched to manual since that channel's last automatic-mode request, logs
//! "fan-control watchdog expired; restored N channels", and disarms itself; a
//! channel that fails to restore keeps it armed and is retried every second.
//! The write does no EC I/O, but it takes the driver lock, which a fan-config
//! handshake can hold for about 3 s.
//!
//! The daemon keeps that lease renewed while it holds any header on such a
//! device, from the engine tick and never from the PWM writes (a tick with
//! nothing to command writes nothing, and a hardware test pauses the engine's
//! writes), so the driver gives the headers back itself if the daemon hangs or
//! dies and `ExecStopPost` never runs. [`LEASE_SECONDS`] is longer than
//! systemd's own watchdog plus its abort window, so a daemon systemd still
//! treats as alive never loses it, and `ExecStopPost` acts before the driver.
//!
//! The ledger ([`HandBackLedger`]) says which headers are held; nothing here
//! takes the controller's mutex, and no lock is held across a write.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use crate::hwmon::handback::HandBackLedger;
use crate::hwmon::pwm_control::SysfsWriter;
use crate::hwmon::pwm_discovery::PwmHeaderDescriptor;

/// The lease attribute's name, in the hwmon device's own folder.
pub const LEASE_ATTR: &str = "fan_control_watchdog";

/// The platform driver that publishes it. In-kernel `nct6683` names its hwmon
/// devices the same way (`nct6683`/`nct6686`/`nct6687`), so the bound driver
/// decides, never the chip name (`hwmon::bound_driver`).
pub const LEASE_DRIVER: &str = "nct6687";

/// The lease the daemon renews every tick, in seconds.
///
/// [SAFETY] Longer than a watchdog stop takes to reach `ExecStopPost` and
/// replay: the renewal is made at the start of a tick and the keep-alive at
/// its end, so a hung daemon's last renewal can be one slow tick older than
/// systemd's `WatchdogSec` (15) count, then `TimeoutAbortSec` (10), then the
/// replay, whose writes can each wait on the same driver lock. Pinned against
/// the unit and the tick budget by a test in `profile_engine::backends`, so
/// the driver acts only where `ExecStopPost` did not, and never over it.
/// Not a promise across a system sleep or a driver lock held past the lease:
/// there, a lapse lets the driver give the headers back and the daemon takes
/// them again on its next write.
pub const LEASE_SECONDS: u32 = 60;

/// The lease the engine writes as it stops, in seconds: long enough for the
/// whole stop (`TimeoutStopSec`, 40) and then `ExecStopPost`, so neither has
/// the driver acting under it. The stop's settle disarms it, or
/// `ExecStopPost` does; the driver acts only if neither ran. Pinned by the
/// same test.
pub const STOP_LEASE_SECONDS: u32 = 120;

/// The driver refuses a longer lease (`NCT6687_FAN_WATCHDOG_MAX_SECONDS`).
const DRIVER_MAX_SECONDS: u32 = 300;
const _: () = assert!(LEASE_SECONDS >= 1 && LEASE_SECONDS <= DRIVER_MAX_SECONDS);
const _: () =
    assert!(STOP_LEASE_SECONDS > LEASE_SECONDS && STOP_LEASE_SECONDS <= DRIVER_MAX_SECONDS);

/// What a lease needs this tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseAction {
    /// The daemon holds a header on the device: arm or refresh the lease.
    Renew,
    /// It holds none, and this process armed the lease: disarm it.
    Disarm,
    /// It holds none and never armed it — another tool's lease, or none — so
    /// leave it alone.
    Nothing,
}

/// The rule, from whether the daemon holds a header on the device and whether
/// this process armed its lease.
pub fn lease_action(holds_a_header: bool, armed_by_us: bool) -> LeaseAction {
    match (holds_a_header, armed_by_us) {
        (true, _) => LeaseAction::Renew,
        (false, true) => LeaseAction::Disarm,
        (false, false) => LeaseAction::Nothing,
    }
}

#[derive(Debug, Default)]
struct ChipState {
    /// Its `fan_control_watchdog` path, which moves with the device (`HID-a`).
    attr: String,
    /// This process wrote a lease that the driver accepted and has not
    /// disarmed it since.
    armed: bool,
    /// When the last accepted renewal landed — to tell a lapse.
    last_renewed: Option<Instant>,
    /// The last write failed; logged once until one succeeds.
    failing: bool,
}

/// One hwmon device whose driver holds a lease.
#[derive(Debug)]
struct LeaseChip {
    /// The headers on it the ledger tracks (those with `pwmN_enable`).
    header_ids: Vec<String>,
    state: Mutex<ChipState>,
}

/// Every lease on this machine, and the ledger that says which headers are held.
#[derive(Debug)]
pub struct DriverLeases {
    chips: Vec<LeaseChip>,
    ledger: Arc<HandBackLedger>,
}

impl DriverLeases {
    /// The devices among `headers` that hold a lease: a writable header with a
    /// mode switch, bound to [`LEASE_DRIVER`], whose folder has [`LEASE_ATTR`].
    /// `None` when there are none. Read once, beside the controller.
    pub fn discover(
        headers: &[PwmHeaderDescriptor],
        ledger: Arc<HandBackLedger>,
    ) -> Option<Arc<Self>> {
        Self::discover_with(headers, ledger, |dir| {
            crate::hwmon::bound_driver::read_bound_driver(dir).as_deref() == Some(LEASE_DRIVER)
                && dir.join(LEASE_ATTR).exists()
        })
    }

    fn discover_with(
        headers: &[PwmHeaderDescriptor],
        ledger: Arc<HandBackLedger>,
        has_lease: impl Fn(&Path) -> bool,
    ) -> Option<Arc<Self>> {
        let mut by_dir: BTreeMap<&Path, Vec<String>> = BTreeMap::new();
        for h in headers {
            if !(h.is_writable && h.supports_enable && h.enable_path.is_some()) {
                continue;
            }
            if let Some(dir) = Path::new(&h.pwm_path).parent() {
                by_dir.entry(dir).or_default().push(h.id.clone());
            }
        }
        let chips: Vec<LeaseChip> = by_dir
            .into_iter()
            .filter(|(dir, _)| has_lease(dir))
            .map(|(dir, header_ids)| {
                let attr = dir.join(LEASE_ATTR).to_string_lossy().into_owned();
                log::info!(
                    "{attr}: the nct6687 driver's fan-control lease — the daemon keeps it \
                     renewed ({LEASE_SECONDS} s) while it holds any of this chip's {} \
                     header(s), so the driver gives them back if the daemon stops answering",
                    header_ids.len()
                );
                LeaseChip {
                    header_ids,
                    state: Mutex::new(ChipState {
                        attr,
                        ..ChipState::default()
                    }),
                }
            })
            .collect();
        (!chips.is_empty()).then(|| Arc::new(Self { chips, ledger }))
    }

    /// Follow `headers` to the folder their device has now (`HID-a`). A driver
    /// loaded again starts with no lease, so this process has armed none: the
    /// next tick arms it where a header is still held.
    pub fn rebind(&self, headers: &[PwmHeaderDescriptor]) {
        for chip in &self.chips {
            let Some(dir) = headers
                .iter()
                .find(|h| chip.header_ids.contains(&h.id))
                .and_then(|h| Path::new(&h.pwm_path).parent())
            else {
                continue;
            };
            *chip.state.lock() = ChipState {
                attr: dir.join(LEASE_ATTR).to_string_lossy().into_owned(),
                ..ChipState::default()
            };
        }
    }

    /// One tick: renew each lease whose device has a header held, disarm each
    /// this process armed whose device has none. Nothing once the shutdown
    /// hand-back has begun (`PTR-s`): from then on the stop decides.
    ///
    /// `now` is read after each write, so a renewal that waited on the driver
    /// lock is dated when it landed.
    pub fn renew_tick(&self, writer: &mut dyn SysfsWriter, now: &dyn Fn() -> Instant) {
        if self.ledger.shutdown_hand_back_begun() {
            return;
        }
        let held: HashSet<String> = self.ledger.taken_ids().into_iter().collect();
        for chip in &self.chips {
            let holds = chip.header_ids.iter().any(|id| held.contains(id));
            let armed = chip.state.lock().armed;
            match lease_action(holds, armed) {
                LeaseAction::Nothing => {}
                LeaseAction::Renew => {
                    // Again per write: the stop may have begun meanwhile.
                    if self.ledger.shutdown_hand_back_begun() {
                        return;
                    }
                    let result = writer.write_file(&chip.attr(), &LEASE_SECONDS.to_string());
                    chip.note_renewal(result.is_ok(), now(), result.err());
                }
                LeaseAction::Disarm => {
                    if self.ledger.shutdown_hand_back_begun() {
                        return;
                    }
                    // Again, right before the write: `held` is a snapshot, and a
                    // take may have landed since (a hardware test, or the
                    // previous tick's write still in flight). A take after this
                    // check is re-armed by the next tick.
                    if chip.holds_any(&self.ledger.taken_ids()) {
                        continue;
                    }
                    let result = writer.write_file(&chip.attr(), "0");
                    chip.note_disarm(result.err(), "no header on it is held any more");
                }
            }
        }
    }

    /// As the engine stops (DEC-512): lengthen each lease whose chip has a
    /// header held, or that this process armed, to [`STOP_LEASE_SECONDS`], so
    /// the driver does not act during the stop or the `ExecStopPost` replay.
    /// Nothing once the shutdown hand-back has begun.
    pub fn extend_for_stop(&self, writer: &mut dyn SysfsWriter) {
        let held = self.ledger.taken_ids();
        for chip in &self.chips {
            if !(chip.holds_any(&held) || chip.state.lock().armed) {
                continue;
            }
            if self.ledger.shutdown_hand_back_begun() {
                return;
            }
            let result = writer.write_file(&chip.attr(), &STOP_LEASE_SECONDS.to_string());
            let mut st = chip.state.lock();
            match result {
                Ok(()) => {
                    st.armed = true;
                    log::info!(
                        "{}: the driver's fan-control lease is {STOP_LEASE_SECONDS} s for the stop",
                        st.attr
                    );
                }
                Err(e) => log::warn!(
                    "{}: could not lengthen the driver's fan-control lease for the stop: {e} — \
                     it may run out during the stop and the driver give headers back",
                    st.attr
                ),
            }
        }
    }

    /// After the stop's hand-back: disarm each lease this process armed whose
    /// device had every header given back, and leave the rest armed so the
    /// driver restores what the daemon could not.
    ///
    /// `failed_ids` are the headers the hand-back wrote nothing to;
    /// `all_attempted` is false when the hand-back did not run to the end (its
    /// deadline, or the ledger's lock), in which case every lease stays armed.
    /// Returns how many leases it left armed.
    pub fn disarm_after_hand_back(
        &self,
        writer: &mut dyn SysfsWriter,
        failed_ids: &[String],
        all_attempted: bool,
    ) -> usize {
        let mut left = 0;
        for chip in &self.chips {
            if !chip.state.lock().armed {
                continue;
            }
            let failed_here = chip.header_ids.iter().any(|id| failed_ids.contains(id));
            if !all_attempted || failed_here {
                log::warn!(
                    "{}: leaving the driver's fan-control lease armed — not every header on \
                     this chip was given back, so the driver restores them within {LEASE_SECONDS} s",
                    chip.attr()
                );
                left += 1;
                continue;
            }
            let result = writer.write_file(&chip.attr(), "0");
            if result.is_err() {
                left += 1;
            }
            chip.note_disarm(result.err(), "every header on it was given back");
        }
        left
    }
}

impl LeaseChip {
    /// Cloned out, so no lock is held across the write that uses it.
    fn attr(&self) -> String {
        self.state.lock().attr.clone()
    }

    fn holds_any(&self, taken: &[String]) -> bool {
        self.header_ids.iter().any(|id| taken.contains(id))
    }

    fn note_renewal(&self, ok: bool, at: Instant, err: Option<crate::error::HwmonError>) {
        let mut st = self.state.lock();
        if !ok {
            if !st.failing {
                st.failing = true;
                log::warn!(
                    "{}: could not renew the driver's fan-control lease: {} — if the daemon \
                     stops answering now, only ExecStopPost gives this chip's headers back",
                    st.attr,
                    err.map_or_else(String::new, |e| e.to_string())
                );
            }
            return;
        }
        if st.failing {
            st.failing = false;
            log::info!(
                "{}: the driver's fan-control lease is renewed again",
                st.attr
            );
        }
        let lease = Duration::from_secs(u64::from(LEASE_SECONDS));
        if let Some(prev) = st.last_renewed {
            let gap = at.saturating_duration_since(prev);
            if st.armed && gap > lease {
                log::warn!(
                    "{}: {} s passed between two renewals of the driver's {LEASE_SECONDS} s \
                     fan-control lease, so it may have lapsed and the driver given this chip's \
                     headers back; the daemon takes them again on its next write (counted as \
                     a firmware reclaim)",
                    st.attr,
                    gap.as_secs()
                );
            }
        }
        st.armed = true;
        st.last_renewed = Some(at);
    }

    fn note_disarm(&self, err: Option<crate::error::HwmonError>, why: &str) {
        let mut st = self.state.lock();
        match err {
            None => {
                st.armed = false;
                st.last_renewed = None;
                st.failing = false;
                log::info!(
                    "{}: disarmed the driver's fan-control lease — {why}",
                    st.attr
                );
            }
            Some(e) => {
                if !st.failing {
                    st.failing = true;
                    log::warn!(
                        "{}: could not disarm the driver's fan-control lease: {e} — it runs out \
                         within {LEASE_SECONDS} s and the driver restores what it saved",
                        st.attr
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::HwmonError;
    use crate::hwmon::handback::HandBack;
    use std::cell::Cell;

    const DIR: &str = "/sys/class/hwmon/hwmon4";
    const OTHER: &str = "/sys/class/hwmon/hwmon5";

    fn header(dir: &str, n: u8) -> PwmHeaderDescriptor {
        PwmHeaderDescriptor {
            id: format!("hwmon:nct6687:{dir}:pwm{n}"),
            chip_name: "nct6687".into(),
            pwm_index: n,
            supports_enable: true,
            is_writable: true,
            pwm_path: format!("{dir}/pwm{n}"),
            enable_path: Some(format!("{dir}/pwm{n}_enable")),
            ..Default::default()
        }
    }

    /// Records writes; refuses every write to a path in `refused`.
    #[derive(Default)]
    struct Writes {
        log: Vec<(String, String)>,
        refused: Vec<String>,
    }

    impl SysfsWriter for Writes {
        fn write_file(&mut self, path: &str, value: &str) -> Result<(), HwmonError> {
            self.log.push((path.into(), value.into()));
            if self.refused.iter().any(|p| p == path) {
                return Err(HwmonError::WriteError {
                    path: path.into(),
                    message: "Input/output error (os error 5)".into(),
                });
            }
            Ok(())
        }
        fn read_file(&self, path: &str) -> Result<String, HwmonError> {
            Err(HwmonError::ReadError {
                path: path.into(),
                message: "not modelled".into(),
            })
        }
    }

    fn attr(dir: &str) -> String {
        format!("{dir}/{LEASE_ATTR}")
    }

    fn rig(headers: &[PwmHeaderDescriptor]) -> (Arc<DriverLeases>, Arc<HandBackLedger>) {
        let ledger = Arc::new(HandBackLedger::new(headers));
        let leases = DriverLeases::discover_with(headers, ledger.clone(), |d| {
            d == Path::new(DIR) || d == Path::new(OTHER)
        })
        .expect("a lease");
        (leases, ledger)
    }

    fn clock() -> (std::rc::Rc<Cell<Instant>>, impl Fn() -> Instant) {
        let t = std::rc::Rc::new(Cell::new(Instant::now()));
        let r = t.clone();
        (t, move || r.get())
    }

    #[test]
    fn the_rule() {
        assert_eq!(lease_action(true, false), LeaseAction::Renew);
        assert_eq!(lease_action(true, true), LeaseAction::Renew);
        assert_eq!(lease_action(false, true), LeaseAction::Disarm);
        assert_eq!(lease_action(false, false), LeaseAction::Nothing);
    }

    /// `HID-a`: the lease moves with its chip, and a driver loaded again holds
    /// none until the next renewal. The other chip's stays as it is.
    #[test]
    fn a_lease_follows_its_chip() {
        let headers = [header(DIR, 1), header(OTHER, 1)];
        let (leases, ledger) = rig(&headers);
        for h in &headers {
            ledger.note_take(&h.id, None);
        }
        leases.renew_tick(&mut Writes::default(), &Instant::now);
        let mut moved = headers[0].clone();
        moved.pwm_path = "/sys/class/hwmon/hwmon8/pwm1".into();
        leases.rebind(&[moved]);
        let armed: Vec<bool> = leases.chips.iter().map(|c| c.state.lock().armed).collect();
        assert_eq!(armed, [false, true]);

        let mut driver = Writes::default();
        leases.renew_tick(&mut driver, &Instant::now);
        let written: Vec<&str> = driver.log.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(written, [attr("/sys/class/hwmon/hwmon8"), attr(OTHER)]);
    }

    /// Only a device with a writable header that has a mode switch, and whose
    /// probe says it holds a lease.
    #[test]
    fn discovery_needs_a_held_kind_of_header_and_a_lease() {
        let ledger = Arc::new(HandBackLedger::new(&[]));
        let mut read_only = header(DIR, 1);
        read_only.is_writable = false;
        let mut no_switch = header(DIR, 2);
        no_switch.supports_enable = false;
        no_switch.enable_path = None;
        assert!(
            DriverLeases::discover_with(&[read_only, no_switch], ledger.clone(), |_| true)
                .is_none()
        );
        assert!(
            DriverLeases::discover_with(&[header(DIR, 1)], ledger.clone(), |_| false).is_none()
        );
        let found = DriverLeases::discover_with(
            &[
                header(DIR, 1),
                header(DIR, 2),
                header("/sys/class/hwmon/hwmon9", 1),
            ],
            ledger,
            |d| d == Path::new(DIR),
        )
        .unwrap();
        assert_eq!(found.chips.len(), 1);
        assert_eq!(found.chips[0].attr(), attr(DIR));
        assert_eq!(found.chips[0].header_ids.len(), 2);
    }

    /// The real probe: the bound driver must be `nct6687` (in-kernel `nct6683`
    /// names its devices the same way) and the file must exist.
    #[test]
    fn the_probe_reads_the_bound_driver_and_the_file() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let make = |name: &str, driver: &str, with_attr: bool| {
            let hw = tmp.path().join(name);
            let dev = tmp.path().join(format!("{name}-dev"));
            let drv = tmp.path().join("drivers").join(driver);
            std::fs::create_dir_all(&hw).unwrap();
            std::fs::create_dir_all(&dev).unwrap();
            std::fs::create_dir_all(&drv).unwrap();
            symlink(&dev, hw.join("device")).unwrap();
            symlink(&drv, dev.join("driver")).unwrap();
            if with_attr {
                std::fs::write(hw.join(LEASE_ATTR), "0\n").unwrap();
            }
            hw.to_string_lossy().into_owned()
        };
        let ok = make("hwmon1", "nct6687", true);
        let mainline = make("hwmon2", "nct6683", true);
        let old_build = make("hwmon3", "nct6687", false);
        let ledger = Arc::new(HandBackLedger::new(&[]));
        let found = DriverLeases::discover(
            &[header(&ok, 1), header(&mainline, 1), header(&old_build, 1)],
            ledger,
        )
        .unwrap();
        let attrs: Vec<String> = found.chips.iter().map(|c| c.attr()).collect();
        assert_eq!(attrs, [attr(&ok)]);
    }

    /// [SAFETY] Renewed on every tick while a header is held — whatever the
    /// engine wrote — and disarmed once, when none is.
    #[test]
    fn renewed_while_held_and_disarmed_once_when_not() {
        let headers = [header(DIR, 1), header(DIR, 2)];
        let (leases, ledger) = rig(&headers);
        let (_t, now) = clock();
        let mut w = Writes::default();

        leases.renew_tick(&mut w, &now);
        assert!(
            w.log.is_empty(),
            "nothing held, never armed: nothing written"
        );

        ledger.note_take(&headers[0].id, Some(HandBack::Mode(99)));
        for _ in 0..3 {
            leases.renew_tick(&mut w, &now);
        }
        assert_eq!(w.log, vec![(attr(DIR), LEASE_SECONDS.to_string()); 3]);

        w.log.clear();
        ledger.note_handed_back(&headers[0].id);
        leases.renew_tick(&mut w, &now);
        leases.renew_tick(&mut w, &now);
        assert_eq!(w.log, [(attr(DIR), "0".to_string())], "disarmed once");
    }

    /// A lease this process never armed — another tool's, or one an earlier
    /// daemon left — is never disarmed by it.
    #[test]
    fn a_lease_this_process_never_armed_is_left_alone() {
        let headers = [header(DIR, 1)];
        let (leases, _ledger) = rig(&headers);
        let (_t, now) = clock();
        let mut w = Writes::default();
        leases.renew_tick(&mut w, &now);
        assert_eq!(leases.disarm_after_hand_back(&mut w, &[], true), 0);
        assert!(w.log.is_empty());
    }

    /// A refused renewal does not count as armed (so no disarm follows), and
    /// the next accepted one is.
    #[test]
    fn a_refused_renewal_does_not_count_as_armed() {
        let headers = [header(DIR, 1)];
        let (leases, ledger) = rig(&headers);
        let (_t, now) = clock();
        let mut w = Writes {
            refused: vec![attr(DIR)],
            ..Writes::default()
        };
        ledger.note_take(&headers[0].id, Some(HandBack::Mode(99)));
        leases.renew_tick(&mut w, &now);
        assert!(!leases.chips[0].state.lock().armed);
        assert!(leases.chips[0].state.lock().failing);
        w.refused.clear();
        leases.renew_tick(&mut w, &now);
        let st = leases.chips[0].state.lock();
        assert!(st.armed && !st.failing);
    }

    /// The gap between two accepted renewals is measured, so a lapse can be
    /// told from a slow tick.
    #[test]
    fn a_gap_longer_than_the_lease_is_seen() {
        let headers = [header(DIR, 1)];
        let (leases, ledger) = rig(&headers);
        let (t, now) = clock();
        let mut w = Writes::default();
        ledger.note_take(&headers[0].id, Some(HandBack::Mode(99)));
        leases.renew_tick(&mut w, &now);
        let first = leases.chips[0].state.lock().last_renewed.unwrap();
        t.set(first + Duration::from_secs(u64::from(LEASE_SECONDS) + 5));
        leases.renew_tick(&mut w, &now);
        let second = leases.chips[0].state.lock().last_renewed.unwrap();
        assert!(second.duration_since(first) > Duration::from_secs(u64::from(LEASE_SECONDS)));
    }

    /// [SAFETY] A take that lands after the tick's snapshot of the ledger is
    /// not disarmed over: the disarm reads the ledger again right before it
    /// writes. Driven deterministically by a writer that takes OTHER's header
    /// while DIR's renewal is being written.
    #[test]
    fn a_take_after_the_snapshot_is_not_disarmed_over() {
        struct TakesDuring {
            inner: Writes,
            ledger: Arc<HandBackLedger>,
            take: String,
        }
        impl SysfsWriter for TakesDuring {
            fn write_file(&mut self, path: &str, value: &str) -> Result<(), HwmonError> {
                if path == attr(DIR) {
                    self.ledger.note_take(&self.take, Some(HandBack::Mode(99)));
                }
                self.inner.write_file(path, value)
            }
            fn read_file(&self, path: &str) -> Result<String, HwmonError> {
                self.inner.read_file(path)
            }
        }
        let headers = [header(DIR, 1), header(OTHER, 1)];
        let (leases, ledger) = rig(&headers);
        let (_t, now) = clock();
        // Arm OTHER, then give its header back so the next tick would disarm it.
        ledger.note_take(&headers[1].id, Some(HandBack::Mode(99)));
        leases.renew_tick(&mut Writes::default(), &now);
        ledger.note_handed_back(&headers[1].id);
        ledger.note_take(&headers[0].id, Some(HandBack::Mode(99)));
        let mut w = TakesDuring {
            inner: Writes::default(),
            ledger: ledger.clone(),
            take: headers[1].id.clone(),
        };
        assert!(leases.chips[1].state.lock().armed, "precondition");
        leases.renew_tick(&mut w, &now);
        assert_eq!(
            w.inner.log,
            [(attr(DIR), LEASE_SECONDS.to_string())],
            "OTHER's header was taken during the tick: its lease is not disarmed"
        );
        assert!(leases.chips[1].state.lock().armed);
    }

    /// [SAFETY] `PTR-s`: once the stop's hand-back has begun, the tick writes
    /// nothing — a renewal must not re-arm a lease the stop is about to settle.
    #[test]
    fn nothing_is_written_once_the_shutdown_hand_back_began() {
        let headers = [header(DIR, 1)];
        let (leases, ledger) = rig(&headers);
        let (_t, now) = clock();
        let mut w = Writes::default();
        ledger.note_take(&headers[0].id, Some(HandBack::Mode(99)));
        ledger.begin_shutdown_hand_back();
        leases.renew_tick(&mut w, &now);
        assert!(w.log.is_empty());
    }

    /// [SAFETY] The stop disarms a chip only when every header on it was given
    /// back and the hand-back ran to the end; otherwise the lease stays armed
    /// and the driver restores the rest.
    #[test]
    fn the_stop_disarms_only_fully_released_chips() {
        let headers = [header(DIR, 1), header(DIR, 2), header(OTHER, 1)];
        let (leases, ledger) = rig(&headers);
        let (_t, now) = clock();
        let arm = |w: &mut Writes| {
            for h in &headers {
                ledger.note_take(&h.id, Some(HandBack::Mode(99)));
            }
            leases.renew_tick(w, &now);
        };

        let mut w = Writes::default();
        arm(&mut w);
        w.log.clear();
        assert_eq!(leases.disarm_after_hand_back(&mut w, &[], true), 0);
        assert_eq!(w.log, [(attr(DIR), "0".into()), (attr(OTHER), "0".into())]);

        // One header on DIR failed: DIR stays armed, OTHER is disarmed.
        let mut w = Writes::default();
        arm(&mut w);
        w.log.clear();
        assert_eq!(
            leases.disarm_after_hand_back(&mut w, std::slice::from_ref(&headers[1].id), true),
            1
        );
        assert_eq!(w.log, [(attr(OTHER), "0".into())]);

        // The hand-back did not finish: everything stays armed.
        let mut w = Writes::default();
        arm(&mut w);
        w.log.clear();
        assert_eq!(leases.disarm_after_hand_back(&mut w, &[], false), 2);
        assert!(w.log.is_empty());

        // A refused disarm is reported as left armed.
        let mut w = Writes {
            refused: vec![attr(OTHER)],
            ..Writes::default()
        };
        arm(&mut w);
        w.log.clear();
        assert_eq!(leases.disarm_after_hand_back(&mut w, &[], true), 2 - 1);
    }

    /// [SAFETY] The stop lease is written for every chip with a header held or
    /// a lease this process armed — and for no other, and not once the
    /// shutdown hand-back has begun.
    #[test]
    fn the_stop_lengthens_only_leases_in_use() {
        let headers = [header(DIR, 1), header(OTHER, 1)];
        let (leases, ledger) = rig(&headers);
        let mut w = Writes::default();
        ledger.note_take(&headers[0].id, Some(HandBack::Mode(99)));
        leases.extend_for_stop(&mut w);
        assert_eq!(w.log, [(attr(DIR), STOP_LEASE_SECONDS.to_string())]);
        assert!(
            leases.chips[0].state.lock().armed,
            "the stop's settle disarms it"
        );

        let mut w = Writes::default();
        ledger.begin_shutdown_hand_back();
        leases.extend_for_stop(&mut w);
        assert!(w.log.is_empty());
    }

    /// [SAFETY] The lease outlasts systemd's watchdog plus its abort window
    /// (the fuller bound, with the tick budget and the replay, is pinned in
    /// `profile_engine::backends`), and the stop lease outlasts the stop and
    /// `ExecStopPost` together.
    #[test]
    fn the_lease_outlasts_the_units_watchdog_and_abort_window() {
        let unit = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../packaging/ventulusd.service"
        ))
        .expect("read the daemon unit");
        let secs = |key: &str| -> u32 {
            unit.lines()
                .map(str::trim)
                .filter(|l| !l.starts_with('#'))
                .find_map(|l| l.strip_prefix(key))
                .unwrap_or_else(|| panic!("the unit sets {key}"))
                .trim_end_matches('s')
                .parse()
                .unwrap_or_else(|e| panic!("{key} is a bare number of seconds: {e}"))
        };
        let watchdog = secs("WatchdogSec=");
        let abort = secs("TimeoutAbortSec=");
        let stop = secs("TimeoutStopSec=");
        assert!(
            LEASE_SECONDS > watchdog + abort,
            "lease {LEASE_SECONDS} s <= WatchdogSec {watchdog} + TimeoutAbortSec {abort}"
        );
        // `TimeoutStopSec` bounds the stop, and again `ExecStopPost`.
        assert!(
            STOP_LEASE_SECONDS > 2 * stop,
            "stop lease {STOP_LEASE_SECONDS} s <= the stop plus ExecStopPost ({stop} s each)"
        );
    }
}
