//! Give hardware back exactly as it was found (DEC-382 — `TS-a`/`TS-b`/`TS-c`).
//!
//! The daemon takes an hwmon header away from firmware by writing
//! `pwmN_enable=1`. Until DEC-382 every route that gave one back — the clean
//! shutdown, the panic hook and `ExecStopPost` — wrote a hardcoded `2`, and the
//! routes that end a thermal force, a diagnostic or a profile gave nothing back
//! at all. `2` is "automatic" only on `it87`, the board this was validated on:
//! on `nct6775` it selects Thermal Cruise rather than the Smart Fan IV (`5`) the
//! BIOS left, and on `nzxt-kraken3` it uploads a curve buffer that is all zero
//! unless something wrote it, which puts the pump on a 0 % curve.
//!
//! The rule here is the one `fancontrol` (`PWM_ENABLE_ORIG_STATE`) and `fan2go`
//! (`onExit: restore`) both follow: read what a header was doing just before the
//! daemon first took it, and give back exactly that. Where that is impossible or
//! known to be unsafe, fall back to full speed, as `fancontrol` does — unless the
//! driver's own semantics say what to give back instead ([`driver_rule`]).
//!
//! # The record
//!
//! A crashed daemon cannot give anything back itself, so every take is written
//! to a small record **before** the `pwm_enable=1` write, and `ExecStopPost`
//! (`ventulus-restore-auto`) replays it. It lives in the unit's
//! `RuntimeDirectory`, so it has exactly the lifetime the record needs:
//! `ExecStopPost` removes it once it has replayed it (the unit keeps the
//! directory itself since DEC-487, so a start refused by a running daemon cannot
//! delete that daemon's record), and a reboot, which returns every header to its
//! BIOS mode anyway, empties `/run`. It is tmpfs, so a take costs no disk I/O,
//! and it needs no `fsync`: the only failure it has to survive is the death of
//! this process.
//!
//! One line per header the daemon holds right now, tab-separated:
//!
//! ```text
//! <pwmN_enable path>  <pwmN path>  mode        <value>  write pwm_enable = value
//! <pwmN_enable path>  <pwmN path>  write-only  <value>  the same, confirmed by the write alone
//! <pwmN_enable path>  <pwmN path>  manual      <raw>    write pwm_enable = 1, pwm = raw
//! <pwmN_enable path>  <pwmN path>  full        -        fancontrol's fallback
//! ```
//!
//! A header on [`HandBack::Automatic`] has a second line after its `mode 2` one:
//!
//! ```text
//! <pwmN_auto_start path>  <pwmN path>  curve-start  <raw>  once pwm_enable reads 2
//! ```
//!
//! A line of its own, rather than a fifth column, so a `ventulus-restore-auto`
//! older than the daemon skips it (its first field is not the header's enable
//! file) instead of misreading the mode line and falling back to full speed.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;

use crate::hwmon::device_identity::HwmonDevice;
use crate::hwmon::pwm_control::SysfsWriter;
use crate::hwmon::pwm_discovery::PwmHeaderDescriptor;

/// File name of the record inside the unit's runtime directory.
pub const RECORD_FILE_NAME: &str = "hwmon-handback";

/// The unit's runtime directory: `$RUNTIME_DIRECTORY`, which systemd sets for
/// `RuntimeDirectory=ventulus`, or the same literal for a daemon run by hand.
///
/// Both hand-back records live here — this one and the legacy GPU verify's
/// (`gpu_fan::GPU_RECORD_FILE_NAME`, DEC-414) — because `ventulus-restore-auto`
/// reads both from the same place.
pub fn runtime_dir() -> PathBuf {
    std::env::var_os("RUNTIME_DIRECTORY")
        .and_then(|v| {
            // systemd separates several directories with ':'; this unit has one.
            v.to_str()
                .and_then(|s| s.split(':').next())
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| PathBuf::from("/run/ventulus"))
}

/// The lock that says which process owns the records in the runtime directory
/// (DEC-502): a `flock(2)` on this file, held by the daemon that keeps them from
/// before its first record write until its own hand-back at the stop has run.
///
/// `ventulus-restore-auto` replays the records only when it can take this lock
/// itself, so it never hands back hardware a running daemon drives — one started
/// by hand, while a service start fails before the single-instance lock (a
/// broken config). The kernel releases it however the owner ends, SIGKILL
/// included, so no PID or `/proc` lookup is needed; the unit's sandbox
/// (`ProtectProc=invisible`, a reduced capability set) hides a full-root daemon's
/// `/proc` entry from the helper anyway. A daemon that cannot take it keeps no
/// record: another daemon's would otherwise be overwritten.
pub const RECORD_LOCK_FILE_NAME: &str = "handback.lock";

/// Claim the records in `dir` for this process (DEC-502). Released by
/// [`crate::single_instance::InstanceGuard::release`] once the stop's hand-back
/// has run, so `ExecStopPost` can still replay what a wedged write left; by the
/// kernel on any other exit.
pub fn claim_records(
    dir: &Path,
) -> Result<crate::single_instance::InstanceGuard, crate::single_instance::AcquireError> {
    crate::single_instance::acquire_file(&dir.join(RECORD_LOCK_FILE_NAME))
}

/// First line of every record. `ventulus-restore-auto` skips `#` lines.
const RECORD_HEADER: &str = "# ventulus hwmon hand-back record v1: headers the daemon has taken \
     from firmware. Written by ventulusd, replayed by ventulus-restore-auto \
     (ExecStopPost). Do not edit.";

/// The hwmon `name` of `dell-smm-hwmon`, the driver for Dell's SMM fan interface.
const DELL_SMM_CHIP: &str = "dell_smm";

/// The `pwmN_enable` value that gives `dell_smm`'s fans to the BIOS. The driver
/// accepts only this and `1` (manual).
const DELL_SMM_BIOS_CONTROL: u8 = 2;

/// `it87`'s automatic mode, the only one with a [`curve_start_path`] to restore.
const IT87_AUTOMATIC: u8 = 2;

/// The attribute holding the starting duty of `pwm_path`'s firmware curve.
pub(crate) fn curve_start_path(pwm_path: &str) -> String {
    format!("{pwm_path}_auto_start")
}

/// Raw duty at or above which a full-speed fallback counts as having landed.
///
/// `fancontrol`'s own threshold (`pwmdisable`, `-ge 190`): some chips cap or round
/// the register below 255, so demanding exactly 255 would report a fallback that
/// worked as one that failed.
const FULL_SPEED_MIN_RAW: u8 = 190;

/// What giving a header back writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandBack {
    /// Write this `pwmN_enable` value back. Never `1`: a header found in manual
    /// mode is [`HandBack::Manual`], because its duty has to come back with it.
    Mode(u8),
    /// Write `pwmN_enable=2`, then this raw duty to `pwmN_auto_start` (DEC-516).
    ///
    /// On an `it87` chip with the newer automatic PWM the manual duty and the
    /// firmware curve's starting duty are ONE register, so taking the header
    /// overwrites part of the curve, and mode `2` alone hands back a curve that
    /// starts at the daemon's last duty. Only `it87` publishes the attribute,
    /// and only for those chips, so its presence is the condition
    /// ([`HandBack::with_curve_start`]). A build that restores the register
    /// itself (frankcrawford/it87 from 2026-12-31) gets the same value twice.
    Automatic { curve_start: u8 },
    /// Write this `pwmN_enable` value to a switch the driver makes write-only.
    /// Nothing can read it back, so the write succeeding is the only
    /// confirmation there is. Only [`driver_rule`] chooses it (`dell_smm`), never
    /// a reading.
    WriteOnlyMode(u8),
    /// The header was already in manual mode, at this raw duty. Give back both.
    Manual(u8),
    /// The original could not be read, or writing it back is known to be unsafe:
    /// `fancontrol`'s fallback — `pwmN_enable=0` (no control, full speed), else
    /// manual at 255.
    FullSpeed,
}

impl HandBack {
    /// What a header gets back, from what it reported just before the daemon
    /// first took it.
    ///
    /// * A driver whose `pwmN_enable` does not mean what the hwmon ABI says gets
    ///   its own answer ([`driver_rule`]).
    /// * An unreadable `pwmN_enable` is an unrecorded mode → [`Self::FullSpeed`].
    /// * `1` means something — a user, another tool, or a daemon that died
    ///   without its `ExecStopPost` running — already had it in manual mode. The
    ///   duty is part of that state, so an unreadable duty is unrecorded too.
    pub fn from_reading(chip_name: &str, enable: Option<u8>, raw_pwm: Option<u8>) -> Self {
        if let Some(action) = driver_rule(chip_name, enable) {
            return action;
        }
        match enable {
            None => Self::FullSpeed,
            Some(1) => raw_pwm.map_or(Self::FullSpeed, Self::Manual),
            Some(mode) => Self::Mode(mode),
        }
    }

    /// This action with the firmware curve's starting duty, read before the take
    /// (DEC-516). Only a header found in automatic mode (`2`) has one to give
    /// back: in manual mode the same register is the duty [`Self::Manual`]
    /// already carries, and every other answer is the driver's or the fallback's.
    #[must_use]
    pub fn with_curve_start(self, curve_start: Option<u8>) -> Self {
        match (self, curve_start) {
            (Self::Mode(IT87_AUTOMATIC), Some(curve_start)) => Self::Automatic { curve_start },
            _ => self,
        }
    }

    /// The `(kind, value)` columns of this action's record line.
    fn record_columns(self) -> (&'static str, String) {
        match self {
            Self::Mode(mode) => ("mode", mode.to_string()),
            Self::Automatic { .. } => ("mode", IT87_AUTOMATIC.to_string()),
            Self::WriteOnlyMode(mode) => ("write-only", mode.to_string()),
            Self::Manual(raw) => ("manual", raw.to_string()),
            Self::FullSpeed => ("full", "-".to_string()),
        }
    }
}

/// What a driver whose `pwmN_enable` does not mean what the hwmon ABI says
/// gets back instead of the generic reading. `None` for every other driver,
/// and for every other reading on these two.
///
/// * `nzxt-kraken3` reporting `2` → [`HandBack::FullSpeed`]. Writing `2` there
///   uploads a curve buffer that is all zero unless something wrote it
///   ([`crate::hwmon::aio::is_nzxt_kraken3_chip`]). A Kraken reports `0` after
///   probe, and `0` gives back fixed 100 %, so a Kraken reporting `2` is one
///   some other writer put there — an earlier daemon's hardcoded restore among
///   them — and replaying it is exactly the defect this module removes.
/// * `dell_smm` with an unreadable mode → [`HandBack::WriteOnlyMode`]`(2)`
///   (`TS-ab`, DEC-398). Where the driver uses the BIOS's global fan-control
///   commands (its `auto_fan` whitelist), `pwm1_enable` is ONE switch for every
///   fan and is write-only (`0200`), because SMM has no command that reads it.
///   `2` gives the fans to the BIOS, where the machine boots them. Without this
///   rule every hand-back there ends with that header at full speed and the BIOS
///   off for every fan, which outlives the daemon until the next boot. Because
///   the switch is global, giving it back also hands the BIOS any fan a profile
///   still names (`TS-bb`). The driver's per-fan switch reads back,
///   so it reaches this arm only on a failed read — and `2` is BIOS control
///   there too.
fn driver_rule(chip_name: &str, enable: Option<u8>) -> Option<HandBack> {
    match enable {
        Some(2) if crate::hwmon::aio::is_nzxt_kraken3_chip(chip_name) => Some(HandBack::FullSpeed),
        None if chip_name == DELL_SMM_CHIP => Some(HandBack::WriteOnlyMode(DELL_SMM_BIOS_CONTROL)),
        _ => None,
    }
}

/// What one hand-back achieved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandBackOutcome {
    /// The recorded state is back, and reading it back confirmed it — or, for a
    /// [`HandBack::WriteOnlyMode`], the write succeeded, which is all such a
    /// switch can report.
    Restored,
    /// Firmware has the header back in automatic mode, but the starting duty of
    /// its curve could not be confirmed (DEC-516), so the curve may still start
    /// at the daemon's last duty. Not a reason for the full-speed fallback: the
    /// firmware is driving the fan, and its full-speed temperature is untouched.
    CurveStartUnconfirmed,
    /// The recorded state could not be given back — or none was recorded — and
    /// the header runs at full speed instead.
    FullSpeed,
    /// Nothing could be written: the header is still wherever the daemon left it.
    Failed,
}

impl HandBackOutcome {
    /// True when the daemon no longer holds the header: firmware has it back, or
    /// it runs at full speed. Only [`Self::Failed`] leaves it taken.
    pub fn released(self) -> bool {
        !matches!(self, Self::Failed)
    }
}

/// Give one header back: write `action`, read it back, and fall back to full
/// speed when the read-back disagrees.
///
/// Every write is confirmed by reading it back, because a write syscall that
/// succeeds is not a mode that took: a driver can accept a value and store
/// something else. A hand-back that is not confirmed is not assumed.
///
/// The one exception is [`HandBack::WriteOnlyMode`], a switch nothing can read.
/// There the write succeeding is the only confirmation the driver can give —
/// `dell_smm` returns its SMM call's error from the write — and falling back
/// after a write that succeeded would take back the very mode it just gave:
/// the fallback's `1` is manual mode on that switch.
pub fn hand_back(
    writer: &mut dyn SysfsWriter,
    enable_path: &str,
    pwm_path: &str,
    action: HandBack,
) -> HandBackOutcome {
    let restored = match action {
        HandBack::Mode(mode) => {
            writer.write_file(enable_path, &mode.to_string()).is_ok()
                && read_u8(writer, enable_path) == Some(mode)
        }
        HandBack::Automatic { curve_start } => {
            let automatic = writer
                .write_file(enable_path, &IT87_AUTOMATIC.to_string())
                .is_ok()
                && read_u8(writer, enable_path) == Some(IT87_AUTOMATIC);
            // [SAFETY] Only once automatic mode is confirmed: in manual mode this
            // register is the live duty, so writing it there would move the fan —
            // and undo the full-speed fallback below.
            if automatic && !restore_curve_start(writer, pwm_path, curve_start) {
                return HandBackOutcome::CurveStartUnconfirmed;
            }
            automatic
        }
        HandBack::WriteOnlyMode(mode) => writer.write_file(enable_path, &mode.to_string()).is_ok(),
        HandBack::Manual(raw) => {
            writer.write_file(enable_path, "1").is_ok()
                && writer.write_file(pwm_path, &raw.to_string()).is_ok()
                && manual_confirmed(writer, enable_path, pwm_path, raw)
        }
        HandBack::FullSpeed => false,
    };
    if restored {
        return HandBackOutcome::Restored;
    }
    full_speed(writer, enable_path, pwm_path)
}

/// Write the firmware curve's starting duty back and read it back (DEC-516).
///
/// Always written, never skipped because it already reads right: `it87` serves
/// this attribute from a cache up to 1.5 s old, so it can still show the original
/// while the register holds the daemon's duty.
fn restore_curve_start(writer: &mut dyn SysfsWriter, pwm_path: &str, raw: u8) -> bool {
    let path = curve_start_path(pwm_path);
    writer.write_file(&path, &raw.to_string()).is_ok() && read_u8(writer, &path) == Some(raw)
}

/// `fancontrol`'s `pwmdisable`: `pwmN_enable=0` (no control, full speed); where
/// the driver refuses that, manual mode at 255.
fn full_speed(writer: &mut dyn SysfsWriter, enable_path: &str, pwm_path: &str) -> HandBackOutcome {
    if writer.write_file(enable_path, "0").is_ok() && read_u8(writer, enable_path) == Some(0) {
        return HandBackOutcome::FullSpeed;
    }
    if writer.write_file(enable_path, "1").is_ok()
        && writer.write_file(pwm_path, "255").is_ok()
        && read_u8(writer, pwm_path).is_some_and(|raw| raw >= FULL_SPEED_MIN_RAW)
    {
        return HandBackOutcome::FullSpeed;
    }
    HandBackOutcome::Failed
}

/// Is the header in manual mode at `raw`? Mode `1` is the plain answer; mode `0`
/// at full scale is the same state on drivers that report it that way
/// (`pwm::is_full_speed_alias`, DEC-326).
fn manual_confirmed(writer: &dyn SysfsWriter, enable_path: &str, pwm_path: &str, raw: u8) -> bool {
    match read_u8(writer, enable_path) {
        Some(1) => true,
        mode @ Some(0) => crate::pwm::is_full_speed_alias(
            crate::pwm::raw_to_percent(raw),
            read_u8(writer, pwm_path).map(crate::pwm::raw_to_percent),
            mode,
        ),
        _ => false,
    }
}

/// Read a sysfs attribute as a `u8`. Shared with the take in
/// `HwmonPwmController::set_pwm`, so the value an original is recorded from and
/// the value a hand-back is confirmed against are parsed the same way.
pub(crate) fn read_u8(writer: &dyn SysfsWriter, path: &str) -> Option<u8> {
    writer
        .read_file(path)
        .ok()
        .and_then(|s| s.trim().parse::<u8>().ok())
}

/// One header the daemon holds right now, and what giving it back writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TakenHeader {
    pub id: String,
    pub enable_path: String,
    pub pwm_path: String,
    pub action: HandBack,
    /// The device the header is on, where that is known.
    pub device: Option<Arc<HwmonDevice>>,
}

impl TakenHeader {
    /// [`hand_back`] this header, unless its device is gone: then nothing is
    /// written, because what is at those paths now is not it (`HID-a`).
    pub fn give_back(&self, writer: &mut dyn SysfsWriter) -> HandBackOutcome {
        if self.device.as_ref().is_some_and(|d| !d.is_present()) {
            return HandBackOutcome::Failed;
        }
        hand_back(writer, &self.enable_path, &self.pwm_path, self.action)
    }
}

#[derive(Debug)]
struct Entry {
    enable_path: String,
    pwm_path: String,
    device: Option<Arc<HwmonDevice>>,
    /// A slow chip's header (`pwm_control::is_slow_write_chip`, DEC-511): the
    /// shutdown hand-back, which has a deadline, gives it back last.
    slow_write: bool,
    /// What the header was doing before the daemon first took it.
    ///
    /// Set on the first take and **never overwritten**. A firmware reclaim, a
    /// resume, a lease hand-over and a re-take after a hand-back all switch the
    /// header to manual again, but each of those starts from state the daemon
    /// itself left or firmware re-asserted, so none of them is a better original
    /// than the one read before the daemon touched the header at all.
    original: Option<HandBack>,
    /// The daemon has the header in manual mode now.
    taken: bool,
    /// A failed hand-back has been reported since the last success, so a header
    /// that cannot be written is logged once rather than at 1 Hz.
    failure_logged: bool,
}

#[derive(Debug, Default)]
struct LedgerState {
    entries: HashMap<String, Entry>,
    record_path: Option<PathBuf>,
    record_error_logged: bool,
    /// What the record last said.
    record: String,
}

/// Which hwmon headers the daemon has taken, and what each one gets back.
///
/// [SAFETY] DEC-382. Held behind its own lock rather than inside
/// `HwmonPwmController`'s, deliberately: the shutdown restore and the panic hook
/// both have to read it while a wedged sysfs write may be holding the controller
/// mutex for good. Nothing under this lock touches hardware — the reads that
/// decide an original happen before it is taken — so it cannot be held by a
/// wedged chip.
#[derive(Debug)]
pub struct HandBackLedger {
    state: Mutex<LedgerState>,
    /// [SAFETY] `PTR-s` (DEC-420). Set by the shutdown hand-back before it
    /// writes anything, and never cleared: from then on `set_pwm` writes nothing
    /// to a header this ledger tracks. An atomic beside the lock, not a field
    /// under it or under the controller's, because the write it has to stop is
    /// one that wedged in the kernel while holding the controller mutex and
    /// returns after the hand-back — only a lock-free read reaches it.
    shutdown_hand_back: AtomicBool,
    /// The last write of the on-disk record failed, so it may not name every
    /// header held now (`DC-cs`). Mirrors `LedgerState::record_error_logged`,
    /// outside the lock so [`Self::retry_record_if_failed`] — called on every
    /// `set_pwm` — costs one atomic load while the record is healthy.
    record_stale: AtomicBool,
}

impl HandBackLedger {
    /// One entry per header that exposes `pwmN_enable` — the only headers the
    /// daemon ever switches out of firmware control. A header with no enable file
    /// has no mode to take or give back, and `set_pwm` never writes one.
    pub fn new(headers: &[PwmHeaderDescriptor]) -> Self {
        let entries = headers
            .iter()
            .filter(|h| h.supports_enable)
            .filter_map(|h| {
                let enable_path = h.enable_path.clone()?;
                Some((
                    h.id.clone(),
                    Entry {
                        enable_path,
                        pwm_path: h.pwm_path.clone(),
                        device: h.device.clone(),
                        slow_write: crate::hwmon::pwm_control::is_slow_write_chip(&h.chip_name),
                        original: None,
                        taken: false,
                        failure_logged: false,
                    },
                ))
            })
            .collect();
        Self {
            state: Mutex::new(LedgerState {
                entries,
                ..LedgerState::default()
            }),
            shutdown_hand_back: AtomicBool::new(false),
            record_stale: AtomicBool::new(false),
        }
    }

    /// Mark the shutdown hand-back as begun (`PTR-s`, DEC-420). Call before its
    /// first write; there is no way back.
    pub fn begin_shutdown_hand_back(&self) {
        self.shutdown_hand_back.store(true, Ordering::SeqCst);
    }

    /// True once the shutdown hand-back has begun: the headers this ledger
    /// tracks belong to it, and no other write may reach them.
    pub fn shutdown_hand_back_begun(&self) -> bool {
        self.shutdown_hand_back.load(Ordering::SeqCst)
    }

    /// Keep the on-disk record at `path` from now on, writing it once
    /// immediately so it always describes this process.
    pub fn set_record_path(&self, path: PathBuf) {
        let mut state = self.state.lock();
        state.record_path = Some(path);
        self.persist(&mut state);
    }

    /// Write the record again if its last write failed (`DC-cs`).
    ///
    /// The record is otherwise rewritten only when an entry changes, and a
    /// running profile changes none: `note_take` runs on a take, not on every
    /// write. So without this, one refused write left a held header off the
    /// record — and stranded in manual mode after a crash — for as long as the
    /// profile ran unchanged. `HwmonPwmController::set_pwm` calls it on every
    /// write; while the record is healthy it is a single atomic load.
    pub fn retry_record_if_failed(&self) {
        if !self.record_stale.load(Ordering::Relaxed) {
            return;
        }
        let mut state = self.state.lock();
        if state.record_error_logged {
            self.persist(&mut state);
        }
    }

    /// Write the record again if it should say something else now: a header is
    /// left off while another device is at its path. Called by the header watch
    /// while a device is away, and by the stop.
    pub fn refresh_record(&self) {
        let mut state = self.state.lock();
        if state.record_path.is_some() && render_record(&state.entries) != state.record {
            self.persist(&mut state);
        }
    }

    /// Rewrite the record from `state`, keeping [`Self::record_stale`] in step.
    fn persist(&self, state: &mut LedgerState) {
        write_record(state);
        self.record_stale
            .store(state.record_error_logged, Ordering::Relaxed);
    }

    /// True when `id` is tracked and has no recorded original yet: the next take
    /// is the first, and the caller must read the header before switching it.
    pub fn needs_original(&self, id: &str) -> bool {
        self.state
            .lock()
            .entries
            .get(id)
            .is_some_and(|e| e.original.is_none())
    }

    /// Record that the daemon is about to take `id`.
    ///
    /// [SAFETY] Call **before** writing `pwm_enable=1`. The record is write-ahead
    /// for the same reason a journal is: if the process dies between the two, a
    /// record naming a header that never reached manual mode replays as a no-op,
    /// while a header in manual mode that no record names is stranded there.
    /// `original` is stored only when none is recorded yet.
    pub fn note_take(&self, id: &str, original: Option<HandBack>) {
        let mut state = self.state.lock();
        let changed = match state.entries.get_mut(id) {
            None => false,
            Some(entry) => {
                let mut changed = false;
                if entry.original.is_none() && original.is_some() {
                    entry.original = original;
                    changed = true;
                }
                if !entry.taken {
                    entry.taken = true;
                    changed = true;
                }
                changed
            }
        };
        if changed {
            self.persist(&mut state);
        }
    }

    /// Follow `headers` to the folder their device has now (`HID-a`). `false`,
    /// and nothing changed, once the shutdown hand-back has begun: it may already
    /// have read the old paths, and it must be the last writer of a header.
    ///
    /// [SAFETY] Call **before** the new paths can be written, so the record
    /// names them first ([`Self::note_take`]). What each header gets back stays
    /// what was read before the daemon FIRST took it: `it87` and `nct6775` leave
    /// a chip in manual mode when they are unloaded, so what a returned header
    /// reports can be the daemon's own doing. A header held when its device went
    /// is still held, and is given back like any other.
    pub fn rebind(&self, headers: &[PwmHeaderDescriptor]) -> bool {
        let mut state = self.state.lock();
        // Under the lock the hand-back reads the paths under: either it sees the
        // new ones, or this sees that it has begun.
        if self.shutdown_hand_back_begun() {
            return false;
        }
        for h in headers {
            let Some(enable_path) = &h.enable_path else {
                continue;
            };
            if let Some(entry) = state.entries.get_mut(&h.id) {
                entry.enable_path = enable_path.clone();
                entry.pwm_path = h.pwm_path.clone();
                entry.device = h.device.clone();
                entry.failure_logged = false;
            }
        }
        self.persist(&mut state);
        true
    }

    /// True when the daemon holds `id` in manual mode now.
    pub fn is_taken(&self, id: &str) -> bool {
        self.state.lock().entries.get(id).is_some_and(|e| e.taken)
    }

    /// Every header the daemon holds now, sorted.
    pub fn taken_ids(&self) -> Vec<String> {
        let state = self.state.lock();
        let mut ids: Vec<String> = state
            .entries
            .iter()
            .filter(|(_, e)| e.taken)
            .map(|(id, _)| id.clone())
            .collect();
        ids.sort();
        ids
    }

    /// `id` and what giving it back writes, if the daemon holds it.
    pub fn taken_header(&self, id: &str) -> Option<TakenHeader> {
        let state = self.state.lock();
        state
            .entries
            .get(id)
            .filter(|e| e.taken)
            .map(|e| taken(id, e))
    }

    /// Every header the daemon holds, waiting at most `timeout` for the lock —
    /// by id, a slow chip's headers last (DEC-511): the shutdown restore has a
    /// deadline, and one it does not reach waits for `ExecStopPost`.
    ///
    /// For the shutdown restore and the panic hook, which must not wait on a lock
    /// without a bound. `None` means the lock could not be taken in time — which
    /// nothing in this module should cause, because nothing under it does I/O
    /// beyond a tmpfs write; `ExecStopPost` replays the record either way.
    pub fn try_taken(&self, timeout: Duration) -> Option<Vec<TakenHeader>> {
        let state = self.state.try_lock_for(timeout)?;
        let mut out: Vec<(bool, TakenHeader)> = state
            .entries
            .iter()
            .filter(|(_, e)| e.taken)
            .map(|(id, e)| (e.slow_write, taken(id, e)))
            .collect();
        out.sort_by(|(a_slow, a), (b_slow, b)| (a_slow, &a.id).cmp(&(b_slow, &b.id)));
        Some(out.into_iter().map(|(_, h)| h).collect())
    }

    /// Record that `id` was given back: firmware has it, or it runs at full speed.
    pub fn note_handed_back(&self, id: &str) {
        let mut state = self.state.lock();
        let changed = match state.entries.get_mut(id) {
            Some(entry) if entry.taken => {
                entry.taken = false;
                entry.failure_logged = false;
                true
            }
            _ => false,
        };
        if changed {
            self.persist(&mut state);
        }
    }

    /// Record a hand-back that wrote nothing. Returns `true` the first time since
    /// the header was last given back successfully, so the caller logs once.
    pub fn note_hand_back_failed(&self, id: &str) -> bool {
        let mut state = self.state.lock();
        match state.entries.get_mut(id) {
            Some(entry) if !entry.failure_logged => {
                entry.failure_logged = true;
                true
            }
            _ => false,
        }
    }
}

fn taken(id: &str, e: &Entry) -> TakenHeader {
    TakenHeader {
        id: id.to_string(),
        enable_path: e.enable_path.clone(),
        pwm_path: e.pwm_path.clone(),
        device: e.device.clone(),
        // A take with no original is one whose read failed before the switch —
        // unrecorded, so it gets the fallback, never a guess.
        action: e.original.unwrap_or(HandBack::FullSpeed),
    }
}

fn write_record(state: &mut LedgerState) {
    let Some(path) = state.record_path.clone() else {
        return;
    };
    state.record = render_record(&state.entries);
    match write_replacing(&path, &state.record) {
        Ok(()) => {
            if state.record_error_logged {
                log::info!(
                    "hwmon hand-back record {} is being written again",
                    path.display()
                );
            }
            state.record_error_logged = false;
        }
        Err(e) => {
            if !state.record_error_logged {
                log::warn!(
                    "could not write the hwmon hand-back record {}: {e} — if the daemon \
                     crashes now, ExecStopPost cannot give back the headers it holds",
                    path.display()
                );
            }
            state.record_error_logged = true;
        }
    }
}

fn render_record(entries: &HashMap<String, Entry>) -> String {
    let mut held: Vec<&Entry> = entries.values().filter(|e| e.taken).collect();
    // `ExecStopPost` replays the lines in order, so a slow chip's go last
    // (DEC-511), as in `HandBackLedger::try_taken`.
    held.sort_by(|a, b| (a.slow_write, &a.enable_path).cmp(&(b.slow_write, &b.enable_path)));
    let mut out = String::from(RECORD_HEADER);
    out.push('\n');
    for e in held {
        // [SAFETY] `HID-a`: the script has only the path to go by, so a path that
        // leads to another device now is not on the record.
        if e.device.as_ref().is_some_and(|d| d.is_replaced()) {
            continue;
        }
        // A separator inside a field could not be parsed back. sysfs paths never
        // contain one; a line that did would be skipped, never replayed wrong.
        if [&e.enable_path, &e.pwm_path]
            .iter()
            .any(|p| p.contains(['\t', '\n']))
        {
            continue;
        }
        let (kind, value) = e.original.unwrap_or(HandBack::FullSpeed).record_columns();
        out.push_str(&format!(
            "{}\t{}\t{kind}\t{value}\n",
            e.enable_path, e.pwm_path
        ));
        if let Some(HandBack::Automatic { curve_start }) = e.original {
            out.push_str(&format!(
                "{}\t{}\tcurve-start\t{curve_start}\n",
                curve_start_path(&e.pwm_path),
                e.pwm_path
            ));
        }
    }
    out
}

/// Replace `path` in one step, so `ExecStopPost` can never read half a record.
/// No `fsync`: the record lives on tmpfs and only has to outlive this process.
pub(crate) fn write_replacing(path: &Path, body: &str) -> std::io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::HwmonError;

    /// An in-memory sysfs that can refuse a write (`EINVAL`) or store something
    /// other than what was written — the two ways a driver says "not that" — or
    /// refuse every read of a file, as sysfs does for a `0200` attribute.
    #[derive(Default)]
    struct FakeSysfs {
        files: HashMap<String, String>,
        refused: Vec<(String, String)>,
        remapped: Vec<(String, String, String)>,
        write_only: Vec<String>,
        log: Vec<(String, String)>,
    }

    impl FakeSysfs {
        fn with(mut self, path: &str, value: &str) -> Self {
            self.files.insert(path.into(), value.into());
            self
        }
        fn refusing(mut self, path: &str, value: &str) -> Self {
            self.refused.push((path.into(), value.into()));
            self
        }
        fn storing_instead(mut self, path: &str, written: &str, stored: &str) -> Self {
            self.remapped
                .push((path.into(), written.into(), stored.into()));
            self
        }
        fn write_only(mut self, path: &str) -> Self {
            self.write_only.push(path.into());
            self
        }
        fn get(&self, path: &str) -> Option<&str> {
            self.files.get(path).map(String::as_str)
        }
    }

    impl SysfsWriter for FakeSysfs {
        fn write_file(&mut self, path: &str, value: &str) -> Result<(), HwmonError> {
            self.log.push((path.into(), value.into()));
            if self.refused.iter().any(|(p, v)| p == path && v == value) {
                return Err(HwmonError::WriteError {
                    path: path.into(),
                    message: "Invalid argument (os error 22)".into(),
                });
            }
            let stored = self
                .remapped
                .iter()
                .find(|(p, w, _)| p == path && w == value)
                .map_or(value.to_string(), |(_, _, s)| s.clone());
            self.files.insert(path.into(), stored);
            Ok(())
        }
        fn read_file(&self, path: &str) -> Result<String, HwmonError> {
            if self.write_only.iter().any(|p| p == path) {
                return Err(HwmonError::ReadError {
                    path: path.into(),
                    message: "Permission denied (os error 13)".into(),
                });
            }
            self.files
                .get(path)
                .map(|v| format!("{v}\n"))
                .ok_or_else(|| HwmonError::ReadError {
                    path: path.into(),
                    message: "No such file or directory (os error 2)".into(),
                })
        }
    }

    const EN: &str = "/sys/class/hwmon/hwmon3/pwm2_enable";
    const PWM: &str = "/sys/class/hwmon/hwmon3/pwm2";

    #[test]
    fn the_original_is_whatever_the_header_reported_before_the_take() {
        assert_eq!(
            HandBack::from_reading("it8696", Some(2), Some(90)),
            HandBack::Mode(2)
        );
        // nct6775's Smart Fan IV — the mode a hardcoded `2` used to replace with
        // Thermal Cruise.
        assert_eq!(
            HandBack::from_reading("nct6798", Some(5), Some(90)),
            HandBack::Mode(5)
        );
        // nct6687d's older firmware-control value survives verbatim.
        assert_eq!(
            HandBack::from_reading("nct6687", Some(99), None),
            HandBack::Mode(99)
        );
        assert_eq!(
            HandBack::from_reading("it8696", Some(1), Some(120)),
            HandBack::Manual(120)
        );
        // Manual without a readable duty is not a state we can give back.
        assert_eq!(
            HandBack::from_reading("it8696", Some(1), None),
            HandBack::FullSpeed
        );
        assert_eq!(
            HandBack::from_reading("it8696", None, Some(120)),
            HandBack::FullSpeed
        );
    }

    /// [SAFETY] `TS-a`: a Kraken is never handed `2`. Both arms, so a stuck
    /// predicate fails one of them: `0` (what the driver reports after probe) is
    /// given back verbatim — fixed 100 % — while `2` becomes the fallback.
    #[test]
    fn a_kraken_is_never_given_mode_2_back() {
        for chip in [
            "x53",
            "z53",
            "kraken2023",
            "kraken2023elite",
            "kraken2024elite",
        ] {
            assert_eq!(
                HandBack::from_reading(chip, Some(2), Some(128)),
                HandBack::FullSpeed,
                "{chip}: mode 2 uploads a curve buffer nothing filled"
            );
            assert_eq!(
                HandBack::from_reading(chip, Some(0), Some(128)),
                HandBack::Mode(0),
                "{chip}: the probe-time mode is given back as it was"
            );
        }
        // The same reading on a chip whose `2` really is automatic is kept.
        assert_eq!(
            HandBack::from_reading("it8696", Some(2), Some(128)),
            HandBack::Mode(2)
        );
    }

    /// [SAFETY] `TS-ab`: `dell_smm`'s global switch cannot be read, and `2` there
    /// gives the fans to the BIOS. Both arms, so a stuck predicate fails one of
    /// them: the unreadable switch gets `2`, a switch that reads back (the
    /// driver's per-fan one) is taken as read, and the same unreadable reading
    /// on any other chip still gets the fallback.
    #[test]
    fn dell_smm_gives_an_unreadable_switch_back_to_the_bios() {
        for duty in [Some(128), None] {
            assert_eq!(
                HandBack::from_reading("dell_smm", None, duty),
                HandBack::WriteOnlyMode(2),
                "duty {duty:?}: the switch is what is given back, not the duty"
            );
        }
        assert_eq!(
            HandBack::from_reading("dell_smm", Some(2), None),
            HandBack::Mode(2)
        );
        assert_eq!(
            HandBack::from_reading("dell_smm", Some(1), Some(255)),
            HandBack::Manual(255)
        );
        for chip in ["it8696", "nct6798", "x53"] {
            assert_eq!(
                HandBack::from_reading(chip, None, Some(128)),
                HandBack::FullSpeed,
                "{chip}: an unreadable mode is unrecorded"
            );
        }
    }

    const START: &str = "/sys/class/hwmon/hwmon3/pwm2_auto_start";

    /// An `it87` newer-autopwm header: `pwm2` and `pwm2_auto_start` are one
    /// register. Measured on a stock driver, frankcrawford/it87 #160.
    struct SharedRegister(FakeSysfs);
    impl SysfsWriter for SharedRegister {
        fn write_file(&mut self, path: &str, value: &str) -> Result<(), HwmonError> {
            self.0.write_file(path, value)?;
            if path == PWM || path == START {
                self.0.files.insert(PWM.into(), value.into());
                self.0.files.insert(START.into(), value.into());
            }
            Ok(())
        }
        fn read_file(&self, path: &str) -> Result<String, HwmonError> {
            self.0.read_file(path)
        }
    }

    /// [SAFETY] DEC-516: the firmware curve is given back with the starting duty
    /// it had, not the daemon's last one — and only after automatic mode.
    #[test]
    fn automatic_mode_gets_its_curve_start_back() {
        let original =
            HandBack::from_reading("it8688", Some(2), Some(70)).with_curve_start(Some(70));
        assert_eq!(original, HandBack::Automatic { curve_start: 70 });
        let mut sysfs = SharedRegister(FakeSysfs::default().with(EN, "2").with(START, "70"));
        sysfs.write_file(EN, "1").unwrap();
        sysfs.write_file(PWM, "20").unwrap();
        assert_eq!(
            sysfs.0.get(START),
            Some("20"),
            "precondition: the duty is in the curve"
        );
        sysfs.0.log.clear();
        let outcome = hand_back(&mut sysfs, EN, PWM, original);
        assert_eq!(outcome, HandBackOutcome::Restored);
        assert_eq!(sysfs.0.get(START), Some("70"));
        assert_eq!(
            sysfs.0.log,
            [
                (EN.to_string(), "2".to_string()),
                (START.to_string(), "70".to_string())
            ]
        );
    }

    /// [SAFETY] DEC-516: when automatic mode does not take, the fallback owns the
    /// header — writing the curve start then would replace its 255.
    #[test]
    fn the_curve_start_is_never_written_over_the_full_speed_fallback() {
        let mut sysfs = SharedRegister(
            FakeSysfs::default()
                .with(EN, "1")
                .refusing(EN, "2")
                .refusing(EN, "0"),
        );
        let outcome = hand_back(&mut sysfs, EN, PWM, HandBack::Automatic { curve_start: 70 });
        assert_eq!(outcome, HandBackOutcome::FullSpeed);
        assert_eq!(sysfs.0.get(PWM), Some("255"));
        assert!(sysfs.0.log.iter().all(|(p, _)| p != START));
    }

    /// DEC-516: a refused curve start is reported, and leaves firmware in charge.
    #[test]
    fn a_refused_curve_start_is_reported_and_keeps_automatic_mode() {
        let mut sysfs = FakeSysfs::default()
            .with(EN, "1")
            .with(START, "20")
            .refusing(START, "70");
        let outcome = hand_back(&mut sysfs, EN, PWM, HandBack::Automatic { curve_start: 70 });
        assert_eq!(outcome, HandBackOutcome::CurveStartUnconfirmed);
        assert!(outcome.released());
        assert_eq!(sysfs.get(EN), Some("2"));
    }

    /// DEC-516: only a header found in automatic mode carries a curve start.
    #[test]
    fn no_other_original_takes_a_curve_start() {
        for original in [
            HandBack::Mode(0),
            HandBack::Mode(5),
            HandBack::WriteOnlyMode(2),
            HandBack::Manual(90),
            HandBack::FullSpeed,
        ] {
            assert_eq!(original.with_curve_start(Some(70)), original);
        }
        assert_eq!(HandBack::Mode(2).with_curve_start(None), HandBack::Mode(2));
    }

    /// DEC-516: the record carries the curve start on its own line, right after
    /// the header's mode, for the replay that follows a crash.
    #[test]
    fn a_curve_start_is_recorded_on_its_own_line() {
        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join(RECORD_FILE_NAME);
        let ledger = HandBackLedger::new(&[header("pwm2", Some(EN))]);
        ledger.set_record_path(record.clone());
        ledger.note_take("pwm2", Some(HandBack::Automatic { curve_start: 70 }));
        let body = std::fs::read_to_string(&record).unwrap();
        let lines: Vec<&str> = body.lines().filter(|l| !l.starts_with('#')).collect();
        assert_eq!(
            lines,
            [
                format!("{EN}\t{PWM}\tmode\t2"),
                format!("{START}\t{PWM}\tcurve-start\t70"),
            ]
        );
    }

    /// [SAFETY] `TS-ab`: a switch nothing can read is confirmed by the write
    /// alone, and nothing else is written. Through the read-back path the same
    /// hand-back finds nothing to read, falls back, and writes `1` — manual mode
    /// on `dell_smm`'s switch, taking back the `2` it had just given.
    #[test]
    fn a_write_only_switch_is_confirmed_by_the_write_alone() {
        let mut sysfs = FakeSysfs::default()
            .with(EN, "1")
            .with(PWM, "80")
            .write_only(EN);
        let outcome = hand_back(&mut sysfs, EN, PWM, HandBack::WriteOnlyMode(2));
        assert_eq!(outcome, HandBackOutcome::Restored);
        assert_eq!(
            sysfs.log,
            vec![(EN.to_string(), "2".to_string())],
            "exactly one write: the BIOS gets the fans back and nothing takes them away"
        );
        assert_eq!(sysfs.get(PWM), Some("80"), "no fallback touched the duty");
    }

    /// A write-only switch that refuses the write is not given back: `fancontrol`'s
    /// fallback runs, and on `dell_smm` — which refuses `0` too — ends at manual 255.
    #[test]
    fn a_refused_write_only_switch_falls_back_to_full_speed() {
        let mut sysfs = FakeSysfs::default()
            .with(EN, "1")
            .with(PWM, "80")
            .write_only(EN)
            .refusing(EN, "2")
            .refusing(EN, "0");
        let outcome = hand_back(&mut sysfs, EN, PWM, HandBack::WriteOnlyMode(2));
        assert_eq!(outcome, HandBackOutcome::FullSpeed);
        let written: Vec<(&str, &str)> = sysfs
            .log
            .iter()
            .map(|(p, v)| (p.as_str(), v.as_str()))
            .collect();
        assert_eq!(written, vec![(EN, "2"), (EN, "0"), (EN, "1"), (PWM, "255")]);
    }

    #[test]
    fn a_recorded_mode_is_written_back_and_confirmed() {
        let mut sysfs = FakeSysfs::default().with(EN, "1").with(PWM, "255");
        let outcome = hand_back(&mut sysfs, EN, PWM, HandBack::Mode(5));
        assert_eq!(outcome, HandBackOutcome::Restored);
        assert_eq!(sysfs.get(EN), Some("5"));
    }

    /// A mode the driver stores as something else is not a mode that took: the
    /// header falls back to full speed rather than being reported restored.
    #[test]
    fn a_mode_that_does_not_read_back_falls_back_to_full_speed() {
        let mut sysfs = FakeSysfs::default()
            .with(EN, "1")
            .with(PWM, "80")
            .storing_instead(EN, "5", "2");
        let outcome = hand_back(&mut sysfs, EN, PWM, HandBack::Mode(5));
        assert_eq!(outcome, HandBackOutcome::FullSpeed);
        assert_eq!(sysfs.get(EN), Some("0"));
    }

    /// `fancontrol`'s second step: a driver that refuses `0` (as `nct6687d`
    /// does) gets manual mode at 255, and that counts as full speed.
    #[test]
    fn a_driver_that_refuses_0_gets_manual_at_255() {
        let mut sysfs = FakeSysfs::default()
            .with(EN, "1")
            .with(PWM, "80")
            .refusing(EN, "0");
        let outcome = hand_back(&mut sysfs, EN, PWM, HandBack::FullSpeed);
        assert_eq!(outcome, HandBackOutcome::FullSpeed);
        assert_eq!(sysfs.get(EN), Some("1"));
        assert_eq!(sysfs.get(PWM), Some("255"));
    }

    #[test]
    fn a_header_that_accepts_nothing_is_reported_failed() {
        let mut sysfs = FakeSysfs::default()
            .with(EN, "1")
            .with(PWM, "80")
            .refusing(EN, "5")
            .refusing(EN, "0")
            .refusing(EN, "1");
        let outcome = hand_back(&mut sysfs, EN, PWM, HandBack::Mode(5));
        assert_eq!(outcome, HandBackOutcome::Failed);
        assert!(!outcome.released());
        assert_eq!(sysfs.get(PWM), Some("80"), "nothing may be half-written");
    }

    #[test]
    fn a_manual_original_gets_its_duty_back() {
        let mut sysfs = FakeSysfs::default().with(EN, "1").with(PWM, "255");
        let outcome = hand_back(&mut sysfs, EN, PWM, HandBack::Manual(120));
        assert_eq!(outcome, HandBackOutcome::Restored);
        assert_eq!(sysfs.get(EN), Some("1"));
        assert_eq!(sysfs.get(PWM), Some("120"));
    }

    /// DEC-326's alias: a driver that reports mode 0 at full scale is in the
    /// manual state we asked for, not refusing it.
    #[test]
    fn a_manual_original_at_full_scale_accepts_the_mode_0_alias() {
        let mut sysfs = FakeSysfs::default()
            .with(EN, "2")
            .with(PWM, "40")
            .storing_instead(EN, "1", "0");
        let outcome = hand_back(&mut sysfs, EN, PWM, HandBack::Manual(255));
        assert_eq!(outcome, HandBackOutcome::Restored);
    }

    fn header(id: &str, enable: Option<&str>) -> PwmHeaderDescriptor {
        PwmHeaderDescriptor {
            id: id.into(),
            chip_name: "it8696".into(),
            supports_enable: enable.is_some(),
            enable_path: enable.map(Into::into),
            pwm_path: format!("/sys/class/hwmon/hwmon3/{id}"),
            is_writable: true,
            ..Default::default()
        }
    }

    #[test]
    fn the_first_original_is_kept_across_every_later_take() {
        let ledger = HandBackLedger::new(&[header("pwm2", Some(EN))]);
        assert!(ledger.needs_original("pwm2"));
        ledger.note_take("pwm2", Some(HandBack::Mode(5)));
        assert!(!ledger.needs_original("pwm2"));
        ledger.note_handed_back("pwm2");
        // A re-take after a firmware reclaim or a hand-back reads a state the
        // daemon or the firmware left; it must not replace the original.
        ledger.note_take("pwm2", Some(HandBack::Mode(2)));
        assert_eq!(
            ledger.taken_header("pwm2").map(|t| t.action),
            Some(HandBack::Mode(5))
        );
    }

    /// DEC-511: `ExecStopPost` replays the record line by line, so a slow
    /// chip's line comes last, though its path sorts first (`hwmon10` < `hwmon3`).
    #[test]
    fn the_record_replays_a_slow_chip_last() {
        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join(RECORD_FILE_NAME);
        let ryujin_en = "/sys/class/hwmon/hwmon10/pwm1_enable";
        let mut ryujin = header("ryujin", Some(ryujin_en));
        ryujin.chip_name = "rog_ryujin".into();
        let ledger = HandBackLedger::new(&[ryujin, header("pwm2", Some(EN))]);
        ledger.set_record_path(record.clone());
        assert!(ryujin_en < EN, "precondition: by path the cooler is first");
        ledger.note_take("ryujin", Some(HandBack::Mode(2)));
        ledger.note_take("pwm2", Some(HandBack::Mode(5)));
        let body = std::fs::read_to_string(&record).unwrap();
        let firsts: Vec<&str> = body
            .lines()
            .filter(|l| !l.starts_with('#'))
            .map(|l| l.split('\t').next().unwrap())
            .collect();
        assert_eq!(firsts, [EN, ryujin_en]);
    }

    /// DEC-511: the shutdown hand-back has a deadline, so a slow chip's header
    /// — a Ryujin III's pump source change takes a second or more — is given
    /// back after every other, though its id sorts first.
    #[test]
    fn the_shutdown_hand_back_reaches_a_slow_chip_last() {
        let mut ryujin = header("hwmon:rog_ryujin:dev:pwm1:Pump speed", Some(EN));
        ryujin.chip_name = "rog_ryujin".into();
        let mut sio = header("hwmon:w83627ehf:dev:pwm1:pwm1", Some(EN));
        sio.chip_name = "w83627ehf".into();
        let ledger = HandBackLedger::new(&[ryujin.clone(), sio.clone()]);
        assert!(
            ryujin.id < sio.id,
            "precondition: by id the cooler is first"
        );
        ledger.note_take(&ryujin.id, Some(HandBack::Mode(2)));
        ledger.note_take(&sio.id, Some(HandBack::Mode(5)));
        let order: Vec<String> = ledger
            .try_taken(Duration::from_millis(100))
            .unwrap()
            .into_iter()
            .map(|t| t.id)
            .collect();
        assert_eq!(order, [sio.id, ryujin.id]);
    }

    #[test]
    fn a_header_without_an_enable_file_is_never_tracked() {
        let ledger = HandBackLedger::new(&[header("pwm1", None)]);
        assert!(!ledger.needs_original("pwm1"));
        ledger.note_take("pwm1", Some(HandBack::Mode(2)));
        assert!(!ledger.is_taken("pwm1"));
        assert!(ledger.taken_ids().is_empty());
    }

    #[test]
    fn a_take_whose_read_failed_gets_the_fallback() {
        let ledger = HandBackLedger::new(&[header("pwm2", Some(EN))]);
        ledger.note_take("pwm2", None);
        assert_eq!(
            ledger.taken_header("pwm2").map(|t| t.action),
            Some(HandBack::FullSpeed)
        );
    }

    #[test]
    fn a_failed_hand_back_is_reported_once_until_one_succeeds() {
        let ledger = HandBackLedger::new(&[header("pwm2", Some(EN))]);
        ledger.note_take("pwm2", Some(HandBack::Mode(5)));
        assert!(ledger.note_hand_back_failed("pwm2"));
        assert!(!ledger.note_hand_back_failed("pwm2"));
        ledger.note_handed_back("pwm2");
        ledger.note_take("pwm2", None);
        assert!(ledger.note_hand_back_failed("pwm2"));
    }

    /// [SAFETY] DEC-502: one owner of the records at a time. A second claim on the
    /// same directory — a second root daemon with its own state dir and socket —
    /// is refused as another instance, and a released claim can be taken again,
    /// which is what lets `ExecStopPost` replay after the stop.
    #[test]
    fn the_records_have_one_owner_until_it_lets_go() {
        use crate::single_instance::AcquireError;
        let dir = tempfile::tempdir().unwrap();
        let first = claim_records(dir.path()).expect("the first claim is free");
        assert!(
            matches!(
                claim_records(dir.path()),
                Err(AcquireError::AlreadyRunning { .. })
            ),
            "a second owner must be refused"
        );
        first.release();
        claim_records(dir.path()).expect("released, so free again");
        assert!(dir.path().join(RECORD_LOCK_FILE_NAME).is_file());
    }

    /// The record is the only thing `ExecStopPost` has after a crash, so it is
    /// asserted as the file it is — read back from disk, line by line — rather
    /// than through the renderer that produced it.
    #[test]
    fn the_record_names_exactly_the_headers_held_now() {
        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join(RECORD_FILE_NAME);
        let en1 = "/sys/class/hwmon/hwmon3/pwm1_enable";
        let ledger = HandBackLedger::new(&[header("pwm1", Some(en1)), header("pwm2", Some(EN))]);
        ledger.set_record_path(record.clone());

        let body = |p: &Path| std::fs::read_to_string(p).unwrap();
        let lines = |p: &Path| -> Vec<String> {
            body(p)
                .lines()
                .filter(|l| !l.starts_with('#'))
                .map(String::from)
                .collect()
        };
        assert!(body(&record).starts_with("# ventulus hwmon hand-back record v1"));
        assert!(
            lines(&record).is_empty(),
            "nothing is held before the first take"
        );

        ledger.note_take("pwm2", Some(HandBack::Mode(5)));
        ledger.note_take("pwm1", Some(HandBack::Manual(77)));
        assert_eq!(
            lines(&record),
            vec![
                format!("{en1}\t/sys/class/hwmon/hwmon3/pwm1\tmanual\t77"),
                format!("{EN}\t/sys/class/hwmon/hwmon3/pwm2\tmode\t5"),
            ]
        );

        ledger.note_handed_back("pwm1");
        assert_eq!(
            lines(&record),
            vec![format!("{EN}\t/sys/class/hwmon/hwmon3/pwm2\tmode\t5")]
        );
        assert!(
            !dir.path().join(format!("{RECORD_FILE_NAME}.tmp")).exists(),
            "the record is replaced in one step, never left half-written"
        );
    }

    #[test]
    fn an_unrecorded_take_is_written_as_the_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join(RECORD_FILE_NAME);
        let ledger = HandBackLedger::new(&[header("pwm2", Some(EN))]);
        ledger.set_record_path(record.clone());
        ledger.note_take("pwm2", None);
        let body = std::fs::read_to_string(&record).unwrap();
        assert!(
            body.lines()
                .any(|l| l == format!("{EN}\t/sys/class/hwmon/hwmon3/pwm2\tfull\t-")),
            "got {body:?}"
        );
    }

    /// `TS-ab`: the record must carry the write-only kind, not `mode`. The
    /// ExecStopPost script confirms a `mode` line by reading it back, which on
    /// `dell_smm` fails, so a crash would end at full speed after all.
    #[test]
    fn a_write_only_take_is_recorded_as_write_only() {
        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join(RECORD_FILE_NAME);
        let ledger = HandBackLedger::new(&[header("pwm2", Some(EN))]);
        ledger.set_record_path(record.clone());
        ledger.note_take("pwm2", Some(HandBack::WriteOnlyMode(2)));
        let body = std::fs::read_to_string(&record).unwrap();
        assert!(
            body.lines()
                .any(|l| l == format!("{EN}\t/sys/class/hwmon/hwmon3/pwm2\twrite-only\t2")),
            "got {body:?}"
        );
    }

    /// `DC-cs`: a record whose write failed is written by the next retry once
    /// it can be — with nothing in the ledger having changed in between — and a
    /// healthy record is not rewritten by one.
    #[test]
    fn a_failed_record_write_is_retried_until_it_lands() {
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path().join("run");
        let record = run.join(RECORD_FILE_NAME);
        let ledger = HandBackLedger::new(&[header("pwm2", Some(EN))]);
        ledger.set_record_path(record.clone()); // `run/` does not exist yet: fails
        ledger.note_take("pwm2", Some(HandBack::Mode(5)));
        assert!(!record.exists(), "precondition: the take's write failed");

        std::fs::create_dir(&run).unwrap();
        ledger.retry_record_if_failed();
        let body = std::fs::read_to_string(&record).unwrap();
        assert!(
            body.lines()
                .any(|l| l == format!("{EN}\t/sys/class/hwmon/hwmon3/pwm2\tmode\t5")),
            "the retry wrote the held header; got {body:?}"
        );

        std::fs::remove_file(&record).unwrap();
        ledger.retry_record_if_failed();
        assert!(
            !record.exists(),
            "a record that last wrote fine is not rewritten on every write"
        );
    }

    #[test]
    fn try_taken_gives_up_on_a_held_lock_instead_of_waiting() {
        let ledger = std::sync::Arc::new(HandBackLedger::new(&[header("pwm2", Some(EN))]));
        ledger.note_take("pwm2", Some(HandBack::Mode(5)));
        let held = ledger.state.lock();
        let other = std::sync::Arc::clone(&ledger);
        let got = std::thread::spawn(move || other.try_taken(Duration::from_millis(50)))
            .join()
            .unwrap();
        drop(held);
        assert!(got.is_none());
        assert_eq!(
            ledger.try_taken(Duration::from_millis(50)).map(|t| t.len()),
            Some(1)
        );
    }
}
