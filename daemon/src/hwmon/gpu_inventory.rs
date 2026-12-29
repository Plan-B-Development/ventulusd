//! The GPUs on this machine, kept current while the daemon runs (DEC-515).
//!
//! Detection used to run once, at startup, and hand each consumer its own fixed
//! list. A graphics driver that registered half a second after the daemon
//! started was then missing until a restart: no capabilities, no fan readings,
//! and no fan control. [`GpuInventory`] is the one list the API, the sensor
//! poller and the profile engine all read, and [`gpu_watch_loop`] keeps looking.
//!
//! **A known card is updated, not only added.** `amdgpu` registers its hwmon
//! device before it creates `gpu_od/fan_ctrl/fan_curve`
//! (`amdgpu_pm_sysfs_init`), so a scan can see a card before its write path
//! exists. A scan that stopped at "found" would leave that card read-only.
//!
//! **A known card is never dropped.** A scan that does not see it proves only
//! that this scan did not, and dropping a card would take its fan away from the
//! profile. Its readings going missing is reported by the sensor path.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::watch;

use super::gpu_detect::{self, AmdGpuInfo};
use super::intel_gpu_detect::{self, IntelGpuInfo};
use super::nouveau_detect::{self, NouveauGpuInfo};
use super::nvidia::{gather_nvidia_gpus, NvidiaGpuIdentity};
use super::nvml::{DisabledNvml, NvmlBackend};
use super::util::read_sysfs_string;

/// Sysfs root listing all PCI devices.
pub const PCI_DEVICES_ROOT: &str = "/sys/bus/pci/devices";

/// How often the watch looks for a new or changed card. A scan lists the hwmon
/// and PCI directories, reads identity attributes the kernel holds in memory
/// and checks that files exist, so it does not wake a sleeping card.
const SCAN_INTERVAL: Duration = Duration::from_secs(5);

/// How long a card may have its driver bound and still not be detected before
/// that is reported. The kernel links the driver before the driver's probe
/// runs, and a probe can take seconds.
pub const UNDETECTED_GRACE: Duration = Duration::from_secs(30);

/// NVML loads tried for one missing NVIDIA card before waiting for a rescan
/// request. Loading it can fail for good (no `libnvidia-ml`), so it is bounded.
const NVML_ATTEMPTS: u32 = 12;

/// One consistent view of the detected GPUs.
#[derive(Clone)]
pub struct GpuSet {
    /// Fan interface first, then discrete, then PCI address.
    pub amd: Vec<AmdGpuInfo>,
    pub intel: Vec<IntelGpuInfo>,
    pub nouveau: Vec<NouveauGpuInfo>,
    /// The nouveau and NVML cards as one list, for the API.
    pub nvidia: Vec<NvidiaGpuIdentity>,
    pub nvml: Arc<dyn NvmlBackend>,
    /// Goes up with every change to the set.
    pub revision: u64,
}

impl Default for GpuSet {
    fn default() -> Self {
        Self {
            amd: Vec::new(),
            intel: Vec::new(),
            nouveau: Vec::new(),
            nvidia: Vec::new(),
            nvml: Arc::new(DisabledNvml),
            revision: 0,
        }
    }
}

/// A card whose driver is bound but which the daemon has not detected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndetectedGpu {
    pub pci_bdf: String,
    pub driver: String,
    /// When the watch first saw it bound and missing.
    pub since: Instant,
}

/// What one pass over the hwmon tree found.
#[derive(Debug, Default)]
pub struct GpuScan {
    pub amd: Vec<AmdGpuInfo>,
    pub intel: Vec<IntelGpuInfo>,
    pub nouveau: Vec<NouveauGpuInfo>,
}

impl GpuScan {
    /// The addresses this scan saw.
    fn addresses(&self) -> HashSet<String> {
        let amd = self.amd.iter().map(|g| &g.pci_bdf);
        let intel = self.intel.iter().map(|g| &g.pci_bdf);
        let nouveau = self.nouveau.iter().map(|g| &g.pci_bdf);
        amd.chain(intel).chain(nouveau).cloned().collect()
    }

    /// `None` when `hwmon_root` cannot be listed, which says nothing about GPUs.
    pub fn read(hwmon_root: &Path) -> Option<Self> {
        std::fs::read_dir(hwmon_root).ok()?;
        Some(Self {
            amd: gpu_detect::detect_amd_gpus(hwmon_root),
            intel: intel_gpu_detect::detect_intel_gpus(hwmon_root),
            nouveau: nouveau_detect::detect_nouveau_gpus(hwmon_root),
        })
    }
}

/// The shared GPU list. Readers take a [`GpuSet`] snapshot and hold no lock.
#[derive(Default)]
pub struct GpuInventory {
    set: parking_lot::RwLock<Arc<GpuSet>>,
    undetected: parking_lot::RwLock<Vec<UndetectedGpu>>,
    scan_request: tokio::sync::Notify,
}

impl GpuInventory {
    /// An inventory holding `amd` alone — for tests.
    pub fn with_amd(amd: Vec<AmdGpuInfo>) -> Arc<Self> {
        Self::with_set(GpuSet {
            amd,
            ..GpuSet::default()
        })
    }

    /// An inventory holding `set` as given — for tests.
    pub fn with_set(set: GpuSet) -> Arc<Self> {
        let inventory = Self::default();
        *inventory.set.write() = Arc::new(set);
        Arc::new(inventory)
    }

    pub fn snapshot(&self) -> Arc<GpuSet> {
        self.set.read().clone()
    }

    /// Cards with a bound driver that stayed undetected past the grace period.
    pub fn undetected(&self) -> Vec<UndetectedGpu> {
        self.undetected.read().clone()
    }

    pub fn set_undetected(&self, cards: Vec<UndetectedGpu>) {
        *self.undetected.write() = cards;
    }

    /// Ask the watch to look now (`POST /hwmon/rescan`).
    pub fn request_scan(&self) {
        self.scan_request.notify_one();
    }

    /// Merge what a scan found and log what is new. Returns whether the set
    /// changed.
    ///
    /// [SAFETY] An AMD card whose PCI device id did not read is left out until
    /// it does. The id is what keeps an RDNA3/RDNA4 card off the legacy `pwm1`
    /// path (DEC-430), and an unread id reads as "not RDNA3".
    pub fn adopt(&self, mut scan: GpuScan) -> bool {
        scan.amd.retain(|g| g.pci_device_id != 0);
        self.update(|set| {
            merge(&mut set.amd, scan.amd, |g| &g.pci_bdf, log_amd);
            merge(&mut set.intel, scan.intel, |g| &g.pci_bdf, log_intel);
            merge(&mut set.nouveau, scan.nouveau, |g| &g.pci_bdf, log_nouveau);
            gpu_detect::sort_by_preference(&mut set.amd);
            intel_gpu_detect::sort_by_preference(&mut set.intel);
            set.nouveau.sort_by(|a, b| a.pci_bdf.cmp(&b.pci_bdf));
        })
    }

    /// Take `nvml` if it lists more cards than the backend in use. Returns
    /// whether the set changed.
    pub fn adopt_nvml(&self, nvml: Arc<dyn NvmlBackend>) -> bool {
        self.update(|set| {
            if nvml.devices().len() > set.nvml.devices().len() {
                set.nvml = nvml;
            }
        })
    }

    fn update(&self, edit: impl FnOnce(&mut GpuSet)) -> bool {
        let mut slot = self.set.write();
        let mut next = GpuSet::clone(&slot);
        edit(&mut next);
        next.nvidia = gather_nvidia_gpus(&next.nouveau, &*next.nvml);
        let changed = next.amd != slot.amd
            || next.intel != slot.intel
            || next.nouveau != slot.nouveau
            || next.nvidia != slot.nvidia;
        if changed {
            next.revision += 1;
            *slot = Arc::new(next);
        }
        changed
    }
}

/// Replace each known card a scan found again, and add the new ones. `log` gets
/// each card that is new (`true`) or changed (`false`).
fn merge<T: PartialEq>(
    known: &mut Vec<T>,
    found: Vec<T>,
    bdf: impl Fn(&T) -> &String,
    log: impl Fn(&T, bool),
) {
    for card in found {
        match known.iter_mut().find(|k| bdf(k) == bdf(&card)) {
            Some(slot) if *slot == card => {}
            Some(slot) => {
                log(&card, false);
                *slot = card;
            }
            None => {
                log(&card, true);
                known.push(card);
            }
        }
    }
}

fn verb(new: bool) -> &'static str {
    if new {
        "detected"
    } else {
        "updated"
    }
}

fn log_amd(gpu: &AmdGpuInfo, new: bool) {
    log::info!(
        "AMD GPU {}: {} (PCI {}, fan control: {})",
        verb(new),
        gpu.display_label(),
        gpu.pci_bdf,
        gpu.fan_control_method(),
    );
    if let Some(reason) = gpu.rdna_read_only_reason() {
        log::info!("{reason}");
    }
}

fn log_intel(gpu: &IntelGpuInfo, new: bool) {
    log::info!(
        "Intel GPU {}: {} (driver {}, PCI {}, fan control: {} [firmware-managed])",
        verb(new),
        gpu.display_label(),
        gpu.driver,
        gpu.pci_bdf,
        gpu.fan_control_method(),
    );
    if gpu.pwm_exposed {
        log::info!(
            "Intel GPU {} ({}) exposes a fan-control interface; Ventulus does not use it and \
             never drives a GPU fan through hwmon (DEC-508)",
            gpu.pci_bdf,
            gpu.driver
        );
    }
}

fn log_nouveau(gpu: &NouveauGpuInfo, new: bool) {
    log::info!(
        "NVIDIA GPU {} (nouveau): PCI {} (fan RPM: {} [read-only])",
        verb(new),
        gpu.pci_bdf,
        if gpu.has_fan_rpm { "available" } else { "none" },
    );
}

/// A display-class PCI device with a kernel driver bound.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BoundDisplayDevice {
    pci_bdf: String,
    driver: String,
}

fn bound_display_devices(pci_root: &Path) -> Vec<BoundDisplayDevice> {
    let Ok(entries) = std::fs::read_dir(pci_root) else {
        return Vec::new();
    };
    entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let dir = e.path();
            let class = read_sysfs_string(&dir.join("class")).ok()?;
            // Display controllers are PCI base class 0x03.
            if !class.trim().starts_with("0x03") {
                return None;
            }
            let driver = std::fs::read_link(dir.join("driver")).ok()?;
            Some(BoundDisplayDevice {
                pci_bdf: e.file_name().to_str()?.to_string(),
                driver: driver.file_name()?.to_str()?.to_string(),
            })
        })
        .collect()
}

/// Whether two PCI addresses name one device. NVML writes the domain with eight
/// digits and may use capitals (`00000000:0A:00.0`); sysfs writes `0000:0a:00.0`.
fn same_pci_address(a: &str, b: &str) -> bool {
    fn parts(s: &str) -> Option<(u32, String)> {
        let (domain, rest) = s.split_once(':')?;
        Some((
            u32::from_str_radix(domain, 16).ok()?,
            rest.to_ascii_lowercase(),
        ))
    }
    match (parts(a), parts(b)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// The bound cards this daemon should have detected and has not.
///
/// Only drivers whose silence means something: `amdgpu`, and `nvidia` while
/// NVML telemetry is on. `i915`, `xe` and `nouveau` register no hwmon device
/// for integrated or newer cards, so a missing one is normal there.
fn missing_cards(
    bound: Vec<BoundDisplayDevice>,
    set: &GpuSet,
    nvml_enabled: bool,
) -> Vec<BoundDisplayDevice> {
    bound
        .into_iter()
        .filter(|d| match d.driver.as_str() {
            "amdgpu" => !set.amd.iter().any(|g| g.pci_bdf == d.pci_bdf),
            "nvidia" => {
                nvml_enabled
                    && !set
                        .nvidia
                        .iter()
                        .any(|g| same_pci_address(&g.pci_bdf, &d.pci_bdf))
            }
            _ => false,
        })
        .collect()
}

/// How long each bound card has been missing, and which were already reported.
#[derive(Default)]
struct MissingTracker {
    first_seen: HashMap<String, Instant>,
    warned: HashSet<String>,
}

impl MissingTracker {
    /// The cards missing for longer than [`UNDETECTED_GRACE`], by address. Logs
    /// each one once per absence.
    fn update(&mut self, missing: &[BoundDisplayDevice], now: Instant) -> Vec<UndetectedGpu> {
        let is_missing = |bdf: &String| missing.iter().any(|d| d.pci_bdf == *bdf);
        self.first_seen.retain(|bdf, _| is_missing(bdf));
        self.warned.retain(is_missing);
        let mut overdue: Vec<UndetectedGpu> = missing
            .iter()
            .filter_map(|d| {
                let since = *self.first_seen.entry(d.pci_bdf.clone()).or_insert(now);
                (now.saturating_duration_since(since) >= UNDETECTED_GRACE).then(|| UndetectedGpu {
                    pci_bdf: d.pci_bdf.clone(),
                    driver: d.driver.clone(),
                    since,
                })
            })
            .collect();
        overdue.sort_by(|a, b| a.pci_bdf.cmp(&b.pci_bdf));
        for card in &overdue {
            if self.warned.insert(card.pci_bdf.clone()) {
                log::warn!(
                    "GPU {} has its driver ({}) bound but has not been detected, so its \
                     temperatures and fan are unavailable. The daemon keeps looking; check \
                     the kernel log for {} errors",
                    card.pci_bdf,
                    card.driver,
                    card.driver
                );
            }
        }
        overdue
    }
}

/// Loads NVML; `None` when it is unavailable. May block.
pub type NvmlLoader = Arc<dyn Fn() -> Option<Arc<dyn NvmlBackend>> + Send + Sync>;

/// Keep `inventory` current for as long as the daemon runs (DEC-515).
///
/// [SAFETY] A task of its own. The sensor poller's blocking read carries the CPU
/// temperatures the thermal emergency acts on, and the engine is the only fan
/// writer; a scan or an NVML load that hangs must delay neither. Each runs on
/// the blocking pool with at most one outstanding, and a stuck NVML load does
/// not stop the scans.
///
/// `sensor_rescan` is the sensor poller's rediscovery flag: a card's
/// temperatures come from its descriptor set, not from this inventory.
/// `nvml_loader` is `None` while NVML telemetry is off.
pub async fn gpu_watch_loop(
    inventory: Arc<GpuInventory>,
    hwmon_root: &Path,
    pci_root: &Path,
    nvml_loader: Option<NvmlLoader>,
    sensor_rescan: Arc<std::sync::atomic::AtomicBool>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut tick = tokio::time::interval(SCAN_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut tracker = MissingTracker::default();
    // What the last scan saw. A known card stays in the inventory while it is
    // away, but the poller drops its sensors, so its return must be noticed.
    let mut last_seen: Option<HashSet<String>> = None;
    let mut nvml_attempts_left = NVML_ATTEMPTS;
    let mut nvml_load: Option<tokio::task::JoinHandle<Option<Arc<dyn NvmlBackend>>>> = None;

    loop {
        tokio::select! {
            biased;
            _ = shutdown.changed() => return,
            _ = inventory.scan_request.notified() => nvml_attempts_left = NVML_ATTEMPTS,
            _ = tick.tick() => {}
        }

        let (hwmon, pci) = (hwmon_root.to_path_buf(), pci_root.to_path_buf());
        let mut pass = tokio::task::spawn_blocking(move || {
            // The PCI list first: a card that finishes registering between the
            // two reads is then found, not counted as missing.
            let bound = bound_display_devices(&pci);
            (bound, GpuScan::read(&hwmon))
        });
        let joined = tokio::select! {
            biased;
            _ = shutdown.changed() => return,
            joined = &mut pass => joined,
        };
        let (bound, scan) = match joined {
            Ok(found) => found,
            Err(e) => {
                log::error!("GPU scan panicked: {e}");
                continue;
            }
        };

        let mut changed = false;
        if let Some(scan) = scan {
            let seen = scan.addresses();
            changed = last_seen.is_some_and(|last| !seen.is_subset(&last));
            last_seen = Some(seen);
            changed |= inventory.adopt(scan);
        }
        if nvml_load.as_ref().is_some_and(|h| h.is_finished()) {
            if let Some(load) = nvml_load.take() {
                if let Ok(Some(backend)) = load.await {
                    changed |= inventory.adopt_nvml(backend);
                }
            }
        }
        if changed {
            sensor_rescan.store(true, std::sync::atomic::Ordering::SeqCst);
        }

        let missing = missing_cards(bound, &inventory.snapshot(), nvml_loader.is_some());
        if let Some(loader) = &nvml_loader {
            let wanted = missing.iter().any(|d| d.driver == "nvidia");
            if wanted && nvml_load.is_none() && nvml_attempts_left > 0 {
                nvml_attempts_left -= 1;
                let loader = loader.clone();
                nvml_load = Some(tokio::task::spawn_blocking(move || loader()));
            }
        }
        inventory.set_undetected(tracker.update(&missing, Instant::now()));
    }
}

/// A fake `/sys` a card can be added to while a loop under test runs.
#[cfg(test)]
pub(crate) mod test_tree {
    use std::path::{Path, PathBuf};

    pub(crate) struct Tree {
        _dir: tempfile::TempDir,
        pub hwmon: PathBuf,
        pub pci: PathBuf,
    }

    impl Tree {
        pub(crate) fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let (hwmon, pci) = (dir.path().join("hwmon"), dir.path().join("pci"));
            std::fs::create_dir_all(&hwmon).unwrap();
            std::fs::create_dir_all(&pci).unwrap();
            Self {
                _dir: dir,
                hwmon,
                pci,
            }
        }

        fn device(&self, bdf: &str) -> PathBuf {
            self.pci.join(bdf)
        }

        /// The state while a driver's probe runs: driver linked, no hwmon.
        pub(crate) fn bind(&self, bdf: &str, driver: &str) {
            let device = self.device(bdf);
            std::fs::create_dir_all(&device).unwrap();
            std::fs::write(device.join("class"), "0x030000\n").unwrap();
            std::fs::write(device.join("device"), "0x7550\n").unwrap();
            std::fs::write(device.join("revision"), "0xc0\n").unwrap();
            std::os::unix::fs::symlink(
                Path::new("/sys/bus/pci/drivers").join(driver),
                device.join("driver"),
            )
            .unwrap();
        }

        /// The hwmon device, with one temperature and one fan. Built aside and
        /// renamed into place, as the kernel publishes a finished directory.
        pub(crate) fn add_hwmon(&self, dir: &str, bdf: &str, chip: &str) {
            let staging = self.pci.join(format!("staging-{dir}"));
            std::fs::create_dir_all(&staging).unwrap();
            std::fs::write(staging.join("name"), format!("{chip}\n")).unwrap();
            std::fs::write(staging.join("temp1_input"), "61000\n").unwrap();
            std::fs::write(staging.join("temp1_label"), "edge\n").unwrap();
            std::fs::write(staging.join("fan1_input"), "1234\n").unwrap();
            std::os::unix::fs::symlink(self.device(bdf), staging.join("device")).unwrap();
            std::fs::rename(&staging, self.hwmon.join(dir)).unwrap();
        }

        /// What `amdgpu` creates after its hwmon device.
        pub(crate) fn add_fan_curve(&self, bdf: &str) {
            let ctrl = self.device(bdf).join("gpu_od/fan_ctrl");
            std::fs::create_dir_all(&ctrl).unwrap();
            std::fs::write(ctrl.join("fan_curve"), "").unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_tree::Tree;
    use super::*;
    use crate::hwmon::nvml::{FakeNvml, NvmlDeviceIdentity};
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    const CARD: &str = "0000:03:00.0";

    fn adopt(inventory: &GpuInventory, tree: &Tree) -> bool {
        inventory.adopt(GpuScan::read(&tree.hwmon).expect("the root is listable"))
    }

    #[test]
    fn a_card_registered_after_the_first_scan_is_added_once() {
        let tree = Tree::new();
        let inventory = GpuInventory::default();
        assert!(!adopt(&inventory, &tree), "nothing there yet");
        let before = inventory.snapshot();

        tree.bind(CARD, "amdgpu");
        tree.add_hwmon("hwmon3", CARD, "amdgpu");
        assert!(adopt(&inventory, &tree));
        let after = inventory.snapshot();
        assert_eq!(after.amd.len(), 1);
        assert!(after.revision > before.revision);

        assert!(!adopt(&inventory, &tree), "the same card is not a change");
        assert!(Arc::ptr_eq(&after, &inventory.snapshot()));
    }

    /// `amdgpu` registers hwmon before `fan_curve`: a card first seen in between
    /// must gain its write path, or it stays read-only until a restart.
    #[test]
    fn a_card_seen_before_its_fan_curve_gains_control_later() {
        let tree = Tree::new();
        let inventory = GpuInventory::default();
        tree.bind(CARD, "amdgpu");
        tree.add_hwmon("hwmon3", CARD, "amdgpu");
        adopt(&inventory, &tree);
        assert_eq!(
            inventory.snapshot().amd[0].fan_control_method(),
            "read_only",
            "precondition: seen in the window"
        );

        tree.add_fan_curve(CARD);
        assert!(adopt(&inventory, &tree));
        let set = inventory.snapshot();
        assert_eq!(set.amd.len(), 1, "updated, not listed twice");
        assert_eq!(set.amd[0].fan_control_method(), "pmfw_curve");
    }

    #[test]
    fn a_scan_that_misses_a_known_card_does_not_drop_it() {
        let tree = Tree::new();
        let inventory = GpuInventory::default();
        tree.bind(CARD, "amdgpu");
        tree.add_hwmon("hwmon3", CARD, "amdgpu");
        adopt(&inventory, &tree);

        assert!(!inventory.adopt(GpuScan::default()));
        assert_eq!(inventory.snapshot().amd.len(), 1);
        assert!(GpuScan::read(Path::new("/nonexistent/hwmon")).is_none());
    }

    /// [SAFETY] DEC-430: an id that did not read would make an RDNA3/RDNA4 card
    /// look eligible for the legacy `pwm1` path.
    #[test]
    fn an_amd_card_whose_device_id_does_not_read_is_left_out_until_it_does() {
        let tree = Tree::new();
        let inventory = GpuInventory::default();
        tree.bind(CARD, "amdgpu");
        tree.add_hwmon("hwmon3", CARD, "amdgpu");
        let id_file = tree.pci.join(CARD).join("device");
        std::fs::remove_file(&id_file).unwrap();
        assert!(!adopt(&inventory, &tree));
        assert!(inventory.snapshot().amd.is_empty());

        std::fs::write(&id_file, "0x7550\n").unwrap();
        assert!(adopt(&inventory, &tree));
        std::fs::remove_file(&id_file).unwrap();
        assert!(
            !adopt(&inventory, &tree),
            "nor does it replace a good entry"
        );
        assert_eq!(inventory.snapshot().amd[0].pci_device_id, 0x7550);
    }

    fn device(bdf: &str, driver: &str) -> BoundDisplayDevice {
        BoundDisplayDevice {
            pci_bdf: bdf.into(),
            driver: driver.into(),
        }
    }

    #[test]
    fn only_a_driver_whose_silence_means_something_counts_as_missing() {
        let bound = || {
            vec![
                device("0000:03:00.0", "amdgpu"),
                device("0000:00:02.0", "i915"),
                device("0000:04:00.0", "xe"),
                device("0000:05:00.0", "nouveau"),
                device("0000:06:00.0", "vfio-pci"),
                device("0000:0a:00.0", "nvidia"),
            ]
        };
        let names = |set: &GpuSet, nvml: bool| -> Vec<String> {
            missing_cards(bound(), set, nvml)
                .into_iter()
                .map(|d| d.driver)
                .collect()
        };
        assert_eq!(names(&GpuSet::default(), false), ["amdgpu"]);
        assert_eq!(names(&GpuSet::default(), true), ["amdgpu", "nvidia"]);
        // NVML's own spelling of the same address counts as found.
        let found = GpuInventory::default();
        assert!(found.adopt_nvml(fake_nvml("00000000:0A:00.0")));
        assert_eq!(names(&found.snapshot(), true), ["amdgpu"]);
    }

    #[test]
    fn a_missing_card_is_reported_only_after_the_grace_and_until_it_appears() {
        let mut tracker = MissingTracker::default();
        let missing = [device(CARD, "amdgpu")];
        let t0 = Instant::now();
        assert!(tracker.update(&missing, t0).is_empty());
        let just_before = t0 + UNDETECTED_GRACE - Duration::from_millis(1);
        assert!(tracker.update(&missing, just_before).is_empty());
        let reported = tracker.update(&missing, t0 + UNDETECTED_GRACE);
        assert_eq!(reported.len(), 1);
        assert_eq!(reported[0].since, t0);

        assert!(tracker.update(&[], t0 + UNDETECTED_GRACE).is_empty());
        // A new absence starts its own grace.
        let later = t0 + UNDETECTED_GRACE * 2;
        assert!(tracker.update(&missing, later).is_empty());
    }

    fn fake_nvml(bdf: &str) -> Arc<dyn NvmlBackend> {
        Arc::new(FakeNvml::with_identities(
            Vec::new(),
            vec![NvmlDeviceIdentity {
                pci_bdf: bdf.into(),
                model_name: None,
                driver_version: None,
                num_fans: 1,
                fan_rpm_available: true,
            }],
        ))
    }

    struct Watch {
        inventory: Arc<GpuInventory>,
        rescan: Arc<AtomicBool>,
        shutdown: watch::Sender<bool>,
        handle: tokio::task::JoinHandle<()>,
    }

    fn spawn_watch(tree: &Tree, nvml_loader: Option<NvmlLoader>) -> Watch {
        let inventory = Arc::new(GpuInventory::default());
        let rescan = Arc::new(AtomicBool::new(false));
        let (shutdown, rx) = watch::channel(false);
        let (inv, flag) = (inventory.clone(), rescan.clone());
        let (hwmon, pci) = (tree.hwmon.clone(), tree.pci.clone());
        let handle = tokio::spawn(async move {
            gpu_watch_loop(inv, &hwmon, &pci, nvml_loader, flag, rx).await;
        });
        Watch {
            inventory,
            rescan,
            shutdown,
            handle,
        }
    }

    impl Watch {
        /// Ask for scans until `ready` holds; false after about five seconds.
        async fn scan_until(&self, ready: impl Fn(&GpuSet) -> bool) -> bool {
            for _ in 0..250 {
                if ready(&self.inventory.snapshot()) {
                    return true;
                }
                self.inventory.request_scan();
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            false
        }

        async fn stop(self) {
            let _ = self.shutdown.send(true);
            tokio::time::timeout(Duration::from_secs(2), self.handle)
                .await
                .expect("the watch stops on shutdown")
                .unwrap();
        }
    }

    /// DEC-515, the reported fault: a card of any vendor whose driver comes up
    /// after the daemon is found, and its sensors are looked for again.
    #[tokio::test]
    async fn the_watch_finds_cards_of_every_vendor_after_startup() {
        let tree = Tree::new();
        let watch = spawn_watch(&tree, None);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!watch.rescan.load(Ordering::SeqCst), "nothing found yet");

        tree.bind(CARD, "amdgpu");
        tree.add_hwmon("hwmon3", CARD, "amdgpu");
        tree.bind("0000:04:00.0", "xe");
        tree.add_hwmon("hwmon4", "0000:04:00.0", "xe");
        tree.bind("0000:05:00.0", "nouveau");
        tree.add_hwmon("hwmon5", "0000:05:00.0", "nouveau");
        let found = watch
            .scan_until(|s| s.amd.len() == 1 && s.intel.len() == 1 && s.nvidia.len() == 1)
            .await;
        assert!(found, "every vendor's late card must be found");
        assert!(watch.rescan.load(Ordering::SeqCst));
        watch.stop().await;
    }

    /// A driver rebind: the card comes back as it was, so the list does not
    /// change, but the poller has dropped its sensors in the meantime.
    #[tokio::test(start_paused = true)]
    async fn a_card_that_leaves_and_returns_has_its_sensors_looked_for_again() {
        let tree = Tree::new();
        tree.bind(CARD, "amdgpu");
        tree.add_hwmon("hwmon3", CARD, "amdgpu");
        let watch = spawn_watch(&tree, None);
        assert!(watch.scan_until(|s| s.amd.len() == 1).await);
        let revision = watch.inventory.snapshot().revision;

        let away = tree.pci.join("away");
        std::fs::rename(tree.hwmon.join("hwmon3"), &away).unwrap();
        tokio::time::sleep(SCAN_INTERVAL * 3).await;
        watch.rescan.store(false, Ordering::SeqCst);
        tokio::time::sleep(SCAN_INTERVAL * 3).await;
        assert!(
            !watch.rescan.load(Ordering::SeqCst),
            "nothing came back yet"
        );

        std::fs::rename(&away, tree.hwmon.join("hwmon3")).unwrap();
        tokio::time::sleep(SCAN_INTERVAL * 3).await;
        assert!(watch.rescan.load(Ordering::SeqCst));
        assert_eq!(watch.inventory.snapshot().revision, revision);
        watch.stop().await;
    }

    /// NVML fails to load until the `nvidia` driver is up, and is not loaded at
    /// all while no card is bound to that driver.
    #[tokio::test]
    async fn the_watch_loads_nvml_again_for_a_late_nvidia_card() {
        let tree = Tree::new();
        let loads = Arc::new(AtomicU32::new(0));
        let counter = loads.clone();
        let loader: NvmlLoader = Arc::new(move || {
            (counter.fetch_add(1, Ordering::SeqCst) > 0).then(|| fake_nvml("00000000:0A:00.0"))
        });
        let watch = spawn_watch(&tree, Some(loader));
        assert!(!watch_for(&watch, Duration::from_millis(200)).await);
        assert_eq!(loads.load(Ordering::SeqCst), 0, "no nvidia card is bound");

        tree.bind("0000:0a:00.0", "nvidia");
        assert!(watch.scan_until(|s| s.nvidia.len() == 1).await);
        assert_eq!(loads.load(Ordering::SeqCst), 2, "one failure, one success");
        watch.stop().await;
    }

    async fn watch_for(watch: &Watch, span: Duration) -> bool {
        let end = tokio::time::Instant::now() + span;
        while tokio::time::Instant::now() < end {
            watch.inventory.request_scan();
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        !watch.inventory.snapshot().nvidia.is_empty()
    }

    /// Without a rescan request the loads are bounded: a machine with no
    /// `libnvidia-ml` must not be asked for it for ever.
    #[tokio::test(start_paused = true)]
    async fn nvml_loads_stop_after_a_bounded_number_of_failures() {
        let tree = Tree::new();
        tree.bind("0000:0a:00.0", "nvidia");
        let loads = Arc::new(AtomicU32::new(0));
        let counter = loads.clone();
        let loader: NvmlLoader = Arc::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            None
        });
        let watch = spawn_watch(&tree, Some(loader));
        tokio::time::sleep(SCAN_INTERVAL * (NVML_ATTEMPTS * 4)).await;
        assert_eq!(loads.load(Ordering::SeqCst), NVML_ATTEMPTS);
        watch.stop().await;
    }
}
