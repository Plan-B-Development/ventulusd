//! Structured hardware-readiness model (Phase 3).
//!
//! A read-only, diagnose-and-guide model that turns the CPU/hwmon/PWM inventory
//! into a concise list of actionable [`ReadinessItem`]s for the GUI's first-run
//! guide and status surface. It never mutates the system — every item is a
//! statement of fact plus a recommended user action.
//!
//! Follows the `KernelWarning{id, severity, message}` shape (a stable machine
//! `code`, a serialized-lowercase severity, daemon-owned wording), extended with
//! the brief's per-item flags and a positive `Ok` severity so the list reads as
//! a green-and-amber checklist rather than a bag of problems.
//!
//! [`build_readiness`] is a pure function over primitive facts ([`ReadinessInputs`])
//! that the handler derives from the live cache + discovery — no sysfs access
//! here, so it is trivially testable.

use serde::Serialize;

/// Readiness severity, ordered informational-to-critical. `Ok` is a positive
/// "this works" state (the KernelWarning enum has no such level).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ReadinessSeverity {
    Ok,
    Info,
    Warning,
    Critical,
}

impl ReadinessSeverity {
    /// Ordering rank for the overall rollup (higher = more severe).
    fn rank(self) -> u8 {
        match self {
            Self::Ok => 0,
            Self::Info => 1,
            Self::Warning => 2,
            Self::Critical => 3,
        }
    }
}

/// One structured readiness finding (the brief's field set).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReadinessItem {
    /// Stable machine-readable key (e.g. `"cpu_sensor_missing"`) the GUI keys
    /// knowledge-base entries and acknowledgement state off.
    pub code: String,
    pub severity: ReadinessSeverity,
    /// Which subsystem this concerns: `cpu` | `hwmon` | `pwm` | `sensor`.
    pub component: String,
    /// One-line plain-English summary.
    pub summary: String,
    /// Longer technical detail.
    pub detail: String,
    /// Recommended user action (empty for purely-positive items).
    pub recommended_action: String,
    /// Whether the daemon could safely automate the fix (always false in
    /// Phase 3 — discovery is read-only and never auto-remediates).
    pub can_automate: bool,
    pub blocks_monitoring: bool,
    pub blocks_control: bool,
    pub affects_safety: bool,
    pub reboot_may_be_required: bool,
}

impl ReadinessItem {
    /// Base item: all flags false and no recommended action — chain the
    /// builder methods below to set the fields that differ.
    fn new(
        code: &str,
        severity: ReadinessSeverity,
        component: &str,
        summary: &str,
        detail: String,
    ) -> Self {
        Self {
            code: code.into(),
            severity,
            component: component.into(),
            summary: summary.into(),
            detail,
            recommended_action: String::new(),
            can_automate: false,
            blocks_monitoring: false,
            blocks_control: false,
            affects_safety: false,
            reboot_may_be_required: false,
        }
    }

    fn action(mut self, action: &str) -> Self {
        self.recommended_action = action.into();
        self
    }

    fn blocks_control(mut self) -> Self {
        self.blocks_control = true;
        self
    }

    fn affects_safety(mut self) -> Self {
        self.affects_safety = true;
        self
    }

    fn reboot(mut self) -> Self {
        self.reboot_may_be_required = true;
        self
    }
}

/// Read-only facts the readiness builder needs, derived by the handler from the
/// live cache + discovery. Primitive so the builder stays pure and testable.
#[derive(Debug, Clone, Default)]
pub struct ReadinessInputs {
    /// Number of sensors classified as any CPU sub-class.
    pub cpu_sensor_count: usize,
    /// The default-CPU recommendation: `None` = no CPU sensor at all;
    /// `Some(true)` = a high-confidence pick; `Some(false)` = a best-guess pick.
    pub default_cpu_confident: Option<bool>,
    /// Total discovered PWM headers.
    pub pwm_total: usize,
    /// PWM headers whose `pwmN` file is writable.
    pub pwm_writable: usize,
    /// Monitor-only fan tachometers (RPM inputs with no matching `pwmN`).
    pub monitor_only_fan_count: usize,
    /// Sensors quarantined as present-but-unreadable (DEC-193).
    pub unavailable_sensor_count: usize,
    /// Sensors that classified as `unknown_temp`.
    pub unknown_sensor_count: usize,
    /// Persisted preferred CPU sensor status (Phase 5): `None` = none selected;
    /// `Some(true)` = selected and present; `Some(false)` = selected but missing.
    pub selected_cpu_present: Option<bool>,
    /// Persisted preferred motherboard sensor status (same tri-state).
    pub selected_mb_present: Option<bool>,
    /// Writable headers whose latest conclusive PWM-control verdict is
    /// `verified` (DEC-456). Never more than `pwm_writable`.
    pub pwm_verified: usize,
    /// Writable headers whose latest conclusive verdict is `failed` (DEC-456).
    pub pwm_failed: usize,
    /// What points at a management controller (DEC-513).
    pub bmc: crate::hwmon::bmc::BmcFacts,
    /// Who made the computer (DMI `sys_vendor`, DEC-514). Wording only.
    pub system_vendor: Option<String>,
    /// Super-I/O chips with a writable header whose every fan reads 0 RPM
    /// ([`crate::hwmon::bmc::assess`]). Read only with a BMC.
    pub silent_fan_chips: Vec<String>,
}

/// Build the structured readiness list from the read-only inventory facts.
pub fn build_readiness(inp: &ReadinessInputs) -> Vec<ReadinessItem> {
    let mut items = Vec::new();

    // ── CPU temperature source (safety-relevant) ──
    if inp.cpu_sensor_count == 0 {
        items.push(
            ReadinessItem::new(
                "cpu_sensor_missing",
                ReadinessSeverity::Critical,
                "cpu",
                "No CPU temperature sensor detected",
                "No hwmon sensor was classified as a CPU temperature. The daemon's thermal \
                 safety cannot track CPU heat and will force a 40% fan floor after five cycles \
                 without a CPU sensor."
                    .into(),
            )
            .action(
                "Ensure the CPU temperature driver is loaded (coretemp on Intel, k10temp on AMD), \
                 or load the motherboard Super-I/O driver (e.g. it87 / nct6775).",
            )
            .affects_safety(),
        );
    } else {
        items.push(
            ReadinessItem::new(
                "cpu_sensor_present",
                ReadinessSeverity::Ok,
                "cpu",
                "CPU temperature source found",
                format!(
                    "{} CPU temperature sensor(s) detected and available for fan curves and \
                     thermal safety.",
                    inp.cpu_sensor_count
                ),
            )
            .affects_safety(),
        );
        if inp.default_cpu_confident == Some(false) {
            items.push(
                ReadinessItem::new(
                    "cpu_default_low_confidence",
                    ReadinessSeverity::Info,
                    "cpu",
                    "Default CPU sensor is a best guess",
                    "The recommended CPU temperature sensor was chosen heuristically (not \
                     high-confidence); it may not be the most representative sensor."
                        .into(),
                )
                .action("Review the recommended CPU sensor and pick a different one if needed."),
            );
        }
    }

    // ── PWM control availability ──
    if inp.pwm_total == 0 {
        let item = ReadinessItem::new(
            "no_pwm_controls",
            ReadinessSeverity::Warning,
            "pwm",
            "No motherboard PWM fan controls detected",
            "No hwmon pwmN control was discovered, so motherboard-header fan control is \
                 unavailable (any OpenFan / GPU paths are separate)."
                .into(),
        )
        .blocks_control();
        items.push(match firmware_fan_advice(inp) {
            Some(advice) => item.action(&advice),
            None => item
                .action(
                    "Load the Super-I/O driver for your chip (e.g. it87 via DKMS, or nct6775). A \
                     reboot or module reload may be required.",
                )
                .reboot(),
        });
    } else {
        items.push(ReadinessItem::new(
            "pwm_controls_present",
            ReadinessSeverity::Ok,
            "pwm",
            "Motherboard PWM fan controls detected",
            format!(
                "{} PWM header(s) discovered, {} writable.",
                inp.pwm_total, inp.pwm_writable
            ),
        ));
        if inp.pwm_writable < inp.pwm_total {
            items.push(
                ReadinessItem::new(
                    "pwm_read_only",
                    ReadinessSeverity::Warning,
                    "pwm",
                    "Some PWM headers are read-only",
                    format!(
                        "{} of {} PWM header(s) are not writable (the kernel exposes them \
                         read-only), so those fans cannot be controlled.",
                        inp.pwm_total - inp.pwm_writable,
                        inp.pwm_total
                    ),
                )
                .action(
                    "A read-only header usually means the driver supports monitoring but not \
                     control for that channel; an updated/different driver may help, or the \
                     channel is simply not controllable.",
                )
                .blocks_control(),
            );
        }
        // DEC-456: each writable header counts against the daemon's own record
        // of its latest conclusive verdict. A failed verdict is a warning; a
        // header with no verdict yet is the informational note, stated as a
        // count so a partly-verified system says how much is left.
        if inp.pwm_failed > 0 {
            items.push(
                ReadinessItem::new(
                    "pwm_control_failed",
                    ReadinessSeverity::Warning,
                    "pwm",
                    "PWM control failed verification",
                    format!(
                        "{} of {} writable PWM header(s) failed their latest verification: \
                         a write did not change the fan's speed, or the header did not keep \
                         the value written.",
                        inp.pwm_failed, inp.pwm_writable
                    ),
                )
                .action(
                    "Re-run verification from the Hardware page. If it fails again, check the \
                     BIOS fan setting for that header (a BIOS curve or Smart Fan mode can take \
                     it back) and that a fan is connected to it.",
                ),
            );
        }
        let unverified = inp
            .pwm_writable
            .saturating_sub(inp.pwm_verified + inp.pwm_failed);
        if unverified > 0 {
            items.push(
                ReadinessItem::new(
                    "pwm_control_unverified",
                    ReadinessSeverity::Info,
                    "pwm",
                    "PWM control not yet verified",
                    format!(
                        "{} of {} writable PWM header(s) have not been verified yet: whether a \
                         write actually changes that fan's speed has not been checked on this \
                         hardware.",
                        unverified, inp.pwm_writable
                    ),
                )
                .action(
                    "Run fan-control verification for each header to confirm it drives the fan.",
                ),
            );
        }
    }

    // ── Monitor-only fan tachometers ──
    if inp.monitor_only_fan_count > 0 {
        items.push(ReadinessItem::new(
            "monitor_only_fans_present",
            ReadinessSeverity::Info,
            "hwmon",
            "Monitor-only fan tachometers detected",
            format!(
                "{} fan RPM input(s) are not matched to a PWM control: their speed can be read, \
                 and either nothing Linux sees sets it or the chip does not say which control \
                 does.",
                inp.monitor_only_fan_count
            ),
        ));
    }

    // ── Management controller (DEC-513) ──
    items.extend(bmc_item(inp));

    // ── Quarantined (present-but-unreadable) sensors (DEC-193) ──
    if inp.unavailable_sensor_count > 0 {
        items.push(
            ReadinessItem::new(
                "sensors_unavailable",
                ReadinessSeverity::Warning,
                "sensor",
                "Some sensors are present but unreadable",
                format!(
                    "{} discovered sensor(s) fail every read and have been quarantined (e.g. a \
                     WiFi-radio temperature while the radio is off).",
                    inp.unavailable_sensor_count
                ),
            )
            .action(
                "These are display-only and safe to ignore unless one you need is listed — see \
                 the Overview page's Sensors table.",
            ),
        );
    }

    // ── Unclassified sensors ──
    if inp.unknown_sensor_count > 0 {
        items.push(ReadinessItem::new(
            "unknown_sensors_present",
            ReadinessSeverity::Info,
            "sensor",
            "Some temperature sensors could not be classified",
            format!(
                "{} sensor(s) are on unrecognised chips with no classifying label; they still \
                 work but are labelled \"unknown\".",
                inp.unknown_sensor_count
            ),
        ));
    }

    // ── Persisted user selections (Phase 5) — flag stale ones ──
    if inp.selected_cpu_present == Some(false) {
        items.push(
            ReadinessItem::new(
                "selected_cpu_sensor_missing",
                ReadinessSeverity::Warning,
                "cpu",
                "Your selected CPU sensor is no longer present",
                "The CPU temperature sensor you chose is not in the current sensor set — the \
                 hardware or its driver may have changed since you selected it. The daemon has \
                 fallen back to its automatic CPU-sensor pick."
                    .into(),
            )
            .action("Pick a new default CPU sensor."),
        );
    }
    if inp.selected_mb_present == Some(false) {
        items.push(
            ReadinessItem::new(
                "selected_mb_sensor_missing",
                ReadinessSeverity::Warning,
                "sensor",
                "Your selected motherboard sensor is no longer present",
                "The case/motherboard temperature sensor you chose is not in the current sensor \
                 set — the hardware or its driver may have changed since you selected it."
                    .into(),
            )
            .action("Pick a new motherboard sensor."),
        );
    }

    items
}

/// What to do about missing fan controls where a driver is unlikely to be the
/// answer (DEC-514): a machine with a BMC, or one from a maker that runs the fans
/// from firmware. `None` on every other machine, where a driver usually is.
fn firmware_fan_advice(inp: &ReadinessInputs) -> Option<String> {
    // Passive detection cannot see most chips whose driver is not loaded, so an
    // empty section proves nothing and the text must not say it does.
    let only_if = "Do not load a fan driver on a guess: load one the Hardware page's Super-I/O \
                   Architecture section names, or one you know this board needs. An empty \
                   section does not prove there is no fan chip; the opt-in Super-I/O port probe \
                   can check";
    if inp.bmc.is_present() {
        return Some(format!(
            "This machine has a management controller (BMC), which may run the fans: set them in \
             the BMC's web page or the BIOS. {only_if}."
        ));
    }
    let vendor = inp.system_vendor.as_deref()?;
    crate::hwmon::chip_db::is_firmware_fan_vendor(vendor).then(|| {
        format!(
            "{vendor} computers usually run their fans from the firmware, and Linux can control \
             them on few models. {only_if}. The Hardware Compatibility guide says what is known \
             for this maker."
        )
    })
}

/// The one BMC item (DEC-513): a warning where a chip's fans all read 0 RPM, an
/// informational note where only the BMC was seen, nothing without one.
///
/// It never blocks control: a BMC can sit beside headers the Super-I/O chip
/// really does drive, and only a test on this machine tells them apart.
fn bmc_item(inp: &ReadinessInputs) -> Option<ReadinessItem> {
    if !inp.bmc.is_present() {
        return None;
    }
    let mut evidence = Vec::new();
    if !inp.bmc.ipmi_interfaces.is_empty() {
        evidence.push(format!(
            "the kernel's IPMI interface ({})",
            inp.bmc.ipmi_interfaces.join(", ")
        ));
    }
    if !inp.bmc.aspeed_pci_ids.is_empty() {
        evidence.push(format!(
            "an ASPEED management chip on the PCI bus ({})",
            inp.bmc.aspeed_pci_ids.join(", ")
        ));
    }
    if inp.bmc.smbios_ipmi {
        evidence.push("the firmware's own IPMI record (SMBIOS)".into());
    }
    let evidence = evidence.join(" and ");
    if inp.silent_fan_chips.is_empty() {
        return Some(
            ReadinessItem::new(
                "bmc_present",
                ReadinessSeverity::Info,
                "pwm",
                "This machine has a management controller (BMC)",
                format!(
                    "Found by {evidence}. On many server and workstation boards the BMC runs \
                     some or all of the fan headers, and fans plugged into a management card \
                     are always its own. Ventulus neither sees nor controls fans through a BMC."
                ),
            )
            .action(if inp.pwm_total == 0 {
                "Set the BMC's own fans in the BMC's web page or the BIOS."
            } else {
                "Run fan-control verification on each header before relying on a profile, and \
                 set the BMC's own fans in the BMC's web page or the BIOS."
            }),
        );
    }
    Some(
        ReadinessItem::new(
            "bmc_may_own_fans",
            ReadinessSeverity::Warning,
            "pwm",
            "The fans may be run by the management controller (BMC)",
            format!(
                "Every fan speed on {} reads 0 RPM, although its headers accept writes, and \
                 this machine has a BMC (found by {evidence}). The likely reason is that the \
                 fans are wired to the BMC, so nothing Ventulus writes reaches them.",
                inp.silent_fan_chips.join(", ")
            ),
        )
        .action(
            "Run fan-control verification on each header, and do not rely on a profile for \
             cooling until a fan responds. If the BMC runs the fans, set them in the BMC's web \
             page or the BIOS. If you stopped every fan on purpose, ignore this.",
        ),
    )
}

/// The overall rollup severity = the most severe item (`Ok` when empty).
pub fn overall_severity(items: &[ReadinessItem]) -> ReadinessSeverity {
    items
        .iter()
        .map(|i| i.severity)
        .max_by_key(|s| s.rank())
        .unwrap_or(ReadinessSeverity::Ok)
}

/// Compact readiness rollup mirrored onto `/status` + `/poll` (DEC-206) so the
/// GUI Dashboard can show a single health chip without fetching the expensive
/// `/inventory/readiness` list on the 1 Hz poll. Derived from the same
/// [`ReadinessItem`] list the full endpoint returns, cached in `AppState`, and
/// refreshed only on discovery-changing events (startup / rescan /
/// preferred-sensor / readiness GET) — never recomputed on the poll path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReadinessRollup {
    /// Rollup severity = the most severe item (see [`overall_severity`]).
    pub overall: ReadinessSeverity,
    /// Item counts by severity. `Ok` (positive) items are not counted — the
    /// chip's "N to fix" is `critical + warning`.
    pub critical: usize,
    pub warning: usize,
    pub info: usize,
    /// The most-severe item's one-line summary + stable `code`, so the chip can
    /// name the single most-important next step and deep-link to it. Both
    /// omitted when `overall` is `Ok` (nothing to fix).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_code: Option<String>,
}

/// Derive the compact [`ReadinessRollup`] from the full item list. Pure.
///
/// `top_*` = the first item whose severity equals `overall`, skipping `Ok`
/// (matches the GUI view's stable "most severe first" sort), so the chip's
/// headline equals the merged tab's first actionable row. When `overall` is
/// `Ok` there is nothing to fix ⇒ `top_*` are `None`.
pub fn derive_rollup(overall: ReadinessSeverity, items: &[ReadinessItem]) -> ReadinessRollup {
    let mut critical = 0;
    let mut warning = 0;
    let mut info = 0;
    for it in items {
        match it.severity {
            ReadinessSeverity::Critical => critical += 1,
            ReadinessSeverity::Warning => warning += 1,
            ReadinessSeverity::Info => info += 1,
            ReadinessSeverity::Ok => {}
        }
    }
    let (top_summary, top_code) = if overall == ReadinessSeverity::Ok {
        (None, None)
    } else {
        items
            .iter()
            .find(|it| it.severity == overall)
            .map(|it| (Some(it.summary.clone()), Some(it.code.clone())))
            .unwrap_or((None, None))
    };
    ReadinessRollup {
        overall,
        critical,
        warning,
        info,
        top_summary,
        top_code,
    }
}

/// A daemon-owned hardware-assessment snapshot (DEC-207): the product of ONE
/// passive scan, shared by every readiness/Super-I/O consumer so the expensive
/// work (cache snapshot + `/sys` walk + `runtime.toml` read + Super-I/O detect)
/// runs once instead of three times. Read-only; produced off the 1 Hz poll path
/// and cached in `AppState`. `scanned_at` is a monotonic [`std::time::Instant`]
/// (so TTL math is clock-safe); the wire carries the relative `scanned_age_ms`.
#[derive(Debug, Clone)]
pub struct HardwareAssessment {
    /// Rollup severity == `rollup.overall` == `overall_severity(&items)`.
    pub overall: ReadinessSeverity,
    /// The full readiness list (base items + Super-I/O enrichment).
    pub items: Vec<ReadinessItem>,
    /// Compact rollup derived from `items` (mirrored onto `/status`+`/poll`).
    pub rollup: ReadinessRollup,
    /// The passive Super-I/O report the enrichment items were derived from.
    pub superio: crate::hwmon::superio::SuperIoReport,
    /// Monotonic scan id, assigned by the cache on store (0 before that).
    pub generation: u64,
    /// When this scan completed (monotonic clock).
    pub scanned_at: std::time::Instant,
}

impl HardwareAssessment {
    /// Compose an assessment from the base readiness items + the Super-I/O report,
    /// enforcing the `overall`/`rollup`/`items` invariant in one place: the
    /// Super-I/O enrichment is appended, then `overall` and the compact `rollup`
    /// are derived from the combined list. `generation` stays 0 until the cache
    /// assigns it on store; `scanned_at` is stamped now.
    pub fn from_parts(
        mut items: Vec<ReadinessItem>,
        superio: crate::hwmon::superio::SuperIoReport,
    ) -> Self {
        // DEC-513: where this kernel cannot reach the board's chip, the generic
        // "load the driver" would contradict the advice beside it.
        if superio.kernel_board_note.is_some() {
            for item in items.iter_mut().filter(|i| i.code == "no_pwm_controls") {
                item.recommended_action =
                    "This kernel may be too old to reach this board's fan chip. \
                     The Hardware page's Super-I/O Architecture section names the kernel that \
                     does."
                        .into();
                item.reboot_may_be_required = true;
            }
        }
        items.extend(superio_readiness_items(&superio));
        let overall = overall_severity(&items);
        let rollup = derive_rollup(overall, &items);
        Self {
            overall,
            items,
            rollup,
            superio,
            generation: 0,
            scanned_at: std::time::Instant::now(),
        }
    }
}

use crate::hwmon::chip_db::SUPERIO_GUARD_MODULES;

/// Map a passive Super-I/O detection report (DEC-202) into readiness items, so
/// board-specific "your chip has no driver loaded" guidance surfaces in the
/// existing readiness list alongside the generic `no_pwm_controls` item. Lives
/// here (not in the handler) because `ReadinessItem`'s builders are private to
/// this module. The handler appends the result and recomputes `overall`.
///
/// One aggregate item at most (the GUI keys off `code`):
/// `superio_driver_unloaded` when any detected chip is present-but-unbound with
/// a load recommendation. The `superio_acpi_conflict` item is retired (SBR-07):
/// its `/proc/ioports` source never lists an ACPI OpRegion.
pub fn superio_readiness_items(
    report: &crate::hwmon::superio::SuperIoReport,
) -> Vec<ReadinessItem> {
    let mut items = Vec::new();

    let unbound: Vec<String> = report
        .chips
        .iter()
        .filter(|c| c.recommendation.is_some())
        .map(|c| format!("{} → {}", c.chip_name, c.expected_module))
        .collect();
    if !unbound.is_empty() {
        // [HOST-d / DEC-327] This item fires for BOTH "no driver loaded" and
        // "driver loaded but it did not bind", and it used to describe only the
        // first — so on a machine whose driver is loaded it asserted the
        // opposite of the truth, directly beside a per-chip recommendation that
        // (since this change) correctly says the driver is already there.
        //
        // The `code` is deliberately NOT renamed: the GUI keys off it, so a
        // rename is a contract change. Only the human-readable half moves.
        let any_loaded = report
            .chips
            .iter()
            .any(|c| c.recommendation.is_some() && c.module_loaded);
        let (title, tail) = if any_loaded {
            (
                "Motherboard Super-I/O chip detected but its driver did not bind",
                "The driver is loaded; it did not attach to the chip. See the per-chip \
                 recommendation for what that means on this board — on some it is an ACPI \
                 resource conflict, and on others no available driver can reach the chip.",
            )
        } else {
            (
                "Motherboard Super-I/O chip detected without its driver loaded",
                "Loading the driver is what makes the motherboard fan headers and sensors \
                 appear.",
            )
        };
        // `DC-bw` (i): on a Gigabyte board the package's Super-I/O guard declines
        // `nct6775` and `w83627ehf`, so a `modprobe` of either reports success and
        // binds nothing. The report carries no board vendor, so this is keyed on
        // the modules and says which boards it applies to.
        // DEC-513: on an ASUS board this kernel does not list, neither tail is
        // the cause, and loading the driver is not the fix.
        let tail = match &report.kernel_board_note {
            Some(note) => note.as_str(),
            None => tail,
        };
        let guard_note = if report.kernel_board_note.is_none()
            && !any_loaded
            && report.chips.iter().any(|c| {
                c.recommendation.is_some()
                    && SUPERIO_GUARD_MODULES.contains(&c.expected_module.as_str())
            }) {
            " On a Gigabyte board this package's Super-I/O guard declines nct6775 and \
             w83627ehf, because Gigabyte boards carry their fans on ITE chips and those \
             modules' probe can hide a second one. Loading either there reports success and \
             nothing appears; `sudo journalctl -b -t ventulus-superio-guard` shows each \
             module it declined."
        } else {
            ""
        };
        // DEC-500: a chip that needs an out-of-tree driver which is not loaded,
        // on a kernel that refuses unsigned modules — the likeliest reason an
        // installed build is not loaded. The per-chip risk note says how to
        // enrol the key.
        let signing_note = if report.signed_modules_only == Some(true)
            && report.chips.iter().any(|c| {
                !c.module_loaded && c.recommendation.as_ref().is_some_and(|r| !r.in_mainline)
            }) {
            " This kernel loads only signed modules, so an out-of-tree driver that is unsigned, \
             or signed with a key this machine has not enrolled, is refused when it loads; the \
             per-chip recommendation says how to enrol the key DKMS signed it with."
        } else {
            ""
        };
        items.push(
            ReadinessItem::new(
                "superio_driver_unloaded",
                ReadinessSeverity::Warning,
                "hwmon",
                title,
                format!(
                    "{} Super-I/O chip(s) were detected but no matching kernel driver is bound: \
                     {}. {tail}{guard_note}{signing_note}",
                    unbound.len(),
                    unbound.join(", ")
                ),
            )
            .action(if any_loaded || report.kernel_board_note.is_some() {
                // [security-reviewer finding 4] The loaded branch deliberately
                // offers no copy-paste command, so promising one here would be
                // the same defect this change fixes, one field over — an
                // incomplete correction of exactly the kind the project rulebook
                // records as its own defect class.
                "Open the Hardware page's Super-I/O Architecture section and read the per-chip \
                 recommendation — it says whether anything can be done on this board, and on \
                 some there is nothing to configure."
            } else {
                "Open the Hardware page's Super-I/O Architecture section for the exact module \
                 and copy-paste command; a reboot or module reload may be needed."
            })
            .reboot(),
        );
    }

    items
}

#[cfg(test)]
mod tests {
    use super::*;

    fn has(items: &[ReadinessItem], code: &str) -> bool {
        items.iter().any(|i| i.code == code)
    }

    fn get<'a>(items: &'a [ReadinessItem], code: &str) -> &'a ReadinessItem {
        items.iter().find(|i| i.code == code).expect("item present")
    }

    #[test]
    fn no_cpu_sensor_is_critical_and_safety() {
        let items = build_readiness(&ReadinessInputs {
            cpu_sensor_count: 0,
            default_cpu_confident: None,
            pwm_total: 2,
            pwm_writable: 2,
            ..Default::default()
        });
        let it = get(&items, "cpu_sensor_missing");
        assert_eq!(it.severity, ReadinessSeverity::Critical);
        assert!(it.affects_safety);
        assert!(!it.can_automate);
        assert!(!has(&items, "cpu_sensor_present"));
        assert_eq!(overall_severity(&items), ReadinessSeverity::Critical);
    }

    #[test]
    fn cpu_present_high_confidence_has_no_low_conf_note() {
        let items = build_readiness(&ReadinessInputs {
            cpu_sensor_count: 1,
            default_cpu_confident: Some(true),
            pwm_total: 2,
            pwm_writable: 2,
            ..Default::default()
        });
        assert_eq!(
            get(&items, "cpu_sensor_present").severity,
            ReadinessSeverity::Ok
        );
        assert!(get(&items, "cpu_sensor_present").affects_safety);
        assert!(!has(&items, "cpu_default_low_confidence"));
    }

    #[test]
    fn cpu_low_confidence_adds_info_note() {
        let items = build_readiness(&ReadinessInputs {
            cpu_sensor_count: 2,
            default_cpu_confident: Some(false),
            pwm_total: 1,
            pwm_writable: 1,
            ..Default::default()
        });
        assert_eq!(
            get(&items, "cpu_default_low_confidence").severity,
            ReadinessSeverity::Info
        );
    }

    #[test]
    fn no_pwm_warns_blocks_control_and_needs_reboot() {
        let items = build_readiness(&ReadinessInputs {
            cpu_sensor_count: 1,
            default_cpu_confident: Some(true),
            pwm_total: 0,
            pwm_writable: 0,
            ..Default::default()
        });
        let it = get(&items, "no_pwm_controls");
        assert_eq!(it.severity, ReadinessSeverity::Warning);
        assert!(it.blocks_control);
        assert!(it.reboot_may_be_required);
        assert!(!has(&items, "pwm_control_unverified"));
    }

    #[test]
    fn all_writable_pwm_has_no_read_only_warning() {
        // B3: when every header is writable (pwm_writable == pwm_total) the
        // read-only warning must be ABSENT. Kills `pwm_writable < pwm_total` → `<=`,
        // which would emit `pwm_read_only` (with blocks_control) on healthy hardware.
        let items = build_readiness(&ReadinessInputs {
            cpu_sensor_count: 1,
            default_cpu_confident: Some(true),
            pwm_total: 3,
            pwm_writable: 3,
            ..Default::default()
        });
        assert!(has(&items, "pwm_controls_present"));
        assert!(!has(&items, "pwm_read_only"));
        // At least one writable header → the unverified note IS present.
        assert!(has(&items, "pwm_control_unverified"));
    }

    #[test]
    fn some_read_only_pwm_warns_but_still_lists_writable() {
        let items = build_readiness(&ReadinessInputs {
            cpu_sensor_count: 1,
            default_cpu_confident: Some(true),
            pwm_total: 3,
            pwm_writable: 1,
            ..Default::default()
        });
        assert!(has(&items, "pwm_controls_present"));
        assert_eq!(
            get(&items, "pwm_read_only").severity,
            ReadinessSeverity::Warning
        );
        assert!(get(&items, "pwm_read_only").blocks_control);
        // At least one writable header → the unverified note is present.
        assert!(has(&items, "pwm_control_unverified"));
    }

    #[test]
    fn all_read_only_pwm_has_no_unverified_note() {
        let items = build_readiness(&ReadinessInputs {
            cpu_sensor_count: 1,
            default_cpu_confident: Some(true),
            pwm_total: 2,
            pwm_writable: 0,
            ..Default::default()
        });
        assert!(has(&items, "pwm_read_only"));
        assert!(!has(&items, "pwm_control_unverified"));
    }

    fn pwm_inputs(writable: usize, verified: usize, failed: usize) -> ReadinessInputs {
        ReadinessInputs {
            cpu_sensor_count: 1,
            default_cpu_confident: Some(true),
            pwm_total: writable,
            pwm_writable: writable,
            pwm_verified: verified,
            pwm_failed: failed,
            ..Default::default()
        }
    }

    #[test]
    fn partly_verified_headers_count_what_is_left() {
        // DEC-456: the note states how many writable headers still lack a
        // verdict, not merely that some writable header exists.
        let items = build_readiness(&pwm_inputs(3, 1, 0));
        let it = get(&items, "pwm_control_unverified");
        assert_eq!(it.severity, ReadinessSeverity::Info);
        assert!(it.detail.starts_with("2 of 3 "), "{}", it.detail);
        assert!(!has(&items, "pwm_control_failed"));
    }

    #[test]
    fn every_header_verified_clears_the_note() {
        // Presence first: the same hardware with no verdicts carries the note.
        assert!(has(
            &build_readiness(&pwm_inputs(2, 0, 0)),
            "pwm_control_unverified"
        ));
        let items = build_readiness(&pwm_inputs(2, 2, 0));
        assert!(!has(&items, "pwm_control_unverified"));
        assert!(!has(&items, "pwm_control_failed"));
        assert!(has(&items, "pwm_controls_present"));
    }

    #[test]
    fn a_failed_verdict_is_a_warning_and_is_not_counted_as_unverified() {
        let items = build_readiness(&pwm_inputs(3, 1, 1));
        let failed = get(&items, "pwm_control_failed");
        assert_eq!(failed.severity, ReadinessSeverity::Warning);
        assert!(failed.detail.starts_with("1 of 3 "), "{}", failed.detail);
        assert!(!failed.blocks_control);
        assert!(!failed.recommended_action.is_empty());
        let unverified = get(&items, "pwm_control_unverified");
        assert!(
            unverified.detail.starts_with("1 of 3 "),
            "{}",
            unverified.detail
        );

        // Every header failed: the warning alone, no "not yet verified" note.
        let all_failed = build_readiness(&pwm_inputs(2, 0, 2));
        assert!(has(&all_failed, "pwm_control_failed"));
        assert!(!has(&all_failed, "pwm_control_unverified"));
        assert_eq!(overall_severity(&all_failed), ReadinessSeverity::Warning);
    }

    #[test]
    fn monitor_unavailable_and_unknown_surface_as_items() {
        let items = build_readiness(&ReadinessInputs {
            cpu_sensor_count: 1,
            default_cpu_confident: Some(true),
            pwm_total: 1,
            pwm_writable: 1,
            monitor_only_fan_count: 2,
            unavailable_sensor_count: 1,
            unknown_sensor_count: 3,
            ..Default::default()
        });
        assert_eq!(
            get(&items, "monitor_only_fans_present").severity,
            ReadinessSeverity::Info
        );
        assert_eq!(
            get(&items, "sensors_unavailable").severity,
            ReadinessSeverity::Warning
        );
        assert_eq!(
            get(&items, "unknown_sensors_present").severity,
            ReadinessSeverity::Info
        );
    }

    #[test]
    fn overall_is_max_severity() {
        let mixed = vec![
            ReadinessItem::new("a", ReadinessSeverity::Ok, "x", "s", "d".into()),
            ReadinessItem::new("b", ReadinessSeverity::Warning, "x", "s", "d".into()),
            ReadinessItem::new("c", ReadinessSeverity::Info, "x", "s", "d".into()),
        ];
        assert_eq!(overall_severity(&mixed), ReadinessSeverity::Warning);
        assert_eq!(overall_severity(&[]), ReadinessSeverity::Ok);
        let crit = vec![ReadinessItem::new(
            "d",
            ReadinessSeverity::Critical,
            "x",
            "s",
            "d".into(),
        )];
        assert_eq!(overall_severity(&crit), ReadinessSeverity::Critical);
    }

    #[test]
    fn selected_sensor_missing_items_flag_stale_selections() {
        // Selected-but-missing → warning items; present / None → nothing.
        let items = build_readiness(&ReadinessInputs {
            cpu_sensor_count: 1,
            default_cpu_confident: Some(true),
            pwm_total: 1,
            pwm_writable: 1,
            selected_cpu_present: Some(false),
            selected_mb_present: Some(false),
            ..Default::default()
        });
        assert_eq!(
            get(&items, "selected_cpu_sensor_missing").severity,
            ReadinessSeverity::Warning
        );
        assert_eq!(
            get(&items, "selected_mb_sensor_missing").severity,
            ReadinessSeverity::Warning
        );

        let present = build_readiness(&ReadinessInputs {
            cpu_sensor_count: 1,
            default_cpu_confident: Some(true),
            pwm_total: 1,
            pwm_writable: 1,
            selected_cpu_present: Some(true),
            selected_mb_present: None,
            ..Default::default()
        });
        assert!(!has(&present, "selected_cpu_sensor_missing"));
        assert!(!has(&present, "selected_mb_sensor_missing"));
    }

    #[test]
    fn severity_serialises_lowercase() {
        assert_eq!(
            serde_json::to_value(ReadinessSeverity::Critical).unwrap(),
            serde_json::json!("critical")
        );
        assert_eq!(
            serde_json::to_value(ReadinessSeverity::Ok).unwrap(),
            serde_json::json!("ok")
        );
    }

    #[test]
    fn superio_item_emitted_for_unbound_chip() {
        use crate::hwmon::superio::{
            Evidence, SuperIoChip, SuperIoRecommendation, SuperIoReport, SuperIoVendor,
        };
        let report = SuperIoReport {
            arch_supported: true,
            chips: vec![SuperIoChip {
                chip_name: "it8688".into(),
                vendor: SuperIoVendor::Ite,
                evidence: vec![Evidence::DmiBoardTable],
                confidence: crate::hwmon::classify::Confidence::Medium,
                bound_driver: None,
                expected_module: "it87".into(),
                module_loaded: false,
                hwmon_present: false,
                recommendation: Some(SuperIoRecommendation {
                    module: "it87".into(),
                    in_mainline: false,
                    load_hint: "build it87 from frankcrawford/it87".into(),
                    reason: "board lists it8688".into(),
                    risk_notes: vec![],
                }),
                caveats: vec![],
            }],
            notes: vec![],
            signed_modules_only: None,
            kernel_board_note: None,
        };
        let items = superio_readiness_items(&report);
        let codes: Vec<&str> = items.iter().map(|i| i.code.as_str()).collect();
        assert_eq!(codes, vec!["superio_driver_unloaded"]);
        let unloaded = items
            .iter()
            .find(|i| i.code == "superio_driver_unloaded")
            .unwrap();
        assert!(unloaded.detail.contains("it8688 → it87"));
        assert!(unloaded.reboot_may_be_required);
        assert_eq!(unloaded.severity, ReadinessSeverity::Warning);
    }

    /// `DC-bw` (i): on a Gigabyte board the package's guard declines `nct6775`
    /// and `w83627ehf`, so "load the driver" is a promise a `modprobe` there
    /// cannot keep. The item names the guard exactly when an unbound chip wants
    /// one of those modules and it is not loaded — asserted against the other
    /// two states, so a note that always or never appears fails.
    #[test]
    fn the_unbound_item_names_the_guard_only_for_a_module_it_declines() {
        use crate::hwmon::superio::{
            Evidence, SuperIoChip, SuperIoRecommendation, SuperIoReport, SuperIoVendor,
        };
        let report =
            |chip: &str, module: &str, vendor: SuperIoVendor, loaded: bool| SuperIoReport {
                arch_supported: true,
                chips: vec![SuperIoChip {
                    chip_name: chip.into(),
                    vendor,
                    evidence: vec![Evidence::DmiBoardTable],
                    confidence: crate::hwmon::classify::Confidence::Medium,
                    bound_driver: None,
                    expected_module: module.into(),
                    module_loaded: loaded,
                    hwmon_present: false,
                    recommendation: Some(SuperIoRecommendation {
                        module: module.into(),
                        in_mainline: true,
                        load_hint: "irrelevant here".into(),
                        reason: "irrelevant here".into(),
                        risk_notes: vec![],
                    }),
                    caveats: vec![],
                }],
                notes: vec![],
                signed_modules_only: None,
                kernel_board_note: None,
            };
        let detail = |r: SuperIoReport| {
            superio_readiness_items(&r)
                .into_iter()
                .find(|i| i.code == "superio_driver_unloaded")
                .expect("an unbound chip with a recommendation must emit the item")
                .detail
        };
        let guard = "ventulus-superio-guard";

        for module in SUPERIO_GUARD_MODULES {
            let d = detail(report("nct6798", module, SuperIoVendor::Nuvoton, false));
            assert!(
                d.contains(guard),
                "{module} unloaded must name the guard: {d}"
            );
            assert!(d.contains("Gigabyte"), "...and say which boards: {d}");
        }
        // A module the guard never touches: no note.
        let ite = detail(report("it8696", "it87", SuperIoVendor::Ite, false));
        assert!(!ite.contains(guard), "it87 is never declined: {ite}");
        // Loaded but unbound: the guard did not decline it, so no note.
        let loaded = detail(report("nct6798", "nct6775", SuperIoVendor::Nuvoton, true));
        assert!(
            !loaded.contains(guard),
            "a loaded module was not declined: {loaded}"
        );
    }

    /// The readiness note's module list is the guard's. Read from the shipped
    /// modprobe file, so adding a module to the guard without the note fails.
    #[test]
    fn superio_guard_modules_match_the_shipped_modprobe_file() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../packaging/modprobe.d-ventulus-superio.conf");
        let text = std::fs::read_to_string(&path).expect("modprobe.d file is in the repo");
        let mut guarded: Vec<&str> = text
            .lines()
            .filter(|l| l.starts_with("install "))
            .filter_map(|l| l.split_whitespace().nth(1))
            .collect();
        guarded.sort_unstable();
        let mut ours = SUPERIO_GUARD_MODULES.to_vec();
        ours.sort_unstable();
        assert!(
            !guarded.is_empty(),
            "no install lines parsed from {}",
            path.display()
        );
        assert_eq!(guarded, ours);
    }

    /// [HOST-d / DEC-327] The item fires for two different states and must not
    /// describe both as the first. Asserted as a RELATIONSHIP between the two
    /// renderings, not against a literal, and with both branches present — one
    /// branch alone passes with the condition stuck on either answer.
    #[test]
    fn the_unbound_item_says_did_not_bind_when_the_driver_is_actually_loaded() {
        use crate::hwmon::superio::{
            Evidence, SuperIoChip, SuperIoRecommendation, SuperIoReport, SuperIoVendor,
        };
        let report = |module_loaded: bool| SuperIoReport {
            arch_supported: true,
            chips: vec![SuperIoChip {
                chip_name: "it8696".into(),
                vendor: SuperIoVendor::Ite,
                evidence: vec![Evidence::DmiBoardTable],
                confidence: crate::hwmon::classify::Confidence::Medium,
                bound_driver: None,
                expected_module: "it87".into(),
                module_loaded,
                hwmon_present: false,
                recommendation: Some(SuperIoRecommendation {
                    module: "it87".into(),
                    in_mainline: false,
                    load_hint: "irrelevant here".into(),
                    reason: "board lists it8696".into(),
                    risk_notes: vec![],
                }),
                caveats: vec![],
            }],
            notes: vec![],
            signed_modules_only: None,
            kernel_board_note: None,
        };
        let item = |loaded: bool| {
            superio_readiness_items(&report(loaded))
                .into_iter()
                .find(|i| i.code == "superio_driver_unloaded")
                .expect("an unbound chip with a recommendation must emit the item")
        };
        let loaded = item(true);
        let not_loaded = item(false);

        // The state this host is actually in.
        assert!(
            loaded.summary.contains("did not bind"),
            "a loaded driver that failed to attach must not be described as \
             unloaded. got: {}",
            loaded.summary
        );
        assert!(
            !loaded.detail.contains("Loading the driver is what makes"),
            "...and must not be told that loading it is the remedy"
        );
        // The opposite branch, unchanged — deleting it would be a regression.
        assert!(not_loaded.summary.contains("without its driver loaded"));
        assert!(not_loaded
            .detail
            .contains("Loading the driver is what makes"));
        // The two must genuinely differ, or the condition is stuck.
        assert_ne!(loaded.summary, not_loaded.summary);
        // [security-reviewer finding 4] The action must not promise a
        // copy-paste command on the branch that deliberately offers none.
        assert!(
            !loaded.recommended_action.contains("copy-paste command"),
            "the loaded branch offers no command; promising one is the same \
             defect one field over. got: {}",
            loaded.recommended_action
        );
        assert!(
            not_loaded.recommended_action.contains("copy-paste command"),
            "...but the not-loaded branch genuinely has one and must keep it"
        );
        assert_ne!(loaded.recommended_action, not_loaded.recommended_action);
        // The GUI keys off `code`: renaming it is a contract change, so pin it.
        assert_eq!(loaded.code, not_loaded.code);
        assert_eq!(loaded.severity, not_loaded.severity);
    }

    /// DEC-500: the aggregate names a kernel that refuses unsigned modules
    /// only where a chip needs an out-of-tree driver that is not loaded — the
    /// state a refused build leaves — and only on that verdict.
    #[test]
    fn the_unbound_item_names_a_kernel_that_refuses_unsigned_modules() {
        use crate::hwmon::superio::{
            Evidence, SuperIoChip, SuperIoRecommendation, SuperIoReport, SuperIoVendor,
        };
        let report = |signed: Option<bool>, in_mainline: bool, loaded: bool| SuperIoReport {
            arch_supported: true,
            chips: vec![SuperIoChip {
                chip_name: "it8696".into(),
                vendor: SuperIoVendor::Ite,
                evidence: vec![Evidence::DmiBoardTable],
                confidence: crate::hwmon::classify::Confidence::Medium,
                bound_driver: None,
                expected_module: "it87".into(),
                module_loaded: loaded,
                hwmon_present: false,
                recommendation: Some(SuperIoRecommendation {
                    module: "it87".into(),
                    in_mainline,
                    load_hint: "irrelevant here".into(),
                    reason: "irrelevant here".into(),
                    risk_notes: vec![],
                }),
                caveats: vec![],
            }],
            notes: vec![],
            signed_modules_only: signed,
            kernel_board_note: None,
        };
        let detail = |r: SuperIoReport| {
            superio_readiness_items(&r)
                .into_iter()
                .find(|i| i.code == "superio_driver_unloaded")
                .expect("an unbound chip with a recommendation must emit the item")
                .detail
        };
        let signing = "loads only signed modules";
        assert!(detail(report(Some(true), false, false)).contains(signing));
        assert!(!detail(report(Some(false), false, false)).contains(signing));
        assert!(!detail(report(None, false, false)).contains(signing));
        // The driver the kernel ships drives it: nothing to sign.
        assert!(!detail(report(Some(true), true, false)).contains(signing));
        // Loaded: a refused build is not loaded, so this is not that state.
        assert!(!detail(report(Some(true), false, true)).contains(signing));
    }

    #[test]
    fn superio_items_empty_when_nothing_unbound_and_no_conflict() {
        use crate::hwmon::superio::SuperIoReport;
        let report = SuperIoReport {
            arch_supported: true,
            chips: vec![],
            notes: vec![],
            signed_modules_only: None,
            kernel_board_note: None,
        };
        assert!(superio_readiness_items(&report).is_empty());
    }

    /// [`DC-l`] The GUI shows `recommended_action` verbatim. Four actions sent
    /// the user to "Diagnostics ▸ …", a page retired by DEC-216. The population
    /// is every item both builders can emit — both `superio_driver_unloaded`
    /// branches included — so an action added later cannot slip past by not
    /// being one of the four this change rewrote.
    #[test]
    fn no_readiness_action_names_the_retired_diagnostics_page() {
        use crate::hwmon::superio::{
            Evidence, SuperIoChip, SuperIoRecommendation, SuperIoReport, SuperIoVendor,
        };
        let report = |module_loaded: bool| SuperIoReport {
            arch_supported: true,
            chips: vec![SuperIoChip {
                chip_name: "it8696".into(),
                vendor: SuperIoVendor::Ite,
                evidence: vec![Evidence::DmiBoardTable],
                confidence: crate::hwmon::classify::Confidence::Medium,
                bound_driver: None,
                expected_module: "it87".into(),
                module_loaded,
                hwmon_present: false,
                recommendation: Some(SuperIoRecommendation {
                    module: "it87".into(),
                    in_mainline: false,
                    load_hint: "irrelevant here".into(),
                    reason: "board lists it8696".into(),
                    risk_notes: vec![],
                }),
                caveats: vec![],
            }],
            notes: vec![],
            signed_modules_only: None,
            kernel_board_note: None,
        };
        let mut items = build_readiness(&ReadinessInputs {
            cpu_sensor_count: 0,
            default_cpu_confident: None,
            pwm_total: 3,
            pwm_writable: 1,
            monitor_only_fan_count: 1,
            unavailable_sensor_count: 1,
            unknown_sensor_count: 1,
            selected_cpu_present: Some(false),
            selected_mb_present: Some(false),
            pwm_verified: 0,
            pwm_failed: 0,
            bmc: Default::default(),
            system_vendor: None,
            silent_fan_chips: Vec::new(),
        });
        let loaded = superio_readiness_items(&report(true));
        let not_loaded = superio_readiness_items(&report(false));

        // Presence first: each rewritten action names where the GUI routes it
        // (the Hardware page's `superio` target, the Overview page's `sensors`).
        let action =
            |items: &[ReadinessItem], code: &str| get(items, code).recommended_action.clone();
        let superio = "the Hardware page's Super-I/O Architecture section";
        assert!(action(&loaded, "superio_driver_unloaded").contains(superio));
        assert!(action(&not_loaded, "superio_driver_unloaded").contains(superio));
        assert!(action(&items, "sensors_unavailable").contains("the Overview page's Sensors table"));

        items.extend(loaded);
        items.extend(not_loaded);
        assert!(
            items
                .iter()
                .filter(|i| !i.recommended_action.is_empty())
                .count()
                >= 6
        );
        for it in &items {
            assert!(
                !it.recommended_action.contains("Diagnostics"),
                "`{}` sends the user to the retired Diagnostics page: {}",
                it.code,
                it.recommended_action
            );
        }
    }

    // ── Management controller (DEC-513) ──

    /// DEC-513: on a kernel that cannot reach the board's chip, no item of the
    /// assessment says to load the driver; on any other machine the generic
    /// action is untouched.
    #[test]
    fn no_item_says_load_the_driver_where_the_kernel_is_the_cause() {
        let action = |note: Option<&str>| {
            let items = build_readiness(&ReadinessInputs::default());
            let superio = crate::hwmon::superio::SuperIoReport {
                arch_supported: true,
                chips: vec![],
                notes: vec![],
                signed_modules_only: None,
                kernel_board_note: note.map(str::to_string),
            };
            let a = HardwareAssessment::from_parts(items, superio);
            get(&a.items, "no_pwm_controls").recommended_action.clone()
        };
        assert!(action(None).contains("Load the Super-I/O driver"));
        let noted = action(Some("NOTE"));
        assert!(!noted.contains("Load"), "{noted}");
        assert!(noted.contains("names the kernel"), "{noted}");
    }

    /// DEC-514: a newer kernel needs a reboot, also on a board with a BMC, whose
    /// own advice does not.
    #[test]
    fn a_newer_kernel_needs_a_reboot_on_a_board_with_a_bmc_too() {
        let reboot = |note: Option<&str>| {
            let items = build_readiness(&ReadinessInputs {
                bmc: crate::hwmon::bmc::BmcFacts {
                    smbios_ipmi: true,
                    ..Default::default()
                },
                ..Default::default()
            });
            let superio = crate::hwmon::superio::SuperIoReport {
                arch_supported: true,
                chips: vec![],
                notes: vec![],
                signed_modules_only: None,
                kernel_board_note: note.map(str::to_string),
            };
            let a = HardwareAssessment::from_parts(items, superio);
            get(&a.items, "no_pwm_controls").reboot_may_be_required
        };
        assert!(!reboot(None));
        assert!(reboot(Some("NOTE")));
    }

    /// Exactly one BMC item: none without a BMC (even with silent fans), a note
    /// with one, and a warning instead of the note once a chip's fans all read
    /// zero. It never blocks control.
    #[test]
    fn a_bmc_is_a_note_and_silent_fans_beside_it_a_warning() {
        let bmc_items = |bmc: bool, silent: &[&str]| {
            let items = build_readiness(&ReadinessInputs {
                cpu_sensor_count: 1,
                default_cpu_confident: Some(true),
                pwm_total: 6,
                pwm_writable: 6,
                pwm_verified: 6,
                bmc: crate::hwmon::bmc::BmcFacts {
                    ipmi_interfaces: vec![],
                    aspeed_pci_ids: if bmc {
                        vec!["1a03:2000".into()]
                    } else {
                        vec![]
                    },
                    smbios_ipmi: false,
                },
                silent_fan_chips: silent.iter().map(|s| s.to_string()).collect(),
                ..Default::default()
            });
            items
                .into_iter()
                .filter(|i| i.code.starts_with("bmc_"))
                .collect::<Vec<_>>()
        };
        assert!(bmc_items(false, &[]).is_empty());
        assert!(bmc_items(false, &["nct6798"]).is_empty());

        let note = bmc_items(true, &[]);
        assert_eq!(note.len(), 1);
        assert_eq!(note[0].code, "bmc_present");
        assert_eq!(note[0].severity, ReadinessSeverity::Info);
        assert!(note[0].detail.contains("1a03:2000"), "{}", note[0].detail);

        let warned = bmc_items(true, &["nct6798"]);
        assert_eq!(warned.len(), 1);
        assert_eq!(warned[0].code, "bmc_may_own_fans");
        assert_eq!(warned[0].severity, ReadinessSeverity::Warning);
        assert!(warned[0].detail.contains("nct6798"), "{}", warned[0].detail);
        for it in note.iter().chain(&warned) {
            assert!(!it.blocks_control, "{}", it.code);
            assert!(!it.recommended_action.is_empty(), "{}", it.code);
        }
    }

    /// DEC-514: a machine whose firmware or BMC runs the fans is not told to load
    /// a Super-I/O driver, and a self-built PC still is.
    #[test]
    fn missing_fan_controls_get_advice_that_fits_the_machine() {
        let run = |vendor: &str, smbios_ipmi: bool| {
            let items = build_readiness(&ReadinessInputs {
                bmc: crate::hwmon::bmc::BmcFacts {
                    smbios_ipmi,
                    ..Default::default()
                },
                system_vendor: Some(vendor.into()),
                ..Default::default()
            });
            assert!(get(&items, "no_pwm_controls").blocks_control);
            items
        };
        let custom = run("Gigabyte Technology Co., Ltd.", false);
        let it = get(&custom, "no_pwm_controls");
        assert!(it.recommended_action.starts_with("Load the Super-I/O"));
        assert!(it.reboot_may_be_required);

        let dell = run("Dell Inc.", false);
        let it = get(&dell, "no_pwm_controls");
        assert!(it.recommended_action.starts_with("Dell Inc. computers"));
        assert!(!it.reboot_may_be_required);
        assert!(!has(&dell, "bmc_present"));

        let server = run("Dell Inc.", true);
        let it = get(&server, "no_pwm_controls");
        assert!(it.recommended_action.contains("(BMC)"));
        let bmc = get(&server, "bmc_present");
        assert!(bmc.detail.contains("SMBIOS"), "{}", bmc.detail);
        // No header exists to verify.
        assert!(!bmc.recommended_action.contains("verification"));
    }

    // ── ReadinessRollup / derive_rollup (DEC-206) ──

    #[test]
    fn derive_rollup_counts_and_top_from_readiness_list() {
        // No CPU sensor (critical) + read-only PWM (warning) + unknown (info).
        let items = build_readiness(&ReadinessInputs {
            cpu_sensor_count: 0,
            default_cpu_confident: None,
            pwm_total: 3,
            pwm_writable: 1,
            unknown_sensor_count: 2,
            ..Default::default()
        });
        let overall = overall_severity(&items);
        let rollup = derive_rollup(overall, &items);
        assert_eq!(rollup.overall, ReadinessSeverity::Critical);
        // Deterministic for these inputs: cpu_sensor_missing (crit);
        // pwm_read_only (warn); pwm_control_unverified + unknown_sensors_present
        // (info); pwm_controls_present (ok, uncounted).
        assert_eq!(rollup.critical, 1);
        assert_eq!(rollup.warning, 1);
        assert_eq!(rollup.info, 2);
        // top_* = the first item at the overall (critical) severity.
        assert_eq!(rollup.top_code.as_deref(), Some("cpu_sensor_missing"));
        assert_eq!(
            rollup.top_summary.as_deref(),
            Some("No CPU temperature sensor detected")
        );
    }

    #[test]
    fn derive_rollup_top_is_first_item_at_overall_severity_skipping_ok() {
        // ok, then two warnings — top must be the FIRST warning, not the ok item.
        let items = vec![
            ReadinessItem::new("ok_one", ReadinessSeverity::Ok, "cpu", "fine", "d".into()),
            ReadinessItem::new(
                "warn_one",
                ReadinessSeverity::Warning,
                "pwm",
                "first warning",
                "d".into(),
            ),
            ReadinessItem::new(
                "warn_two",
                ReadinessSeverity::Warning,
                "pwm",
                "second warning",
                "d".into(),
            ),
        ];
        let rollup = derive_rollup(overall_severity(&items), &items);
        assert_eq!(rollup.overall, ReadinessSeverity::Warning);
        assert_eq!(rollup.warning, 2);
        assert_eq!(rollup.top_code.as_deref(), Some("warn_one"));
        assert_eq!(rollup.top_summary.as_deref(), Some("first warning"));
    }

    #[test]
    fn derive_rollup_all_ok_has_no_top_and_zero_issue_counts() {
        let items = vec![
            ReadinessItem::new(
                "cpu_sensor_present",
                ReadinessSeverity::Ok,
                "cpu",
                "s",
                "d".into(),
            ),
            ReadinessItem::new(
                "pwm_controls_present",
                ReadinessSeverity::Ok,
                "pwm",
                "s",
                "d".into(),
            ),
        ];
        let rollup = derive_rollup(overall_severity(&items), &items);
        assert_eq!(rollup.overall, ReadinessSeverity::Ok);
        assert_eq!((rollup.critical, rollup.warning, rollup.info), (0, 0, 0));
        assert!(rollup.top_summary.is_none());
        assert!(rollup.top_code.is_none());
    }

    #[test]
    fn derive_rollup_empty_is_ok_with_no_top() {
        let rollup = derive_rollup(overall_severity(&[]), &[]);
        assert_eq!(rollup.overall, ReadinessSeverity::Ok);
        assert_eq!((rollup.critical, rollup.warning, rollup.info), (0, 0, 0));
        assert!(rollup.top_code.is_none());
    }

    #[test]
    fn rollup_serialises_lowercase_and_omits_top_when_none() {
        let ok = derive_rollup(ReadinessSeverity::Ok, &[]);
        let v = serde_json::to_value(&ok).unwrap();
        assert_eq!(v["overall"], serde_json::json!("ok"));
        assert_eq!(v["critical"], serde_json::json!(0));
        assert!(v.get("top_summary").is_none());
        assert!(v.get("top_code").is_none());
    }
}
