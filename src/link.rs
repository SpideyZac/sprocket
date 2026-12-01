//! The linker: lays out each ROM bank's code and data, resolves labels to addresses, and builds
//! the ROM image.
//!
//! A ROM without banking is one section from `0x150` to `0x8000`. A banked ROM has a section per
//! bank: bank 0 from `0x150` up to `0x4000`, always mapped, and each other bank in the window at
//! `0x4000`. Code may jump or call within its own bank and into bank 0; anything else goes
//! through a trampoline, which the code generator sets up before linking.

use std::collections::HashMap;

use crate::codegen::{Far, Item, Listing, far, rom_offset};
use crate::ir::SrcPos;
use crate::sm83::{Label, Op, Word};

/// One bank's code and data, placed from `base` and ending by `end`.
pub(crate) struct Section {
    pub bank: u16,
    pub base: u16,
    pub end: u16,
    pub items: Vec<Item>,
}

pub(crate) struct Linked {
    pub rom: Vec<u8>,
    /// Each label's bank and address.
    pub labels: HashMap<u32, (u16, u16)>,
    /// Where each source position's code starts.
    pub lines: Vec<(Far, SrcPos)>,
    pub listing: Option<Vec<Listing>>,
    /// Per section: the address after its last byte.
    pub ends: Vec<u16>,
}

/// The `jr` offset from an instruction at `at` to `target`, if it fits.
fn jr_offset(at: u16, target: u16) -> Option<i8> {
    i8::try_from(i32::from(target) - (i32::from(at) + 2)).ok()
}

/// Places one section's items: each label's address, each item's address, and which jumps take
/// the long form. With `relax`, jumps start short and grow until every one reaches; a jump out of
/// the section is always long.
fn layout(s: &Section, relax: bool) -> (HashMap<u32, u16>, Vec<u16>, Vec<bool>) {
    let mut long = vec![!relax; s.items.len()];
    let inside: std::collections::HashSet<u32> = s
        .items
        .iter()
        .filter_map(|i| match i {
            Item::Label(l) => Some(l.0),
            _ => None,
        })
        .collect();
    for (i, item) in s.items.iter().enumerate() {
        if let Item::Jump(_, l) = item
            && !inside.contains(&l.0)
        {
            long[i] = true;
        }
    }
    loop {
        let mut addrs = HashMap::new();
        let mut starts = Vec::with_capacity(s.items.len());
        let mut at = u32::from(s.base);
        for (item, &long) in s.items.iter().zip(&long) {
            starts.push(at as u16);
            if let Item::Label(l) = item {
                addrs.insert(l.0, at as u16);
            }
            at += item.size(long) as u32;
        }
        let mut grew = false;
        for (i, item) in s.items.iter().enumerate() {
            if let Item::Jump(_, l) = item
                && !long[i]
                && jr_offset(starts[i], addrs[&l.0]).is_none()
            {
                long[i] = true;
                grew = true;
            }
        }
        if !grew {
            return (addrs, starts, long);
        }
    }
}

/// Bytes the items take, at most: jumps out of them long, the rest relaxed as `relax` says.
pub(crate) fn size(items: Vec<Item>, relax: bool) -> u32 {
    let s = Section {
        bank: 0,
        base: 0,
        end: 0,
        items,
    };
    let (_, starts, long) = layout(&s, relax);
    match (s.items.last(), starts.last()) {
        (Some(last), Some(&at)) => u32::from(at) + last.size(*long.last().unwrap()) as u32,
        _ => 0,
    }
}

/// Builds a ROM of `banks` banks from the sections. `names` label the listing, which is kept
/// when `listing` is set.
pub(crate) fn link(
    sections: &[Section],
    banks: usize,
    relax: bool,
    names: &HashMap<u32, String>,
    listing: bool,
) -> Result<Linked, String> {
    let laid: Vec<_> = sections.iter().map(|s| layout(s, relax)).collect();
    let mut labels = HashMap::new();
    for (s, (addrs, _, _)) in sections.iter().zip(&laid) {
        for (&l, &a) in addrs {
            labels.insert(l, (s.bank, a));
        }
    }
    let flat = sections.len() == 1;
    let place = |l: Label| labels[&l.0];
    let resolve = |l: Label| place(l).1;
    let mut rom = vec![0u8; banks * 0x4000];
    let mut lines = Vec::new();
    let mut out = listing.then(|| vec![Listing::Label("start".into())]);
    let mut ends = Vec::new();
    for (s, (_, starts, long)) in sections.iter().zip(&laid) {
        // Control can go within the bank, or into bank 0, which is always mapped.
        let reaches = |l: Label| {
            let bank = place(l).0;
            flat || bank == s.bank || bank == 0
        };
        let show = |op: Op| match op.word() {
            Some(Word::Label(l, off)) => {
                let text = op
                    .with_word(Word::Abs(resolve(l).wrapping_add(off)))
                    .to_string();
                match (names.get(&l.0), off) {
                    (Some(n), 0) => format!("{text} ; {n}"),
                    (Some(n), off) => format!("{text} ; {n}+{off}"),
                    (None, _) => text,
                }
            }
            _ => op.to_string(),
        };
        let mut code = Vec::new();
        for ((item, &at), &long) in s.items.iter().zip(starts).zip(long) {
            let start = code.len();
            let here = far(s.bank, at);
            let mut text = None;
            match item {
                Item::Label(l) => {
                    if let (Some(out), Some(n)) = (&mut out, names.get(&l.0)) {
                        out.push(Listing::Label(n.clone()));
                    }
                }
                Item::Loc(p) => {
                    lines.push((here, *p));
                    if let Some(out) = &mut out {
                        out.push(Listing::Pos(*p));
                    }
                }
                Item::Piece(_) | Item::Site(_) => {}
                Item::Op(op) => {
                    if let Op::Call(_, Word::Label(l, _)) | Op::Jp(_, Word::Label(l, _)) = op {
                        assert!(reaches(*l), "a jump or call to another bank at {here:#X}");
                    }
                    op.encode(&resolve, &mut code);
                    text = Some(show(*op));
                }
                Item::Jump(cc, l) => {
                    assert!(reaches(*l), "a jump to another bank at {here:#X}");
                    let jump = Op::Jp(*cc, Word::Label(*l, 0));
                    if long {
                        jump.encode(&resolve, &mut code);
                        text = Some(show(jump));
                    } else {
                        let off = jr_offset(at, resolve(*l)).expect("layout checked the range");
                        Op::Jr(*cc, off).encode(&resolve, &mut code);
                        text = Some(show(jump).replacen("jp", "jr", 1));
                    }
                }
                Item::LdBank(r, l, high) => {
                    let [lo, hi] = place(*l).0.to_le_bytes();
                    Op::LdI(*r, if *high { hi } else { lo }).encode(&resolve, &mut code);
                    let name = names.get(&l.0).map_or("?", String::as_str);
                    let part = if *high { "BANK_HIGH" } else { "BANK" };
                    text = Some(format!("{} ; {part}({name})", Op::LdI(*r, code[start + 1])));
                }
                Item::Bytes(b) => code.extend(b),
                Item::Word(w) => {
                    let v = match *w {
                        Word::Abs(a) => a,
                        Word::Label(l, off) => resolve(l).wrapping_add(off),
                    };
                    code.extend(v.to_le_bytes());
                }
            }
            let Some(out) = &mut out else { continue };
            if let Some(text) = text {
                out.push(Listing::Code {
                    addr: here,
                    bytes: code[start..].to_vec(),
                    text,
                });
            } else {
                for (i, chunk) in code[start..].chunks(8).enumerate() {
                    let bytes: Vec<String> = chunk.iter().map(|b| format!("${b:02X}")).collect();
                    out.push(Listing::Code {
                        addr: here + 8 * i as u32,
                        bytes: chunk.to_vec(),
                        text: format!("db {}", bytes.join(", ")),
                    });
                }
            }
        }
        let end = u32::from(s.base) + code.len() as u32;
        if end > u32::from(s.end) {
            return Err(if flat {
                format!(
                    "the program needs {end} bytes of ROM, but only {} fit without bank switching",
                    s.end
                )
            } else {
                format!(
                    "bank {} needs {} bytes, but holds {}",
                    s.bank,
                    end - u32::from(s.base),
                    s.end - s.base
                )
            });
        }
        let offset = rom_offset(far(s.bank, s.base));
        rom[offset..offset + code.len()].copy_from_slice(&code);
        ends.push(end as u16);
    }
    Ok(Linked {
        rom,
        labels,
        lines,
        listing: out,
        ends,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sm83::{Cond, R8};

    fn section(bank: u16, base: u16, items: Vec<Item>) -> Section {
        Section {
            bank,
            base,
            end: if bank == 0 { 0x4000 } else { 0x8000 },
            items,
        }
    }

    #[test]
    fn banks_resolve_and_jumps_relax() {
        let names = HashMap::from([(1, "f".to_string()), (2, "data".to_string())]);
        let sections = [
            section(
                0,
                0x150,
                vec![
                    Item::Label(Label(0)),
                    Item::LdBank(R8::A, Label(1), false),
                    Item::Jump(Some(Cond::Z), Label(0)),
                    Item::Op(Op::Ld16(crate::sm83::R16::Hl, Word::Label(Label(2), 1))),
                ],
            ),
            section(
                3,
                0x4000,
                vec![
                    Item::Label(Label(1)),
                    Item::Op(Op::Call(None, Word::Label(Label(0), 0))),
                    Item::Label(Label(2)),
                    Item::Bytes(vec![7, 8]),
                ],
            ),
        ];
        let l = link(&sections, 4, true, &names, true).unwrap();
        assert_eq!(l.labels[&1], (3, 0x4000));
        assert_eq!(l.labels[&2], (3, 0x4003));
        assert_eq!(
            &l.rom[0x150..0x157],
            &[0x3E, 3, 0x28, 0xFC, 0x21, 0x04, 0x40]
        );
        assert_eq!(
            &l.rom[3 * 0x4000..3 * 0x4000 + 5],
            &[0xCD, 0x50, 0x01, 7, 8]
        );
        assert_eq!(l.ends, [0x157, 0x4005]);
        let text: Vec<String> = l
            .listing
            .unwrap()
            .iter()
            .filter_map(|x| match x {
                Listing::Code { addr, text, .. } => Some(format!("{addr:X} {text}")),
                _ => None,
            })
            .collect();
        assert_eq!(text[0], "150 ld a, $03 ; BANK(f)");
        assert_eq!(text[3], "34000 call $0150");
        assert_eq!(
            size(vec![Item::Jump(None, Label(9))], true),
            3,
            "a jump to a label outside is long"
        );
    }

    #[test]
    #[should_panic(expected = "a jump or call to another bank")]
    fn calls_between_banks_are_refused() {
        let sections = [
            section(1, 0x4000, vec![Item::Label(Label(0))]),
            section(
                2,
                0x4000,
                vec![Item::Op(Op::Call(None, Word::Label(Label(0), 0)))],
            ),
        ];
        let _ = link(&sections, 4, true, &HashMap::new(), false);
    }

    #[test]
    fn a_full_bank_is_an_error() {
        let s = Section {
            bank: 2,
            base: 0x4000,
            end: 0x4002,
            items: vec![Item::Bytes(vec![0; 3])],
        };
        let e = link(
            &[section(0, 0x150, vec![]), s],
            4,
            true,
            &HashMap::new(),
            false,
        );
        assert_eq!(e.err().unwrap(), "bank 2 needs 3 bytes, but holds 2");
    }
}
