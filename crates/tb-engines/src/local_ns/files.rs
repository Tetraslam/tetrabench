//! Reflink copies, and path resolution that cannot leave the sandbox root even while
//! a process inside is swapping symlinks.

use std::ffi::{CString, OsStr};
use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io::{self, ErrorKind};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{
    DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt, symlink,
};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};

use super::child::open_in_root;

const MAX_DEPTH: usize = 256;

#[derive(Clone, Copy, PartialEq)]
pub enum Links {
    Keep,
    /// Skip links that could point outside the copied tree: whoever reads the copy
    /// would follow them on the host.
    Contained,
}

pub fn cstring(value: impl AsRef<OsStr>) -> Result<CString> {
    CString::new(value.as_ref().as_bytes()).context("path or argument contains a NUL byte")
}

/// Path of an open descriptor. Joining one name keeps the lookup inside that directory.
fn fd_path(file: &File) -> PathBuf {
    format!("/proc/self/fd/{}", file.as_raw_fd()).into()
}

pub fn open_dir(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
}

/// Opens `path` with `root` as `/`. Returns an `O_PATH` descriptor.
pub fn resolve(root: &File, path: &Path) -> io::Result<File> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    for _ in 0..64 {
        let fd = open_in_root(root.as_raw_fd(), &path, libc::O_PATH | libc::O_CLOEXEC);
        if fd >= 0 {
            return Ok(unsafe { File::from_raw_fd(fd) });
        }
        let error = io::Error::last_os_error();
        // A concurrent rename made the kernel unsure the lookup stayed inside.
        if error.raw_os_error() != Some(libc::EAGAIN) {
            return Err(error);
        }
    }
    Err(io::Error::from_raw_os_error(libc::EAGAIN))
}

/// Absolute path of `file` as seen from inside `root`.
pub fn inside_path(root: &Path, file: &File) -> Result<PathBuf> {
    let real = fs::read_link(fd_path(file))?;
    let relative = real
        .strip_prefix(root)
        .context("path left the sandbox root")?;
    Ok(Path::new("/").join(relative))
}

pub fn make_dirs(root: &File, path: &Path) -> Result<File> {
    let mut current = root.try_clone()?;
    let mut prefix = PathBuf::from("/");
    for part in path.components() {
        match part {
            Component::RootDir | Component::CurDir => continue,
            Component::Normal(name) => {
                prefix.push(name);
                current = match resolve(root, &prefix) {
                    Err(error) if error.kind() == ErrorKind::NotFound => {
                        create_dir(&fd_path(&current).join(name), 0o755)?;
                        resolve(root, &prefix)
                    }
                    other => other,
                }
                .with_context(|| format!("cannot open {}", prefix.display()))?;
                ensure!(
                    current.metadata()?.is_dir(),
                    "{} is not a directory",
                    prefix.display()
                );
            }
            _ => bail!("`..` is not allowed in {}", path.display()),
        }
    }
    Ok(current)
}

fn create_dir(path: &Path, mode: u32) -> io::Result<()> {
    match DirBuilder::new().mode(mode).create(path) {
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(()),
        other => other,
    }
}

pub fn make_file(root: &File, path: &Path) -> Result<()> {
    let name = path.file_name().context("path has no file name")?;
    let parent = make_dirs(root, path.parent().unwrap_or(Path::new("/")))?;
    let target = fd_path(&parent).join(name);
    match OpenOptions::new().write(true).create_new(true).open(target) {
        Err(error) if error.kind() != ErrorKind::AlreadyExists => Err(error.into()),
        _ => Ok(()),
    }
}

/// Copies a file into the directory `parent`, replacing any file or link there.
pub fn copy_file_into(source: &File, parent: &File, name: &OsStr) -> Result<()> {
    copy_file(source, &fd_path(parent).join(name))
}

pub fn copy_file(source: &File, target: &Path) -> Result<()> {
    let metadata = source.metadata()?;
    ensure!(metadata.is_file(), "not a regular file");
    match fs::remove_file(target) {
        Err(error) if error.kind() != ErrorKind::NotFound => return Err(error.into()),
        _ => {}
    }
    let mut copy = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(target)?;
    let cloned =
        unsafe { libc::ioctl(copy.as_raw_fd(), libc::FICLONE as _, source.as_raw_fd()) } == 0;
    if !cloned {
        io::copy(&mut &*source, &mut copy)?;
    }
    copy.set_permissions(Permissions::from_mode(metadata.mode() & 0o777))?;
    copy.set_modified(metadata.modified()?)?;
    Ok(())
}

/// Reopens an `O_PATH` descriptor for reading, without blocking on a FIFO.
pub fn reopen(file: &File) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(fd_path(file))
}

/// Merges the contents of `source` into `target`. Checks `stopped` between entries.
pub fn copy_dir(
    source: &File,
    target: &File,
    links: Links,
    stopped: &dyn Fn() -> bool,
) -> Result<()> {
    copy_entries(source, target, links, stopped, 0)
}

fn copy_entries(
    source: &File,
    target: &File,
    links: Links,
    stopped: &dyn Fn() -> bool,
    depth: usize,
) -> Result<()> {
    ensure!(depth < MAX_DEPTH, "directory tree is too deep");
    let (from, to) = (fd_path(source), fd_path(target));
    for entry in fs::read_dir(&from)? {
        ensure!(!stopped(), "sandbox was cancelled");
        let entry = entry?;
        let name = entry.file_name();
        let (source, target) = (from.join(&name), to.join(&name));
        let kind = entry.file_type()?;
        let copied = if kind.is_dir() {
            copy_subdir(&source, &target, links, stopped, depth)
        } else if kind.is_symlink() {
            copy_link(&source, &target, links, depth)
        } else if kind.is_file() {
            OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(&source)
                .map_err(Into::into)
                .and_then(|file| copy_file(&file, &target))
        } else {
            tracing::warn!(?name, socket = kind.is_socket(), "skipped special file");
            Ok(())
        };
        copied.with_context(|| format!("cannot copy {}", Path::new(&name).display()))?;
    }
    Ok(())
}

fn copy_subdir(
    source: &Path,
    target: &Path,
    links: Links,
    stopped: &dyn Fn() -> bool,
    depth: usize,
) -> Result<()> {
    let source = open_dir(source)?;
    create_dir(target, 0o700)?;
    let target = open_dir(target)?;
    copy_entries(&source, &target, links, stopped, depth + 1)?;
    let metadata = source.metadata()?;
    target.set_permissions(Permissions::from_mode(metadata.mode() & 0o1777))?;
    target.set_modified(metadata.modified()?)?;
    Ok(())
}

fn copy_link(source: &Path, target: &Path, links: Links, depth: usize) -> Result<()> {
    let link = fs::read_link(source)?;
    if links == Links::Contained && !is_contained(&link, depth) {
        tracing::warn!(link = %link.display(), "skipped symlink that leaves the copied tree");
        return Ok(());
    }
    match fs::remove_file(target) {
        Err(error) if error.kind() != ErrorKind::NotFound => return Err(error.into()),
        _ => {}
    }
    Ok(symlink(link, target)?)
}

/// `..` may only lead: after a name it could step out through another symlink.
fn is_contained(link: &Path, depth: usize) -> bool {
    let climbs = link
        .components()
        .take_while(|part| *part == Component::ParentDir)
        .count();
    climbs <= depth
        && link
            .components()
            .skip(climbs)
            .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
}

/// Removes a tree even when the sandbox left directories without write permission.
pub fn remove_tree(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(_) => {
            unlock(path)?;
            fs::remove_dir_all(path)
        }
        Ok(()) => Ok(()),
    }
}

fn unlock(dir: &Path) -> io::Result<()> {
    fs::set_permissions(dir, Permissions::from_mode(0o700))?;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            unlock(&entry.path())?;
        }
    }
    Ok(())
}
