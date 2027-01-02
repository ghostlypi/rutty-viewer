//! rutty-view: pictures, video and music in the terminal.
mod audio;
mod decode;
mod picture;
mod settings;
mod sound;
mod tty;
mod video;

use picture::{Loaded, Picture, scaled};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;
use tty::{Key, QUIT, RESIZED, Tty};
use video::{Found, Input};

const USAGE: &str = "Usage: rutty-view [options] <file or folder>...

One picture is printed and stays in the scrollback. Videos, music, animations, folders and several
files open in the whole window. '-' reads a picture from standard input.

  -b, --browse        open a single picture in the whole window too, to zoom
  -i, --inline        print every picture
  -l, --loop          repeat videos and music
  -m, --mute          no sound
      --volume <n>    0 to 150 percent
      --decode <what> auto, cpu, amd, intel, nvidia or a device such as /dev/dri/renderD128
      --stats         print frames shown and dropped at the end
  -h, --help
  -V, --version

Defaults for decode, volume and loop come from 'viewer' in rutty's settings file.

Keys      q, Esc      quit
          n, p        next, previous file
Pictures  Left Right  next, previous file, or move when zoomed in
          Up Down     move
          + - 0 1     zoom in, out, fit, actual size
Video     Space       pause          Left Right  5 seconds
          .           next frame     Down Up     1 minute
          m 9 0       mute, volume   Home l      start, repeat
Music     the same, without '.'. At the end comes the next one.";

pub struct Options {
    browse: bool,
    inline: bool,
    repeat: bool,
    mute: bool,
    volume: u32,
    decode: decode::Choice,
    stats: bool,
    /// To print once the window is back to normal.
    said: Vec<String>,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Exit {
    Quit,
    Next,
    Previous,
    /// Music was heard to its end.
    Ended,
}

enum Item {
    Picture(Picture),
    Animation(picture::Animation),
    Video(Input, video::Info),
    Sound(Input, audio::Info),
}

/// Names go to the terminal, which would act on control characters in them.
pub fn clean(s: &str) -> String {
    s.chars().map(|c| if c.is_control() { '?' } else { c }).collect()
}

fn fail(m: &str) -> ! {
    eprintln!("rutty-view: {m}");
    std::process::exit(1)
}

/// Still pictures that only ffmpeg can read.
const FFMPEG_STILLS: [&str; 6] = ["avif", "heic", "heif", "jxl", "jp2", "psd"];
const MUSIC: [&str; 16] = ["mp3", "flac", "ogg", "oga", "opus", "m4a", "m4b", "aac", "wav", "aif", "aiff", "wma", "ape", "wv", "mka", "ac3"];
const LISTED: [&str; 38] = [
    "png", "apng", "jpg", "jpeg", "jfif", "gif", "webp", "bmp", "ico", "tif", "tiff", "tga", "qoi", "hdr", "pbm", "pgm", "ppm", "pnm",
    "svg", "svgz", "avif", "heic", "heif", "jxl", "jp2", "psd", "mp4", "m4v", "mkv", "webm", "mov", "avi", "mpg", "mpeg", "ogv", "wmv", "flv",
    "ts",
];

fn extension(p: &Path) -> String {
    p.extension().unwrap_or_default().to_string_lossy().to_lowercase()
}

fn open(path: &Path, o: &Options) -> Result<Item, String> {
    let named = |e: String| if e.starts_with(&*clean(&path.to_string_lossy())) { e } else { format!("{}: {e}", clean(&path.to_string_lossy())) };
    match picture::load(path)? {
        Loaded::Picture(p) => Ok(Item::Picture(p)),
        Loaded::Animation(a) => Ok(Item::Animation(a)),
        Loaded::Unknown => {
            let input = Input::new(path, o.decode.find());
            let info = input.probe().map_err(named)?;
            if FFMPEG_STILLS.contains(&&*extension(path)) {
                return input.still().map(Item::Picture).map_err(named);
            }
            Ok(match info {
                Found::Video(i) => Item::Video(input, i),
                Found::Sound(i) => Item::Sound(input, i),
            })
        }
    }
}

/// Numbers in names count as numbers, so 2 comes before 10.
fn natural(p: &Path) -> Vec<(u64, String)> {
    let name = p.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
    let mut parts = vec![(0u64, String::new())];
    let mut digits = false;
    for c in name.chars() {
        let last = parts.len() - 1;
        match c.to_digit(10) {
            Some(d) if digits => parts[last].0 = parts[last].0.saturating_mul(10).saturating_add(d as u64),
            Some(d) => parts.push((d as u64, String::new())),
            None => parts[last].1.push(c),
        }
        digits = c.is_ascii_digit();
    }
    parts
}

fn print(tty: &mut Tty, p: &Picture) -> Result<(), String> {
    let size = tty.size();
    let out = scaled(p.size(), p.fit(size.area(2)));
    let b = p.render([0.0, 0.0, p.size().0, p.size().1], out)?;
    tty.send_pixels(&b, out, "")?;
    tty.write("\r\n");
    Ok(())
}

/// One picture in the whole window.
fn look(tty: &mut Tty, path: &Path, p: &Picture, place: &str) -> Result<Exit, String> {
    tty.full_screen(true);
    let (pw, ph) = p.size();
    let (mut zoom, mut mid) = (None::<f64>, (pw / 2.0, ph / 2.0)); // no zoom: whatever fits
    loop {
        RESIZED.store(false, Relaxed);
        let size = tty.size();
        let (aw, ah) = size.area(1);
        let fitting = p.fit((aw, ah));
        let scale = zoom.unwrap_or(fitting);
        let (w, h) = (pw.min(aw / scale), ph.min(ah / scale));
        mid = (mid.0.clamp(w / 2.0, pw - w / 2.0), mid.1.clamp(h / 2.0, ph - h / 2.0));
        let out = scaled((w, h), scale);
        let b = p.render([mid.0 - w / 2.0, mid.1 - h / 2.0, w, h], out)?;
        tty.write("\x1b[2J");
        tty.write(&video::centre(size, out));
        tty.send_pixels(&b, out, ",i=1,p=1,C=1")?;
        let name = clean(&path.file_name().unwrap_or_default().to_string_lossy());
        tty.status(&format!(" {name}{place}  {pw:.0}×{ph:.0}  {:.0}%   + - zoom  q quit", scale * 100.0));
        let whole = w >= pw && h >= ph;
        'keys: loop {
            for k in tty.keys(Duration::from_millis(250)) {
                let step = |a: f64| a * 0.25;
                match k {
                    Key::Char('q' | '\x03') | Key::Esc => return Ok(Exit::Quit),
                    Key::Char('n' | ' ') | Key::PageDown => return Ok(Exit::Next),
                    Key::Char('p') | Key::PageUp => return Ok(Exit::Previous),
                    Key::Right if whole => return Ok(Exit::Next),
                    Key::Left if whole => return Ok(Exit::Previous),
                    Key::Right => mid.0 += step(w),
                    Key::Left => mid.0 -= step(w),
                    Key::Down => mid.1 += step(h),
                    Key::Up => mid.1 -= step(h),
                    Key::Char('+' | '=') => zoom = Some((scale * 1.25).min(64.0)),
                    Key::Char('-') => zoom = Some((scale / 1.25).max(fitting.min(1.0))),
                    Key::Char('0') => zoom = None,
                    Key::Char('1') => zoom = Some(1.0),
                    _ => continue,
                }
                break 'keys;
            }
            if QUIT.load(Relaxed) {
                return Ok(Exit::Quit);
            }
            if RESIZED.load(Relaxed) {
                break;
            }
        }
    }
}

fn from_settings(o: &mut Options) {
    apply(&settings::read(std::env::var_os("RUTTY_CONFIG").map(PathBuf::from)), o).unwrap_or_else(|e| eprintln!("rutty-view: {e}"));
}

fn apply(t: &toml::Table, o: &mut Options) -> Result<(), String> {
    let get = |k: &str| settings::get(t, &format!("viewer.{k}"));
    if let Some(v) = get("loop") {
        o.repeat = v.as_bool().ok_or("viewer.loop needs true or false")?;
    }
    if let Some(v) = get("volume") {
        o.volume = v.as_integer().and_then(|v| v.try_into().ok()).filter(|v| *v <= 150).ok_or("viewer.volume needs a number from 0 to 150")?;
    }
    if let Some(v) = get("decode") {
        o.decode = v.as_str().and_then(decode::Choice::parse).ok_or(format!("viewer.decode needs {}", decode::NAMES))?;
    }
    Ok(())
}

fn main() {
    let mut o = Options { browse: false, inline: false, repeat: false, mute: false, volume: 100, decode: decode::Choice::Auto, stats: false, said: vec![] };
    from_settings(&mut o);
    let (mut files, mut temp) = (vec![], None);
    let mut folder = false;
    let mut args = std::env::args_os().skip(1);
    let mut plain = false;
    while let Some(a) = args.next() {
        match a.to_str() {
            _ if plain => files.push(PathBuf::from(a)),
            Some("--") => plain = true,
            Some("-b" | "--browse") => o.browse = true,
            Some("-i" | "--inline") => o.inline = true,
            Some("-l" | "--loop") => o.repeat = true,
            Some("-m" | "--mute") => o.mute = true,
            Some("--decode") => {
                let v = args.next().and_then(|v| decode::Choice::parse(v.to_str()?));
                o.decode = v.unwrap_or_else(|| fail(&format!("--decode needs {}", decode::NAMES)));
            }
            Some("--stats") => o.stats = true,
            Some("--volume") => {
                let v = args.next().and_then(|v| v.to_str()?.parse().ok()).filter(|v| *v <= 150);
                o.volume = v.unwrap_or_else(|| fail("--volume needs a number from 0 to 150"));
            }
            Some("-h" | "--help") => return println!("{USAGE}"),
            Some("-V" | "--version") => return println!("rutty-view {}", env!("CARGO_PKG_VERSION")),
            Some("-") if temp.is_none() => {
                let (shared, mut f) = tty::Shared::create().unwrap_or_else(|e| fail(&e.to_string()));
                std::io::copy(&mut std::io::stdin().lock().take(1 << 30), &mut f).unwrap_or_else(|e| fail(&e.to_string()));
                files.push(shared.path().into());
                temp = Some(shared);
            }
            Some(s) if s.starts_with('-') => fail(&format!("unknown option {}\n\n{USAGE}", clean(s))),
            _ => files.push(PathBuf::from(a)),
        }
    }
    let mut all = vec![];
    for f in files {
        if f.is_dir() {
            folder = true;
            let inside = std::fs::read_dir(&f).unwrap_or_else(|e| fail(&format!("{}: {e}", clean(&f.to_string_lossy()))));
            let mut inside: Vec<_> = inside.flatten().map(|e| e.path()).filter(|p| (LISTED.contains(&&*extension(p)) || MUSIC.contains(&&*extension(p))) && p.is_file()).collect();
            inside.sort_by_cached_key(|p| natural(p));
            all.extend(inside);
        } else {
            all.push(f);
        }
    }
    if all.is_empty() {
        fail(if folder { "no pictures, videos or music in there" } else { USAGE });
    }
    let result = run(&all, folder, &mut o);
    drop(temp);
    for s in &o.said {
        println!("{s}");
    }
    if let Err(e) = result {
        fail(&e);
    }
}

fn run(all: &[PathBuf], folder: bool, o: &mut Options) -> Result<(), String> {
    let many = all.len() > 1 || folder;
    let first = if many { None } else { Some(open(&all[0], o)?) }; // before touching the terminal
    let mut tty = Tty::open()?;
    if o.inline || !many && !o.browse && matches!(first, Some(Item::Picture(_))) {
        let mut first = first;
        for path in all {
            match first.take().map_or_else(|| open(path, o), Ok) {
                Ok(Item::Picture(p)) => print(&mut tty, &p)?,
                Ok(Item::Animation(a)) => {
                    if let Some(Ok((i, _))) = a.frames()?.next() {
                        print(&mut tty, &Picture::Pixels(i))?
                    }
                }
                Ok(Item::Video(i, _)) => print(&mut tty, &i.still()?)?,
                // Its cover, if it has one.
                Ok(Item::Sound(i, _)) => match i.still() {
                    Ok(p) => print(&mut tty, &p)?,
                    Err(_) => o.said.push(format!("{}: music without a cover, so there is nothing to print", clean(&path.to_string_lossy()))),
                },
                Err(e) => o.said.push(e),
            }
            if QUIT.load(Relaxed) {
                break;
            }
        }
        return Ok(());
    }
    let (mut at, mut forward, mut bad) = (0, true, 0);
    let mut first = first;
    loop {
        let path = &all[at];
        let place = if many { format!("  {}/{}", at + 1, all.len()) } else { String::new() };
        let done = first.take().map_or_else(|| open(path, o), Ok).and_then(|item| match item {
            Item::Picture(p) => look(&mut tty, path, &p, &place),
            Item::Animation(a) => video::animate(&mut tty, path, &a, many),
            Item::Video(i, info) => video::play(&mut tty, path, &i, &info, o, many),
            Item::Sound(i, info) => audio::play(&mut tty, path, &i, &info, o, &place),
        });
        match done {
            Ok(Exit::Quit) => return Ok(()),
            // On with the music, past the pictures of the album. After the last one we are done.
            Ok(Exit::Ended) => match (at + 1..all.len()).find(|i| MUSIC.contains(&&*extension(&all[*i]))) {
                Some(i) => {
                    (at, bad) = (i, 0);
                    continue;
                }
                None => return Ok(()),
            },
            Ok(e) => (forward, bad) = (e == Exit::Next, 0),
            Err(e) if !many => return Err(e),
            Err(e) => {
                // Carry on past files that cannot be read, unless none can.
                if !o.said.contains(&e) {
                    o.said.push(e);
                }
                bad += 1;
                if bad == all.len() {
                    return Ok(());
                }
            }
        }
        at = if forward { (at + 1) % all.len() } else { (at + all.len() - 1) % all.len() };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewer_settings() {
        let mut o = Options { browse: false, inline: false, repeat: false, mute: false, volume: 100, decode: decode::Choice::Auto, stats: false, said: vec![] };
        let t = |s| settings::parse(Path::new("a.json"), s).unwrap();
        apply(&t(r#"{ "viewer": { "decode": "cpu", "volume": 40, "loop": true, }, } // hello"#), &mut o).unwrap();
        assert_eq!((o.decode.clone(), o.volume, o.repeat), (decode::Choice::Cpu, 40, true));
        assert!(apply(&t(r#"{ "viewer": { "volume": 400 } }"#), &mut o).is_err());
        assert!(apply(&t("{}"), &mut o).is_ok() && o.volume == 40);
    }

    #[test]
    fn names() {
        let mut v = ["b10.png", "B2.png", "a.png", "b1x.png"].map(PathBuf::from);
        v.sort_by_cached_key(|p| natural(p));
        assert_eq!(v, ["a.png", "b1x.png", "B2.png", "b10.png"].map(PathBuf::from));
        assert_eq!(clean("a\x1b]0;x\x07"), "a?]0;x?");
    }
}
