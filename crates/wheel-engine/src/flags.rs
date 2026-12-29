// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! The flags an engine runs with. Whoever starts it resolves them and passes
//! `WHEEL_FLAGS_RESOLVED` (docs/plans/releases-and-flags.md §2.3); the engine
//! decides nothing, so it cannot disagree with its host.

use wheel_core::flags::{
    decode_resolved, Apply, Flag, FlagDef, FlagError, FlagKey, FlagSet, FlagState, REGISTRY,
};

pub const ENV_FLAGS_RESOLVED: &str = "WHEEL_FLAGS_RESOLVED";

#[derive(Clone, Debug)]
pub struct EngineFlags<F: 'static = Flag> {
    registry: &'static [FlagDef<F>],
    set: FlagSet<F>,
}

impl Default for EngineFlags {
    fn default() -> Self {
        Self::over(REGISTRY, FlagSet::defaults(REGISTRY))
    }
}

impl<F: FlagKey> EngineFlags<F> {
    fn over(registry: &'static [FlagDef<F>], set: FlagSet<F>) -> Self {
        Self { registry, set }
    }

    /// Strict: a host and engine that disagree about the registry must not run.
    pub fn decode(registry: &'static [FlagDef<F>], value: &str) -> Result<Self, FlagError> {
        Ok(Self::over(registry, decode_resolved(registry, value)?))
    }

    /// A `Live` flag is gated wholly in the API or web, so here it is off.
    pub fn enabled(&self, flag: F) -> bool {
        let live = self.is_live(flag);
        debug_assert!(!live, "the engine asked about live flag {}", flag.name());
        !live && self.set.enabled(flag)
    }

    fn is_live(&self, flag: F) -> bool {
        self.registry
            .iter()
            .any(|d| d.flag == flag && d.apply == Apply::Live)
    }

    /// The running set, as clients are told it.
    pub fn states(&self) -> Vec<FlagState<F>> {
        let mut states = self.set.states(self.registry);
        for state in &mut states {
            state.enabled &= !self.is_live(state.name);
        }
        states
    }

    /// Whether some flag that is off gates this `EngineInfo.features` id.
    pub fn gates_off(&self, feature: &str) -> bool {
        self.registry.iter().any(|d| {
            d.gates_features.contains(&feature)
                && !(!self.is_live(d.flag) && self.set.enabled(d.flag))
        })
    }

    pub fn encode(&self) -> String {
        self.set.encode()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wheel_core::flags::{Scope, Stage, Version};

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Fixture {
        Kept,
        Gate,
        Web,
    }

    impl FlagKey for Fixture {
        const ALL: &'static [Self] = &[Self::Kept, Self::Gate, Self::Web];

        fn name(self) -> &'static str {
            match self {
                Self::Kept => "kept",
                Self::Gate => "gate",
                Self::Web => "web_only",
            }
        }
    }

    const fn def(
        flag: Fixture,
        stage: Stage,
        apply: Apply,
        gates_features: &'static [&'static str],
    ) -> FlagDef<Fixture> {
        FlagDef {
            flag,
            introduced_in: Version::new(0, 1, 0),
            stage,
            default_on_in: None,
            owner: "sdk-runtime",
            scope: Scope::Project,
            apply,
            gates_features,
            summary: "fixture",
        }
    }

    const FIXTURES: &[FlagDef<Fixture>] = &[
        def(Fixture::Kept, Stage::On, Apply::Restart, &[]),
        def(Fixture::Gate, Stage::Off, Apply::Restart, &["interrupt"]),
        def(Fixture::Web, Stage::On, Apply::Live, &[]),
    ];

    fn decoded(value: &str) -> EngineFlags<Fixture> {
        EngineFlags::decode(FIXTURES, value).unwrap()
    }

    #[test]
    fn the_engine_runs_the_set_it_was_given() {
        let flags = decoded("+gate,-kept,+web_only");
        assert!(flags.enabled(Fixture::Gate));
        assert!(!flags.enabled(Fixture::Kept));
        assert!(!flags.gates_off("interrupt"));
        assert_eq!(flags.encode(), "+gate,-kept,+web_only");
    }

    #[test]
    fn a_feature_behind_an_off_flag_is_withheld() {
        let flags = decoded("-gate,+kept,+web_only");
        assert!(flags.gates_off("interrupt"));
        assert!(!flags.gates_off("board"));
    }

    #[test]
    fn a_live_flag_is_reported_off() {
        let states = decoded("+gate,+kept,+web_only").states();
        let on: Vec<_> = states
            .iter()
            .filter(|s| s.enabled)
            .map(|s| s.name)
            .collect();
        assert_eq!(on, [Fixture::Kept, Fixture::Gate]);
    }

    #[test]
    #[cfg_attr(debug_assertions, should_panic(expected = "live flag web_only"))]
    fn asking_about_a_live_flag_is_a_bug() {
        assert!(!decoded("+gate,+kept,+web_only").enabled(Fixture::Web));
    }

    #[test]
    fn a_value_from_another_registry_is_refused() {
        for bad in ["", "+gate", "+gate,+kept,+web_only,+more", "gate"] {
            assert!(EngineFlags::decode(FIXTURES, bad).is_err(), "{bad:?}");
        }
    }
}
