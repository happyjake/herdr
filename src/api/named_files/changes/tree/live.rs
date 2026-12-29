use std::path::Path;

use crate::api::named_files::policy::{AreaRoot, Policy};
use crate::api::schema::WorkFolder;
use crate::platform::named_file::{system_folder, CheckedDirectory};

use super::{checkouts, outside_repositories};

pub(in crate::api::named_files) fn admits_folder(path: &Path, policy: &Policy) -> bool {
    !policy.in_area(path) && eligible(path, policy).is_ok() && outside_repositories(path)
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
    eligible(path, policy)?;
    // A remembered cwd can explain the location, but only a live probe
    // can give the pane a flat root outside the server area.
    if !policy.in_area(path) && policy.flat.as_deref() != Some(path) {
        return Err("unreadable");
    }
    Ok(())
}

fn eligible(path: &Path, policy: &Policy) -> Result<(), &'static str> {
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::api::named_files::{PaneFiles, PaneReach, SharedNamedFiles};
    use crate::api::schema::{ChangeListReason, PaneTreeParams};
    use std::sync::Arc;

    #[test]
    fn list_refresh_closes_a_remembered_external_folder_without_a_live_probe() {
        let mut random = [0; 8];
        getrandom::fill(&mut random).unwrap();
        let path = Path::new("/tmp")
            .canonicalize()
            .unwrap()
            .join(format!("folder-{:016x}", u64::from_ne_bytes(random)));
        std::fs::create_dir(&path).unwrap();
        let shared = SharedNamedFiles::default();
        let base = shared.current();
        let policy = Policy::new(None, [], &[], &[], []);
        assert!(admits_folder(&path, &policy));
        base.policy.publish(policy);
        let table = Arc::new(PaneFiles::default());
        let context = super::super::Context::for_file(
            PaneReach::new(None, Some(path.clone()), vec![]),
            Arc::downgrade(&table),
        );
        let listing = context.listing(&base);
        let folder = describe(
            &context.working_folder().unwrap(),
            &listing.policy.get().unwrap().policy,
        )
        .unwrap();
        let tree = super::super::prepare(
            context,
            &shared,
            listing,
            PaneTreeParams {
                pane_id: String::new(),
                checkout_id: None,
                folder_id: None,
                all_files: false,
            },
        );
        std::fs::remove_dir(&path).unwrap();
        assert_eq!(folder.closed.as_deref(), Some("unreadable"));
        assert!(matches!(
            tree,
            Err(super::super::PrepareError::NoCheckout(
                ChangeListReason::NoCheckout
            ))
        ));
    }
}
