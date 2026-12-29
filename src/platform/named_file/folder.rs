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

pub(crate) fn system_folder(path: &Path) -> bool {
    #[cfg(target_os = "macos")]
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
    #[cfg(not(target_os = "macos"))]
    const SYSTEM: &[&str] = &[
        "/bin", "/sbin", "/boot", "/dev", "/etc", "/lib", "/lib32", "/lib64", "/proc", "/run",
        "/sys", "/usr", "/var", "/opt",
    ];
    SYSTEM.iter().any(|root| path.starts_with(root))
}
