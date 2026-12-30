//! A request carries probes, never a permission saved with a file id.
//! Only the reader resolves the pane and the open panes it started.
pub(super) use super::changes::repository::Projects;
use super::changes::repository::{project, Project, Why};
use crate::api::schema::{BlockedCheckout, WorkPane};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant};

mod folders;

pub(super) const FILE_HOLD: Duration = Duration::from_secs(2);

enum Request {
    Poll { confirm: bool },
    ExternalFile,
}

use crate::pane::PaneProcessProbe;

use super::{
    policy::{Folders, Policy},
    FamilyPane, Listing, PaneFiles,
};

#[derive(Clone, Debug, Default)]
pub(crate) struct PaneReach {
    resolved: Arc<OnceLock<Resolved>>,
    working: Arc<OnceLock<Option<PathBuf>>>,
    canonical: Arc<OnceLock<Option<PathBuf>>>,
    probe: Option<PaneProcessProbe>,
    cwd: Option<PathBuf>,
    pub(crate) family: Vec<FamilyPane>,
    pub(super) deadline: Option<Instant>,
}

#[derive(Debug)]
struct Resolved {
    generation: u64,
    listing: Scoped,
    blocked: Vec<BlockedCheckout>,
    main: Option<Arc<Project>>,
    partial: bool,
    changing: bool,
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
            foreground: foreground.filter(|path| {
                !self.partial() || policy.in_area(path) || self.canonical_folder().is_some()
            }),
            pane: pane
                .filter(|reported| policy.in_area(reported))
                .or_else(|| self.canonical_folder().map(Path::to_owned)),
        }
    }

    pub(super) fn partial(&self) -> bool {
        self.resolved.get().is_some_and(|answer| answer.partial)
    }

    pub(super) fn changing(&self) -> bool {
        self.resolved.get().is_some_and(|answer| answer.changing)
    }

    pub(super) fn local_to(&self, policy: &Policy) -> bool {
        self.canonical_folder()
            .is_some_and(|path| policy.in_area(path))
            && self
                .family
                .iter()
                .filter_map(FamilyPane::live_folder)
                .all(|path| policy.in_area(path))
    }

    pub(super) fn blocked(&self) -> &[BlockedCheckout] {
        self.resolved.get().map_or(&[], |answer| &answer.blocked)
    }

    pub(super) fn main(&self) -> Option<&Arc<Project>> {
        self.resolved.get()?.main.as_ref()
    }

    pub(super) fn listing(&self, base: &Arc<Listing>, table: &PaneFiles) -> Arc<Listing> {
        self.listing_for_read(base, table, false)
    }

    pub(super) fn listing_for_read(
        &self,
        base: &Arc<Listing>,
        table: &PaneFiles,
        confirm: bool,
    ) -> Arc<Listing> {
        self.listing_for(base, table, Request::Poll { confirm })
    }

    pub(super) fn external_file_listing(
        &self,
        base: &Arc<Listing>,
        table: &PaneFiles,
    ) -> Option<Arc<Listing>> {
        let listing = self.listing_for(base, table, Request::ExternalFile);
        (!self.partial()).then_some(listing)
    }

    fn listing_for(
        &self,
        base: &Arc<Listing>,
        table: &PaneFiles,
        request: Request,
    ) -> Arc<Listing> {
        let Some(snapshot) = base.policy.get() else {
            return base.clone();
        };
        if !cfg!(unix) {
            return base.clone();
        }
        let resolved = self
            .resolved
            .get_or_init(|| self.resolve(base, table, &snapshot, request));
        if resolved.generation == snapshot.generation {
            resolved.listing.0.clone()
        } else {
            // A configuration change during this request retires its grants.
            base.clone()
        }
    }

    fn resolve(
        &self,
        base: &Arc<Listing>,
        table: &PaneFiles,
        snapshot: &Arc<super::policy_cache::PolicySnapshot>,
        request: Request,
    ) -> Resolved {
        let policy = &snapshot.policy;
        let mut main = None;
        let mut grants = Grants::default();
        let mut blocked = Vec::new();
        let mut partial = false;
        let mut changing = false;
        let mut seen = HashMap::new();
        let since = Instant::now();
        let deadline = match request {
            Request::Poll { .. } => {
                let hold = since + super::changes::HOLD - Duration::from_millis(30);
                self.deadline.map_or(hold, |end| hold.min(end))
            }
            Request::ExternalFile => since + FILE_HOLD,
        };
        let family_deadline = OnceLock::new();
        let mut visit = |path: &Path, member: Option<&WorkPane>| {
            let checked = seen.entry(path.to_owned()).or_insert_with(|| {
                folders::lookup(
                    base,
                    snapshot,
                    path,
                    since,
                    &request,
                    if member.is_none() || matches!(request, Request::ExternalFile) {
                        deadline
                    } else {
                        *family_deadline.get_or_init(|| {
                            deadline.min(Instant::now() + Duration::from_millis(100))
                        })
                    },
                )
            });
            let Some(folder) = checked else {
                partial = true;
                return policy.in_area(path).then(|| path.to_owned());
            };
            if let Some((root, result)) = &folder.checkout {
                match result {
                    Ok(project) => {
                        if member.is_none() {
                            main = project
                                .main
                                .as_ref()
                                .filter(|repo| repo.root == *root)
                                .map(|_| project.clone());
                        }
                        grants.roots.extend(project.roots.iter().cloned());
                        grants.storage.extend(project.bare.iter().cloned());
                    }
                    Err(Why::Changing) => {
                        changing = true;
                        // Only the outside part is in doubt. A folder in the
                        // server area keeps the answers it has without it.
                        if policy.in_area(root) {
                            return Some(folder.path.clone());
                        }
                        grants.denied.insert(root.clone());
                        return None;
                    }
                    Err(why) => grants.block(&mut blocked, policy, root, *why, member),
                }
            } else if member.is_none() && folder.flat {
                grants.flat = Some(folder.path.clone());
            }
            Some(folder.path.clone())
        };
        // Initial directories can help resolve a configured name when the
        // process is gone, but cannot establish any new authority.
        let fallback = |cwd: &Path| {
            policy
                .in_area(cwd)
                .then(|| cwd.canonicalize().ok())
                .flatten()
        };
        self.canonical.get_or_init(|| match self.live_folder() {
            Some(path) => visit(path, None),
            // Keep the remembered location for the closed-folder
            // description. Only a successful live probe calls visit.
            None => self.cwd.as_deref().and_then(|cwd| {
                if policy.in_area(cwd) {
                    fallback(cwd)
                } else {
                    Some(cwd.to_owned())
                }
            }),
        });
        for pane in &self.family {
            pane.live.get_or_init(|| {
                match pane
                    .probe
                    .as_ref()
                    .and_then(PaneProcessProbe::working_folder)
                {
                    Some(path) => visit(&path, Some(&pane.pane)),
                    None => fallback(&pane.cwd),
                }
            });
        }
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
        Resolved {
            generation: snapshot.generation,
            listing: Scoped(listing),
            blocked,
            partial: partial || changing,
            changing,
            main,
        }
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
        let path = if matches!(policy.area_root(root), Some(super::policy::AreaRoot::Home)) {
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
            let why = project(
                folder,
                &policy,
                1,
                &std::sync::Mutex::default(),
                &Projects::common_key(folder, &policy),
            )
            .unwrap_err();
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
