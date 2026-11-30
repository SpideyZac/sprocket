//! Outlining for `-Oz`: an instruction sequence that appears several times in the program's
//! functions becomes one shared subroutine, and each copy a call to it. That trades a call and a
//! return (10 cycles) for the bytes of all but one copy.
//!
//! Only straight-line instructions move: no jumps, calls, returns, or stack operations, nothing
//! that reads `SP`, and no `di`, `ei`, `halt`, or `stop`. A call and a return leave the flags and
//! every register but `SP` as they were, so the sequence does exactly what it did in place. The
//! subroutines call nothing, so each adds at most one return address to the stack, as a runtime
//! routine called at the same point would.

use std::collections::HashMap;

use crate::codegen::Item;
use crate::ir::SrcPos;
use crate::sm83::{Label, Op, R16, Word};

/// The longest sequence considered, in instructions.
const LONGEST: usize = 12;

fn movable(op: &Op) -> bool {
    !matches!(
        op,
        Op::Stop
            | Op::Halt
            | Op::Di
            | Op::Ei
            | Op::LdSpHl
            | Op::StSp(_)
            | Op::LdHlSp(_)
            | Op::AddSp(_)
            | Op::Push(_)
            | Op::Pop(_)
            | Op::Ld16(R16::Sp, _)
            | Op::Inc16(R16::Sp)
            | Op::Dec16(R16::Sp)
            | Op::AddHl(R16::Sp)
            | Op::Jp(..)
            | Op::JpHl
            | Op::Jr(..)
            | Op::Call(..)
            | Op::Ret(_)
            | Op::Reti
            | Op::Rst(_)
    )
}

/// Bytes saved by sharing `count` copies of a `bytes`-long sequence: each copy becomes a 3-byte
/// call, and the subroutine adds the sequence once and a 1-byte return.
fn saving(bytes: usize, count: usize) -> isize {
    let (bytes, count) = (bytes as isize, count as isize);
    (count - 1) * bytes - 3 * count - 1
}

/// Outlines repeated sequences in `items[from..]`. New labels come from `next_label`. Returns
/// the subroutines' code, to place with the program's code, and their labels.
pub(crate) fn run(
    items: &mut Vec<Item>,
    from: usize,
    next_label: &mut u32,
) -> (Vec<Item>, Vec<Label>) {
    // Source positions take no space, so they come out first and go back in after, each before
    // the instruction it was before (or the call that replaced it).
    let before = items[..from]
        .iter()
        .filter(|i| matches!(i, Item::Loc(_)))
        .count();
    let from = from - before;
    let mut locs = Vec::new();
    let mut stripped = Vec::with_capacity(items.len());
    for item in items.drain(..) {
        match item {
            Item::Loc(p) => locs.push((stripped.len(), p)),
            item => stripped.push(item),
        }
    }
    let result = outline(&mut stripped, from, next_label, &mut locs);
    let mut locs = locs.into_iter().peekable();
    for (i, item) in stripped.into_iter().enumerate() {
        while let Some((_, p)) = locs.next_if(|l| l.0 <= i) {
            items.push(Item::Loc(p));
        }
        items.push(item);
    }
    items.extend(locs.map(|(_, p)| Item::Loc(p)));
    result
}

fn outline(
    items: &mut Vec<Item>,
    from: usize,
    next_label: &mut u32,
    locs: &mut [(usize, SrcPos)],
) -> (Vec<Item>, Vec<Label>) {
    let mut subroutines = Vec::new();
    let mut labels = Vec::new();
    // Each round shares every sequence it can, best first, without overlaps; calls it adds split
    // the code, so the next round looks again.
    loop {
        let mut candidates: Vec<(isize, Vec<Op>, Vec<usize>)> = Vec::new();
        for n in 2..=LONGEST {
            let mut seen: HashMap<Vec<Op>, Vec<usize>> = HashMap::new();
            for i in from..items.len().saturating_sub(n - 1) {
                let seq: Option<Vec<Op>> = items[i..i + n]
                    .iter()
                    .map(|it| match it {
                        Item::Op(op) if movable(op) => Some(*op),
                        _ => None,
                    })
                    .collect();
                let Some(seq) = seq else { continue };
                let starts = seen.entry(seq).or_default();
                if starts.last().is_none_or(|&s| s + n <= i) {
                    starts.push(i);
                }
            }
            candidates.extend(seen.into_iter().filter_map(|(seq, starts)| {
                let bytes: usize = seq.iter().map(Op::size).sum();
                let gain = saving(bytes, starts.len());
                (gain > 0).then_some((gain, seq, starts))
            }));
        }
        // A fixed order whatever the hash map's: the same program always builds the same ROM.
        candidates.sort_by(|a, b| {
            (b.0.cmp(&a.0))
                .then_with(|| a.2.cmp(&b.2))
                .then_with(|| a.1.len().cmp(&b.1.len()))
        });
        let mut taken = vec![false; items.len()];
        let mut replace: Vec<(usize, usize, Label)> = Vec::new();
        for (_, seq, starts) in candidates {
            let n = seq.len();
            let free: Vec<usize> = starts
                .into_iter()
                .filter(|&s| !taken[s..s + n].iter().any(|&t| t))
                .collect();
            let bytes: usize = seq.iter().map(Op::size).sum();
            if saving(bytes, free.len()) <= 0 {
                continue;
            }
            let label = Label(*next_label);
            *next_label += 1;
            for &s in &free {
                taken[s..s + n].iter_mut().for_each(|t| *t = true);
                replace.push((s, n, label));
            }
            subroutines.push(Item::Label(label));
            subroutines.extend(seq.into_iter().map(Item::Op));
            subroutines.push(Item::Op(Op::Ret(None)));
            labels.push(label);
        }
        if replace.is_empty() {
            break;
        }
        replace.sort_by_key(|r| std::cmp::Reverse(r.0));
        for (s, n, label) in replace {
            items.splice(s..s + n, [Item::Op(Op::Call(None, Word::Label(label, 0)))]);
            for (at, _) in locs.iter_mut() {
                if *at >= s + n {
                    *at -= n - 1;
                } else if *at > s {
                    *at = s;
                }
            }
        }
    }
    (subroutines, labels)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sm83::{Alu, R8};

    #[test]
    fn repeats_become_one_subroutine() {
        let seq = [
            Op::LdAAbs(Word::Abs(0xC000)),
            Op::ArithI(Alu::Add, 3),
            Op::StAAbs(Word::Abs(0xC001)),
            Op::Ld(R8::B, R8::A),
        ];
        let mut items = vec![Item::Op(Op::Nop)];
        for _ in 0..3 {
            items.extend(seq.iter().copied().map(Item::Op));
            items.push(Item::Op(Op::Push(crate::sm83::Stk::Bc)));
        }
        let mut next = 100;
        let (subs, labels) = run(&mut items, 0, &mut next);
        assert_eq!(labels, [Label(100)]);
        let calls = items
            .iter()
            .filter(|i| matches!(i, Item::Op(Op::Call(None, Word::Label(Label(100), 0)))))
            .count();
        assert_eq!(calls, 3);
        assert_eq!(subs.len(), seq.len() + 2);
        // A push is never moved.
        assert!(!subs.iter().any(|i| matches!(i, Item::Op(Op::Push(_)))));
    }

    #[test]
    fn source_positions_neither_block_nor_get_lost() {
        let seq = [
            Op::LdAAbs(Word::Abs(0xC000)),
            Op::ArithI(Alu::Add, 3),
            Op::StAAbs(Word::Abs(0xC001)),
        ];
        let pos = |at| Item::Loc(SrcPos { file: 0, at });
        let mut items = vec![Item::Op(Op::Nop)];
        for i in 0..3 {
            items.push(pos(10 * i));
            items.push(Item::Op(seq[0]));
            items.push(pos(10 * i + 1));
            items.extend(seq[1..].iter().copied().map(Item::Op));
            items.push(Item::Op(Op::Push(crate::sm83::Stk::Bc)));
        }
        items.push(pos(99));
        let mut next = 100;
        run(&mut items, 0, &mut next);
        let shown: Vec<String> = items
            .iter()
            .map(|i| match i {
                Item::Loc(p) => format!("@{}", p.at),
                Item::Op(Op::Call(..)) => "call".into(),
                Item::Op(Op::Push(_)) => "push".into(),
                Item::Op(op) => op.to_string(),
                _ => "?".into(),
            })
            .collect();
        assert_eq!(
            shown.join(" "),
            "nop @0 @1 call push @10 @11 call push @20 @21 call push @99"
        );
    }
}
