// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! The host's side of the feature flags (docs/plans/releases-and-flags.md §2.3): the operator's
//! `WHEEL_FLAGS`, the settings the API stores here, and the progress of applying a change.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use serde_json::Value;
use uuid::Uuid;
use wheel_core::flags::{
    parse_env, resolve, EnvFlags, FlagDef, FlagError, FlagKey, REGISTRY, RETIRED,
};

pub const ENV_FLAGS: &str = "WHEEL_FLAGS";

/// One stored UI layer: flag name to setting.
pub type Settings = BTreeMap<String, bool>;

/// The highest generation: the last integer JSON carries exactly.
pub const MAX_GENERATION: u64 = 1 << 53;

/// A layer as last pushed. One never pushed is generation 0 and empty.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct Layer {
    pub generation: u64,
    pub settings: Settings,
}

/// What a push did (plan §2.4a).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Push {
    /// Stored, or a retry of what is already stored.
    Accepted,
    /// The same generation with other contents, which a single counter cannot produce.
    Conflict { current: u64 },
    /// Older than what is stored.
    Stale { current: u64 },
    /// No record for that project; nothing was created.
    NoProject,
}

/// What one engine is started with.
pub struct Resolved {
    /// The `WHEEL_FLAGS_RESOLVED` value.
    pub encoded: String,
    pub warnings: Vec<String>,
}

trait Resolver: Send + Sync {
    fn resolve(&self, host: &Settings, project: &Settings) -> Resolved;
    fn env_locked(&self) -> Settings;
}

struct Table<F: 'static> {
    registry: &'static [FlagDef<F>],
    env: EnvFlags<F>,
}

impl<F: FlagKey + Send + Sync> Resolver for Table<F> {
    fn resolve(&self, host: &Settings, project: &Settings) -> Resolved {
        let r = resolve(self.registry, host, project, &self.env);
        Resolved {
            encoded: r.flags.encode(),
            warnings: r.warnings,
        }
    }

    fn env_locked(&self) -> Settings {
        self.env
            .overrides
            .iter()
            .map(|(f, on)| (f.name().to_string(), *on))
            .collect()
    }
}

/// How far an `apply` has got with one project.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Progress {
    Queued,
    Restarting,
    Done,
    /// It was stopped before its turn came; its next start uses the new flags.
    Skipped,
    Failed,
}

#[derive(Default)]
struct Applying {
    progress: Mutex<HashMap<Uuid, Progress>>,
    /// Held for one restart at a time, across every `apply` call.
    lane: tokio::sync::Mutex<()>,
}

#[derive(Clone)]
pub struct HostFlags {
    resolver: Arc<dyn Resolver>,
    applying: Arc<Applying>,
}

impl Default for HostFlags {
    fn default() -> Self {
        Self::over(REGISTRY, EnvFlags::default())
    }
}

impl HostFlags {
    fn over<F: FlagKey + Send + Sync>(registry: &'static [FlagDef<F>], env: EnvFlags<F>) -> Self {
        Self {
            resolver: Arc::new(Table { registry, env }),
            applying: Arc::default(),
        }
    }

    /// Fails on a malformed, repeated or unknown name, so a mistyped kill switch stops the
    /// process instead of leaving the feature on.
    pub fn parse<F: FlagKey + Send + Sync>(
        registry: &'static [FlagDef<F>],
        retired: &[&str],
        value: &str,
    ) -> Result<Self, FlagError> {
        Ok(Self::over(registry, parse_env(registry, retired, value)?))
    }

    /// [`readable_part`] as this build reads it.
    pub fn readable_part(value: &str) -> Option<(String, Vec<String>)> {
        readable_part(REGISTRY, RETIRED, value)
    }

    /// Read `WHEEL_FLAGS` and log the set it leaves.
    pub fn from_env() -> anyhow::Result<Self> {
        let value = match std::env::var(ENV_FLAGS) {
            Ok(v) => v,
            Err(std::env::VarError::NotPresent) => String::new(),
            Err(std::env::VarError::NotUnicode(_)) => anyhow::bail!("{ENV_FLAGS} is not UTF-8"),
        };
        let flags = Self::parse(REGISTRY, RETIRED, &value)
            .map_err(|e| anyhow::anyhow!("{ENV_FLAGS}: {e}"))?;
        let base = flags.resolve(&Settings::new(), &Settings::new());
        for warning in &base.warnings {
            tracing::warn!("{warning}");
        }
        tracing::info!(flags = %base.encoded, "feature flags before stored settings");
        Ok(flags)
    }

    pub fn resolve(&self, host: &Settings, project: &Settings) -> Resolved {
        self.resolver.resolve(host, project)
    }

    pub fn env_locked(&self) -> Settings {
        self.resolver.env_locked()
    }

    pub fn progress(&self, id: &Uuid) -> Option<Progress> {
        self.progress_map().get(id).copied()
    }

    pub fn set_progress(&self, id: Uuid, progress: Progress) {
        self.progress_map().insert(id, progress);
    }

    pub fn forget(&self, id: &Uuid) {
        self.progress_map().remove(id);
    }

    pub async fn lane(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.applying.lane.lock().await
    }

    fn progress_map(&self) -> std::sync::MutexGuard<'_, HashMap<Uuid, Progress>> {
        self.applying
            .progress
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }
}

/// Whether `name` has a flag name's syntax, asked of the resolver's own parser. A name this
/// binary does not carry is still well formed.
fn well_formed(name: &str) -> bool {
    // `parse_env` splits on commas and trims, so either would let other text ride along.
    name == name.trim()
        && !name.contains(',')
        && !matches!(
            parse_env::<wheel_core::flags::Flag>(&[], &[], &format!("+{name}")),
            Err(FlagError::Malformed(_))
        )
}

/// `value` without the well-formed names a build with `registry` does not know, and what was
/// dropped. Every entry it does know survives, kill switches included. `None` if the value is
/// malformed or repeats a name, which no build accepts.
pub fn readable_part<F: FlagKey>(
    registry: &[FlagDef<F>],
    retired: &[&str],
    value: &str,
) -> Option<(String, Vec<String>)> {
    let (mut kept, mut dropped) = (Vec::new(), Vec::new());
    for item in value.split(',').map(str::trim).filter(|i| !i.is_empty()) {
        match parse_env(registry, retired, item) {
            Ok(_) => kept.push(item),
            Err(FlagError::Unknown(name)) => dropped.push(name),
            Err(_) => return None,
        }
    }
    let kept = kept.join(",");
    parse_env(registry, retired, &kept).ok()?;
    Some((kept, dropped))
}

/// A push's `generation` member.
pub fn parse_generation(value: Option<&Value>) -> Result<u64, String> {
    value
        .and_then(Value::as_u64)
        .filter(|g| (1..=MAX_GENERATION).contains(g))
        .ok_or_else(|| format!("generation must be an integer from 1 to {MAX_GENERATION}"))
}

/// A `{"<name>": bool}` body member. Unknown names are kept: the API may be newer than the host.
pub fn parse_settings(value: &Value) -> Result<Settings, String> {
    let Some(map) = value.as_object() else {
        return Err("flags must be an object of name to true or false".into());
    };
    map.iter()
        .map(|(name, on)| {
            if !well_formed(name) {
                return Err(format!("{name:?} is not a flag name"));
            }
            on.as_bool()
                .map(|on| (name.clone(), on))
                .ok_or_else(|| format!("flag {name:?} must be true or false"))
        })
        .collect()
}
