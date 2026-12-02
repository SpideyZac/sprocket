//! The benchmark suite: each program in `bench/` is compiled at every optimization level and run
//! to the end in the built-in emulator, which is deterministic, so ROM, RAM, and cycle counts
//! are exact. Games (folders with a `game.spk`, such as those in `examples/`) never end, so they
//! play their screenshot scripts instead, and their cycles are the ones the CPU was not halted.
//! The `-O0` run is also profiled, and `-O2` and `-Os` built again with that profile.
//! `sprk bench --check` compares them with the saved baseline and fails on any that grew, so CI
//! catches optimizer regressions; `sprk bench --save` records new numbers.

use std::fmt::Write;
use std::path::Path;

use crate::codegen::{self, OptLevel, Options};
use crate::emu::Gameboy;
use crate::freq::Counts;
use crate::interp::{Interp, Trace};
use crate::json;

/// What one program costs at one level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Measure {
    /// Bytes of ROM in use, header included.
    pub rom: u32,
    /// Bytes of work RAM and high RAM: globals, frames, and stack.
    pub ram: u32,
    /// Machine cycles from power on until `main` returns; for a game, the cycles it was busy.
    pub cycles: u64,
}

impl Measure {
    const NAMES: [&'static str; 3] = ["rom", "ram", "cycles"];

    fn values(&self) -> [u64; 3] {
        [u64::from(self.rom), u64::from(self.ram), self.cycles]
    }
}

/// How a program is built: a level, with or without the profile of its `-O0` run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Setting {
    pub level: OptLevel,
    pub profiled: bool,
}

impl Setting {
    /// Every level, then `-O2` and `-Os` with a profile.
    pub fn all() -> Vec<Setting> {
        let plain = OptLevel::ALL.map(|level| Setting {
            level,
            profiled: false,
        });
        let profiled = [OptLevel::O2, OptLevel::Os].map(|level| Setting {
            level,
            profiled: true,
        });
        plain.into_iter().chain(profiled).collect()
    }

    /// Its flags, such as `-O2 --profile`.
    pub fn name(self) -> String {
        match self.profiled {
            true => format!("{} --profile", self.level.flag()),
            false => self.level.flag().to_string(),
        }
    }

    fn parse(name: &str) -> Option<Setting> {
        Setting::all().into_iter().find(|s| s.name() == name)
    }
}

/// One program's measures with each setting, in [`Setting::all`] order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Results {
    pub program: String,
    pub levels: Vec<(Setting, Measure)>,
}

/// A program is cut off after this many machine cycles.
const LIMIT: u64 = 100_000_000;

/// Compiles and runs one program at every level. Each run must return what the interpreter says
/// `main` returns.
pub fn measure(name: &str, src: &str) -> Result<Results, String> {
    let (files, diags) = crate::load::load_mem(&[(name, src)]);
    let (program, sema) = crate::sema::check(&files);
    if let Some((file, d)) = diags.iter().chain(&sema).next() {
        return Err(d.render(name, &files[*file].src));
    }
    let module = crate::build::build(&files, &program);
    let main = module.fn_named("main").ok_or("no `main`")?;
    let expected = Interp::new(&module, Trace::default())
        .map_err(|e| format!("{e:?}"))?
        .call(main, &[])
        .map_err(|e| format!("the interpreter stopped: {e:?}"))?
        .unwrap_or(0);
    let mut levels = Vec::new();
    let mut counts: Option<std::sync::Arc<Counts>> = None;
    for setting in Setting::all() {
        let level = setting.level;
        let opts = Options {
            opt: level,
            profile: counts.clone().filter(|_| setting.profiled),
            ..Options::default()
        };
        let rom = codegen::compile(&module, &opts)?;
        let info = (level == OptLevel::O0)
            .then(|| crate::debug::Info::new(&files, &program, &module, &rom));
        let mut profile = crate::profile::Profile::default();
        let mut gb = Gameboy::new(rom.bytes.clone())?;
        while !gb.idle() {
            match &info {
                Some(info) => profile.step(&mut gb, info),
                None => gb.step(),
            }
            if gb.bus.cycles / 4 > LIMIT {
                return Err(format!(
                    "{name} {}: still running after {LIMIT} cycles",
                    setting.name()
                ));
            }
        }
        if let Some(info) = &info {
            counts = Some(std::sync::Arc::new(Counts::from_runs(info, &profile.runs)));
        }
        let result = u16::from_be_bytes([gb.cpu.h, gb.cpu.l]);
        if gb.cpu.b != 0 || result != expected {
            return Err(format!(
                "{name} {}: returned {result} (status {}), but the interpreter says {expected}",
                setting.name(),
                gb.cpu.b
            ));
        }
        let u = &rom.usage;
        levels.push((
            setting,
            Measure {
                rom: u.rom,
                ram: u.ram_globals + u.ram_frames + u.stack + u.hram,
                cycles: gb.bus.cycles / 4,
            },
        ));
    }
    Ok(Results {
        program: name.to_string(),
        levels,
    })
}

/// Compiles a game at every level and plays its screenshot scripts, from `shots/` beside `root`,
/// counting the cycles the CPU was not halted. Its name is its folder's, with a `/`.
pub fn measure_game(root: &Path) -> Result<Results, String> {
    let dir = root.parent().unwrap_or(Path::new("."));
    let name = format!(
        "{}/",
        dir.file_name()
            .map_or("game".into(), |n| n.to_string_lossy())
    );
    let (files, diags) = crate::load::load(root, |p| std::fs::read(p))
        .map_err(|e| format!("cannot read {}: {e}", root.display()))?;
    let (program, sema) = crate::sema::check(&files);
    if let Some((file, d)) = diags.iter().chain(&sema).next() {
        return Err(d.render(&files[*file].path.display().to_string(), &files[*file].src));
    }
    let module = crate::build::build(&files, &program);
    let mut scripts = Vec::new();
    for path in crate::testing::scripts(root) {
        let text = std::fs::read_to_string(&path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        scripts.push(crate::testing::parse(&text).map_err(|e| format!("{}: {e}", path.display()))?);
    }
    if scripts.is_empty() {
        return Err(format!("{name} has no scripts in shots/ to play"));
    }
    let mut levels = Vec::new();
    let mut counts: Option<std::sync::Arc<Counts>> = None;
    for setting in Setting::all() {
        let opts = Options {
            opt: setting.level,
            profile: counts.clone().filter(|_| setting.profiled),
            ..Options::default()
        };
        let rom = codegen::compile(&module, &opts)?;
        let info = (setting.level == OptLevel::O0)
            .then(|| crate::debug::Info::new(&files, &program, &module, &rom));
        let mut profile = crate::profile::Profile::default();
        let mut busy = 0;
        for steps in &scripts {
            let mut gb = Gameboy::new(rom.bytes.clone())?;
            for (_, step) in steps {
                match step {
                    crate::testing::Step::Wait(n) => {
                        for _ in 0..*n {
                            gb.bus.ppu.frame_done = false;
                            let end = gb.bus.cycles + crate::emu::FRAME_CYCLES;
                            while !gb.bus.ppu.frame_done && gb.bus.cycles < end {
                                match &info {
                                    Some(info) => profile.step(&mut gb, info),
                                    None => {
                                        let (pc, waiting) =
                                            (gb.cpu.pc, gb.cpu.halted || gb.cpu.stopped);
                                        let before = gb.bus.cycles;
                                        gb.step();
                                        if !(waiting && gb.cpu.pc == pc) {
                                            busy += (gb.bus.cycles - before) / 4;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    crate::testing::Step::Hold(b) => gb.set_buttons(*b),
                    crate::testing::Step::Shot(_) => {}
                }
            }
        }
        if let Some(info) = &info {
            busy = profile.cycles.values().sum();
            counts = Some(std::sync::Arc::new(Counts::from_runs(info, &profile.runs)));
        }
        let u = &rom.usage;
        levels.push((
            setting,
            Measure {
                rom: u.rom,
                ram: u.ram_globals + u.ram_frames + u.stack + u.hram,
                cycles: busy,
            },
        ));
    }
    Ok(Results {
        program: name,
        levels,
    })
}

/// Measures every `.spk` file in `dir`, then every game folder in it, in name order.
pub fn measure_dir(dir: &Path) -> Result<Vec<Results>, String> {
    let mut all = measure_programs(dir)?;
    all.extend(measure_games(dir)?);
    Ok(all)
}

/// Measures every game folder (one with a `game.spk`) in `dir`, in name order.
pub fn measure_games(dir: &Path) -> Result<Vec<Results>, String> {
    let mut roots: Vec<_> = std::fs::read_dir(dir)
        .map_err(|e| format!("cannot read {}: {e}", dir.display()))?
        .flatten()
        .map(|e| e.path().join("game.spk"))
        .filter(|p| p.is_file())
        .collect();
    roots.sort();
    roots.iter().map(|r| measure_game(r)).collect()
}

fn measure_programs(dir: &Path) -> Result<Vec<Results>, String> {
    let mut paths: Vec<_> = std::fs::read_dir(dir)
        .map_err(|e| format!("cannot read {}: {e}", dir.display()))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "spk"))
        .collect();
    paths.sort();
    paths
        .iter()
        .map(|p| {
            let src = std::fs::read_to_string(p)
                .map_err(|e| format!("cannot read {}: {e}", p.display()))?;
            let name = p.file_name().expect("a file").to_string_lossy();
            measure(&name, &src)
        })
        .collect()
}

/// The results as the baseline file stores them.
pub fn to_json(all: &[Results]) -> String {
    let mut out = String::from("{\n");
    for (i, r) in all.iter().enumerate() {
        let _ = writeln!(out, "  \"{}\": {{", r.program);
        for (j, (level, m)) in r.levels.iter().enumerate() {
            let fields: Vec<String> = Measure::NAMES
                .iter()
                .zip(m.values())
                .map(|(k, v)| format!("\"{k}\": {v}"))
                .collect();
            let comma = if j + 1 < r.levels.len() { "," } else { "" };
            let _ = writeln!(
                out,
                "    \"{}\": {{ {} }}{comma}",
                level.name(),
                fields.join(", ")
            );
        }
        let comma = if i + 1 < all.len() { "," } else { "" };
        let _ = writeln!(out, "  }}{comma}");
    }
    out.push_str("}\n");
    out
}

/// A baseline file read back.
pub fn from_json(src: &str) -> Result<Vec<Results>, String> {
    let json::Value::Object(programs) = json::parse(src)? else {
        return Err("the baseline is not a JSON object".into());
    };
    programs
        .into_iter()
        .map(|(program, levels)| {
            let json::Value::Object(levels) = levels else {
                return Err(format!("`{program}` is not an object"));
            };
            let levels = levels
                .into_iter()
                .map(|(flag, m)| {
                    let level =
                        Setting::parse(&flag).ok_or_else(|| format!("unknown level `{flag}`"))?;
                    let get = |k: &str| {
                        m.get(k)
                            .and_then(json::Value::as_f64)
                            .ok_or_else(|| format!("`{program}` {flag} has no `{k}`"))
                    };
                    Ok((
                        level,
                        Measure {
                            rom: get("rom")? as u32,
                            ram: get("ram")? as u32,
                            cycles: get("cycles")? as u64,
                        },
                    ))
                })
                .collect::<Result<_, String>>()?;
            Ok(Results { program, levels })
        })
        .collect()
}

/// Every measure that grew past the baseline, or has no baseline, as a sentence.
pub fn regressions(now: &[Results], baseline: &[Results]) -> Vec<String> {
    let mut out = Vec::new();
    for r in now {
        let Some(base) = baseline.iter().find(|b| b.program == r.program) else {
            out.push(format!("{} has no baseline", r.program));
            continue;
        };
        for (level, m) in &r.levels {
            let Some((_, old)) = base.levels.iter().find(|(l, _)| l == level) else {
                out.push(format!("{} {} has no baseline", r.program, level.name()));
                continue;
            };
            for ((name, new), was) in Measure::NAMES.iter().zip(m.values()).zip(old.values()) {
                if new > was {
                    out.push(format!(
                        "{} {}: {name} went from {was} to {new}",
                        r.program,
                        level.name()
                    ));
                }
            }
        }
    }
    out
}

/// A table of the results, with each measure's change from the baseline when there is one.
pub fn table(now: &[Results], baseline: &[Results]) -> String {
    let mut out = format!(
        "{:<14} {:<15} {:>14} {:>12} {:>20}\n",
        "Program", "Level", "ROM", "RAM", "Cycles"
    );
    for r in now {
        for (level, m) in &r.levels {
            let old = baseline
                .iter()
                .find(|b| b.program == r.program)
                .and_then(|b| b.levels.iter().find(|(l, _)| l == level))
                .map(|(_, m)| m.values());
            let cell = |i: usize, v: u64| match old {
                Some(o) if o[i] != v => {
                    let pct = (v as f64 - o[i] as f64) * 100.0 / o[i].max(1) as f64;
                    format!("{v} ({pct:+.1}%)")
                }
                _ => v.to_string(),
            };
            let v = m.values();
            let _ = writeln!(
                out,
                "{:<14} {:<15} {:>14} {:>12} {:>20}",
                r.program,
                level.name(),
                cell(0, v[0]),
                cell(1, v[1]),
                cell(2, v[2])
            );
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measures_round_trip_and_regressions_show() {
        let src = "u8 t[20];
            u16 main() { u16 s = 0; for (u8 i = 0; i < 20; i++) { t[i] = i * 3; s += t[i]; } return s; }";
        let r = measure("t.spk", src).unwrap();
        assert_eq!(r.levels.len(), Setting::all().len());
        let o0 = r.levels[0].1;
        let o2 = r.levels[2].1;
        assert!(o2.cycles < o0.cycles && o2.rom < o0.rom, "{o0:?} {o2:?}");
        let all = vec![r];
        assert_eq!(from_json(&to_json(&all)).unwrap(), all);
        assert!(regressions(&all, &all).is_empty());
        let mut worse = all.clone();
        worse[0].levels[3].1.cycles += 1;
        assert_eq!(
            regressions(&worse, &all),
            [format!(
                "t.spk -Os: cycles went from {} to {}",
                all[0].levels[3].1.cycles, worse[0].levels[3].1.cycles
            )]
        );
        assert_eq!(regressions(&all, &[]), ["t.spk has no baseline"]);
        assert!(table(&worse, &all).contains("(+0.0%)") || table(&worse, &all).contains("(+"));
    }

    #[test]
    fn games_count_busy_cycles_over_their_scripts() {
        let dir = std::env::temp_dir().join(format!("sprk-bench-{}", std::process::id()));
        let game = dir.join("spin");
        std::fs::create_dir_all(game.join("shots")).unwrap();
        // Busy only while A is held: a game that waits in `halt` otherwise.
        std::fs::write(
            game.join("game.spk"),
            "import \"std/gb.spk\";
            u8 frames; u16 work;
            interrupt(vblank) void tick() { frames++; }
            void main() {
                IE = { .vblank = true }; enable_interrupts();
                while (true) {
                    halt();
                    P1 = 0x10;
                    if ((P1 & 1) == 0) { for (u8 i = 0; i < 200; i++) { work++; } }
                }
            }",
        )
        .unwrap();
        std::fs::write(
            game.join("shots/idle.txt"),
            "wait 5
",
        )
        .unwrap();
        let idle = measure_dir(&dir).unwrap();
        std::fs::write(
            game.join("shots/idle.txt"),
            "hold a
wait 5
",
        )
        .unwrap();
        let busy = measure_games(&dir).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(idle[0].program, "spin/");
        assert_eq!(idle[0].levels.len(), Setting::all().len());
        for ((_, quiet), (_, working)) in idle[0].levels.iter().zip(&busy[0].levels) {
            assert!(
                quiet.cycles < 2_000 && working.cycles > 5 * 2_000,
                "{quiet:?} {working:?}"
            );
        }
    }

    #[test]
    fn wrong_results_are_caught() {
        assert!(
            measure("bad.spk", "u8 t[2]; u16 main() { u8 i = 5; return t[i]; }")
                .unwrap_err()
                .contains("interpreter stopped")
        );
    }
}
