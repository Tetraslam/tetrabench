//! Inline redraw: never switch screens or leave raw mode active during launch.
use std::io::{self, Write};

pub struct Terminal {
    saved: libc::termios,
    lines: usize,
}

#[derive(Debug, PartialEq)]
pub enum Key {
    Cancel,
    Enter,
    Up,
    Down,
    Left,
    Right,
    Backspace,
    Char(char),
    Other,
}

impl Terminal {
    pub fn open() -> io::Result<Self> {
        // SAFETY: fd 0 is the checked terminal; tcgetattr fills the entire struct on success.
        let mut saved = std::mem::MaybeUninit::uninit();
        let saved = unsafe {
            if libc::tcgetattr(0, saved.as_mut_ptr()) < 0 {
                return Err(io::Error::last_os_error());
            }
            saved.assume_init()
        };
        let mut raw = saved;
        // Keep output processing. Read Ctrl-C as a key so cancellation unwinds normally.
        raw.c_lflag &= !(libc::ECHO | libc::ICANON | libc::IEXTEN | libc::ISIG);
        raw.c_iflag &= !(libc::IXON | libc::ICRNL);
        raw.c_cc[libc::VMIN] = 1;
        raw.c_cc[libc::VTIME] = 0;
        set(&raw)?;
        Ok(Self { saved, lines: 0 })
    }
    fn clear(&self, out: &mut impl Write) -> io::Result<()> {
        if self.lines > 1 {
            write!(out, "\x1b[{}A", self.lines - 1)?;
        }
        write!(out, "\r\x1b[J")
    }
    pub fn draw(&mut self, lines: &[String], cursor: usize) -> io::Result<()> {
        let (w, h) = crate::terminal_size();
        let mut out = io::stdout().lock();
        self.clear(&mut out)?;
        let start = (cursor + 1).saturating_sub(h);
        self.lines = 0;
        for (i, line) in lines.iter().enumerate().skip(start).take(h) {
            if self.lines > 0 {
                writeln!(out)?;
            }
            self.lines += 1;
            let text = crate::credentials().text(line);
            let text: String = text
                .chars()
                .filter(|c| !c.is_control())
                .take(w.saturating_sub(1))
                .collect();
            if i == cursor {
                write!(out, "\x1b[7m{text}\x1b[0m")?;
            } else {
                write!(out, "{text}")?;
            }
        }
        out.flush()
    }
}
fn set(mode: &libc::termios) -> io::Result<()> {
    loop {
        // SAFETY: mode is a valid termios originally read from this descriptor.
        if unsafe { libc::tcsetattr(0, libc::TCSANOW, mode) } == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}
impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = set(&self.saved);
        let mut out = io::stdout().lock();
        let _ = self.clear(&mut out);
        let _ = out.write_all(b"\x1b[0m");
        let _ = out.flush();
    }
}

fn byte() -> io::Result<u8> {
    let mut b = 0u8;
    // SAFETY: one writable byte. Avoid buffered read-ahead before polling for ESC sequences.
    match unsafe { libc::read(0, (&mut b as *mut u8).cast(), 1) } {
        1 => Ok(b),
        0 => Ok(4),
        _ => Err(io::Error::last_os_error()),
    }
}
fn continuation() -> io::Result<Option<u8>> {
    let mut fd = libc::pollfd {
        fd: 0,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: exactly one pollfd is supplied.
    match unsafe { libc::poll(&mut fd, 1, 40) } {
        0 => Ok(None),
        1 => byte().map(Some),
        _ => Err(io::Error::last_os_error()),
    }
}
pub fn key() -> io::Result<Key> {
    use Key::*;
    Ok(match byte()? {
        3 | 4 => Cancel,
        10 | 13 => Enter,
        16 => Up,
        14 | 9 => Down,
        8 | 127 => Backspace,
        27 => {
            if !matches!(continuation()?, Some(b'[' | b'O')) {
                return Ok(Cancel);
            }
            match continuation()? {
                Some(b'A') => Up,
                Some(b'B') => Down,
                Some(b'C') => Right,
                Some(b'D') => Left,
                Some(3) | None => Cancel,
                _ => Other,
            }
        }
        b @ 32..=126 => Char(char::from(b)),
        b @ 194..=244 => {
            let mut bytes = [b; 4];
            let len = b.leading_ones() as usize;
            for part in &mut bytes[1..len] {
                match continuation()? {
                    Some(3 | 4 | 27) => return Ok(Cancel),
                    Some(c) => *part = c,
                    None => return Ok(Other),
                }
            }
            std::str::from_utf8(&bytes[..len])
                .ok()
                .and_then(|s| s.chars().next())
                .map_or(Other, Char)
        }
        _ => Other,
    })
}
