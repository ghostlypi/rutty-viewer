//! Sound, through PulseAudio's simple interface (which PipeWire provides too). Loaded when
//! needed, so pictures and silent videos work without it. It also keeps the time: people
//! notice a gap in sound far sooner than a late frame.
use crate::video::{Clock, Input};
use libloading::Library;
use std::ffi::{CString, c_char, c_int, c_void};
use std::io::Read;
use std::ptr::null;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const RATE: u32 = 48000;
const FRAME: usize = 4; // two 16-bit channels
const CHUNK: usize = RATE as usize / 50 * FRAME;

#[repr(C)]
struct Spec {
    format: c_int,
    rate: u32,
    channels: u8,
}

#[repr(C)]
struct Buffering {
    max: u32,
    target: u32,
    prebuf: u32,
    min_request: u32,
    fragment: u32,
}

#[derive(Default)]
pub struct Controls {
    pub stop: AtomicBool,
    pub paused: AtomicBool,
    pub muted: AtomicBool,
    /// Percent.
    pub volume: AtomicU32,
    /// Both go for the last `Sound` that was started.
    no_server: AtomicBool,
    nothing: AtomicBool,
}

/// Why nothing is heard.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Trouble {
    None,
    NoServer,
    /// ffmpeg did not find any sound.
    Nothing,
}

impl Controls {
    pub fn trouble(&self) -> Trouble {
        match (self.no_server.load(Relaxed), self.nothing.load(Relaxed)) {
            (true, _) => Trouble::NoServer,
            (_, true) => Trouble::Nothing,
            _ => Trouble::None,
        }
    }
}

pub struct Sound {
    controls: Arc<Controls>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Sound {
    pub fn start(input: &Input, from: f64, controls: Arc<Controls>, clock: Arc<Mutex<Clock>>, name: &str) -> Option<Sound> {
        let args = ["-map", "0:a:0", "-f", "s16le", "-ar", "48000", "-ac", "2", "-"];
        let mut child = input.ffmpeg(from, &[], &args).ok()?;
        for b in [&controls.stop, &controls.no_server, &controls.nothing] {
            b.store(false, Relaxed);
        }
        let c = controls.clone();
        let name = CString::new(name).unwrap_or_default();
        let thread = std::thread::spawn(move || {
            // Without a sound server the video still plays, by our own clock.
            match unsafe { play(child.stdout.take(), from, &c, &clock, &name) } {
                None => c.no_server.store(true, Relaxed),
                Some(0) if !c.stop.load(Relaxed) => c.nothing.store(true, Relaxed),
                _ => {}
            }
            let _ = child.kill();
            let _ = child.wait();
        });
        Some(Sound { controls, thread: Some(thread) })
    }

    /// All of it has been heard, or nothing ever will.
    pub fn over(&self) -> bool {
        self.thread.as_ref().is_none_or(|t| t.is_finished())
    }
}

impl Drop for Sound {
    fn drop(&mut self) {
        self.controls.stop.store(true, Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Returns how many samples were played. `name` is what the volume control of the desktop shows.
unsafe fn play(pcm: Option<impl Read>, from: f64, c: &Controls, clock: &Mutex<Clock>, name: &CString) -> Option<usize> {
    let mut pcm = pcm?;
    unsafe {
        let lib = Library::new("libpulse-simple.so.0").ok()?;
        type New = unsafe extern "C" fn(
            *const c_char, *const c_char, c_int, *const c_char, *const c_char, *const Spec, *const c_void, *const Buffering, *mut c_int,
        ) -> *mut c_void;
        type Do = unsafe extern "C" fn(*mut c_void, *mut c_int) -> c_int;
        let new = lib.get::<New>(b"pa_simple_new\0").ok()?;
        let write = lib.get::<unsafe extern "C" fn(*mut c_void, *const c_void, usize, *mut c_int) -> c_int>(b"pa_simple_write\0").ok()?;
        let latency = lib.get::<unsafe extern "C" fn(*mut c_void, *mut c_int) -> u64>(b"pa_simple_get_latency\0").ok()?;
        let flush = lib.get::<Do>(b"pa_simple_flush\0").ok()?;
        let drain = lib.get::<Do>(b"pa_simple_drain\0").ok()?;
        let free = lib.get::<unsafe extern "C" fn(*mut c_void)>(b"pa_simple_free\0").ok()?;

        let spec = Spec { format: 3, rate: RATE, channels: 2 }; // signed 16 bit, little endian
        let keep = |ms: u32| RATE / 1000 * ms * FRAME as u32;
        let buffering = Buffering { max: u32::MAX, target: keep(100), prebuf: u32::MAX, min_request: u32::MAX, fragment: u32::MAX };
        let mut err = 0;
        let s = new(null(), c"rutty-view".as_ptr(), 1, null(), name.as_ptr(), &spec, null(), &buffering, &mut err);
        if s.is_null() {
            return None;
        }
        let mut buf = [0u8; CHUNK];
        let mut written = 0usize;
        while !c.stop.load(Relaxed) {
            if c.paused.load(Relaxed) {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            let mut n = 0;
            while n < CHUNK {
                match pcm.read(&mut buf[n..]) {
                    Ok(k) if k > 0 => n += k,
                    _ => break,
                }
            }
            if n == 0 {
                drain(s, &mut err);
                break;
            }
            let gain = if c.muted.load(Relaxed) { 0 } else { c.volume.load(Relaxed) as i32 };
            for v in buf[..n].as_chunks_mut::<2>().0 {
                *v = ((i16::from_le_bytes(*v) as i32 * gain / 100).clamp(-32768, 32767) as i16).to_le_bytes();
            }
            if write(s, buf.as_ptr().cast(), n - n % FRAME, &mut err) < 0 {
                break;
            }
            written += n / FRAME;
            let waiting = latency(s, &mut err) as f64 / 1e6;
            if !c.paused.load(Relaxed) {
                clock.lock().unwrap().correct(from + written as f64 / RATE as f64 - waiting);
            }
        }
        if c.stop.load(Relaxed) {
            flush(s, &mut err);
        }
        free(s);
        Some(written)
    }
}
