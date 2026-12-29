use std::path::Path;

use crate::api::named_files::policy::{AreaRoot, Policy};
use crate::api::schema::WorkFolder;
use crate::platform::named_file::{system_folder, CheckedDirectory};

use super::{checkouts, outside_repositories};

pub(in crate::api::named_files) fn admits_folder(path: &Path, policy: &Policy) -> bool {
    !policy.in_area(path) && check(path, policy).is_ok() && outside_repositories(path)
}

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
    if crate::platform::named_file::volume_top(path) {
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
    if !policy.in_area(path) {
        if system_folder(path) {
            return Err("system");
        }
        if !dir.owned_by_server().map_err(|_| "unreadable")? {
            return Err("other_owner");
        }
    }
    dir.names().map_err(|_| "unreadable")?;
    Ok(())
}
