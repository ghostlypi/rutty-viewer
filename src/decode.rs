//! Which chip decodes video. Scaling there too is what makes it pay: only the small picture
//! has to come back.
use std::path::{Path, PathBuf};

/// As in the settings.
#[derive(Clone, PartialEq, Debug)]
pub enum Choice {
    /// A graphics card that is not NVIDIA's: those sleep in laptops, and waking one costs more
    /// than it saves.
    Auto,
    Cpu,
    Vendor(u32),
    Device(PathBuf),
}

/// What ffmpeg is told to use.
#[derive(Clone, PartialEq, Debug)]
pub enum Gpu {
    Vaapi(PathBuf),
    Cuda,
}

/// How to turn a video that was filmed with the camera on its side.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Turn {
    None,
    Clock,
    Counter,
    Half,
    /// Mirrored, or at an angle.
    Other,
}

pub const NAMES: &str = "auto, cpu, amd, intel, nvidia or a device such as /dev/dri/renderD128";
const NVIDIA: u32 = 0x10de;

struct Card {
    device: PathBuf,
    vendor: u32,
    awake: bool,
}

impl Choice {
    pub fn parse(s: &str) -> Option<Choice> {
        Some(match s {
            "auto" => Choice::Auto,
            "cpu" => Choice::Cpu,
            "amd" => Choice::Vendor(0x1002),
            "intel" => Choice::Vendor(0x8086),
            "nvidia" => Choice::Vendor(NVIDIA),
            _ if s.starts_with("/dev/") => Choice::Device(s.into()),
            _ => return None,
        })
    }

    pub fn find(&self) -> Option<Gpu> {
        self.pick(cards(Path::new("/sys/class/drm")))
    }

    fn pick(&self, mut cards: Vec<Card>) -> Option<Gpu> {
        cards.sort_by_key(|c| !c.awake);
        let c = cards.into_iter().find(|c| match self {
            Choice::Auto => c.vendor != NVIDIA,
            Choice::Cpu => false,
            Choice::Vendor(v) => c.vendor == *v,
            Choice::Device(d) => c.device == *d,
        })?;
        Some(if c.vendor == NVIDIA { Gpu::Cuda } else { Gpu::Vaapi(c.device) })
    }
}

/// From files that can be read without waking a card.
fn cards(sys: &Path) -> Vec<Card> {
    let mut names: Vec<_> = std::fs::read_dir(sys).into_iter().flatten().flatten().map(|e| e.file_name()).collect();
    names.retain(|n| n.to_string_lossy().starts_with("renderD"));
    names.sort();
    let card = |n| {
        let dir = sys.join(&n).join("device");
        let vendor = std::fs::read_to_string(dir.join("vendor")).ok()?;
        let vendor = u32::from_str_radix(vendor.trim().strip_prefix("0x")?, 16).ok()?;
        let awake = std::fs::read_to_string(dir.join("power/runtime_status")).is_ok_and(|s| s.trim() != "suspended");
        Some(Card { device: Path::new("/dev/dri").join(n), vendor, awake })
    };
    names.into_iter().filter_map(card).collect()
}

impl Gpu {
    /// ffmpeg options before the input. `whole`: frames stay on the card until scaled.
    pub fn input(&self, whole: bool) -> Vec<std::ffi::OsString> {
        let (name, device) = match self {
            Gpu::Vaapi(d) => ("vaapi", Some(d)),
            Gpu::Cuda => ("cuda", None),
        };
        let mut a: Vec<std::ffi::OsString> = vec!["-hwaccel".into(), name.into()];
        if let Some(d) = device {
            a.extend(["-hwaccel_device".into(), d.into()]);
        }
        if whole {
            a.extend(["-hwaccel_output_format".into(), name.into()]);
        }
        a
    }

    /// Filters that turn a frame upright and shrink it from `from` to `to`, and how the pixels
    /// come out. AMD's driver crashes when asked for less than a quarter at once, so that is
    /// done in steps. It also makes the colours, which costs a processor more than the rest.
    pub fn scale(&self, turn: Turn, mut from: (u32, u32), to: (u32, u32)) -> (String, &'static str) {
        let (name, last, pixels) = match self {
            Gpu::Vaapi(_) => ("vaapi", "rgba:out_range=pc,hwdownload,format=rgba", "rgba"),
            Gpu::Cuda => ("cuda", "nv12,hwdownload,format=nv12", "rgb24"),
        };
        let mut filters = match turn {
            Turn::None | Turn::Other => String::new(),
            Turn::Clock => format!("transpose_{name}=clock,"),
            Turn::Counter => format!("transpose_{name}=cclock,"),
            Turn::Half => format!("transpose_{name}=reversal,"),
        };
        if matches!(turn, Turn::Clock | Turn::Counter) {
            from = (from.1, from.0);
        }
        loop {
            let step = |at: u32, to: u32| if at as f64 > to as f64 * 3.5 { to.max(at.div_ceil(3)) } else { to };
            from = (step(from.0, to.0), step(from.1, to.1));
            let format = if from == to { last } else { "nv12," };
            filters += &format!("scale_{name}={}:{}:format={format}", from.0, from.1);
            if from == to {
                return (filters, pixels);
            }
        }
    }

    pub fn can_turn(&self, turn: Turn) -> bool {
        turn == Turn::None || turn != Turn::Other && *self != Gpu::Cuda
    }

    pub fn name(&self) -> String {
        match self {
            Gpu::Vaapi(d) => format!("graphics card {}", d.display()),
            Gpu::Cuda => "NVIDIA graphics card".into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shrinks_in_steps() {
        let g = Gpu::Vaapi("x".into());
        let one = "scale_vaapi=901:507:format=rgba:out_range=pc,hwdownload,format=rgba";
        assert_eq!(g.scale(Turn::None, (1280, 720), (901, 507)).0, one);
        assert_eq!(g.scale(Turn::Clock, (720, 1280), (901, 507)).0, format!("transpose_vaapi=clock,{one}"));
        assert_eq!(g.scale(Turn::None, (3840, 2160), (300, 169)).0.matches("scale_vaapi").count(), 3);
        for from in 1..4000 {
            for to in [1, 7, 500] {
                let f = g.scale(Turn::None, (from, 9), (to, 9)).0;
                let mut at = from;
                for n in f.split("scale_vaapi=").skip(1).map(|s| s.split(':').next().unwrap().parse::<u32>().unwrap()) {
                    assert!(at <= n * 4 || at < 4, "{from} to {to}: {f}");
                    at = n;
                }
            }
        }
    }

    #[test]
    fn choice() {
        let cards = |amd: bool| {
            let c = |n: &str, vendor, awake| Card { device: n.into(), vendor, awake };
            vec![c("/dev/dri/a", NVIDIA, true), c("/dev/dri/b", 0x1002, false), c("/dev/dri/c", 0x1002, true)].into_iter().filter(|c| amd || c.vendor == NVIDIA).collect::<Vec<_>>()
        };
        let pick = |s: &str, amd| Choice::parse(s).unwrap().pick(cards(amd));
        assert_eq!(pick("auto", true), Some(Gpu::Vaapi("/dev/dri/c".into())));
        assert_eq!(pick("auto", false), None); // never wakes NVIDIA's by itself
        assert_eq!(pick("nvidia", true), Some(Gpu::Cuda));
        assert_eq!(pick("/dev/dri/b", true), Some(Gpu::Vaapi("/dev/dri/b".into())));
        assert_eq!((pick("cpu", true), pick("intel", true)), (None, None));
        assert_eq!(Choice::parse("gpu"), None);
    }
}
