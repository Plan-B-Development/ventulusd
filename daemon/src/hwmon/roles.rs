//! Per-channel PWM header **roles** — what a fan header actually drives
//! (AIO-MB Phase 1).
//!
//! Distinct from [`crate::hwmon::aio`]'s `is_aio`, and deliberately so. `is_aio`
//! is **chip-level**: "this hwmon device is itself a liquid cooler" (an NZXT
//! Kraken, an Aquacomputer D5 Next). That is the right question for a cooler
//! plugged in over USB, and it is preserved unchanged.
//!
//! It is the wrong question for the far commoner case this module exists for:
//!
//! ```text
//! AIO pump → motherboard AIO_PUMP header → Nuvoton/ITE Super-I/O → hwmon
//! ```
//!
//! Here the hwmon device is a Super-I/O controller, not an AIO. `is_aio` is
//! (correctly) false, yet the *channel* is unambiguously a pump. A role is
//! per-channel, so it can say that.
//!
//! # Roles never lower a floor
//!
//! Every role this module infers from the **driver's** label or the chip is
//! already inside the 30% pump/CPU floor set that
//! [`crate::profile::member_needs_hard_floor`] computes from labels and chip
//! names:
//!
//! - `Pump` by label requires a `"pump"` substring — already a
//!   `CPU_PUMP_LABEL_HINTS` hit.
//! - `Pump` by chip mapping requires `is_liquid_cooler_chip` — already the
//!   `member_is_pump_or_cpu` cooler branch.
//!
//! So that inference changes **no** floor anywhere, which is why the DEC-162
//! `role_classification.json` oracle passes unchanged. Pinned by
//! `inferred_pump_roles_are_a_subset_of_the_existing_floor_set`.
//!
//! The **board catalogue** ([`RoleSource::BoardCatalogue`], DEC-500) is the one
//! inference that adds floors, by the user's decision: a header whose driver
//! publishes no label takes the catalogue's name for it, and a `PUMP` or `CPU`
//! name earns the same protection and floor the same driver label would. It
//! reaches the engine as header facts (`profile_engine::HeaderFacts`), not
//! through the member, so the parity oracles are unperturbed by construction.
//! A user assignment (`RoleSource::UserAssigned`) can raise a floor too. Every
//! one of these is a union term — it can add a floor, never remove one.
//!
//! The **driver-documented layout** ([`documented_layout_role`], DEC-510) is the
//! second such inference: an `nct6687` device whose driver publishes no labels
//! (the in-kernel `nct6683` on an MSI board) has its CPU fan on pwm1 and its
//! pump on pwm2, as the kernel documents. It reports `RoleSource::ChipMapping`
//! and floors through the same header facts as the catalogue.
//!
//! # Ambiguity is not resolved by guessing
//!
//! `CPU_OPT` is the header an AIO pump most often lands on, and it is *also*
//! where a second CPU-radiator fan lands. There is no evidence in the label to
//! tell those apart, so it classifies [`HeaderRole::Unknown`] and waits for the
//! user. Guessing `Pump` would floor a radiator fan at 30%; guessing
//! `RadiatorFan` would let identify stop a pump. Neither is acceptable, and the
//! AIO-MB brief is explicit that weak evidence must not be resolved by
//! inference.

use serde::{Deserialize, Serialize};

/// What a PWM header drives.
///
/// Serialises snake_case (`"cpu_fan"`, `"radiator_fan"`). Clients **must**
/// tolerate a token they do not recognise rather than dropping the header —
/// the same rule 273-i established for `skipped_controls[].reason`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum HeaderRole {
    /// No evidence, or evidence too weak to act on (`CPU_OPT`, a synthesised
    /// `pwmN`). Never inferred into something stronger.
    #[default]
    Unknown,
    /// A CPU air-cooler fan. Carries the same 30% hard floor as a pump (it is
    /// in the existing pump/CPU bucket) but is **not** pump-safe for identify —
    /// stopping a CPU fan briefly is safe and is how you find it.
    CpuFan,
    /// A liquid-cooler pump. The only role that changes identify and verify
    /// behaviour: it must never be commanded to 0, or below the pump floor.
    Pump,
    /// A radiator fan on a liquid-cooler device. Inferred only for the
    /// non-pump channels of a known cooler chip; on a motherboard header there
    /// is no evidence that distinguishes it from a chassis fan, so it is
    /// user-assignable there and never guessed.
    RadiatorFan,
    /// An ordinary case fan.
    ChassisFan,
    /// Nothing is plugged into this header. User-assignable only — never
    /// inferred, because "0 rpm" cannot tell an empty header from a stopped fan
    /// or one behind a hub. Display and diagnostics only: it adds no floor and
    /// removes no protection (the pump union still holds a header its label or
    /// the active profile names a pump), and the engine still drives the header
    /// if a profile names it. Since 3.4.0, capability `control.header_role_no_fan`.
    NoFan,
}

impl HeaderRole {
    /// The wire token, and the value accepted by `POST /config/header-role`.
    pub fn as_str(self) -> &'static str {
        match self {
            HeaderRole::Unknown => "unknown",
            HeaderRole::CpuFan => "cpu_fan",
            HeaderRole::Pump => "pump",
            HeaderRole::RadiatorFan => "radiator_fan",
            HeaderRole::ChassisFan => "chassis_fan",
            HeaderRole::NoFan => "no_fan",
        }
    }

    /// Parse a wire token. `None` for anything unrecognised — the caller turns
    /// that into a `400 validation_error` rather than silently defaulting,
    /// because silently defaulting a misspelled `"pmup"` to `Unknown` would
    /// drop a pump's protection while reporting success.
    pub fn from_token(token: &str) -> Option<Self> {
        match token {
            "unknown" => Some(HeaderRole::Unknown),
            "cpu_fan" => Some(HeaderRole::CpuFan),
            "pump" => Some(HeaderRole::Pump),
            "radiator_fan" => Some(HeaderRole::RadiatorFan),
            "chassis_fan" => Some(HeaderRole::ChassisFan),
            "no_fan" => Some(HeaderRole::NoFan),
            _ => None,
        }
    }

    /// Whether this role must never be stopped or driven below the pump floor.
    ///
    /// [SAFETY] The single predicate behind pump-safe identify (DEC-311) and the
    /// role-aware verify duty (`AIO1-a`). Deliberately `Pump` only: a `CpuFan`
    /// is safe to stop, and a `RadiatorFan` is a fan.
    pub fn is_pump(self) -> bool {
        matches!(self, HeaderRole::Pump)
    }
}

/// How a [`HeaderRole`] was established.
///
/// Reported on the wire so a client can distinguish a confident classification
/// from a guess worth asking the user about. Nothing in the daemon branches on
/// it — the daemon acts on the resolved [`HeaderRole`] alone — so it is
/// deliberately NOT ordered: an ordering nothing compares would be a claim the
/// code does not back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RoleSource {
    /// No evidence — the role is `Unknown`.
    #[default]
    None,
    /// Inferred from the header's own `pwmN_label` / `fanN_label`.
    Label,
    /// Inferred from the chip plus the channel index: a known liquid cooler's
    /// channel 1 is its pump, or a driver-documented header layout
    /// ([`documented_layout_role`], DEC-510).
    ChipMapping,
    /// Inferred from the board catalogue's name for a header whose driver
    /// publishes no label (DEC-500): frankcrawford/it87's Gigabyte config for
    /// this board's SIV, not verified on this machine.
    BoardCatalogue,
    /// Set explicitly by the user via `POST /config/header-role`. Outranks
    /// every inference.
    UserAssigned,
}

impl RoleSource {
    pub fn as_str(self) -> &'static str {
        match self {
            RoleSource::None => "none",
            RoleSource::Label => "label",
            RoleSource::ChipMapping => "chip_mapping",
            RoleSource::BoardCatalogue => "board_catalogue",
            RoleSource::UserAssigned => "user_assigned",
        }
    }
}

/// Label substrings that mark a **pump**, checked before every other label rule.
///
/// Substring rather than token match, matching the existing
/// `profile::CPU_PUMP_LABEL_HINTS` convention — and in the safe direction: a
/// false positive floors a fan at 30% and refuses to stop it during identify,
/// while a false negative lets identify stop a pump. Covers `AIO_PUMP`, `PUMP`,
/// `W_PUMP`, `PUMP_FAN`, `PUMP_TACH` and vendor spellings like `SYS_FAN5_PUMP`.
const PUMP_LABEL_HINTS: &[&str] = &["pump"];

/// Labels that mark a CPU fan header. Matched on the normalised label so
/// `CPU_FAN`, `CPU_FAN1` and `CPUFAN` all hit — and, critically, `CPU_OPT`
/// does **not**. `CPU_OPT` is the ambiguous header the brief forbids guessing.
const CPU_FAN_LABEL_PREFIXES: &[&str] = &["cpu_fan", "cpufan"];

/// Labels that mark an ordinary case fan.
const CHASSIS_LABEL_HINTS: &[&str] = &["cha_fan", "chafan", "sys_fan", "sysfan", "chassis"];

/// The role a header name states, if it states one — the label rules shared by
/// the driver's label and the board catalogue's name.
fn role_from_label(label: &str) -> Option<HeaderRole> {
    let lower = label.to_lowercase();
    // Pump first: `SYS_FAN5_PUMP` contains a chassis hint too, and the pump
    // reading is the one that must win.
    if PUMP_LABEL_HINTS.iter().any(|h| lower.contains(h)) {
        return Some(HeaderRole::Pump);
    }
    let normalised = lower.replace(['-', ' ', '.'], "_");
    if CPU_FAN_LABEL_PREFIXES
        .iter()
        .any(|p| normalised.starts_with(p))
    {
        return Some(HeaderRole::CpuFan);
    }
    if CHASSIS_LABEL_HINTS.iter().any(|h| normalised.contains(h)) {
        return Some(HeaderRole::ChassisFan);
    }
    // A name we do not recognise — including `CPU_OPT`.
    None
}

/// Classify a PWM header from what discovery can see: chip name, channel index,
/// the driver's label and the board catalogue's name for the header. Pure — no
/// sysfs, no hardware, no user state.
///
/// User assignment is **not** applied here: it is not known at discovery time
/// and lives in `runtime.toml`. Callers overlay it with [`resolve_role`], which
/// is the function every consumer should actually use.
///
/// Precedence is **driver label, then board catalogue, then chip mapping** (a
/// cooler's channels, then a driver-documented layout, DEC-510), and
/// that ordering is load-bearing rather than arbitrary. A label is direct
/// per-channel evidence; a chip mapping is a positional assumption ("channel 1
/// of a cooler is the pump"). Where they disagree the label is both more
/// specific and safer: a cooler whose `pwm2` is labelled `PUMP` (a dual-pump
/// loop) classifies `Pump` under label-first and `RadiatorFan` under
/// mapping-first — and only one of those refuses to stop it.
///
/// `board_label` is the catalogue's name for the header (DEC-500,
/// [`crate::hwmon::board_catalogue`]). It stands in for a label the driver did
/// not publish and is read **only** then: a real driver label — even one these
/// rules do not recognise, like `CPU_OPT` — is the evidence, exactly as a
/// driver-labelled voltage rail is never renamed from the catalogue (DEC-464).
/// Discovery sets `board_label` only on a header whose label it synthesised, so
/// the two never meet in practice; the precedence says what happens if they do.
pub fn classify_header_role(
    chip_name: &str,
    pwm_index: u8,
    label: &str,
    board_label: Option<&str>,
) -> (HeaderRole, RoleSource) {
    // A synthesised `pwmN` restates the channel index and carries no evidence
    // (DEC-229's rule, applied to roles). Skipping it here is what lets the chip
    // mapping below run on a cooler that publishes no label files.
    let has_real_label = !label.is_empty() && label != format!("pwm{pwm_index}");

    if has_real_label {
        if let Some(role) = role_from_label(label) {
            return (role, RoleSource::Label);
        }
        // A real label we do not recognise — including `CPU_OPT`. Fall through
        // to the chip mapping; on a motherboard that yields `Unknown`.
    } else if let Some(name) = board_label.filter(|n| !n.trim().is_empty()) {
        if let Some(role) = role_from_label(name) {
            return (role, RoleSource::BoardCatalogue);
        }
        // `CPU_OPT` and every other unrecognised name: no evidence either way.
    }

    // Chip mapping: on a known liquid cooler, channel 1 is the pump and the
    // rest are radiator fans. Verified against the mainline drivers in
    // `aio.rs`'s header comment (`nzxt-kraken3` pwm1=pump/pwm2=fan).
    if crate::hwmon::aio::is_liquid_cooler_chip(chip_name) {
        return if pwm_index == 1 {
            (HeaderRole::Pump, RoleSource::ChipMapping)
        } else {
            (HeaderRole::RadiatorFan, RoleSource::ChipMapping)
        };
    }

    // DEC-510: a driver-documented layout, only where neither the driver nor
    // the catalogue named the header — a real label or a catalogue name, even
    // one these rules do not recognise, is evidence about this header and a
    // positional layout never overrides it.
    let catalogue_named = board_label.is_some_and(|n| !n.trim().is_empty());
    if !has_real_label && !catalogue_named {
        if let Some(role) = documented_layout_role(chip_name, pwm_index) {
            return (role, RoleSource::ChipMapping);
        }
    }

    (HeaderRole::Unknown, RoleSource::None)
}

/// What a driver's documentation says a channel drives, for a chip whose driver
/// publishes no labels (DEC-510). `None` for every channel it says nothing about.
///
/// [SAFETY] One entry: an `nct6687` hwmon device. The in-kernel `nct6683`
/// registers an NCT6687D under that name, publishes no fan or pwm labels, and
/// from Linux 7.5 makes the headers writable on MSI boards; for the NCT6687D-R
/// its documentation says "pwm1 and pwm2 control the CPU and pump fan headers"
/// (`Documentation/hwmon/nct6683.rst`, commit 119efcb9, read on mainline
/// 2027-01-01). For the plain NCT6687D (commit a9a8d1de) it says only that pwm1
/// to pwm8 follow fan1 to fan8, through the registers nct6687d uses. It binds
/// an NCT6687D only for MSI customer ids unless forced, and the out-of-tree
/// nct6687d, the other driver that names a device `nct6687`, labels the same
/// two channels "CPU Fan" and "Pump Fan" in both of its register maps, so an
/// unlabelled `nct6687` is MSI's layout whichever driver bound it. The system
/// channels (pwm11–16 in nct6683) stay `Unknown`: MSI boards have PUMP_SYS
/// headers too, and which one carries a pump is not documented. Both answers
/// only add a floor and protection; the user can still assign any role.
pub fn documented_layout_role(chip_name: &str, pwm_index: u8) -> Option<HeaderRole> {
    if crate::hwmon::chip_name::canonical_chip_name(chip_name) != "nct6687" {
        return None;
    }
    match pwm_index {
        1 => Some(HeaderRole::CpuFan),
        2 => Some(HeaderRole::Pump),
        _ => None,
    }
}

/// Whether a chip-mapped inference names a CPU fan or a pump, which the engine
/// floors through the header facts (`HeaderFacts::board_label_floors`), as it
/// does a catalogue name (DEC-510). A cooler's pump is already floored by its
/// chip, so this adds a floor only for the driver-documented layout's CPU fan.
pub fn chip_mapping_earns_hard_floor(inferred: (HeaderRole, RoleSource)) -> bool {
    inferred.1 == RoleSource::ChipMapping
        && matches!(inferred.0, HeaderRole::CpuFan | HeaderRole::Pump)
}

/// Whether a member of this `source` can carry a role assignment: an hwmon
/// header, or an OpenFan channel (`ROLE-f`). GPU fans never do — they are never
/// pumps (DEC-130).
pub fn source_takes_role(source: &str) -> bool {
    source == "hwmon" || source == "openfan"
}

/// The key a role assignment is stored and looked up under.
///
/// An hwmon id is canonicalised for the it87 v2.0 chip suffix (DEC-442); an
/// OpenFan id is re-minted from its channel, because the engine parses member
/// ids permissively (`openfan:ch3` drives channel 3) while the map matches
/// exact strings — an assignment saved under one spelling must protect the
/// channel a profile names under the other. Anything else is returned as is.
pub fn role_key(id: &str) -> std::borrow::Cow<'_, str> {
    match crate::serial::openfan_channel_of(id) {
        Ok(channel) => {
            let minted = crate::serial::openfan_member_id(channel);
            if minted == id {
                std::borrow::Cow::Borrowed(id)
            } else {
                std::borrow::Cow::Owned(minted)
            }
        }
        Err(_) => crate::hwmon::chip_name::canonical_hwmon_id(id),
    }
}

/// How protective an assigned role is, for choosing between two spellings of
/// one header (DEC-442) or two ids of one device (DEC-519): a pump (30% floor,
/// never stopped), then a CPU fan, then everything else. (`ROLE-b`: an *assigned* CPU-fan role earns no floor — the
/// floor follows the label, `ROLE-a` — so the rank orders protection intent, not
/// a floor each role is promised.)
pub(crate) fn protection_rank(role: HeaderRole) -> u8 {
    match role {
        HeaderRole::Pump => 2,
        HeaderRole::CpuFan => 1,
        HeaderRole::Unknown
        | HeaderRole::RadiatorFan
        | HeaderRole::ChassisFan
        | HeaderRole::NoFan => 0,
    }
}

/// Whether `role`, saved under an id that names nothing live, is one for `header`.
/// [SAFETY] A pump is for every header the id could mean, any other role for the one
/// it must mean.
pub(crate) fn reaches(saved: &str, role: HeaderRole, header: &str, live: &[String]) -> bool {
    use crate::hwmon::device_id::{may_name, resolve};
    if role.is_pump() {
        may_name(saved, header)
    } else {
        resolve(saved, live.iter().map(String::as_str), []) == Some(header)
    }
}

/// The assignments, with those saved under an id a device no longer has carried
/// to the headers they mean now (`HID-c`, DEC-519). Every entry stays in the map.
///
/// * A header with an assignment of its own keeps it: that is the user's word on
///   exactly that header.
/// * [SAFETY] A saved **pump** reaches every header it could mean: both of two
///   identical coolers, and a cooler on another port. It can only add a floor.
/// * Any other role reaches the one header it must mean, or none. Where two
///   arrive at one header the more protective wins.
/// * An `unknown` saved beside such an entry says "not this one"
///   ([`RuntimeConfig::assign_header_role`](crate::runtime_config::RuntimeConfig::assign_header_role)):
///   it stops the entry and is no assignment itself.
pub fn follow_devices(
    mut assigned: std::collections::HashMap<String, HeaderRole>,
    live: &[String],
) -> std::collections::HashMap<String, HeaderRole> {
    let stale: Vec<(String, HeaderRole)> = assigned
        .iter()
        .filter(|(id, _)| !live.contains(id))
        .map(|(id, role)| (id.clone(), *role))
        .collect();
    for header in live {
        let meant = stale
            .iter()
            .filter(|(id, role)| reaches(id, *role, header, live))
            .map(|(_, role)| *role)
            .max_by_key(|role| (protection_rank(*role), role.as_str()));
        match (assigned.get(header), meant) {
            (None, Some(role)) => {
                assigned.insert(header.clone(), role);
            }
            (Some(HeaderRole::Unknown), Some(_)) => {
                assigned.remove(header);
            }
            _ => {}
        }
    }
    assigned
}

/// The role actually in force for a header: the user's assignment if there is
/// one, otherwise the inferred role. `assigned` is the persisted `runtime.toml`
/// map, keyed by the header's stable id (which for hwmon is also its fan id).
///
/// **This is the DISPLAY role, and a full substitution — including a downgrade.**
/// Reporting the user's own choice back to them is the honest thing for the
/// `role` wire field to do.
///
/// It is deliberately **not** the safety question. "May this header be stopped
/// or under-driven?" is answered by `AppState::header_is_pump_protected`, which
/// unions this with the discovery-time inference so an assignment can add
/// protection but never remove it. Substituting here and unioning there is the
/// intended split; collapsing them either way reintroduces a defect.
pub fn resolve_role(
    assigned: Option<HeaderRole>,
    inferred: (HeaderRole, RoleSource),
) -> (HeaderRole, RoleSource) {
    match assigned {
        Some(role) => (role, RoleSource::UserAssigned),
        None => inferred,
    }
}

/// The pump-protection union, computed from parts the caller already holds.
///
/// An inferred pump, OR a resolved one, OR a header the active profile names as
/// a pump (`profile_names_pump`). It is a **union**, so neither a user
/// assignment nor a profile can remove protection: assigning `chassis_fan` to a
/// header the hardware labels `PUMP` changes the display role and changes
/// nothing about whether the daemon will stop it (DEC-312).
///
/// `profile_names_pump` is true when a member of the active profile bound to this
/// header satisfies [`crate::profile::member_label_names_pump`] (TS-h, DEC-384):
/// the evidence the engine's floor already acts on, so identify and the floor
/// agree about one header. It is an argument rather than a lookup because the
/// callers that hold the controller lock must collect it BEFORE taking that lock
/// — `active_profile` is never held together with the controller — and a
/// required `bool` makes every caller decide, where a default would let one
/// forget.
///
/// This is the single definition of the predicate.
/// [`crate::api::handlers::AppState::header_is_pump_protected`] is the lookup
/// wrapper around it, for callers holding only a header id. Callers already
/// inside a loop over descriptors must use **this** function rather than the
/// wrapper: the wrapper takes `active_profile`, which is never held together
/// with the controller lock. (It no longer takes the controller lock itself —
/// it reads `HwmonHandle`'s header snapshot since FFA-h.) Two copies of the
/// rule would be worse still — a floor that disagreed with itself between two
/// endpoints.
pub fn is_pump_protected(
    assigned: Option<HeaderRole>,
    inferred: (HeaderRole, RoleSource),
    profile_names_pump: bool,
) -> bool {
    profile_names_pump || inferred.0.is_pump() || resolve_role(assigned, inferred).0.is_pump()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `ROLE-f`: one key per header or channel, whatever spelling arrived.
    #[test]
    fn role_key_canonicalises_both_id_families() {
        assert_eq!(role_key("openfan:ch3"), "openfan:ch03");
        assert_eq!(role_key("openfan:ch03"), "openfan:ch03");
        assert!(matches!(
            role_key("openfan:ch03"),
            std::borrow::Cow::Borrowed(_)
        ));
        assert_eq!(
            role_key("hwmon:it8696_a008090a:it87.2624:pwm3:pwm3"),
            "hwmon:it8696:it87.2624:pwm3:pwm3"
        );
        // Not an OpenFan channel and not a suffixed hwmon id: untouched.
        assert_eq!(role_key("openfan:chX"), "openfan:chX");
        assert_eq!(role_key("h1"), "h1");
    }

    #[test]
    fn only_hwmon_and_openfan_members_take_a_role() {
        assert!(source_takes_role("hwmon"));
        assert!(source_takes_role("openfan"));
        for gpu in ["amd_gpu", "intel_gpu", "nvidia_gpu"] {
            assert!(!source_takes_role(gpu), "{gpu}");
        }
    }

    /// [SAFETY] `AUD3-c` / DEC-322: the cross-stack oracle for the classifier
    /// that decides whether a client may offer to STOP a header.
    ///
    /// The GUI hand-mirrors `classify_header_role`'s label branches in
    /// `services/pump_protection.py` — it has to, because a daemon older than
    /// 2.31.0 publishes no `stop_permitted` and the reconstruction is the only
    /// answer available. Until this fixture there was no gate holding the two
    /// copies together, unlike the two previous times this project faced exactly
    /// this problem (DEC-126's `parity_vectors.json`, DEC-162's
    /// `role_classification.json`). The direction of harm is the unsafe one: if
    /// this side learns a new pump-classifying label and the GUI's copy does not,
    /// the GUI concludes "not protected" and the wizard offers to stop a pump.
    ///
    /// The GUI half is `tests/test_header_role_parity.py`, against a
    /// byte-identical copy; `parity.yml` in both repos fails if they diverge.
    ///
    /// `is_aio` is asserted here too rather than merely consumed, so the field
    /// the GUI depends on cannot drift from `aio::is_liquid_cooler_chip`.
    #[test]
    fn header_role_classification_matches_the_cross_stack_oracle() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/header_role_classification.json"
        );
        let text = std::fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("read header role fixture: {e}"));
        let vectors: serde_json::Value =
            serde_json::from_str(&text).expect("parse header role fixture");
        let cases = vectors["cases"].as_array().expect("cases array");
        assert!(!cases.is_empty(), "an empty oracle asserts nothing");

        for case in cases {
            let name = case["name"].as_str().unwrap();
            let chip = case["chip_name"].as_str().unwrap();
            let idx = case["pwm_index"].as_u64().unwrap() as u8;
            let label = case["label"].as_str().unwrap();

            let board_label = case["board_label"].as_str();
            let inferred = classify_header_role(chip, idx, label, board_label);
            assert_eq!(
                inferred.0.as_str(),
                case["role"].as_str().unwrap(),
                "role[{name}]"
            );
            // No profile term: this oracle pins the LABEL classifier both repos
            // mirror, and the GUI never reconstructs the profile term (it reads
            // `stop_permitted`, which carries it).
            assert_eq!(
                is_pump_protected(None, inferred, false),
                case["pump_protected"].as_bool().unwrap(),
                "pump_protected[{name}] — this is the value that decides whether \
                 a client may offer to stop the header"
            );
            assert_eq!(
                crate::hwmon::aio::is_liquid_cooler_chip(chip),
                case["is_aio"].as_bool().unwrap(),
                "is_aio[{name}] — the GUI cannot see chip_name and consumes this \
                 field instead, so it must not drift from the chip list"
            );
        }
    }

    /// The `it8696` case measured on the AIO-MB validation target: five
    /// channels, no label files at all, so discovery synthesises `pwmN`.
    #[test]
    fn synthesised_labels_carry_no_evidence() {
        for idx in 1..=5u8 {
            let (role, source) = classify_header_role("it8696", idx, &format!("pwm{idx}"), None);
            assert_eq!(
                role,
                HeaderRole::Unknown,
                "synthesised pwm{idx} must not infer a role"
            );
            assert_eq!(source, RoleSource::None);
        }
    }

    #[test]
    fn empty_label_carries_no_evidence() {
        assert_eq!(
            classify_header_role("nct6798", 3, "", None),
            (HeaderRole::Unknown, RoleSource::None)
        );
    }

    #[test]
    fn explicit_pump_labels_classify_as_pump() {
        for label in [
            "AIO_PUMP",
            "PUMP",
            "W_PUMP",
            "PUMP_FAN",
            "PUMP_TACH",
            "SYS_FAN5_PUMP",
            "pump",
        ] {
            assert_eq!(
                classify_header_role("nct6798", 3, label, None),
                (HeaderRole::Pump, RoleSource::Label),
                "{label} must classify as a pump"
            );
        }
    }

    #[test]
    fn cpu_fan_is_a_cpu_fan_not_a_pump() {
        for label in ["CPU_FAN", "CPU_FAN1", "CPUFAN", "cpu-fan"] {
            assert_eq!(
                classify_header_role("nct6798", 1, label, None),
                (HeaderRole::CpuFan, RoleSource::Label),
                "{label} must classify as a CPU fan"
            );
        }
    }

    /// The brief's central ambiguity rule: `CPU_OPT` is where an AIO pump most
    /// often lands AND where a second radiator fan lands. Guessing either way
    /// is wrong.
    #[test]
    fn cpu_opt_stays_unknown() {
        assert_eq!(
            classify_header_role("nct6798", 2, "CPU_OPT", None),
            (HeaderRole::Unknown, RoleSource::None)
        );
        assert_eq!(
            classify_header_role("it8696", 5, "CPU_OPT", None),
            (HeaderRole::Unknown, RoleSource::None)
        );
    }

    #[test]
    fn chassis_labels_are_not_pumps() {
        for label in ["CHA_FAN1", "SYS_FAN2", "Chassis Fan", "sys_fan"] {
            let (role, _) = classify_header_role("nct6798", 4, label, None);
            assert_eq!(
                role,
                HeaderRole::ChassisFan,
                "{label} must be a chassis fan"
            );
            assert!(!role.is_pump());
        }
    }

    #[test]
    fn cooler_chip_maps_channel_one_to_the_pump() {
        for chip in ["z53", "x53", "kraken2023", "d5next"] {
            assert_eq!(
                classify_header_role(chip, 1, "pwm1", None),
                (HeaderRole::Pump, RoleSource::ChipMapping),
                "{chip} pwm1 must map to the pump"
            );
            assert_eq!(
                classify_header_role(chip, 2, "pwm2", None),
                (HeaderRole::RadiatorFan, RoleSource::ChipMapping),
                "{chip} pwm2 must map to a radiator fan"
            );
        }
    }

    /// Label beats chip mapping, and this is the case that proves why: a
    /// cooler's second channel labelled as a pump must not be demoted to a
    /// radiator fan, because a radiator fan is stoppable and a pump is not.
    #[test]
    fn a_pump_label_outranks_the_chip_channel_mapping() {
        assert_eq!(
            classify_header_role("z53", 2, "PUMP", None),
            (HeaderRole::Pump, RoleSource::Label)
        );
    }

    /// DEC-500: on a chip that publishes no label files, the board catalogue's
    /// name is the evidence — classified by the same rules as a driver label.
    #[test]
    fn a_catalogue_name_stands_in_for_a_missing_driver_label() {
        // Without the catalogue the synthesised label says nothing.
        assert_eq!(
            classify_header_role("it87952", 1, "pwm1", None),
            (HeaderRole::Unknown, RoleSource::None)
        );
        assert_eq!(
            classify_header_role("it87952", 1, "pwm1", Some("SYS_FAN5_PUMP")),
            (HeaderRole::Pump, RoleSource::BoardCatalogue)
        );
        assert_eq!(
            classify_header_role("it8696", 1, "pwm1", Some("CPU_FAN")),
            (HeaderRole::CpuFan, RoleSource::BoardCatalogue)
        );
        assert_eq!(
            classify_header_role("it8696", 2, "pwm2", Some("SYS_FAN1")),
            (HeaderRole::ChassisFan, RoleSource::BoardCatalogue)
        );
        // The ambiguity rule holds for a catalogue name too.
        assert_eq!(
            classify_header_role("it8696", 5, "pwm5", Some("CPU_OPT")),
            (HeaderRole::Unknown, RoleSource::None)
        );
        assert_eq!(
            classify_header_role("it8696", 5, "pwm5", Some("  ")),
            (HeaderRole::Unknown, RoleSource::None)
        );
    }

    /// A real driver label is the evidence whenever there is one, recognised or
    /// not; the catalogue is not consulted (DEC-464's "the driver wins").
    #[test]
    fn a_real_driver_label_outranks_the_catalogue() {
        assert_eq!(
            classify_header_role("it8696", 1, "CPU_FAN", Some("SYS_FAN5_PUMP")),
            (HeaderRole::CpuFan, RoleSource::Label)
        );
        assert_eq!(
            classify_header_role("it8696", 5, "CPU_OPT", Some("SYS_FAN5_PUMP")),
            (HeaderRole::Unknown, RoleSource::None)
        );
    }

    /// [SAFETY] A catalogue pump is a pump to the union, and no assignment can
    /// take that away — the same add-only rule a driver-labelled pump has.
    #[test]
    fn a_catalogue_pump_is_pump_protected_whatever_is_assigned() {
        let inferred = classify_header_role("it87952", 2, "pwm2", Some("SYS_FAN6_PUMP"));
        assert!(is_pump_protected(None, inferred, false));
        assert!(is_pump_protected(
            Some(HeaderRole::ChassisFan),
            inferred,
            false
        ));
        let not_a_pump = classify_header_role("it87952", 3, "pwm3", Some("SYS_FAN4"));
        assert!(!is_pump_protected(None, not_a_pump, false));
    }

    #[test]
    fn user_assignment_outranks_every_inference() {
        let inferred = classify_header_role("nct6798", 2, "CPU_OPT", None);
        assert_eq!(inferred, (HeaderRole::Unknown, RoleSource::None));
        assert_eq!(
            resolve_role(Some(HeaderRole::Pump), inferred),
            (HeaderRole::Pump, RoleSource::UserAssigned)
        );
        // …including a downgrade: the user may correct a mis-inferred role.
        let inferred_pump = classify_header_role("nct6798", 3, "PUMP", None);
        assert_eq!(
            resolve_role(Some(HeaderRole::ChassisFan), inferred_pump),
            (HeaderRole::ChassisFan, RoleSource::UserAssigned)
        );
    }

    /// [SAFETY] `no_fan` is a display role: assigning it to a header the
    /// hardware labels a pump, or one the active profile names a pump, leaves
    /// that header pump-protected (DEC-312's union).
    #[test]
    fn no_fan_never_removes_pump_protection() {
        let labelled_pump = classify_header_role("nct6798", 3, "AIO_PUMP", None);
        assert_eq!(
            resolve_role(Some(HeaderRole::NoFan), labelled_pump),
            (HeaderRole::NoFan, RoleSource::UserAssigned)
        );
        assert!(is_pump_protected(
            Some(HeaderRole::NoFan),
            labelled_pump,
            false
        ));
        let unlabelled = classify_header_role("nct6798", 4, "pwm4", None);
        assert!(is_pump_protected(Some(HeaderRole::NoFan), unlabelled, true));
        assert!(!is_pump_protected(
            Some(HeaderRole::NoFan),
            unlabelled,
            false
        ));
    }

    #[test]
    fn resolve_passes_the_inference_through_when_unassigned() {
        let inferred = classify_header_role("nct6798", 3, "AIO_PUMP", None);
        assert_eq!(resolve_role(None, inferred), inferred);
    }

    /// [SAFETY] The invariant that lets this whole feature ship without moving
    /// a single floor: everything the classifier can *infer* as a pump from a
    /// driver label or a cooler chip is already inside the existing 30% pump/CPU
    /// floor set, so that inference alone changes nothing. Only a user
    /// assignment, a board-catalogue name (DEC-500) or the driver-documented
    /// layout (DEC-510) can add one, the last two through the engine's header
    /// facts — the second half of this test pins that every such layout
    /// inference reaches them.
    ///
    /// If this fails, the role model has started making floor decisions on its
    /// own and `role_classification.json` is no longer a sufficient oracle.
    #[test]
    fn inferred_pump_roles_are_a_subset_of_the_existing_floor_set() {
        // Mirrors `profile::CPU_PUMP_LABEL_HINTS` + the cooler-chip branch.
        let already_floored = |chip: &str, label: &str| {
            let l = label.to_lowercase();
            ["cpu", "pump", "aio"].iter().any(|h| l.contains(h))
                || crate::hwmon::aio::is_liquid_cooler_chip(chip)
        };
        let cases = [
            ("nct6798", 3u8, "AIO_PUMP"),
            ("nct6798", 3, "PUMP"),
            ("nct6798", 3, "W_PUMP"),
            ("nct6798", 3, "PUMP_FAN"),
            ("nct6798", 5, "SYS_FAN5_PUMP"),
            ("it8696", 1, "CPU_FAN"),
            ("z53", 1, "pwm1"),
            ("d5next", 1, "pwm1"),
            ("z53", 2, "PUMP"),
        ];
        for (chip, idx, label) in cases {
            let (role, _) = classify_header_role(chip, idx, label, None);
            if matches!(role, HeaderRole::Pump | HeaderRole::CpuFan) {
                assert!(
                    already_floored(chip, label),
                    "inferred {role:?} for {chip}/{label} is NOT already floored — \
                     inference would change a floor, which it must never do"
                );
            }
        }
        // DEC-510: the layout's CPU fan and pump are not floored by label or
        // chip, so each must be one the header facts carry.
        for idx in [1u8, 2] {
            let label = format!("pwm{idx}");
            let inferred = classify_header_role("nct6687", idx, &label, None);
            assert!(matches!(inferred.0, HeaderRole::Pump | HeaderRole::CpuFan));
            assert!(!already_floored("nct6687", &label), "precondition");
            assert!(chip_mapping_earns_hard_floor(inferred), "pwm{idx}");
        }
    }

    /// [SAFETY] DEC-510: an `nct6687` whose driver publishes no labels (the
    /// in-kernel `nct6683` on an MSI board) has the kernel-documented layout —
    /// pwm1 the CPU fan, pwm2 the pump — and nothing else is guessed.
    #[test]
    fn an_unlabelled_nct6687_has_the_documented_cpu_and_pump_headers() {
        assert_eq!(
            classify_header_role("nct6687", 1, "pwm1", None),
            (HeaderRole::CpuFan, RoleSource::ChipMapping)
        );
        assert_eq!(
            classify_header_role("nct6687", 2, "pwm2", None),
            (HeaderRole::Pump, RoleSource::ChipMapping)
        );
        // An empty label is no label too.
        assert_eq!(
            classify_header_role("nct6687", 2, "", None),
            (HeaderRole::Pump, RoleSource::ChipMapping)
        );
        // The system channels (pwm11–16) and every other index: undocumented,
        // and MSI boards have PUMP_SYS headers, so no guess.
        for idx in [3u8, 8, 11, 12, 16] {
            assert_eq!(
                classify_header_role("nct6687", idx, &format!("pwm{idx}"), None),
                (HeaderRole::Unknown, RoleSource::None),
                "pwm{idx}"
            );
        }
        // Other chips of the family, and other vendors' chips, do not have it:
        // the ASRock NCT6686D's layout is board-specific.
        for chip in ["nct6686", "nct6683", "nct6798", "it8696"] {
            assert_eq!(
                classify_header_role(chip, 2, "pwm2", None),
                (HeaderRole::Unknown, RoleSource::None),
                "{chip}"
            );
            assert_eq!(documented_layout_role(chip, 2), None, "{chip}");
        }
    }

    /// DEC-510: the layout is positional, so it never overrides evidence about
    /// the header itself — a real label (nct6687d's, or one these rules do not
    /// know) or a catalogue name, recognised or not.
    #[test]
    fn a_label_or_a_catalogue_name_outranks_the_documented_layout() {
        assert_eq!(
            classify_header_role("nct6687", 2, "Pump Fan", None),
            (HeaderRole::Pump, RoleSource::Label)
        );
        assert_eq!(
            classify_header_role("nct6687", 1, "CPU Fan", None),
            (HeaderRole::CpuFan, RoleSource::Label)
        );
        // nct6687d's system-fan label is one these rules do not recognise; it
        // still keeps the layout's pump off this channel.
        assert_eq!(
            classify_header_role("nct6687", 2, "System Fan #1", None),
            (HeaderRole::Unknown, RoleSource::None)
        );
        assert_eq!(
            classify_header_role("nct6687", 2, "Fan 2", None),
            (HeaderRole::Unknown, RoleSource::None),
            "a real label nothing recognises is still the driver's word"
        );
        assert_eq!(
            classify_header_role("nct6687", 2, "pwm2", Some("CPU_OPT")),
            (HeaderRole::Unknown, RoleSource::None)
        );
        assert_eq!(
            classify_header_role("nct6687", 2, "pwm2", Some("  ")),
            (HeaderRole::Pump, RoleSource::ChipMapping),
            "a blank catalogue name says nothing"
        );
    }

    /// [SAFETY] The layout's pump is a pump to the union, whatever the user
    /// assigns (DEC-312); its CPU fan is floored but stoppable, as a labelled
    /// `CPU_FAN` is.
    #[test]
    fn the_documented_pump_is_protected_whatever_is_assigned() {
        let pump = classify_header_role("nct6687", 2, "pwm2", None);
        assert!(is_pump_protected(None, pump, false));
        assert!(is_pump_protected(Some(HeaderRole::ChassisFan), pump, false));
        assert!(is_pump_protected(Some(HeaderRole::NoFan), pump, false));
        let cpu = classify_header_role("nct6687", 1, "pwm1", None);
        assert!(!is_pump_protected(None, cpu, false));
        let system = classify_header_role("nct6687", 11, "pwm11", None);
        assert!(!is_pump_protected(None, system, false));
    }

    /// Which chip-mapped inferences the engine floors through the header facts.
    #[test]
    fn chip_mapped_cpu_fans_and_pumps_earn_the_hard_floor() {
        assert!(chip_mapping_earns_hard_floor(classify_header_role(
            "nct6687", 1, "pwm1", None
        )));
        assert!(chip_mapping_earns_hard_floor(classify_header_role(
            "nct6687", 2, "pwm2", None
        )));
        assert!(chip_mapping_earns_hard_floor(classify_header_role(
            "z53", 1, "pwm1", None
        )));
        for inferred in [
            classify_header_role("z53", 2, "pwm2", None),
            classify_header_role("nct6687", 11, "pwm11", None),
            (HeaderRole::CpuFan, RoleSource::Label),
            (HeaderRole::Pump, RoleSource::BoardCatalogue),
            (HeaderRole::Pump, RoleSource::UserAssigned),
        ] {
            assert!(!chip_mapping_earns_hard_floor(inferred), "{inferred:?}");
        }
    }

    #[test]
    fn only_pump_is_pump_safe() {
        assert!(HeaderRole::Pump.is_pump());
        for role in [
            HeaderRole::Unknown,
            HeaderRole::CpuFan,
            HeaderRole::RadiatorFan,
            HeaderRole::ChassisFan,
            HeaderRole::NoFan,
        ] {
            assert!(!role.is_pump(), "{role:?} must not be treated as a pump");
        }
    }

    #[test]
    fn wire_tokens_round_trip() {
        for role in [
            HeaderRole::Unknown,
            HeaderRole::CpuFan,
            HeaderRole::Pump,
            HeaderRole::RadiatorFan,
            HeaderRole::ChassisFan,
            HeaderRole::NoFan,
        ] {
            assert_eq!(HeaderRole::from_token(role.as_str()), Some(role));
        }
        // An unrecognised token is rejected, never defaulted — a silently
        // defaulted "pmup" would drop a pump's protection and report success.
        assert_eq!(HeaderRole::from_token("pmup"), None);
        assert_eq!(HeaderRole::from_token(""), None);
        assert_eq!(HeaderRole::from_token("PUMP"), None);
    }

    #[test]
    fn wire_tokens_match_serde() {
        // The hand-written `as_str` and the derived Serialize must not drift.
        for role in [
            HeaderRole::Unknown,
            HeaderRole::CpuFan,
            HeaderRole::Pump,
            HeaderRole::RadiatorFan,
            HeaderRole::ChassisFan,
            HeaderRole::NoFan,
        ] {
            let json = serde_json::to_string(&role).unwrap();
            assert_eq!(json, format!("\"{}\"", role.as_str()));
        }
        for source in [
            RoleSource::None,
            RoleSource::Label,
            RoleSource::ChipMapping,
            RoleSource::BoardCatalogue,
            RoleSource::UserAssigned,
        ] {
            let json = serde_json::to_string(&source).unwrap();
            assert_eq!(json, format!("\"{}\"", source.as_str()));
        }
    }
}
