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

impl LauncherConfig {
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
