//! Inspect and open a regular file without following a final link.

mod folder;
pub(crate) use folder::system_folder;

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct FileIdentity {
    pub(crate) device: u64,
    pub(crate) inode: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Facts {
    pub(crate) identity: FileIdentity,
    pub(crate) size: u64,
    pub(crate) changed_ns: i128,
    pub(crate) modified_ms: i64,
}

#[cfg(unix)]
pub(crate) fn read_exact_at(file: &File, bytes: &mut [u8], offset: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt as _;
    file.read_exact_at(bytes, offset)
}

#[cfg(windows)]
pub(crate) fn read_exact_at(file: &File, mut bytes: &mut [u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt as _;
    while !bytes.is_empty() {
        match file.seek_read(bytes, offset) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(read) => {
                bytes = &mut bytes[read..];
                offset += read as u64;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn read_exact_at(_file: &File, _bytes: &mut [u8], _offset: u64) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

/// The file this process was started with as its standard input.
#[cfg(unix)]
pub(crate) fn standard_input() -> io::Result<File> {
    use std::os::fd::AsFd as _;
    Ok(io::stdin().as_fd().try_clone_to_owned()?.into())
}

#[cfg(windows)]
pub(crate) fn standard_input() -> io::Result<File> {
    use std::os::windows::io::AsHandle as _;
    Ok(io::stdin().as_handle().try_clone_to_owned()?.into())
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn standard_input() -> io::Result<File> {
    Err(io::ErrorKind::Unsupported.into())
}

fn not_regular() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "not a regular file")
}

fn modified_ms(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_millis().min(i64::MAX as u128) as i64,
        Err(error) => -(error.duration().as_millis().min(i64::MAX as u128) as i64),
    }
}

#[cfg(unix)]
pub(crate) fn open_read(path: &Path) -> io::Result<File> {
    let (parent, name) = checked_parent(path)?;
    open_at(
        &parent,
        &name,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
    )
}

#[cfg(unix)]
pub(crate) fn read_link(path: &Path) -> io::Result<Vec<u8>> {
    use std::os::fd::AsRawFd as _;

    let (parent, name) = checked_parent(path)?;
    let mut bytes = vec![0; 4096];
    // SAFETY: The parent descriptor is live. Both buffers are valid for the call.
    let len = unsafe {
        libc::readlinkat(
            parent.as_raw_fd(),
            name.as_ptr(),
            bytes.as_mut_ptr().cast(),
            bytes.len(),
        )
    };
    if len < 0 {
        return Err(io::Error::last_os_error());
    }
    if len as usize >= bytes.len() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    bytes.truncate(len as usize);
    Ok(bytes)
}

#[cfg(not(unix))]
pub(crate) fn read_link(path: &Path) -> io::Result<Vec<u8>> {
    Ok(path.read_link()?.to_string_lossy().as_bytes().to_vec())
}

#[cfg(unix)]
fn checked_parent(path: &Path) -> io::Result<(File, std::ffi::CString)> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;
    use std::path::Component;

    let mut parts = path.components();
    if parts.next() != Some(Component::RootDir) {
        return Err(not_regular());
    }
    let Some(Component::Normal(name)) = parts.next_back() else {
        return Err(not_regular());
    };
    // Resolve from directory descriptors so a parent replaced by a link
    // after canonicalization cannot redirect inspection or open.
    let mut dir = open_root_dir()?;
    for part in parts {
        let Component::Normal(directory) = part else {
            return Err(not_regular());
        };
        let directory = CString::new(directory.as_bytes())?;
        dir = open_at(&dir, &directory, DIR_FLAGS).map_err(|error| {
            // A no-follow directory open can report ENOTDIR for a link.
            let is_link = error.raw_os_error() == Some(libc::ELOOP)
                || (error.kind() == io::ErrorKind::NotADirectory
                    && lstat_at(&dir, &directory)
                        .is_ok_and(|stat| stat.st_mode & libc::S_IFMT == libc::S_IFLNK));
            if is_link {
                not_regular()
            } else {
                error
            }
        })?;
    }
    Ok((dir, CString::new(name.as_bytes())?))
}

#[cfg(unix)]
fn open_root_dir() -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt as _;

    OpenOptions::new()
        .read(true)
        .custom_flags(DIR_FLAGS)
        .open("/")
}

#[cfg(unix)]
fn open_at(dir: &File, name: &std::ffi::CStr, flags: libc::c_int) -> io::Result<File> {
    use std::os::fd::{AsRawFd as _, FromRawFd as _};

    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

#[cfg(all(unix, target_os = "linux"))]
const DIR_FLAGS: libc::c_int =
    libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
#[cfg(target_os = "macos")]
const DIR_FLAGS: libc::c_int = libc::O_SEARCH | libc::O_NOFOLLOW | libc::O_CLOEXEC;
#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
const DIR_FLAGS: libc::c_int =
    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;

#[cfg(windows)]
pub(crate) fn open_read(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    no_follow(&mut options);
    let file = options.open(path)?;
    verify_final_path(&file, path)?;
    Ok(file)
}

#[cfg(windows)]
fn verify_final_path(file: &File, path: &Path) -> io::Result<()> {
    use std::ffi::OsString;
    use std::os::windows::{ffi::OsStringExt as _, io::AsRawHandle as _};
    use windows_sys::Win32::Storage::FileSystem::GetFinalPathNameByHandleW;

    let handle = file.as_raw_handle();
    let needed = unsafe { GetFinalPathNameByHandleW(handle, std::ptr::null_mut(), 0, 0) };
    if needed == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut resolved = vec![0u16; needed as usize];
    let written = unsafe { GetFinalPathNameByHandleW(handle, resolved.as_mut_ptr(), needed, 0) };
    if written == 0 || written >= needed {
        return Err(not_regular());
    }
    if Path::new(&OsString::from_wide(&resolved[..written as usize])) != path {
        return Err(not_regular());
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn open_read(_path: &Path) -> io::Result<File> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "file identity is unavailable",
    ))
}

pub(crate) fn open_log(path: &Path) -> io::Result<File> {
    open_append_log(path, false)
}

pub(crate) fn open_readable_log(path: &Path) -> io::Result<File> {
    open_append_log(path, true)
}

fn open_append_log(path: &Path, read: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(read).append(true).create(true);
    no_follow(&mut options);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    descriptor_facts(&file)?;
    Ok(file)
}

#[cfg(unix)]
fn no_follow(options: &mut OpenOptions) {
    use std::os::unix::fs::OpenOptionsExt as _;
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
}

#[cfg(windows)]
fn no_follow(options: &mut OpenOptions) {
    use std::os::windows::fs::OpenOptionsExt as _;
    options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
}

#[cfg(not(any(unix, windows)))]
fn no_follow(_options: &mut OpenOptions) {}

#[cfg(unix)]
fn lstat_at(parent: &File, name: &std::ffi::CStr) -> io::Result<libc::stat> {
    use std::mem::MaybeUninit;
    use std::os::fd::AsRawFd as _;

    let mut stat = MaybeUninit::<libc::stat>::uninit();
    // The parent descriptor and no-follow flag pin the lookup to the checked
    // directory without opening the file for data access.
    if unsafe {
        libc::fstatat(
            parent.as_raw_fd(),
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { stat.assume_init() })
}

pub(crate) fn is_missing_without_links(path: &Path) -> bool {
    matches!(lstat_components(path), Err(error) if error.kind() == io::ErrorKind::NotFound)
}

#[cfg(unix)]
fn lstat_components(path: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;
    use std::path::Component;

    let mut parts = path.components().peekable();
    if parts.next() != Some(Component::RootDir) {
        return Err(not_regular());
    }
    let mut parent = open_root_dir()?;
    while let Some(part) = parts.next() {
        let name = CString::new(part.as_os_str().as_bytes())?;
        let stat = lstat_at(&parent, &name)?;
        if stat.st_mode & libc::S_IFMT == libc::S_IFLNK {
            return Err(not_regular());
        }
        if parts.peek().is_some() {
            // Pin the parent for the next lstat without following a link
            // that might replace this directory after the check.
            parent = open_at(&parent, &name, DIR_FLAGS)?;
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn lstat_components(path: &Path) -> io::Result<()> {
    use std::path::{Component, PathBuf};

    if !path.is_absolute() {
        return Err(not_regular());
    }
    let mut prefix = PathBuf::new();
    for part in path.components() {
        prefix.push(part.as_os_str());
        if matches!(part, Component::Prefix(_)) {
            continue;
        }
        let metadata = prefix.symlink_metadata()?;
        if metadata.is_symlink() {
            return Err(not_regular());
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt as _;
            use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

            if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(not_regular());
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn inspect(path: &Path) -> io::Result<Facts> {
    let (parent, name) = checked_parent(path)?;
    regular_facts(lstat_at(&parent, &name)?)
}

#[cfg(unix)]
fn regular_facts(stat: libc::stat) -> io::Result<Facts> {
    if stat.st_mode & libc::S_IFMT != libc::S_IFREG {
        return Err(not_regular());
    }
    #[cfg(target_os = "netbsd")]
    let (ctime_nsec, mtime_nsec) = (stat.st_ctimensec, stat.st_mtimensec);
    #[cfg(not(target_os = "netbsd"))]
    let (ctime_nsec, mtime_nsec) = (stat.st_ctime_nsec, stat.st_mtime_nsec);
    let modified_ns = i128::from(stat.st_mtime) * 1_000_000_000 + i128::from(mtime_nsec);
    let max_ms = i128::from(i64::MAX);
    Ok(Facts {
        identity: FileIdentity {
            device: i128::from(stat.st_dev) as u64,
            inode: i128::from(stat.st_ino) as u64,
        },
        size: stat.st_size as u64,
        changed_ns: i128::from(stat.st_ctime) * 1_000_000_000 + i128::from(ctime_nsec),
        modified_ms: (modified_ns / 1_000_000).clamp(-max_ms, max_ms) as i64,
    })
}

#[cfg(unix)]
pub(crate) fn descriptor_facts(file: &File) -> io::Result<Facts> {
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(not_regular());
    }
    unix_facts(metadata)
}

pub(crate) fn directory_identity(path: &Path) -> Option<FileIdentity> {
    #[cfg(unix)]
    {
        let metadata = path.metadata().ok()?;
        if !metadata.is_dir() {
            return None;
        }
        Some(unix_facts(metadata).ok()?.identity)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

pub(crate) fn volume_path(path: &Path) -> std::path::PathBuf {
    #[cfg(target_os = "macos")]
    if let Ok(relative) = path.strip_prefix("/System/Volumes/Data") {
        let short = Path::new("/").join(relative);
        use std::os::unix::fs::MetadataExt as _;
        if let (Ok(original), Ok(candidate)) = (path.symlink_metadata(), short.symlink_metadata()) {
            if original.dev() == candidate.dev() && original.ino() == candidate.ino() {
                return short;
            }
        }
    }
    path.to_owned()
}

pub(crate) fn system_volume(path: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        path.starts_with("/System")
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        false
    }
}

pub(crate) fn volume_top(path: &Path) -> bool {
    #[cfg(target_os = "macos")]
    if path == Path::new("/System/Volumes/Data") {
        return true;
    }
    path.parent().is_none()
        || directory_identity(path).is_some_and(|id| Some(id) == directory_identity(Path::new("/")))
}

/// One non-following lookup for a previously checked metadata record.
/// Admission still reads the record through the checked parent.
pub(crate) fn record_facts(path: &Path) -> io::Result<Facts> {
    #[cfg(unix)]
    {
        let metadata = path.symlink_metadata()?;
        if !metadata.is_file() {
            return Err(not_regular());
        }
        unix_facts(metadata)
    }
    #[cfg(not(unix))]
    inspect(path)
}

pub(crate) fn directory_facts(path: &Path) -> io::Result<Facts> {
    #[cfg(unix)]
    {
        let metadata = path.symlink_metadata()?;
        if !metadata.is_dir() {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        unix_facts(metadata)
    }
    #[cfg(not(unix))]
    CheckedDirectory::open(path)?.stamp()
}

#[cfg(unix)]
fn unix_facts(metadata: std::fs::Metadata) -> io::Result<Facts> {
    use std::os::unix::fs::MetadataExt as _;
    Ok(Facts {
        identity: FileIdentity {
            device: metadata.dev(),
            inode: metadata.ino(),
        },
        size: metadata.len(),
        changed_ns: i128::from(metadata.ctime()) * 1_000_000_000
            + i128::from(metadata.ctime_nsec()),
        modified_ms: modified_ms(metadata.modified()?),
    })
}

#[cfg(windows)]
pub(crate) fn inspect(path: &Path) -> io::Result<Facts> {
    use std::os::windows::fs::OpenOptionsExt as _;
    use windows_sys::Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES;

    if !path.symlink_metadata()?.is_file() {
        return Err(not_regular());
    }
    // Windows exposes stable file identity and change time via an attribute
    // handle. Take no data-read access until the policy has judged the path.
    let mut options = OpenOptions::new();
    no_follow(&mut options);
    options.access_mode(FILE_READ_ATTRIBUTES);
    let file = options.open(path)?;
    verify_final_path(&file, path)?;
    descriptor_facts(&file)
}

#[cfg(windows)]
pub(crate) fn descriptor_facts(file: &File) -> io::Result<Facts> {
    use std::os::windows::{fs::MetadataExt as _, io::AsRawHandle as _};
    use windows_sys::Win32::Storage::FileSystem::{
        FileBasicInfo, GetFileInformationByHandle, GetFileInformationByHandleEx, GetFileType,
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_BASIC_INFO, FILE_TYPE_DISK,
    };

    let handle = file.as_raw_handle();
    if unsafe { GetFileType(handle) } != FILE_TYPE_DISK {
        return Err(not_regular());
    }
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(not_regular());
    }
    let mut identity = BY_HANDLE_FILE_INFORMATION::default();
    let mut basic = FILE_BASIC_INFO::default();
    if unsafe { GetFileInformationByHandle(handle, &mut identity) } == 0
        || unsafe {
            GetFileInformationByHandleEx(
                handle,
                FileBasicInfo,
                std::ptr::addr_of_mut!(basic).cast(),
                std::mem::size_of::<FILE_BASIC_INFO>() as u32,
            )
        } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(Facts {
        identity: FileIdentity {
            device: u64::from(identity.dwVolumeSerialNumber),
            inode: (u64::from(identity.nFileIndexHigh) << 32) | u64::from(identity.nFileIndexLow),
        },
        size: metadata.len(),
        changed_ns: i128::from(basic.ChangeTime) * 100,
        modified_ms: modified_ms(metadata.modified()?),
    })
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn inspect(_path: &Path) -> io::Result<Facts> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "file identity is unavailable",
    ))
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn descriptor_facts(_file: &File) -> io::Result<Facts> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "file identity is unavailable",
    ))
}

/// An absolute directory opened by walking no-follow descriptors.
pub(crate) struct CheckedDirectory {
    #[cfg(unix)]
    file: File,
    #[cfg(not(unix))]
    path: std::path::PathBuf,
}

impl CheckedDirectory {
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        #[cfg(unix)]
        {
            let (parent, name) = checked_parent(path)?;
            let file = open_at(&parent, &name, DIR_FLAGS | libc::O_DIRECTORY)?;
            Ok(Self { file })
        }
        #[cfg(not(unix))]
        {
            lstat_components(path)?;
            if path.symlink_metadata()?.is_dir() {
                Ok(Self {
                    path: path.to_owned(),
                })
            } else {
                Err(io::ErrorKind::NotADirectory.into())
            }
        }
    }

    pub(crate) fn entry_identity(&self, name: &std::ffi::OsStr) -> io::Result<FileIdentity> {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt as _;
            let name = std::ffi::CString::new(name.as_bytes())?;
            let stat = lstat_at(&self.file, &name)?;
            Ok(FileIdentity {
                device: i128::from(stat.st_dev) as u64,
                inode: i128::from(stat.st_ino) as u64,
            })
        }
        #[cfg(not(unix))]
        {
            let _ = name;
            Err(io::ErrorKind::Unsupported.into())
        }
    }

    pub(crate) fn entry(&self, name: &std::ffi::OsStr) -> io::Result<DirectoryEntry> {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt as _;
            let name = std::ffi::CString::new(name.as_bytes())?;
            let mode = lstat_at(&self.file, &name)?.st_mode & libc::S_IFMT;
            Ok(match mode {
                libc::S_IFDIR => DirectoryEntry::Folder,
                libc::S_IFREG => DirectoryEntry::File,
                libc::S_IFLNK => DirectoryEntry::Link,
                _ => DirectoryEntry::Other,
            })
        }
        #[cfg(not(unix))]
        {
            let kind = self.path.join(name).symlink_metadata()?.file_type();
            Ok(if kind.is_dir() {
                DirectoryEntry::Folder
            } else if kind.is_file() {
                DirectoryEntry::File
            } else if kind.is_symlink() {
                DirectoryEntry::Link
            } else {
                DirectoryEntry::Other
            })
        }
    }

    pub(crate) fn stamp(&self) -> io::Result<Facts> {
        #[cfg(unix)]
        {
            unix_facts(self.file.metadata()?)
        }
        #[cfg(not(unix))]
        {
            let metadata = self.path.symlink_metadata()?;
            Ok(Facts {
                identity: FileIdentity {
                    device: 0,
                    inode: 0,
                },
                size: metadata.len(),
                changed_ns: 0,
                modified_ms: modified_ms(metadata.modified()?),
            })
        }
    }

    pub(crate) fn child(&self, name: &std::ffi::OsStr) -> io::Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt as _;
            let name = std::ffi::CString::new(name.as_bytes())?;
            let file = open_at(&self.file, &name, DIR_FLAGS | libc::O_DIRECTORY)?;
            Ok(Self { file })
        }
        #[cfg(not(unix))]
        {
            Self::open(&self.path.join(name))
        }
    }

    pub(crate) fn file_facts(&self, name: &std::ffi::OsStr) -> io::Result<Facts> {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt as _;
            let name = std::ffi::CString::new(name.as_bytes())?;
            regular_facts(lstat_at(&self.file, &name)?)
        }
        #[cfg(not(unix))]
        {
            inspect(&self.path.join(name))
        }
    }

    /// Walk the opened directory even if its spelling was replaced later.
    pub(crate) fn names(&self) -> io::Result<DirectoryNames> {
        #[cfg(unix)]
        {
            use std::os::fd::{AsRawFd as _, IntoRawFd as _};
            let file = open_at(
                &self.file,
                c".",
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )?;
            // SAFETY: The descriptor is live and names a directory. On
            // success fdopendir owns it and closedir will close it.
            let dir = unsafe { libc::fdopendir(file.as_raw_fd()) };
            let dir = std::ptr::NonNull::new(dir).ok_or_else(io::Error::last_os_error)?;
            let _ = file.into_raw_fd();
            Ok(DirectoryNames(dir))
        }
        #[cfg(not(unix))]
        {
            lstat_components(&self.path)?;
            self.path.read_dir().map(DirectoryNames)
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DirectoryEntry {
    Folder,
    File,
    Link,
    Other,
}

#[cfg(unix)]
pub(crate) struct DirectoryNames(std::ptr::NonNull<libc::DIR>);

#[cfg(not(unix))]
pub(crate) struct DirectoryNames(std::fs::ReadDir);

impl Iterator for DirectoryNames {
    type Item = std::ffi::OsString;

    fn next(&mut self) -> Option<Self::Item> {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt as _;
            loop {
                // SAFETY: The directory stream is open and uniquely owned.
                // The name is copied before advancing the stream.
                let entry = unsafe { libc::readdir(self.0.as_ptr()).as_ref()? };
                let name = unsafe { std::ffi::CStr::from_ptr(entry.d_name.as_ptr()) }.to_bytes();
                if !matches!(name, b"." | b"..") {
                    return Some(std::ffi::OsStr::from_bytes(name).to_owned());
                }
            }
        }
        #[cfg(not(unix))]
        {
            self.0
                .find_map(|entry| entry.ok().map(|entry| entry.file_name()))
        }
    }
}

#[cfg(unix)]
impl Drop for DirectoryNames {
    fn drop(&mut self) {
        // SAFETY: This stream was acquired by fdopendir and is closed once.
        unsafe { libc::closedir(self.0.as_ptr()) };
    }
}
