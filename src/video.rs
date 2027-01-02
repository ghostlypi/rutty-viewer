//! Video: ffmpeg decodes, we keep time.
use crate::picture::{Animation, Picture, fit, scaled};
use crate::sound::{Controls, Sound};
use crate::tty::{Key, QUIT, RESIZED, Shared, Size, Tty};
use crate::decode::{Gpu, Turn};
use crate::{Exit, Options, clean};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::mpsc::{Receiver, TryRecvError, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A file, given to ffmpeg so that neither its name nor its contents can reach for the network.
#[derive(Clone)]
pub struct Input {
    name: std::ffi::OsString,
    pub gpu: Option<Gpu>,
}

pub struct Info {
    /// Before stretching to `size`, for videos with oblong pixels.
    stored: (u32, u32),
    size: (f64, f64),
    rate: f64,
    duration: Option<f64>,
    sound: bool,
    turn: Turn,
    /// Says how its colours are stored.
    tagged: bool,
}

/// What is in a file.
pub enum Found {
    Video(Info),
    Sound(crate::audio::Info),
}

const SAFE: [&str; 2] = ["-protocol_whitelist", "file,crypto,data"];

impl Input {
    pub fn new(path: &Path, gpu: Option<Gpu>) -> Input {
        let mut name = std::ffi::OsString::from("file:");
        name.push(std::path::absolute(path).unwrap_or_else(|_| path.into()));
        Input { name, gpu }
    }

    pub fn ffmpeg(&self, from: f64, before: &[std::ffi::OsString], args: &[&str]) -> std::io::Result<Child> {
        let mut c = Command::new("ffmpeg");
        c.args(["-v", "error", "-nostdin"]).args(SAFE).args(before);
        if from > 0.0 {
            c.args(["-ss", &format!("{from:.3}")]);
        }
        c.arg("-i").arg(&self.name).args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()
    }

    pub fn probe(&self) -> Result<Found, String> {
        let out = Command::new("ffprobe")
            .args(["-v", "error", "-of", "json", "-show_streams", "-show_format"])
            .args(SAFE)
            .arg(&self.name)
            .output()
            .map_err(|_| "this kind of file needs ffmpeg, which is not installed")?;
        let j: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
        let found = read_info(&j).map(Found::Video).or_else(|| crate::audio::read_info(&j).map(Found::Sound));
        found.ok_or_else(|| {
            let said = String::from_utf8_lossy(&out.stderr);
            let said = said.lines().next().and_then(|l| l.rsplit(": ").next()).unwrap_or("").to_owned();
            if said.is_empty() { "no picture or sound in that file".into() } else { clean(&said) }
        })
    }

    /// The first picture in it.
    pub fn still(&self) -> Result<Picture, String> {
        let c = self.ffmpeg(0.0, &[], &["-frames:v", "1", "-c:v", "png", "-f", "image2pipe", "-"]).map_err(|e| e.to_string())?;
        crate::picture::from_png(&c.wait_with_output().map_err(|e| e.to_string())?.stdout).map_err(|_| "cannot read that file".into())
    }
}

fn read_info(j: &serde_json::Value) -> Option<Info> {
    let streams = j["streams"].as_array()?;
    let is = |s: &&serde_json::Value, kind: &str| s["codec_type"] == kind;
    let v = streams.iter().find(|s| is(s, "video") && s["disposition"]["attached_pic"] != 1)?;
    let ratio = |s: &serde_json::Value, by: char| {
        let (a, b) = s.as_str()?.split_once(by)?;
        let r = a.parse::<f64>().ok()? / b.parse::<f64>().ok()?;
        (r.is_finite() && r > 0.0).then_some(r)
    };
    let stored = (v["width"].as_u64()? as u32, v["height"].as_u64()? as u32);
    let mut size = (v["width"].as_f64()? * ratio(&v["sample_aspect_ratio"], ':').unwrap_or(1.0), v["height"].as_f64()?);
    let matrix = v["side_data_list"].as_array().into_iter().flatten().find_map(|d| d["displaymatrix"].as_str());
    let turn = matrix.map_or(Turn::None, read_turn);
    let angle = v["side_data_list"].as_array().into_iter().flatten().find_map(|d| d["rotation"].as_f64()).unwrap_or(0.0);
    if angle.abs() % 180.0 == 90.0 {
        size = (size.1, size.0);
    }
    let tagged = v["color_space"].as_str().is_some_and(|c| c != "unknown");
    (size.0 >= 1.0 && size.1 >= 1.0).then_some(())?;
    let rate = ratio(&v["avg_frame_rate"], '/').or(ratio(&v["r_frame_rate"], '/')).unwrap_or(30.0).min(240.0);
    let duration = j["format"]["duration"].as_str().and_then(|d| d.parse().ok()).filter(|d| *d > 0.0);
    Some(Info { stored, size, rate, duration, sound: streams.iter().any(|s| is(&s, "audio")), turn, tagged })
}

/// From ffprobe's print of the matrix: lines of "offset: a b u".
fn read_turn(matrix: &str) -> Turn {
    let n: Vec<i64> = matrix.split_whitespace().filter_map(|n| n.parse().ok()).collect();
    let [a, b, _, c, d, ..] = n[..] else { return Turn::Other };
    match [a, b, c, d].map(i64::signum) {
        [1, 0, 0, 1] => Turn::None,
        [0, 1, -1, 0] => Turn::Clock,
        [0, -1, 1, 0] => Turn::Counter,
        [-1, 0, 0, -1] => Turn::Half,
        _ => Turn::Other,
    }
}

/// Where in the video we are.
pub struct Clock {
    at: f64,
    /// None while standing still.
    since: Option<Instant>,
}

impl Clock {
    pub fn new() -> Clock {
        Clock { at: 0.0, since: Some(Instant::now()) }
    }
    pub fn now(&self) -> f64 {
        self.at + self.since.map_or(0.0, |s| s.elapsed().as_secs_f64())
    }
    pub fn set(&mut self, at: f64) {
        self.at = at;
        self.since = self.since.map(|_| Instant::now());
    }
    pub fn run(&mut self, on: bool) {
        self.at = self.now();
        self.since = on.then(Instant::now);
    }
    /// The sound is really here. Small differences are eased in, to keep the picture smooth.
    pub fn correct(&mut self, at: f64) {
        if self.since.is_some() {
            let off = at - self.now();
            self.set(self.now() + if off.abs() > 0.08 { off } else { off * 0.1 });
        }
    }
}

/// Decodes ahead by a few frames, straight into the files the terminal reads.
struct Decoder {
    child: Child,
    rgba: bool,
    frames: Option<Receiver<Shared>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Decoder {
    fn start(input: &Input, from: f64, (w, h): (u32, u32), info: &Info) -> Result<Decoder, String> {
        // Most players take it that untagged video follows the standard for its size.
        let (space, trc) = if info.stored.1 >= 720 { ("bt709", "bt709") } else { ("smpte170m", "smpte170m") };
        let tag = format!("setparams=colorspace={space}:color_primaries={space}:color_trc={trc},");
        let tag = if info.tagged { "" } else { &tag };
        // Splitting such small jobs over many threads costs far more than it gains.
        let mut before: Vec<std::ffi::OsString> = vec!["-filter_threads".into(), "2".into()];
        let whole = input.gpu.as_ref().is_some_and(|g| g.can_turn(info.turn));
        if let Some(g) = &input.gpu {
            before.extend(g.input(whole));
        }
        let (scale, pixels) = match &input.gpu {
            Some(g) if whole => {
                before.push("-noautorotate".into());
                g.scale(info.turn, info.stored, (w, h))
            }
            _ => (format!("scale={w}:{h}"), "rgb24"), // ffmpeg turns it upright by itself
        };
        let scale = format!("{tag}{scale}");
        let rate = format!("{:.6}", info.rate);
        let args = ["-map", "0:v:0", "-vf", &scale, "-r", &rate, "-pix_fmt", pixels, "-f", "rawvideo", "-"];
        let mut child = input.ffmpeg(from, &before, &args).map_err(|_| "cannot start ffmpeg")?;
        let mut out = child.stdout.take().ok_or("cannot read from ffmpeg")?;
        let size = w as u64 * h as u64 * if pixels == "rgba" { 4 } else { 3 };
        let (tx, frames) = sync_channel(3);
        let thread = std::thread::spawn(move || {
            while let Ok((shared, mut file)) = Shared::create() {
                // Goes from pipe to file inside the kernel.
                let n = std::io::copy(&mut std::io::Read::take(&mut out, size), &mut file);
                if !n.is_ok_and(|n| n == size) || tx.send(shared).is_err() {
                    break;
                }
            }
        });
        Ok(Decoder { child, rgba: pixels == "rgba", frames: Some(frames), thread: Some(thread) })
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        // Wait for the thread to end, or its last file would outlive us.
        self.frames = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Put the cursor where a picture of this size is in the middle.
pub fn centre(size: Size, (w, h): (u32, u32)) -> String {
    let (aw, ah) = size.area(1);
    let col = ((aw - w as f64) / 2.0 / size.cw).max(0.0) as u32 + 1;
    let row = ((ah - h as f64) / 2.0 / size.ch).max(0.0) as u32 + 1;
    format!("\x1b[{row};{col}H")
}

pub fn time(s: f64) -> String {
    let s = s.max(0.0) as u64;
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}

pub fn bar(done: f64, width: usize) -> String {
    let n = (done.clamp(0.0, 1.0) * width as f64).round() as usize;
    "━".repeat(n) + &"─".repeat(width - n)
}

pub fn play(tty: &mut Tty, path: &Path, input: &Input, info: &Info, o: &mut Options, more: bool) -> Result<Exit, String> {
    tty.full_screen(true);
    let mut input = input.clone();
    let name = clean(&path.file_name().unwrap_or_default().to_string_lossy());
    let clock = Arc::new(Mutex::new(Clock::new()));
    let controls = Arc::new(Controls::default());
    controls.volume.store(o.volume, Relaxed);
    controls.muted.store(o.mute, Relaxed);
    let (mut from, mut paused) = (0.0, false);
    let (mut shown, mut dropped, mut late) = (0u32, 0u32, 0.0f64);
    let exit = 'start: loop {
        // One turn of this for every seek and resize.
        RESIZED.store(false, Relaxed);
        let size = tty.size();
        let area = size.area(1);
        let out = scaled(info.size, fit(info.size, area).min(1.0));
        let decoder = Decoder::start(&input, from, out, info)?;
        let Some(frames) = &decoder.frames else { break Exit::Quit };
        let place = centre(size, out);
        tty.write("\x1b[2J");
        // Everything waits for the first frame, so that sound does not run ahead.
        let mut next = loop {
            match frames.recv_timeout(Duration::from_millis(50)) {
                Ok(f) => break Some(f),
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break None,
                Err(_) if QUIT.load(Relaxed) => break 'start Exit::Quit,
                Err(_) => {}
            }
        };
        if next.is_none() && input.gpu.take().is_some() {
            continue; // the card cannot do this one
        }
        if next.is_none() && shown == 0 {
            return Err(format!("{name}: ffmpeg cannot decode this"));
        }
        clock.lock().unwrap().set(from);
        controls.paused.store(paused, Relaxed);
        let _sound = info.sound.then(|| Sound::start(&input, from, controls.clone(), clock.clone(), &name)).flatten();
        let (mut index, mut ended, mut one) = (0u32, false, true); // `one`: show a frame even if paused
        let mut said = String::new();
        let mut seek = None;
        loop {
            if QUIT.load(Relaxed) {
                break 'start Exit::Quit;
            }
            if next.is_none() && !ended {
                match frames.try_recv() {
                    Ok(f) => next = Some(f),
                    Err(TryRecvError::Disconnected) => ended = true,
                    Err(TryRecvError::Empty) => {}
                }
            }
            let now = clock.lock().unwrap().now();
            let due = from + index as f64 / info.rate;
            let mut wait = if next.is_some() { due - now } else { 0.002 };
            if next.is_some() && (one || !paused && due <= now) {
                index += 1;
                wait = 0.0;
                let frame = next.take();
                // Behind: the terminal, or decoding.
                if !one && (now - due > 0.1 || tty.behind() > 2) {
                    dropped += 1;
                } else if let Some(f) = frame {
                    tty.write(&place);
                    tty.send(f, out, decoder.rgba, ",i=1,p=1,C=1").map_err(|e| e.to_string())?;
                    shown += 1;
                    if !one {
                        late = late.max(now - due);
                    }
                }
                one = false;
            }
            if ended && next.is_none() {
                // The card gave up halfway.
                if info.duration.is_some_and(|d| due < d - 1.0) && input.gpu.take().is_some() {
                    from = due;
                    continue 'start;
                }
                if o.repeat {
                    seek = Some(0.0);
                } else if !more && !paused && now >= due {
                    break 'start Exit::Quit;
                }
                wait = 0.05;
            }
            if paused {
                wait = 0.1;
            }
            let at = if ended { info.duration.unwrap_or(due) } else { now };
            let vol = match (info.sound, controls.muted.load(Relaxed)) {
                (false, _) => "no sound".into(),
                (_, true) => "muted".into(),
                _ => format!("vol {}%", controls.volume.load(Relaxed)),
            };
            let line = match info.duration {
                Some(d) => format!(" {} / {} {} {vol}  {name}", time(at.min(d)), time(d), bar(at / d, (size.cols / 3) as usize)),
                None => format!(" {} {vol}  {name}", time(at)),
            };
            let line = format!(" {}{line}", if paused { "||" } else { "> " });
            if line != said {
                tty.status(&line);
                said = line;
            }
            for k in tty.keys(Duration::from_secs_f64(wait.clamp(0.0, 0.1))) {
                let volume = |by: i32| {
                    controls.muted.store(false, Relaxed);
                    controls.volume.store((controls.volume.load(Relaxed) as i32 + by).clamp(0, 150) as u32, Relaxed);
                };
                match k {
                    Key::Char('q' | '\x03') | Key::Esc => break 'start Exit::Quit,
                    Key::Char('n') if more => break 'start Exit::Next,
                    Key::Char('p') if more => break 'start Exit::Previous,
                    Key::Char(' ') if ended => seek = Some(0.0),
                    Key::Char(' ') => {
                        paused = !paused;
                        controls.paused.store(paused, Relaxed);
                        clock.lock().unwrap().run(!paused);
                    }
                    Key::Char('.') if paused => {
                        one = true;
                        clock.lock().unwrap().set(due);
                    }
                    Key::Char('m') => drop(controls.muted.fetch_xor(true, Relaxed)),
                    Key::Char('0' | '+' | '=') => volume(5),
                    Key::Char('9' | '-') => volume(-5),
                    Key::Char('l') => o.repeat = !o.repeat,
                    Key::Left => seek = Some(seek.unwrap_or(at) - 5.0),
                    Key::Right => seek = Some(seek.unwrap_or(at) + 5.0),
                    Key::Down => seek = Some(seek.unwrap_or(at) - 60.0),
                    Key::Up => seek = Some(seek.unwrap_or(at) + 60.0),
                    Key::Home => seek = Some(0.0),
                    _ => {}
                }
            }
            if RESIZED.load(Relaxed) {
                seek = seek.or(Some(at));
            }
            if let Some(to) = seek {
                let last = info.duration.map_or(f64::MAX, |d| (d - 1.0 / info.rate - 0.05).max(0.0));
                from = to.clamp(0.0, last);
                continue 'start;
            }
        }
    };
    (o.volume, o.mute) = (controls.volume.load(Relaxed), controls.muted.load(Relaxed));
    if o.stats {
        o.said.push(format!("{name}: {shown} frames shown, {dropped} dropped, at most {:.1} ms late, decoded by the {}", late * 1e3, input.gpu.as_ref().map_or("processor".into(), Gpu::name)));
    }
    Ok(exit)
}

/// GIFs and such, over and over.
pub fn animate(tty: &mut Tty, path: &Path, a: &Animation, more: bool) -> Result<Exit, String> {
    tty.full_screen(true);
    let name = clean(&path.file_name().unwrap_or_default().to_string_lossy());
    let real = (a.size.0 as f64, a.size.1 as f64);
    let mut paused = false;
    tty.write("\x1b[2J");
    loop {
        let mut due = Instant::now();
        for frame in a.frames()? {
            let Ok((pixels, stay)) = frame else { break };
            let size = tty.size();
            let out = scaled(real, fit(real, size.area(1)).min(1.0));
            if RESIZED.swap(false, Relaxed) {
                tty.write("\x1b[2J");
            }
            if tty.behind() <= 2 {
                let b = Picture::Pixels(pixels).render([0.0, 0.0, real.0, real.1], out)?;
                tty.write(&centre(size, out));
                tty.send_pixels(&b, out, ",i=1,p=1,C=1")?;
                tty.status(&format!(" {} {name}  {}×{}", if paused { "||" } else { "> " }, a.size.0, a.size.1));
            }
            due = due.max(Instant::now().checked_sub(stay).unwrap_or(due)) + stay;
            while paused || Instant::now() < due {
                let wait = if paused { Duration::from_millis(100) } else { due - Instant::now() };
                for k in tty.keys(wait.min(Duration::from_millis(100))) {
                    match k {
                        Key::Char('q' | '\x03') | Key::Esc => return Ok(Exit::Quit),
                        Key::Char('n') | Key::Right if more => return Ok(Exit::Next),
                        Key::Char('p') | Key::Left if more => return Ok(Exit::Previous),
                        Key::Char(' ') => {
                            paused = !paused;
                            due = Instant::now();
                        }
                        _ => {}
                    }
                }
                if QUIT.load(Relaxed) {
                    return Ok(Exit::Quit);
                }
            }
        }
        if QUIT.load(Relaxed) {
            return Ok(Exit::Quit);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn info() {
        let j = |s: &str| read_info(&serde_json::from_str(s).unwrap());
        let i = j(r#"{"streams":[{"codec_type":"audio"},{"codec_type":"video","width":720,"height":576,"sample_aspect_ratio":"16:15",
            "avg_frame_rate":"30000/1001","side_data_list":[{"rotation":-90}]}],"format":{"duration":"12.5"}}"#).unwrap();
        assert_eq!((i.size, i.sound, i.duration), ((576.0, 768.0), true, Some(12.5)));
        assert!((i.rate - 29.97).abs() < 0.01);
        assert!(j(r#"{"streams":[{"codec_type":"video","width":9,"height":9,"disposition":{"attached_pic":1}}]}"#).is_none());
        assert_eq!(j(r#"{"streams":[{"codec_type":"video","width":9,"height":9,"avg_frame_rate":"0/0"}]}"#).unwrap().rate, 30.0);
    }

    #[test]
    fn turns() {
        let m = |a, b, c, d| read_turn(&format!("\n00000000: {a} {b} 0\n00000001: {c} {d} 0\n00000002: 0 0 1073741824\n"));
        assert_eq!(m(65536, 0, 0, 65536), Turn::None);
        assert_eq!(m(0, 65536, -65536, 0), Turn::Clock);
        assert_eq!(m(0, -65536, 65536, 0), Turn::Counter);
        assert_eq!(m(-65536, 0, 0, -65536), Turn::Half);
        assert_eq!(m(-65536, 0, 0, 65536), Turn::Other); // mirrored
        assert_eq!(read_turn("?"), Turn::Other);
    }

    #[test]
    fn clock() {
        let mut c = Clock { at: 5.0, since: None };
        c.correct(9.0); // standing still
        assert_eq!(c.now(), 5.0);
        c.run(true);
        // It goes on meanwhile, on a busy computer by more than one would think.
        let start = Instant::now();
        let near = |now: f64, at: f64| now >= at - 1e-9 && now <= at + start.elapsed().as_secs_f64();
        c.correct(6.0);
        assert!(near(c.now(), 6.0));
        c.correct(6.05);
        assert!(near(c.now(), 6.005));
    }

    #[test]
    fn texts() {
        assert_eq!((time(65.9), time(3661.0)), ("1:05".into(), "1:01:01".into()));
        assert_eq!(bar(0.5, 4), "━━──");
        assert_eq!(bar(7.0, 2), "━━");
    }
}
