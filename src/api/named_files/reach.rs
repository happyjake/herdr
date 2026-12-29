//! A request carries probes, never a permission saved with a file id.
//! Only the reader resolves the pane and the open panes it started.
pub(super) use super::changes::repository::Ordinary;
use super::changes::repository::{project, Why};
use crate::api::schema::{BlockedCheckout, WorkPane};
use std::collections::{BTreeSet, HashMap};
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
    blocked: Arc<OnceLock<Vec<BlockedCheckout>>>,
    working: OnceLock<Option<PathBuf>>,
    canonical: OnceLock<Option<PathBuf>>,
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

    fn live_folder(&self) -> Option<&Path> {
        self.working
            .get_or_init(|| self.probe.as_ref()?.working_folder())
            .as_deref()
    }

    pub(super) fn working_folder(&self) -> Option<PathBuf> {
        self.live_folder()
            .map(Path::to_owned)
            .or_else(|| self.cwd.clone())
    }

    pub(super) fn canonical_folder(&self) -> Option<&Path> {
        self.canonical
            .get_or_init(|| self.working_folder()?.canonicalize().ok())
            .as_deref()
    }

    pub(super) fn folders(&self, policy: &Policy) -> Folders {
        let (foreground, pane) = self
            .probe
            .as_ref()
            .map(PaneProcessProbe::read_folders)
            .unwrap_or_default();
        Folders {
            foreground,
            pane: pane
                .filter(|reported| policy.in_area(reported))
                .or_else(|| self.working_folder()),
        }
    }

    fn folder_root(&self, policy: &Policy) -> Option<PathBuf> {
        let folder = self.canonical_folder()?;
        super::changes::admits_folder(folder, policy).then(|| folder.to_owned())
    }

    // Decide whether to use the last slot before touching a mount. These
    // are kernel paths, not reports. A missing probe gets no preference.
    pub(super) fn local_to(&self, policy: &Policy) -> bool {
        self.live_folder().is_some_and(|path| policy.in_area(path))
            && self.family.iter().all(|pane| {
                pane.probe
                    .as_ref()
                    .and_then(PaneProcessProbe::working_folder)
                    .is_some_and(|path| policy.in_area(&path))
            })
    }

    pub(super) fn blocked(&self) -> &[BlockedCheckout] {
        self.blocked.get().map_or(&[], Vec::as_slice)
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
        let mut blocked = Vec::new();
        self.canonical
            .get_or_init(|| Some(policy.first_name(&self.working_folder()?.canonicalize().ok()?)));
        let mut seen = HashMap::new();
        let mut add = |folder: &Path, member: Option<&WorkPane>| {
            let Some(root) = folder.ancestors().find(|ancestor| {
                match ancestor.join(".git").symlink_metadata() {
                    Ok(_) => true,
                    Err(error) => error.kind() != std::io::ErrorKind::NotFound,
                }
            }) else {
                return false;
            };
            if folder
                .strip_prefix(root)
                .ok()
                .and_then(|relative| relative.iter().next())
                .is_some_and(|first| {
                    if !first.eq_ignore_ascii_case(".git") {
                        return false;
                    }
                    let actual = crate::platform::named_file::directory_identity(&root.join(first));
                    first == ".git"
                        || (actual.is_some()
                            && actual
                                == crate::platform::named_file::directory_identity(
                                    &root.join(".git"),
                                ))
                })
            {
                return true;
            }
            let answer = seen
                .entry(root.to_owned())
                .or_insert_with(|| project(root, policy, snapshot.generation, &table.ordinary));
            match answer {
                Ok(project) => {
                    grants.roots.extend(project.roots.iter().cloned());
                    grants.storage.extend(project.bare.iter().cloned());
                }
                Err(why) => grants.block(&mut blocked, policy, root, *why, member),
            }
            true
        };
        // The initial folder can resolve a relative name inside the server
        // area, but cannot grant access if the live probe has failed.
        let own = self.live_folder().and_then(|_| self.canonical_folder());
        let inside = own.is_some_and(|folder| add(folder, None));
        for pane in &self.family {
            pane.live.get_or_init(|| {
                Some(
                    policy.first_name(&pane.probe.as_ref()?.working_folder()?.canonicalize().ok()?),
                )
            });
            if let Some(folder) = pane.live_folder() {
                add(folder, Some(&pane.pane));
            }
        }
        if own.is_some() && !inside {
            grants.flat = self.folder_root(policy);
        }
        let _ = self.blocked.set(blocked);
        grants.storage.retain(|path| !policy.in_area(path));
        grants.denied.retain(|path| {
            grants
                .roots
                .iter()
                .chain(&grants.flat)
                .any(|root| path.starts_with(root))
        });
        let listing = if grants == Grants::default() {
            base.clone()
        } else {
            grants.listing(base, snapshot)
        };
        // A pane pins its last scope between polls. Nothing in the
        // registry keeps a scope alive when its last user leaves.
        *table.scoped.lock().unwrap_or_else(PoisonError::into_inner) =
            (!Arc::ptr_eq(base, &listing)).then(|| Scoped(listing.clone()));
        listing
    }
}

pub(super) type Scopes = HashMap<(u64, Grants), Weak<Listing>>;

#[derive(Default, PartialEq, Eq, Hash)]
pub(super) struct Grants {
    flat: Option<PathBuf>,
    roots: BTreeSet<PathBuf>,
    storage: BTreeSet<PathBuf>,
    denied: BTreeSet<PathBuf>,
}

impl Grants {
    fn listing(
        self,
        base: &Arc<Listing>,
        snapshot: &super::policy_cache::PolicySnapshot,
    ) -> Arc<Listing> {
        let key = (snapshot.generation, self);
        let mut scopes = base.scopes.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(held) = scopes.get(&key).and_then(Weak::upgrade) {
            return held;
        }
        scopes.retain(|_, listing| listing.strong_count() > 0);
        let grants = &key.1;
        let listing = Arc::new(Listing {
            config: base.config.clone(),
            base: Some(base.clone()),
            server_generation: Some(snapshot.generation),
            ..Listing::default()
        });
        let mut policy = snapshot
            .policy
            .with_roots(&grants.roots.iter().cloned().collect::<Vec<_>>());
        policy.flat = grants.flat.clone();
        policy.add_git_storage(grants.storage.iter().cloned());
        policy.withhold(grants.denied.iter().cloned().collect());
        listing.policy.publish(policy);
        scopes.insert(key, Arc::downgrade(&listing));
        listing
    }

    fn block(
        &mut self,
        blocked: &mut Vec<BlockedCheckout>,
        policy: &Policy,
        root: &Path,
        why: Why,
        member: Option<&WorkPane>,
    ) {
        // A secret pattern may cover only a checkout name, including
        // just the main checkout of a linked worktree. Inside the server
        // area each file and Git record still has its own path judgment.
        // Outside it, a blocked root must also stop a broader pane grant.
        let withhold = !policy.in_area(root) && why != Why::TooWide;
        if withhold {
            self.denied.insert(root.to_owned());
        }
        let path = if policy.is_home(root) {
            "~".to_owned()
        } else {
            policy.display_path(root)
        };
        let at = match blocked.iter().position(|row| row.path == path) {
            Some(at) => at,
            None if blocked.len() >= 8 => return,
            None => {
                let at = blocked.len();
                blocked.push(BlockedCheckout {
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
            let panes = &mut blocked[at].panes;
            if panes.len() < 3 {
                panes.push(member.clone());
            }
        }
    }
}

pub(super) struct Scoped(Arc<Listing>);

impl std::fmt::Debug for Scoped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Scoped")
            .field("generation", &self.0.server_generation)
            .finish_non_exhaustive()
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn pane_reach_reports_system_ownership_and_filesystem_boundaries() {
        let home = std::env::current_dir().unwrap().canonicalize().unwrap();
        let policy = Policy::new(Some(home.clone()), [], &[], &[], []);
        let mut grants = Grants::default();
        let mut blocked = Vec::new();
        let mut folders = vec![
            (Path::new("/"), "too_wide"),
            (Path::new("/dev"), "too_wide"),
        ];
        let system = Path::new("/usr/bin");
        if !crate::platform::git_job::owns_paths(&[system]).unwrap() {
            folders.push((system, "other_owner"));
        }
        folders.push((&home, "too_wide"));
        for (folder, code) in folders {
            let why = project(folder, &policy, 1, &std::sync::Mutex::default()).unwrap_err();
            grants.block(&mut blocked, &policy, folder, why, None);
            let row = blocked.last().unwrap();
            assert_eq!(row.why, code, "{row:?}");
            assert_eq!(
                row.path,
                if folder == home {
                    "~"
                } else {
                    folder.to_str().unwrap()
                }
            );
        }
    }
}
