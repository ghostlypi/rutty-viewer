//! Finds and reads the settings file. rutty itself uses this file as well.
use std::path::{Path, PathBuf};
use toml::{Table, Value};

pub fn get<'a>(t: &'a Table, path: &str) -> Option<&'a Value> {
    let (dir, leaf) = path.rsplit_once('.').unwrap_or(("", path));
    let mut t = t;
    for k in dir.split('.').filter(|k| !k.is_empty()) {
        t = t.get(k)?.as_table()?;
    }
    t.get(leaf)
}

/// Blanks out comments and trailing commas, which people expect to work in config files.
/// Line and column numbers in error messages stay right.
fn plain_json(s: &str) -> String {
    let mut out: Vec<char> = s.chars().collect();
    let (mut i, mut comma) = (0, None);
    while i < out.len() {
        match (out[i], out.get(i + 1)) {
            ('"', _) => {
                i += 1;
                while i < out.len() && out[i] != '"' {
                    i += 1 + (out[i] == '\\') as usize;
                }
                comma = None;
            }
            ('/', Some('/' | '*')) => {
                let block = out[i + 1] == '*';
                let from = i;
                while i < out.len() {
                    let end = if block { i > from + 2 && out[i - 1] == '*' && out[i] == '/' } else { out[i] == '\n' };
                    // Keep '*' readable until its '/' has been seen.
                    if end {
                        break;
                    }
                    i += 1;
                }
                let to = if block { (i + 1).min(out.len()) } else { i };
                out[from..to].iter_mut().filter(|c| **c != '\n').for_each(|c| *c = ' ');
                i = to;
                continue;
            }
            (',', _) => comma = Some(i),
            ('}' | ']', _) => {
                if let Some(c) = comma.take() {
                    out[c] = ' ';
                }
            }
            (c, _) if !c.is_whitespace() => comma = None,
            _ => {}
        }
        i += 1;
    }
    out.into_iter().collect()
}

pub fn parse(path: &Path, text: &str) -> Result<Table, String> {
    if path.extension().is_some_and(|e| e == "json" || e == "jsonc") {
        serde_json::from_str(&plain_json(text)).map_err(|e| e.to_string())
    } else {
        text.parse().map_err(|e: toml::de::Error| e.to_string())
    }
}

/// The settings in `path`, or else in the first of the usual places that has any.
pub fn read(path: Option<PathBuf>) -> Table {
    let base = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| {
        PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config")
    });
    let candidates = match path {
        Some(p) => vec![p],
        None => vec![base.join("rutty/rutty.json"), base.join("rutty/rutty.toml"), base.join("alacritty/alacritty.toml")],
    };
    for p in candidates {
        match std::fs::read_to_string(&p) {
            Ok(s) => match parse(&p, &s) {
                Ok(t) => return t,
                Err(e) => eprintln!("rutty: ignoring {}: {e}", p.display()),
            },
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                eprintln!("rutty: cannot read {}: {e}", p.display())
            }
            Err(_) => {}
        }
    }
    Table::new()
}
