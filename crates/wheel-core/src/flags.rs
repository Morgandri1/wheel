// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Runtime feature flags: the registry, and how a process decides each one.
//! The plan of record is `docs/plans/releases-and-flags.md`.
//!
//! Flags exist so a risky change can be turned off without a rebuild. They are
//! never used for security controls or fixes (plan §4).
//!
//! Code asks [`FlagSet::enabled`] with a typed [`Flag`]. Names are compared
//! only when text comes in: [`parse_env`], [`decode_resolved`] and the stored
//! settings given to [`resolve`]. Each of those takes the registry as a slice,
//! and the flag type is generic, so they are tested against fixture flags while
//! the production registry is empty.

use std::{collections::BTreeMap, fmt, hash::Hash};

use schemars::{r#gen::SchemaGenerator, schema::Schema, JsonSchema};
use serde::{Deserialize, Serialize};

/// A closed set of flag names. [`Flag`] is the production one; declare others
/// with the same macro so a variant and its name cannot drift apart.
pub trait FlagKey: Copy + Eq + fmt::Debug + 'static {
    /// Every variant.
    const ALL: &'static [Self];
    /// The name used in `WHEEL_FLAGS`, stored settings and JSON.
    fn name(self) -> &'static str;
}

macro_rules! flag_enum {
    ($(#[$meta:meta])* $vis:vis enum $enum:ident {
        $($(#[$variant_meta:meta])* $variant:ident => $name:literal),* $(,)?
    }) => {
        $(#[$meta])*
        #[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Serialize, Deserialize)]
        $vis enum $enum {
            $($(#[$variant_meta])* #[serde(rename = $name)] $variant),*
        }

        impl FlagKey for $enum {
            const ALL: &'static [Self] = &[$(Self::$variant),*];

            fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => $name),*
                }
            }
        }

        impl JsonSchema for $enum {
            fn schema_name() -> String {
                stringify!($enum).to_string()
            }

            fn json_schema(_: &mut SchemaGenerator) -> Schema {
                name_schema(Self::ALL)
            }
        }
    };
}

/// The schema of a flag type: its names.
///
/// Written out because the derived one for an empty enum is `"enum": []`, from
/// which Web's generator writes TypeScript that does not parse. With no flags
/// the type matches nothing, and `tsType` tells the generator to say `never`.
fn name_schema<F: FlagKey>(all: &[F]) -> Schema {
    let schema = if all.is_empty() {
        serde_json::json!({ "not": {}, "tsType": "never" })
    } else {
        let names: Vec<&str> = all.iter().map(|f| f.name()).collect();
        serde_json::json!({ "type": "string", "enum": names })
    };
    serde_json::from_value(schema).expect("a literal schema")
}

flag_enum! {
    /// The flags this build carries.
    pub enum Flag {
        /// Harness auth goes through an engine proxy that holds the credential
        /// (task 31 M2).
        ProviderProxy => "provider_proxy",
    }
}

/// Every live flag.
pub const REGISTRY: &[FlagDef] = &[FlagDef {
    flag: Flag::ProviderProxy,
    introduced_in: Version::new(0, 1, 0),
    stage: Stage::Off,
    default_on_in: None,
    owner: "sdk-runtime",
    scope: Scope::Host,
    apply: Apply::Restart,
    gates_features: &[],
    summary: "Agents reach their AI provider through the engine, which holds the credential",
}];

/// Names of removed flags, kept for at least one major version so that an old
/// `WHEEL_FLAGS` still starts.
pub const RETIRED: &[&str] = &[];

/// Names no flag may take. The API has `POST .../flags/apply` routes, which a
/// flag called `apply` would collide with: writing it answers 405.
pub const RESERVED: &[&str] = &["apply"];

/// A release version, without pre-release or build metadata.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl Version {
    pub const fn new(major: u64, minor: u64, patch: u64) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }

    /// The deployment version: every crate shares the workspace's.
    pub fn current() -> Self {
        let part = |s: &str| s.parse().expect("cargo versions are numeric");
        Self::new(
            part(env!("CARGO_PKG_VERSION_MAJOR")),
            part(env!("CARGO_PKG_VERSION_MINOR")),
            part(env!("CARGO_PKG_VERSION_PATCH")),
        )
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    /// Disabled by default and not offered in the UI.
    Off,
    /// Disabled by default, offered to try.
    Beta,
    /// Enabled by default; disabling it is the kill switch.
    On,
}

impl Stage {
    pub fn default_enabled(self) -> bool {
        self == Stage::On
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    /// Set for the whole deployment only.
    Host,
    /// A project owner may also set it, within narrow limits.
    Project,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Apply {
    /// Takes effect when the process that reads it restarts.
    Restart,
    /// Re-read while running. Only for flags gated wholly in the API or web.
    Live,
}

/// One flag's registry entry.
#[derive(Copy, Clone, Debug)]
pub struct FlagDef<F: 'static = Flag> {
    pub flag: F,
    /// The first release carrying it.
    pub introduced_in: Version,
    pub stage: Stage,
    /// Set when `stage` becomes `On`; it starts the removal clock.
    pub default_on_in: Option<Version>,
    /// The board agent that owns it.
    pub owner: &'static str,
    pub scope: Scope,
    pub apply: Apply,
    /// `EngineInfo.features` ids that are omitted while it is off.
    pub gates_features: &'static [&'static str],
    pub summary: &'static str,
}

/// A flag as reported to clients.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "FlagState")]
pub struct FlagState<F = Flag> {
    pub name: F,
    pub stage: Stage,
    pub enabled: bool,
    pub introduced_in: String,
    pub scope: Scope,
    pub apply: Apply,
    pub summary: String,
}

/// The decided value of every flag in a registry.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FlagSet<F = Flag> {
    values: Vec<(F, bool)>,
}

impl<F: FlagKey> FlagSet<F> {
    /// Each flag at the default its stage gives it.
    pub fn defaults(registry: &[FlagDef<F>]) -> Self {
        Self {
            values: registry
                .iter()
                .map(|d| (d.flag, d.stage.default_enabled()))
                .collect(),
        }
    }

    /// Whether `flag` is on. A flag the set was not built with is off.
    pub fn enabled(&self, flag: F) -> bool {
        self.values.iter().any(|(f, on)| *f == flag && *on)
    }

    fn set(&mut self, flag: F, on: bool) {
        match self.values.iter_mut().find(|(f, _)| *f == flag) {
            Some(slot) => slot.1 = on,
            None => self.values.push((flag, on)),
        }
    }

    /// The canonical `WHEEL_FLAGS_RESOLVED` value: every flag once, `+name` or
    /// `-name`, ordered by name and joined by commas.
    pub fn encode(&self) -> String {
        let mut items: Vec<(&str, bool)> =
            self.values.iter().map(|(f, on)| (f.name(), *on)).collect();
        items.sort_unstable();
        items
            .into_iter()
            .map(|(name, on)| format!("{}{name}", if on { '+' } else { '-' }))
            .collect::<Vec<_>>()
            .join(",")
    }

    /// What clients are told, in registry order.
    pub fn states(&self, registry: &[FlagDef<F>]) -> Vec<FlagState<F>> {
        registry
            .iter()
            .map(|d| FlagState {
                name: d.flag,
                stage: d.stage,
                enabled: self.enabled(d.flag),
                introduced_in: d.introduced_in.to_string(),
                scope: d.scope,
                apply: d.apply,
                summary: d.summary.to_string(),
            })
            .collect()
    }
}

/// Why a `WHEEL_FLAGS` or `WHEEL_FLAGS_RESOLVED` value was refused. Each
/// message is one line, fit for a startup failure.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FlagError {
    #[error("malformed flag entry {0:?}: expected +name or -name")]
    Malformed(String),
    #[error("flag {0:?} is named more than once")]
    Duplicate(String),
    #[error("unknown flag {0:?}")]
    Unknown(String),
    #[error("resolved flags omit {0:?}; host and engine versions differ")]
    Missing(&'static str),
    #[error("resolved flags are not in canonical order")]
    NotCanonical,
}

fn valid_name(name: &str) -> bool {
    (3..=48).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// Split one `+name` / `-name` entry.
fn entry(item: &str) -> Result<(&str, bool), FlagError> {
    let parsed = match item.split_at_checked(1) {
        Some(("+", name)) => Some((name, true)),
        Some(("-", name)) => Some((name, false)),
        _ => None,
    };
    parsed
        .filter(|(name, _)| valid_name(name))
        .ok_or_else(|| FlagError::Malformed(item.to_string()))
}

fn lookup<'a, F: FlagKey>(registry: &'a [FlagDef<F>], name: &str) -> Option<&'a FlagDef<F>> {
    registry.iter().find(|d| d.flag.name() == name)
}

/// The operator's `WHEEL_FLAGS`: the locked layer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EnvFlags<F = Flag> {
    pub overrides: Vec<(F, bool)>,
    /// To be logged at startup.
    pub warnings: Vec<String>,
}

impl<F> Default for EnvFlags<F> {
    fn default() -> Self {
        Self {
            overrides: Vec::new(),
            warnings: Vec::new(),
        }
    }
}

/// Parse `WHEEL_FLAGS`. It fails closed: a malformed, repeated or unknown name
/// refuses the whole value, so a mistyped kill switch cannot pass unnoticed.
/// A retired name is accepted, warned about and has no effect. An empty value
/// sets nothing.
pub fn parse_env<F: FlagKey>(
    registry: &[FlagDef<F>],
    retired: &[&str],
    value: &str,
) -> Result<EnvFlags<F>, FlagError> {
    let mut env = EnvFlags::default();
    if value.trim().is_empty() {
        return Ok(env);
    }
    let mut seen: Vec<&str> = Vec::new();
    for item in value.split(',') {
        let (name, on) = entry(item.trim())?;
        if seen.contains(&name) {
            return Err(FlagError::Duplicate(name.to_string()));
        }
        seen.push(name);
        if let Some(def) = lookup(registry, name) {
            env.overrides.push((def.flag, on));
        } else if retired.contains(&name) {
            env.warnings.push(format!(
                "WHEEL_FLAGS names {name:?}, which has been removed; it has no effect"
            ));
        } else {
            return Err(FlagError::Unknown(name.to_string()));
        }
    }
    Ok(env)
}

/// Strictly decode `WHEEL_FLAGS_RESOLVED`: accepts exactly what
/// [`FlagSet::encode`] writes for this registry and nothing else.
pub fn decode_resolved<F: FlagKey>(
    registry: &[FlagDef<F>],
    value: &str,
) -> Result<FlagSet<F>, FlagError> {
    let mut values: Vec<(F, bool)> = Vec::new();
    if !value.is_empty() {
        for item in value.split(',') {
            let (name, on) = entry(item)?;
            let def = lookup(registry, name).ok_or_else(|| FlagError::Unknown(name.to_string()))?;
            if values.iter().any(|(f, _)| *f == def.flag) {
                return Err(FlagError::Duplicate(name.to_string()));
            }
            values.push((def.flag, on));
        }
    }
    if let Some(def) = registry
        .iter()
        .find(|d| values.iter().all(|(f, _)| *f != d.flag))
    {
        return Err(FlagError::Missing(def.flag.name()));
    }
    let set = FlagSet { values };
    if set.encode() != value {
        return Err(FlagError::NotCanonical);
    }
    Ok(set)
}

/// The outcome of [`resolve`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Resolution<F = Flag> {
    pub flags: FlagSet<F>,
    /// Flags fixed by `WHEEL_FLAGS`, which no stored setting can change.
    pub locked: Vec<F>,
    /// To be logged. A project setting's warning does not name the project;
    /// the caller knows which one it passed.
    pub warnings: Vec<String>,
}

/// Decide every flag. Later layers win: the registry default, the host-wide
/// setting, the project's setting, then `env`.
///
/// Stored settings are re-checked against this registry, whatever was true when
/// they were saved. Unknown names are ignored. A project setting counts only on
/// a [`Scope::Project`] flag, and only to opt in to a beta flag or out of an on
/// one. A flag the host setting explicitly turns off cannot be opted in to.
pub fn resolve<F: FlagKey>(
    registry: &[FlagDef<F>],
    host_ui: &BTreeMap<String, bool>,
    project_ui: &BTreeMap<String, bool>,
    env: &EnvFlags<F>,
) -> Resolution<F> {
    let mut flags = FlagSet::defaults(registry);
    let mut warnings = env.warnings.clone();

    for (name, &on) in host_ui {
        match lookup(registry, name) {
            Some(def) => flags.set(def.flag, on),
            None => warnings.push(format!(
                "ignored the stored host setting for unknown flag {name:?}"
            )),
        }
    }

    for (name, &on) in project_ui {
        let Some(def) = lookup(registry, name) else {
            warnings.push(format!(
                "ignored the stored project setting for unknown flag {name:?}"
            ));
            continue;
        };
        let allowed = def.scope == Scope::Project
            && matches!((def.stage, on), (Stage::Beta, true) | (Stage::On, false));
        if !allowed {
            warnings.push(format!(
                "ignored the stored project setting {on} for flag {name:?}: \
                 a project may only opt in to a beta flag or out of an on flag, \
                 and only for a project-scoped one"
            ));
        } else if on && host_ui.get(name) == Some(&false) {
            warnings.push(format!(
                "ignored the stored project opt-in to flag {name:?}: \
                 the host setting turns it off"
            ));
        } else {
            flags.set(def.flag, on);
        }
    }

    for &(flag, on) in &env.overrides {
        flags.set(flag, on);
    }

    Resolution {
        flags,
        locked: env.overrides.iter().map(|(f, _)| *f).collect(),
        warnings,
    }
}

/// Building flag sets in tests, without an environment or stored settings.
#[cfg(any(test, feature = "testing"))]
pub mod testing {
    use super::*;

    /// The production defaults with `overrides` applied.
    pub fn with_flags(overrides: &[(Flag, bool)]) -> FlagSet {
        with_flags_in(REGISTRY, overrides)
    }

    /// [`with_flags`] over another registry.
    pub fn with_flags_in<F: FlagKey>(
        registry: &[FlagDef<F>],
        overrides: &[(F, bool)],
    ) -> FlagSet<F> {
        let mut set = FlagSet::defaults(registry);
        for &(flag, on) in overrides {
            set.set(flag, on);
        }
        set
    }

    /// Run `test` with `flag` off, then on.
    pub fn for_each_state(flag: Flag, test: impl FnMut(&FlagSet)) {
        for_each_state_in(REGISTRY, flag, test)
    }

    /// [`for_each_state`] over another registry.
    pub fn for_each_state_in<F: FlagKey>(
        registry: &[FlagDef<F>],
        flag: F,
        mut test: impl FnMut(&FlagSet<F>),
    ) {
        for on in [false, true] {
            test(&with_flags_in(registry, &[(flag, on)]));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;

    flag_enum! {
        enum Fixture {
            Dark => "dark_flag",
            Trial => "trial_flag",
            Shipped => "shipped_flag",
            HostOnly => "host_only",
        }
    }

    // Well formed and unused, so only the reservation can refuse it.
    flag_enum! {
        enum Colliding {
            Apply => "apply",
        }
    }

    const V: Version = Version::new(0, 1, 0);

    const fn def(flag: Fixture, stage: Stage, scope: Scope) -> FlagDef<Fixture> {
        FlagDef {
            flag,
            introduced_in: V,
            stage,
            default_on_in: match stage {
                Stage::On => Some(V),
                _ => None,
            },
            owner: "sdk-runtime",
            scope,
            apply: Apply::Restart,
            gates_features: &[],
            summary: "a fixture",
        }
    }

    const FIXTURES: &[FlagDef<Fixture>] = &[
        def(Fixture::Dark, Stage::Off, Scope::Project),
        def(Fixture::Trial, Stage::Beta, Scope::Project),
        def(Fixture::Shipped, Stage::On, Scope::Project),
        def(Fixture::HostOnly, Stage::Beta, Scope::Host),
    ];

    const GONE: &[&str] = &["removed_flag"];

    /// Everything a registry must satisfy, so it can be run against broken
    /// fixtures too.
    fn registry_errors<F: FlagKey>(
        registry: &[FlagDef<F>],
        retired: &[&str],
        current: Version,
    ) -> Vec<String> {
        let mut errors = Vec::new();
        for flag in F::ALL {
            let defs = registry.iter().filter(|d| d.flag == *flag).count();
            if defs != 1 {
                errors.push(format!("{} has {defs} registry entries", flag.name()));
            }
        }
        for (i, d) in registry.iter().enumerate() {
            let name = d.flag.name();
            if !valid_name(name) {
                errors.push(format!("{name}: not a valid flag name"));
            }
            if registry[..i].iter().any(|o| o.flag.name() == name) || retired.contains(&name) {
                errors.push(format!("{name}: name already used"));
            }
            if RESERVED.contains(&name) {
                errors.push(format!("{name}: name is reserved"));
            }
            // A flagged change ships before the release that introduces it.
            let next = Version::new(current.major, current.minor + 1, 0);
            if d.introduced_in > next {
                errors.push(format!("{name}: introduced_in is after {next}"));
            }
            if (d.stage == Stage::On) != d.default_on_in.is_some() {
                errors.push(format!("{name}: default_on_in is set exactly when on"));
            }
            if let Some(on) = d.default_on_in {
                let overdue = on.major < current.major
                    || (on.major == current.major && current.minor >= on.minor + 2);
                if overdue {
                    errors.push(format!("remove flag {name}: default on since {on}"));
                }
            }
            let engine_side = !["api", "web"].contains(&d.owner) || !d.gates_features.is_empty();
            if d.apply == Apply::Live && engine_side {
                errors.push(format!("{name}: only API or web flags may be live"));
            }
        }
        errors
    }

    fn broken(change: impl FnOnce(&mut FlagDef<Fixture>), current: Version) -> Vec<String> {
        let mut registry = FIXTURES.to_vec();
        change(&mut registry[2]);
        registry_errors(&registry, GONE, current)
    }

    fn assert_bites(errors: &[String], needle: &str) {
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains(needle), "{errors:?}");
    }

    fn map(entries: &[(&str, bool)]) -> BTreeMap<String, bool> {
        entries.iter().map(|(n, on)| (n.to_string(), *on)).collect()
    }

    fn env(value: &str) -> EnvFlags<Fixture> {
        parse_env(FIXTURES, GONE, value).unwrap()
    }

    #[test]
    fn the_production_registry_is_sound() {
        let errors = registry_errors(REGISTRY, RETIRED, Version::current());
        assert!(errors.is_empty(), "{errors:?}");
        for name in RETIRED {
            assert!(valid_name(name), "{name}");
        }
    }

    #[test]
    fn a_sound_fixture_registry_passes() {
        assert_eq!(registry_errors(FIXTURES, GONE, V), Vec::<String>::new());
    }

    #[test]
    fn every_registry_rule_bites() {
        assert_bites(&broken(|d| d.default_on_in = None, V), "default_on_in");
        assert_bites(
            &broken(
                |d| {
                    d.stage = Stage::Beta;
                },
                V,
            ),
            "default_on_in",
        );
        assert_bites(
            &broken(|d| d.apply = Apply::Live, V),
            "only API or web flags",
        );
        assert_bites(
            &broken(
                |d| {
                    d.apply = Apply::Live;
                    d.owner = "api";
                    d.gates_features = &["some_feature"];
                },
                V,
            ),
            "only API or web flags",
        );
        assert!(broken(
            |d| {
                d.apply = Apply::Live;
                d.owner = "web";
            },
            V
        )
        .is_empty());

        let errors = registry_errors(&FIXTURES[1..], GONE, V);
        assert_bites(&errors, "dark_flag has 0 registry entries");
        assert!(registry_errors(FIXTURES, &["dark_flag"], V)[0].contains("already used"));
        let mut twice = FIXTURES.to_vec();
        twice.push(FIXTURES[0]);
        let errors = registry_errors(&twice, GONE, V);
        assert!(
            errors.iter().any(|e| e.contains("already used")),
            "{errors:?}"
        );
    }

    #[test]
    fn a_reserved_name_is_refused() {
        let registry = [FlagDef {
            flag: Colliding::Apply,
            introduced_in: V,
            stage: Stage::Beta,
            default_on_in: None,
            owner: "api",
            scope: Scope::Host,
            apply: Apply::Restart,
            gates_features: &[],
            summary: "a fixture",
        }];
        let errors = registry_errors(&registry, GONE, V);
        assert_bites(&errors, "apply: name is reserved");
    }

    #[test]
    fn a_flag_may_be_introduced_no_later_than_the_next_minor() {
        for ok in [Version::new(0, 1, 9), Version::new(0, 2, 0)] {
            let errors = broken(|d| d.introduced_in = ok, V);
            assert_eq!(errors, Vec::<String>::new(), "{ok}");
        }
        for late in [
            Version::new(0, 2, 1),
            Version::new(0, 3, 0),
            Version::new(9, 0, 0),
        ] {
            assert_bites(&broken(|d| d.introduced_in = late, V), "introduced_in");
        }
    }

    #[test]
    fn a_flag_two_minors_past_default_on_must_be_removed() {
        for ok in [V, Version::new(0, 1, 9), Version::new(0, 2, 7)] {
            assert_eq!(broken(|_| {}, ok), Vec::<String>::new(), "{ok}");
        }
        for late in [Version::new(0, 3, 0), Version::new(1, 0, 0)] {
            assert_bites(&broken(|_| {}, late), "remove flag shipped_flag");
        }
    }

    #[test]
    fn a_name_must_be_short_lowercase_and_start_with_a_letter() {
        let long = "a".repeat(48);
        for ok in ["abc", "a_1", long.as_str()] {
            assert!(valid_name(ok), "{ok}");
        }
        let too_long = "a".repeat(49);
        for bad in [
            "", "ab", "1ab", "_ab", "Abc", "a-b", "a b", "abé", &too_long,
        ] {
            assert!(!valid_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn a_variant_serialises_as_its_name() {
        for flag in Fixture::ALL {
            let json = serde_json::to_value(flag).unwrap();
            assert_eq!(json, flag.name());
            assert_eq!(serde_json::from_value::<Fixture>(json).unwrap(), *flag);
        }
    }

    flag_enum! {
        enum Nothing {}
    }

    #[test]
    fn the_schema_lists_the_names_and_is_never_when_there_are_none() {
        let schema = |s: Schema| serde_json::to_value(s).unwrap();
        assert_eq!(
            schema(name_schema(Fixture::ALL)),
            serde_json::json!({
                "type": "string",
                "enum": ["dark_flag", "trial_flag", "shipped_flag", "host_only"],
            })
        );
        assert_eq!(
            schema(name_schema(Nothing::ALL)),
            serde_json::json!({ "not": {}, "tsType": "never" })
        );
        assert_eq!(Fixture::schema_name(), "Fixture");
    }

    #[test]
    fn env_sets_live_names_and_warns_about_retired_ones() {
        let got = env(" +dark_flag, -shipped_flag ,+removed_flag");
        assert_eq!(
            got.overrides,
            vec![(Fixture::Dark, true), (Fixture::Shipped, false)]
        );
        assert_eq!(got.warnings.len(), 1);
        assert!(got.warnings[0].contains("removed_flag"));
        for empty in ["", "  "] {
            assert_eq!(env(empty), EnvFlags::default());
        }
    }

    #[test]
    fn env_fails_closed_with_a_one_line_reason() {
        let err = |v: &str| parse_env(FIXTURES, GONE, v).unwrap_err();
        for bad in [
            "dark_flag",
            "+",
            "*dark_flag",
            "+Dark_Flag",
            "+dark_flag,",
            "+ dark_flag",
            "+dark_flag -trial_flag",
            "é",
            "+dark_flag\n-trial_flag",
        ] {
            let e = err(bad);
            assert!(matches!(e, FlagError::Malformed(_)), "{bad:?}: {e:?}");
            assert!(!e.to_string().contains('\n'), "{e}");
        }
        assert_eq!(err("+dark_flg"), FlagError::Unknown("dark_flg".into()));
        for twice in ["+dark_flag,-dark_flag", "+removed_flag,+removed_flag"] {
            assert!(matches!(err(twice), FlagError::Duplicate(_)), "{twice}");
        }
    }

    #[test]
    fn a_resolved_set_round_trips_in_canonical_form() {
        let set = with_flags_in(FIXTURES, &[(Fixture::Dark, true)]);
        let encoded = set.encode();
        assert_eq!(encoded, "+dark_flag,-host_only,+shipped_flag,-trial_flag");
        let decoded = decode_resolved(FIXTURES, &encoded).unwrap();
        for flag in Fixture::ALL {
            assert_eq!(decoded.enabled(*flag), set.enabled(*flag));
        }
        assert_eq!(decoded.encode(), encoded);
    }

    #[test]
    fn the_resolved_decoder_refuses_everything_else() {
        let good = "+dark_flag,-host_only,+shipped_flag,-trial_flag";
        let err = |v: &str| decode_resolved(FIXTURES, v).unwrap_err();
        assert_eq!(
            err("+dark_flag,-host_only,+shipped_flag"),
            FlagError::Missing("trial_flag")
        );
        assert!(matches!(err(""), FlagError::Missing(_)));
        assert!(matches!(
            err(&format!("{good},+extra_flag")),
            FlagError::Unknown(_)
        ));
        assert!(matches!(
            err(&format!("{good},+removed_flag")),
            FlagError::Unknown(_)
        ));
        assert!(matches!(
            err(&format!("{good},+dark_flag")),
            FlagError::Duplicate(_)
        ));
        assert_eq!(
            err("-host_only,+dark_flag,+shipped_flag,-trial_flag"),
            FlagError::NotCanonical
        );
        for spaced in [
            format!(" {good}"),
            format!("{good} "),
            format!("{good},"),
            good.replace(',', ", "),
            good.replace('+', ""),
        ] {
            assert!(
                matches!(err(&spaced), FlagError::Malformed(_)),
                "{spaced:?}"
            );
        }
    }

    #[test]
    fn an_empty_registry_resolves_to_an_empty_value() {
        let none: &[FlagDef] = &[];
        let env = parse_env(none, RETIRED, "").unwrap();
        let got = resolve(none, &map(&[("gone_flag", true)]), &map(&[]), &env);
        assert_eq!(got.flags.encode(), "");
        assert_eq!(got.warnings.len(), 1);
        assert_eq!(decode_resolved(none, "").unwrap(), got.flags);
        assert!(decode_resolved(none, "+gone_flag").is_err());
        assert!(got.flags.states(none).is_empty());
    }

    #[test]
    fn later_layers_win_and_env_is_locked() {
        let none = map(&[]);
        let get = |host: &[(&str, bool)], project: &[(&str, bool)], value: &str| {
            resolve(FIXTURES, &map(host), &map(project), &env(value))
        };

        let defaults = resolve(FIXTURES, &none, &none, &EnvFlags::default());
        assert_eq!(defaults.flags, FlagSet::defaults(FIXTURES));
        assert!(defaults.warnings.is_empty() && defaults.locked.is_empty());

        // The host setting overrides the default at any stage and scope.
        let host = get(&[("dark_flag", true), ("host_only", true)], &[], "");
        assert!(host.flags.enabled(Fixture::Dark));
        assert!(host.flags.enabled(Fixture::HostOnly));

        // The project setting overrides the host setting.
        let project = get(&[("trial_flag", true)], &[("trial_flag", true)], "");
        assert!(project.flags.enabled(Fixture::Trial));
        let project = get(&[], &[("trial_flag", true)], "");
        assert!(project.flags.enabled(Fixture::Trial));
        let project = get(&[("shipped_flag", true)], &[("shipped_flag", false)], "");
        assert!(!project.flags.enabled(Fixture::Shipped));

        // Env overrides both, in both directions.
        let locked = get(
            &[("trial_flag", true), ("shipped_flag", false)],
            &[("trial_flag", true), ("shipped_flag", false)],
            "-trial_flag,+shipped_flag",
        );
        assert!(!locked.flags.enabled(Fixture::Trial));
        assert!(locked.flags.enabled(Fixture::Shipped));
        assert_eq!(locked.locked, vec![Fixture::Trial, Fixture::Shipped]);
    }

    /// A stored project setting is judged under this binary's registry, not the
    /// one it was saved against.
    #[test]
    fn a_project_setting_outside_the_narrow_form_has_no_effect() {
        let none = map(&[]);
        for (name, on, why) in [
            ("dark_flag", true, "opted in to a flag that is off again"),
            ("dark_flag", false, "a flag at stage off"),
            ("host_only", true, "the flag became host scoped"),
            ("trial_flag", false, "opting out of a beta flag"),
            ("shipped_flag", true, "opting in to an on flag"),
            ("removed_flag", true, "a retired name"),
            ("newer_flag", true, "a name from a later binary"),
        ] {
            // Against a host setting of the opposite value, so that applying
            // the project setting would show.
            let host = map(&[(name, !on)]);
            let without = resolve(FIXTURES, &host, &none, &EnvFlags::default());
            let with = resolve(FIXTURES, &host, &map(&[(name, on)]), &EnvFlags::default());
            assert_eq!(with.flags, without.flags, "{why}");
            assert_eq!(with.warnings.len(), without.warnings.len() + 1, "{why}");
            let warning = with.warnings.last().unwrap();
            assert!(warning.contains(name), "{why}: {warning}");
            // Refused for what it is, not because the host setting happens to
            // turn the flag off.
            assert!(!warning.contains("host setting turns it off"), "{why}");
        }
    }

    #[test]
    fn a_host_off_setting_caps_the_project_layer() {
        let off = map(&[("trial_flag", false)]);
        let opt_in = map(&[("trial_flag", true)]);
        let got = resolve(FIXTURES, &off, &opt_in, &EnvFlags::default());
        assert!(!got.flags.enabled(Fixture::Trial));
        assert_eq!(got.warnings.len(), 1, "{:?}", got.warnings);
        assert!(got.warnings[0].contains("trial_flag"));
        assert!(got.warnings[0].contains("host setting turns it off"));

        // The env layer is above the host setting and is not capped by it.
        let got = resolve(FIXTURES, &off, &opt_in, &env("+trial_flag"));
        assert!(got.flags.enabled(Fixture::Trial));

        // Opting out of an on flag only restricts, so the cap leaves it alone.
        let off = map(&[("shipped_flag", false)]);
        let got = resolve(FIXTURES, &off, &off, &EnvFlags::default());
        assert!(!got.flags.enabled(Fixture::Shipped));
        assert!(got.warnings.is_empty(), "{:?}", got.warnings);
    }

    #[test]
    fn env_warnings_are_carried_into_the_resolution() {
        let got = resolve(FIXTURES, &map(&[]), &map(&[]), &env("+removed_flag"));
        assert_eq!(got.warnings.len(), 1);
    }

    #[test]
    fn the_test_helpers_cover_both_states() {
        let mut seen = Vec::new();
        for_each_state_in(FIXTURES, Fixture::Trial, |fs| {
            seen.push(fs.enabled(Fixture::Trial));
            assert!(fs.enabled(Fixture::Shipped), "others keep their default");
        });
        assert_eq!(seen, vec![false, true]);
    }

    #[test]
    fn states_report_the_registry_entry_and_the_decided_value() {
        let set = with_flags_in(FIXTURES, &[(Fixture::Shipped, false)]);
        let states = set.states(FIXTURES);
        assert_eq!(states.len(), FIXTURES.len());
        assert_eq!(
            serde_json::to_value(&states[2]).unwrap(),
            serde_json::json!({
                "name": "shipped_flag",
                "stage": "on",
                "enabled": false,
                "introduced_in": "0.1.0",
                "scope": "project",
                "apply": "restart",
                "summary": "a fixture",
            })
        );
    }

    #[test]
    fn a_flag_absent_from_the_set_is_off() {
        let mut set = FlagSet::defaults(&FIXTURES[..1]);
        assert!(!set.enabled(Fixture::Shipped));
        set.set(Fixture::Shipped, true);
        assert!(set.enabled(Fixture::Shipped));
    }
}
