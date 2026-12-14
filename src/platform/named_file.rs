//! Inspect and open a regular file without following a final link.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
    let mut options = OpenOptions::new();
    options.append(true).create(true);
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
    let stat = lstat_at(&parent, &name)?;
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
    unix_facts(file.metadata()?)
}

#[cfg(unix)]
fn unix_facts(metadata: std::fs::Metadata) -> io::Result<Facts> {
    use std::os::unix::fs::MetadataExt as _;
    if !metadata.is_file() {
        return Err(not_regular());
    }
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
