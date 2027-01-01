//! Hardware polling loops for hwmon sensors and OpenFanController fans.
//!
//! Each subsystem gets its own async loop that runs on a configurable interval,
//! reads hardware, and pushes results into the shared `StateCache`.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::watch;

/// Read CLOCK_BOOTTIME (monotonic clock that includes suspend time).
/// Returns Duration::ZERO on failure.
fn boottime_now() -> Duration {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime is signal-safe per POSIX. `ts` is a valid
    // mutable reference to a stack-local timespec — the call writes only
    // to this struct and touches no other memory. CLOCK_BOOTTIME is
    // supported on all Linux kernels >= 2.6.39 (our minimum target).
    if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut ts) } != 0 {
        return Duration::ZERO;
    }
    Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
}

use crate::health::cache::StateCache;
use crate::health::sensor_failure::{SensorFailureTracker, TrackerEvent};
use crate::health::state::{
    AioPumpState, AmdGpuFanState, CachedSensorReading, DeviceLabel, HwmonFanState, MonitorFanState,
    OpenFanState,
};
use crate::hwmon::gpu_detect::AmdGpuInfo;
use crate::hwmon::gpu_inventory::GpuInventory;
use crate::hwmon::intel_gpu_detect::IntelGpuInfo;
use crate::hwmon::inventory::FanInputDescriptor;
use crate::hwmon::nouveau_detect::NouveauGpuInfo;
use crate::hwmon::nvml::NvmlBackend;
use crate::hwmon::types::{SensorDescriptor, SensorKind, SensorReading};
use crate::hwmon::SensorReadOutcome;
use crate::serial::protocol::Command;
use crate::serial::transport::{send_command, SerialTransport};

/// Convert an hwmon `SensorReading` into the cache's `CachedSensorReading`, which is
/// as old as the read, not as the pass that carried it.
fn to_cached(reading: &SensorReading) -> CachedSensorReading {
    use crate::hwmon::types::SensorSource;
    let source = match reading.source {
        SensorSource::AmdGpu => DeviceLabel::AmdGpu,
        SensorSource::IntelGpu => DeviceLabel::IntelGpu,
        SensorSource::NvidiaGpu => DeviceLabel::NvidiaGpu,
        SensorSource::Hwmon => DeviceLabel::Hwmon,
    };
    CachedSensorReading {
        id: reading.id.clone(),
        kind: reading.kind,
        label: reading.label.clone(),
        value_c: reading.value_c,
        source,
        updated_at: reading.read_at,
        // Rate and min/max are computed by the cache on update
        rate_c_per_s: None,
        session_min_c: None,
        session_max_c: None,
        chip_name: reading.chip_name.clone(),
        temp_type: reading.temp_type,
        thresholds: reading.thresholds.clone(),
    }
}

/// Derive a lightweight AIO summary from this tick's cached sensors (DEC-156).
///
/// Returns `None` when no coolant sensor is present — there is no AIO subsystem
/// to report, so the poll loop leaves `subsystem_timestamps.aio` unset. When a
/// coolant sensor exists, the summary carries the hottest coolant reading; pump
/// duty/RPM are surfaced through the normal fan table, so they stay `None` here.
/// Display only: the coolant emergency (DEC-443) reads the sensors directly in
/// the engine, never this summary.
fn derive_aio_state(sensors: &[CachedSensorReading], now: Instant) -> Option<AioPumpState> {
    let coolant_temp_c = sensors
        .iter()
        .filter(|s| s.kind == SensorKind::CoolantTemp)
        .map(|s| s.value_c)
        .reduce(f64::max)?;
    Some(AioPumpState {
        detected: true,
        pump_rpm: None,
        coolant_temp_c: Some(coolant_temp_c),
        pump_duty_pct: None,
        last_commanded_pct: None,
        updated_at: Some(now),
    })
}

/// Which of the loop's three temperature passes reads a sensor.
///
/// [SAFETY] The CPU and the coolant temperatures are what the thermal emergency
/// acts on, so each has a pass of its own: a drive, a graphics card or a USB
/// cooler whose read hangs costs its own readings and never these.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SensorGroup {
    Cpu,
    Coolant,
    /// Board, drive and GPU temperatures.
    Other,
}

impl SensorGroup {
    const ALL: [Self; 3] = [Self::Cpu, Self::Coolant, Self::Other];

    fn of(kind: SensorKind) -> Self {
        match kind {
            SensorKind::CpuTemp => Self::Cpu,
            SensorKind::CoolantTemp => Self::Coolant,
            SensorKind::MbTemp | SensorKind::DiskTemp | SensorKind::GpuTemp => Self::Other,
        }
    }
}

/// What one temperature pass read, and the descriptor set it read it from.
struct SensorPass {
    descriptors: Arc<Vec<SensorDescriptor>>,
    outcome: SensorReadOutcome,
}

/// Everything the third pass reads: the remaining temperatures, the header
/// tachometers and the graphics cards.
struct OtherPass {
    sensors: SensorPass,
    nvml_temps: Vec<SensorReading>,
    fans: Vec<HwmonFanState>,
    gpu_fans: Vec<AmdGpuFanState>,
}

/// Read `descriptors` as one moment: every reading carries the time taken
/// before the first of them.
///
/// [SAFETY] For the sensors a safety rule reduces to their hottest FRESH value.
/// With a stamp each, a sensor read after a slow one would be the only fresh
/// one left, and a cooler channel could release an emergency the hot one
/// latched. Sharing the earliest, they go stale together, and stale holds.
fn read_as_one_moment(descriptors: Arc<Vec<SensorDescriptor>>) -> SensorPass {
    let started = Instant::now();
    let mut outcome = crate::hwmon::read_sensor_values(&descriptors);
    for reading in &mut outcome.readings {
        reading.read_at = started;
    }
    SensorPass {
        descriptors,
        outcome,
    }
}

fn read_other_pass(
    descriptors: Arc<Vec<SensorDescriptor>>,
    headers: &[crate::hwmon::pwm_discovery::PwmHeaderDescriptor],
    gpus: &crate::hwmon::gpu_inventory::GpuSet,
) -> OtherPass {
    // NVIDIA NVML telemetry (opt-in, read-only, DEC-204), empty when disabled or
    // absent: blocking C calls with no timeout. Before the tachometers, whose
    // stamps decide at the end of the pass whether a header is still answering.
    let (nvml_temps, nvml_fans) = read_nvml_states(&*gpus.nvml);
    let outcome = crate::hwmon::read_sensor_values(&descriptors);
    let fans = read_hwmon_fan_states(headers);
    // AMD + Intel + NVIDIA discrete GPU fans share the cache `gpu_fans` map,
    // distinguished by their ID prefix (`amd_gpu:` / `intel_gpu:` /
    // `nvidia_gpu:`). Intel + nouveau + NVML are read-only (last_commanded_pct None).
    let mut gpu_fans = read_gpu_fan_states(&gpus.amd);
    gpu_fans.extend(read_intel_fan_states(&gpus.intel));
    // nouveau and NVML both mint `nvidia_gpu:<BDF>` ids, but they can never
    // collide for the same BDF: nouveau (open) and the proprietary driver that
    // provides libnvidia-ml are mutually exclusive kernel modules per GPU, so
    // each BDF is produced by at most one of the two.
    gpu_fans.extend(read_nouveau_fan_states(&gpus.nouveau));
    gpu_fans.extend(nvml_fans);
    OtherPass {
        sensors: SensorPass {
            descriptors,
            outcome,
        },
        nvml_temps,
        fans,
        gpu_fans,
    }
}

/// True when both sets name the same sensors at the same paths on the same
/// devices, whatever their threshold snapshots say.
fn same_sensors(a: &[SensorDescriptor], b: &[SensorDescriptor]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(a, b)| {
            a.id == b.id && a.kind == b.kind && a.input_path == b.input_path && a.device == b.device
        })
}

/// One kind of blocking read, never more than one at a time.
///
/// [SAFETY] DEC-272 (register row 01-b). `spawn_blocking` CANNOT be cancelled:
/// giving up on the join abandons the handle, never the thread. Spawning a fresh
/// read every tick while a wedged one still holds its thread fills tokio's
/// blocking pool (512 by default) in roughly 8.5 minutes at 1 Hz, and once it is
/// full EVERY `spawn_blocking` in the process starves — including the profile
/// engine's PWM writes. So a pass still out is waited for, and never repeated.
struct Pass<T> {
    what: &'static str,
    pending: Option<tokio::task::JoinHandle<T>>,
    started: Instant,
    overdue_ticks: u32,
}

impl<T: Send + 'static> Pass<T> {
    fn new(what: &'static str) -> Self {
        Self {
            what,
            pending: None,
            started: Instant::now(),
            overdue_ticks: 0,
        }
    }

    /// Start the read unless the last one is still out. Returns whether it did.
    fn start(&mut self, read: impl FnOnce() -> T + Send + 'static) -> bool {
        if self.pending.is_some() {
            return false;
        }
        self.started = Instant::now();
        self.overdue_ticks = 0;
        self.pending = Some(tokio::task::spawn_blocking(read));
        true
    }

    /// The outstanding read's result, or `None` if it panicked. Pending for ever
    /// while nothing is out. Cancel-safe: dropped early, the read stays out.
    async fn finished(&mut self) -> Option<T> {
        let Some(handle) = self.pending.as_mut() else {
            return std::future::pending().await;
        };
        let joined = handle.await;
        self.pending = None;
        if self.overdue_ticks > 0 {
            log::info!("hwmon poll: {} returned", self.what);
        }
        joined
            .inspect_err(|e| log::error!("hwmon poll: {} panicked: {e}", self.what))
            .ok()
    }

    /// Say so in the journal when the read has outlived `budget`: once, then a
    /// reminder every 60 ticks. Called once per tick. Returns when an overdue
    /// read was started.
    fn note_overdue(&mut self, budget: Duration) -> Option<Instant> {
        if self.pending.is_none() || self.started.elapsed() <= budget {
            return None;
        }
        self.overdue_ticks += 1;
        if self.overdue_ticks == 1 {
            log::warn!(
                "hwmon poll: {} exceeded its freshness budget — what it reads will age \
                 until it returns",
                self.what
            );
        } else if self.overdue_ticks.is_multiple_of(60) {
            log::error!(
                "hwmon poll: {} is still out after {} s",
                self.what,
                self.started.elapsed().as_secs()
            );
        }
        Some(self.started)
    }
}

/// How many discoveries a lost device that is back gets to show its sensors.
const LOST_DEVICE_DISCOVERIES: u8 = 5;

/// One group's sensors and what the loop knows about reading them.
struct SensorSet {
    descriptors: Arc<Vec<SensorDescriptor>>,
    /// DEC-193: per-descriptor read-failure streaks, the re-discovery throttle,
    /// and quarantine of present-but-unreadable sensors (e.g. an `ath12k` WiFi
    /// temp while the radio is down). One per group, because a tracker takes
    /// every descriptor it is shown that did not fail as having read.
    tracker: SensorFailureTracker,
    /// When this group's last pass came back.
    completed_at: Option<Instant>,
    /// A discovery changed the set since a pass last started on it.
    reread: bool,
    /// The tracker's request for a re-discovery has been taken. It goes on asking
    /// until this group's next pass is back, which can be a long time.
    probed: bool,
}

/// What [`hwmon_poll_loop`] knows about the sensors, and the only thing that
/// publishes them. Owned by that one task, so the sensor map keeps its single
/// writer however many passes feed it.
struct SensorFeed {
    cache: Arc<StateCache>,
    history: Arc<crate::health::history::HistoryRing>,
    sets: [SensorSet; 3],
    /// [SAFETY] DEC-272 round 2: ids of sensors on chips the last discovery pass
    /// could not speak for. Their cached readings are exempt from vanished-sensor
    /// eviction; every other chip's are not. Sticky across non-discovery ticks,
    /// which is safe BECAUSE it is per-chip — a wholesale "the list is untrusted"
    /// flag could pin eviction off for the whole process, since a chip that
    /// contributes no descriptors also never triggers a rediscovery.
    protected_ids: Vec<String>,
    /// NVML temperatures (DEC-204) carry no descriptor: the ids the last pass
    /// over the graphics cards read, so eviction does not take them for vanished.
    nvml_ids: Vec<String>,
    discovered_once: bool,
    /// A sensor's device is not there any more (`HID-a`).
    device_gone: bool,
    /// [SAFETY] The devices whose sensors were dropped because they were not
    /// found, by [`HwmonDevice::key`](crate::hwmon::device_identity::HwmonDevice::key),
    /// with how many searches have seen each back. With its descriptors gone
    /// nothing fails any more, so nothing else would ask for a discovery, and a
    /// coolant emergency would have lost its input for good.
    lost: HashMap<String, u8>,
    /// When the discovery now overdue was started. Unlike the other passes it is
    /// not due every tick, so only one that is stuck says anything about hwmon.
    discovery_stuck_since: Option<Instant>,
}

impl SensorFeed {
    fn new(cache: Arc<StateCache>, history: Arc<crate::health::history::HistoryRing>) -> Self {
        Self {
            cache,
            history,
            sets: SensorGroup::ALL.map(|_| SensorSet {
                descriptors: Arc::new(Vec::new()),
                tracker: SensorFailureTracker::new(
                    crate::constants::SENSOR_READ_FAIL_REDISCOVER_STREAK,
                ),
                completed_at: None,
                reread: false,
                probed: false,
            }),
            protected_ids: Vec::new(),
            nvml_ids: Vec::new(),
            discovered_once: false,
            device_gone: false,
            lost: HashMap::new(),
            discovery_stuck_since: None,
        }
    }

    fn set(&mut self, group: SensorGroup) -> &mut SensorSet {
        &mut self.sets[group as usize]
    }

    fn cpu_temp_missing(&self) -> bool {
        self.sets[SensorGroup::Cpu as usize].descriptors.is_empty()
    }

    fn descriptors(&self) -> impl Iterator<Item = &SensorDescriptor> {
        self.sets.iter().flat_map(|s| s.descriptors.iter())
    }

    /// Ids whose read failures have earned a re-discovery (DEC-193), once each.
    fn take_rediscovery_ids(&mut self) -> Vec<String> {
        let mut ids = Vec::new();
        for set in self.sets.iter_mut().filter(|s| !s.probed) {
            let asking = set.tracker.rediscovery_ids();
            set.probed = !asking.is_empty();
            ids.extend(asking.into_iter().map(str::to_string));
        }
        ids
    }

    /// The set to read for `group` now, which settles any re-read it was due.
    fn take_for_pass(&mut self, group: SensorGroup) -> Arc<Vec<SensorDescriptor>> {
        let set = self.set(group);
        set.reread = false;
        set.descriptors.clone()
    }

    /// Remember which devices `found` no longer has, and forget those it has again.
    fn note_lost(&mut self, found: &[SensorDescriptor]) {
        fn key(d: &SensorDescriptor) -> Option<&str> {
            d.device.as_ref()?.key()
        }
        let present: HashSet<&str> = found.iter().filter_map(key).collect();
        let gone: Vec<(String, String)> = self
            .descriptors()
            .filter(|d| !self.protected_ids.contains(&d.id))
            .filter_map(|d| Some((key(d)?.to_string(), d.id.clone())))
            .filter(|(key, _)| !present.contains(key.as_str()))
            .collect();
        for (key, id) in gone {
            log::warn!("Sensor {id} is gone with its device; it is looked for until it is back");
            self.lost.insert(key, 0);
        }
        self.lost.retain(|key, _| {
            let back = present.contains(key.as_str());
            if back {
                log::info!("The sensors of a device that had gone are back ({key})");
            }
            !back
        });
    }

    /// Whether a search that saw these lost devices warrants a discovery. Each
    /// gets a few: its folder is there a moment before its files, and a device
    /// that came back with no sensor is not looked for every second for ever.
    fn note_returned(&mut self, seen: &[String]) -> bool {
        for key in seen {
            if let Some(searches) = self.lost.get_mut(key) {
                *searches += 1;
                if *searches >= LOST_DEVICE_DISCOVERIES {
                    self.lost.remove(key);
                }
            }
        }
        !seen.is_empty()
    }

    /// Adopt a discovery's descriptors, and evict what has vanished.
    fn adopt(&mut self, found: crate::hwmon::discovery::SensorDiscovery, announce: bool) {
        if !self.discovered_once || announce {
            log::info!(
                "Sensor discovery: {} sensor(s) cached",
                found.descriptors.len()
            );
        }
        // [SAFETY] DEC-272 round 2. A pass that could not read a chip yields a
        // partial set; adopting it is fine (the readable sensors still work), but
        // that chip's absence is not proof its sensors are GONE. Resolve the
        // unreadable directories against the PREVIOUS descriptor set, because that
        // is the only place the mapping from chip to sensor id survives once the
        // chip stops enumerating.
        let protected: Vec<String> = self
            .descriptors()
            .filter(|d| {
                found
                    .unreadable_dirs
                    .iter()
                    .any(|dir| Path::new(&d.input_path).starts_with(dir))
            })
            .map(|d| d.id.clone())
            .collect();
        if !protected.is_empty() && self.protected_ids != protected {
            log::warn!(
                "Sensor discovery could not read {} chip(s) — {} cached reading(s) are \
                 exempt from vanished-sensor eviction until a pass reads them again: {}",
                found.unreadable_dirs.len(),
                protected.len(),
                protected.join(", ")
            );
        }
        self.protected_ids = protected;
        self.note_lost(&found.descriptors);

        let mut fresh = SensorGroup::ALL.map(|_| Vec::new());
        for d in found.descriptors {
            fresh[SensorGroup::of(d.kind) as usize].push(d);
        }
        for (set, fresh) in self.sets.iter_mut().zip(fresh) {
            // A changed set is read at once rather than at the next tick, so a
            // CPU sensor that has just appeared is not left unread for a second.
            set.reread |= !self.discovered_once || !same_sensors(&set.descriptors, &fresh);
            set.descriptors = Arc::new(fresh);
        }
        self.discovered_once = true;
        self.evict_vanished();
    }

    /// Publish one group's pass: its readings, its failures, and how complete
    /// the daemon's view of hwmon now is.
    fn publish(&mut self, group: SensorGroup, pass: SensorPass, extra: Vec<SensorReading>) {
        let SensorReadOutcome {
            mut readings,
            mut failures,
        } = pass.outcome;

        // 294-c: a CPU reading that is individually plausible but absurd beside
        // the board is reclassified as a read FAILURE here, before the tracker
        // runs, so it takes the DEC-193 path — quarantined, logged once, surfaced
        // as `unavailable_sensors[]`, and recovered by itself when the channel
        // reads sanely again. `read_temp` cannot do it: it sees one descriptor.
        //
        // The board is read in another pass, so it is judged against the last
        // board temperature cached, however old: a board seen warm is still
        // evidence that a CPU near freezing beside it is a broken channel.
        if group == SensorGroup::Cpu {
            let board = &self.sets[SensorGroup::Other as usize];
            let board_unread = board.completed_at.is_none()
                && board
                    .descriptors
                    .iter()
                    .any(|d| d.kind == SensorKind::MbTemp);
            let implausible = if board_unread {
                crate::hwmon::plausibility::unproven_low_cpu_readings(&readings)
            } else {
                let board_c = self.cache.read_with(|state| {
                    crate::hwmon::plausibility::hottest_board_c(
                        state.sensors.values().map(|s| (s.kind, s.value_c)),
                    )
                });
                crate::hwmon::plausibility::implausibly_low_cpu_readings(&readings, board_c)
            };
            readings.retain(|r| implausible.iter().all(|f| f.id != r.id));
            failures.extend(implausible);
        }

        let protected = &self.protected_ids;
        let set = &mut self.sets[group as usize];
        if same_sensors(&pass.descriptors, &set.descriptors) {
            self.device_gone |= failures.iter().any(|f| f.device_gone);
            set.probed = false;
            // DEC-193: advance the failure tracker. It quarantines a
            // still-present-but-unreadable sensor after one re-discovery probe
            // (logged once), recovers it on the next good read (logged once), and
            // forgets a genuinely unbound descriptor.
            for event in set
                .tracker
                .record_tick(&set.descriptors, &failures, Instant::now())
            {
                match event {
                    TrackerEvent::Quarantined { id, reason } => log::warn!(
                        "Sensor {id} unreadable ({reason}); suppressing further \
                         read-failure logs until it recovers"
                    ),
                    TrackerEvent::Recovered { id } => {
                        log::info!("Sensor {id} is readable again")
                    }
                }
            }
        } else {
            // A discovery replaced the set while this pass was out. What it says
            // about a sensor that is gone, or is now another kind, is not news.
            readings.retain(|r| {
                protected.contains(&r.id)
                    || set
                        .descriptors
                        .iter()
                        .any(|d| d.id == r.id && d.kind == r.kind)
            });
        }
        set.completed_at = Some(Instant::now());

        readings.extend(extra);
        for r in &readings {
            self.history.record(&r.id, r.value_c);
        }
        let cached: Vec<CachedSensorReading> = readings.iter().map(to_cached).collect();
        // DEC-156: surfaces coolant temp on /status + /poll when a cooler exists.
        let aio = derive_aio_state(
            &cached,
            readings.first().map_or_else(Instant::now, |r| r.read_at),
        );
        // `/status` reports hwmon as old as its oldest pass: the CPU pass going
        // round on time must not hide the other one being stuck. `None` sorts
        // first, so until every pass has come back once there is no time to give.
        let hwmon_as_of = self
            .sets
            .iter()
            .map(|s| s.completed_at)
            .min()
            .flatten()
            .map(|at| self.discovery_stuck_since.map_or(at, |since| at.min(since)));
        log::debug!("hwmon poll: {} {group:?} sensors updated", cached.len());
        self.cache.publish_sensor_pass(cached, hwmon_as_of);
        if let Some(aio) = aio {
            self.cache.update_aio(aio);
        }

        // Sync the quarantine set into the cache: evicts any stale reading for an
        // unavailable sensor and surfaces it on /status + /poll (display-only).
        // Cheap no-op when none.
        let mut unavailable: Vec<_> = self
            .sets
            .iter()
            .flat_map(|s| s.tracker.unavailable())
            .collect();
        unavailable.sort_by(|a, b| a.id.cmp(&b.id));
        self.cache.update_unavailable_sensors(unavailable);
    }

    /// Evict readings whose sensor has VANISHED (DEC-272, 01-c). The quarantine
    /// covers present-but-unreadable; this covers the descriptor that is simply
    /// gone, which the tracker forgets and so never reports — leaving its reading
    /// cached forever and keeping `CpuReading::Absent` unreachable.
    ///
    /// [SAFETY] DEC-272 round 2 — evict on absence, EXCEPT for chips the last
    /// discovery could not read.
    ///
    /// `discover_sensors` skips a chip whose own metadata will not read, so a
    /// transient sysfs failure returns Ok with that chip's sensors missing.
    /// Evicting on that evidence took a live CPU sensor to `CpuReading::Absent`,
    /// which DEC-269's stale-hold does not cover.
    ///
    /// Protection is per-chip rather than a global suspension. A global one is
    /// worse than it looks: a skipped chip contributes no descriptors, so it can
    /// never produce a read failure, never earns a rediscovery, and — unless it
    /// held the only CpuTemp — never re-triggers a pass at all. Eviction would
    /// then stay off until `/hwmon/rescan` or a restart, silently re-opening row
    /// 01-c for every OTHER chip too.
    ///
    /// A genuinely REMOVED chip leaves no directory, is never listed as
    /// unreadable, and still evicts on the very next discovery.
    fn evict_vanished(&self) {
        let live: std::collections::HashSet<String> = self
            .descriptors()
            .map(|d| &d.id)
            .chain(&self.protected_ids)
            .chain(&self.nvml_ids)
            .cloned()
            .collect();
        self.cache.retain_sensors(&live);
    }

    /// Publish the third pass: its temperatures, then the fans.
    fn publish_other(&mut self, pass: OtherPass, fan_max_age: Duration) {
        self.nvml_ids = pass.nvml_temps.iter().map(|r| r.id.clone()).collect();
        self.publish(SensorGroup::Other, pass.sensors, pass.nvml_temps);
        self.evict_vanished();

        if !pass.fans.is_empty() {
            self.cache.update_hwmon_fans(pass.fans);
        }
        // OFS-m: drop fan entries nothing has refreshed. Deliberately OUTSIDE the
        // `is_empty` guard above — a tick where *every* header went unreadable
        // produces an empty batch, and that is precisely the case that used to
        // leave the whole map frozen and ageing forever.
        self.cache.retain_fresh_hwmon_fans(fan_max_age);
        if !pass.gpu_fans.is_empty() {
            self.cache.update_gpu_fans(pass.gpu_fans);
        }
    }
}

/// Run the hwmon sensor polling loop.
///
/// Reads all hwmon temperature sensors every `interval`, and RPM/PWM for
/// all discovered PWM headers, pushing results into the cache.
///
/// [SAFETY] Four blocking passes, each on its own thread and each at most one at
/// a time ([`Pass`]): sensor discovery, the CPU temperatures, the coolant
/// temperatures, and everything else. A sysfs read has no timeout — an NVMe
/// drive can hold one for 60 s, and a faulty graphics driver for ever — so the
/// readings the thermal emergency acts on must not queue behind anything that
/// is not one of them. Nothing here waits for a pass: the loop goes on ticking,
/// and ends at once on shutdown, with any number of them stuck.
///
/// Sensor descriptors are discovered once and cached (DEC-133); per-tick
/// work touches only `temp*_input` value files. Re-discovery (which
/// re-reads labels, types, and the DEC-117 threshold/alarm snapshot) runs
/// only on explicit triggers:
/// 1. `sensor_rescan` flag — set by `POST /hwmon/rescan`, and by the GPU watch
///    when it finds a card (DEC-515);
/// 2. a cached descriptor failing value-reads for
///    `SENSOR_READ_FAIL_REDISCOVER_STREAK` consecutive ticks (device
///    unbound mid-session), or at once when its device has gone (DEC-518);
/// 3. no `CpuTemp` descriptor in the cache — re-discover every tick so a
///    late-loading `k10temp`/`coretemp` is picked up immediately and the
///    no-sensor 40% fallback can release (this also covers the empty set);
/// 4. a device whose sensors an earlier discovery dropped is there again
///    (DEC-518), which a cheap search looks for each tick meanwhile.
///
/// Rationale: per-tick full discovery re-read ~12 threshold attributes per
/// sensor plus chip names/labels every second. Kernel drivers cache chip
/// registers (it87/nct6775 re-sweep at most every 1.5s) so most of that
/// was wasted syscalls, but on `asus_wmi_sensors` boards the kernel docs
/// warn that polling the WMI interface more frequently increases the risk
/// of fan/sensor misbehaviour — so the daemon now polls the minimum set.
#[allow(clippy::too_many_arguments)]
pub async fn hwmon_poll_loop(
    cache: Arc<StateCache>,
    history: Arc<crate::health::history::HistoryRing>,
    // DEC-518: read afresh each tick, so a header whose device came back
    // elsewhere is read there.
    headers: crate::hwmon::header_watch::HeaderRegistry,
    // DEC-515: read afresh each tick, so a card found after startup is polled.
    gpus: Arc<GpuInventory>,
    hwmon_root: &Path,
    // DEC-294: injectable for the same reason `hwmon_root` is. The vendor gates
    // the bogus-sensor demotion, so a test that read the host's own DMI would
    // pass on this machine and fail on an ASUS one.
    dmi_root: &Path,
    interval: Duration,
    sensor_rescan: Arc<std::sync::atomic::AtomicBool>,
    mut shutdown: watch::Receiver<bool>,
) {
    use std::sync::atomic::Ordering;

    // DEC-267/269: this loop owns the interval, so it publishes it — the profile
    // engine derives its CPU-reading staleness budget from this value.
    //
    // Set HERE rather than in `main.rs` because nothing could pin the `main.rs`
    // wiring: deleting that line left the whole suite green while the atomic
    // silently kept its 1 s default, which on a slower-polling daemon under-
    // states the budget and judges a healthy-but-slow loop dead — forcing every
    // fan to NO_SENSOR_SAFE_PCT. Publishing from the loop makes the value
    // self-correcting and puts it somewhere a test can reach.
    cache.set_hwmon_poll_interval_ms(interval.as_millis() as u64);

    // DEC-294: read the board vendor ONCE here, not per discovery. It is a
    // property of the physical board and cannot change while the process runs,
    // and reading it in the loop (rather than at the `main.rs` call site) is
    // what makes the wiring reachable from a test — the identical reasoning as
    // `set_hwmon_poll_interval_ms` above, which was moved here after deleting
    // its `main.rs` line left the whole suite green.
    let board_vendor = crate::hwmon::chip_db::read_board_info_from(dmi_root).vendor;
    let hwmon_root = hwmon_root.to_path_buf();
    let fan_max_age = interval.saturating_mul(crate::constants::HWMON_FAN_STALE_INTERVALS);
    let mut tick = tokio::time::interval(interval);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut feed = SensorFeed::new(cache.clone(), history);
    let mut discovery = Pass::new("sensor discovery");
    let mut cpu = Pass::new("the CPU temperature read");
    let mut coolant = Pass::new("the coolant temperature read");
    let mut other = Pass::new("the board, drive, GPU and fan read");
    // Reads folder names only, and runs only while a sensor's device is away.
    let mut lost = Pass::new("the search for a device that went");

    // Kept until a discovery STARTS, so a request made while one is out gets one
    // of its own: the one that is out may already have passed the chip.
    let mut discovery_wanted = false;
    let mut rescan_requested = false;
    let mut announce_discovery = false;
    let mut discovery_errors: u32 = 0;
    let mut prev_boot: Option<Duration> = None;
    let mut prev_mono: Option<Instant> = None;

    loop {
        let mut ticked = false;
        tokio::select! {
            // [SAFETY] DEC-272 round 2. `biased` — shutdown is polled FIRST.
            // Unbiased, `select!` chooses randomly among ready branches, so
            // SIGTERM could lose to a due tick any number of times, and that is
            // the window in which systemd escalates to SIGKILL and the hardware is
            // left where it lay. Then the CPU, so its readings wait for nothing.
            biased;
            _ = shutdown.changed() => {
                log::info!("hwmon poll loop shutting down");
                return;
            }
            Some(pass) = cpu.finished() => feed.publish(SensorGroup::Cpu, pass, Vec::new()),
            Some(pass) = coolant.finished() => {
                feed.publish(SensorGroup::Coolant, pass, Vec::new())
            }
            Some(found) = discovery.finished() => match found {
                Ok(found) => {
                    discovery_errors = 0;
                    feed.adopt(found, std::mem::take(&mut announce_discovery));
                }
                Err(e) => {
                    discovery_wanted = true;
                    note_discovery_error(&mut discovery_errors, &e);
                }
            },
            Some(pass) = other.finished() => feed.publish_other(pass, fan_max_age),
            Some(seen) = lost.finished() => {
                let seen: Vec<String> = seen;
                discovery_wanted |= feed.note_returned(&seen);
            }
            _ = tick.tick() => ticked = true,
        }

        if ticked {
            // Detect system suspend/resume via CLOCK_BOOTTIME vs CLOCK_MONOTONIC gap.
            // CLOCK_MONOTONIC pauses during suspend; CLOCK_BOOTTIME does not.
            let now_boot = boottime_now();
            let now_mono = Instant::now();
            if let (Some(pb), Some(pm)) = (prev_boot, prev_mono) {
                let boot_delta = now_boot.saturating_sub(pb);
                let mono_delta = now_mono.duration_since(pm);
                let suspend_gap = boot_delta.saturating_sub(mono_delta);
                if suspend_gap > Duration::from_secs(3) {
                    log::info!(
                        "System resume detected (suspended ~{:.0}s). \
                         Signalling hwmon manual mode reset.",
                        suspend_gap.as_secs_f64()
                    );
                    cache.set_resume_detected();
                }
            }
            prev_boot = Some(now_boot);
            prev_mono = Some(now_mono);

            let budget = cache.cpu_temp_stale_after();
            feed.discovery_stuck_since = discovery.note_overdue(budget);
            cpu.note_overdue(budget);
            coolant.note_overdue(budget);
            other.note_overdue(budget);

            // DEC-133/DEC-193: decide whether this tick re-runs sensor discovery.
            // The failure tracker grants a still-failing descriptor exactly one
            // re-discovery (the "did it actually unbind?" probe); once quarantined
            // it no longer asks, which is what ends the per-`threshold`
            // re-discovery spam.
            if !feed.lost.is_empty() {
                let keys: HashSet<String> = feed.lost.keys().cloned().collect();
                let root = hwmon_root.clone();
                lost.start(move || {
                    crate::hwmon::header_watch::live_devices(&root)
                        .iter()
                        .filter_map(|(_, d)| d.key())
                        .filter(|key| keys.contains(*key))
                        .map(str::to_string)
                        .collect()
                });
            }
            if sensor_rescan.swap(false, Ordering::SeqCst) {
                log::info!("Sensor descriptor refresh requested (a rescan, or a newly found GPU)");
                rescan_requested = true;
            }
            let failing = feed.take_rediscovery_ids();
            if !failing.is_empty() {
                log::warn!("Re-discovering sensors after persistent read failures on {failing:?}");
            }
            // [SAFETY] `HID-a`: looked for at once. A CPU whose sensor moved is
            // unread until it is found, and the no-sensor floor starts after a few
            // seconds of that.
            discovery_wanted |= rescan_requested
                || !failing.is_empty()
                || feed.cpu_temp_missing()
                || std::mem::take(&mut feed.device_gone);
            if discovery_wanted {
                let root = hwmon_root.clone();
                let vendor = board_vendor.clone();
                if discovery.start(move || {
                    crate::hwmon::discovery::discover_sensors_reporting_skips(&root, &vendor)
                }) {
                    discovery_wanted = false;
                    announce_discovery |= std::mem::take(&mut rescan_requested);
                }
            }
        }

        // Every pass on each tick, and one whose sensors a discovery has just
        // changed at once. Nothing to read before the first discovery is back.
        if !feed.discovered_once {
            continue;
        }
        if (ticked || feed.set(SensorGroup::Cpu).reread) && cpu.pending.is_none() {
            let sensors = feed.take_for_pass(SensorGroup::Cpu);
            cpu.start(move || read_as_one_moment(sensors));
        }
        if (ticked || feed.set(SensorGroup::Coolant).reread) && coolant.pending.is_none() {
            let sensors = feed.take_for_pass(SensorGroup::Coolant);
            coolant.start(move || read_as_one_moment(sensors));
        }
        if (ticked || feed.set(SensorGroup::Other).reread) && other.pending.is_none() {
            let sensors = feed.take_for_pass(SensorGroup::Other);
            let (headers, gpus) = (headers.headers(), gpus.snapshot());
            other.start(move || read_other_pass(sensors, &headers, &gpus));
        }
    }
}

/// Log a failed sensor discovery: three times, then once a minute.
fn note_discovery_error(errors: &mut u32, e: &crate::error::HwmonError) {
    *errors += 1;
    if *errors <= 3 {
        log::warn!("hwmon sensor discovery failed: {e}");
    } else if *errors == 4 {
        log::warn!("hwmon sensor discovery failed (suppressing until periodic reminder): {e}");
    } else if errors.is_multiple_of(60) {
        log::warn!(
            "hwmon sensor discovery failed (persistent — {errors} consecutive failures): {e}"
        );
    }
}

/// The shortest interval between two passes over the monitor-only fans. The
/// daemon's poll interval can be 250 ms; a display value needs no more than
/// this, and some of these drivers ask the firmware on every read.
const MONITOR_FAN_MIN_INTERVAL: Duration = Duration::from_secs(1);

/// How long one pass may run before the journal says so, once per pass.
const MONITOR_FAN_PASS_OVERDUE: Duration = Duration::from_secs(5);

/// Read the speed of every monitor-only fan — an hwmon `fanN_input` with no
/// `pwmN` — for display (DEC-514).
///
/// [SAFETY] A loop of its own, not another pass of [`hwmon_poll_loop`]. That
/// loop reads the temperatures and headers fan control uses, and these
/// tachometers sit behind firmware calls (`hp_wmi_sensors`) and USB transfers
/// (`corsairpsu`): one that hangs must cost these readings and no others.
/// Nothing on a control or safety path reads the result.
///
/// Discovery runs at start, on `POST /hwmon/rescan`, and once when a fan's file
/// has gone. The fans it finds are published before any is read. At most one
/// pass is ever outstanding: the loop waits for it, and while it hangs every
/// published age grows.
pub async fn monitor_fan_poll_loop(
    cache: Arc<StateCache>,
    hwmon_root: &Path,
    interval: Duration,
    mut shutdown: watch::Receiver<bool>,
) {
    let hwmon_root = hwmon_root.to_path_buf();
    let mut tick = tokio::time::interval(interval.max(MONITOR_FAN_MIN_INTERVAL));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut fans: Vec<FanInputDescriptor> = Vec::new();
    let mut fans_changed = true;

    loop {
        tokio::select! {
            biased;
            _ = shutdown.changed() => return,
            _ = tick.tick() => {}
        }

        let discover = cache.take_monitor_fan_rescan() || fans_changed;
        let root = hwmon_root.clone();
        let known = std::mem::take(&mut fans);
        let pass_cache = cache.clone();
        let mut pass = tokio::task::spawn_blocking(move || {
            let fans = if discover {
                let found = discover_polled_monitor_fans(&root);
                pass_cache.list_monitor_fans(&found);
                found
            } else {
                known
            };
            let (states, any_gone) = read_monitor_fan_states(&fans);
            (fans, states, any_gone)
        });
        let mut overdue = false;
        let joined = loop {
            tokio::select! {
                biased;
                _ = shutdown.changed() => return,
                joined = &mut pass => break joined,
                _ = tokio::time::sleep(MONITOR_FAN_PASS_OVERDUE), if !overdue => {
                    overdue = true;
                    log::warn!(
                        "A monitor-only fan is not answering; the speeds of all monitor-only \
                         fans are stale until it does. Fan control is not affected"
                    );
                }
            }
        };
        match joined {
            Ok((found, states, any_gone)) => {
                fans = found;
                fans_changed = any_gone;
                cache.update_monitor_fans(states);
            }
            Err(e) => {
                log::error!("monitor-only fan read panicked: {e}");
                fans_changed = true;
            }
        }
    }
}

fn discover_polled_monitor_fans(root: &Path) -> Vec<FanInputDescriptor> {
    match crate::hwmon::inventory::discover_monitor_only_fans(root) {
        Ok(fans) => fans
            .into_iter()
            .filter(crate::hwmon::inventory::is_polled)
            .collect(),
        Err(e) => {
            log::warn!("Monitor-only fan discovery failed: {e}");
            Vec::new()
        }
    }
}

/// One reading per fan, and whether any fan's file has gone (its driver was
/// unloaded), which is worth one new discovery. A fan whose file is still there
/// but does not read stays listed with no speed.
fn read_monitor_fan_states(fans: &[FanInputDescriptor]) -> (Vec<MonitorFanState>, bool) {
    let mut any_gone = false;
    let states = fans
        .iter()
        .map(|f| {
            let rpm = match std::fs::read_to_string(&f.input_path) {
                Ok(s) => s.trim().parse::<u16>().ok(),
                Err(e) => {
                    log::debug!("monitor-only fan '{}': read failed: {e}", f.id);
                    any_gone |= !f.input_path.exists();
                    None
                }
            };
            MonitorFanState {
                id: f.id.clone(),
                chip_name: f.chip_name.clone(),
                label: f.label.clone(),
                rpm,
                updated_at: Instant::now(),
            }
        })
        .collect();
    (states, any_gone)
}

/// Read RPM and current PWM for all discovered hwmon PWM headers.
fn read_hwmon_fan_states(
    headers: &[crate::hwmon::pwm_discovery::PwmHeaderDescriptor],
) -> Vec<HwmonFanState> {
    let now = Instant::now();
    headers
        .iter()
        // `HID-a`: never another device's fan under this header's id.
        .filter(|h| h.device_present())
        .filter_map(|h| {
            // Read RPM if tach is available
            let rpm = h
                .rpm_path
                .as_ref()
                .and_then(|p| match std::fs::read_to_string(p) {
                    Ok(s) => s.trim().parse::<u16>().ok(),
                    Err(e) => {
                        log::debug!(
                            "hwmon header '{}': failed to read RPM from {}: {e}",
                            h.id,
                            p
                        );
                        None
                    }
                });

            // Read current PWM raw value and convert to percent
            let pwm_pct = match std::fs::read_to_string(&h.pwm_path) {
                Ok(s) => s.trim().parse::<u8>().ok().map(crate::pwm::raw_to_percent),
                Err(e) => {
                    log::debug!(
                        "hwmon header '{}': failed to read PWM from {}: {e}",
                        h.id,
                        h.pwm_path
                    );
                    None
                }
            };

            // AIO-MB Phase 4: the driver's own fault bit, sampled here rather
            // than frozen into discovery, because it is state — a header
            // refetched only occasionally would report "clear" while a fan is
            // failing. Absent attribute or unreadable => None ("not known"),
            // never Some(false).
            let alarm = h
                .alarm_path
                .as_ref()
                .and_then(|p| match std::fs::read_to_string(p) {
                    Ok(s) => s.trim().parse::<u8>().ok().map(|v| v != 0),
                    Err(e) => {
                        log::debug!(
                            "hwmon header '{}': failed to read alarm from {}: {e}",
                            h.id,
                            p
                        );
                        None
                    }
                });

            // The LIVE pwmN_enable mode (DEC-316). Read here rather than at
            // discovery because the daemon itself writes this attribute when it
            // takes a header over, so a discovery-time snapshot would report
            // the pre-takeover mode forever — and this field's whole diagnostic
            // value is answering "is something else controlling this header?".
            let pwm_enable_mode = h.enable_path.as_ref().and_then(|p| {
                std::fs::read_to_string(p)
                    .ok()
                    .and_then(|s| s.trim().parse::<u8>().ok())
            });

            // Only report if we got at least one meaningful reading
            if rpm.is_some() || pwm_pct.is_some() {
                Some(HwmonFanState {
                    id: h.id.clone(),
                    rpm,
                    // Both fields get the same sysfs reading here, deliberately.
                    // `last_commanded_pwm` keeps the meaning it has always had on
                    // the wire (AIO5-a); `pwm_readback_pct` is the unambiguous
                    // one, and is the only field a validation sample reads.
                    last_commanded_pwm: pwm_pct,
                    pwm_readback_pct: pwm_pct,
                    pwm_commanded_pct: None,
                    alarm,
                    pwm_enable_mode,
                    updated_at: now,
                })
            } else {
                log::debug!("hwmon header '{}': no readable RPM or PWM — skipping", h.id);
                None
            }
        })
        .collect()
}

/// Read fan RPM for all detected AMD GPUs.
fn read_gpu_fan_states(gpus: &[AmdGpuInfo]) -> Vec<AmdGpuFanState> {
    let now = Instant::now();
    gpus.iter()
        .filter(|g| g.has_fan_rpm)
        .map(|g| {
            let fan_input = g.hwmon_path.join("fan1_input");
            let rpm = std::fs::read_to_string(&fan_input)
                .ok()
                .and_then(|s| s.trim().parse::<u16>().ok());

            AmdGpuFanState {
                id: format!("amd_gpu:{}", g.pci_bdf),
                rpm,
                last_commanded_pct: None, // Preserved from cache by the caller
                duty_pct: None,           // AMD reports RPM, not a duty readback
                updated_at: now,
            }
        })
        .collect()
}

/// Read fan RPM for all detected Intel discrete GPUs (DEC-121).
///
/// Read-only: `last_commanded_pct` is always `None` because Intel fan control
/// is firmware-managed with no userspace write path. Only GPUs that actually
/// expose `fan1_input` produce a fan entity (a fanless/blower SKU yields none).
fn read_intel_fan_states(gpus: &[IntelGpuInfo]) -> Vec<AmdGpuFanState> {
    let now = Instant::now();
    gpus.iter()
        .filter(|g| g.has_fan_rpm)
        .map(|g| {
            let fan_input = g.hwmon_path.join("fan1_input");
            let rpm = std::fs::read_to_string(&fan_input)
                .ok()
                .and_then(|s| s.trim().parse::<u16>().ok());

            AmdGpuFanState {
                id: format!("intel_gpu:{}", g.pci_bdf),
                rpm,
                last_commanded_pct: None, // Always None — read-only.
                duty_pct: None,           // Intel reports RPM only
                updated_at: now,
            }
        })
        .collect()
}

/// Read fan RPM for all detected nouveau-backed NVIDIA discrete GPUs (DEC-204).
///
/// Read-only in Phase 1: `last_commanded_pct` is always `None`. Only GPUs that
/// actually expose `fan1_input` produce a fan entity. The id uses the vendor-
/// level `nvidia_gpu:` prefix (shared with the proprietary NVML leg added later).
fn read_nouveau_fan_states(gpus: &[NouveauGpuInfo]) -> Vec<AmdGpuFanState> {
    let now = Instant::now();
    gpus.iter()
        .filter(|g| g.has_fan_rpm)
        .map(|g| {
            let fan_input = g.hwmon_path.join("fan1_input");
            let rpm = std::fs::read_to_string(&fan_input)
                .ok()
                .and_then(|s| s.trim().parse::<u16>().ok());

            AmdGpuFanState {
                id: format!("nvidia_gpu:{}", g.pci_bdf),
                rpm,
                last_commanded_pct: None, // Always None — read-only (Phase 1).
                duty_pct: None,           // nouveau fan1_input is RPM only
                updated_at: now,
            }
        })
        .collect()
}

/// Read NVIDIA telemetry from the (opt-in) NVML backend into the poll pipeline
/// (DEC-204). Produces GPU temperature `SensorReading`s (source `NvidiaGpu`,
/// kind `GpuTemp`) plus read-only fan states (`nvidia_gpu:<BDF>`) carrying the
/// driver-reported `duty_pct` and — on driver R565+ — `rpm` (both NVIDIA's
/// *intended* speed per `nvml.h`, not a measurement). Returns empty
/// vecs when NVML is disabled/absent. Runs on the blocking poll thread.
fn read_nvml_states(backend: &dyn NvmlBackend) -> (Vec<SensorReading>, Vec<AmdGpuFanState>) {
    let now = Instant::now();
    let mut sensors = Vec::new();
    let mut fans = Vec::new();
    for r in backend.read_all() {
        if let Some(temp_c) = r.temp_c {
            sensors.push(SensorReading {
                id: format!("nvidia_gpu:{}:temp", r.pci_bdf),
                kind: SensorKind::GpuTemp,
                label: "GPU".to_string(),
                value_c: temp_c,
                read_at: now,
                source: crate::hwmon::types::SensorSource::NvidiaGpu,
                chip_name: "nvml".to_string(),
                temp_type: None,
                thresholds: None,
            });
        }
        // Emit a single aggregate fan entity when NVML reported any fan telemetry.
        if r.fan_duty_pct.is_some() || r.fan_rpm.is_some() {
            fans.push(AmdGpuFanState {
                id: format!("nvidia_gpu:{}", r.pci_bdf),
                rpm: r.fan_rpm,
                last_commanded_pct: None, // read-only
                duty_pct: r.fan_duty_pct,
                updated_at: now,
            });
        }
    }
    (sensors, fans)
}

/// Verify and adopt a re-opened OpenFan transport, or refuse it (DEC-260).
///
/// Extracted from `openfan_poll_loop` for the same reason `first_openfan_port`
/// was extracted from `main`: the reconnect arm's two safety steps were
/// reachable only behind five consecutive failures *and* a backoff cycle, so
/// the pre-release review could delete either one with the whole suite green.
/// They are:
///
/// 1. **Identity** (DEC-250/255) — the transport actually adopted is the one
///    verified here, whatever `open` did before returning it. Detection used to
///    probe on its own fd and close it, so the adopted fd had never been
///    verified; the production `open` now hands back the very transport
///    `first_openfan_port` identified (`DC-ae`), and this check still stands so
///    no `open` can skip it. "Openability is not identity" applies hardest here,
///    because this is the path that runs continuously at runtime.
/// 2. **Invalidation** (DEC-256) — the device just re-enumerated, so
///    `FanController`'s per-channel coalescing cache describes a state that may
///    no longer exist. Invalidate *before* the transport goes live, or the next
///    identical command is coalesced into silence.
///
/// They belong together: invalidating only after a *verified* adoption is what
/// keeps an impostor from resetting the real device's write cache.
fn adopt_reconnected_transport<T: SerialTransport + Send + 'static>(
    cache: &StateCache,
    timeout: Duration,
    open: impl FnOnce() -> Option<(String, T)>,
) -> Option<Box<dyn SerialTransport + Send>> {
    let (path, mut rt) = open()?;
    crate::serial::transport::verify_openfan_identity(&mut rt, timeout)
        .map_err(|e| {
            log::warn!(
                "Reconnect: {path} opened but did not identify as an \
                 OpenFanController ({e}) — not adopting it"
            );
        })
        .ok()?;
    cache.invalidate_openfan_writes();
    Some(Box::new(rt))
}

/// Consecutive failed polls before the loop stops polling and starts trying to
/// reconnect instead. Named so the value is pinnable: lowering it diverts the
/// loop into a seconds-long blocking probe on every transient hiccup.
const RECONNECT_THRESHOLD: u32 = 5;

/// Should this over-threshold cycle attempt a reconnect, or skip and wait?
///
/// The loop calls this; so do its tests. It used to be an expression inline in
/// the loop with a *copy* of it in the test module, and the copy had drifted
/// into asserting the opposite of production for `backoff == 0` (DEC-266). A
/// mirror that can disagree with the thing it mirrors is worse than no test.
///
/// A zero window means "no backoff" — attempt every cycle. Written as a guard
/// rather than falling into `is_multiple_of(0)`. Unreachable from the loop's own
/// arithmetic today (backoff starts at 1 and only doubles), but load-bearing if
/// that changes, and the safe direction is to retry rather than to strand a
/// reconnectable controller forever.
fn attempts_reconnect_this_cycle(consecutive_errors: u32, threshold: u32, backoff: u32) -> bool {
    let cycle = consecutive_errors.saturating_sub(threshold);
    let skip_cycles = backoff.min(30);
    skip_cycles == 0 || cycle.is_multiple_of(skip_cycles)
}

/// Does a completed poll attempt count toward the reconnect threshold?
///
/// DEC-265: a panicked blocking task counts, like any other failed poll. It did
/// not before, so the one failure mode that never self-heals — the task dying
/// every tick — was also the one that could never reach the threshold and
/// prompt the reconnect that might have fixed it.
///
/// All three outcomes route through this single rule so a newly added one
/// cannot quietly opt out of the failure count the way the panic arm did.
fn poll_attempt_failed<T>(
    result: &Result<Result<T, crate::error::SerialError>, tokio::task::JoinError>,
) -> bool {
    !matches!(result, Ok(Ok(_)))
}

/// Poll the OpenFanController for per-channel RPM at `interval`, reconnecting
/// when the device stops answering.
///
/// Sends `ReadAllRpm` every `interval` and pushes fan state into the cache.
/// Runs until `shutdown` flips. Serial I/O is blocking, so each poll and each
/// reconnect attempt runs on the blocking pool.
///
/// Reconnect is not a separate task: after [`RECONNECT_THRESHOLD`] consecutive
/// failures the loop stops polling and starts attempting adoption instead, with
/// a doubling backoff capped at 30 cycles. The backoff is a count of loop
/// cycles, not of seconds (`attempts_reconnect_this_cycle`), so it reads as
/// 1 s..30 s only at the default 1000 ms `polling.poll_interval_ms` and is
/// proportionally shorter wherever that has been lowered (`OFN-aj`). A
/// candidate must pass the DEC-250
/// identity probe before it is adopted — an openable port that is not an
/// OpenFanController is worse than no port, because every subsequent write
/// silently goes somewhere else.
///
/// Which candidates an attempt may open is `survey`'s decision
/// ([`ReconnectSurvey`](crate::serial::adoption::ReconnectSurvey), `DC-ae`): the
/// configured port, the node the controller was adopted on while it is still
/// that node, and nodes that appeared since the survey began (every attempt for
/// their first minute, then once per five). Every other
/// tty is left closed — opening one asserts DTR and resets Arduino-class
/// boards, and this path runs for as long as the controller stays gone. The
/// caller seeds the survey with the candidate list its adoption was made from.
///
/// Spawned either when a controller is adopted at startup (`main.rs`) or when
/// one is adopted later by `POST /fans/openfan/rescan` (DEC-265,
/// `api::handlers::openfan`). Exactly one loop exists per adopted controller:
/// the slot is written once and never replaced — the rescan installs only under
/// the same write guard it checks (DEC-266), so two racing rescans cannot each
/// start a loop, and neither can replace a controller the engine is already
/// writing through. Until *some* controller is
/// adopted there is no OpenFan backend at all, which also costs the thermal
/// emergency its OpenFan leg.
///
/// (This block was lost once in `419025d`, which moved the reconnect helper out
/// and left the loop bare, and again in DEC-266, where it ended up attached to
/// the constant below it and silently documented a `u32`. A third copy of its
/// summary then sat on `adopt_reconnected_transport` until `OFN-an`. Keep it on
/// the fn — `every_poll_loop_fn_carries_its_own_doc_summary` now checks.)
pub async fn openfan_poll_loop(
    cache: Arc<StateCache>,
    transport: Arc<parking_lot::Mutex<Box<dyn SerialTransport + Send>>>,
    timeout: Duration,
    interval: Duration,
    shutdown: watch::Receiver<bool>,
    survey: crate::serial::adoption::ReconnectSurvey,
    loans: crate::serial::port_loan::LoanReceiver,
) {
    use crate::serial::adoption::node_id;

    // DEC-266: the real reconnect probe, injected. Everything else lives in
    // `openfan_poll_loop_with`, which is the same code the daemon runs — so a
    // test can drive the actual loop instead of a copy of its arithmetic. Before
    // this split the loop had never been executed by any test ("driving the real
    // loop needs a serial device"), and that is exactly how the panic-counting
    // fix came to be pinned at its helper but not at its call site.
    //
    // `DC-ae`: which ports an attempt may open is the survey's decision — it used
    // to be `auto_detect_port`, which opened every tty on every attempt. The loop
    // runs one probe at a time, so the lock is never contended.
    let survey = Arc::new(parking_lot::Mutex::new(survey));
    // DEC-481: a firmware update hands back a port opened on whatever node the
    // board re-enumerated as, so the survey is re-seeded for that node exactly as
    // a reconnect re-seeds it.
    let reseed_survey = survey.clone();
    openfan_poll_loop_with(
        cache,
        transport,
        timeout,
        interval,
        shutdown,
        move |c, t| {
            reconnect_via_survey(
                c,
                t,
                &survey,
                crate::serial::real_transport::enumerate_serial_candidates,
                node_id,
                |p| crate::serial::real_transport::RealSerialTransport::open(p, t),
                std::time::Instant::now(),
            )
        },
        loans,
        move |path: &str| {
            let mut s = reseed_survey.lock();
            let configured = s.configured().map(str::to_string);
            let candidates = crate::serial::real_transport::enumerate_serial_candidates();
            *s = crate::serial::adoption::ReconnectSurvey::new(
                configured,
                path,
                &candidates,
                node_id,
            );
        },
    )
    .await;
}

/// One reconnect attempt: plan with the survey, open and identify, and on
/// success re-seed the survey for the controller just adopted (`DC-ae`).
///
/// The I/O and the clock are injected (`enumerate` lists without opening,
/// `observe` stats, `open` opens, `now` is the attempt's time) so the production
/// composition — which ports reach `open`, in what order, and that a success
/// moves the survey on — is testable without a serial device.
fn reconnect_via_survey<T: SerialTransport + Send + 'static>(
    cache: &StateCache,
    timeout: Duration,
    survey: &parking_lot::Mutex<crate::serial::adoption::ReconnectSurvey>,
    enumerate: impl FnOnce() -> Vec<String>,
    observe: impl Fn(&str) -> Option<crate::serial::adoption::NodeId>,
    open: impl FnMut(&str) -> Result<T, crate::error::SerialError>,
    now: std::time::Instant,
) -> Option<Box<dyn SerialTransport + Send>> {
    let mut s = survey.lock();
    let candidates = enumerate();
    let plan = s.plan(&candidates, &observe, now);
    let configured = s.configured().map(str::to_string);
    let mut chosen: Option<String> = None;
    let adopted = adopt_reconnected_transport(cache, timeout, || {
        let found = crate::serial::adoption::first_openfan_port(
            &plan,
            configured.as_deref(),
            timeout,
            open,
            // DEC-484: the evidence that tells a silent OpenFAN board apart.
            |p| {
                if let Some(node) = observe(p) {
                    cache.record_openfan_unanswered(p, node);
                }
            },
        )?;
        chosen = Some(found.0.clone());
        Some(found)
    })?;
    if let Some(path) = chosen {
        log::info!("OpenFan Controller re-found on {path}");
        cache.set_openfan_port(&path);
        *s = crate::serial::adoption::ReconnectSurvey::new(configured, &path, &candidates, observe);
    }
    Some(adopted)
}

/// Close the adopted controller's port so a reconnect attempt can re-open its
/// node (`DC-ct`).
///
/// serialport opens with an exclusive `flock` (`posix/tty.rs`), which root does
/// not bypass, so while this descriptor lives every re-open of the same node
/// fails, and a controller that stopped answering without leaving the bus could
/// never be re-adopted. Closing it does not reset an OpenFanController: its
/// firmware has no DTR handler, and its fans keep their duty.
///
/// The placeholder goes into the slot under the lock, and the old port is closed
/// after the lock is released, so `FanController` is never kept waiting on a close.
/// Queued output is discarded first, or the kernel's last close can wait up to
/// 30 s for a controller that is not reading to drain it. Blocking: call it on
/// the blocking pool.
fn release_adopted_port(transport: &parking_lot::Mutex<Box<dyn SerialTransport + Send>>) {
    let mut old = std::mem::replace(
        &mut *transport.lock(),
        Box::new(crate::serial::transport::DisconnectedTransport),
    );
    old.discard_pending_output();
    drop(old);
}

/// The poll loop proper, with the reconnect probe as a parameter.
///
/// `reconnect` runs on the blocking pool and returns a replacement transport, or
/// `None` if nothing suitable was found. It must perform the DEC-250 identity
/// handshake itself — the production closure does so via
/// [`adopt_reconnected_transport`].
///
/// `loans` carries a firmware update's requests for the port, and `reseed`
/// (blocking pool) re-seeds the reconnect survey for the node a port is handed
/// back on (DEC-481, [`crate::serial::port_loan`]). The loop answers a request
/// only between polls, and lends only while its last poll succeeded.
// Eight: the six the loop always took, plus the two halves of DEC-481's lending.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn openfan_poll_loop_with<F, G>(
    cache: Arc<StateCache>,
    transport: Arc<parking_lot::Mutex<Box<dyn SerialTransport + Send>>>,
    timeout: Duration,
    interval: Duration,
    mut shutdown: watch::Receiver<bool>,
    reconnect: F,
    mut loans: crate::serial::port_loan::LoanReceiver,
    reseed: G,
) where
    F: Fn(&Arc<StateCache>, Duration) -> Option<Box<dyn SerialTransport + Send>>
        + Send
        + Sync
        + Clone
        + 'static,
    G: Fn(&str) + Send + Sync + Clone + 'static,
{
    use crate::health::state::OpenFanLink;
    use crate::serial::port_loan::LoanEnd;

    // `OFAN-a`: this loop owns the interval, so it publishes it — a calibration
    // derives its shortest hold from it (the DEC-267 pattern).
    cache.set_openfan_poll_interval_ms(interval.as_millis() as u64);
    // DEC-481: the loop is spawned only for a controller that has just passed
    // the identity handshake, so it starts connected.
    cache.set_openfan_link(OpenFanLink::Connected);
    let mut tick = tokio::time::interval(interval);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut consecutive_errors: u32 = 0;
    let reconnect_threshold: u32 = RECONNECT_THRESHOLD;
    let mut reconnect_backoff: u32 = 1;
    // `DC-ct`: whether this drop's first attempt has already closed the adopted
    // port. Cleared by each adoption, so a controller that wedges again is
    // closed again.
    let mut adopted_port_released = false;
    // OFS-b: edge state for the short-frame log, so an incomplete frame is
    // reported once rather than at 1 Hz for as long as it persists.
    let mut short_frame_logged = false;

    loop {
        let loan_request = tokio::select! {
            // [SAFETY] DEC-272 round 2 — same reasoning as the hwmon loop above.
            // This leg also awaits a `spawn_blocking` reconnect/probe, so it too
            // can arrive at the select with an overdue tick AND a set stop flag
            // and pick between them at random. Bounded here by
            // `shutdown_sequence`'s per-task timeout rather than unbounded, so
            // the cost is one timeout of SIGTERM latency — still worth removing.
            biased;
            _ = shutdown.changed() => {
                log::info!("openfan poll loop shutting down");
                return;
            }
            // DEC-481: a firmware update borrowing the port. Reached only here,
            // between polls, so no poll or reconnect of this loop is in flight.
            Some(request) = loans.recv() => Some(request),
            _ = tick.tick() => None,
        };

        if let Some(request) = loan_request {
            // [SAFETY] DEC-481: while the port is out `lend` does not return, so
            // the loop sends no polls, counts no failures, and neither releases
            // nor reopens anything. Lent only while the last poll succeeded.
            let connected = consecutive_errors == 0;
            match crate::serial::port_loan::lend(&transport, request, connected, &mut shutdown)
                .await
            {
                LoanEnd::Shutdown => {
                    log::info!("openfan poll loop shutting down");
                    return;
                }
                LoanEnd::Refused | LoanEnd::Abandoned => {}
                LoanEnd::Returned { path, settled } => {
                    // [SAFETY] DEC-256: the board may have restarted while the
                    // port was out — into its firmware rather than its
                    // bootloader, too, which no stage of the update marks —
                    // so its channels may not hold what the controller last
                    // sent. Invalidated before `settled` lifts the write
                    // suspension, or the next identical duty (the engine's
                    // 100 % after the park) is coalesced away.
                    cache.invalidate_openfan_writes();
                    let reseed = reseed.clone();
                    let node = path.clone();
                    if let Err(e) = tokio::task::spawn_blocking(move || reseed(&node)).await {
                        log::error!(
                            "openfan poll loop: re-seeding the reconnect search failed: {e}"
                        );
                    }
                    cache.set_openfan_port(&path);
                    consecutive_errors = 0;
                    reconnect_backoff = 1;
                    adopted_port_released = false;
                    cache.set_openfan_link(OpenFanLink::Connected);
                    let _ = settled.send(());
                }
                LoanEnd::Lost { settled } => {
                    // The slot already holds the disconnected placeholder, so the
                    // first reconnect attempt has no port of ours to close.
                    adopted_port_released = true;
                    consecutive_errors = reconnect_threshold;
                    reconnect_backoff = 1;
                    cache.set_openfan_link(OpenFanLink::Reconnecting);
                    let _ = settled.send(());
                }
            }
            continue;
        }

        // If too many consecutive errors, attempt reconnect instead of polling
        if consecutive_errors >= reconnect_threshold {
            if !attempts_reconnect_this_cycle(
                consecutive_errors,
                reconnect_threshold,
                reconnect_backoff,
            ) {
                consecutive_errors += 1;
                continue;
            }

            let t = timeout;
            let c = cache.clone();
            let probe = reconnect.clone();
            // `DC-ct`: the first attempt closes the adopted port before it probes,
            // or the probe's re-open of that node meets the old descriptor's
            // `flock`. On the blocking pool with the probe, because the close can
            // block.
            let release = (!adopted_port_released).then(|| transport.clone());
            adopted_port_released = true;
            let reconnect_result = tokio::task::spawn_blocking(move || {
                if let Some(slot) = release {
                    release_adopted_port(&slot);
                }
                probe(&c, t)
            })
            .await;

            match reconnect_result {
                Ok(Some(new_transport)) => {
                    let mut guard = transport.lock();
                    *guard = new_transport;
                    drop(guard);
                    adopted_port_released = false;
                    consecutive_errors = 0;
                    reconnect_backoff = 1;
                    cache.set_openfan_link(OpenFanLink::Connected);
                    log::info!("OpenFan Controller reconnected");
                    continue;
                }
                _ => {
                    reconnect_backoff = (reconnect_backoff * 2).min(30);
                    consecutive_errors += 1;
                    if consecutive_errors == reconnect_threshold + 1 {
                        log::warn!("OpenFan Controller disconnected — entering reconnect mode");
                    }
                    continue;
                }
            }
        }

        // `OFAN-a`: numbered before the read is even queued, so a calibration
        // that read the count after its write can tell this poll's tach from
        // one read after the write landed.
        let seq = cache.begin_openfan_poll();
        // Serial I/O is blocking — run on blocking pool
        let transport = transport.clone();
        let result = tokio::task::spawn_blocking(move || {
            let mut guard = transport.lock();
            send_command(&mut **guard, &Command::ReadAllRpm, timeout)
        })
        .await;

        // DEC-265/266: one accounting rule for every outcome, applied before the
        // match so no arm can forget it (the panic arm used to).
        if poll_attempt_failed(&result) {
            consecutive_errors += 1;
        } else {
            consecutive_errors = 0;
            reconnect_backoff = 1;
        }
        // DEC-481: what this poll says about the link, from the same count.
        cache.set_openfan_link(if consecutive_errors == 0 {
            OpenFanLink::Connected
        } else if consecutive_errors >= reconnect_threshold {
            OpenFanLink::Reconnecting
        } else {
            OpenFanLink::Unresponsive
        });

        match result {
            Ok(Ok(response)) => {
                let now = Instant::now();
                match response {
                    crate::serial::protocol::Response::Rpm { readings, .. } => {
                        let fans: Vec<OpenFanState> = readings
                            .iter()
                            .map(|r| OpenFanState {
                                channel: r.channel,
                                rpm: r.rpm,
                                // None → update_openfan_fans preserves the
                                // cached value (DEC-146 P3-7). Previously this
                                // loop cloned the entire DaemonState every
                                // second just to copy this one field forward.
                                last_commanded_pwm: None,
                                updated_at: now,
                                rpm_polled: true,
                                poll_seq: seq,
                            })
                            .collect();
                        let count = fans.len();
                        let uncovered = cache.update_openfan_fans(fans);
                        log::debug!("openfan poll: {count} channels updated");
                        // OFS-b: a frame that covers fewer channels than the cache
                        // already knows leaves the rest ageing, and it is NOT an
                        // error — `send_command` returned Ok, so `poll_attempt_failed`
                        // counts it a success and the reconnect ladder is not armed.
                        // That is deliberate (a short frame is not evidence the link
                        // is down, and a reconnect resets Arduino-class boards —
                        // DEC-291 rationed exactly that). Before this there was no
                        // journal evidence of it at all.
                        //
                        // Edge-triggered, like DEC-298's write-stall pair: one line
                        // when coverage breaks and one when it returns, never 1 Hz
                        // for the duration.
                        if uncovered > 0 && !short_frame_logged {
                            log::warn!(
                                "openfan poll returned {count} channels, leaving {uncovered} \
                                 known channel(s) unrefreshed — their readings will age; \
                                 the link is still answering, so no reconnect is attempted"
                            );
                            short_frame_logged = true;
                        } else if uncovered == 0 && short_frame_logged {
                            log::info!("openfan poll is covering every known channel again");
                            short_frame_logged = false;
                        }
                    }
                }
            }
            Ok(Err(e)) => {
                if consecutive_errors <= 3 {
                    log::warn!("openfan poll error: {e}");
                } else if consecutive_errors == 4 {
                    log::warn!("openfan poll error (suppressing until periodic reminder): {e}");
                } else if consecutive_errors.is_multiple_of(60) {
                    log::warn!(
                        "openfan poll error (persistent — {consecutive_errors} consecutive failures): {e}"
                    );
                }
            }
            Err(e) => {
                // Counted above by `poll_attempt_failed` (DEC-265) — this arm
                // only distinguishes a panicked task in the log from a fan that
                // merely refused the read.
                log::error!("openfan poll task panicked: {e}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    /// A lending channel nobody can send on: the loop's loan arm stays idle.
    fn no_loans() -> crate::serial::port_loan::LoanReceiver {
        crate::serial::port_loan::loan_channel().1
    }

    use super::*;
    use std::fs;

    // ── DEC-260: reconnect adoption (identity + cache invalidation) ──

    /// Replays canned lines, so a "device" can be made to answer the identity
    /// probe like an OpenFanController — or like anything else.
    struct ReplayTransport(std::collections::VecDeque<String>);

    impl SerialTransport for ReplayTransport {
        fn write_line(&mut self, _data: &str) -> Result<(), crate::error::SerialError> {
            Ok(())
        }

        fn read_line(&mut self, _timeout: Duration) -> Result<String, crate::error::SerialError> {
            self.0
                .pop_front()
                .ok_or(crate::error::SerialError::Timeout { timeout_ms: 50 })
        }
    }

    fn openfan_replies() -> ReplayTransport {
        ReplayTransport(
            vec![concat!(
                "<00|00:04B0;01:044C;02:0000;03:0000;04:0000;",
                "05:0000;06:0000;07:0000;08:0000;09:0000;>\r\n"
            )
            .to_string()]
            .into(),
        )
    }

    #[test]
    fn a_reconnected_openfan_is_adopted_and_invalidates_the_write_cache() {
        let cache = StateCache::new();
        let before = cache.openfan_write_generation();

        let adopted = adopt_reconnected_transport(&cache, Duration::from_millis(50), || {
            Some(("/dev/ttyACM0".to_string(), openfan_replies()))
        });

        assert!(
            adopted.is_some(),
            "a device that identifies must be adopted"
        );
        assert_ne!(
            cache.openfan_write_generation(),
            before,
            "DEC-256: the re-enumerated device's stale per-channel coalescing cache \
             must be invalidated, or the next identical command is coalesced into silence"
        );
    }

    #[test]
    fn a_reconnected_impostor_is_refused_and_leaves_the_write_cache_alone() {
        // DEC-250/255. The port opens but answers with something that is not an
        // OpenFanController frame — a device swap between probe and open. It must
        // not be adopted, and it must not get to reset the real device's cache.
        let cache = StateCache::new();
        let before = cache.openfan_write_generation();

        let adopted = adopt_reconnected_transport(&cache, Duration::from_millis(50), || {
            Some((
                "/dev/ttyACM0".to_string(),
                ReplayTransport(vec!["I am a 3D printer\r\n".to_string()].into()),
            ))
        });

        assert!(
            adopted.is_none(),
            "openability is not identity — an unverified device must not be adopted"
        );
        assert_eq!(
            cache.openfan_write_generation(),
            before,
            "a refused impostor must not invalidate the real device's write cache"
        );
    }

    // ── `DC-ae`: the reconnect probe opens what the survey plans, and no more ──

    /// An OpenFanController that answers the identity exchange as often as it is
    /// asked — `first_openfan_port` and `adopt_reconnected_transport` each run it.
    fn openfan_answering_twice() -> ReplayTransport {
        let mut t = openfan_replies();
        let again = t.0[0].clone();
        t.0.push_back(again);
        t
    }

    #[test]
    fn a_reconnect_opens_only_what_the_survey_plans_and_follows_the_controller() {
        use crate::serial::adoption::{NodeId, ReconnectSurvey};
        let node = |p: &str| match p {
            "/dev/ttyACM0" => None, // the controller left its node…
            "/dev/ttyACM1" => Some(NodeId { dev: 5, ino: 2 }), // …an Arduino, all along
            "/dev/ttyACM2" => Some(NodeId { dev: 5, ino: 7 }), // …and it came back here
            _ => None,
        };
        let seed = vec!["/dev/ttyACM0".to_string(), "/dev/ttyACM1".to_string()];
        let at_adoption = |p: &str| match p {
            "/dev/ttyACM0" => Some(NodeId { dev: 5, ino: 1 }),
            other => node(other),
        };
        let survey = parking_lot::Mutex::new(ReconnectSurvey::new(
            None,
            "/dev/ttyACM0",
            &seed,
            at_adoption,
        ));
        let enumerate = || vec!["/dev/ttyACM1".to_string(), "/dev/ttyACM2".to_string()];
        let cache = StateCache::new();
        let t0 = std::time::Instant::now();

        let mut opened: Vec<String> = Vec::new();
        let adopted = reconnect_via_survey(
            &cache,
            Duration::from_millis(50),
            &survey,
            enumerate,
            node,
            |p| {
                opened.push(p.to_string());
                Ok(openfan_answering_twice())
            },
            t0,
        );
        assert!(
            adopted.is_some(),
            "the controller on its new node is adopted"
        );
        assert_eq!(
            opened,
            vec!["/dev/ttyACM2"],
            "only the new node may be opened — the Arduino present all along must not be"
        );

        // The survey now follows the controller on ACM2. Once ACM2's new-node
        // window has passed it is still re-opened on EVERY attempt, because it is
        // now the ADOPTED node; a survey left un-seeded would treat it as a new
        // node past its window and open it only once per slow-retry interval.
        let after_window = t0 + crate::serial::adoption::RECONNECT_NEW_NODE_WINDOW;
        for attempt in 0..(crate::serial::adoption::RECONNECT_NEW_NODE_MIN_OPENS + 4) {
            let mut opened: Vec<String> = Vec::new();
            let _ = reconnect_via_survey(
                &cache,
                Duration::from_millis(50),
                &survey,
                enumerate,
                node,
                |p| {
                    opened.push(p.to_string());
                    Err::<ReplayTransport, _>(crate::error::SerialError::Timeout { timeout_ms: 1 })
                },
                after_window + Duration::from_secs(u64::from(attempt)),
            );
            assert_eq!(opened, vec!["/dev/ttyACM2"], "attempt {attempt}");
        }
    }

    /// DEC-484: an attempt that opened the controller's node and had no answer
    /// leaves the evidence a silent board is known by; an attempt that could
    /// not open it proves nothing and leaves none.
    #[test]
    fn a_reconnect_attempt_that_gets_no_answer_records_the_node_it_opened() {
        use crate::serial::adoption::{NodeId, ReconnectSurvey};
        let node = |p: &str| (p == "/dev/ttyACM0").then_some(NodeId { dev: 5, ino: 1 });
        let seed = vec!["/dev/ttyACM0".to_string()];
        let survey =
            parking_lot::Mutex::new(ReconnectSurvey::new(None, "/dev/ttyACM0", &seed, node));
        let enumerate = || vec!["/dev/ttyACM0".to_string()];
        let cache = StateCache::new();
        let now = std::time::Instant::now();

        let mut opened = 0;
        let found = reconnect_via_survey(
            &cache,
            Duration::from_millis(50),
            &survey,
            enumerate,
            node,
            |_| {
                opened += 1;
                Err::<ReplayTransport, _>(crate::error::SerialError::Timeout { timeout_ms: 1 })
            },
            now,
        );
        assert!(found.is_none());
        assert_eq!(opened, 1, "precondition: the node was tried");
        assert!(cache.openfan_unanswered().is_empty());

        let found = reconnect_via_survey(
            &cache,
            Duration::from_millis(50),
            &survey,
            enumerate,
            node,
            |_| Ok(ReplayTransport(Default::default())),
            now,
        );
        assert!(found.is_none());
        assert_eq!(
            cache.openfan_unanswered(),
            [("/dev/ttyACM0".to_string(), NodeId { dev: 5, ino: 1 })]
        );

        // The board answers there again: it is not silent, and the evidence
        // that said so goes with the reconnect.
        let survey =
            parking_lot::Mutex::new(ReconnectSurvey::new(None, "/dev/ttyACM0", &seed, node));
        let found = reconnect_via_survey(
            &cache,
            Duration::from_millis(50),
            &survey,
            enumerate,
            node,
            // Identified twice: by the probe, then by the adoption.
            |_| {
                let mut replies = openfan_replies();
                replies.0.extend(openfan_replies().0);
                Ok(replies)
            },
            now,
        );
        assert!(found.is_some(), "precondition: re-found");
        assert!(cache.openfan_unanswered().is_empty());
    }

    #[test]
    fn a_port_that_will_not_open_is_not_an_adoption() {
        let cache = StateCache::new();
        let before = cache.openfan_write_generation();

        let adopted = adopt_reconnected_transport::<ReplayTransport>(
            &cache,
            Duration::from_millis(50),
            || None,
        );

        assert!(adopted.is_none());
        assert_eq!(cache.openfan_write_generation(), before);
    }

    // ── `DC-ct`: the adopted port is closed before its node is re-probed ──

    /// The controller's device node, standing in for the kernel: serialport's
    /// exclusive `flock` is held for as long as a port opened on it lives, and a
    /// second open fails meanwhile. `events` records what happened to it, in order.
    #[derive(Default)]
    struct Node {
        locked: std::sync::atomic::AtomicBool,
        events: parking_lot::Mutex<Vec<&'static str>>,
    }

    impl Node {
        fn log(&self, e: &'static str) {
            self.events.lock().push(e);
        }
        fn is_locked(&self) -> bool {
            self.locked.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    /// A port open on `Node` whose controller has stopped answering: writes go
    /// out, no reply ever comes back.
    struct WedgedPort(Arc<Node>);

    impl WedgedPort {
        fn open(node: &Arc<Node>) -> Self {
            node.locked.store(true, std::sync::atomic::Ordering::SeqCst);
            Self(node.clone())
        }
    }

    impl SerialTransport for WedgedPort {
        fn write_line(&mut self, _data: &str) -> Result<(), crate::error::SerialError> {
            Ok(())
        }
        fn read_line(&mut self, _t: Duration) -> Result<String, crate::error::SerialError> {
            Err(crate::error::SerialError::Timeout { timeout_ms: 1 })
        }
        fn discard_pending_output(&mut self) {
            self.0.log("discard");
        }
    }

    impl Drop for WedgedPort {
        fn drop(&mut self) {
            self.0.log("close");
            self.0
                .locked
                .store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// A port on a controller that answers every `ReadAllRpm`, counting the polls.
    struct AnsweringPort(Arc<std::sync::atomic::AtomicU32>);

    impl SerialTransport for AnsweringPort {
        fn write_line(&mut self, _data: &str) -> Result<(), crate::error::SerialError> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
        fn read_line(&mut self, _t: Duration) -> Result<String, crate::error::SerialError> {
            Ok(openfan_replies().0[0].clone())
        }
    }

    /// A port that answers every `ReadAllRpm` and records, as each read goes
    /// out on the wire, how many polls the cache says have started.
    struct NumberedPort {
        cache: Arc<StateCache>,
        seen: Arc<parking_lot::Mutex<Vec<u64>>>,
    }

    impl SerialTransport for NumberedPort {
        fn write_line(&mut self, _data: &str) -> Result<(), crate::error::SerialError> {
            self.seen.lock().push(self.cache.openfan_polls_started());
            Ok(())
        }
        fn read_line(&mut self, _t: Duration) -> Result<String, crate::error::SerialError> {
            Ok(openfan_replies().0[0].clone())
        }
    }

    /// `OFAN-a`: the real loop numbers each poll BEFORE its read reaches the
    /// wire, its readings carry that number, and it publishes its interval.
    #[tokio::test]
    async fn each_openfan_poll_is_numbered_before_its_read_and_its_readings_carry_it() {
        let cache = Arc::new(StateCache::new());
        let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let slot: Slot = Arc::new(parking_lot::Mutex::new(Box::new(NumberedPort {
            cache: cache.clone(),
            seen: seen.clone(),
        })));
        let interval = Duration::from_millis(7);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let handle = tokio::spawn(openfan_poll_loop_with(
            cache.clone(),
            slot,
            Duration::from_millis(1),
            interval,
            shutdown_rx,
            |_: &Arc<StateCache>, _: Duration| None,
            no_loans(),
            |_: &str| {},
        ));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while seen.lock().len() < 3 && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let _ = shutdown_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;

        let seen = seen.lock().clone();
        assert!(seen.len() >= 3, "precondition: the loop polled: {seen:?}");
        assert_eq!(
            seen,
            (1..=seen.len() as u64).collect::<Vec<_>>(),
            "each read goes out already numbered"
        );
        let cached = cache.read_with(|s| s.openfan_fans.get(&0).map(|f| f.poll_seq));
        assert_eq!(cached, seen.last().copied(), "the last read's number");
        assert_eq!(cache.openfan_poll_interval(), interval);
    }

    type Slot = Arc<parking_lot::Mutex<Box<dyn SerialTransport + Send>>>;

    /// Run the REAL loop over `slot` with `reconnect` as its probe until `done`
    /// holds or 5 s pass, then stop it. Returns whether `done` held.
    async fn run_loop_until<F>(slot: Slot, reconnect: F, done: impl Fn() -> bool) -> bool
    where
        F: Fn(&Arc<StateCache>, Duration) -> Option<Box<dyn SerialTransport + Send>>
            + Send
            + Sync
            + Clone
            + 'static,
    {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let handle = tokio::spawn(openfan_poll_loop_with(
            Arc::new(StateCache::new()),
            slot,
            Duration::from_millis(1),
            Duration::from_millis(1),
            shutdown_rx,
            reconnect,
            no_loans(),
            |_: &str| {},
        ));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !done() && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let reached = done();
        let _ = shutdown_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
        reached
    }

    #[tokio::test]
    async fn a_controller_wedged_on_its_own_node_is_re_adopted_once_its_port_is_closed() {
        // The defect: the probe re-opened the adopted node while the slot still
        // held the old port, the exclusive lock refused it on every attempt, and
        // a controller that stopped answering without leaving the bus was never
        // recovered without a restart. Here it answers again as soon as it is
        // re-opened.
        let node = Arc::new(Node::default());
        let slot: Slot = Arc::new(parking_lot::Mutex::new(Box::new(WedgedPort::open(&node))));
        let polls = Arc::new(std::sync::atomic::AtomicU32::new(0));

        let (n, p) = (node.clone(), polls.clone());
        let reached = run_loop_until(
            slot,
            move |_c, _t| {
                n.log("probe");
                if n.is_locked() {
                    return None; // EWOULDBLOCK from the old descriptor's flock
                }
                Some(Box::new(AnsweringPort(p.clone())) as Box<dyn SerialTransport + Send>)
            },
            || polls.load(std::sync::atomic::Ordering::SeqCst) > 0,
        )
        .await;

        let events = node.events.lock().clone();
        assert!(
            reached,
            "the controller was never re-adopted on its own node — every probe met \
             the old port's lock: {events:?}"
        );
        assert_eq!(
            &events[..events.len().min(3)],
            ["discard", "close", "probe"],
            "the old port's queued output must be discarded, then the port closed, \
             BEFORE the first probe — a close left to the end, or one that drains, \
             leaves the probe to meet the lock: {events:?}"
        );
    }

    #[tokio::test]
    async fn a_controller_that_wedges_again_after_re_adoption_is_closed_again() {
        // The release is once per drop, so it must re-arm at each adoption. The
        // first re-open comes back wedged as well; only the second answers.
        let node = Arc::new(Node::default());
        let slot: Slot = Arc::new(parking_lot::Mutex::new(Box::new(WedgedPort::open(&node))));
        let polls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let opens = Arc::new(std::sync::atomic::AtomicU32::new(0));

        let (n, p, o) = (node.clone(), polls.clone(), opens.clone());
        let reached = run_loop_until(
            slot,
            move |_c, _t| {
                if n.is_locked() {
                    return None;
                }
                let port: Box<dyn SerialTransport + Send> =
                    if o.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                        Box::new(WedgedPort::open(&n))
                    } else {
                        Box::new(AnsweringPort(p.clone()))
                    };
                Some(port)
            },
            || polls.load(std::sync::atomic::Ordering::SeqCst) > 0,
        )
        .await;

        assert!(
            opens.load(std::sync::atomic::Ordering::SeqCst) >= 1,
            "precondition: the first re-open never happened"
        );
        assert!(
            reached,
            "the re-adopted port was never closed when it wedged too, so its node \
             stayed locked: {:?}",
            node.events.lock()
        );
    }

    #[tokio::test]
    async fn while_reconnecting_the_slot_refuses_writes_at_once() {
        // `FanController` writes through the same slot. Once the old port is
        // closed the slot must fail every write — never report one landed — and
        // must not hold the dead port, whose writes wait out the serial timeout.
        let node = Arc::new(Node::default());
        let slot: Slot = Arc::new(parking_lot::Mutex::new(Box::new(WedgedPort::open(&node))));
        let probes = Arc::new(std::sync::atomic::AtomicU32::new(0));

        let pr = probes.clone();
        let reached = run_loop_until(
            slot.clone(),
            move |_c, _t| {
                pr.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                None // the controller never comes back
            },
            || probes.load(std::sync::atomic::Ordering::SeqCst) > 0,
        )
        .await;
        assert!(
            reached,
            "precondition: the loop never attempted a reconnect"
        );

        let err = send_command(
            &mut **slot.lock(),
            &Command::ReadAllRpm,
            Duration::from_millis(1),
        )
        .expect_err("a write while reconnecting must fail");
        assert!(
            err.to_string().contains("disconnected"),
            "the slot still holds the old port (it answered `{err}`), not the \
             disconnected placeholder"
        );
    }

    // ── DEC-481: lending the port to a firmware update ───────────────

    /// A port on a controller that answers `ReadAllRpm` — or, while `failing`,
    /// never answers — counting every frame written to it.
    struct LendablePort {
        frames: Arc<std::sync::atomic::AtomicU32>,
        failing: Arc<std::sync::atomic::AtomicBool>,
    }

    impl LendablePort {
        fn boxed(
            frames: &Arc<std::sync::atomic::AtomicU32>,
            failing: &Arc<std::sync::atomic::AtomicBool>,
        ) -> Box<dyn SerialTransport + Send> {
            Box::new(Self {
                frames: frames.clone(),
                failing: failing.clone(),
            })
        }
    }

    impl SerialTransport for LendablePort {
        fn write_line(&mut self, _data: &str) -> Result<(), crate::error::SerialError> {
            self.frames
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
        fn read_line(&mut self, _t: Duration) -> Result<String, crate::error::SerialError> {
            if self.failing.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(crate::error::SerialError::Timeout { timeout_ms: 1 });
            }
            Ok(openfan_replies().0[0].clone())
        }
    }

    async fn wait_for(what: &str, done: impl Fn() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for {what}"
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    fn count(n: &Arc<std::sync::atomic::AtomicU32>) -> u32 {
        n.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// [SAFETY] DEC-481. While a firmware update holds the port, the loop must
    /// not poll it, must not decide the link is down and reconnect — which would
    /// close and replace whatever is in the slot and reopen the node the update
    /// is driving — and must install exactly what comes back, once. Observed at
    /// every sample across the whole window, not only at its end.
    #[tokio::test]
    async fn a_lent_port_stops_every_poll_and_reconnect_until_it_comes_back_once() {
        use crate::serial::port_loan::{borrow, loan_channel, LoanReturn};
        let cache = Arc::new(StateCache::new());
        let (first, failing) = (Arc::default(), Arc::default());
        let slot: Slot = Arc::new(parking_lot::Mutex::new(LendablePort::boxed(
            &first, &failing,
        )));
        let probes = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let reseeded = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
        let (lender, loans) = loan_channel();
        let (stop, stop_rx) = watch::channel(false);
        let (pr, rs) = (probes.clone(), reseeded.clone());
        let handle = tokio::spawn(openfan_poll_loop_with(
            cache.clone(),
            slot.clone(),
            Duration::from_millis(1),
            Duration::from_millis(1),
            stop_rx,
            move |_: &Arc<StateCache>, _: Duration| {
                pr.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                None
            },
            loans,
            move |path: &str| rs.lock().push(path.to_string()),
        ));
        wait_for("the first polls", || count(&first) > 3).await;

        let Ok(loan) = borrow(&lender, Duration::from_secs(2)).await else {
            panic!("a connected loop lends its port");
        };
        let (frames_at_loan, polls_at_loan) = (count(&first), cache.openfan_polls_started());
        let mut samples = 0;
        let until = std::time::Instant::now() + Duration::from_millis(200);
        while std::time::Instant::now() < until {
            assert_eq!(
                count(&first),
                frames_at_loan,
                "the lent port is the borrower's alone"
            );
            assert_eq!(
                cache.openfan_polls_started(),
                polls_at_loan,
                "no poll begins while the port is out"
            );
            assert_eq!(count(&probes), 0, "no reconnect while the port is out");
            let err = send_command(
                &mut **slot.lock(),
                &Command::ReadAllRpm,
                Duration::from_millis(1),
            )
            .expect_err("the slot holds the placeholder");
            assert!(err.to_string().contains("firmware update"), "{err}");
            samples += 1;
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert!(
            samples >= 20,
            "precondition: the window was observed ({samples} samples)"
        );

        // The update hands back a port it opened itself.
        let second = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let back = LendablePort::boxed(&second, &Arc::default());
        let settled = loan
            .handle
            .give_back(
                LoanReturn::Port {
                    transport: back,
                    path: "/dev/ttyACM9".into(),
                },
                Duration::from_secs(2),
            )
            .await;
        assert!(settled, "the loop settles the hand-back");
        assert_eq!(cache.openfan_port().as_deref(), Some("/dev/ttyACM9"));
        assert_eq!(
            *reseeded.lock(),
            vec!["/dev/ttyACM9".to_string()],
            "re-seeded once"
        );
        assert_eq!(
            cache.openfan_link(),
            Some(crate::health::state::OpenFanLink::Connected)
        );
        wait_for("polls on the returned port", || count(&second) > 3).await;
        assert_eq!(
            count(&first),
            frames_at_loan,
            "the old port is never written again"
        );
        assert_eq!(count(&probes), 0);
        drop(loan.transport);

        let _ = stop.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
    }

    /// DEC-481: lent only while the last poll succeeded. A failing link — still
    /// retrying, or already searching — is refused, and refusing touches nothing.
    #[tokio::test]
    async fn a_loan_is_refused_while_the_link_is_failing() {
        use crate::serial::port_loan::{borrow, loan_channel, LoanRefusal, LoanReturn};
        let cache = Arc::new(StateCache::new());
        let (frames, failing) = (
            Arc::default(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let slot: Slot = Arc::new(parking_lot::Mutex::new(LendablePort::boxed(
            &frames, &failing,
        )));
        let (lender, loans) = loan_channel();
        let (stop, stop_rx) = watch::channel(false);
        let (f, fl) = (frames.clone(), failing.clone());
        let handle = tokio::spawn(openfan_poll_loop_with(
            cache.clone(),
            slot.clone(),
            Duration::from_millis(1),
            Duration::from_millis(1),
            stop_rx,
            move |_: &Arc<StateCache>, _: Duration| {
                (!fl.load(std::sync::atomic::Ordering::SeqCst))
                    .then(|| LendablePort::boxed(&f, &fl))
            },
            loans,
            |_: &str| {},
        ));
        wait_for("the first polls", || count(&frames) > 3).await;

        failing.store(true, std::sync::atomic::Ordering::SeqCst);
        let c = cache.clone();
        wait_for("the link to fail", || {
            c.openfan_link() != Some(crate::health::state::OpenFanLink::Connected)
        })
        .await;
        let refused = borrow(&lender, Duration::from_secs(2)).await;
        assert!(
            matches!(refused, Err(LoanRefusal::NotConnected)),
            "a failing link is not lent"
        );
        let err = send_command(
            &mut **slot.lock(),
            &Command::ReadAllRpm,
            Duration::from_millis(1),
        )
        .expect_err("still failing");
        assert!(
            !err.to_string().contains("firmware update"),
            "a refusal installs no placeholder: {err}"
        );

        // Once it answers again, it lends; nothing back means reconnecting.
        failing.store(false, std::sync::atomic::Ordering::SeqCst);
        wait_for("the link to recover", || {
            c.openfan_link() == Some(crate::health::state::OpenFanLink::Connected)
        })
        .await;
        let Ok(loan) = borrow(&lender, Duration::from_secs(2)).await else {
            panic!("a connected loop lends its port");
        };
        drop(loan.transport);
        assert!(
            loan.handle
                .give_back(LoanReturn::Nothing, Duration::from_secs(2))
                .await
        );
        assert_ne!(
            cache.openfan_link(),
            Some(crate::health::state::OpenFanLink::Connected),
            "nothing back is a lost controller"
        );
        wait_for("the reconnect", || {
            c.openfan_link() == Some(crate::health::state::OpenFanLink::Connected)
        })
        .await;

        let _ = stop.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
    }

    /// DEC-481: a loan asked for while a reconnect probe is in flight waits for
    /// the loop — the request is answered only at its select — and a borrower
    /// that gave up meanwhile costs nothing: the loop puts the port straight
    /// back, so the slot never ends holding the placeholder.
    #[tokio::test]
    async fn a_loan_asked_for_mid_reconnect_never_splits_the_port() {
        use crate::serial::port_loan::{borrow, loan_channel, LoanRefusal};
        let cache = Arc::new(StateCache::new());
        let (frames, failing) = (
            Arc::default(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let slot: Slot = Arc::new(parking_lot::Mutex::new(LendablePort::boxed(
            &frames, &failing,
        )));
        let entered = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let after = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let (lender, loans) = loan_channel();
        let (stop, stop_rx) = watch::channel(false);
        let (e, r, a) = (entered.clone(), release.clone(), after.clone());
        let handle = tokio::spawn(openfan_poll_loop_with(
            cache.clone(),
            slot.clone(),
            Duration::from_millis(1),
            Duration::from_millis(1),
            stop_rx,
            move |_: &Arc<StateCache>, _: Duration| {
                e.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                // A wedge with its own deadline (rust.md).
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                while !r.load(std::sync::atomic::Ordering::SeqCst)
                    && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Some(LendablePort::boxed(&a, &Arc::default()))
            },
            loans,
            |_: &str| {},
        ));
        wait_for("the first polls", || count(&frames) > 3).await;
        failing.store(true, std::sync::atomic::Ordering::SeqCst);
        wait_for("the reconnect probe", || count(&entered) == 1).await;

        let gave_up = borrow(&lender, Duration::from_millis(200)).await;
        assert!(
            matches!(gave_up, Err(LoanRefusal::Timeout)),
            "a loop inside a probe answers nothing"
        );
        release.store(true, std::sync::atomic::Ordering::SeqCst);
        wait_for("polls on the reconnected port", || count(&after) > 5).await;
        assert_eq!(count(&entered), 1, "one probe was enough");
        send_command(
            &mut **slot.lock(),
            &Command::ReadAllRpm,
            Duration::from_millis(1),
        )
        .expect("the slot holds the reconnected port, not the placeholder");
        let Ok(loan) = borrow(&lender, Duration::from_secs(2)).await else {
            panic!("and it lends again");
        };
        drop(loan);

        let _ = stop.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
    }

    // ── DEC-133: sensor descriptor cache ─────────────────────────────

    /// Write a fake k10temp device (CpuTemp) into the tempdir sysfs root.
    fn write_k10temp(root: &std::path::Path, temp_c: f64) {
        let dir = root.join("hwmon0");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("name"), "k10temp\n").unwrap();
        fs::write(
            dir.join("temp1_input"),
            format!("{}\n", (temp_c * 1000.0) as i64),
        )
        .unwrap();
        fs::write(dir.join("temp1_label"), "Tctl\n").unwrap();
    }

    /// Write a fake Super-I/O board sensor (MbTemp) into the tempdir sysfs root.
    fn write_board_temp(root: &std::path::Path, temp_c: f64) {
        let dir = root.join("hwmon7");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("name"), "nct6776\n").unwrap();
        fs::write(
            dir.join("temp1_input"),
            format!("{}\n", (temp_c * 1000.0) as i64),
        )
        .unwrap();
        fs::write(dir.join("temp1_label"), "SYSTIN\n").unwrap();
    }

    /// Write a fake nvme device (non-CPU) into the tempdir sysfs root.
    fn write_nvme(root: &std::path::Path) {
        let dir = root.join("hwmon1");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("name"), "nvme\n").unwrap();
        fs::write(dir.join("temp1_input"), "38000\n").unwrap();
        fs::write(dir.join("temp1_label"), "Composite\n").unwrap();
    }

    /// Write a chip whose `temp1_input` exists (so discovery creates a
    /// descriptor) but holds unparseable data, so every value-read fails while
    /// the sysfs node persists — the present-but-unreadable shape of an `ath12k`
    /// WiFi temp with the radio off (DEC-193).
    fn write_unreadable_chip(root: &std::path::Path, dir: &str, chip: &str) {
        let d = root.join(dir);
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("name"), format!("{chip}\n")).unwrap();
        fs::write(d.join("temp1_input"), "garbage\n").unwrap();
    }

    /// Write a fake NZXT Kraken (z53) into the tempdir sysfs root: a single
    /// `temp1` = coolant (no label needed — chip name classifies it).
    fn write_kraken(root: &std::path::Path, coolant_c: f64) {
        let dir = root.join("hwmon2");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("name"), "z53\n").unwrap();
        fs::write(
            dir.join("temp1_input"),
            format!("{}\n", (coolant_c * 1000.0) as i64),
        )
        .unwrap();
    }

    fn cached_temp(label: &str, kind: SensorKind, value_c: f64) -> CachedSensorReading {
        CachedSensorReading {
            id: format!("hwmon:test:{label}"),
            kind,
            label: label.to_string(),
            value_c,
            source: DeviceLabel::Hwmon,
            updated_at: Instant::now(),
            rate_c_per_s: None,
            session_min_c: None,
            session_max_c: None,
            chip_name: "z53".to_string(),
            temp_type: None,
            thresholds: None,
        }
    }

    #[test]
    fn derive_aio_state_none_without_coolant() {
        let now = Instant::now();
        let sensors = [cached_temp("Tctl", SensorKind::CpuTemp, 60.0)];
        assert!(derive_aio_state(&sensors, now).is_none());
    }

    #[test]
    fn derive_aio_state_reports_hottest_coolant() {
        let now = Instant::now();
        let sensors = [
            cached_temp("Tctl", SensorKind::CpuTemp, 80.0),
            cached_temp("Coolant", SensorKind::CoolantTemp, 34.0),
            cached_temp("Coolant2", SensorKind::CoolantTemp, 37.5),
        ];
        let aio = derive_aio_state(&sensors, now).expect("coolant present");
        assert!(aio.detected);
        assert_eq!(aio.coolant_temp_c, Some(37.5));
        assert!(aio.updated_at.is_some());
    }

    struct PollHarness {
        cache: Arc<StateCache>,
        rescan: Arc<std::sync::atomic::AtomicBool>,
        shutdown_tx: watch::Sender<bool>,
        handle: tokio::task::JoinHandle<()>,
    }

    fn spawn_poll_loop(root: std::path::PathBuf) -> PollHarness {
        spawn_poll_loop_with_nvml(root, Arc::new(crate::hwmon::nvml::DisabledNvml))
    }

    /// DEC-294: a path that does not exist, so `read_board_info_from` yields an
    /// empty vendor. Every pre-existing test wants exactly that — vendor-unknown
    /// means the bogus-sensor demotion cannot fire and their behaviour is
    /// unchanged. It is a fixture path, never the host's `/sys/class/dmi/id`.
    fn no_dmi() -> std::path::PathBuf {
        std::path::PathBuf::from("/nonexistent/dmi")
    }

    /// DEC-294: spawn with a fixture DMI directory, so the vendor the loop
    /// actually passes into discovery is observable from a test.
    fn spawn_poll_loop_with_dmi(
        root: std::path::PathBuf,
        dmi_root: std::path::PathBuf,
    ) -> PollHarness {
        spawn_poll_loop_full(root, dmi_root, Default::default())
    }

    fn spawn_poll_loop_with_nvml(
        root: std::path::PathBuf,
        nvml: Arc<dyn crate::hwmon::nvml::NvmlBackend>,
    ) -> PollHarness {
        let gpus = GpuInventory::with_set(crate::hwmon::gpu_inventory::GpuSet {
            nvml,
            ..Default::default()
        });
        spawn_poll_loop_full(root, no_dmi(), gpus)
    }

    fn spawn_poll_loop_every(root: std::path::PathBuf, interval: Duration) -> PollHarness {
        spawn_poll_loop_at(root, no_dmi(), Default::default(), interval)
    }

    fn spawn_poll_loop_full(
        root: std::path::PathBuf,
        dmi_root: std::path::PathBuf,
        gpus: Arc<GpuInventory>,
    ) -> PollHarness {
        spawn_poll_loop_at(root, dmi_root, gpus, Duration::from_secs(1))
    }

    fn spawn_poll_loop_at(
        root: std::path::PathBuf,
        dmi_root: std::path::PathBuf,
        gpus: Arc<GpuInventory>,
        interval: Duration,
    ) -> PollHarness {
        let cache = Arc::new(StateCache::new());
        let rescan = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let history = Arc::new(crate::health::history::HistoryRing::new(16));
        let (cache2, rescan2) = (cache.clone(), rescan.clone());
        let handle = tokio::spawn(async move {
            hwmon_poll_loop(
                cache2,
                history,
                Default::default(),
                gpus,
                &root,
                &dmi_root,
                interval,
                rescan2,
                shutdown_rx,
            )
            .await;
        });
        PollHarness {
            cache,
            rescan,
            shutdown_tx,
            handle,
        }
    }

    /// DEC-515: a card that registers after the poller started. Its fan comes
    /// from the shared inventory and its temperature from sensor rediscovery,
    /// which the GPU watch asks for; the CPU sensor is present throughout, so
    /// the poller's own missing-CPU rediscovery cannot find it instead.
    #[tokio::test]
    async fn a_card_that_registers_after_startup_is_polled() {
        const CARD: &str = "0000:03:00.0";
        let tree = crate::hwmon::gpu_inventory::test_tree::Tree::new();
        write_k10temp(&tree.hwmon, 55.0);
        let gpus = Arc::new(GpuInventory::default());
        let h = spawn_poll_loop_full(tree.hwmon.clone(), no_dmi(), gpus.clone());
        let (hwmon, pci) = (tree.hwmon.clone(), tree.pci.clone());
        let (inventory, rescan, stop) = (gpus.clone(), h.rescan.clone(), h.shutdown_tx.subscribe());
        tokio::spawn(async move {
            crate::hwmon::gpu_inventory::gpu_watch_loop(
                inventory, &hwmon, &pci, None, rescan, stop,
            )
            .await;
        });
        let gpu_temp = |cache: &StateCache| {
            cache
                .sensors_snapshot()
                .values()
                .any(|s| s.source == DeviceLabel::AmdGpu)
        };
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !h.cache.sensors_snapshot().is_empty() && !gpu_temp(&h.cache),
            "precondition: the poller runs without the card"
        );

        tree.bind(CARD, "amdgpu");
        tree.add_hwmon("hwmon7", CARD, "amdgpu");
        gpus.request_scan();
        let fan = format!("amd_gpu:{CARD}");
        let mut polled = false;
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            polled = gpu_temp(&h.cache) && h.cache.gpu_fans_snapshot().contains_key(&fan);
            if polled {
                break;
            }
        }
        let _ = h.shutdown_tx.send(true);
        let _ = h.handle.await;
        assert!(polled, "the late card's temperature and fan must be read");
    }

    /// An NVML backend whose blocking read parks until released.
    ///
    /// This is the exact failure DEC-272 bounds: a driver fault stalls the
    /// blocking leg with the *task still alive*, so `spawn_supervised` never
    /// fires and nothing upstream notices.
    ///
    /// It polls a flag on a 20 ms sleep rather than parking on a channel purely
    /// so the test can release it promptly. That is not a spin loop.
    ///
    /// The self-release cap is load-bearing, not belt-and-braces. Dropping a
    /// tokio runtime BLOCKS until its outstanding blocking tasks finish, and a
    /// failing assertion skips the test's own release — so an unbounded park
    /// turns a red test into a hung one. Verified by mutation: without the cap,
    /// deleting the single-flight guard hangs the suite instead of failing it.
    const WEDGE_SELF_RELEASE: Duration = Duration::from_secs(15);

    /// An NVML backend that always reports one GPU temperature.
    struct StaticNvml;

    impl crate::hwmon::nvml::NvmlBackend for StaticNvml {
        fn read_all(&self) -> Vec<crate::hwmon::nvml::NvmlReading> {
            vec![crate::hwmon::nvml::NvmlReading {
                pci_bdf: "0000:03:00.0".into(),
                temp_c: Some(61.0),
                fan_duty_pct: None,
                fan_rpm: None,
            }]
        }

        fn devices(&self) -> Vec<crate::hwmon::nvml::NvmlDeviceIdentity> {
            Vec::new()
        }
    }

    struct WedgingNvml {
        entered: Arc<std::sync::atomic::AtomicUsize>,
        release: Arc<std::sync::atomic::AtomicBool>,
    }

    impl crate::hwmon::nvml::NvmlBackend for WedgingNvml {
        fn read_all(&self) -> Vec<crate::hwmon::nvml::NvmlReading> {
            self.entered
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let deadline = std::time::Instant::now() + WEDGE_SELF_RELEASE;
            while !self.release.load(std::sync::atomic::Ordering::SeqCst)
                && std::time::Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(20));
            }
            Vec::new()
        }

        fn devices(&self) -> Vec<crate::hwmon::nvml::NvmlDeviceIdentity> {
            Vec::new()
        }
    }

    /// [SAFETY] DEC-272 (register row 01-b). A wedged blocking read must never be
    /// re-spawned while the previous one is still running — and bounding it must
    /// not strand the loop on the abandoned handle either.
    ///
    /// `spawn_blocking` cannot be cancelled: a timeout abandons the join, never
    /// the thread. A fresh read per tick therefore leaks one pool thread per
    /// tick, and at tokio's default 512 the pool is exhausted in roughly 8.5
    /// minutes at 1 Hz. After that EVERY `spawn_blocking` in the process starves,
    /// including the profile engine's PWM writes — so the fix for a frozen sensor
    /// feed would take out the sole writer. That is why single-flight is
    /// load-bearing rather than tidiness.
    ///
    /// Real time, NOT `start_paused`: tokio will not auto-advance virtual time
    /// while a blocking task is outstanding, which is precisely the state under
    /// test — a paused-time version of this test hangs instead of failing.
    #[tokio::test]
    async fn a_wedged_read_is_bounded_and_never_re_spawned() {
        let tmp = tempfile::tempdir().unwrap();
        write_k10temp(tmp.path(), 55.0);
        write_nvme(tmp.path());

        let entered = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let nvml = Arc::new(WedgingNvml {
            entered: entered.clone(),
            release: release.clone(),
        });
        let h = spawn_poll_loop_with_nvml(tmp.path().to_path_buf(), nvml);

        // Several ticks, each a clear opportunity to spawn another read.
        tokio::time::sleep(Duration::from_millis(3500)).await;
        assert_eq!(
            entered.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a wedged read must be re-awaited, never re-spawned — every extra \
             spawn permanently leaks a blocking-pool thread"
        );
        assert!(
            sensor_by_label(&h.cache, "Composite").is_none(),
            "precondition: nothing the wedged pass reads can land"
        );

        // The other half: releasing it must let the abandoned read complete and
        // polling resume, rather than leaving the loop stuck on a dead handle.
        release.store(true, std::sync::atomic::Ordering::SeqCst);
        let mut resumed = false;
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(250)).await;
            if sensor_by_label(&h.cache, "Composite").is_some()
                && entered.load(std::sync::atomic::Ordering::SeqCst) > 1
            {
                resumed = true;
                break;
            }
        }
        assert!(
            resumed,
            "the loop must consume the abandoned read and resume polling"
        );

        stop(h).await;
    }

    /// [SAFETY] DEC-272 round 2 — a wedged read must not hold up shutdown.
    ///
    /// The single-flight test above passes just as well on a loop that is blocked
    /// on the join, and such a loop cannot see a stop until the read itself
    /// returns: the daemon becomes unstoppable, and systemd escalates to SIGKILL
    /// with the hardware left wherever it was.
    ///
    /// The wedge self-releases at `WEDGE_SELF_RELEASE` (15 s) so a failure here is
    /// a slow red, never a hung CI job.
    #[tokio::test]
    async fn a_wedged_read_does_not_make_the_loop_unstoppable() {
        let tmp = tempfile::tempdir().unwrap();
        write_k10temp(tmp.path(), 55.0);

        let entered = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let nvml = Arc::new(WedgingNvml {
            entered: entered.clone(),
            release: release.clone(),
        });
        let h = spawn_poll_loop_with_nvml(tmp.path().to_path_buf(), nvml);

        // Let tick 1 fire and wedge, then ask the loop to stop while it is stuck.
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(
            entered.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "precondition: the read must actually be wedged before we signal stop"
        );
        let _ = h.shutdown_tx.send(true);

        // The loop waits for no read, so it ends at once; one that did could not
        // before the wedge self-releases at 15 s.
        let exited = tokio::time::timeout(Duration::from_secs(2), h.handle).await;
        // Release regardless so the blocking thread is not still running when the
        // runtime is dropped — a failed assertion must not become a hung binary.
        release.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(
            exited.is_ok(),
            "the poll loop must observe shutdown while a blocking read is wedged; \
             parked in the join, the daemon can only be stopped by SIGKILL"
        );
    }

    /// A sysfs attribute whose read hangs: `open(2)` on a FIFO blocks until a
    /// writer arrives. Anything still blocked on it is let go when this drops, so
    /// a failed assertion cannot hang the test run.
    struct Fifo {
        planted: std::path::PathBuf,
        /// A second link to it, which survives the attribute being replaced.
        link: std::path::PathBuf,
        _dir: tempfile::TempDir,
    }

    impl Fifo {
        /// Put one at `path`, over whatever is there.
        fn plant(path: std::path::PathBuf) -> Self {
            // Beside the tree, not in it, and on its filesystem: a hard link.
            let dir = tempfile::tempdir().unwrap();
            let link = dir.path().join("fifo");
            let c = std::ffi::CString::new(link.to_str().unwrap()).unwrap();
            // SAFETY: `c` is a valid NUL-terminated path for the call.
            assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
            let _ = fs::remove_file(&path);
            fs::hard_link(&link, &path).unwrap();
            Self {
                planted: path,
                link,
                _dir: dir,
            }
        }

        /// The attribute answers again: the read that hangs gets `value`, and
        /// so does every later one.
        fn answer(&self, value: &str) {
            use std::io::Write;
            fs::remove_file(&self.planted).unwrap();
            fs::write(&self.planted, value).unwrap();
            let mut fifo = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&self.link)
                .unwrap();
            fifo.write_all(value.as_bytes()).unwrap();
        }
    }

    impl Drop for Fifo {
        fn drop(&mut self) {
            let _ = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&self.link);
        }
    }

    // ── `SNS-a`: the CPU temperatures wait for no other read ──

    /// Run the REAL profile engine beside the poll loop, with a CPU at 85 °C —
    /// hot, and under the trip point — then take it past, and require the
    /// emergency within seconds. The wedge has hung some other read by then.
    async fn emergency_latches_despite(h: PollHarness, root: &std::path::Path, _wedge: Fifo) {
        use crate::profile_engine::profile_engine_loop;
        let (stop_engine, engine_stop) = watch::channel(false);
        let engine = tokio::spawn(profile_engine_loop(
            h.cache.clone(),
            Arc::new(parking_lot::Mutex::new(None)),
            Arc::new(parking_lot::RwLock::new(None)),
            None,
            Default::default(),
            Arc::new(parking_lot::Mutex::new(
                crate::safety::ThermalSafetyRule::new(),
            )),
            Arc::new(parking_lot::Mutex::new(
                crate::control_override::OverrideTable::new(),
            )),
            Arc::new(parking_lot::RwLock::new(Arc::new(Default::default()))),
            engine_stop,
        ));
        let state = || h.cache.read_with(|s| s.thermal_override_state.clone());
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(
            state().as_deref(),
            Some("normal"),
            "precondition: 85 C is under the trip point"
        );

        write_k10temp(root, crate::constants::THERMAL_EMERGENCY_TRIGGER_C + 3.0);
        let deadline = Instant::now() + Duration::from_secs(4);
        while state().as_deref() != Some("emergency") && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let reached = state();
        let _ = stop_engine.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(5), engine).await;
        stop(h).await;
        assert_eq!(
            reached.as_deref(),
            Some("emergency"),
            "a hung read of something else kept the CPU temperature from the \
             thermal emergency"
        );
    }

    /// Hung from the daemon's start, so no pass over the drives ever returns.
    #[tokio::test]
    async fn a_hung_drive_does_not_blind_the_thermal_emergency() {
        let tmp = tempfile::tempdir().unwrap();
        write_k10temp(tmp.path(), 85.0);
        write_nvme(tmp.path());
        let wedge = Fifo::plant(tmp.path().join("hwmon1/temp1_input"));
        let h = spawn_poll_loop(tmp.path().to_path_buf());
        emergency_latches_despite(h, tmp.path(), wedge).await;
    }

    #[tokio::test]
    async fn a_hung_liquid_cooler_does_not_blind_the_thermal_emergency() {
        let tmp = tempfile::tempdir().unwrap();
        write_k10temp(tmp.path(), 85.0);
        write_kraken(tmp.path(), 33.0);
        let wedge = Fifo::plant(tmp.path().join("hwmon2/temp1_input"));
        let h = spawn_poll_loop(tmp.path().to_path_buf());
        emergency_latches_despite(h, tmp.path(), wedge).await;
    }

    /// Discovery re-reads every chip's thresholds, which an NVMe drive answers
    /// with a command of its own.
    #[tokio::test]
    async fn a_hung_discovery_does_not_blind_the_thermal_emergency() {
        let tmp = tempfile::tempdir().unwrap();
        write_k10temp(tmp.path(), 85.0);
        write_nvme(tmp.path());
        let h = spawn_poll_loop(tmp.path().to_path_buf());
        tokio::time::sleep(Duration::from_millis(300)).await;
        let wedge = Fifo::plant(tmp.path().join("hwmon1/temp1_max"));
        h.rescan.store(true, std::sync::atomic::Ordering::SeqCst);
        emergency_latches_despite(h, tmp.path(), wedge).await;
    }

    /// The mirror for the coolant emergency: its readings keep arriving while a
    /// drive hangs.
    #[tokio::test]
    async fn a_hung_drive_does_not_stop_coolant_readings() {
        let tmp = tempfile::tempdir().unwrap();
        write_k10temp(tmp.path(), 55.0);
        write_kraken(tmp.path(), 33.0);
        write_nvme(tmp.path());
        let _wedge = Fifo::plant(tmp.path().join("hwmon1/temp1_input"));
        let h = spawn_poll_loop(tmp.path().to_path_buf());
        tokio::time::sleep(Duration::from_millis(500)).await;
        write_kraken(tmp.path(), 61.0);
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let coolant = h.cache.snapshot().aio.coolant_temp_c;
        stop(h).await;
        assert_eq!(coolant, Some(61.0));
    }

    /// `/status` must not call hwmon healthy on the strength of the passes that
    /// still come back: its age is the stuck one's.
    #[tokio::test]
    async fn a_hung_drive_ages_the_hwmon_subsystem_while_cpu_readings_stay_fresh() {
        let tmp = tempfile::tempdir().unwrap();
        write_k10temp(tmp.path(), 55.0);
        write_nvme(tmp.path());
        let h = spawn_poll_loop(tmp.path().to_path_buf());
        tokio::time::sleep(Duration::from_millis(500)).await;
        let hwmon_age = || {
            h.cache
                .read_with(|s| s.subsystem_timestamps.hwmon.map(|t| t.elapsed()))
        };
        assert!(
            hwmon_age().is_some_and(|age| age < Duration::from_secs(1)),
            "precondition: every pass has come back"
        );

        let _wedge = Fifo::plant(tmp.path().join("hwmon1/temp1_input"));
        tokio::time::sleep(Duration::from_millis(3000)).await;
        let (hwmon, cpu) = (
            hwmon_age().unwrap(),
            sensor_by_label(&h.cache, "Tctl")
                .unwrap()
                .updated_at
                .elapsed(),
        );
        stop(h).await;
        assert!(
            cpu < Duration::from_millis(1500),
            "the CPU is read: {cpu:?}"
        );
        assert!(
            hwmon > Duration::from_secs(2),
            "but hwmon is not: {hwmon:?}"
        );
    }

    /// The same for a discovery, which is not due every tick: one that is stuck
    /// past the freshness budget ages hwmon, and hwmon recovers when it returns.
    #[tokio::test]
    async fn a_hung_discovery_ages_the_hwmon_subsystem_until_it_returns() {
        let tmp = tempfile::tempdir().unwrap();
        write_k10temp(tmp.path(), 55.0);
        write_nvme(tmp.path());
        let h = spawn_poll_loop(tmp.path().to_path_buf());
        tokio::time::sleep(Duration::from_millis(300)).await;
        let wedge = Fifo::plant(tmp.path().join("hwmon1/temp1_crit"));
        h.rescan.store(true, std::sync::atomic::Ordering::SeqCst);

        let age = || {
            h.cache
                .read_with(|s| s.subsystem_timestamps.hwmon.map(|t| t.elapsed()))
                .unwrap_or_default()
        };
        let budget = h.cache.cpu_temp_stale_after();
        let deadline = Instant::now() + budget + Duration::from_secs(4);
        while age() <= budget && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let stuck = age();
        wedge.answer("84850\n");
        wait_for("hwmon to recover", || age() < Duration::from_secs(1)).await;
        stop(h).await;
        assert!(stuck > budget, "hwmon read as {stuck:?} old");
    }

    /// A rescan asked for while a discovery hangs gets one of its own: the one
    /// that hangs listed the chips before the new one was there.
    #[tokio::test]
    async fn a_rescan_during_a_hung_discovery_is_not_lost() {
        let tmp = tempfile::tempdir().unwrap();
        write_k10temp(tmp.path(), 55.0);
        write_nvme(tmp.path());
        let h = spawn_poll_loop(tmp.path().to_path_buf());
        tokio::time::sleep(Duration::from_millis(300)).await;
        let wedge = Fifo::plant(tmp.path().join("hwmon1/temp1_max"));
        h.rescan.store(true, std::sync::atomic::Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(1500)).await;

        write_board_temp(tmp.path(), 40.0);
        h.rescan.store(true, std::sync::atomic::Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(
            !h.rescan.load(std::sync::atomic::Ordering::SeqCst)
                && sensor_by_label(&h.cache, "SYSTIN").is_none(),
            "precondition: the request was taken while the discovery still hung"
        );
        wedge.answer("81850\n");
        tokio::time::sleep(Duration::from_millis(2500)).await;
        let found = sensor_by_label(&h.cache, "SYSTIN").is_some();
        stop(h).await;
        assert!(found, "the second rescan never ran");
    }

    /// A sensor that moves to another hwmon number while a discovery hangs is
    /// quarantined before that discovery is back, and stops asking for one. The
    /// one it asked for must still run, or it is never found again.
    #[tokio::test]
    async fn a_sensor_that_moves_during_a_hung_discovery_is_found_again() {
        let tmp = tempfile::tempdir().unwrap();
        write_k10temp(tmp.path(), 55.0);
        write_nvme(tmp.path());
        write_board_temp(tmp.path(), 40.0);
        let h = spawn_poll_loop_every(tmp.path().to_path_buf(), Duration::from_millis(50));
        wait_for("the board", || {
            sensor_by_label(&h.cache, "SYSTIN").is_some()
        })
        .await;
        let wedge = Fifo::plant(tmp.path().join("hwmon1/temp1_max"));
        h.rescan.store(true, std::sync::atomic::Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(300)).await;

        fs::rename(tmp.path().join("hwmon7"), tmp.path().join("hwmon9")).unwrap();
        wait_for("the quarantine", || {
            !h.cache.unavailable_sensor_ids().is_empty()
        })
        .await;
        wedge.answer("81850\n");
        wait_for("the moved sensor", || {
            sensor_by_label(&h.cache, "SYSTIN").is_some()
        })
        .await;
        stop(h).await;
    }

    // ── `SNS-b`: a reading is as old as its read ──

    /// [SAFETY] One sensor reads hot at once; the next, on the same chip model,
    /// hangs and then answers a cool value. Both must be as old as the pass:
    /// stamped when it came back, the hot one would pass for current, and stamped
    /// each on its own, the cool one would be the only current one and release
    /// the emergency.
    async fn both_readings_are_as_old_as_the_pass(chip: &str, hot_c: i64, cool_c: i64) {
        let tmp = tempfile::tempdir().unwrap();
        for (dir, label) in [("hwmon2", "Tctl"), ("hwmon3", "Tccd1")] {
            let d = tmp.path().join(dir);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("name"), format!("{chip}\n")).unwrap();
            fs::write(d.join("temp1_label"), format!("{label}\n")).unwrap();
            fs::write(d.join("temp1_input"), format!("{}\n", hot_c * 1000)).unwrap();
        }
        let wedge = Fifo::plant(tmp.path().join("hwmon3/temp1_input"));
        let h = spawn_poll_loop_every(tmp.path().to_path_buf(), Duration::from_secs(30));
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(
            sensor_by_label(&h.cache, "Tctl").is_none(),
            "precondition: the pass is still out"
        );
        let answered = Instant::now();
        wedge.answer(&format!("{}\n", cool_c * 1000));
        wait_for("the pass", || sensor_by_label(&h.cache, "Tccd1").is_some()).await;
        let (hot, cool) = (
            sensor_by_label(&h.cache, "Tctl").unwrap(),
            sensor_by_label(&h.cache, "Tccd1").unwrap(),
        );
        stop(h).await;
        assert_eq!((hot.value_c, cool.value_c), (hot_c as f64, cool_c as f64));
        assert_eq!(hot.updated_at, cool.updated_at);
        assert!(
            answered - hot.updated_at >= Duration::from_secs(1),
            "stamped {:?} before the slow read answered",
            answered.saturating_duration_since(hot.updated_at)
        );
    }

    #[tokio::test]
    async fn every_cpu_reading_of_a_pass_is_as_old_as_its_start() {
        both_readings_are_as_old_as_the_pass("k10temp", 106, 61).await;
    }

    #[tokio::test]
    async fn every_coolant_reading_of_a_pass_is_as_old_as_its_start() {
        both_readings_are_as_old_as_the_pass("z53", 62, 33).await;
    }

    /// Nothing reduces the other temperatures to one, so each has its own age,
    /// taken before its own read.
    #[tokio::test]
    async fn a_board_reading_is_as_old_as_its_own_read() {
        let tmp = tempfile::tempdir().unwrap();
        write_k10temp(tmp.path(), 55.0);
        write_board_temp(tmp.path(), 40.0);
        write_unreadable_chip(tmp.path(), "hwmon8", "nvme");
        write_unreadable_chip(tmp.path(), "hwmon9", "acpitz");
        fs::write(tmp.path().join("hwmon9/temp1_input"), "30000\n").unwrap();
        let wedge = Fifo::plant(tmp.path().join("hwmon8/temp1_input"));
        let h = spawn_poll_loop_every(tmp.path().to_path_buf(), Duration::from_secs(30));
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let answered = Instant::now();
        wedge.answer("38000\n");
        let by_chip = |chip: &str| {
            let snap = h.cache.sensors_snapshot();
            snap.values().find(|s| s.chip_name == chip).cloned()
        };
        wait_for("the pass", || by_chip("acpitz").is_some()).await;
        let stamps = ["nct6776", "nvme", "acpitz"].map(|c| by_chip(c).unwrap().updated_at);
        stop(h).await;
        let second = Duration::from_secs(1);
        assert!(answered - stamps[0] >= second, "read before the slow one");
        assert!(answered - stamps[1] >= second, "the slow one itself");
        assert!(stamps[2] >= answered, "read after it");
    }

    // ── Splitting one pass: what used to rely on everything arriving together ──

    fn descriptor(label: &str, kind: SensorKind) -> SensorDescriptor {
        SensorDescriptor {
            device: None,
            id: format!("hwmon:test:{label}"),
            kind,
            label: label.to_string(),
            source: crate::hwmon::types::SensorSource::Hwmon,
            input_path: format!("/sys/class/hwmon/hwmon0/{label}"),
            chip_name: "test".into(),
            temp_type: None,
            thresholds: None,
        }
    }

    fn feed_of(descriptors: &[SensorDescriptor]) -> SensorFeed {
        let history = Arc::new(crate::health::history::HistoryRing::new(16));
        let mut feed = SensorFeed::new(Arc::new(StateCache::new()), history);
        feed.adopt(discovered(descriptors), false);
        feed
    }

    fn discovered(descriptors: &[SensorDescriptor]) -> crate::hwmon::discovery::SensorDiscovery {
        crate::hwmon::discovery::SensorDiscovery {
            descriptors: descriptors.to_vec(),
            unreadable_dirs: Vec::new(),
        }
    }

    /// A pass over `group`'s present set in which every sensor read `value_c`.
    fn pass_reading(feed: &mut SensorFeed, group: SensorGroup, value_c: f64) -> SensorPass {
        let descriptors = feed.take_for_pass(group);
        let readings = descriptors
            .iter()
            .map(|d| SensorReading {
                id: d.id.clone(),
                kind: d.kind,
                label: d.label.clone(),
                value_c,
                read_at: Instant::now(),
                source: d.source,
                chip_name: d.chip_name.clone(),
                temp_type: None,
                thresholds: None,
            })
            .collect();
        SensorPass {
            descriptors,
            outcome: SensorReadOutcome {
                readings,
                failures: Vec::new(),
            },
        }
    }

    /// A pass over `group`'s present set in which every sensor failed.
    fn failing_pass(feed: &mut SensorFeed, group: SensorGroup) -> SensorPass {
        let mut pass = pass_reading(feed, group, 0.0);
        pass.outcome.failures = pass
            .outcome
            .readings
            .drain(..)
            .map(|r| crate::hwmon::SensorReadFailure {
                device_gone: false,
                id: r.id,
                label: r.label,
                reason: "down".into(),
            })
            .collect();
        pass
    }

    fn other_pass(sensors: SensorPass) -> OtherPass {
        OtherPass {
            sensors,
            nvml_temps: Vec::new(),
            fans: Vec::new(),
            gpu_fans: Vec::new(),
        }
    }

    /// 294-c across two passes. A CPU channel stuck at 0 °C can be read before
    /// any board temperature is there to judge it by, and for as long as the
    /// board's read hangs: it is not believed meanwhile, and is quarantined like
    /// any sensor that will not read. Once the board is read, that decides.
    #[test]
    fn a_near_freezing_cpu_reading_is_not_believed_before_the_board_is_read() {
        let mut feed = feed_of(&[
            descriptor("cpu", SensorKind::CpuTemp),
            descriptor("board", SensorKind::MbTemp),
        ]);
        let read_cpu = |feed: &mut SensorFeed, value_c: f64| {
            let pass = pass_reading(feed, SensorGroup::Cpu, value_c);
            feed.publish(SensorGroup::Cpu, pass, Vec::new());
            sensor_by_label(&feed.cache, "cpu").map(|s| s.value_c)
        };
        assert_eq!(read_cpu(&mut feed, 50.0), Some(50.0), "a sane one is");
        for _ in 0..=crate::constants::SENSOR_READ_FAIL_REDISCOVER_STREAK {
            read_cpu(&mut feed, 0.0);
        }
        assert!(sensor_by_label(&feed.cache, "cpu").is_none());
        assert_eq!(feed.cache.unavailable_sensor_ids(), ["hwmon:test:cpu"]);

        let board = pass_reading(&mut feed, SensorGroup::Other, 45.0);
        feed.publish_other(other_pass(board), Duration::from_secs(5));
        assert_eq!(read_cpu(&mut feed, 0.0), None, "the board contradicts it");
        let board = pass_reading(&mut feed, SensorGroup::Other, 9.0);
        feed.publish_other(other_pass(board), Duration::from_secs(5));
        assert_eq!(read_cpu(&mut feed, 8.0), Some(8.0), "a cold machine is");
    }

    /// With no board sensor there is nothing to wait for: 294-c fails open.
    #[test]
    fn a_near_freezing_cpu_reading_is_believed_on_a_machine_with_no_board_sensor() {
        let mut feed = feed_of(&[
            descriptor("cpu", SensorKind::CpuTemp),
            descriptor("drive", SensorKind::DiskTemp),
        ]);
        let pass = pass_reading(&mut feed, SensorGroup::Cpu, 8.0);
        feed.publish(SensorGroup::Cpu, pass, Vec::new());
        assert!(sensor_by_label(&feed.cache, "cpu").is_some());
    }

    /// DEC-193: a failing sensor earns ONE re-discovery, however many ticks go
    /// by before its group's next pass is back.
    #[test]
    fn a_failing_sensor_asks_for_one_discovery_while_its_pass_is_out() {
        let mut feed = feed_of(&[descriptor("wifi", SensorKind::MbTemp)]);
        for _ in 0..crate::constants::SENSOR_READ_FAIL_REDISCOVER_STREAK {
            assert!(feed.take_rediscovery_ids().is_empty(), "not yet");
            let pass = failing_pass(&mut feed, SensorGroup::Other);
            feed.publish_other(other_pass(pass), Duration::from_secs(5));
        }
        assert_eq!(feed.take_rediscovery_ids(), ["hwmon:test:wifi"]);
        assert!(feed.take_rediscovery_ids().is_empty(), "asked already");
    }

    /// [SAFETY] DEC-272: a read still out is never started again, whichever pass
    /// it is; each start would strand another thread.
    #[tokio::test]
    async fn a_pass_still_out_is_not_started_again() {
        let (release, held) = std::sync::mpsc::channel::<()>();
        let mut pass = Pass::new("test");
        assert!(pass.start(move || {
            // Bounded, so a failed assertion cannot hang the run.
            let _ = held.recv_timeout(WEDGE_SELF_RELEASE);
            1
        }));
        assert!(!pass.start(|| 2), "the first is still out");
        release.send(()).unwrap();
        assert_eq!(pass.finished().await, Some(1));
        assert!(pass.start(|| 3), "and once it is back, the next may run");
        assert_eq!(pass.finished().await, Some(3));
    }

    /// A pass still out when a discovery drops a sensor, or finds it is another
    /// kind, must not put it back.
    #[test]
    fn a_pass_the_discovery_overtook_publishes_only_what_still_exists() {
        let (kept, gone, moved) = (
            descriptor("kept", SensorKind::CpuTemp),
            descriptor("gone", SensorKind::CpuTemp),
            descriptor("moved", SensorKind::CpuTemp),
        );
        let mut feed = feed_of(&[kept.clone(), gone, moved.clone()]);
        let late = pass_reading(&mut feed, SensorGroup::Cpu, 60.0);
        let moved = SensorDescriptor {
            kind: SensorKind::MbTemp,
            ..moved
        };
        feed.adopt(discovered(&[kept, moved]), false);
        assert!(
            feed.set(SensorGroup::Cpu).reread && feed.set(SensorGroup::Other).reread,
            "both groups changed, so both are read again at once"
        );
        feed.publish(SensorGroup::Cpu, late, Vec::new());
        let snap = feed.cache.sensors_snapshot();
        assert_eq!(
            snap.values().map(|s| s.label.as_str()).collect::<Vec<_>>(),
            ["kept"]
        );
    }

    /// ...but a sensor whose chip that discovery merely could not read is still
    /// there, and the late reading of it is a good one.
    #[test]
    fn a_pass_the_discovery_overtook_still_publishes_a_protected_sensor() {
        let mut feed = feed_of(&[descriptor("cpu", SensorKind::CpuTemp)]);
        let late = pass_reading(&mut feed, SensorGroup::Cpu, 60.0);
        let mut unread = discovered(&[]);
        unread.unreadable_dirs = vec!["/sys/class/hwmon/hwmon0".into()];
        feed.adopt(unread, false);
        feed.publish(SensorGroup::Cpu, late, Vec::new());
        assert!(sensor_by_label(&feed.cache, "cpu").is_some());
    }

    /// Each group's failures are its own: a pass in which one group read well
    /// neither clears nor hides another's quarantined sensor.
    #[test]
    fn one_groups_pass_leaves_anothers_quarantine_alone() {
        let mut feed = feed_of(&[
            descriptor("cpu", SensorKind::CpuTemp),
            descriptor("wifi", SensorKind::MbTemp),
        ]);
        for _ in 0..=crate::constants::SENSOR_READ_FAIL_REDISCOVER_STREAK {
            let pass = failing_pass(&mut feed, SensorGroup::Other);
            feed.publish_other(other_pass(pass), Duration::from_secs(5));
            let cpu = pass_reading(&mut feed, SensorGroup::Cpu, 50.0);
            feed.publish(SensorGroup::Cpu, cpu, Vec::new());
        }
        let ids = feed.cache.unavailable_sensor_ids();
        assert_eq!(ids, ["hwmon:test:wifi"]);
        assert!(sensor_by_label(&feed.cache, "cpu").is_some());
    }

    /// `OFN-an`: each function's doc block opens with ITS OWN summary.
    ///
    /// `openfan_poll_loop`'s summary has now drifted onto a neighbour three
    /// times — onto the constant below it (DEC-266), and onto
    /// `adopt_reconnected_transport` (found at `OFN-aj`). Rustdoc attaches a
    /// `///` run to whatever item follows it, so a block that lands above the
    /// wrong `fn` compiles cleanly and documents the wrong thing. Prose asking the
    /// next editor to keep it in place did not hold, so this checks it.
    ///
    /// Production source only, and each signature is matched in item position
    /// (a line that STARTS with it), so the literals below cannot match
    /// themselves and a doc comment naming a function is not mistaken for it.
    #[test]
    fn every_poll_loop_fn_carries_its_own_doc_summary() {
        let whole = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/polling.rs"));
        let src = whole
            .split_once("#[cfg(test)]")
            .map(|(before, _)| before)
            .expect("polling.rs has a #[cfg(test)] module");
        let lines: Vec<&str> = src.lines().collect();

        let cases = [
            (
                "fn adopt_reconnected_transport<",
                "/// Verify and adopt a re-opened OpenFan transport, or refuse it (DEC-260).",
            ),
            (
                "pub async fn openfan_poll_loop(",
                "/// Poll the OpenFanController for per-channel RPM at `interval`, reconnecting",
            ),
        ];
        for (signature, summary) in cases {
            let at = lines
                .iter()
                .position(|l| l.starts_with(signature))
                .unwrap_or_else(|| panic!("`{signature}` not found in item position"));
            // Walk up over attributes, then over the contiguous `///` run.
            let mut first = at;
            while first > 0 && lines[first - 1].starts_with("#[") {
                first -= 1;
            }
            let block_end = first;
            while first > 0 && lines[first - 1].starts_with("///") {
                first -= 1;
            }
            assert!(first < block_end, "`{signature}` has no doc block at all");
            assert_eq!(
                lines[first], summary,
                "the doc block on `{signature}` does not open with its own summary — \
                 another item's documentation has drifted onto it"
            );
            // And no second summary further down the same run: a block whose
            // first line is right can still carry an orphan appended below it.
            let run = &lines[first..block_end];
            for (other_sig, other_summary) in cases {
                if other_sig != signature {
                    assert!(
                        !run.contains(&other_summary),
                        "`{signature}`'s doc block also carries `{other_sig}`'s summary"
                    );
                }
            }
        }
    }

    /// [SAFETY] DEC-272 round 2 — the shutdown-first ORDERING, pinned deterministically.
    ///
    /// `a_wedged_read_does_not_make_the_loop_unstoppable` cannot pin `biased`: an
    /// unbiased `select!` still sees the stop within a tick or two nearly always,
    /// and a guard that fails now and then is one CI re-run away from being
    /// deleted as flaky.
    ///
    /// Making it behavioural instead would cost ~5 s per repetition for a
    /// property that is one token of source. So this asserts the token, in the
    /// same spirit as the release-workflow guards in `daemon/tests/`: cheap,
    /// deterministic, and precise about what it protects. The behavioural test
    /// keeps covering the thing behaviour can actually see.
    #[test]
    fn both_poll_loops_take_shutdown_before_a_due_tick() {
        let whole = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/polling.rs"));
        // Production code only. Scanning the whole file makes this test match its
        // OWN string literals — which it did on the first run, and which would
        // have let it pass while the production selects were unbiased.
        let src = whole
            .split_once("#[cfg(test)]")
            .map(|(before, _)| before)
            .expect("polling.rs has a #[cfg(test)] module");

        // Every `tokio::select!` in this file is a poll loop's wait, and each must
        // resolve shutdown first: an overdue tick and a set stop flag are both
        // ready after a slow leg, and an unbiased choice between them made SIGTERM
        // latency a geometric random variable (measured 4.5 s / 9.5 s / 4.5 s).
        let selects: Vec<&str> = src
            .match_indices("tokio::select! {")
            .map(|(i, _)| &src[i..])
            .collect();
        assert!(
            selects.len() >= 2,
            "expected the hwmon and openfan poll loops to both use select!; found {}",
            selects.len()
        );
        for (n, block) in selects.iter().enumerate() {
            // Generous window: both selects carry a multi-line [SAFETY] comment
            // between the brace and the arms, and a window that clipped the last
            // arm made this test fail for the wrong reason on its first run.
            let head: String = block.lines().take(40).collect::<Vec<_>>().join("\n");
            assert!(
                head.contains("biased;"),
                "poll-loop select #{n} is not `biased`, so a due tick can win over a \
                 pending shutdown and SIGTERM latency becomes unbounded"
            );
            let biased_at = head.find("biased;").unwrap();
            let shutdown_at = head
                .find("shutdown.changed()")
                .expect("a poll-loop select must have a shutdown arm");
            // The monitor-only fan loop also waits on its read (DEC-514).
            let other_at = head
                .find("tick.tick()")
                .or_else(|| head.find("joined = &mut pass"))
                .expect("...and a tick or read arm");
            assert!(
                biased_at < shutdown_at && shutdown_at < other_at,
                "with `biased` the arms are polled in written order, so the shutdown \
                 arm must come FIRST — select #{n} has it after the tick, which makes \
                 `biased` actively worse than none"
            );
        }
    }

    /// [SAFETY] `HID-a`: when the CPU's sensor and a drive's swap numbers, the
    /// CPU's temperature is never the drive's, and it is found again at once:
    /// well before the no-sensor floor would start.
    #[tokio::test(start_paused = true)]
    async fn a_sensor_whose_number_goes_to_another_chip_is_not_believed() {
        use crate::hwmon::device_identity::fake_sys::FakeSys;
        let cpu = "pci0000:00/0000:00:18.3";
        let drive = "pci0000:00/0000:04:00.0/nvme/nvme0";
        let temp = |value, label| [("temp1_input", value), ("temp1_label", label)];
        let sys = FakeSys::new();
        sys.plug(cpu, 0, "k10temp", &temp("90000", "Tctl"));
        sys.plug(drive, 1, "nvme", &temp("38000", "Composite"));
        let h = spawn_poll_loop(sys.class());
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(sensor_by_label(&h.cache, "Tctl").unwrap().value_c, 90.0);

        sys.unplug(cpu, 0);
        sys.unplug(drive, 1);
        sys.plug(drive, 0, "nvme", &temp("38000", "Composite"));
        sys.plug(cpu, 1, "k10temp", &temp("95000", "Tctl"));
        for _ in 0..6 {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let cpu = sensor_by_label(&h.cache, "Tctl").expect("never evicted");
            assert!(cpu.value_c >= 90.0, "{} is the drive's", cpu.value_c);
        }
        assert_eq!(
            sensor_by_label(&h.cache, "Tctl").unwrap().value_c,
            95.0,
            "within three ticks"
        );
        stop(h).await;
    }

    /// [SAFETY] DEC-518: a cooler that is away for a few seconds loses its coolant
    /// reading at once, and gets it back by itself. Nothing else asks for a
    /// discovery while the CPU's sensor is there, and the coolant emergency and
    /// the curves on that sensor have no input until one runs.
    #[tokio::test(start_paused = true)]
    async fn a_sensor_is_found_again_however_long_its_device_was_away() {
        use crate::hwmon::device_identity::fake_sys::{usb_cooler, FakeSys};
        let temp = |value, label| [("temp1_input", value), ("temp1_label", label)];
        let sys = FakeSys::new();
        sys.plug(
            "pci0000:00/0000:00:18.3",
            0,
            "k10temp",
            &temp("55000", "Tctl"),
        );
        sys.plug(
            &usb_cooler(1, "2", 1),
            1,
            "kraken2023",
            &temp("33000", "Coolant temp"),
        );
        let h = spawn_poll_loop(sys.class());
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(sensor_by_label(&h.cache, "Coolant temp").is_some());

        sys.unplug(&usb_cooler(1, "2", 1), 1);
        tokio::time::sleep(Duration::from_secs(20)).await;
        assert!(
            sensor_by_label(&h.cache, "Coolant temp").is_none(),
            "evicted"
        );

        sys.plug(
            &usb_cooler(1, "2", 9),
            4,
            "kraken2023",
            &temp("61000", "Coolant temp"),
        );
        tokio::time::sleep(Duration::from_secs(4)).await;
        let back = sensor_by_label(&h.cache, "Coolant temp").expect("found without a rescan");
        assert_eq!(back.value_c, 61.0);
        stop(h).await;
    }

    /// `HID-a`: the speed and duty of a header come from its own device, or from
    /// nowhere.
    #[test]
    fn a_header_whose_device_is_gone_is_not_read() {
        use crate::hwmon::device_identity::fake_sys::FakeSys;
        let fan = [("pwm1", "102"), ("pwm1_enable", "2"), ("fan1_input", "900")];
        let sys = FakeSys::new();
        let chip = "platform/it87.2624";
        sys.plug(chip, 2, "it8696", &fan);
        let headers =
            crate::hwmon::pwm_discovery::discover_pwm_headers(&sys.class(), &Default::default())
                .unwrap();
        assert_eq!(read_hwmon_fan_states(&headers)[0].rpm, Some(900));
        sys.unplug(chip, 2);
        sys.plug(chip, 2, "another", &fan);
        assert!(read_hwmon_fan_states(&headers).is_empty());
    }

    async fn stop(h: PollHarness) {
        let _ = h.shutdown_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(5), h.handle).await;
    }

    fn sensor_by_label(
        cache: &StateCache,
        label: &str,
    ) -> Option<crate::health::state::CachedSensorReading> {
        cache
            .sensors_snapshot()
            .values()
            .find(|s| s.label == label)
            .cloned()
    }

    #[tokio::test(start_paused = true)]
    async fn the_poll_loop_publishes_its_interval_for_the_staleness_budget() {
        // DEC-269. The engine derives its CPU-reading staleness budget from this
        // value, and it used to be published by a line in `main.rs` that no test
        // could reach — deleting it left the entire suite green while the budget
        // silently reverted to its 1 s default. On a daemon polling slower than
        // that, the understated budget judges a healthy loop dead and forces
        // every fan to NO_SENSOR_SAFE_PCT. Publishing from the loop puts the
        // wiring somewhere a test can stand.
        let tmp = tempfile::tempdir().unwrap();
        write_k10temp(tmp.path(), 55.0);

        let cache = Arc::new(StateCache::new());
        assert_eq!(
            cache.cpu_temp_stale_after(),
            Duration::from_secs(5),
            "precondition: the default budget, before the loop publishes anything"
        );

        let rescan = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let history = Arc::new(crate::health::history::HistoryRing::new(16));
        let (cache2, root) = (cache.clone(), tmp.path().to_path_buf());
        let handle = tokio::spawn(async move {
            hwmon_poll_loop(
                cache2,
                history,
                Default::default(),
                Default::default(),
                &root,
                &no_dmi(),
                Duration::from_secs(4),
                rescan,
                shutdown_rx,
            )
            .await;
        });

        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            cache.cpu_temp_stale_after(),
            Duration::from_secs(20),
            "the loop must publish its own interval (4 s x 5), not leave the default"
        );

        let _ = shutdown_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
    }

    /// Per-tick reads must use the cached descriptor set: changing a label
    /// file after discovery is invisible until a refresh trigger, while
    /// values stay fresh.
    #[tokio::test(start_paused = true)]
    async fn poll_loop_uses_cached_descriptors_between_ticks() {
        let tmp = tempfile::tempdir().unwrap();
        write_k10temp(tmp.path(), 55.0);
        let h = spawn_poll_loop(tmp.path().to_path_buf());

        // Tick 1 fires immediately (interval semantics) — wait past it.
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            sensor_by_label(&h.cache, "Tctl").is_some(),
            "initial discovery"
        );

        // Mutate the label (descriptor metadata) AND the value.
        fs::write(tmp.path().join("hwmon0/temp1_label"), "Changed\n").unwrap();
        fs::write(tmp.path().join("hwmon0/temp1_input"), "65000\n").unwrap();
        tokio::time::sleep(Duration::from_millis(1000)).await; // tick 2

        let s = sensor_by_label(&h.cache, "Tctl")
            .expect("label must come from the cached descriptor, not a re-read");
        assert!(
            (s.value_c - 65.0).abs() < f64::EPSILON,
            "values must stay fresh"
        );
        assert!(
            sensor_by_label(&h.cache, "Changed").is_none(),
            "no re-discovery without a trigger (DEC-133)"
        );

        stop(h).await;
    }

    /// DEC-156: a discovered coolant sensor populates `AioPumpState` and sets
    /// the `aio` subsystem freshness timestamp via the live poll loop (wires the
    /// previously-dead `update_aio`).
    #[tokio::test(start_paused = true)]
    async fn poll_loop_populates_aio_state_for_kraken() {
        let tmp = tempfile::tempdir().unwrap();
        write_k10temp(tmp.path(), 55.0); // CPU sensor present
        write_kraken(tmp.path(), 33.0); // NZXT Kraken coolant
        let h = spawn_poll_loop(tmp.path().to_path_buf());

        tokio::time::sleep(Duration::from_millis(500)).await; // tick 1

        let snap = h.cache.snapshot();
        assert!(snap.aio.detected, "kraken coolant must mark AIO detected");
        assert_eq!(snap.aio.coolant_temp_c, Some(33.0));
        assert!(
            snap.subsystem_timestamps.aio.is_some(),
            "aio subsystem freshness must be set"
        );

        stop(h).await;
    }

    /// Without a coolant sensor, the loop must NOT fabricate AIO freshness.
    #[tokio::test(start_paused = true)]
    async fn poll_loop_leaves_aio_unset_without_coolant() {
        let tmp = tempfile::tempdir().unwrap();
        write_k10temp(tmp.path(), 55.0);
        let h = spawn_poll_loop(tmp.path().to_path_buf());

        tokio::time::sleep(Duration::from_millis(500)).await; // tick 1

        let snap = h.cache.snapshot();
        assert!(!snap.aio.detected);
        assert!(snap.subsystem_timestamps.aio.is_none());

        stop(h).await;
    }

    /// The /hwmon/rescan flag forces a descriptor refresh on the next tick
    /// and is consumed by the loop.
    #[tokio::test(start_paused = true)]
    async fn poll_loop_rediscovers_on_rescan_flag() {
        let tmp = tempfile::tempdir().unwrap();
        write_k10temp(tmp.path(), 55.0);
        let h = spawn_poll_loop(tmp.path().to_path_buf());

        tokio::time::sleep(Duration::from_millis(500)).await; // tick 1
        fs::write(tmp.path().join("hwmon0/temp1_label"), "Renamed\n").unwrap();
        h.rescan.store(true, std::sync::atomic::Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(1000)).await; // tick 2

        assert!(
            sensor_by_label(&h.cache, "Renamed").is_some(),
            "rescan flag must trigger re-discovery"
        );
        assert!(
            !h.rescan.load(std::sync::atomic::Ordering::SeqCst),
            "flag must be consumed"
        );

        stop(h).await;
    }

    /// [SAFETY] DEC-272 (register row 01-c) — the CALL SITE, not the helper.
    ///
    /// `StateCache::retain_sensors` has its own unit test; this asserts the poll
    /// loop actually calls it. Deleting the call left that unit test green, which
    /// is the recurring failure mode the project rulebook names: a thoroughly tested pure
    /// helper that no production path invokes is an untested rule.
    #[tokio::test(start_paused = true)]
    async fn a_vanished_sensor_is_evicted_from_the_cache_on_rediscovery() {
        let tmp = tempfile::tempdir().unwrap();
        write_k10temp(tmp.path(), 55.0);
        write_nvme(tmp.path());
        let h = spawn_poll_loop(tmp.path().to_path_buf());

        tokio::time::sleep(Duration::from_millis(500)).await; // tick 1
        assert!(
            sensor_by_label(&h.cache, "Composite").is_some(),
            "precondition: the nvme sensor was discovered"
        );

        // The device goes away entirely — a module unload, not a read failure.
        // The DEC-193 tracker FORGETS a genuinely unbound descriptor, so nothing
        // quarantines this and nothing used to evict it.
        fs::remove_dir_all(tmp.path().join("hwmon1")).unwrap();
        h.rescan.store(true, std::sync::atomic::Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(1000)).await; // tick 2

        assert!(
            sensor_by_label(&h.cache, "Composite").is_none(),
            "a vanished sensor's reading must not linger in the cache — that is \
             what kept CpuReading::Absent unreachable"
        );
        assert!(
            sensor_by_label(&h.cache, "Tctl").is_some(),
            "eviction must be surgical: the surviving sensor stays"
        );

        stop(h).await;
    }

    /// [SAFETY] DEC-272 round 2 — a chip that cannot be ENUMERATED is not a chip
    /// that is GONE, and only the second may evict.
    ///
    /// `discover_sensors` logs and skips a chip whose own metadata read fails, so
    /// one bad chip cannot blind the daemon to the rest — but it then returns
    /// `Ok` with a *partial* set that is indistinguishable from a complete one.
    /// Row 01-c's eviction used that set as proof a sensor no longer exists, so a
    /// single transient sysfs failure on the CPU chip evicted a live Tctl. That
    /// matters far beyond a missing row on `/status`: the reading becomes
    /// `CpuReading::Absent` rather than `Stale`, and `safety_tick` deliberately
    /// excludes `Absent` from DEC-269's stale-hold — so a latched thermal emergency
    /// drops from a forced 100% to `NO_SENSOR_SAFE_PCT` (40%) and back on
    /// rediscovery. That is the 100/40/100 flap DEC-269 was written to remove,
    /// reachable from one failed read.
    ///
    /// Phase 2 pins that the suspension is TEMPORARY, not a disabling of 01-c: a
    /// later clean pass evicts a genuinely removed chip. The complementary half —
    /// that a removed directory evicts immediately — is
    /// `a_vanished_sensor_is_evicted_from_the_cache_on_rediscovery` above.
    #[tokio::test(start_paused = true)]
    async fn a_chip_that_failed_to_enumerate_is_not_treated_as_vanished() {
        let tmp = tempfile::tempdir().unwrap();
        write_k10temp(tmp.path(), 55.0);
        write_nvme(tmp.path());
        let h = spawn_poll_loop(tmp.path().to_path_buf());

        tokio::time::sleep(Duration::from_millis(500)).await; // tick 1
        assert!(
            sensor_by_label(&h.cache, "Tctl").is_some(),
            "precondition: the CPU sensor was discovered"
        );

        // Phase 1: the CPU chip's own `name` read fails. The directory is still
        // there — this is a transient sysfs error, not an unbind.
        fs::remove_file(tmp.path().join("hwmon0/name")).unwrap();
        h.rescan.store(true, std::sync::atomic::Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(1000)).await; // tick 2

        assert!(
            sensor_by_label(&h.cache, "Tctl").is_some(),
            "a chip that merely failed to enumerate must NOT be evicted — evicting \
             it yields CpuReading::Absent, which DEC-269's stale-hold excludes, so a \
             latched thermal emergency falls from 100% to the 40% no-sensor floor"
        );

        // Phase 2: the chip read recovers AND the nvme device is genuinely removed.
        // The next pass is complete, so eviction resumes and takes the real casualty.
        fs::write(tmp.path().join("hwmon0/name"), "k10temp\n").unwrap();
        fs::remove_dir_all(tmp.path().join("hwmon1")).unwrap();
        h.rescan.store(true, std::sync::atomic::Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(1000)).await; // tick 3

        assert!(
            sensor_by_label(&h.cache, "Composite").is_none(),
            "suspension must be temporary: a clean pass still evicts a vanished sensor"
        );
        assert!(
            sensor_by_label(&h.cache, "Tctl").is_some(),
            "the recovered CPU sensor stays"
        );

        stop(h).await;
    }

    /// [SAFETY] DEC-272 round 2 — an unreadable LABEL must not rename a sensor.
    ///
    /// The chip-name read is not the only one that can fail. `tempN_label` feeds
    /// both `build_stable_id` and the `SensorKind` classification, and it used to
    /// default to "" on a failed read — silently renaming `…:Tctl` to `…:` and,
    /// on chips that classify by label, demoting a `CpuTemp` to `MbTemp`. The chip
    /// enumerates Ok either way, so the pass looks complete and eviction drops the
    /// original id on false evidence. For a CPU sensor that is `CpuReading::Absent`
    /// and the 100/40 flap DEC-269 removed, reached one attribute below the guard
    /// that was supposed to stop it.
    ///
    /// The label is made a DIRECTORY rather than chmod 000 deliberately: a read of
    /// a directory fails with EISDIR for root too, so the fixture holds whatever
    /// user the suite runs as.
    #[tokio::test(start_paused = true)]
    async fn an_unreadable_label_does_not_rename_a_sensor() {
        let tmp = tempfile::tempdir().unwrap();
        write_k10temp(tmp.path(), 55.0);
        let h = spawn_poll_loop(tmp.path().to_path_buf());

        tokio::time::sleep(Duration::from_millis(500)).await; // tick 1
        let before = sensor_by_label(&h.cache, "Tctl").expect("precondition: Tctl discovered");

        // The label file becomes unreadable while still existing.
        let label = tmp.path().join("hwmon0/temp1_label");
        fs::remove_file(&label).unwrap();
        fs::create_dir(&label).unwrap();
        h.rescan.store(true, std::sync::atomic::Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(1000)).await; // tick 2

        let after = sensor_by_label(&h.cache, "Tctl");
        assert!(
            after.is_some(),
            "an unreadable label must not evict or rename the sensor"
        );
        assert_eq!(
            after.unwrap().id,
            before.id,
            "the stable id must not change when only the label read failed"
        );
        assert_eq!(
            before.kind,
            SensorKind::CpuTemp,
            "precondition: it was classified from the label"
        );

        stop(h).await;
    }

    /// [SAFETY] DEC-272 round 2 — protection is PER-CHIP, not a global suspension.
    ///
    /// The test above skips the CPU chip, and that is the case that self-heals:
    /// a missing CpuTemp descriptor sets `cpu_temp_missing`, which re-runs
    /// discovery every tick until it comes back. A NON-CPU chip has no such
    /// trigger — it contributes no descriptors, so it can never produce a read
    /// failure, never reaches `failure_tracker.wants_rediscovery()`, and never
    /// re-triggers a pass. A global "the descriptor list is untrusted" flag would
    /// therefore latch off for the rest of the process and silently stop evicting
    /// EVERY other chip's vanished sensors — re-opening row 01-c by the back door,
    /// which is the bug this whole mechanism exists to close.
    ///
    /// So the assertion that matters is not "the unreadable chip survived" but
    /// "the unreadable chip survived AND a genuinely removed one still went",
    /// in the same pass.
    #[tokio::test(start_paused = true)]
    async fn an_unreadable_chip_does_not_stop_other_sensors_being_evicted() {
        let tmp = tempfile::tempdir().unwrap();
        write_k10temp(tmp.path(), 55.0);
        write_nvme(tmp.path());
        // A third chip, so one can be unreadable and another genuinely removed.
        let third = tmp.path().join("hwmon2");
        fs::create_dir_all(&third).unwrap();
        fs::write(third.join("name"), "acpitz\n").unwrap();
        fs::write(third.join("temp1_input"), "42000\n").unwrap();
        fs::write(third.join("temp1_label"), "Ambient\n").unwrap();

        let h = spawn_poll_loop(tmp.path().to_path_buf());
        tokio::time::sleep(Duration::from_millis(500)).await; // tick 1
        for label in ["Tctl", "Composite", "Ambient"] {
            assert!(
                sensor_by_label(&h.cache, label).is_some(),
                "precondition: {label} was discovered"
            );
        }

        // nvme: present but unreadable (transient). acpitz: genuinely removed.
        // The CPU chip stays healthy throughout, so `cpu_temp_missing` never fires
        // and this pass runs only because of the explicit rescan.
        fs::remove_file(tmp.path().join("hwmon1/name")).unwrap();
        fs::remove_dir_all(tmp.path().join("hwmon2")).unwrap();
        h.rescan.store(true, std::sync::atomic::Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(1000)).await; // tick 2

        assert!(
            sensor_by_label(&h.cache, "Composite").is_some(),
            "a chip that merely failed to enumerate must be protected from eviction"
        );
        assert!(
            sensor_by_label(&h.cache, "Ambient").is_none(),
            "...but that protection must not extend to a chip that genuinely went \
             away in the same pass — a global suspension would keep this cached \
             forever, which is row 01-c re-opened"
        );
        assert!(
            sensor_by_label(&h.cache, "Tctl").is_some(),
            "the healthy CPU sensor is untouched"
        );

        stop(h).await;
    }

    /// [SAFETY] DEC-272 — the adjudication of register row 01-d.
    ///
    /// 01-d's concern is that `hottest_cpu_reading` lets fresh win outright, so a
    /// frozen Tctl at 106 C beside a fresh Tccd at 61 C yields `Fresh(61)` and
    /// releases the emergency. That reduction is pinned as deliberate by
    /// `a_stale_sensor_does_not_mask_a_fresh_hotter_one`; `max(fresh, stale)` is
    /// explicitly NOT the fix, because it reinstates the frozen-value-holds-the-
    /// latch bug DEC-269 removed.
    ///
    /// What makes that safe is that the frozen sibling cannot PERSIST, and this is
    /// the test for that claim. A CPU sensor that reads fine and then stops is
    /// quarantined and evicted within a bounded number of ticks, so it stops
    /// contributing to the reduce rather than sitting in it at 106 C forever.
    /// Together with `a_vanished_sensor_is_evicted_from_the_cache_on_rediscovery`
    /// (the descriptor-disappears case, which nothing used to evict at all) the
    /// window is bounded at both ends — which is why 01-d closes as NON-ISSUE
    /// rather than growing a new threshold on the safety ladder.
    ///
    /// It has to start READABLE. A sensor that never reads is never cached, so
    /// asserting it is absent afterwards would pass vacuously and prove nothing.
    #[tokio::test(start_paused = true)]
    async fn a_hot_cpu_sensor_that_stops_reading_cannot_linger_as_a_frozen_sibling() {
        let tmp = tempfile::tempdir().unwrap();
        write_k10temp(tmp.path(), 55.0);

        // A second CPU-chip sensor, initially readable and HOT — the frozen
        // sibling 01-d is about.
        let hot = tmp.path().join("hwmon2");
        fs::create_dir_all(&hot).unwrap();
        fs::write(hot.join("name"), "k10temp\n").unwrap();
        fs::write(hot.join("temp1_input"), "106000\n").unwrap();
        fs::write(hot.join("temp1_label"), "Tccd1\n").unwrap();

        let h = spawn_poll_loop(tmp.path().to_path_buf());
        tokio::time::sleep(Duration::from_millis(500)).await; // tick 1
        let seeded = sensor_by_label(&h.cache, "Tccd1").expect("precondition: it was discovered");
        assert!(
            (seeded.value_c - 106.0).abs() < f64::EPSILON,
            "precondition: it is cached at its hot value"
        );

        // Now it stops reading, without its descriptor going away.
        fs::write(hot.join("temp1_input"), "garbage\n").unwrap();
        let ticks = crate::constants::SENSOR_READ_FAIL_REDISCOVER_STREAK + 4;
        for _ in 0..ticks {
            tokio::time::sleep(Duration::from_millis(1000)).await;
        }

        assert!(
            sensor_by_label(&h.cache, "Tccd1").is_none(),
            "a frozen hot CPU sibling must be evicted within the quarantine bound, \
             not left in the reduce the thermal-emergency rule runs over"
        );
        assert!(
            sensor_by_label(&h.cache, "Tctl").is_some(),
            "the readable CPU sensor stays in service"
        );

        stop(h).await;
    }

    /// [SAFETY] DEC-272 (register row 01-c) — the trap in the eviction, pinned.
    ///
    /// NVML temperatures (DEC-204) are merged into each tick's readings but have
    /// NO entry in the descriptor set: they are minted from the driver, not
    /// discovered from sysfs. Retaining on the descriptor set alone therefore
    /// evicts every NVIDIA sensor on every single tick — the eviction would
    /// silently delete a live sensor feed. The retain set has to be the union.
    #[tokio::test(start_paused = true)]
    async fn an_nvml_sensor_survives_eviction_despite_having_no_descriptor() {
        let tmp = tempfile::tempdir().unwrap();
        write_k10temp(tmp.path(), 55.0);
        let h = spawn_poll_loop_with_nvml(tmp.path().to_path_buf(), Arc::new(StaticNvml));

        tokio::time::sleep(Duration::from_millis(500)).await; // tick 1
        assert!(
            sensor_by_label(&h.cache, "GPU").is_some(),
            "precondition: the NVML sensor reached the cache"
        );

        // Several more ticks, each of which runs the eviction.
        tokio::time::sleep(Duration::from_millis(3000)).await;
        assert!(
            sensor_by_label(&h.cache, "GPU").is_some(),
            "an NVML sensor has no descriptor, so retaining on descriptors alone \
             would evict it every tick"
        );

        stop(h).await;
    }

    /// A descriptor failing value-reads for the configured streak triggers
    /// one re-discovery (device unbound mid-session).
    #[tokio::test(start_paused = true)]
    async fn poll_loop_rediscovers_after_read_failure_streak() {
        let tmp = tempfile::tempdir().unwrap();
        write_k10temp(tmp.path(), 55.0);
        let h = spawn_poll_loop(tmp.path().to_path_buf());

        tokio::time::sleep(Duration::from_millis(500)).await; // tick 1
                                                              // Device vanishes; a different chip appears (not yet discovered).
        fs::remove_file(tmp.path().join("hwmon0/temp1_input")).unwrap();
        write_nvme(tmp.path());

        // Streak builds one failed tick at a time, then the next tick
        // re-discovers: STREAK ticks + 1 + margin.
        let ticks = crate::constants::SENSOR_READ_FAIL_REDISCOVER_STREAK + 2;
        for _ in 0..ticks {
            tokio::time::sleep(Duration::from_millis(1000)).await;
        }

        assert!(
            sensor_by_label(&h.cache, "Composite").is_some(),
            "read-failure streak must trigger re-discovery and pick up the new chip"
        );

        stop(h).await;
    }

    /// DEC-193: a sensor present in sysfs but failing every read (an `ath12k`
    /// WiFi temp while the radio is down) is quarantined — surfaced as
    /// unavailable, kept out of `sensors`, and it stops driving re-discovery so
    /// it no longer spams the journal. We prove the loop is no longer
    /// re-discovering by adding a fresh chip *after* quarantine and asserting it
    /// is NOT picked up — a still-re-discovering loop would surface it.
    /// 294-c, at the CALL SITE. The predicate has its own unit tests in
    /// `hwmon::plausibility`; this drives the real `hwmon_poll_loop` against a
    /// real sysfs fixture, so deleting the call in the loop reds it.
    ///
    /// That distinction is the point. The project rulebook § Hard-won lessons records
    /// "extracting a rule into a testable function does NOT test the call site"
    /// as having recurred five times in this project; a green predicate with a
    /// deleted call site is exactly that failure.
    ///
    /// The fixture is the documented Zen 3 fault (launchpad#1918065): a k10temp
    /// pinned at 0 C beside a board reading 45 C. Both READ fine — nothing
    /// upstream can tell them apart, which is why the rejection has to happen
    /// where both readings are visible at once.
    #[tokio::test(start_paused = true)]
    async fn poll_loop_quarantines_an_implausibly_low_cpu_sensor() {
        let tmp = tempfile::tempdir().unwrap();
        write_k10temp(tmp.path(), 0.0);
        write_board_temp(tmp.path(), 45.0);
        let h = spawn_poll_loop(tmp.path().to_path_buf());

        let ticks = crate::constants::SENSOR_READ_FAIL_REDISCOVER_STREAK + 4;
        for _ in 0..ticks {
            tokio::time::sleep(Duration::from_millis(1000)).await;
        }

        let snap = h.cache.snapshot();
        assert!(
            snap.unavailable_sensors
                .iter()
                .any(|s| s.id.contains("k10temp")),
            "a CPU sensor pinned at 0 C beside a 45 C board must be quarantined; \
             unavailable={:?}",
            snap.unavailable_sensors
        );
        assert!(
            !snap.sensors.values().any(|s| s.chip_name == "k10temp"),
            "an implausible reading must never be served as a live CPU temperature — \
             serving it resets no_cpu_sensor_cycles and silently suppresses the \
             no-sensor floor, which is the whole fault 294-c exists to fix"
        );
        assert!(
            snap.sensors.values().any(|s| s.chip_name == "nct6776"),
            "the board sensor it was judged against must stay in service — a filter \
             that quarantined the witness too would pass the assertion above for the \
             wrong reason"
        );
    }

    /// The other half of `294-c`, and the half that matters for safety: a
    /// quarantined CPU sensor must come BACK when it reads sanely again.
    ///
    /// A filter that could strand a CPU sensor out of service permanently would
    /// be a worse fault than the one it fixes — the machine would run with no CPU
    /// temperature and sit on the no-sensor 40% floor forever. Recovery works by
    /// construction (a quarantined sensor keeps its descriptor, so it is still
    /// read every tick, and a plausible reading simply never enters `failures`),
    /// but "by construction" is a claim, and this asserts it.
    ///
    /// Asserts the PRESENCE of the quarantine first, so the recovery assertion
    /// cannot pass vacuously against a sensor that was never quarantined —
    /// the project rulebook § Hard-won lessons.
    #[tokio::test(start_paused = true)]
    async fn a_quarantined_cpu_sensor_recovers_when_it_reads_sanely_again() {
        let tmp = tempfile::tempdir().unwrap();
        write_k10temp(tmp.path(), 0.0);
        write_board_temp(tmp.path(), 45.0);
        let h = spawn_poll_loop(tmp.path().to_path_buf());

        let ticks = crate::constants::SENSOR_READ_FAIL_REDISCOVER_STREAK + 4;
        for _ in 0..ticks {
            tokio::time::sleep(Duration::from_millis(1000)).await;
        }
        assert!(
            h.cache
                .snapshot()
                .unavailable_sensors
                .iter()
                .any(|s| s.id.contains("k10temp")),
            "precondition: the implausible sensor must actually be quarantined first"
        );

        // The channel starts reading a real temperature.
        write_k10temp(tmp.path(), 42.0);
        for _ in 0..4 {
            tokio::time::sleep(Duration::from_millis(1000)).await;
        }

        let snap = h.cache.snapshot();
        assert!(
            !snap
                .unavailable_sensors
                .iter()
                .any(|s| s.id.contains("k10temp")),
            "a sensor that reads sanely again must leave the quarantine; \
             unavailable={:?}",
            snap.unavailable_sensors
        );
        assert!(
            snap.sensors.values().any(|s| s.chip_name == "k10temp"),
            "and must be served as a live CPU reading again, or the thermal ladder \
             stays blind for the life of the process"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn poll_loop_quarantines_present_but_unreadable_sensor() {
        let tmp = tempfile::tempdir().unwrap();
        // Readable CPU sensor → no cpu_temp_missing trigger forcing per-tick
        // discovery, isolating the failure-driven re-discovery path.
        write_k10temp(tmp.path(), 55.0);
        write_unreadable_chip(tmp.path(), "hwmon3", "ath12k_hwmon");
        let h = spawn_poll_loop(tmp.path().to_path_buf());

        // Advance past STREAK + the single re-discovery + quarantine.
        let ticks = crate::constants::SENSOR_READ_FAIL_REDISCOVER_STREAK + 4;
        for _ in 0..ticks {
            tokio::time::sleep(Duration::from_millis(1000)).await;
        }

        let snap = h.cache.snapshot();
        assert!(
            sensor_by_label(&h.cache, "Tctl").is_some(),
            "the readable CPU sensor stays in service"
        );
        assert_eq!(
            snap.unavailable_sensors.len(),
            1,
            "the unreadable WiFi temp must be quarantined as unavailable"
        );
        assert!(snap.unavailable_sensors[0].id.contains("ath12k_hwmon"));
        assert!(snap.unavailable_sensors[0]
            .reason
            .contains("invalid temperature"));
        assert!(
            !snap.sensors.values().any(|s| s.chip_name == "ath12k_hwmon"),
            "an unreadable sensor must never be served as a live reading"
        );

        // A new chip appears AFTER quarantine. Because the WiFi temp is
        // quarantined (no re-discovery) and the CPU sensor is present (no
        // cpu_temp_missing trigger), the loop performs NO discovery — so the new
        // chip stays invisible. This is the anti-spam property at the loop level.
        write_nvme(tmp.path());
        for _ in 0..(crate::constants::SENSOR_READ_FAIL_REDISCOVER_STREAK + 2) {
            tokio::time::sleep(Duration::from_millis(1000)).await;
        }
        assert!(
            sensor_by_label(&h.cache, "Composite").is_none(),
            "a quarantined sensor must stop driving re-discovery (no journal spam)"
        );
        assert_eq!(
            h.cache.snapshot().unavailable_sensors.len(),
            1,
            "the quarantine stays stable — surfaced once, not re-churned"
        );

        stop(h).await;
    }

    /// While no CpuTemp descriptor is cached, the loop re-discovers every
    /// tick — a late-loading k10temp must appear without any flag, so the
    /// no-sensor 40% fallback can release (P0-R1).
    #[tokio::test(start_paused = true)]
    async fn poll_loop_rediscovers_while_no_cpu_sensor_cached() {
        let tmp = tempfile::tempdir().unwrap();
        write_nvme(tmp.path()); // non-CPU only
        let h = spawn_poll_loop(tmp.path().to_path_buf());

        tokio::time::sleep(Duration::from_millis(500)).await; // tick 1
        assert!(sensor_by_label(&h.cache, "Composite").is_some());

        // CPU sensor module loads late.
        write_k10temp(tmp.path(), 60.0);
        tokio::time::sleep(Duration::from_millis(1000)).await; // tick 2

        assert!(
            sensor_by_label(&h.cache, "Tctl").is_some(),
            "missing-CpuTemp trigger must re-discover every tick"
        );

        stop(h).await;
    }

    /// DEC-294: pins the PRODUCTION wiring, not the rule.
    ///
    /// `classify_chip` and `discover_sensors_with_vendor` are unit-tested
    /// elsewhere. Neither proves the poll loop actually *passes* a DMI-derived
    /// vendor into discovery — and if it stopped doing so (a refactor passing
    /// `""`, which `discover_sensors` still offers), the whole mitigation would
    /// be off on every real machine with the suite fully green. That is the
    /// "extracting a rule into a testable function does NOT test the call site"
    /// failure recorded in the project rulebook § Hard-won lessons, which has recurred
    /// five times; both reviewers raised it independently on this change.
    ///
    /// Asserts the PECI half too: demoting CPUTIN is only correct because the
    /// board keeps a usable CPU sensor.
    #[tokio::test]
    async fn poll_loop_passes_the_dmi_vendor_into_classification() {
        let tmp = tempfile::tempdir().unwrap();
        let hwmon0 = tmp.path().join("hwmon0");
        fs::create_dir_all(&hwmon0).unwrap();
        fs::write(hwmon0.join("name"), "nct6776\n").unwrap();
        fs::write(hwmon0.join("temp1_input"), "115000\n").unwrap();
        fs::write(hwmon0.join("temp1_label"), "CPUTIN\n").unwrap();
        fs::write(hwmon0.join("temp2_input"), "45000\n").unwrap();
        fs::write(hwmon0.join("temp2_label"), "PECI Agent 0\n").unwrap();

        // A fixture DMI tree, never the host's — the rule is vendor-gated, so a
        // test reading real DMI would behave differently on an ASUS machine.
        let dmi = tempfile::tempdir().unwrap();
        fs::write(dmi.path().join("board_vendor"), "ASUSTeK COMPUTER INC.\n").unwrap();

        let h = spawn_poll_loop_with_dmi(tmp.path().to_path_buf(), dmi.path().to_path_buf());
        tokio::time::sleep(Duration::from_millis(500)).await;

        let cputin = sensor_by_label(&h.cache, "CPUTIN").expect("CPUTIN must be discovered");
        assert_eq!(
            cputin.kind,
            SensorKind::MbTemp,
            "the loop did not pass the DMI vendor into discovery — the DEC-294 \
             demotion is off on every real machine"
        );
        let peci = sensor_by_label(&h.cache, "PECI Agent 0").expect("PECI must be discovered");
        assert_eq!(
            peci.kind,
            SensorKind::CpuTemp,
            "demoting CPUTIN is only safe while the board keeps a usable CPU sensor"
        );

        stop(h).await;
    }

    fn fake_intel_gpu(
        hwmon_path: std::path::PathBuf,
        bdf: &str,
        has_fan_rpm: bool,
    ) -> IntelGpuInfo {
        IntelGpuInfo {
            pci_bdf: bdf.to_string(),
            pci_device_id: 0xE20B,
            pci_revision: 0,
            pci_class: 0x030000,
            marketing_name: Some("Arc B580".into()),
            driver: "xe".into(),
            hwmon_path,
            is_discrete: true,
            has_fan_rpm,
            pwm_exposed: false,
        }
    }

    #[test]
    fn read_intel_fan_states_reads_rpm_with_intel_prefix() {
        let tmp = tempfile::tempdir().unwrap();
        let hwmon = tmp.path().join("hwmon3");
        fs::create_dir_all(&hwmon).unwrap();
        fs::write(hwmon.join("fan1_input"), "1234\n").unwrap();

        let gpus = [fake_intel_gpu(hwmon, "0000:03:00.0", true)];
        let states = read_intel_fan_states(&gpus);

        assert_eq!(states.len(), 1);
        assert_eq!(states[0].id, "intel_gpu:0000:03:00.0");
        assert_eq!(states[0].rpm, Some(1234));
        // Read-only: never a commanded percentage.
        assert_eq!(states[0].last_commanded_pct, None);
        // hwmon RPM source has no duty readback — duty_pct is NVML-only.
        assert_eq!(states[0].duty_pct, None);
    }

    #[test]
    fn read_intel_fan_states_skips_fanless_gpu() {
        let tmp = tempfile::tempdir().unwrap();
        let hwmon = tmp.path().join("hwmon3");
        fs::create_dir_all(&hwmon).unwrap();

        let gpus = [fake_intel_gpu(hwmon, "0000:03:00.0", false)];
        assert!(read_intel_fan_states(&gpus).is_empty());
    }

    #[test]
    fn read_intel_fan_states_missing_file_yields_none_rpm() {
        // has_fan_rpm true at detection, but the file vanished by poll time.
        let tmp = tempfile::tempdir().unwrap();
        let hwmon = tmp.path().join("hwmon3");
        fs::create_dir_all(&hwmon).unwrap();

        let gpus = [fake_intel_gpu(hwmon, "0000:03:00.0", true)];
        let states = read_intel_fan_states(&gpus);
        assert_eq!(states.len(), 1);
        assert_eq!(states[0].rpm, None);
    }

    fn fake_nouveau_gpu(
        hwmon_path: std::path::PathBuf,
        bdf: &str,
        has_fan_rpm: bool,
    ) -> NouveauGpuInfo {
        NouveauGpuInfo {
            pci_bdf: bdf.to_string(),
            hwmon_path,
            has_fan_rpm,
        }
    }

    #[test]
    fn read_nouveau_fan_states_reads_rpm_with_nvidia_prefix() {
        let tmp = tempfile::tempdir().unwrap();
        let hwmon = tmp.path().join("hwmon4");
        fs::create_dir_all(&hwmon).unwrap();
        fs::write(hwmon.join("fan1_input"), "1600\n").unwrap();

        let gpus = [fake_nouveau_gpu(hwmon, "0000:03:00.0", true)];
        let states = read_nouveau_fan_states(&gpus);

        assert_eq!(states.len(), 1);
        assert_eq!(states[0].id, "nvidia_gpu:0000:03:00.0");
        assert_eq!(states[0].rpm, Some(1600));
        // Read-only: never a commanded percentage.
        assert_eq!(states[0].last_commanded_pct, None);
        // nouveau fan1_input has no duty readback — duty_pct is NVML-only.
        assert_eq!(states[0].duty_pct, None);
    }

    #[test]
    fn read_nouveau_fan_states_skips_fanless_gpu() {
        let tmp = tempfile::tempdir().unwrap();
        let hwmon = tmp.path().join("hwmon4");
        fs::create_dir_all(&hwmon).unwrap();

        let gpus = [fake_nouveau_gpu(hwmon, "0000:03:00.0", false)];
        assert!(read_nouveau_fan_states(&gpus).is_empty());
    }

    #[test]
    fn read_nouveau_fan_states_missing_file_yields_none_rpm() {
        // has_fan_rpm true at detection, but the file vanished by poll time.
        let tmp = tempfile::tempdir().unwrap();
        let hwmon = tmp.path().join("hwmon4");
        fs::create_dir_all(&hwmon).unwrap();

        let gpus = [fake_nouveau_gpu(hwmon, "0000:03:00.0", true)];
        let states = read_nouveau_fan_states(&gpus);
        assert_eq!(states.len(), 1);
        assert_eq!(states[0].rpm, None);
    }

    #[test]
    fn to_cached_maps_nvidia_source_to_nvidia_label() {
        // A nouveau GPU temp's `source` must survive the SensorReading ->
        // CachedSensorReading conversion so `/sensors` reports "nvidia_gpu"
        // (DEC-204) — a wrong/omitted arm would silently retag it as hwmon.
        let reading = SensorReading {
            id: "nvidia_gpu:nouveau:temp1".into(),
            kind: SensorKind::GpuTemp,
            label: "temp1".into(),
            value_c: 42.0,
            read_at: Instant::now(),
            source: crate::hwmon::types::SensorSource::NvidiaGpu,
            chip_name: "nouveau".into(),
            temp_type: None,
            thresholds: None,
        };
        let cached = to_cached(&reading);
        assert_eq!(cached.source, DeviceLabel::NvidiaGpu);
        assert_eq!(cached.kind, SensorKind::GpuTemp);
    }

    #[test]
    fn read_nvml_states_produces_temp_and_fan() {
        use crate::hwmon::nvml::{FakeNvml, NvmlReading};
        let backend = FakeNvml::new(vec![NvmlReading {
            pci_bdf: "0000:03:00.0".into(),
            temp_c: Some(61.0),
            fan_duty_pct: Some(55),
            fan_rpm: Some(1800),
        }]);
        let (temps, fans) = read_nvml_states(&backend);

        assert_eq!(temps.len(), 1);
        assert_eq!(temps[0].id, "nvidia_gpu:0000:03:00.0:temp");
        assert_eq!(
            temps[0].source,
            crate::hwmon::types::SensorSource::NvidiaGpu
        );
        assert_eq!(temps[0].kind, SensorKind::GpuTemp);
        assert_eq!(temps[0].value_c, 61.0);

        assert_eq!(fans.len(), 1);
        assert_eq!(fans[0].id, "nvidia_gpu:0000:03:00.0");
        assert_eq!(fans[0].rpm, Some(1800));
        assert_eq!(fans[0].duty_pct, Some(55));
        // Read-only: never a commanded percentage.
        assert_eq!(fans[0].last_commanded_pct, None);
    }

    #[test]
    fn read_nvml_states_empty_backend_yields_nothing() {
        let (temps, fans) = read_nvml_states(&crate::hwmon::nvml::DisabledNvml);
        assert!(temps.is_empty());
        assert!(fans.is_empty());
    }

    #[test]
    fn read_nvml_states_temp_only_emits_no_fan() {
        use crate::hwmon::nvml::{FakeNvml, NvmlReading};
        // A GPU reporting temperature but no fan telemetry (fanless/unsupported):
        // a temp sensor appears, but no fan entity is fabricated.
        let backend = FakeNvml::new(vec![NvmlReading {
            pci_bdf: "0000:03:00.0".into(),
            temp_c: Some(50.0),
            fan_duty_pct: None,
            fan_rpm: None,
        }]);
        let (temps, fans) = read_nvml_states(&backend);
        assert_eq!(temps.len(), 1);
        assert!(fans.is_empty());
    }

    #[test]
    fn read_nvml_states_emits_fan_on_duty_only_or_rpm_only() {
        use crate::hwmon::nvml::{FakeNvml, NvmlReading};
        // Partial fan telemetry must still emit a fan entity — pins the `||`
        // emission gate (a `&&` regression would drop these). (a) duty %, no RPM
        // (common pre-R565); (b) RPM, no duty.
        let duty_only = FakeNvml::new(vec![NvmlReading {
            pci_bdf: "0000:03:00.0".into(),
            temp_c: None,
            fan_duty_pct: Some(60),
            fan_rpm: None,
        }]);
        let (_, fans) = read_nvml_states(&duty_only);
        assert_eq!(fans.len(), 1);
        assert_eq!(fans[0].duty_pct, Some(60));
        assert_eq!(fans[0].rpm, None);

        let rpm_only = FakeNvml::new(vec![NvmlReading {
            pci_bdf: "0000:03:00.0".into(),
            temp_c: None,
            fan_duty_pct: None,
            fan_rpm: Some(1500),
        }]);
        let (_, fans) = read_nvml_states(&rpm_only);
        assert_eq!(fans.len(), 1);
        assert_eq!(fans[0].rpm, Some(1500));
        assert_eq!(fans[0].duty_pct, None);
    }

    #[test]
    fn read_nvml_states_multi_gpu_distinct_ids() {
        use crate::hwmon::nvml::{FakeNvml, NvmlReading};
        let backend = FakeNvml::new(vec![
            NvmlReading {
                pci_bdf: "0000:03:00.0".into(),
                temp_c: Some(40.0),
                fan_duty_pct: Some(30),
                fan_rpm: None,
            },
            NvmlReading {
                pci_bdf: "0000:0a:00.0".into(),
                temp_c: Some(70.0),
                fan_duty_pct: Some(80),
                fan_rpm: None,
            },
        ]);
        let (temps, fans) = read_nvml_states(&backend);
        assert_eq!(temps.len(), 2);
        assert_eq!(fans.len(), 2);
        // Distinct BDFs → distinct fan ids (no collision/overwrite).
        assert_eq!(fans[0].id, "nvidia_gpu:0000:03:00.0");
        assert_eq!(fans[1].id, "nvidia_gpu:0000:0a:00.0");
        assert_eq!(temps[0].id, "nvidia_gpu:0000:03:00.0:temp");
        assert_eq!(temps[1].id, "nvidia_gpu:0000:0a:00.0:temp");
    }

    // ── DEC-265: the reconnect *trigger* arithmetic ──
    //
    // The block that decides WHEN to attempt a reconnect (threshold, backoff,
    // skip-cycles) had no test at all: the existing DEC-260 cases cover
    // `adopt_reconnected_transport`, i.e. what happens once an attempt is made.
    // The whole trigger could be deleted and the suite stayed green. Driving the
    // real loop needs a serial device, so the arithmetic is pinned directly —
    // but through the SAME function the loop calls, not a copy of it.
    //
    // DEC-266: the copy that used to live here had drifted into asserting the
    // opposite of production for `backoff == 0`. The loop's inline expression
    // was the SKIP decision (`skip_cycles == 0 || !cycle.is_multiple_of(..)`),
    // the mirror read as the ATTEMPT decision, and nothing could notice.
    use super::{
        attempts_reconnect_this_cycle as attempts_this_cycle, openfan_poll_loop_with,
        poll_attempt_failed, RECONNECT_THRESHOLD,
    };

    /// A transport whose every write panics, counting how many polls the loop
    /// issued before it gave up on polling.
    struct PanickingTransport(Arc<std::sync::atomic::AtomicU32>);

    impl SerialTransport for PanickingTransport {
        fn write_line(&mut self, _data: &str) -> Result<(), crate::error::SerialError> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            panic!("blocking poll task died");
        }
        fn read_line(&mut self, _t: Duration) -> Result<String, crate::error::SerialError> {
            unreachable!("write_line panics first")
        }
    }

    #[tokio::test]
    async fn the_loop_stops_polling_once_panics_reach_the_reconnect_threshold() {
        // DEC-266. The helper test below proves `poll_attempt_failed` classifies a
        // panicked task as a failure. It does NOT prove the loop still calls it —
        // and that distinction is exactly the mirror trap this release already fell
        // into once. So drive the REAL loop.
        //
        // Reverting the loop to the pre-DEC-265 per-arm accounting (panic arm does
        // not increment) makes it poll forever: the threshold is never reached, the
        // reconnect that might fix the fault is never attempted, and this assertion
        // fails on the poll count.
        let polls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let reconnects = Arc::new(std::sync::atomic::AtomicU32::new(0));

        let transport: Arc<parking_lot::Mutex<Box<dyn SerialTransport + Send>>> = Arc::new(
            parking_lot::Mutex::new(Box::new(PanickingTransport(polls.clone()))),
        );
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let r = reconnects.clone();
        let handle = tokio::spawn(openfan_poll_loop_with(
            Arc::new(StateCache::new()),
            transport,
            Duration::from_millis(1),
            Duration::from_millis(1),
            shutdown_rx,
            // Never finds anything, and never touches real hardware — the point is
            // to observe that the loop switched from polling to reconnecting.
            move |_cache, _t| {
                r.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                None
            },
            no_loans(),
            |_: &str| {},
        ));

        // Long enough for far more than RECONNECT_THRESHOLD ticks at 1 ms.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let _ = shutdown_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;

        let polled = polls.load(std::sync::atomic::Ordering::SeqCst);
        let tried_reconnect = reconnects.load(std::sync::atomic::Ordering::SeqCst);

        assert!(
            tried_reconnect > 0,
            "a task that panics every tick must eventually trigger a reconnect \
             attempt; it never did ({polled} polls, {tried_reconnect} reconnects) — \
             the panic outcome is not reaching the failure count"
        );
        assert!(
            polled <= RECONNECT_THRESHOLD + 2,
            "the loop kept polling ({polled} polls) past the reconnect threshold \
             of {RECONNECT_THRESHOLD} — panics are not being counted"
        );
    }

    #[test]
    fn a_panicked_poll_task_counts_toward_the_reconnect_threshold() {
        // DEC-265 regression. A blocking task that dies every tick is the one
        // failure that never self-heals, so it is the one that most needs to
        // reach the threshold — yet it used to be the only outcome that did not
        // count. The loop logged forever and never attempted the reconnect.
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let join_err = rt.block_on(async {
            tokio::spawn(async { panic!("blocking poll task died") })
                .await
                .expect_err("task should have panicked")
        });
        let panicked: Result<Result<u8, crate::error::SerialError>, tokio::task::JoinError> =
            Err(join_err);
        assert!(
            poll_attempt_failed(&panicked),
            "a panicked poll task must count as a failed poll"
        );
    }

    #[test]
    fn a_good_read_clears_the_failure_count_and_a_refused_one_does_not() {
        let good: Result<Result<u8, crate::error::SerialError>, tokio::task::JoinError> = Ok(Ok(7));
        assert!(
            !poll_attempt_failed(&good),
            "a successful poll must clear the failure count, not add to it"
        );

        // DEC-266: the ordinary disconnect — an unplugged or wedged controller
        // refusing the read. Asserting only the `Ok(Ok)` half left the most
        // common failure unpinned, and `result.is_err()` is the obvious
        // "simplification" of `!matches!(result, Ok(Ok(_)))`: it keeps the panic
        // case counting, so every other test stays green, while silently
        // disarming the reconnect trigger for every real serial error.
        let refused: Result<Result<u8, crate::error::SerialError>, tokio::task::JoinError> =
            Ok(Err(crate::error::SerialError::Timeout { timeout_ms: 100 }));
        assert!(
            poll_attempt_failed(&refused),
            "a refused read must count toward the reconnect threshold"
        );
    }

    /// OFS-b, the decision half. A short frame is a *successful* read — the
    /// controller answered — so it must NOT arm the reconnect ladder. That was
    /// chosen deliberately over the more "correct-looking" alternative: a
    /// reconnect resets Arduino-class boards, and DEC-291 spent real effort
    /// rationing exactly that, so treating incomplete coverage as a dead link
    /// would reset the controller every time a frame came up short.
    ///
    /// The visibility this case does get is the edge-triggered log beside
    /// `update_openfan_fans`, driven by the uncovered count that method returns —
    /// never the failure counter this test pins.
    #[test]
    fn a_short_frame_is_a_successful_poll_and_never_arms_the_reconnect_ladder() {
        // A frame carrying three readings where ten were expected is still
        // `Ok(Ok(_))`: `send_command` returned, the link answered.
        let short: Result<Result<Vec<u8>, crate::error::SerialError>, tokio::task::JoinError> =
            Ok(Ok(vec![0, 1, 2]));
        assert!(
            !poll_attempt_failed(&short),
            "an incomplete frame is not a failed poll — it must not count toward \
             RECONNECT_THRESHOLD, because a reconnect resets the board (DEC-291)"
        );
    }

    #[test]
    fn reconnect_does_not_engage_before_the_threshold() {
        // The gate is `consecutive_errors >= RECONNECT_THRESHOLD`, and it lives
        // in the loop rather than in the arithmetic — so what is pinnable here
        // is the threshold value itself. Lowering it diverts the loop into a
        // seconds-long blocking probe on every transient hiccup; raising it
        // strands a genuinely disconnected controller for longer.
        assert_eq!(
            RECONNECT_THRESHOLD, 5,
            "the reconnect threshold is a deliberate value, not an accident"
        );
        // And the first cycle that does engage attempts immediately: backoff
        // starts at 1, so a disconnect that self-heals recovers in one tick.
        assert!(attempts_this_cycle(
            RECONNECT_THRESHOLD,
            RECONNECT_THRESHOLD,
            1
        ));
    }

    #[test]
    fn the_first_cycle_past_the_threshold_attempts_immediately() {
        // backoff starts at 1, so the very first over-threshold cycle retries
        // rather than waiting — a disconnect that self-heals recovers in one tick.
        assert!(attempts_this_cycle(5, 5, 1));
    }

    #[test]
    fn backoff_skips_cycles_but_always_comes_back_around() {
        // At backoff=4 exactly every 4th cycle attempts. The property that matters
        // is that it never stops attempting: an unbounded backoff would strand a
        // reconnectable controller forever.
        let attempts: Vec<u32> = (0..12)
            .filter(|c| attempts_this_cycle(5 + c, 5, 4))
            .collect();
        assert_eq!(attempts, vec![0, 4, 8]);
    }

    #[test]
    fn backoff_is_capped_so_retries_never_stop() {
        // The loop caps both the doubling and the skip window at 30. Past the cap
        // the period stays 30 cycles rather than growing without bound.
        let mut backoff: u32 = 1;
        for _ in 0..20 {
            backoff = (backoff * 2).min(30);
        }
        assert_eq!(backoff, 30, "backoff must saturate, not overflow or grow");
        let attempts: Vec<u32> = (0..91)
            .filter(|c| attempts_this_cycle(5 + c, 5, backoff))
            .collect();
        assert_eq!(attempts, vec![0, 30, 60, 90]);
    }

    #[test]
    fn a_zero_backoff_attempts_every_cycle_instead_of_dividing_by_zero() {
        // `skip_cycles == 0 ||` is what stops `is_multiple_of(0)` being reached.
        // Not reachable from the loop's own arithmetic today (backoff starts at 1
        // and only doubles), but the guard is load-bearing if that ever changes.
        assert!(attempts_this_cycle(5, 5, 0));
    }

    // ── DEC-514: monitor-only fans ───────────────────────────────────────

    struct MonitorFanHarness {
        cache: Arc<StateCache>,
        shutdown_tx: watch::Sender<bool>,
        handle: tokio::task::JoinHandle<()>,
    }

    fn spawn_monitor_fan_loop(cache: Arc<StateCache>, root: &Path) -> MonitorFanHarness {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (loop_cache, root) = (cache.clone(), root.to_path_buf());
        let handle = tokio::spawn(async move {
            monitor_fan_poll_loop(loop_cache, &root, Duration::from_millis(250), shutdown_rx).await;
        });
        MonitorFanHarness {
            cache,
            shutdown_tx,
            handle,
        }
    }

    fn write_fan_chip(root: &Path, dir: &str, chip: &str, fans: &[(&str, &str)]) {
        let dir = root.join(dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("name"), format!("{chip}\n")).unwrap();
        for (i, (label, rpm)) in fans.iter().enumerate() {
            let n = i + 1;
            fs::write(dir.join(format!("fan{n}_label")), format!("{label}\n")).unwrap();
            fs::write(dir.join(format!("fan{n}_input")), format!("{rpm}\n")).unwrap();
        }
    }

    fn monitor_rpms(cache: &StateCache) -> Vec<(String, Option<u16>)> {
        cache
            .snapshot()
            .monitor_fans
            .iter()
            .map(|f| (f.label.clone(), f.rpm))
            .collect()
    }

    /// Discovery, the values, what is left out, and that nothing here becomes a
    /// header: a fan with a `pwmN` and a GPU's fan stay on their own surfaces.
    #[tokio::test(start_paused = true)]
    async fn monitor_fan_loop_publishes_live_speeds_and_only_there() {
        let tmp = tempfile::tempdir().unwrap();
        write_fan_chip(
            tmp.path(),
            "hwmon0",
            "hp_wmi_sensors",
            &[("CPU Fan", "900"), ("Rear Fan", "0")],
        );
        write_fan_chip(tmp.path(), "hwmon1", "nct6798", &[("Header", "700")]);
        fs::write(tmp.path().join("hwmon1/pwm1"), "128\n").unwrap();
        write_fan_chip(tmp.path(), "hwmon2", "amdgpu", &[("GPU", "1500")]);
        write_fan_chip(
            tmp.path(),
            "hwmon3",
            "d5next",
            &[("Flow speed [dL/h]", "42")],
        );
        let h = spawn_monitor_fan_loop(Arc::new(StateCache::new()), tmp.path());

        tokio::time::sleep(Duration::from_millis(500)).await; // pass 1
        assert_eq!(
            monitor_rpms(&h.cache),
            vec![
                ("CPU Fan".to_string(), Some(900)),
                ("Rear Fan".to_string(), Some(0))
            ]
        );

        fs::write(tmp.path().join("hwmon0/fan1_input"), "1200\n").unwrap();
        tokio::time::sleep(Duration::from_millis(1000)).await; // pass 2
        let snap = h.cache.snapshot();
        assert_eq!(snap.monitor_fans[0].rpm, Some(1200), "the speed is live");
        assert!(snap.hwmon_fans.is_empty() && snap.gpu_fans.is_empty());

        h.shutdown_tx.send(true).unwrap();
        h.handle.await.unwrap();
    }

    /// A fan that stops reading keeps its row without a number; a driver that
    /// goes away takes its fans with it, unasked; one that arrives is found by a
    /// rescan and not before.
    #[tokio::test(start_paused = true)]
    async fn monitor_fan_loop_follows_failed_vanished_and_new_fans() {
        let tmp = tempfile::tempdir().unwrap();
        write_fan_chip(tmp.path(), "hwmon0", "lenovo_ec", &[("CPU1 Fan", "800")]);
        write_fan_chip(tmp.path(), "hwmon1", "sch5627", &[("Front", "600")]);
        let h = spawn_monitor_fan_loop(Arc::new(StateCache::new()), tmp.path());
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(h.cache.snapshot().monitor_fans.len(), 2, "precondition");

        fs::write(tmp.path().join("hwmon0/fan1_input"), "garbage\n").unwrap();
        fs::remove_dir_all(tmp.path().join("hwmon1")).unwrap();
        tokio::time::sleep(Duration::from_millis(2000)).await;
        assert_eq!(monitor_rpms(&h.cache), vec![("CPU1 Fan".to_string(), None)]);

        write_fan_chip(tmp.path(), "hwmon2", "sch5627", &[("Rear", "500")]);
        tokio::time::sleep(Duration::from_millis(2000)).await;
        assert_eq!(h.cache.snapshot().monitor_fans.len(), 1, "not until asked");
        h.cache.request_monitor_fan_rescan();
        tokio::time::sleep(Duration::from_millis(1000)).await;
        assert_eq!(h.cache.snapshot().monitor_fans.len(), 2);

        h.shutdown_tx.send(true).unwrap();
        h.handle.await.unwrap();
    }

    /// [SAFETY] DEC-514: a monitor-only fan whose read never returns costs its
    /// own reading. The CPU temperature the thermal emergency acts on keeps
    /// arriving, and the hung loop still ends at once on shutdown.
    #[tokio::test]
    async fn a_hung_monitor_fan_does_not_stop_cpu_readings() {
        let tmp = tempfile::tempdir().unwrap();
        write_k10temp(tmp.path(), 55.0);
        write_fan_chip(tmp.path(), "hwmon5", "corsairpsu", &[("psu fan", "0")]);
        let _hung = Fifo::plant(tmp.path().join("hwmon5/fan1_input"));

        let sensors = spawn_poll_loop(tmp.path().to_path_buf());
        let fans = spawn_monitor_fan_loop(sensors.cache.clone(), tmp.path());

        let first = async {
            loop {
                if let Some(s) = sensor_by_label(&sensors.cache, "Tctl") {
                    return s.updated_at;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let first = tokio::time::timeout(Duration::from_secs(5), first)
            .await
            .expect("the first CPU reading arrives");
        let later = async {
            while sensor_by_label(&sensors.cache, "Tctl").map(|s| s.updated_at) == Some(first) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), later)
            .await
            .expect("CPU readings keep arriving while the fan read hangs");
        // The hung fan is listed with no speed and a growing age, not missing.
        let snap = fans.cache.snapshot();
        assert_eq!(snap.monitor_fans.len(), 1);
        assert_eq!(snap.monitor_fans[0].rpm, None, "the read is still hung");
        assert!(snap.monitor_fans[0].updated_at.elapsed() >= Duration::from_millis(500));

        fans.shutdown_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(1), fans.handle)
            .await
            .expect("a hung read does not hold up shutdown")
            .unwrap();
        stop(sensors).await;
    }
}
