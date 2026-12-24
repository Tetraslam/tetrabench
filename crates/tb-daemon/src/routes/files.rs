//! Reads trial artifacts without following symlinks or blocking an async worker.

use super::http::{ApiError, ApiResult};
use axum::{
    body::Body,
    http::header,
    response::{IntoResponse, Response},
};
use futures_util::Stream;
use std::{
    fs::{self, File},
    io::{self, ErrorKind, Seek, SeekFrom},
    os::unix::fs::{FileExt, MetadataExt},
    path::Path,
};
use tb_core::StoreError;
use tokio::io::AsyncReadExt;

const CHUNK: usize = 64 * 1024;

/// Opens a regular file somewhere below `root`, or returns `None` if it does not exist.
pub fn open(root: &Path, path: &Path) -> ApiResult<Option<File>> {
    let unsafe_path = || StoreError::UnsafePath(path.to_path_buf());
    let relative = path.strip_prefix(root).map_err(|_| unsafe_path())?;
    let mut at = root.to_path_buf();
    let mut found = None;
    for part in relative.components() {
        at.push(part);
        match fs::symlink_metadata(&at) {
            Ok(metadata) if metadata.is_dir() || at == path => found = Some(metadata),
            Ok(_) => return Err(unsafe_path().into()),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        }
    }
    // Checked before opening, because opening a FIFO would block.
    let expected = found
        .filter(fs::Metadata::is_file)
        .ok_or_else(unsafe_path)?;
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    // An atomic rename may swap in a newer file, which is fine unless it is a link.
    let opened = file.metadata()?;
    if (opened.dev(), opened.ino()) != (expected.dev(), expected.ino()) {
        let now = fs::symlink_metadata(path)?;
        if !now.is_file() || (opened.dev(), opened.ino()) != (now.dev(), now.ino()) {
            return Err(ApiError::from(unsafe_path()));
        }
    }
    Ok(Some(file))
}

/// A file positioned at the first byte to send.
pub struct Text {
    file: File,
    len: u64,
}

impl Text {
    /// All of `file`, or its last `tail` lines.
    pub fn new(mut file: File, tail: Option<usize>) -> io::Result<Self> {
        let end = file.metadata()?.len();
        let start = match tail {
            Some(lines) => tail_offset(&file, end, lines)?,
            None => 0,
        };
        file.seek(SeekFrom::Start(start))?;
        Ok(Self {
            file,
            len: end - start,
        })
    }
}

impl IntoResponse for Text {
    fn into_response(self) -> Response {
        let headers = [
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ];
        (headers, Body::from_stream(self.stream())).into_response()
    }
}

impl Text {
    /// Agents print arbitrary bytes, so invalid UTF-8 is replaced.
    fn stream(self) -> impl Stream<Item = io::Result<String>> {
        // Bounded by the length seen at open, or a busy live log might never end.
        let mut file = tokio::fs::File::from_std(self.file).take(self.len);
        async_stream::try_stream! {
            let mut pending = Vec::with_capacity(CHUNK);
            loop {
                pending.reserve(CHUNK);
                let read = file.read_buf(&mut pending).await?;
                let text = take_text(&mut pending, read == 0);
                if !text.is_empty() {
                    yield text;
                }
                if read == 0 {
                    break;
                }
            }
        }
    }
}

/// Where the last `lines` lines start. A final newline ends the last line.
fn tail_offset(file: &File, end: u64, lines: usize) -> io::Result<u64> {
    if lines == 0 || end == 0 {
        return Ok(end);
    }
    let mut last = [0];
    file.read_exact_at(&mut last, end - 1)?;
    let mut left = lines.saturating_add(usize::from(last == *b"\n"));
    let mut buffer = vec![0; CHUNK];
    let mut at = end;
    while at > 0 {
        let size = at.min(CHUNK as u64) as usize;
        at -= size as u64;
        let chunk = &mut buffer[..size];
        file.read_exact_at(chunk, at)?;
        for (index, _) in chunk.iter().enumerate().rev().filter(|(_, b)| **b == b'\n') {
            left -= 1;
            if left == 0 {
                return Ok(at + index as u64 + 1);
            }
        }
    }
    Ok(0)
}

/// Decodes `pending`, keeping back a character that the next chunk may complete.
fn take_text(pending: &mut Vec<u8>, last: bool) -> String {
    let len = pending.len();
    let split = (1..=len.min(3)).find(|back| {
        std::str::from_utf8(&pending[len - back..])
            .is_err_and(|error| error.valid_up_to() == 0 && error.error_len().is_none())
    });
    let cut = len - split.filter(|_| !last).unwrap_or(0);
    let text = String::from_utf8_lossy(&pending[..cut]).into_owned();
    pending.drain(..cut);
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn tails_whole_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log");
        let tail = |text: &str, lines| {
            fs::write(&path, text).unwrap();
            let file = File::open(&path).unwrap();
            let start = tail_offset(&file, text.len() as u64, lines).unwrap();
            text[start as usize..].to_owned()
        };
        assert_eq!(tail("a\nb\nc\n", 2), "b\nc\n");
        assert_eq!(tail("a\nb\nc", 2), "b\nc");
        assert_eq!(tail("a\nb\n", 9), "a\nb\n");
        assert_eq!(tail("a\n", usize::MAX), "a\n");
        assert_eq!(tail("a\n\n", 1), "\n");
        assert_eq!(tail("a\n", 0), "");
        assert_eq!(tail("", 3), "");
        let long = format!("x\n{}\nend\n", "y".repeat(3 * CHUNK));
        assert_eq!(tail(&long, 2), long[2..]);
    }

    #[test]
    fn characters_survive_chunking() {
        let input = "aé漢🦀".as_bytes();
        for size in 1..=input.len() {
            let (mut pending, mut out) = (vec![], String::new());
            for chunk in input.chunks(size) {
                pending.extend_from_slice(chunk);
                out += &take_text(&mut pending, false);
            }
            out += &take_text(&mut pending, true);
            assert_eq!(out, "aé漢🦀", "chunks of {size}");
        }
        assert_eq!(
            take_text(&mut b"a\xffb\xf0".to_vec(), true),
            "a\u{fffd}b\u{fffd}"
        );
    }

    #[test]
    fn links_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("runs");
        fs::create_dir_all(root.join("r/trials")).unwrap();
        fs::write(dir.path().join("secret"), "s").unwrap();
        fs::write(root.join("r/ok"), "fine").unwrap();
        symlink("../../secret", root.join("r/link")).unwrap();
        symlink(dir.path(), root.join("r/dir")).unwrap();
        assert!(open(&root, &root.join("r/ok")).unwrap().is_some());
        assert!(open(&root, &root.join("r/none/x")).unwrap().is_none());
        for bad in ["r/link", "r/dir/secret", "r/trials", "r/ok/x"] {
            assert!(open(&root, &root.join(bad)).is_err(), "{bad}");
        }
        assert!(open(&root, &dir.path().join("secret")).is_err());
    }
}
