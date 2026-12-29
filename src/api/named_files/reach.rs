//! A request carries probes, never a permission saved with a file id.
//! Only the reader resolves the pane and the open panes it started.
pub(super) use super::changes::repository::Ordinary;
use super::changes::repository::{project, Why};
use crate::api::schema::{BlockedCheckout, WorkPane};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, PoisonError, Weak};

use crate::pane::PaneProcessProbe;

use super::{
    policy::{Folders, Policy},
    FamilyPane, Listing, PaneFiles,
};

#[derive(Clone, Debug, Default)]
pub(crate) struct PaneReach {
    resolved: Arc<OnceLock<(u64, Weak<Listing>)>>,
    working: OnceLock<Option<PathBuf>>,
    probe: Option<PaneProcessProbe>,
    cwd: Option<PathBuf>,
    pub(crate) family: Vec<FamilyPane>,
}

impl PaneReach {
    pub(crate) fn new(
        probe: Option<PaneProcessProbe>,
        cwd: Option<PathBuf>,
        family: Vec<FamilyPane>,
    ) -> Self {
        Self {
            probe,
            cwd,
            family,
            ..Self::default()
        }
    }

    pub(super) fn working_folder(&self) -> Option<PathBuf> {
        self.working
            .get_or_init(|| {
                self.probe
                    .as_ref()
                    .and_then(PaneProcessProbe::working_folder)
                    .or_else(|| self.cwd.clone())
            })
            .clone()
    }

    pub(super) fn folders(&self) -> Folders {
        let (foreground, pane) = self
            .probe
            .as_ref()
            .map(PaneProcessProbe::read_folders)
            .unwrap_or_default();
        Folders {
            foreground,
            pane: pane.or_else(|| self.cwd.clone()),
        }
    }

    fn folder_root(&self, _policy: &Policy) -> Option<PathBuf> {
        None
    }

    pub(super) fn listing(&self, base: &Arc<Listing>, table: &PaneFiles) -> Arc<Listing> {
        let Some(snapshot) = base.policy.get() else {
            return base.clone();
        };
        if !cfg!(unix) {
            return base.clone();
        }
        if let Some(held) = self
            .resolved
            .get()
            .filter(|(generation, _)| *generation == snapshot.generation)
            .and_then(|(_, held)| held.upgrade())
        {
            return held;
        }
        let listing = self.resolve(base, table, &snapshot);
        let _ = self
            .resolved
            .set((snapshot.generation, Arc::downgrade(&listing)));
        listing
    }

    fn resolve(
        &self,
        base: &Arc<Listing>,
        table: &PaneFiles,
        snapshot: &super::policy_cache::PolicySnapshot,
    ) -> Arc<Listing> {
        let policy = &snapshot.policy;
        let mut grants = Grants::default();
        let mut seen = HashMap::new();
        let mut add = |cwd: Option<PathBuf>, member: Option<&WorkPane>| {
            let Some(folder) = cwd.and_then(|cwd| cwd.canonicalize().ok()) else {
                return;
            };
            let Some(root) = folder.ancestors().find(|path|
                !matches!(path.join(".git").symlink_metadata(), Err(error) if error.kind()==std::io::ErrorKind::NotFound)
            ) else {return};
            if folder.starts_with(root.join(".git")) {
                return;
            }
            let answer = seen
                .entry(root.to_owned())
                .or_insert_with(|| project(root, policy, snapshot.generation, &table.ordinary));
            match answer {
                Ok(roots) => grants.roots.extend(roots.iter().cloned()),
                Err(why) => grants.block(policy, root, *why, member),
            }
        };
        add(self.working_folder(), None);
        for pane in &self.family {
            let cwd = pane
                .probe
                .as_ref()
                .and_then(PaneProcessProbe::working_folder)
                .unwrap_or_else(|| pane.cwd.clone());
            add(Some(cwd), Some(&pane.pane));
        }
        grants.roots.extend(self.folder_root(policy));
        // Disk answers and Git jobs are shared only under the same policy.
        let mut cached = table.scoped.lock().unwrap_or_else(PoisonError::into_inner);
        // Tree judgments compare generations monotonically, even when a
        // move removes the last extra root and restores the server area.
        if cached.is_none() && grants.roots.is_empty() && grants.blocked.is_empty() {
            return base.clone();
        }
        if let Some(held) = cached.as_ref() {
            if held.generation == snapshot.generation && held.grants == grants {
                return held.listing.clone();
            }
        }
        let listing = Arc::new(Listing {
            config: base.config.clone(),
            blocked: grants.blocked.clone(),
            server_generation: Some(snapshot.generation),
            ..Listing::default()
        });
        let mut policy = policy.with_roots(&grants.roots.iter().cloned().collect::<Vec<_>>());
        policy.withhold(grants.denied.clone());
        listing.policy.publish(policy);
        *cached = Some(Scoped {
            generation: snapshot.generation,
            grants,
            listing: listing.clone(),
        });
        listing
    }
}

#[derive(Default, PartialEq, Eq)]
struct Grants {
    roots: HashSet<PathBuf>,
    denied: Vec<PathBuf>,
    blocked: Vec<BlockedCheckout>,
}

impl Grants {
    fn block(&mut self, policy: &Policy, root: &Path, why: Why, member: Option<&WorkPane>) {
        if why != Why::TooWide && !self.denied.iter().any(|dir| dir == root) {
            self.denied.push(root.to_owned());
        }
        let path = policy.display_path(root);
        let at = match self.blocked.iter().position(|row| row.path == path) {
            Some(at) => at,
            None if self.blocked.len() >= 8 => return,
            None => {
                let at = self.blocked.len();
                self.blocked.push(BlockedCheckout {
                    name: root
                        .file_name()
                        .unwrap_or(root.as_os_str())
                        .to_string_lossy()
                        .into_owned(),
                    path,
                    why: why.word().to_owned(),
                    own: member.is_none(),
                    panes: Vec::new(),
                });
                at
            }
        };
        if let Some(member) = member {
            let panes = &mut self.blocked[at].panes;
            if panes.len() < 3 {
                panes.push(member.clone());
            }
        }
    }
}

pub(super) struct Scoped {
    generation: u64,
    grants: Grants,
    listing: Arc<Listing>,
}

impl std::fmt::Debug for Scoped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Scoped")
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}
