use super::schema::{Method, Request, ResponseResult, SuccessResponse};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, PoisonError, RwLock};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    process::Command,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

#[derive(Default, Debug, Clone, PartialEq, Eq, Deserialize)]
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
    /// The efforts a start may name, weakest first. Empty means the rig offers no choice.
    #[serde(default)]
    pub efforts: Vec<String>,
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

pub(super) const MAX_LAUNCHER_JOBS: usize = 4;

#[derive(Clone)]
pub(crate) struct SharedLauncher {
    current: Arc<RwLock<Arc<LauncherConfig>>>,
    slots: Arc<Semaphore>,
}

impl Default for SharedLauncher {
    fn default() -> Self {
        LauncherConfig::default().into()
    }
}

impl From<LauncherConfig> for SharedLauncher {
    fn from(config: LauncherConfig) -> Self {
        Self {
            current: Arc::new(RwLock::new(Arc::new(config))),
            slots: Arc::new(Semaphore::new(MAX_LAUNCHER_JOBS)),
        }
    }
}

pub(crate) fn is_launcher_request(method: &Method) -> bool {
    method.operation().privacy == super::schema::operations::Privacy::Launcher
}

#[derive(Debug)]
pub(crate) struct PrivatePaneOperation;

impl PrivatePaneOperation {
    pub(crate) fn check(private: bool) -> std::io::Result<()> {
        if private {
            Err(std::io::Error::other(Self))
        } else {
            Ok(())
        }
    }
}

impl std::fmt::Display for PrivatePaneOperation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("This operation is unavailable in a private pane.")
    }
}

impl std::error::Error for PrivatePaneOperation {}

impl SharedLauncher {
    pub(super) fn serve<T: super::server::ApiTransport>(
        &self,
        request: Request,
        transport: &mut T,
        api_tx: &super::ApiRequestSender,
        credentials: &super::credentials::CredentialContext,
        stop: Option<&crate::server::shutdown::ServerStop>,
    ) -> std::io::Result<String> {
        let id = request.id.clone();
        if stop.is_some_and(|s| s.is_requested()) {
            return Ok(super::server::error_response_json(
                id,
                "server_unavailable",
                "server is shutting down".into(),
            ));
        }
        let Some(job) = self.reserve() else {
            return Ok(unavailable(id));
        };
        let result = job.run(Box::new(request));
        if let Some(response) = credentials.revocation_refusal(&id) {
            return Ok(response);
        }
        Ok(match result {
            LauncherOutcome::Reply(response) => response,
            LauncherOutcome::Spawn(request) if transport.can_publish_private_spawn()? => {
                super::server::dispatch_to_app_with_timeout(*request, api_tx, None)
            }
            LauncherOutcome::Spawn(_) => unavailable(id),
        })
    }

    pub(crate) fn config(&self) -> Arc<LauncherConfig> {
        self.current
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn reload(&self, config: &LauncherConfig) {
        let mut current = self.current.write().unwrap_or_else(PoisonError::into_inner);
        if current.as_ref() != config {
            *current = Arc::new(config.clone());
        }
    }

    // An off-and-on reload invalidates an outstanding plan even if the same path returns.
    pub(crate) fn accepts(&self, plan: &PreparedSpawn) -> bool {
        Arc::ptr_eq(&self.config(), &plan.config)
    }

    pub(crate) fn reserve(&self) -> Option<LauncherJob> {
        Some(LauncherJob {
            _permit: self.slots.clone().try_acquire_owned().ok()?,
            config: self.config(),
        })
    }
}

pub(crate) fn unavailable(id: String) -> String {
    serde_json::to_string(&unavailable_error(id)).unwrap()
}

pub(super) fn unavailable_error(id: String) -> super::schema::ErrorResponse {
    super::schema::ErrorResponse {
        id,
        error: super::schema::ErrorBody {
            code: "private_unavailable".into(),
            message: "Private launch is unavailable.".into(),
        },
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct PreparedSpawn {
    config: Arc<LauncherConfig>,
    pub(crate) cwd: PathBuf,
    pub(crate) plan: Plan,
}

impl std::fmt::Debug for PreparedSpawn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PreparedSpawn")
    }
}

pub(crate) struct LauncherJob {
    _permit: OwnedSemaphorePermit,
    config: Arc<LauncherConfig>,
}

pub(crate) enum LauncherOutcome {
    Reply(String),
    Spawn(Box<Request>),
}

impl LauncherJob {
    pub(crate) fn run(self, mut request: Box<Request>) -> LauncherOutcome {
        let response = match &mut request.method {
            Method::ServerPrivateRigs(_) => match self.config.rigs() {
                Some(rigs) => serde_json::to_string(&SuccessResponse {
                    id: request.id.clone(),
                    result: ResponseResult::PrivateRigs { rigs },
                })
                .unwrap_or_else(|_| unavailable(request.id)),
                None => unavailable(request.id),
            },
            Method::PaneSpawnPrivate(params) => {
                if self.config.program().is_none() {
                    return LauncherOutcome::Reply(unavailable(request.id));
                }
                let cwd = Path::new(&params.cwd)
                    .canonicalize()
                    .ok()
                    .filter(|p| !params.cwd.is_empty() && p.is_dir());
                let Some(cwd) = cwd else {
                    return LauncherOutcome::Reply(super::server::error_response_json(
                        request.id,
                        "cwd_not_found",
                        "The working directory was not found.".into(),
                    ));
                };
                match self.config.plan(params, &cwd) {
                    Ok(plan) => {
                        params.prepared = Some(Box::new(PreparedSpawn {
                            config: self.config.clone(),
                            cwd,
                            plan,
                        }));
                        return LauncherOutcome::Spawn(request);
                    }
                    Err(Some(reason)) => super::server::error_response_json(
                        request.id,
                        "private_rig_not_ready",
                        reason.word().into(),
                    ),
                    Err(None) => unavailable(request.id),
                }
            }
            _ => unreachable!("launcher job requires a launcher request"),
        };
        LauncherOutcome::Reply(response)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PrivateRig {
    pub key: String,
    pub stays: Vec<Stay>,
}

#[derive(Clone, PartialEq, Eq, Deserialize)]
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

static HELD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether this server has held a private pane since it started. Until then
/// every pane is ordinary, a closed one included.
pub(crate) fn held() -> bool {
    HELD.load(std::sync::atomic::Ordering::Acquire)
}

static LIVE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Whether a private pane stands or is starting. Requests skip the work of
/// hiding one while none does.
pub(crate) fn live() -> bool {
    LIVE.load(std::sync::atomic::Ordering::Acquire) > 0
}

struct Live;

impl Live {
    fn new() -> std::sync::Arc<Self> {
        LIVE.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        std::sync::Arc::new(Self)
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        LIVE.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

#[derive(Clone)]
pub(crate) struct PrivatePane {
    pub(crate) rig: PrivateRig,
    // Read only when a live handoff exports the pane, which is Unix-only.
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) instance: String,
    pub(crate) public_instance: String,
    _live: std::sync::Arc<Live>,
}

impl PrivatePane {
    #[cfg(test)]
    pub(crate) fn test_new() -> Self {
        Self::new(
            PrivateRig {
                key: "fixture".into(),
                stays: vec![],
            },
            "instance",
        )
    }

    pub(crate) fn new(rig: PrivateRig, instance: &str) -> Self {
        use sha2::{Digest, Sha256};

        HELD.store(true, std::sync::atomic::Ordering::Release);
        // This derivation is part of live handoff compatibility. Only the random
        // storage instance travels in the manifest, including older manifests.
        let digest = Sha256::new()
            .chain_update(b"herdr-private-pane-instance-v1\0")
            .chain_update(instance.as_bytes())
            .finalize();
        Self {
            rig,
            instance: instance.to_owned(),
            public_instance: format!("{digest:x}"),
            _live: Live::new(),
        }
    }
}

pub(crate) fn invalid_request_message(method: &str) -> Option<&'static str> {
    matches!(method, "pane.spawn_private" | "server.private_rigs")
        .then_some("The private pane request is invalid.")
}

impl LauncherConfig {
    fn plan(
        &self,
        start: &super::schema::PrivateSpawnParams,
        cwd: &Path,
    ) -> Result<Plan, Option<Reason>> {
        #[derive(Deserialize)]
        struct Refusal {
            reason: Reason,
        }
        let mut command = Command::new(self.program().ok_or(None)?);
        command.arg("plan");
        let input = serde_json::to_vec(&serde_json::json!({
            "key": start.key,
            "permissions": start.permissions,
            "effort": start.effort,
            "cwd": cwd.to_str().ok_or(None)?,
        }))
        .map_err(|_| None)?;
        let (status, bytes) =
            super::listing_cache::run_launcher(command, Some(input)).ok_or(None)?;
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
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            self.launcher.as_deref().filter(|p| {
                p.is_absolute() && crate::platform::secret_run::is_executable(p).is_ok()
            })
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            None
        }
    }

    fn rigs(&self) -> Option<Vec<Rig>> {
        let mut command = Command::new(self.program()?);
        command.arg("rigs");
        let (status, bytes) = super::listing_cache::run_launcher(command, None)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_launcher_recovers_after_an_interrupted_configuration_write() {
        let launcher = SharedLauncher::default();
        let writer = launcher.clone();
        assert!(std::thread::spawn(move || {
            let _guard = writer.current.write().unwrap();
            panic!("interrupted configuration write");
        })
        .join()
        .is_err());
        launcher.reload(&LauncherConfig::default());
        assert!(launcher.config().program().is_none());
        assert!(launcher.reserve().is_some());
    }

    #[test]
    fn handoff_instance_keeps_its_public_identity_across_versions() {
        let pane = PrivatePane::new(
            PrivateRig {
                key: "rig".into(),
                stays: vec![],
            },
            "0123456789abcdef0123456789abcdef",
        );
        assert_eq!(
            pane.public_instance,
            "c64f1e5755dd444b4dd39de696ef09e96370ddee818d8b484093be2e1baef989"
        );
    }
}
