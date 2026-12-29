use std::path::{Path, PathBuf};

use crate::api::named_files::policy::{AreaRoot, Policy};
use crate::api::schema::WorkFolder;
use crate::pane::PaneProcessProbe;
use crate::platform::named_file::{system_folder, CheckedDirectory};

use super::{checkouts, outside_repositories, Context};

pub(in crate::api::named_files::changes) fn describe(
    path: &Path,
    policy: &Policy,
) -> Option<WorkFolder> {
    if !outside_repositories(path) {
        return None;
    }
    Some(WorkFolder {
        name: checkouts::folder_name(path),
        path: policy.display_path(path),
        closed: check(path, policy).err().map(str::to_owned),
    })
}

pub(super) fn check(path: &Path, policy: &Policy) -> Result<(), &'static str> {
    if path.parent().is_none() {
        return Err("drive");
    }
    match policy.area_root(path) {
        Some(AreaRoot::Home) => return Err("home"),
        Some(AreaRoot::Temp) => return Err("temp"),
        Some(AreaRoot::Listed) => return Err("listed"),
        None => {}
    }
    let dir = CheckedDirectory::open(path).map_err(|_| "unreadable")?;
    if dir.drive_root().map_err(|_| "unreadable")? {
        return Err("drive");
    }
    if policy.is_secret_kind(path, false) {
        return Err("private");
    }
    if !policy.holds_canonical(path) {
        if system_folder(path) {
            return Err("system");
        }
        if !dir.owned_by_server().map_err(|_| "unreadable")? {
            return Err("other_owner");
        }
        return Err("unreadable");
    }
    dir.names().map_err(|_| "unreadable")?;
    Ok(())
}

#[derive(Debug, Clone)]
pub(super) struct Live {
    probe: Option<PaneProcessProbe>,
    cwd: Option<PathBuf>,
}

impl Live {
    pub(super) fn new(context: Context) -> Self {
        Self {
            probe: context.probe,
            cwd: context.cwd,
        }
    }

    pub(super) fn still_here(&self, root: &Path, policy: &Policy) -> bool {
        super::super::working_folder(self.probe.as_ref(), self.cwd.as_deref()).as_deref()
            == Some(root)
            && check(root, policy).is_ok()
    }
}
