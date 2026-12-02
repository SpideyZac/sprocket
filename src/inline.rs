//! Inlining: replaces a call with a copy of the callee's body, for `-O2` and above.
//!
//! Functions are visited callees first, so a callee's own calls are settled before it is copied.
//! Each call is weighed with the cost model: a callee with a single call left always goes in
//! (its body leaves the ROM), for size only when the call costs more than the body, and for speed
//! when the body is small. `inline` and `noinline` decide by themselves. Calls that never ran
//! in the profile, or that only lead to a trap, are weighed for size; calls among the hottest
//! code in the profile get twice the room, as in `hot` functions.
//!
//! The copy keeps the call's meaning exactly. Arguments become copies into the callee's registers
//! and its parameter slots, evaluated where the call was; each `return` becomes a jump past the
//! call that sets its result. The callee's registers and slots become new ones in the caller, so
//! nothing it does touches the caller's own values. Frames are static, so its slots overlap
//! nothing of the caller's either way.

use crate::cost;
use crate::freq::{self, Counts};
use crate::ir::*;
use crate::opt::{Aim, Bisect, OptLevel, Report};

/// How many more bytes than a call costs a callee may have, when inlining for speed.
fn speed_limit(level: OptLevel) -> u32 {
    match level {
        OptLevel::Ocycles => 120,
        _ => 40,
    }
}

/// A caller stops taking optional inlining past this many bytes.
const CALLER_LIMIT: u32 = 3000;

pub fn run(
    m: &mut Module,
    level: OptLevel,
    counts: Option<&Counts>,
    bisect: &Bisect,
    report: &mut Report,
) {
    let live = live(m);
    let mut sites = vec![0u32; m.fns.len()];
    for (f, func) in m.fns.iter().enumerate() {
        if live[f] {
            for_calls(func, |g| sites[g] += 1);
        }
    }
    let before = sites.clone();
    for f in bottom_up(m) {
        if live[f] {
            inline_into(m, f, level, counts, bisect, &mut sites, report);
        }
    }
    for (g, func) in m.fns.iter().enumerate() {
        if before[g] > 0 && sites[g] == 0 {
            report.note(&func.name, "left out: every call to it was inlined");
        }
    }
}

/// The functions that can run: `main`, the handlers, and what they call. Without a `main`,
/// every function.
fn live(m: &Module) -> Vec<bool> {
    let Some(main) = m.fn_named("main") else {
        return vec![true; m.fns.len()];
    };
    let mut seen = m.reach(main.0);
    for (f, func) in m.fns.iter().enumerate() {
        if func.interrupt.is_some() {
            for (g, r) in m.reach(f).into_iter().enumerate() {
                seen[g] |= r;
            }
        }
    }
    seen
}

fn for_calls(f: &Function, mut each: impl FnMut(usize)) {
    for inst in f.blocks.iter().flat_map(|b| &b.insts) {
        if let Inst::Call { func, .. } = inst {
            each(func.0);
        }
    }
}

/// Every function after all the functions it calls.
fn bottom_up(m: &Module) -> Vec<usize> {
    let mut order = Vec::with_capacity(m.fns.len());
    let mut done = vec![false; m.fns.len()];
    for root in 0..m.fns.len() {
        if done[root] {
            continue;
        }
        done[root] = true;
        let mut stack = vec![(root, callees(&m.fns[root]))];
        while let Some((f, rest)) = stack.last_mut() {
            match rest.pop() {
                Some(g) if !done[g] => {
                    done[g] = true;
                    let next = callees(&m.fns[g]);
                    stack.push((g, next));
                }
                Some(_) => {}
                None => {
                    order.push(*f);
                    stack.pop();
                }
            }
        }
    }
    order
}

fn callees(f: &Function) -> Vec<usize> {
    let mut out = Vec::new();
    for_calls(f, |g| {
        if !out.contains(&g) {
            out.push(g);
        }
    });
    out
}

fn inline_into(
    m: &mut Module,
    f: usize,
    level: OptLevel,
    counts: Option<&Counts>,
    bisect: &Bisect,
    sites: &mut [u32],
    report: &mut Report,
) {
    let mut b = 0;
    while b < m.fns[f].blocks.len() {
        let call = m.fns[f].blocks[b]
            .insts
            .iter()
            .enumerate()
            .find_map(|(i, inst)| match inst {
                Inst::Call { func, .. } => Some((i, func.0)),
                _ => None,
            })
            .filter(|&(i, g)| {
                let caller = &m.fns[f];
                let site = Site {
                    calls: sites[g],
                    weight: freq::weights(caller, counts)[b],
                    counts,
                };
                decide(
                    caller,
                    &caller.blocks[b].insts[i],
                    &m.fns[g],
                    level,
                    site,
                    report,
                ) && bisect.allow(|| format!("inline `{}` into `{}`", m.fns[g].name, caller.name))
            });
        // Calls left in place are skipped by splitting the block after them.
        let Some((i, g)) = call else {
            if let Some(i) = first_call(&m.fns[f].blocks[b]) {
                split(&mut m.fns[f], b, i + 1);
            }
            b += 1;
            continue;
        };
        let callee = m.fns[g].clone();
        sites[g] -= 1;
        for_calls(&callee, |h| sites[h] += 1);
        splice(&mut m.fns[f], b, i, &callee);
        // The block now ends with a jump into the copy; the copy and the rest of the block come
        // after it and are visited in turn.
        b += 1;
    }
}

fn first_call(block: &Block) -> Option<usize> {
    block
        .insts
        .iter()
        .position(|i| matches!(i, Inst::Call { .. }))
}

/// Moves the instructions from `at` on, and the terminator, into a new block that `b` jumps to.
fn split(f: &mut Function, b: usize, at: usize) {
    if at >= f.blocks[b].insts.len() {
        return;
    }
    let rest = f.blocks[b].insts.split_off(at);
    let next = BlockId(f.blocks.len() as u32);
    let term = std::mem::replace(&mut f.blocks[b].term, Term::Jump(next));
    f.blocks.push(Block { insts: rest, term });
}

/// A call being weighed: how many calls its callee has left, and how often it runs.
struct Site<'a> {
    calls: u32,
    weight: u64,
    counts: Option<&'a Counts>,
}

/// Whether to inline this call, noting the reason in the report either way.
fn decide(
    caller: &Function,
    call: &Inst,
    callee: &Function,
    level: OptLevel,
    site: Site,
    report: &mut Report,
) -> bool {
    let name = &callee.name;
    if callee.interrupt.is_some() {
        return false;
    }
    if let Some(b) = callee.bank
        && callee.bank != caller.bank
    {
        report.note(
            &caller.name,
            format!("kept the call to `{name}`: `bank({b})` puts it in bank {b}"),
        );
        return false;
    }
    match callee.hints.inline {
        Inline::Always => {
            report.note(&caller.name, format!("inlined `{name}`: it is `inline`"));
            return true;
        }
        Inline::Never => {
            report.note(
                &caller.name,
                format!("kept the call to `{name}`: it is `noinline`"),
            );
            return false;
        }
        Inline::Auto => {}
    }
    let body = cost::function(callee).bytes;
    let overhead = cost::call_overhead(caller, call).bytes;
    if site.calls == 1 {
        report.note(
            &caller.name,
            format!("inlined `{name}`: this is its only call"),
        );
        return true;
    }
    let grows = cost::function(caller).bytes + body > CALLER_LIMIT;
    let hot = caller.hints.heat == Heat::Hot
        || callee.hints.heat == Heat::Hot
        || freq::is_hot(site.weight, site.counts);
    let cold = site.weight == 0;
    let aim = if cold {
        Aim::Size
    } else {
        level.aim(caller.hints)
    };
    let (yes, why) = match aim {
        _ if body <= overhead => (
            true,
            format!("its {body} bytes take no more room than the call's {overhead}"),
        ),
        Aim::Size if cold => (
            false,
            format!(
                "its {body} bytes are more than the call's {overhead}, and the call never ran \
                 or leads only to a trap"
            ),
        ),
        Aim::Size => (
            false,
            format!("its {body} bytes are more than the call's {overhead}, optimizing for size"),
        ),
        Aim::Speed if grows => (
            false,
            format!("`{}` has reached {CALLER_LIMIT} bytes", caller.name),
        ),
        Aim::Speed => {
            let limit = speed_limit(level) * if hot { 2 } else { 1 };
            let extra = body - overhead;
            if extra <= limit {
                (
                    true,
                    format!("{extra} more bytes than the call, within {limit}"),
                )
            } else {
                (
                    false,
                    format!("{extra} more bytes than the call, over the limit of {limit}"),
                )
            }
        }
    };
    let text = if yes {
        format!("inlined `{name}`: {why}")
    } else {
        format!("kept the call to `{name}`: {why}")
    };
    report.note(&caller.name, text);
    yes
}

/// Replaces the call at `insts[i]` of block `b` with a copy of `g`.
fn splice(f: &mut Function, b: usize, i: usize, g: &Function) {
    let mut before = std::mem::take(&mut f.blocks[b].insts);
    let after = before.split_off(i + 1);
    let Some(Inst::Call { args, dst, .. }) = before.pop() else {
        unreachable!("the instruction is a call")
    };
    let regs = f.vregs.len() as u32;
    let slots = f.slots.len() as u32;
    let first = f.blocks.len() as u32;
    let cont = BlockId(first + g.blocks.len() as u32);
    f.vregs.extend(&g.vregs);
    f.slots.extend(&g.slots);
    let to = Renumber {
        reg: &|r| VReg(r.0 + regs),
        slot: &|s| SlotId(s.0 + slots),
        block: &|b| BlockId(b.0 + first),
    };
    let slot = |s: SlotId| Addr {
        base: Base::Slot((to.slot)(s)),
        offset: 0,
    };
    for (arg, param) in args.into_iter().zip(&g.params) {
        before.push(match (arg, *param) {
            (Arg::Value(src), Param::Reg(r)) => Inst::Copy {
                dst: (to.reg)(r),
                src,
            },
            (Arg::Value(src), Param::Scalar(s, width)) => Inst::Store {
                width,
                addr: slot(s),
                src,
                volatile: false,
            },
            (Arg::Mem(src), Param::Mem(s)) => Inst::MemCopy {
                dst: slot(s),
                src,
                len: g.slots[s.0 as usize],
                volatile: false,
            },
            _ => unreachable!("the IR verifier checks argument kinds"),
        });
    }
    let call_term = std::mem::replace(&mut f.blocks[b].term, Term::Jump(BlockId(first)));
    f.blocks[b].insts = before;
    for block in &g.blocks {
        let mut block = block.clone();
        for inst in &mut block.insts {
            to.inst(inst);
        }
        to.term(&mut block.term);
        if let Term::Return(value) = &block.term {
            match (value, &dst) {
                (Some(RetVal::Value(src)), Some(Dest::Reg(d))) => {
                    block.insts.push(Inst::Copy { dst: *d, src: *src })
                }
                (Some(RetVal::Mem(src)), Some(Dest::Mem(d))) => {
                    let Ret::Mem(len) = g.ret else {
                        unreachable!("the IR verifier checks returns")
                    };
                    block.insts.push(Inst::MemCopy {
                        dst: *d,
                        src: *src,
                        len,
                        volatile: false,
                    });
                }
                (_, None) => {}
                _ => unreachable!("the IR verifier checks call results"),
            }
            block.term = Term::Jump(cont);
        }
        f.blocks.push(block);
    }
    f.blocks.push(Block {
        insts: after,
        term: call_term,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interp::{Interp, Trace};
    use crate::opt::optimize;

    fn compile(src: &str) -> Module {
        let (files, diags) = crate::load::load_mem(&[("main.spk", src)]);
        assert!(diags.is_empty(), "{diags:?}");
        let (program, diags) = crate::sema::check(&files);
        assert!(diags.is_empty(), "{diags:?}");
        crate::build::build(&files, &program)
    }

    /// Optimizes at `level`, checks `main` and the globals agree with the original for each
    /// argument list, and returns the optimized module and its report.
    fn same(src: &str, level: OptLevel, args: &[&[u16]]) -> (Module, String) {
        let m = compile(src);
        let mut o = m.clone();
        let report = optimize(&mut o, level).to_string();
        o.verify().unwrap_or_else(|e| panic!("{e}\n{o}"));
        let main = m.fn_named("main").unwrap();
        for a in args {
            let mut before = Interp::new(&m, Trace::default()).unwrap();
            let mut after = Interp::new(&o, Trace::default()).unwrap();
            assert_eq!(before.call(main, a), after.call(main, a), "{a:?}\n{m}\n{o}");
            for g in 0..m.globals.len() {
                assert_eq!(before.global(GlobalId(g)), after.global(GlobalId(g)), "{o}");
            }
        }
        (o, report)
    }

    fn calls(m: &Module, f: &str) -> Vec<String> {
        let f = &m.fns[m.fn_named(f).unwrap().0];
        let mut out = Vec::new();
        for_calls(f, |g| out.push(m.fns[g].name.clone()));
        out
    }

    /// A call the profile says never ran is weighed for size; one among the hottest gets twice
    /// the room.
    #[test]
    fn profiles_weigh_calls() {
        let body = "g = g ^ 5; g = g + 9; g = g - 2; g = g ^ 3; g = g + 4; g = g ^ 6; g = g + 1;";
        let src = format!(
            "u8 g;
            void work() {{ {body} }}
            void main(u8 x) {{
                if (x == 1) {{
                    work();
                }}
                work();
                work();
            }}"
        );
        let m = compile(&src);
        let rare = SrcPos {
            file: 0,
            at: src.find("work();").unwrap() as u32,
        };
        for (rare_count, inlined) in [(0, 2), (100, 3)] {
            let counts: Counts = m
                .fns
                .iter()
                .flat_map(|f| f.blocks.iter().flat_map(|b| &b.insts))
                .filter_map(|i| match i {
                    Inst::Pos(p) => Some((*p, if *p == rare { rare_count } else { 100 })),
                    _ => None,
                })
                .collect();
            let mut o = m.clone();
            let report =
                crate::opt::optimize_with(&mut o, OptLevel::O2, Some(&counts), &Bisect::default())
                    .to_string();
            assert_eq!(calls(&o, "main").len(), 3 - inlined, "{report}");
            if rare_count == 0 {
                assert!(report.contains("the call never ran"), "{report}");
            }
            let main = o.fn_named("main").unwrap();
            for x in [0, 1] {
                let mut before = Interp::new(&m, Trace::default()).unwrap();
                let mut after = Interp::new(&o, Trace::default()).unwrap();
                assert_eq!(before.call(main, &[x]), after.call(main, &[x]));
                assert_eq!(before.global(GlobalId(0)), after.global(GlobalId(0)));
            }
        }
    }

    #[test]
    fn small_functions_go_inline_with_their_returns() {
        let src = "u8 g;
            u8 clamp(u8 v, u8 hi) { if (v > hi) { return hi; } return v; }
            void bump(u8 k) { g += k; }
            u16 main(u8 x) {
                u16 s = 0;
                for (u8 i = 0; i < 5; i++) { s += clamp(x + i, 100); bump(i); }
                return s + clamp(x, 3);
            }";
        for level in [OptLevel::O2, OptLevel::Ocycles] {
            let (o, report) = same(src, level, &[&[0], &[98], &[255]]);
            assert!(calls(&o, "main").is_empty(), "{o}");
            assert!(report.contains("inlined `clamp`"), "{report}");
            assert!(
                report.contains("inlined `bump`: this is its only call"),
                "{report}"
            );
        }
    }

    #[test]
    fn aggregates_and_parameters_in_memory() {
        let src = "struct P { u8 x; u16 y; }
            P g;
            P make(u8 k) { P r = {k, (u16)k * 3}; if (k == 0) { return g; } return r; }
            u16 sum(P p) { p.x += 1; return p.y + p.x; }
            u8 peek(u8 v) { u8* q = &v; *q += 2; return v; }
            u16 main(u8 k) {
                g = make(k + 1);
                P a = make(k);
                u16 t = sum(a) + sum(g) + peek(k) + peek(1);
                return t + a.x + g.y;
            }";
        for level in &OptLevel::ALL[2..] {
            let (o, _) = same(src, *level, &[&[0], &[7], &[255]]);
            o.verify().unwrap();
        }
    }

    #[test]
    fn attributes_and_goals_decide() {
        let src = "u8 g;
            noinline u8 tiny(u8 v) { return v + 1; }
            inline u16 big(u16 v) {
                u16 s = v;
                for (u8 i = 0; i < 4; i++) { s = s * 3 + i; g ^= (u8)s; }
                return s / 7 + s % 5;
            }
            u16 mid(u16 v) { g += 1; return v * 5 + g; }
            u16 main(u16 x) {
                return tiny((u8)x) + big(x) + big(x + 1) + mid(x) + mid(x * 2) + tiny(3);
            }";
        let (o, report) = same(src, OptLevel::Os, &[&[0], &[1234]]);
        assert_eq!(calls(&o, "main"), ["tiny", "mid", "mid", "tiny"], "{o}");
        assert!(
            report.contains("kept the call to `tiny`: it is `noinline` (2 times)"),
            "{report}"
        );
        assert!(
            report.contains("inlined `big`: it is `inline` (2 times)"),
            "{report}"
        );
        assert!(report.contains("optimizing for size"), "{report}");
        let (o, _) = same(src, OptLevel::O2, &[&[0], &[1234]]);
        assert_eq!(calls(&o, "main"), ["tiny", "tiny"], "{o}");
        let cold = src.replace("u16 main", "cold u16 main");
        let (o, _) = same(&cold, OptLevel::O2, &[&[9]]);
        assert_eq!(calls(&o, "main"), ["tiny", "mid", "mid", "tiny"], "{o}");
    }

    #[test]
    fn callees_inline_first_and_handlers_take_copies() {
        let src = "u8 hits;
            u8 twice(u8 v) { return v * 2; }
            u8 quad(u8 v) { return twice(twice(v)); }
            interrupt(vblank) void tick() { hits += quad(1) + quad(hits); }
            u8 thrice(u8 v) { return v * 3; }
            u8 main(u8 x) { return thrice(x) + thrice(x + 1); }";
        let (o, _) = same(src, OptLevel::O2, &[&[3]]);
        assert!(calls(&o, "main").is_empty(), "{o}");
        assert!(calls(&o, "tick").is_empty(), "{o}");
    }
}
