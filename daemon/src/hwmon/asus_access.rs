//! ASUS workstation boards `nct6775` reaches only through the firmware, and the
//! first kernel that lists each one (DEC-513).
//!
//! ASUS firmware reserves the Super-I/O chip's I/O region on these boards. The
//! kernel's `nct6775` then has two ways in: direct port access, which
//! `acpi_check_resource_conflict` refuses while the reservation stands, and the
//! firmware's own WMI method, which it uses only for a board on one of its two
//! lists (`asus_wmi_boards[]` / `asus_msi_boards[]` in
//! `drivers/hwmon/nct6775-platform.c`). So on a kernel older than the board's
//! entry the driver finds the chip, registers nothing, and stays loaded; the
//! remedy is a newer kernel, not another `modprobe`.
//!
//! # Not a row in the Gigabyte table, on purpose
//!
//! [`crate::hwmon::chip_db`]'s board table also names the boards the packaged
//! module guard keeps `nct6775` *off*, and publishes `expected_chips`, which a
//! client turns into Gigabyte recovery advice. Both would be wrong here. This
//! table feeds the Super-I/O report's advice and nothing else: no wire
//! `expected_chips`, no guard, no write path.
//!
//! # Matching
//!
//! Exact, on both DMI strings, as the kernel does (`strcmp` on the vendor,
//! `match_string` on the name): "Pro WS W680-ACE" and "Pro WS W680-ACE IPMI" are
//! separate entries in the kernel and separate rows here.
//!
//! # Evidence
//!
//! `listed_since` was read from the driver at the v6.3, v6.4, v6.12, v6.13,
//! v6.19, v7.0, v7.1 and v7.4 tags on 2026-12-25: each board is absent at the
//! release before its own and present from it on. `chip` is the
//! asus-wmi-boards-sensors/asus-board-dsdt README's entry, `None` where that
//! list names no chip. A listed board is one the driver can *reach*; it says
//! nothing about which header is which, or whether a BMC runs the fans.

use crate::hwmon::chip_db::KernelVersion;

/// The DMI board vendor the kernel compares against.
const ASUS_VENDOR: &str = "ASUSTeK COMPUTER INC.";

/// One board and the kernel support it needs.
#[derive(Debug, PartialEq, Eq)]
pub struct AsusAccessBoard {
    /// DMI `board_name`, exactly as the kernel's list spells it.
    pub board_name: &'static str,
    /// The board's hwmon chip name, where a source names it.
    pub chip: Option<&'static str>,
    /// The first mainline release whose `nct6775` lists the board.
    pub listed_since: KernelVersion,
}

const fn row(
    board_name: &'static str,
    chip: Option<&'static str>,
    listed_since: KernelVersion,
) -> AsusAccessBoard {
    AsusAccessBoard {
        board_name,
        chip,
        listed_since,
    }
}

const ASUS_ACCESS_BOARDS: &[AsusAccessBoard] = &[
    row("Pro WS W680-ACE", Some("nct6798"), (6, 4)),
    row("Pro WS W680-ACE IPMI", Some("nct6798"), (6, 4)),
    row("Pro WS W790-ACE", Some("nct6798"), (6, 4)),
    row("Pro WS W790E-SAGE SE", Some("nct6798"), (6, 4)),
    row("Pro WS 600M-CL", None, (6, 13)),
    row("Pro WS 665-ACE", None, (6, 13)),
    row("Pro WS WRX90E-SAGE SE", Some("nct6798"), (7, 0)),
    row("Pro WS W480-ACE", Some("nct6798"), (7, 1)),
];

/// The table's row for this board, `None` for every other board.
pub fn access_board(board_vendor: &str, board_name: &str) -> Option<&'static AsusAccessBoard> {
    if board_vendor != ASUS_VENDOR {
        return None;
    }
    ASUS_ACCESS_BOARDS
        .iter()
        .find(|b| b.board_name == board_name)
}

impl AsusAccessBoard {
    /// What to tell a user whose chip is unbound because of the kernel's list:
    /// `None` where the running kernel lists the board, so the cause is
    /// something else. With the kernel version unknown it is said
    /// conditionally. Matched on the version number, so a distribution kernel
    /// that backported the entry reads as lacking it.
    pub fn kernel_note(&self, kernel: Option<KernelVersion>) -> Option<String> {
        let (major, minor) = self.listed_since;
        let board = self.board_name;
        let cause = "ASUS firmware reserves this board's Super-I/O chip, and `nct6775` goes \
                     through the firmware to reach it only on boards the kernel lists.";
        match kernel {
            Some(running) if running >= self.listed_since => None,
            Some((run_major, run_minor)) => Some(format!(
                "{cause} The {board} is listed from Linux {major}.{minor}, and this is Linux \
                 {run_major}.{run_minor}: update to {major}.{minor} or later. Loading `nct6775` \
                 again on this kernel is not expected to help."
            )),
            None => Some(format!(
                "{cause} The {board} is listed from Linux {major}.{minor}; if this kernel is \
                 older, update it."
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_two_w680_models_are_separate_exact_matches() {
        let plain = access_board(ASUS_VENDOR, "Pro WS W680-ACE").unwrap();
        let ipmi = access_board(ASUS_VENDOR, "Pro WS W680-ACE IPMI").unwrap();
        assert_eq!(plain.board_name, "Pro WS W680-ACE");
        assert_eq!(ipmi.board_name, "Pro WS W680-ACE IPMI");
        assert!(!std::ptr::eq(plain, ipmi));

        // Exact on both strings, as the kernel is: a name that merely contains a
        // row, a different case and another vendor are not the listed board.
        for (vendor, name) in [
            (ASUS_VENDOR, "Pro WS W680-ACE SE"),
            (ASUS_VENDOR, "Pro WS W680"),
            (ASUS_VENDOR, "PRO WS W680-ACE"),
            (ASUS_VENDOR, ""),
            ("ASUS", "Pro WS W680-ACE"),
            ("", "Pro WS W680-ACE"),
            // Workstation boards the kernel does not list at all.
            (ASUS_VENDOR, "Pro WS TRX50-SAGE WIFI"),
            (ASUS_VENDOR, "Pro WS WRX80E-SAGE SE WIFI"),
        ] {
            assert!(access_board(vendor, name).is_none(), "{vendor:?} {name:?}");
        }
    }

    #[test]
    fn the_kernel_note_stops_at_the_release_that_lists_the_board() {
        let board = access_board(ASUS_VENDOR, "Pro WS W680-ACE").unwrap();
        let old = board.kernel_note(Some((6, 3))).unwrap();
        assert!(old.contains("listed from Linux 6.4"), "{old}");
        assert!(old.contains("this is Linux 6.3"), "{old}");
        for listed in [(6, 4), (6, 12), (7, 4)] {
            assert_eq!(board.kernel_note(Some(listed)), None, "{listed:?}");
        }
        // An unread version claims nothing about the running kernel.
        let unknown = board.kernel_note(None).unwrap();
        assert!(unknown.contains("if this kernel is older"), "{unknown}");
        assert!(!unknown.contains("this is Linux"), "{unknown}");
    }

    /// Every named chip is one `nct6775` drives: a row for another driver's chip
    /// would put this module's advice under the wrong driver.
    #[test]
    fn every_row_names_an_nct6775_chip_or_none_and_no_row_repeats() {
        for (i, b) in ASUS_ACCESS_BOARDS.iter().enumerate() {
            if let Some(chip) = b.chip {
                assert_eq!(
                    crate::hwmon::chip_db::expected_driver(chip),
                    "nct6775",
                    "{}",
                    b.board_name
                );
            }
            assert!(
                ASUS_ACCESS_BOARDS[i + 1..]
                    .iter()
                    .all(|o| o.board_name != b.board_name),
                "{} is listed twice",
                b.board_name
            );
        }
    }

    /// The table must not leak into the Gigabyte one, which feeds the module
    /// guard and the missing-chip alert.
    #[test]
    fn no_row_is_an_expected_chip_board_or_a_guarded_one() {
        use crate::hwmon::chip_db::{expected_chips_for_board, superio_guard_declines};
        for b in ASUS_ACCESS_BOARDS {
            for vendor in [ASUS_VENDOR, ""] {
                assert!(expected_chips_for_board(vendor, b.board_name, &[]).is_empty());
                assert!(!superio_guard_declines(vendor, b.board_name));
            }
        }
    }
}
