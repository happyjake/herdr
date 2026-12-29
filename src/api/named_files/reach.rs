//! A request carries probes, never a permission saved with a file id.
//! Only the reader resolves the pane and the open panes it started.
use std::path::PathBuf;
use std::sync::{Arc, PoisonError};

use crate::pane::PaneProcessProbe;

use super::{
    policy::{Folders, Policy},
    FamilyPane, Listing, PaneFiles,
};

#[derive(Clone, Debug, Default)]
pub(crate) struct PaneReach {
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
        Self { probe, cwd, family }
    }

    pub(super) fn working_folder(&self) -> Option<PathBuf> {
        self.probe
            .as_ref()
            .and_then(PaneProcessProbe::working_folder)
            .or_else(|| self.cwd.clone())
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

    fn folder_root(&self, policy: &Policy) -> Option<PathBuf> {
        let folder = self.working_folder()?.canonicalize().ok()?;
        super::changes::admits_folder(&folder, policy).then_some(folder)
    }

    pub(super) fn listing(&self, base: &Arc<Listing>, table: &PaneFiles) -> Arc<Listing> {
        let Some(snapshot) = base.policy.get() else {
            return base.clone();
        };
        let roots: Vec<_> = self.folder_root(&snapshot.policy).into_iter().collect();
        if roots.is_empty() {
            return base.clone();
        }
        // Disk answers and Git jobs are shared only under the same policy.
        let mut cached = table.scoped.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(held) = cached.as_ref() {
            if held.generation == snapshot.generation && held.roots == roots {
                return held.listing.clone();
            }
        }
        let listing = Arc::new(Listing {
            config: base.config.clone(),
            server_generation: Some(snapshot.generation),
            ..Listing::default()
        });
        listing.policy.publish(snapshot.policy.with_roots(&roots));
        *cached = Some(Scoped {
            generation: snapshot.generation,
            roots,
            listing: listing.clone(),
        });
        listing
    }
}

pub(super) struct Scoped {
    generation: u64,
    roots: Vec<PathBuf>,
    listing: Arc<Listing>,
}

impl std::fmt::Debug for Scoped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Scoped")
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}
