//! The terminal: raw mode, keys, size, and pictures by the Kitty graphics protocol.
use base64::Engine;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Key {
    Char(char),
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    PageUp,
    PageDown,
    Esc,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Size {
    pub cols: u32,
    pub rows: u32,
    /// Of a cell, in pixels.
    pub cw: f64,
    pub ch: f64,
}

impl Size {
    /// Pixels available above `spare` rows.
    pub fn area(&self, spare: u32) -> (f64, f64) {
        (self.cols as f64 * self.cw, self.rows.saturating_sub(spare).max(1) as f64 * self.ch)
    }
}

/// The terminal has asked us to go, or changed size.
pub static QUIT: AtomicBool = AtomicBool::new(false);
pub static RESIZED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(n: libc::c_int) {
    if n == libc::SIGWINCH { &RESIZED } else { &QUIT }.store(true, Relaxed);
}

/// Pixels in a file in memory. The terminal removes it once read; we do if it never gets there.
pub struct Shared(PathBuf);

impl Shared {
    pub fn path(&self) -> &std::path::Path {
        &self.0
    }

    pub fn create() -> io::Result<(Shared, File)> {
        use std::os::unix::fs::OpenOptionsExt;
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let dir = if std::path::Path::new("/dev/shm").is_dir() { "/dev/shm".into() } else { std::env::temp_dir() };
        // Terminals only delete files with this in their name.
        let name = format!("tty-graphics-protocol-rutty-view-{}-{}", std::process::id(), COUNT.fetch_add(1, Relaxed));
        let path = dir.join(name);
        let file = File::options().write(true).read(true).create_new(true).mode(0o600).open(&path)?;
        Ok((Shared(path), file))
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Medium {
    File,
    /// Inside the escape sequence, for a terminal on another machine.
    Direct,
}

pub struct Tty {
    file: File,
    saved: libc::termios,
    medium: Medium,
    input: Vec<u8>,
    /// Sent, and maybe not read by the terminal yet.
    sent: Vec<Shared>,
    full: bool,
}

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;

impl Tty {
    pub fn open() -> Result<Tty, String> {
        let file = File::options().read(true).write(true).open("/dev/tty").map_err(|_| "this needs a terminal")?;
        let mut saved: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(file.as_raw_fd(), &mut saved) } != 0 {
            return Err("this needs a terminal".into());
        }
        let mut raw = saved;
        unsafe {
            libc::cfmakeraw(&mut raw);
            raw.c_oflag = saved.c_oflag; // so \n still starts a line
            libc::tcsetattr(file.as_raw_fd(), libc::TCSANOW, &raw);
            for n in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGWINCH] {
                let mut a: libc::sigaction = std::mem::zeroed();
                a.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as usize;
                libc::sigaction(n, &a, std::ptr::null_mut());
            }
        }
        let mut t = Tty { file, saved, medium: Medium::File, input: vec![], sent: vec![], full: false };
        t.probe()?;
        Ok(t)
    }

    /// Ask for a pixel to be taken both ways, then something every terminal answers.
    fn probe(&mut self) -> Result<(), String> {
        let (shared, mut f) = Shared::create().map_err(|e| e.to_string())?;
        f.write_all(&[0; 3]).map_err(|e| e.to_string())?;
        let name = B64.encode(shared.0.as_os_str().as_encoded_bytes());
        self.write(&format!(
            "\x1b_Ga=q,i=31,s=1,v=1,f=24,t=t;{name}\x1b\\\x1b_Ga=q,i=32,s=1,v=1,f=24,t=d;AAAA\x1b\\\x1b[c"
        ));
        let end = Instant::now() + Duration::from_secs(2);
        let mut got = vec![];
        while !is_attributes(&got) && Instant::now() < end && !QUIT.load(Relaxed) {
            if self.wait(end - Instant::now()) {
                let mut b = [0; 1024];
                let n = self.file.read(&mut b).unwrap_or(0);
                got.extend_from_slice(&b[..n]);
            }
        }
        let has = |s: &[u8]| got.windows(s.len()).any(|w| w == s);
        self.medium = match (has(b"i=31;OK"), has(b"i=32;OK")) {
            (true, _) => Medium::File,
            (_, true) => Medium::Direct,
            _ => return Err("this terminal does not show pictures (it lacks the Kitty graphics protocol)".into()),
        };
        Ok(())
    }

    pub fn write(&mut self, s: &str) {
        // A terminal that is gone also sends SIGHUP, so there is nothing to add here.
        let _ = self.file.write_all(s.as_bytes());
    }

    pub fn size(&self) -> Size {
        let mut w: libc::winsize = unsafe { std::mem::zeroed() };
        unsafe { libc::ioctl(self.file.as_raw_fd(), libc::TIOCGWINSZ, &mut w) };
        let (cols, rows) = (if w.ws_col == 0 { 80 } else { w.ws_col as u32 }, if w.ws_row == 0 { 24 } else { w.ws_row as u32 });
        let known = w.ws_xpixel > 0 && w.ws_ypixel > 0;
        let (cw, ch) = if known { (w.ws_xpixel as f64 / cols as f64, w.ws_ypixel as f64 / rows as f64) } else { (10.0, 20.0) };
        Size { cols, rows, cw, ch }
    }

    /// Use the whole window, and put back what was there when done.
    pub fn full_screen(&mut self, on: bool) {
        if on != self.full {
            self.full = on;
            self.write(if on { "\x1b[?1049h\x1b[?25l\x1b[2J" } else { "\x1b_Ga=d,d=I,i=1,q=2\x1b\\\x1b[?25h\x1b[?1049l" });
        }
    }

    fn wait(&self, timeout: Duration) -> bool {
        // poll() does not take /dev/tty on a Mac.
        #[cfg(target_os = "macos")]
        unsafe {
            let fd = self.file.as_raw_fd();
            let mut set: libc::fd_set = std::mem::zeroed();
            libc::FD_SET(fd, &mut set);
            let mut t = libc::timeval { tv_sec: timeout.as_secs() as _, tv_usec: timeout.subsec_micros() as _ };
            libc::select(fd + 1, &mut set, std::ptr::null_mut(), std::ptr::null_mut(), &mut t) > 0
        }
        #[cfg(not(target_os = "macos"))]
        {
            let mut p = libc::pollfd { fd: self.file.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            let t = libc::timespec { tv_sec: timeout.as_secs() as _, tv_nsec: timeout.subsec_nanos() as _ };
            unsafe { libc::ppoll(&mut p, 1, &t, std::ptr::null()) > 0 }
        }
    }

    /// Keys pressed, waiting up to `timeout` for the first.
    pub fn keys(&mut self, timeout: Duration) -> Vec<Key> {
        if self.wait(timeout) {
            let mut b = [0; 1024];
            match self.file.read(&mut b) {
                Ok(n) if n > 0 => self.input.extend_from_slice(&b[..n]),
                _ => QUIT.store(true, Relaxed),
            }
            // An escape sequence can arrive in two parts; a lone Esc is a key.
            if self.input.last() == Some(&0x1b) && self.wait(Duration::from_millis(20)) {
                let n = self.file.read(&mut b).unwrap_or(0);
                self.input.extend_from_slice(&b[..n]);
            }
        }
        parse_keys(&mut self.input)
    }

    /// How many pictures the terminal has yet to read.
    pub fn behind(&mut self) -> usize {
        self.sent.retain(|s| s.0.exists());
        self.sent.len()
    }

    /// `keys` are more protocol keys, with a leading comma. `rgba` or else RGB.
    pub fn send(&mut self, pixels: Shared, (w, h): (u32, u32), rgba: bool, keys: &str) -> io::Result<()> {
        let bytes = w as usize * h as usize * if rgba { 4 } else { 3 };
        let format = if rgba { 32 } else { 24 };
        if self.medium == Medium::File {
            let name = B64.encode(pixels.0.as_os_str().as_encoded_bytes());
            self.write(&format!("\x1b_Ga=T,q=2,t=t,f={format},s={w},v={h},S={bytes}{keys};{name}\x1b\\"));
            self.sent.push(pixels);
            return Ok(());
        }
        let data = miniz_oxide::deflate::compress_to_vec_zlib(&std::fs::read(&pixels.0)?, 1);
        let text = B64.encode(data);
        let mut out = String::with_capacity(text.len() + text.len() / 400 + 100);
        let mut chunks = text.as_bytes().chunks(4096).peekable();
        let mut head = format!("a=T,q=2,t=d,o=z,f={format},s={w},v={h}{keys},");
        while let Some(c) = chunks.next() {
            let more = chunks.peek().is_some() as u8;
            out += &format!("\x1b_G{}m={more};{}\x1b\\", std::mem::take(&mut head), str::from_utf8(c).unwrap_or(""));
        }
        self.file.write_all(out.as_bytes())
    }

    pub fn send_pixels(&mut self, pixels: &[u8], size: (u32, u32), keys: &str) -> Result<(), String> {
        let (shared, mut f) = Shared::create().map_err(|e| e.to_string())?;
        f.write_all(pixels).map_err(|e| e.to_string())?;
        self.send(shared, size, true, keys).map_err(|e| e.to_string())
    }

    /// The last row, over whatever it said before.
    pub fn status(&mut self, s: &str) {
        let Size { rows, cols, .. } = self.size();
        let s: String = s.chars().take(cols.saturating_sub(1) as usize).collect();
        self.write(&format!("\x1b[{rows};1H\x1b[7m\x1b[K{s}\x1b[0m"));
    }
}

impl Drop for Tty {
    fn drop(&mut self) {
        // Let the terminal read what it was sent before the files go.
        let end = Instant::now() + Duration::from_millis(500);
        while !QUIT.load(Relaxed) && self.behind() > 0 && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(2));
        }
        self.full_screen(false);
        unsafe { libc::tcsetattr(self.file.as_raw_fd(), libc::TCSANOW, &self.saved) };
    }
}

fn is_attributes(b: &[u8]) -> bool {
    b.windows(3).rposition(|w| w == b"\x1b[?").is_some_and(|i| b[i..].contains(&b'c'))
}

/// Takes whole keys off the front of `b`.
fn parse_keys(b: &mut Vec<u8>) -> Vec<Key> {
    let (mut keys, mut i) = (vec![], 0);
    while i < b.len() {
        let rest = &b[i..];
        let (key, len) = match rest {
            [0x1b, b'[' | b'O', tail @ ..] => {
                let Some(n) = tail.iter().position(|c| (0x40..=0x7e).contains(c)) else { break };
                let key = match (&tail[..n], tail[n]) {
                    (_, b'A') => Some(Key::Up),
                    (_, b'B') => Some(Key::Down),
                    (_, b'C') => Some(Key::Right),
                    (_, b'D') => Some(Key::Left),
                    (_, b'H') | (b"1" | b"7", b'~') => Some(Key::Home),
                    (_, b'F') | (b"4" | b"8", b'~') => Some(Key::End),
                    (b"5", b'~') => Some(Key::PageUp),
                    (b"6", b'~') => Some(Key::PageDown),
                    _ => None,
                };
                (key, n + 3)
            }
            // A late answer from the terminal.
            [0x1b, b'_' | b']' | b'P', tail @ ..] => {
                let Some(n) = tail.windows(2).position(|w| w == b"\x1b\\") else { break };
                (None, n + 4)
            }
            [0x1b, ..] => (Some(Key::Esc), 1),
            [c, ..] if c.is_ascii() => (Some(Key::Char(*c as char)), 1),
            _ => (None, 1),
        };
        keys.extend(key);
        i += len;
    }
    b.drain(..i);
    if b.len() > 4096 {
        b.clear(); // not something we will ever understand
    }
    keys
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys() {
        let mut b = b"q\x1b[C\x1b[1;5D\x1b[5~\x1b_Gi=1;OK\x1b\\ \x1bOH\xc3\xa9\x1b[".to_vec();
        let want = [Key::Char('q'), Key::Right, Key::Left, Key::PageUp, Key::Char(' '), Key::Home];
        assert_eq!(parse_keys(&mut b), want);
        assert_eq!(b, b"\x1b["); // kept for when the rest comes
        b.push(b'A');
        assert_eq!(parse_keys(&mut b), [Key::Up]);
        assert_eq!(parse_keys(&mut vec![0x1b]), [Key::Esc]);
    }

    #[test]
    fn attributes_end_the_probe() {
        assert!(is_attributes(b"\x1b_Gi=31;OK\x1b\\\x1b[?6c"));
        assert!(!is_attributes(b"\x1b_Gi=31;ENOENT:cannot\x1b\\\x1b[?6"));
    }
}
