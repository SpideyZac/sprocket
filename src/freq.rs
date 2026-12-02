//! How often code runs. A profiled run (`sprk profile --save`) counts how many times each
//! statement's code started; [`weights`] turns those counts into a weight per IR block, or, for
//! code the profile does not cover, estimates one from loop nesting, `hot` and `cold`, and paths
//! that can only end in a trap. Passes use the weights to rank work: register allocation, high
//! RAM, block layout, inlining, and bank placement. Weights never change what a program does.

use std::collections::BTreeMap;
use std::path::Path;

use crate::codegen::Far;
use crate::debug::Info;
use crate::ir::{Function, Heat, Inst, Module, SrcPos, Term};
use crate::load::SourceFile;

/// The first line of a profile file.
const MAGIC: &str = "sprocket profile 1";

/// How many times each statement's code started in a profiled run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Counts {
    by: BTreeMap<SrcPos, u64>,
    /// The most any statement ran.
    pub max: u64,
}

impl Counts {
    /// Counts from the times each address ran: a statement ran as often as the first
    /// instruction of its code did, or of its most-run piece when its code is in pieces.
    pub fn from_runs(info: &Info, runs: &BTreeMap<Far, u64>) -> Counts {
        let mut c = Counts::default();
        for &(at, p) in &info.map.lines {
            c.add(p, runs.get(&at).copied().unwrap_or(0));
        }
        c
    }

    fn add(&mut self, p: SrcPos, n: u64) {
        let e = self.by.entry(p).or_default();
        *e = (*e).max(n);
        self.max = self.max.max(n);
    }

    pub fn get(&self, p: SrcPos) -> Option<u64> {
        self.by.get(&p).copied()
    }

    /// The profile file: a line per statement, `file line:column count`, with files named
    /// relative to the root file's folder.
    pub fn write(&self, files: &[SourceFile]) -> String {
        let names = names(files);
        let mut out = format!("{MAGIC}\n");
        for (p, n) in &self.by {
            let file = &files[p.file as usize];
            let (line, col) = line_col(&file.src, p.at);
            out += &format!("{} {line}:{col} {n}\n", names[p.file as usize]);
        }
        out
    }

    /// Reads a profile file for the program in `files`. Statements it names that the program
    /// no longer has (the source changed since) are left out.
    pub fn parse(text: &str, files: &[SourceFile]) -> Result<Counts, String> {
        let mut lines = text.lines();
        if lines.next().map(str::trim) != Some(MAGIC) {
            return Err(format!("not a profile: the first line is not `{MAGIC}`"));
        }
        let names = names(files);
        let mut c = Counts::default();
        for (i, line) in lines.enumerate() {
            let bad = || {
                format!(
                    "line {} of the profile is not `file line:column count`",
                    i + 2
                )
            };
            if line.trim().is_empty() {
                continue;
            }
            // File names may hold spaces; the last two fields cannot.
            let mut parts = line.rsplitn(3, ' ');
            let (Some(n), Some(at), Some(file)) = (parts.next(), parts.next(), parts.next()) else {
                return Err(bad());
            };
            let n: u64 = n.parse().map_err(|_| bad())?;
            let (l, col) = at.split_once(':').ok_or_else(bad)?;
            let l: u32 = l.parse().map_err(|_| bad())?;
            let col: u32 = col.parse().map_err(|_| bad())?;
            let Some(fi) = names.iter().position(|name| name == file) else {
                continue;
            };
            if let Some(at) = offset(&files[fi].src, l, col) {
                c.add(
                    SrcPos {
                        file: fi as u32,
                        at,
                    },
                    n,
                );
            }
        }
        Ok(c)
    }

    /// The most any of `f`'s statements ran, or `None` when the profile covers none of them.
    fn function_max(&self, f: &Function) -> Option<u64> {
        positions(f).filter_map(|p| self.get(p)).max()
    }
}

impl FromIterator<(SrcPos, u64)> for Counts {
    fn from_iter<I: IntoIterator<Item = (SrcPos, u64)>>(iter: I) -> Counts {
        let mut c = Counts::default();
        for (p, n) in iter {
            c.add(p, n);
        }
        c
    }
}

/// Each file's name in a profile: its path relative to the root file's folder, with `/`.
fn names(files: &[SourceFile]) -> Vec<String> {
    let dir = files
        .first()
        .and_then(|f| f.path.parent())
        .unwrap_or(Path::new(""));
    files
        .iter()
        .map(|f| {
            let rel = f.path.strip_prefix(dir).unwrap_or(&f.path);
            rel.display().to_string().replace('\\', "/")
        })
        .collect()
}

/// Line and column, both from 1, of byte `at`; columns count characters.
fn line_col(src: &str, at: u32) -> (u32, u32) {
    let at = (at as usize).min(src.len());
    let before = &src[..at];
    let line = before.matches('\n').count() as u32 + 1;
    let start = before.rfind('\n').map_or(0, |i| i + 1);
    (line, before[start..].chars().count() as u32 + 1)
}

/// The byte at line `line`, column `col` (both from 1), if the source has it.
fn offset(src: &str, line: u32, col: u32) -> Option<u32> {
    let start = if line == 1 {
        0
    } else {
        src.match_indices('\n')
            .nth(line.checked_sub(2)? as usize)?
            .0
            + 1
    };
    let text = src[start..].split('\n').next()?;
    let (i, _) = text
        .char_indices()
        .chain(std::iter::once((text.len(), ' ')))
        .nth(col.checked_sub(1)? as usize)?;
    Some((start + i) as u32)
}

fn positions(f: &Function) -> impl Iterator<Item = SrcPos> + '_ {
    f.blocks
        .iter()
        .flat_map(|b| &b.insts)
        .filter_map(|i| match i {
            Inst::Pos(p) => Some(*p),
            _ => None,
        })
}

/// How often each block of `f` runs, relative to the other blocks: from `counts` when they
/// cover `f`, else estimated. Weight 0 marks a block that never ran, or that only leads to a
/// trap.
pub fn weights(f: &Function, counts: Option<&Counts>) -> Vec<u64> {
    match counts {
        Some(c) if c.function_max(f).is_some() => measured(f, c),
        _ => estimate(f),
    }
}

/// A block weighs as much as its first counted statement whose code is in the block. A
/// statement at the very end of a block that ends in a jump is a loop or the like whose code
/// starts in the next block, so it counts there, not here. A block without one (a loop's test,
/// or where two paths meet) weighs as much as its heaviest neighbor, which is right for both;
/// blocks that only lead to a trap weigh 0.
fn measured(f: &Function, c: &Counts) -> Vec<u64> {
    let n = f.blocks.len();
    let doomed = doomed(f);
    let mut w: Vec<Option<u64>> = f
        .blocks
        .iter()
        .zip(&doomed)
        .map(|(b, &doomed)| {
            if doomed {
                return Some(0);
            }
            let jumps = matches!(b.term, Term::Jump(_));
            b.insts.iter().enumerate().find_map(|(i, inst)| match inst {
                Inst::Pos(p)
                    if !jumps || !b.insts[i..].iter().all(|x| matches!(x, Inst::Pos(_))) =>
                {
                    c.get(*p)
                }
                _ => None,
            })
        })
        .collect();
    let preds = f.preds();
    let mut changed = true;
    while changed {
        changed = false;
        for b in 0..n {
            if w[b].is_some() {
                continue;
            }
            let near = f.blocks[b]
                .term
                .succs()
                .into_iter()
                .map(|s| s.0 as usize)
                .chain(preds[b].iter().copied())
                .filter_map(|o| w[o])
                .max();
            if near.is_some() {
                w[b] = near;
                changed = true;
            }
        }
    }
    w.into_iter().map(|w| w.unwrap_or(0)).collect()
}

/// Ten times per loop around a block (up to five), ten times more in a `hot` function and ten
/// times less in a `cold` one, and 0 for blocks that can only end in a trap.
fn estimate(f: &Function) -> Vec<u64> {
    let doomed = doomed(f);
    crate::regalloc::loop_depth(f)
        .into_iter()
        .zip(doomed)
        .map(|(d, doomed)| {
            let w = 10u64.pow(d.min(5)) * 10;
            match (doomed, f.hints.heat) {
                (true, _) => 0,
                (_, Heat::Hot) => w * 10,
                (_, Heat::Cold) => w / 10,
                (_, Heat::Normal) => w,
            }
        })
        .collect()
}

/// The blocks every path from which ends in a trap: failed bounds checks and the like.
pub fn doomed(f: &Function) -> Vec<bool> {
    let mut doomed: Vec<bool> = f
        .blocks
        .iter()
        .map(|b| matches!(b.term, Term::Trap(_)))
        .collect();
    let mut changed = true;
    while changed {
        changed = false;
        for (b, block) in f.blocks.iter().enumerate() {
            let succs = block.term.succs();
            if !doomed[b] && !succs.is_empty() && succs.iter().all(|s| doomed[s.0 as usize]) {
                doomed[b] = true;
                changed = true;
            }
        }
    }
    doomed
}

/// Whether a weight from [`weights`] under `counts` is among the hottest code: within a
/// twentieth of the most-run statement.
pub fn is_hot(w: u64, counts: Option<&Counts>) -> bool {
    counts.is_some_and(|c| c.max > 0 && w.saturating_mul(20) >= c.max)
}

/// Marks functions without `hot`, `cold`, or `optimize(...)` by the profile: `cold` if they
/// never ran, `hot` if they hold some of the hottest code. Returns the notes for the report.
pub fn mark_heat(m: &mut Module, counts: &Counts) -> Vec<(String, &'static str)> {
    let mut notes = Vec::new();
    for f in &mut m.fns {
        if f.hints.heat != Heat::Normal || f.hints.goal.is_some() {
            continue;
        }
        let Some(most) = counts.function_max(f) else {
            continue;
        };
        if most == 0 {
            f.hints.heat = Heat::Cold;
            notes.push((
                f.name.clone(),
                "never ran in the profile: optimized as `cold`",
            ));
        } else if is_hot(most, Some(counts)) {
            f.hints.heat = Heat::Hot;
            notes.push((
                f.name.clone(),
                "among the hottest code in the profile: optimized as `hot`",
            ));
        }
    }
    notes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codegen::{self, Options};
    use crate::{build, emu, load, profile, sema};

    /// Builds `src` at `-O0`, runs it to the end under the profiler, and returns the files, the
    /// IR, and the counts.
    fn profiled(src: &str) -> (Vec<SourceFile>, Module, Counts) {
        let (files, diags) = load::load_mem(&[("dir/main.spk", src)]);
        assert!(diags.is_empty(), "{diags:?}");
        let (program, diags) = sema::check(&files);
        assert!(diags.is_empty(), "{diags:?}");
        let module = build::build(&files, &program);
        let rom = codegen::compile(&module, &Options::default()).unwrap();
        let info = Info::new(&files, &program, &module, &rom);
        let mut gb = emu::Gameboy::new(rom.bytes.clone()).unwrap();
        let mut p = profile::Profile::default();
        while !gb.idle() {
            p.step(&mut gb, &info);
        }
        let counts = Counts::from_runs(&info, &p.runs);
        (files, module, counts)
    }

    const LOOP: &str = "u8 t[8];
u8 g;
void main() {
    for (u8 i = 0; i < 8; i++) {
        if (i == 3) {
            g += 1;
        }
        t[i] = i;
    }
}
";

    #[test]
    fn profiles_round_trip() {
        let (files, _, counts) = profiled(LOOP);
        let text = counts.write(&files);
        assert!(
            text.starts_with("sprocket profile 1\nmain.spk 4:5 1\n"),
            "{text}"
        );
        assert!(text.contains("main.spk 6:13 1\n"), "{text}");
        assert!(text.contains("main.spk 8:9 8\n"), "{text}");
        assert_eq!(Counts::parse(&text, &files), Ok(counts.clone()));
        // The loop's test runs once more than its body.
        assert_eq!(counts.max, 9);
        // Statements the program no longer has, and other files, are left out.
        let stale = format!("{text}main.spk 99:1 5\nmain.spk 4:99 5\nother.spk 1:1 7\n\n");
        assert_eq!(Counts::parse(&stale, &files), Ok(counts));
        assert!(Counts::parse("hello", &files).is_err());
        for bad in [
            "main.spk 4:5",
            "main.spk 4 5",
            "main.spk x:5 1",
            "main.spk 4:5 -1",
        ] {
            let err = Counts::parse(&format!("{MAGIC}\n{bad}\n"), &files).unwrap_err();
            assert!(err.contains("line 2"), "{err}");
        }
    }

    #[test]
    fn blocks_weigh_their_counts() {
        let (_, module, counts) = profiled(LOOP);
        let main = &module.fns[module.fn_named("main").unwrap().0];
        let w = weights(main, Some(&counts));
        let doomed = doomed(main);
        assert!(doomed.iter().any(|&d| d), "the bounds check can trap");
        for (b, block) in main.blocks.iter().enumerate() {
            let stores_g = block.insts.iter().any(|i| {
                matches!(i, Inst::Store { addr, .. } if addr.base == crate::ir::Base::Global(crate::ir::GlobalId(1)))
            });
            match () {
                _ if doomed[b] => assert_eq!(w[b], 0, "block {b} only traps"),
                _ if stores_g => assert_eq!(w[b], 1, "block {b} ran once"),
                _ if b == 0 => assert_eq!(w[b], 1, "the entry ran once"),
                _ => assert!(w[b] == 1 || w[b] == 8 || w[b] == 9, "block {b}: {}", w[b]),
            }
        }
        assert_eq!(w.iter().max(), Some(&9));
        // Without the profile: ten times more inside the loop, and 0 for the traps.
        let s = weights(main, None);
        assert_eq!(s[0], 10);
        assert!(s.contains(&100));
        for (b, &w) in s.iter().enumerate() {
            assert_eq!(w == 0, doomed[b], "block {b}");
        }
    }

    #[test]
    fn functions_get_their_heat() {
        let src = "u8 g;
void never() { g = 1; }
void often() { g += 1; }
void main() {
    for (u8 i = 0; i < 100; i++) { often(); }
    if (g == 0) { never(); }
}
";
        let (_, mut module, counts) = profiled(src);
        let notes = mark_heat(&mut module, &counts);
        let heat = |name: &str| module.fns[module.fn_named(name).unwrap().0].hints.heat;
        assert_eq!(heat("never"), Heat::Cold);
        assert_eq!(heat("often"), Heat::Hot);
        assert_eq!(heat("main"), Heat::Hot);
        assert_eq!(notes.len(), 3);
    }

    #[test]
    fn lines_and_columns_round_trip() {
        let src = "ab\nc\u{e9}d\n\nx";
        for at in 0..src.len() as u32 {
            if !src.is_char_boundary(at as usize) {
                continue;
            }
            let (l, c) = line_col(src, at);
            assert_eq!(offset(src, l, c), Some(at), "byte {at}");
        }
        assert_eq!(line_col(src, 4), (2, 2));
        assert_eq!(offset(src, 9, 1), None);
        assert_eq!(offset(src, 1, 9), None);
        assert_eq!(offset(src, 0, 1), None);
    }
}
