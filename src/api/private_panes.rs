use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

#[derive(Default, Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct LauncherConfig {
    launcher: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
pub struct Stay {
    pub who: String,
    pub keeps: String,
    pub level: Level,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Ok,
    Warn,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    NoPass,
    StaleVerdict,
    Failed,
    HookOff,
    Unsupported,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
pub struct Rig {
    pub key: String,
    pub agent: String,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub model: Option<String>,
    pub permissions: Vec<String>,
    pub ready: bool,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub reason: Option<Reason>,
    pub stays: Vec<Stay>,
}

#[derive(Deserialize)]
struct Inventory {
    version: u32,
    rigs: Vec<Rig>,
}

#[derive(Clone, Default)]
pub(crate) struct SharedLauncher(std::sync::Arc<std::sync::RwLock<LauncherConfig>>);

impl From<LauncherConfig> for SharedLauncher {
    fn from(config: LauncherConfig) -> Self {
        Self(std::sync::Arc::new(config.into()))
    }
}

impl SharedLauncher {
    pub(crate) fn config(&self) -> LauncherConfig {
        self.0.read().unwrap().clone()
    }
    pub(crate) fn reload(&self, config: &LauncherConfig) {
        *self.0.write().unwrap() = config.clone();
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PrivateRig {
    pub key: String,
    pub stays: Vec<Stay>,
}

#[derive(Deserialize)]
pub(crate) struct Plan {
    pub(crate) argv: Vec<String>,
    pub(crate) env: std::collections::HashMap<String, String>,
    pub(crate) stays: Vec<Stay>,
}

pub(crate) fn mark_environment(env: &mut Vec<(String, String)>, temp_dir: &str) {
    env.retain(|(key, _)| !matches!(key.as_str(), "TMPDIR" | "TMP" | "TEMP" | "HERDR_PRIVATE"));
    for key in ["TMPDIR", "TMP", "TEMP"] {
        env.push((key.to_owned(), temp_dir.to_owned()));
    }
    env.push(("HERDR_PRIVATE".to_owned(), "1".to_owned()));
}

impl Reason {
    pub(crate) fn word(&self) -> &'static str {
        match self {
            Self::NoPass => "no_pass",
            Self::StaleVerdict => "stale_verdict",
            Self::Failed => "failed",
            Self::HookOff => "hook_off",
            Self::Unsupported => "unsupported",
        }
    }
}

pub(crate) struct PrivatePane {
    pub(crate) rig: PrivateRig,
    pub(crate) instance: String,
}

pub(crate) fn invalid_request_message(method: &str) -> Option<&'static str> {
    matches!(method, "pane.spawn_private" | "server.private_rigs")
        .then_some("The private pane request is invalid.")
}

impl LauncherConfig {
    pub(crate) fn plan(
        &self,
        key: &str,
        permissions: Option<&str>,
        cwd: &Path,
    ) -> Result<Plan, Option<Reason>> {
        #[derive(Deserialize)]
        struct Refusal {
            reason: Reason,
        }
        let mut command = Command::new(self.program().ok_or(None)?);
        command.arg("plan");
        let input = serde_json::to_vec(&serde_json::json!({"key":key,"permissions":permissions,"cwd":cwd.to_str().ok_or(None)?})).map_err(|_|None)?;
        let (status, bytes) =
            super::listing_cache::run_bounded_input(command, Duration::from_secs(5), Some(input))
                .ok_or(None)?;
        if status.code() == Some(3) {
            return Err(serde_json::from_slice::<Refusal>(&bytes)
                .ok()
                .map(|r| r.reason));
        }
        if !status.success() {
            return Err(None);
        }
        let plan: Plan = serde_json::from_slice(&bytes).map_err(|_| None)?;
        if !plan
            .argv
            .first()
            .is_some_and(|s| Path::new(s).is_absolute())
            || plan.argv.iter().any(|s| s.contains('\0'))
        {
            return Err(None);
        }
        Ok(plan)
    }
    pub(crate) fn program(&self) -> Option<&Path> {
        #[cfg(unix)]
        {
            self.launcher.as_deref().filter(|p| {
                p.is_absolute() && crate::platform::secret_run::is_executable(p).is_ok()
            })
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    pub(crate) fn rigs(&self) -> Option<Vec<Rig>> {
        let mut command = Command::new(self.program()?);
        command.arg("rigs");
        let (status, bytes) = super::listing_cache::run_bounded(command, Duration::from_secs(5))?;
        if !status.success() {
            return None;
        }
        let inventory: Inventory = serde_json::from_slice(&bytes).ok()?;
        let mut pairs = HashSet::new();
        let mut keys = HashSet::new();
        if inventory.version != 1
            || !inventory.rigs.iter().all(|rig| {
                rig.ready == rig.reason.is_none()
                    && keys.insert(&rig.key)
                    && pairs.insert((&rig.agent, &rig.model))
            })
        {
            return None;
        }
        Some(inventory.rigs)
    }
}
