use super::CheckedDirectory;
use std::io;
use std::path::Path;

impl CheckedDirectory {
    #[cfg(unix)]
    pub(crate) fn drive_root(&self) -> io::Result<bool> {
        use std::os::unix::fs::MetadataExt as _;
        let parent = super::open_at(&self.file, c"..", super::DIR_FLAGS)?;
        Ok(self.file.metadata()?.dev() != parent.metadata()?.dev())
    }

    #[cfg(unix)]
    pub(crate) fn owned_by_server(&self) -> io::Result<bool> {
        use std::os::unix::fs::MetadataExt as _;
        // SAFETY: geteuid takes no arguments and has no preconditions.
        Ok(self.file.metadata()?.uid() == unsafe { libc::geteuid() })
    }

    #[cfg(not(unix))]
    pub(crate) fn drive_root(&self) -> io::Result<bool> {
        Err(io::ErrorKind::Unsupported.into())
    }

    #[cfg(not(unix))]
    pub(crate) fn owned_by_server(&self) -> io::Result<bool> {
        Ok(false)
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn system_folder(path: &Path) -> bool {
    const SYSTEM: &[&str] = &[
        "/System",
        "/Library",
        "/Applications",
        "/private/etc",
        "/private/var",
        "/bin",
        "/sbin",
        "/usr",
        "/dev",
        "/cores",
        "/opt",
    ];
    SYSTEM.iter().any(|root| path.starts_with(root))
}

#[cfg(not(target_os = "macos"))]
pub(crate) use linux_system_folder as system_folder;

#[cfg(any(test, not(target_os = "macos")))]
pub(crate) fn linux_system_folder(path: &Path) -> bool {
    if path.starts_with("/run/media") {
        return false;
    }
    const SYSTEM: &[&str] = &[
        "/bin", "/sbin", "/boot", "/dev", "/etc", "/lib", "/lib32", "/lib64", "/proc", "/run",
        "/sys", "/usr", "/var", "/opt",
    ];
    SYSTEM.iter().any(|root| path.starts_with(root))
}

#[cfg(test)]
#[test]
fn scoped_media_mounts_are_not_system_folders() {
    assert!(!linux_system_folder(Path::new("/run/media/volume/project")));
    assert!(!linux_system_folder(Path::new("/media/volume/project")));
    assert!(linux_system_folder(Path::new("/run/other")));
    assert!(linux_system_folder(Path::new("/run/media-backup")));
}
