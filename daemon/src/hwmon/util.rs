//! Shared utilities for hwmon sysfs access.

use std::path::Path;

use crate::error::HwmonError;

/// Extract a short stable device identifier from the sysfs device path.
///
/// Walks the path components looking for recognisable patterns:
/// - PCI address: `DDDD:BB:DD.F` (12+ chars with colons/dot)
/// - Platform device: `it87*`, `isa*`, `nct*`
/// - Fallback: basename of the path, or `"unknown"`
pub fn device_id_from_path(device_path: &Path) -> String {
    for component in device_path.iter().rev() {
        if let Some(s) = component.to_str() {
            // PCI address pattern: DDDD:BB:DD.F
            if s.len() >= 12
                && s.chars().nth(4) == Some(':')
                && s.chars().nth(7) == Some(':')
                && s.chars().nth(10) == Some('.')
            {
                return s.to_string();
            }
            // Platform device pattern: name.NNNN
            if s.starts_with("it87") || s.starts_with("isa") || s.starts_with("nct") {
                return s.to_string();
            }
        }
    }

    device_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("unknown")
        .to_string()
}

/// Replace NaN/Infinity with 0.0 to prevent silent null in JSON serialization.
pub fn sanitize_f64(v: f64) -> f64 {
    if v.is_finite() {
        v
    } else {
        0.0
    }
}

/// Read a sysfs attribute file, returning the raw content.
pub fn read_sysfs_string(path: &Path) -> Result<String, HwmonError> {
    std::fs::read_to_string(path).map_err(|e| HwmonError::ReadError {
        path: path.display().to_string(),
        message: e.to_string(),
    })
}

/// The device behind `hwmon_dir` (`HID-a`), or the error every walk skips a
/// chip for.
pub(super) fn resolve_device(
    hwmon_dir: &Path,
) -> Result<crate::hwmon::device_identity::HwmonDevice, HwmonError> {
    crate::hwmon::device_identity::HwmonDevice::at(hwmon_dir).map_err(|e| HwmonError::ReadError {
        path: hwmon_dir.display().to_string(),
        message: e.to_string(),
    })
}

/// Log that `walk` skipped the chip at `hwmon_dir` because of `error`.
///
/// `/sys/class/hwmon/hwmonN` is a link, and one that leads nowhere is not a
/// fault: a Wi-Fi card's points into `ieee80211/`, which sysfs hides from a
/// service with its own network namespace (the unit's `PrivateNetwork=true`),
/// and a removed chip looks the same. Only a chip that is there and does not
/// read is worth a warning.
///
/// Call it after the failure, so that a chip unplugged during the walk counts as
/// gone. A link that cannot be checked at all still warns.
pub(super) fn log_skipped_chip(walk: &str, hwmon_dir: &Path, error: &HwmonError) {
    let dir = hwmon_dir.display();
    if matches!(hwmon_dir.try_exists(), Ok(false)) {
        log::debug!("Skipping {walk} for {dir}: no device is visible behind this link");
    } else {
        log::warn!("Skipping {walk} for {dir}: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_f64_finite_passthrough() {
        assert_eq!(sanitize_f64(42.5), 42.5);
        assert_eq!(sanitize_f64(-10.0), -10.0);
        assert_eq!(sanitize_f64(0.0), 0.0);
    }

    #[test]
    fn sanitize_f64_nan_becomes_zero() {
        assert_eq!(sanitize_f64(f64::NAN), 0.0);
    }

    #[test]
    fn sanitize_f64_infinity_becomes_zero() {
        assert_eq!(sanitize_f64(f64::INFINITY), 0.0);
        assert_eq!(sanitize_f64(f64::NEG_INFINITY), 0.0);
    }
}
