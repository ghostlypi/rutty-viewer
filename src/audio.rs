//! Music and other sound: who plays, the cover, and where we are. ffmpeg decodes.
use crate::picture::{Picture, scaled};
use crate::sound::{Controls, Sound, Trouble};
use crate::tty::{Key, QUIT, RESIZED, Size, Tty};
use crate::video::{Clock, Input, bar, time};
use crate::{Exit, Options, clean};
use std::path::Path;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Default, PartialEq, Debug)]
pub struct Info {
    title: Option<String>,
    artist: Option<String>,
    album: Option<String>,
    duration: Option<f64>,
    cover: bool,
}

/// From what ffprobe says. None if there is no sound in it.
pub fn read_info(j: &serde_json::Value) -> Option<Info> {
    let streams = j["streams"].as_array()?;
    let sound = streams.iter().find(|s| s["codec_type"] == "audio")?;
    // Ogg has them with the sound, others with the file, and each spells them its own way.
    let tag = |name: &str| {
        let all = [&j["format"]["tags"], &sound["tags"]].into_iter().filter_map(|t| t.as_object()).flatten();
        all.filter(|t| t.0.eq_ignore_ascii_case(name)).find_map(|t| t.1.as_str()).map(|t| clean(t.trim())).filter(|t| !t.is_empty())
    };
    let seconds = |v: &serde_json::Value| v.as_str().and_then(|d| d.parse::<f64>().ok()).filter(|d| d.is_finite() && *d > 0.0);
    Some(Info {
        title: tag("title"),
        artist: tag("artist").or_else(|| tag("album_artist")),
        album: tag("album"),
        duration: seconds(&j["format"]["duration"]).or_else(|| seconds(&sound["duration"])),
        cover: streams.iter().any(|s| s["codec_type"] == "video"),
    })
}

/// Columns a text takes, nearly: East Asian letters and emoji take two.
fn width(s: &str) -> usize {
    s.chars().map(wide).sum()
}

fn wide(c: char) -> usize {
    let two = matches!(c as u32, 0x1100..=0x115f | 0x2e80..=0xa4cf | 0xac00..=0xd7a3 | 0xf900..=0xfaff | 0xfe30..=0xfe6f | 0xff00..=0xff60 | 0xffe0..=0xffe6 | 0x1f300..=0x1faff | 0x20000..=0x3fffd);
    1 + two as usize
}

fn cut(s: &str, most: usize) -> String {
    if width(s) <= most {
        return s.into();
    }
    let mut left = most.saturating_sub(1);
    let mut out: String = s.chars().take_while(|c| left.checked_sub(wide(*c)).map(|l| left = l).is_some()).collect();
    out.extend((most > 0).then_some('…'));
    out
}

/// A text in the middle of a row, counted from 1.
fn middle(size: Size, row: u32, text: &str, look: &str) -> String {
    let text = cut(text, (size.cols as usize).saturating_sub(4));
    let col = (size.cols as usize).saturating_sub(width(&text)) / 2 + 1;
    format!("\x1b[{row};1H\x1b[2K\x1b[{row};{col}H\x1b[{look}m{text}\x1b[0m")
}

/// Rows below the cover: a gap, title, artist, a gap, the bar, a gap, the state.
const TEXT: u32 = 7;

/// How large the cover gets and its row, if there is room, and the row of the title.
fn places(size: Size, cover: Option<(f64, f64)>) -> (Option<((u32, u32), u32)>, u32) {
    let room = size.rows.saturating_sub(TEXT + 1);
    let Some((w, h)) = cover.filter(|_| room >= 5) else { return (None, (size.rows / 2).saturating_sub(2).max(1)) };
    let (most_w, most_h) = (size.cols as f64 * size.cw * 0.9, room as f64 * size.ch);
    let out = scaled((w, h), (most_w / w).min(most_h / h).min(1.0));
    let rows = (out.1 as f64 / size.ch).ceil() as u32;
    let top = (size.rows - TEXT - rows.min(room)) / 2 + 1;
    (Some((out, top)), top + rows + 1)
}

pub fn play(tty: &mut Tty, path: &Path, input: &Input, info: &Info, o: &mut Options, place: &str) -> Result<Exit, String> {
    tty.full_screen(true);
    let name = clean(&path.file_name().unwrap_or_default().to_string_lossy());
    let title = info.title.clone().unwrap_or_else(|| clean(&path.file_stem().unwrap_or_default().to_string_lossy()));
    let by = [&info.artist, &info.album].into_iter().flatten().cloned().collect::<Vec<_>>().join(" — ");
    let cover = if info.cover { input.still().ok() } else { None };
    let more = !place.is_empty();
    let clock = Arc::new(Mutex::new(Clock::new()));
    let controls = Arc::new(Controls::default());
    controls.volume.store(o.volume, Relaxed);
    controls.muted.store(o.mute, Relaxed);
    let (mut from, mut paused, mut fresh) = (0.0, false, true);
    let exit = 'start: loop {
        // One turn of this for every seek.
        clock.lock().unwrap().set(from);
        controls.paused.store(paused, Relaxed);
        let sound = Sound::start(input, from, controls.clone(), clock.clone(), &title).ok_or("cannot start ffmpeg")?;
        let mut said = String::new();
        let mut size = tty.size();
        let mut row = 1;
        loop {
            if QUIT.load(Relaxed) {
                break 'start Exit::Quit;
            }
            if RESIZED.swap(false, Relaxed) || std::mem::take(&mut fresh) {
                size = tty.size();
                tty.write("\x1b_Ga=d,d=I,i=1,q=2\x1b\\\x1b[2J");
                let (spot, title_row) = places(size, cover.as_ref().map(Picture::size));
                if let (Some((out, top)), Some(p)) = (spot, &cover) {
                    let col = ((size.cols as f64 * size.cw - out.0 as f64) / 2.0 / size.cw).max(0.0) as u32 + 1;
                    let b = p.render([0.0, 0.0, p.size().0, p.size().1], out)?;
                    tty.write(&format!("\x1b[{top};{col}H"));
                    tty.send_pixels(&b, out, ",i=1,p=1,C=1")?;
                }
                tty.write(&(middle(size, title_row, &title, "1") + &middle(size, title_row + 1, &by, "")));
                row = title_row + 3;
                said.clear();
            } else if said.is_empty() {
                row = places(size, cover.as_ref().map(Picture::size)).1 + 3;
            }
            let over = sound.over();
            match controls.trouble() {
                Trouble::None => {}
                Trouble::NoServer if cfg!(target_os = "macos") => return Err(format!("{name}: there is no sound on a Mac yet")),
                Trouble::NoServer => return Err(format!("{name}: no sound, since neither PipeWire nor PulseAudio answers")),
                Trouble::Nothing if from == 0.0 => return Err(format!("{name}: ffmpeg cannot decode this")),
                Trouble::Nothing => {}
            }
            let at = clock.lock().unwrap().now();
            let at = info.duration.map_or(at, |d| at.min(d)).max(0.0);
            let mut seek = None;
            if over {
                if !o.repeat {
                    break 'start Exit::Ended;
                }
                seek = Some(0.0);
            }
            let vol = if controls.muted.load(Relaxed) { "muted".into() } else { format!("vol {}%", controls.volume.load(Relaxed)) };
            let line = match info.duration {
                Some(d) => format!("{}  {}  {}", time(at), bar(at / d, (size.cols as usize / 2).min(60)), time(d)),
                None => time(at),
            };
            let state = format!(" {} {vol}{}{place}  {name}", if paused { "||" } else { "> " }, if o.repeat { "  repeat" } else { "" });
            let all = format!("{line}{state}");
            if all != said {
                tty.write(&middle(size, row, &line, ""));
                tty.status(&cut(&state, (size.cols as usize).saturating_sub(1)));
                said = all;
            }
            // Nothing here changes faster than that, and the sound has a thread of its own.
            for k in tty.keys(Duration::from_millis(if paused { 500 } else { 200 })) {
                let volume = |by: i32| {
                    controls.muted.store(false, Relaxed);
                    controls.volume.store((controls.volume.load(Relaxed) as i32 + by).clamp(0, 150) as u32, Relaxed);
                };
                match k {
                    Key::Char('q' | '\x03') | Key::Esc => break 'start Exit::Quit,
                    Key::Char('n') | Key::PageDown if more => break 'start Exit::Next,
                    Key::Char('p') | Key::PageUp if more => break 'start Exit::Previous,
                    Key::Char(' ') => {
                        paused = !paused;
                        controls.paused.store(paused, Relaxed);
                        clock.lock().unwrap().run(!paused);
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
            if let Some(to) = seek {
                from = to.clamp(0.0, info.duration.map_or(f64::MAX, |d| (d - 0.5).max(0.0)));
                continue 'start;
            }
        }
    };
    (o.volume, o.mute) = (controls.volume.load(Relaxed), controls.muted.load(Relaxed));
    Ok(exit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags() {
        let j = |s: &str| read_info(&serde_json::from_str(s).unwrap());
        let i = j(r#"{"streams":[{"codec_type":"audio"},{"codec_type":"video","disposition":{"attached_pic":1}}],
            "format":{"duration":"61.5","tags":{"TITLE":" So\u001b[2J ","Artist":"Who","album":""}}}"#).unwrap();
        assert_eq!(i, Info { title: Some("So?[2J".into()), artist: Some("Who".into()), album: None, duration: Some(61.5), cover: true });
        let i = j(r#"{"streams":[{"codec_type":"audio","duration":"3","tags":{"title":"In Ogg","ALBUM_ARTIST":"Several"}}],"format":{}}"#).unwrap();
        assert_eq!((i.title.as_deref(), i.artist.as_deref(), i.duration, i.cover), (Some("In Ogg"), Some("Several"), Some(3.0), false));
        assert!(j(r#"{"streams":[{"codec_type":"subtitle"}],"format":{}}"#).is_none() && j("{}").is_none());
    }

    #[test]
    fn texts_fit() {
        assert_eq!((cut("abcdef", 6), cut("abcdef", 4), cut("日本語", 4), cut("ab", 0)), ("abcdef".into(), "abc…".into(), "日…".into(), "".into()));
    }

    #[test]
    fn all_has_a_row_of_its_own() {
        for rows in 1..80 {
            for cover in [None, Some((500.0, 500.0)), Some((3000.0, 200.0)), Some((20.0, 4000.0))] {
                let size = Size { cols: 80, rows, cw: 10.0, ch: 20.0 };
                let (spot, title) = places(size, cover);
                if let Some(((w, h), top)) = spot {
                    assert!(w <= 800 && top >= 1 && (top - 1) as f64 * 20.0 + h as f64 <= (title - 1) as f64 * 20.0, "{rows} {cover:?}");
                }
                assert!(title >= 1 && (rows < 7 || title + 3 < rows), "{rows} {cover:?}: {title}");
            }
        }
    }
}
