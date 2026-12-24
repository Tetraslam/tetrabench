//! Copies through the container archive endpoints, streamed in both directions.
//!
//! Destinations are exact: a file lands at `dst`, a directory's contents merge into it.

use std::{
    fs, io,
    os::unix::fs::PermissionsExt,
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use bytes::{Buf, Bytes};
use futures_util::future::join_all;
use http_body_util::BodyExt;
use hyper::{Method, StatusCode};
use tokio::sync::mpsc;
use walkdir::WalkDir;

use super::api::{Api, full, has_status, streaming};

type Chunks = mpsc::Sender<io::Result<Bytes>>;

struct ChannelWriter(Chunks);

impl io::Write for ChannelWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0
            .blocking_send(Ok(Bytes::copy_from_slice(data)))
            .map_err(|_| io::ErrorKind::BrokenPipe)?;
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct ChannelReader {
    chunks: mpsc::Receiver<io::Result<Bytes>>,
    current: Bytes,
}

impl io::Read for ChannelReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.current.is_empty() {
            match self.chunks.blocking_recv() {
                Some(chunk) => self.current = chunk?,
                None => return Ok(0),
            }
        }
        let count = out.len().min(self.current.len());
        self.current.copy_to_slice(&mut out[..count]);
        Ok(count)
    }
}

fn archive_url(id: &str, path: &Path) -> Result<String> {
    let path = path.to_str().context("sandbox path is not UTF-8")?;
    Ok(format!(
        "/containers/{id}/archive?path={}",
        urlencoding::encode(path)
    ))
}

/// Absolute, normalized sandbox path. `..` is refused rather than guessed at.
fn sandbox_path(path: &str) -> Result<PathBuf> {
    ensure!(
        path.starts_with('/') && !path.contains('\0'),
        "sandbox path must be absolute: {path:?}"
    );
    let mut clean = PathBuf::from("/");
    for part in Path::new(path).components() {
        match part {
            Component::Normal(name) => clean.push(name),
            Component::ParentDir => bail!("sandbox path contains `..`: {path:?}"),
            _ => {}
        }
    }
    Ok(clean)
}

/// Creates world-writable directories, usable before the container starts.
pub(super) async fn make_dirs(api: &Api, id: &str, dirs: &[&str]) -> Result<()> {
    let mut tar = tar::Builder::new(Vec::new());
    for dir in dirs {
        let mut header = directory(0o777);
        tar.append_data(&mut header, dir.trim_start_matches('/'), io::empty())?;
    }
    put(api, id, Path::new("/"), full(tar.into_inner()?)).await
}

fn directory(mode: u32) -> tar::Header {
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Directory);
    header.set_mode(mode);
    header.set_size(0);
    header.set_uid(0);
    header.set_gid(0);
    header
}

async fn put(api: &Api, id: &str, dir: &Path, body: super::api::Body) -> Result<()> {
    // copyUIDGID hands the files to the container's configured user.
    let url = format!("{}&copyUIDGID=1", archive_url(id, dir)?);
    let response = api
        .send(Method::PUT, &url, "application/x-tar", body)
        .await?;
    response.into_body().collect().await?;
    Ok(())
}

pub(super) async fn copy_in(api: &Api, id: &str, src: &Path, dst: &str) -> Result<()> {
    let is_dir = fs::metadata(src)
        .with_context(|| format!("copy {}", src.display()))?
        .is_dir();
    let mut target = sandbox_path(dst)?;
    if !is_dir && dst.ends_with('/') {
        target.push(src.file_name().context("source has no file name")?);
    }
    ensure!(
        is_dir || target.file_name().is_some(),
        "invalid file target"
    );

    // Extract at the deepest directory that exists and carry the rest in the tar.
    // Existing directories are never listed, so their modes stay untouched.
    let mut base = if is_dir {
        target.clone()
    } else {
        target.parent().context("invalid file target")?.to_owned()
    };
    let wanted = base.clone();
    // Probed together: one at a time costs a round trip per missing level.
    let probes = wanted
        .ancestors()
        .filter(|dir| dir.parent().is_some())
        .map(|dir| async move {
            match api.call(Method::HEAD, &archive_url(id, dir)?, None).await {
                Ok(_) => Ok(true),
                Err(e) if has_status(&e, StatusCode::NOT_FOUND) => Ok(false),
                Err(e) => Err(e),
            }
        });
    for exists in join_all(probes).await {
        if exists? {
            break;
        }
        base.pop();
    }
    let mut missing = Vec::new();
    let mut prefix = PathBuf::new();
    for part in wanted.strip_prefix(&base)?.components() {
        prefix.push(part);
        missing.push(prefix.clone());
    }

    let (tx, rx) = mpsc::channel(16);
    let src = src.to_owned();
    let name = target.file_name().map(PathBuf::from);
    let pack = tokio::task::spawn_blocking(move || {
        let result = pack(&src, is_dir, &missing, &prefix, name, tx.clone());
        if result.is_err() {
            // Abort the upload instead of ending it as a valid short body.
            let _ = tx.blocking_send(Err(io::ErrorKind::InvalidData.into()));
        }
        result
    });
    let body = streaming(futures_util::stream::unfold(rx, |mut rx| async {
        rx.recv().await.map(|item| (item, rx))
    }));
    let sent = put(api, id, &base, body).await;
    match (sent, pack.await?) {
        (Ok(()), packed) => packed,
        // The daemon hung up first, so its reason is the useful one.
        (Err(e), Err(p)) if !is_broken_pipe(&p) => Err(p.context(e)),
        (Err(e), _) => Err(e.context("copy into sandbox")),
    }
}

fn is_broken_pipe(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<io::Error>()
        .is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe)
}

fn pack(
    src: &Path,
    is_dir: bool,
    missing: &[PathBuf],
    prefix: &Path,
    name: Option<PathBuf>,
    tx: Chunks,
) -> Result<()> {
    let mut tar = tar::Builder::new(io::BufWriter::with_capacity(64 * 1024, ChannelWriter(tx)));
    for dir in missing {
        tar.append_data(&mut directory(0o755), dir, io::empty())?;
    }
    if !is_dir {
        let name = prefix.join(name.context("invalid file target")?);
        append_file(&mut tar, src, &name)?;
    } else {
        for entry in WalkDir::new(src).min_depth(1).sort_by_file_name() {
            let entry = entry?;
            let path = prefix.join(entry.path().strip_prefix(src)?);
            let kind = entry.file_type();
            if kind.is_file() {
                append_file(&mut tar, entry.path(), &path)?;
                continue;
            }
            let mut header = tar::Header::new_gnu();
            header.set_metadata(&entry.metadata()?);
            header.set_uid(0);
            header.set_gid(0);
            header.set_size(0);
            if kind.is_dir() {
                tar.append_data(&mut header, &path, io::empty())?;
            } else if kind.is_symlink() {
                tar.append_link(&mut header, &path, fs::read_link(entry.path())?)?;
            } else {
                bail!("cannot copy special file {}", entry.path().display());
            }
        }
    }
    io::Write::flush(&mut tar.into_inner()?)?;
    Ok(())
}

fn append_file<W: io::Write>(tar: &mut tar::Builder<W>, src: &Path, name: &Path) -> Result<()> {
    use io::Read;
    let file = fs::File::open(src).with_context(|| format!("open {}", src.display()))?;
    let meta = file.metadata()?;
    ensure!(meta.is_file(), "not a regular file: {}", src.display());
    let mut header = tar::Header::new_gnu();
    header.set_metadata(&meta);
    header.set_uid(0);
    header.set_gid(0);
    // Bounded so a file growing underneath cannot corrupt the archive.
    tar.append_data(&mut header, name, file.take(meta.len()))?;
    Ok(())
}

pub(super) async fn copy_out(api: &Api, id: &str, src: &str, dst: &Path) -> Result<()> {
    let url = archive_url(id, &sandbox_path(src)?)?;
    let response = api
        .send(Method::GET, &url, "application/json", full(Vec::new()))
        .await
        .with_context(|| format!("copy {src} out of sandbox"))?;
    let mut body = response.into_body();
    let (tx, rx) = mpsc::channel(16);
    let dst = dst.to_owned();
    let unpack = tokio::task::spawn_blocking(move || unpack(rx, &dst));
    while let Some(frame) = body.frame().await {
        let item = frame
            .map_err(io::Error::other)
            .map(|f| f.into_data().unwrap_or_default());
        let failed = item.is_err();
        if tx.send(item).await.is_err() || failed {
            break;
        }
    }
    drop(tx);
    unpack.await?
}

/// Sandbox output is untrusted: it is unpacked in a private directory, where
/// `tar` refuses to escape, then moved into place without following links.
fn unpack(chunks: mpsc::Receiver<io::Result<Bytes>>, dst: &Path) -> Result<()> {
    let parent = dst.parent().context("invalid copy destination")?;
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    fs::create_dir_all(parent)?;
    let staging = tempfile::Builder::new()
        .prefix(".tb-copy-")
        .tempdir_in(parent)?;
    let mut reader = ChannelReader {
        chunks,
        current: Bytes::new(),
    };
    tar::Archive::new(&mut reader).unpack(staging.path())?;
    // Consume the trailer so a truncated transfer surfaces as an error.
    io::copy(&mut reader, &mut io::sink())?;

    let mut roots = fs::read_dir(staging.path())?;
    let root = roots
        .next()
        .context("sandbox returned an empty archive")??;
    ensure!(roots.next().is_none(), "sandbox archive has several roots");
    ensure!(
        !root.file_type()?.is_symlink(),
        "refusing to copy a symlink out of the sandbox"
    );
    merge(&root.path(), dst)
}

fn merge(src: &Path, dst: &Path) -> Result<()> {
    let source = fs::symlink_metadata(src)?;
    if source.is_dir() {
        // Read-only directories could be neither moved nor cleaned up.
        let mode = source.permissions().mode() | 0o700;
        fs::set_permissions(src, fs::Permissions::from_mode(mode))?;
    }
    match fs::symlink_metadata(dst) {
        Ok(existing) if existing.is_dir() && source.is_dir() => {
            for entry in fs::read_dir(src)? {
                let entry = entry?;
                merge(&entry.path(), &dst.join(entry.file_name()))?;
            }
            return Ok(());
        }
        Ok(existing) if existing.is_dir() => {
            bail!("{} is a directory", dst.display())
        }
        Ok(_) => fs::remove_file(dst)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    fs::rename(src, dst).with_context(|| format!("write {}", dst.display()))
}
