//! Budgets: `cycles(n)` and `bytes(n)` on functions, checked against the compiled ROM, and limits
//! on the whole program's ROM and RAM.
//!
//! A function that surely breaks its budget is an error: code bigger than `bytes(n)`, or a
//! fastest path slower than `cycles(n)`. One that may break it is a warning: a slowest path over
//! the budget, or no telling how slow it can be.

use crate::codegen::{Code, Rom, Usage};
use crate::diag::Diagnostic;
use crate::ir::Module;
use crate::load::SourceFile;
use crate::timing::{Cost, Max, Timing, Why};

/// Checks every function's budgets. Diagnostics carry the file they are in.
pub fn check(m: &Module, files: &[SourceFile], rom: &Rom) -> Vec<(usize, Diagnostic)> {
    let mut out = Vec::new();
    let mut timing = Timing::new(rom);
    let place = |a: crate::codegen::Far| match rom.debug.pos_at(a) {
        Some(p) => {
            let file = &files[p.file as usize];
            let line = file.src[..p.at as usize].matches('\n').count() + 1;
            let path = file.path.display().to_string().replace('\\', "/");
            format!("{path}:{line}")
        }
        None => "in the runtime routines".into(),
    };
    for (f, func) in m.fns.iter().enumerate() {
        let name = &func.name;
        let code = rom
            .debug
            .code
            .iter()
            .find(|(_, c)| *c == Code::Function(f))
            .map(|(r, _)| r.clone());
        if let (Some((n, span)), Some(code)) = (&func.budget.bytes, &code) {
            let size = code.end - code.start;
            if size > *n {
                let d = Diagnostic::error(
                    format!("`{name}` is {size} bytes, over its budget of {n}"),
                    span.clone(),
                )
                .with_help("`-Os` or `optimize(size)` make code smaller");
                out.push((func.file, d));
            }
        }
        let Some((n, span)) = &func.budget.cycles else {
            continue;
        };
        let cost = match func.interrupt {
            Some(_) => timing.handler(f),
            None => timing.function(f),
        };
        let Some(cost) = cost else { continue };
        let what = if func.interrupt.is_some() {
            "handling its interrupt"
        } else {
            "a call"
        };
        let d = match (cost.min, cost.max) {
            (None, _) => Diagnostic::error(
                format!("`{name}` never returns, so it cannot keep to a budget of {n} cycles"),
                span.clone(),
            ),
            (Some(min), _) if min > *n => Diagnostic::error(
                format!("{what} of `{name}` takes at least {min} cycles, over its budget of {n}"),
                span.clone(),
            ),
            (Some(min), Max::Cycles(max)) if max > *n => Diagnostic::warning(
                format!("{what} of `{name}` may take up to {max} cycles, over its budget of {n}"),
                span.clone(),
            )
            .with_help(format!("it takes at least {min}")),
            (Some(_), Max::Unbounded(why)) => {
                let (reason, help) = match why {
                    Why::Loop(a) => (
                        format!("the loop at {} has no bound it can see", place(a)),
                        "a loop has one when a counter steps by a constant each time round and \
                         is compared with something the loop leaves alone",
                    ),
                    Why::Wait(a) => (
                        format!("it waits for an interrupt at {}", place(a)),
                        "`halt` waits as long as the next interrupt takes",
                    ),
                    Why::Length(a) => (
                        format!("it copies or fills a length it cannot see at {}", place(a)),
                        "this is a compiler limitation; please report it",
                    ),
                    Why::Unknown(a) => (
                        format!("it jumps where the analysis cannot follow at {}", place(a)),
                        "this is a compiler limitation; please report it",
                    ),
                };
                Diagnostic::warning(
                    format!("cannot tell whether `{name}` keeps to {n} cycles: {reason}"),
                    span.clone(),
                )
                .with_help(help)
            }
            _ => continue,
        };
        out.push((func.file, d));
    }
    out
}

/// One line per function with a budget: what it takes and what it may.
pub fn report(m: &Module, rom: &Rom) -> String {
    let mut timing = Timing::new(rom);
    let mut out = String::new();
    for (f, func) in m.fns.iter().enumerate() {
        let b = &func.budget;
        if b.cycles.is_none() && b.bytes.is_none() {
            continue;
        }
        let mut parts = Vec::new();
        if let Some((n, _)) = b.cycles {
            let cost = match func.interrupt {
                Some(_) => timing.handler(f),
                None => timing.function(f),
            };
            parts.push(match cost {
                None => format!("cycles: not in the ROM, budget {n}"),
                Some(Cost { min: None, .. }) => format!("cycles: never returns, budget {n}"),
                Some(Cost {
                    min: Some(lo),
                    max: Max::Cycles(hi),
                }) => format!("cycles {lo}..{hi} of {n}"),
                Some(Cost { min: Some(lo), .. }) => format!("cycles {lo}..unbounded of {n}"),
            });
        }
        if let Some((n, _)) = b.bytes {
            let size = rom.usage.code[f];
            parts.push(format!("bytes {size} of {n}"));
        }
        out.push_str(&format!("  {:<24} {}\n", func.name, parts.join(", ")));
    }
    if out.is_empty() {
        return out;
    }
    format!("Budgets\n{out}")
}

/// Limits on the whole program, in bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Limits {
    pub rom: Option<u32>,
    /// Work RAM: globals, frames, and the stack.
    pub ram: Option<u32>,
    pub hram: Option<u32>,
}

impl Limits {
    /// Reads `--max-rom=N`, `--max-ram=N`, or `--max-hram=N`. `None` if `arg` is none of
    /// them, `Some(false)` if it is one with a bad number.
    pub fn flag(&mut self, arg: &str) -> Option<bool> {
        let (name, value) = arg.strip_prefix("--max-")?.split_once('=')?;
        let slot = match name {
            "rom" => &mut self.rom,
            "ram" => &mut self.ram,
            "hram" => &mut self.hram,
            _ => return None,
        };
        *slot = value.parse().ok();
        Some(slot.is_some())
    }

    /// What goes over the limits.
    pub fn check(&self, usage: &Usage) -> Vec<String> {
        let ram = usage.ram_globals + usage.ram_frames + usage.stack;
        [
            ("ROM", usage.rom, self.rom),
            ("work RAM", ram, self.ram),
            ("high RAM", usage.hram, self.hram),
        ]
        .into_iter()
        .filter_map(|(what, used, limit)| {
            let limit = limit?;
            (used > limit).then(|| {
                format!("the program uses {used} bytes of {what}, over its limit of {limit}")
            })
        })
        .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codegen::{self, OptLevel, Options};
    use crate::{build, load, sema};

    fn diags(src: &str, opt: OptLevel) -> Vec<String> {
        diags_banked(src, opt, false)
    }

    /// With `spread`, each function in a bank of its own.
    fn diags_banked(src: &str, opt: OptLevel, spread: bool) -> Vec<String> {
        let (files, diags) = load::load_mem(&[("main.spk", src)]);
        assert!(diags.is_empty(), "{diags:?}");
        let (program, diags) = sema::check(&files);
        assert!(diags.is_empty(), "{diags:?}");
        let module = build::build(&files, &program);
        let opts = Options {
            opt,
            spread: spread.then_some(1),
            ..Options::default()
        };
        let rom = codegen::compile(&module, &opts).unwrap();
        check(&module, &files, &rom)
            .into_iter()
            .map(|(_, d)| d.render("main.spk", src))
            .collect()
    }

    #[test]
    fn budgets_pass_fail_and_warn() {
        let base = "u8 g; u8 t[64];
            BUDGET noinline void f(u8 n) { for (u8 i = 0; i < 64; i++) { t[i] = n; } }
            void main() { f(3); }";
        for (opt, spread) in [
            (OptLevel::O0, false),
            (OptLevel::O1, false),
            (OptLevel::Os, false),
            (OptLevel::O1, true),
        ] {
            let with = |b: &str| diags_banked(&base.replace("BUDGET", b), opt, spread);
            assert_eq!(
                with("cycles(100000) bytes(1000)"),
                Vec::<String>::new(),
                "{opt:?}"
            );
            let small = with("bytes(5)");
            assert!(small[0].contains("error: `f` is "), "{small:?}");
            assert!(small[0].contains("over its budget of 5"), "{small:?}");
            let slow = with("cycles(50)");
            assert!(
                slow[0].contains("error: a call of `f` takes at least"),
                "{slow:?}"
            );
        }
        let maybe = diags(
            "u8 t[64]; cycles(300) noinline void f(u8 n) { for (u8 i = 0; i < n; i++) { t[i & 63] = i; } }
             void main() { f(3); }",
            OptLevel::O1,
        );
        assert!(
            maybe[0].contains("warning: a call of `f` may take up to"),
            "{maybe:?}"
        );
        let unknown = diags(
            "u8 g; cycles(300) noinline void f(u8 x) {\n while (x != 0) { x = x / 2; g++; }\n}
             void main() { f(9); }",
            OptLevel::O0,
        );
        assert!(
            unknown[0].contains(
                "warning: cannot tell whether `f` keeps to 300 cycles: the loop at main.spk:2"
            ),
            "{unknown:?}"
        );
        let never = diags(
            "u8 g; cycles(300) void main() { while (true) { g++; } }",
            OptLevel::O1,
        );
        assert!(
            never[0].contains("error: `main` never returns"),
            "{never:?}"
        );
    }

    #[test]
    fn handlers_count_their_entry() {
        let src = "u8 g; u8 IE_ at(0xFFFF);
            cycles(N) interrupt(vblank) void tick() { g++; }
            void main() { IE_ = 1; }";
        let ok = diags(&src.replace('N', "1140"), OptLevel::O0);
        assert!(ok.is_empty(), "{ok:?}");
        let tight = diags(&src.replace('N', "10"), OptLevel::O0);
        assert!(
            tight[0].contains("handling its interrupt of `tick` takes at least"),
            "{tight:?}"
        );
    }

    #[test]
    fn budget_attributes_are_checked() {
        let errors = |src: &str| -> Vec<String> {
            let (files, diags) = load::load_mem(&[("main.spk", src)]);
            assert!(diags.is_empty(), "{diags:?}");
            sema::check(&files)
                .1
                .into_iter()
                .map(|(_, d)| d.message)
                .collect()
        };
        assert_eq!(
            errors("u8 cycles; u8 bytes(u8 x) { return x; } void main() { cycles = bytes(1); }"),
            Vec::<String>::new()
        );
        assert_eq!(
            errors("cycles(0) void main() {}"),
            ["`cycles` needs a number from 1 to 4294967295"]
        );
        assert_eq!(
            errors("bytes(1 + 2) void main() {}"),
            ["`bytes` needs a number from 1 to 4294967295"]
        );
        assert_eq!(
            errors("cycles(5000000000) void main() {}"),
            ["`cycles` needs a number from 1 to 4294967295"]
        );
        assert_eq!(
            errors("bytes(3) u8 g; void main() {}"),
            ["only functions can be `bytes`"]
        );
        assert_eq!(
            errors("cycles(3) cycles(4) void main() {}"),
            ["`cycles` is repeated"]
        );
    }

    #[test]
    fn limits_read_flags_and_check_usage() {
        let mut l = Limits::default();
        assert_eq!(l.flag("--max-rom=100"), Some(true));
        assert_eq!(l.flag("--max-hram=x"), Some(false));
        assert_eq!(l.flag("--max-ram=2000"), Some(true));
        assert_eq!(l.flag("-O2"), None);
        let usage = Usage {
            rom: 150,
            ram_globals: 1000,
            ram_frames: 900,
            stack: 200,
            hram: 4,
            ..Usage::default()
        };
        assert_eq!(
            l.check(&usage),
            [
                "the program uses 150 bytes of ROM, over its limit of 100",
                "the program uses 2100 bytes of work RAM, over its limit of 2000",
            ]
        );
    }
}
