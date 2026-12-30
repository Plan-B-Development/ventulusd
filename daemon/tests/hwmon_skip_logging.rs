//! What the four hwmon discovery walks log for a chip they skip (`LOG-a`).
//!
//! `/sys/class/hwmon/hwmonN` is a link. For a service with its own network
//! namespace, a Wi-Fi card's link is listed but leads nowhere, and that is not a
//! fault to warn about. A chip that is there and does not read still is.
//!
//! In its own binary because the log capture needs the process's one logger.

use std::os::unix::fs::symlink;
use std::path::Path;
use std::sync::Once;

use log::Level;
use parking_lot::Mutex;
use ventulusd::hwmon::board_catalogue::BoardContext;
use ventulusd::hwmon::discovery::discover_sensors_reporting_skips;
use ventulusd::hwmon::inventory::discover_monitor_only_fans;
use ventulusd::hwmon::pwm_discovery::discover_pwm_headers;
use ventulusd::hwmon::voltages::discover_voltages;

struct Capture;

static RECORDS: Mutex<Vec<(Level, String)>> = parking_lot::const_mutex(Vec::new());

impl log::Log for Capture {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.target().starts_with("ventulusd::")
    }
    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata()) {
            RECORDS
                .lock()
                .push((record.level(), record.args().to_string()));
        }
    }
    fn flush(&self) {}
}

fn install_capture() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        log::set_logger(&Capture).expect("no other logger in this test binary");
        log::set_max_level(log::LevelFilter::Debug);
    });
}

/// The records naming `dir`. Each test has its own temporary root, so tests
/// running side by side do not see each other's.
fn records_naming(dir: &Path) -> Vec<(Level, String)> {
    let dir = dir.display().to_string();
    RECORDS
        .lock()
        .iter()
        .filter(|(_, message)| message.contains(&dir))
        .cloned()
        .collect()
}

fn at_level(records: &[(Level, String)], level: Level) -> usize {
    records.iter().filter(|(l, _)| *l == level).count()
}

/// A chip every walk finds something on: a temperature, a PWM header, a fan
/// with no PWM, and a voltage.
fn healthy_chip(dir: &Path) {
    std::fs::create_dir(dir).unwrap();
    for (file, value) in [
        ("name", "nct6799"),
        ("temp1_input", "42000"),
        ("pwm1", "128"),
        ("fan1_input", "900"),
        ("fan2_input", "1500"),
        ("in0_input", "1100"),
    ] {
        std::fs::write(dir.join(file), value).unwrap();
    }
}

/// Runs the four walks, asserts each still finds the healthy chip, and returns
/// the directories sensor discovery reports as present but unreadable.
fn run_every_walk(root: &Path) -> Vec<std::path::PathBuf> {
    assert_eq!(discover_monitor_only_fans(root).unwrap().len(), 1);
    assert_eq!(discover_voltages(root).unwrap().len(), 1);
    let headers = discover_pwm_headers(root, &BoardContext::default()).unwrap();
    assert_eq!(headers.len(), 1);
    let sensors = discover_sensors_reporting_skips(root, "").unwrap();
    assert_eq!(sensors.descriptors.len(), 1);
    sensors.unreadable_dirs
}

#[test]
fn a_link_with_no_device_behind_it_is_not_a_warning() {
    install_capture();
    let root = tempfile::tempdir().unwrap();
    // Sorts before the healthy chip, so a walk that stopped here would be seen.
    let dangling = root.path().join("hwmon0");
    symlink(root.path().join("ieee80211-phy0-hwmon0"), &dangling).unwrap();
    healthy_chip(&root.path().join("hwmon1"));

    let unreadable = run_every_walk(root.path());

    let records = records_naming(&dangling);
    assert_eq!(at_level(&records, Level::Warn), 0, "{records:#?}");
    // Skipped on purpose, not overlooked: the three hardware-inventory walks
    // leave a debug line each, and the sensor walk the one an operator sees.
    assert_eq!(at_level(&records, Level::Debug), 3, "{records:#?}");
    assert_eq!(at_level(&records, Level::Info), 1, "{records:#?}");
    // A chip that is gone must still let its cached sensors be evicted.
    assert!(unreadable.is_empty(), "{unreadable:?}");
}

#[test]
fn a_chip_that_is_there_and_does_not_read_is_still_a_warning() {
    install_capture();
    let root = tempfile::tempdir().unwrap();
    let broken = root.path().join("hwmon0");
    // A directory where the attribute should be: unreadable for root too.
    std::fs::create_dir_all(broken.join("name")).unwrap();
    healthy_chip(&root.path().join("hwmon1"));

    let unreadable = run_every_walk(root.path());

    let records = records_naming(&broken);
    assert_eq!(at_level(&records, Level::Warn), 4, "{records:#?}");
    assert_eq!(unreadable, [broken]);
}
