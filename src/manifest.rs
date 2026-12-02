//! The manifest, `sprocket.toml` beside a program's root file: what its cartridge is.
//!
//! Lines are `key = value`, with `#` comments. Values are strings in double quotes, `true`,
//! `false`, or integers.
//!
//! ```toml
//! main = "game.spk"   # the root file, when `sprk pack` is given the directory
//! title = "My Game"   # the header title, at most 15 characters
//! mbc = "mbc5"        # "none", "mbc1", "mbc3", or "mbc5"; else the smallest that fits
//! battery = true      # battery-backed RAM even without `sram` globals
//! japan = false       # the destination code
//! version = 1         # the mask ROM version, 0 to 255
//! opt = "-O2"         # the level `sprk pack` builds at
//! label = "art.png"   # a picture for the label `sprk pack --label` draws
//! ```

use std::path::Path;

use crate::cartridge::Mbc;
use crate::codegen::Options;
use crate::opt::OptLevel;

pub const FILE: &str = "sprocket.toml";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Manifest {
    pub main: Option<String>,
    pub title: Option<String>,
    pub mbc: Option<Mbc>,
    pub battery: Option<bool>,
    pub japan: Option<bool>,
    pub version: Option<u8>,
    pub opt: Option<OptLevel>,
    pub label: Option<String>,
}

enum Value {
    Str(String),
    Bool(bool),
    Int(i64),
}

impl Manifest {
    /// Reads a manifest. Errors give the line, from 1.
    pub fn parse(src: &str) -> Result<Manifest, String> {
        let mut m = Manifest::default();
        let mut seen: Vec<String> = Vec::new();
        for (n, raw) in src.lines().enumerate() {
            let err = |msg: String| format!("{FILE}:{}: {msg}", n + 1);
            let line = strip_comment(raw).trim();
            if line.is_empty() {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                return Err(err(format!("expected `key = value`, found `{line}`")));
            };
            let key = key.trim();
            if seen.iter().any(|k| k == key) {
                return Err(err(format!("`{key}` is set twice")));
            }
            seen.push(key.to_string());
            let value = parse_value(value.trim()).map_err(err)?;
            let string = |v: Value| match v {
                Value::Str(s) => Ok(s),
                _ => Err(err(format!("`{key}` takes a string in double quotes"))),
            };
            let boolean = |v: Value| match v {
                Value::Bool(b) => Ok(b),
                _ => Err(err(format!("`{key}` takes `true` or `false`"))),
            };
            match key {
                "main" => {
                    let file = string(value)?;
                    // Every command looks for this file beside the root file, so they share it.
                    // Strings here cannot hold `\`, so `/` is the only separator to refuse.
                    if file.is_empty() || file.contains('/') || file == "." || file == ".." {
                        return Err(err(
                            "`main` names a file beside sprocket.toml, without folders".into(),
                        ));
                    }
                    m.main = Some(file);
                }
                "title" => {
                    let t = string(value)?;
                    if t.chars().count() > 15 || !t.chars().all(|c| (' '..='~').contains(&c)) {
                        return Err(err(
                            "the title is at most 15 characters of printable ASCII".into()
                        ));
                    }
                    m.title = Some(t);
                }
                "mbc" => {
                    let name = string(value)?;
                    m.mbc = Some(Mbc::from_name(&name.to_ascii_lowercase()).ok_or_else(|| {
                        err(format!(
                            "unknown controller `{name}`; use \"none\", \"mbc1\", \"mbc3\", or \
                             \"mbc5\""
                        ))
                    })?);
                }
                "battery" => m.battery = Some(boolean(value)?),
                "japan" => m.japan = Some(boolean(value)?),
                "version" => match value {
                    Value::Int(v) if (0..=255).contains(&v) => m.version = Some(v as u8),
                    _ => return Err(err("`version` takes a number from 0 to 255".into())),
                },
                "opt" => {
                    let flag = string(value)?;
                    let flag = if flag.starts_with('-') {
                        flag
                    } else {
                        format!("-{flag}")
                    };
                    m.opt = Some(OptLevel::from_flag(&flag).ok_or_else(|| {
                        err(format!(
                            "unknown level `{flag}`; use -O0, -O1, -O2, -Os, -Oz, or -Ocycles"
                        ))
                    })?);
                }
                "label" => m.label = Some(string(value)?),
                _ => return Err(err(format!("unknown key `{key}`"))),
            }
        }
        Ok(m)
    }
}

/// Reads the manifest beside `root`, if there is one, through `read`.
pub fn beside(
    root: &Path,
    mut read: impl FnMut(&Path) -> std::io::Result<Vec<u8>>,
) -> Result<Manifest, String> {
    let path = root.parent().unwrap_or(Path::new("")).join(FILE);
    match read(&path) {
        Ok(bytes) => {
            let src = String::from_utf8(bytes)
                .map_err(|_| format!("{}: not UTF-8 text", path.display()))?;
            Manifest::parse(&src).map_err(|e| {
                let dir = path
                    .parent()
                    .map(|d| d.display().to_string())
                    .unwrap_or_default();
                match dir.is_empty() {
                    true => e,
                    false => format!("{dir}/{e}"),
                }
            })
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Manifest::default()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

impl Manifest {
    /// Sets the cartridge `opts` builds: the controller (unless one is set already), battery,
    /// and the header. The title is the manifest's, or else the root file's name.
    pub fn apply(&self, root: &Path, opts: &mut Options) {
        if opts.mbc.is_none() {
            opts.mbc = self.mbc;
        }
        opts.battery |= self.battery.unwrap_or(false);
        opts.header.title = match &self.title {
            Some(t) => t.clone(),
            None => root
                .file_stem()
                .map(|s| s.to_string_lossy().to_uppercase())
                .unwrap_or_default(),
        };
        opts.header.japan = self.japan.unwrap_or(false);
        opts.header.version = self.version.unwrap_or(0);
    }
}

/// The line up to a `#` outside a string.
fn strip_comment(line: &str) -> &str {
    let mut quoted = false;
    for (i, c) in line.char_indices() {
        match c {
            '"' => quoted = !quoted,
            '#' if !quoted => return &line[..i],
            _ => {}
        }
    }
    line
}

fn parse_value(v: &str) -> Result<Value, String> {
    if let Some(rest) = v.strip_prefix('"') {
        let Some(body) = rest.strip_suffix('"') else {
            return Err("a string needs a closing `\"`".into());
        };
        if body.contains('"') || body.contains('\\') {
            return Err("strings here cannot hold `\"` or `\\`".into());
        }
        return Ok(Value::Str(body.to_string()));
    }
    match v {
        "true" => Ok(Value::Bool(true)),
        "false" => Ok(Value::Bool(false)),
        _ => v
            .parse()
            .map(Value::Int)
            .map_err(|_| format!("`{v}` is not a string, `true`, `false`, or a number")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_every_key() {
        let m = Manifest::parse(
            "# my game\n\
             main = \"game.spk\"\n\
             title = \"Tiny # Quest\" # a comment\n\
             mbc = \"MBC5\"\n\
             battery = true\n\
             japan = false\n\
             version = 3\n\
             opt = \"O2\"\n\
             label = \"art.png\"\n",
        )
        .unwrap();
        assert_eq!(m.main.as_deref(), Some("game.spk"));
        assert_eq!(m.title.as_deref(), Some("Tiny # Quest"));
        assert_eq!(m.mbc, Some(Mbc::Mbc5));
        assert_eq!(
            (m.battery, m.japan, m.version),
            (Some(true), Some(false), Some(3))
        );
        assert_eq!(m.opt, Some(OptLevel::O2));
        assert_eq!(m.label.as_deref(), Some("art.png"));
        assert_eq!(Manifest::parse("").unwrap(), Manifest::default());
    }

    #[test]
    fn errors_name_the_line() {
        let e = |s: &str| Manifest::parse(s).unwrap_err();
        assert_eq!(e("\ncolor = 1"), "sprocket.toml:2: unknown key `color`");
        assert_eq!(
            e("title"),
            "sprocket.toml:1: expected `key = value`, found `title`"
        );
        assert_eq!(
            e("version = 300"),
            "sprocket.toml:1: `version` takes a number from 0 to 255"
        );
        assert_eq!(
            e("battery = \"yes\""),
            "sprocket.toml:1: `battery` takes `true` or `false`"
        );
        assert_eq!(
            e("title = 3"),
            "sprocket.toml:1: `title` takes a string in double quotes"
        );
        assert_eq!(
            e("title = \"A VERY LONG TITLE HERE\""),
            "sprocket.toml:1: the title is at most 15 characters of printable ASCII"
        );
        assert!(e("mbc = \"mbc2\"").contains("unknown controller `mbc2`"));
        for bad in ["src/game.spk", "", ".."] {
            assert_eq!(
                e(&format!("main = \"{bad}\"")),
                "sprocket.toml:1: `main` names a file beside sprocket.toml, without folders"
            );
        }
        assert!(e("opt = \"fast\"").contains("unknown level `-fast`"));
        assert_eq!(
            e("main = \"a\"\nmain = \"b\""),
            "sprocket.toml:2: `main` is set twice"
        );
        assert!(e("title = \"open").contains("closing"));
    }

    #[test]
    fn applies_to_options() {
        let mut opts = Options {
            mbc: Some(Mbc::Mbc3),
            ..Options::default()
        };
        let m = Manifest::parse("mbc = \"mbc5\"\nbattery = true\nversion = 2").unwrap();
        m.apply(Path::new("dir/tiny game.spk"), &mut opts);
        assert_eq!(opts.mbc, Some(Mbc::Mbc3), "the command line wins");
        assert!(opts.battery);
        assert_eq!(
            (opts.header.title.as_str(), opts.header.version),
            ("TINY GAME", 2)
        );
        let read = |p: &Path| {
            assert_eq!(p, Path::new("dir").join(FILE));
            Ok(b"title = \"X\"".to_vec())
        };
        assert_eq!(
            beside(Path::new("dir/a.spk"), read)
                .unwrap()
                .title
                .as_deref(),
            Some("X")
        );
        let missing = |_: &Path| Err(std::io::ErrorKind::NotFound.into());
        assert_eq!(
            beside(Path::new("a.spk"), missing).unwrap(),
            Manifest::default()
        );
        let bad = |_: &Path| Ok(b"x = 1".to_vec());
        assert_eq!(
            beside(Path::new("d/a.spk"), bad).unwrap_err(),
            "d/sprocket.toml:1: unknown key `x`"
        );
    }
}
