//! `sprk test`: runs a program's `test` functions, each on its own in place of `main`, and its
//! screenshot scripts, which press buttons and compare the screen with approved pictures.
//!
//! A script is a text file in `shots/` beside the root file, one command a line:
//!
//! ```text
//! # comments and blank lines are skipped
//! wait 60           # run 60 frames
//! hold right a      # hold these buttons (a b select start right left up down) from now on
//! hold              # let go of every button
//! shot title        # compare the screen with shots/title.png
//! ```
//!
//! Each script starts from power-on with empty cartridge RAM. A picture that does not exist yet
//! is written, to be looked at and committed; one that differs fails the script, and the screen
//! is written beside it as `NAME.actual.png`.

use std::path::{Path, PathBuf};

use crate::codegen::{self, Dump, Options, Rom};
use crate::debug::Info;
use crate::debugger::{Debugger, Stop};
use crate::emu::{Gameboy, HEIGHT, WIDTH, button};
use crate::ir::{FnId, Module};
use crate::load::SourceFile;
use crate::sema::Program;

/// How long a test or script may run: ten seconds of Game Boy time, in machine cycles.
pub const LIMIT: u64 = 10 * 1_048_576;

/// The functions marked `test` in the root file, in source order.
pub fn tests(program: &Program) -> Vec<usize> {
    (0..program.fns.len())
        .filter(|&f| program.fns[f].test && program.fns[f].file == 0)
        .collect()
}

/// Runs test `f` of `module` (as `build` made it) in place of `main`. `Ok(None)` when it
/// passes, `Ok(Some(why))` when it fails, `Err` when it cannot be built.
pub fn run_test(
    files: &[SourceFile],
    program: &Program,
    module: &Module,
    f: usize,
    opts: &Options,
) -> Result<Option<String>, String> {
    let entry = module.with_entry(FnId(f));
    let opts = Options {
        test_dump: true,
        ..opts.clone()
    };
    let rom = codegen::compile(&entry, &opts)?;
    let gb = Gameboy::new(rom.bytes.clone())?;
    let mut dbg = Debugger::new(gb, Info::new(files, program, module, &rom));
    dbg.cont();
    Ok(match dbg.finish(LIMIT) {
        Stop::Exited => match Dump::parse(dbg.gb.bus.cart.ram()) {
            Some(d) if program.fns[f].ret == crate::sema::Ty::Bool && d.result == 0 => {
                Some("returned false".into())
            }
            Some(_) => None,
            None => Some(format!(
                "never returned: it stopped in an endless loop at {}",
                dbg.location()
            )),
        },
        Stop::Trapped => Some(format!("trapped at {}", dbg.location())),
        Stop::Locked => Some(format!("ran an opcode the CPU lacks at {}", dbg.location())),
        _ => Some(format!(
            "did not finish within {} seconds of Game Boy time; it was at {}",
            LIMIT / 1_048_576,
            dbg.location()
        )),
    })
}

/// One command of a script, with its line number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    Wait(u32),
    Hold(u8),
    Shot(String),
}

/// Reads a script.
pub fn parse(text: &str) -> Result<Vec<(usize, Step)>, String> {
    let mut steps = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let n = i + 1;
        let line = line.split('#').next().unwrap_or("").trim();
        let mut words = line.split_whitespace();
        let Some(cmd) = words.next() else {
            continue;
        };
        let rest: Vec<&str> = words.collect();
        let step = match (cmd, rest.as_slice()) {
            ("wait", [frames]) => match frames.parse() {
                Ok(f) => Step::Wait(f),
                Err(_) => return Err(format!("line {n}: `wait` takes a number of frames")),
            },
            ("hold", names) => {
                let mut held = 0;
                for name in names {
                    held |= match *name {
                        "a" => button::A,
                        "b" => button::B,
                        "select" => button::SELECT,
                        "start" => button::START,
                        "right" => button::RIGHT,
                        "left" => button::LEFT,
                        "up" => button::UP,
                        "down" => button::DOWN,
                        other => {
                            return Err(format!(
                                "line {n}: unknown button `{other}`; the buttons are a, b, \
                                 select, start, right, left, up, and down"
                            ));
                        }
                    };
                }
                Step::Hold(held)
            }
            ("shot", [name])
                if !name.is_empty()
                    && name
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') =>
            {
                Step::Shot(name.to_string())
            }
            ("shot", _) => {
                return Err(format!(
                    "line {n}: `shot` takes one name of letters, digits, `-`, and `_`"
                ));
            }
            _ => {
                return Err(format!(
                    "line {n}: unknown command `{line}`; the commands are `wait N`, \
                     `hold BUTTONS`, and `shot NAME`"
                ));
            }
        };
        steps.push((n, step));
    }
    Ok(steps)
}

/// What became of one `shot`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Shot {
    Matched,
    /// There was no picture yet, so this one was written.
    Written,
    /// This many pixels differ; the screen is in `NAME.actual.png`.
    Differs(usize),
}

/// The scripts in `shots/` beside `root`, sorted.
pub fn scripts(root: &Path) -> Vec<PathBuf> {
    let dir = shots_dir(root);
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|d| {
            d.flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|e| e == "txt"))
                .collect()
        })
        .unwrap_or_default();
    found.sort();
    found
}

pub fn shots_dir(root: &Path) -> PathBuf {
    root.parent().unwrap_or(Path::new(".")).join("shots")
}

/// The screen as a picture.
pub fn picture(shades: &[u8]) -> crate::png::Image {
    crate::png::Image {
        width: WIDTH,
        height: HEIGHT,
        pixels: shades
            .iter()
            .map(|&s| {
                let v = 255 - s * 85;
                [v, v, v, 255]
            })
            .collect(),
    }
}

/// Runs a script's `steps` on `rom`, comparing shots with the pictures in `dir` (rewriting them
/// all when `update`). Returns each shot's name and what became of it.
pub fn run_script(
    rom: &Rom,
    steps: &[(usize, Step)],
    dir: &Path,
    update: bool,
) -> Result<Vec<(String, Shot)>, String> {
    let mut gb = Gameboy::new(rom.bytes.clone())?;
    let mut out = Vec::new();
    for (_, step) in steps {
        match step {
            Step::Wait(n) => {
                for _ in 0..*n {
                    gb.run_frame();
                }
            }
            Step::Hold(b) => gb.set_buttons(*b),
            Step::Shot(name) => {
                let path = dir.join(format!("{name}.png"));
                let actual = dir.join(format!("{name}.actual.png"));
                let screen = picture(gb.screen());
                let write = |p: &Path| {
                    std::fs::write(p, crate::png::encode(&screen))
                        .map_err(|e| format!("cannot write {}: {e}", p.display()))
                };
                let result = match std::fs::read(&path) {
                    Ok(_) if update => {
                        write(&path)?;
                        Shot::Written
                    }
                    Ok(bytes) => {
                        let want = crate::png::decode(&bytes)
                            .map_err(|e| format!("{}: {e}", path.display()))?;
                        let differ = if (want.width, want.height) == (WIDTH, HEIGHT) {
                            want.pixels
                                .iter()
                                .zip(&screen.pixels)
                                .filter(|(a, b)| a != b)
                                .count()
                        } else {
                            WIDTH * HEIGHT
                        };
                        if differ == 0 {
                            Shot::Matched
                        } else {
                            write(&actual)?;
                            Shot::Differs(differ)
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        write(&path)?;
                        Shot::Written
                    }
                    Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
                };
                if !matches!(result, Shot::Differs(_)) {
                    let _ = std::fs::remove_file(&actual);
                }
                out.push((name.clone(), result));
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scripts_parse() {
        let steps = parse("# title\nwait 3\n\nhold right a  # go\nhold\nshot end-1\n").unwrap();
        assert_eq!(
            steps,
            [
                (2, Step::Wait(3)),
                (4, Step::Hold(button::RIGHT | button::A)),
                (5, Step::Hold(0)),
                (6, Step::Shot("end-1".into())),
            ]
        );
        assert_eq!(
            parse("wait x").unwrap_err(),
            "line 1: `wait` takes a number of frames"
        );
        assert!(
            parse("hold jump")
                .unwrap_err()
                .contains("unknown button `jump`")
        );
        assert!(
            parse("shot a/b")
                .unwrap_err()
                .contains("`shot` takes one name")
        );
        assert!(parse("shot").unwrap_err().contains("`shot` takes one name"));
        assert!(
            parse("jump 3")
                .unwrap_err()
                .contains("unknown command `jump 3`")
        );
    }
}
