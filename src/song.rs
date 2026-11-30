//! hUGETracker songs (`.uge`, format versions 1 to 6) for `song("music.uge")`: read the file,
//! bring older versions up to version 6 as hUGETracker itself does, and pack the song into the
//! byte layout `std/sound.spk` plays.
//!
//! The packed layout, offsets little-endian from the start:
//! - 0: ticks per row (0 means 256); 1: order count (0 means 256); 2, 4, 6, 8: offsets of the
//!   orders, patterns, instruments, and tables.
//! - Orders: per order, the pattern each of the four channels plays.
//! - Patterns: 64 rows of 3 bytes: note (0-71, or 90 for none), instrument << 4 | effect, and
//!   effect parameter.
//! - Instruments: 15 duty, 15 wave, then 15 noise instruments of 6 bytes. Duty: `NR10`, `NRx1`,
//!   `NRx2`, the `NRx4` bits, its table (255 for none), 0. Wave: `NR31`, `NR32`, waveform, the
//!   `NR34` bits, table, 0. Noise: `NR42`, `NR41`, 8 for 7-bit noise else 0, the `NR44` bits,
//!   table, 0.
//! - Waves: 16 waveforms of 16 bytes, as wave RAM holds them.
//! - Tables (instrument subpatterns): 32 rows of 3 bytes: note (36 is no change; 90 none) with
//!   bit 7 the jump's bit 4, jump << 4 | effect, parameter. A jump to row j + 1 is j + 1; 0 goes
//!   on to the next row.

use std::collections::HashMap;

/// No note in a cell.
pub const NO_NOTE: u8 = 90;
/// Notes 0 (C3) to 71 (B7).
const NOTES: u32 = 72;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cell {
    pub note: u8,
    pub instrument: u8,
    /// In instrument tables: the row to jump to, plus one.
    pub jump: u8,
    pub effect: u8,
    pub param: u8,
}

const BLANK: Cell = Cell {
    note: NO_NOTE,
    instrument: 0,
    jump: 0,
    effect: 0,
    param: 0,
};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Instrument {
    pub length: u8,
    pub length_enabled: bool,
    pub volume: u8,
    pub volume_up: bool,
    pub volume_step: u8,
    pub sweep_time: u8,
    pub sweep_down: bool,
    pub sweep_shift: u8,
    pub duty: u8,
    pub output_level: u8,
    pub waveform: u8,
    pub seven_bit: bool,
    /// The instrument's subpattern, when enabled.
    pub table: Option<Vec<Cell>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Song {
    pub ticks_per_row: u8,
    pub duty: Vec<Instrument>,
    pub wave: Vec<Instrument>,
    pub noise: Vec<Instrument>,
    /// 16 waveforms of 32 four-bit samples.
    pub waves: Vec<[u8; 32]>,
    pub patterns: HashMap<u32, Vec<Cell>>,
    /// Per channel, the patterns in play order.
    pub orders: [Vec<u32>; 4],
}

struct Reader<'a> {
    data: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn bytes(&mut self, n: usize) -> Result<&[u8], String> {
        let b = self
            .data
            .get(self.at..self.at + n)
            .ok_or("the song file ends early")?;
        self.at += n;
        Ok(b)
    }

    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.bytes(1)?[0])
    }

    fn i32(&mut self) -> Result<i32, String> {
        let b = self.bytes(4)?;
        Ok(i32::from_le_bytes(b.try_into().expect("four bytes")))
    }

    /// A 32-bit field that must fit in `0..=max`.
    fn small(&mut self, max: u8, what: &str) -> Result<u8, String> {
        let v = self.i32()?;
        u8::try_from(v)
            .ok()
            .filter(|&v| v <= max)
            .ok_or_else(|| format!("bad {what} {v} in the song file"))
    }

    /// A Pascal short string: a length byte and 255 bytes of room.
    fn short_string(&mut self) -> Result<(), String> {
        self.bytes(256).map(|_| ())
    }

    /// A Pascal string with a 32-bit length.
    fn long_string(&mut self) -> Result<(), String> {
        let n = self.i32()?;
        let n = usize::try_from(n).map_err(|_| "bad string length in the song file")?;
        self.bytes(n).map(|_| ())
    }

    /// A pattern cell, or with `table` an instrument table row, whose instrument is unused.
    fn cell(&mut self, with_volume: bool, table: bool) -> Result<Cell, String> {
        let note = self.i32()?;
        let note = match note {
            0..=71 => note as u8,
            90 => NO_NOTE,
            _ => return Err(format!("bad note {note} in the song file")),
        };
        let instrument = if table {
            self.i32()?;
            0
        } else {
            self.small(15, "instrument")?
        };
        let jump = if with_volume {
            let v = self.i32()?;
            u8::try_from(v).map_err(|_| format!("bad jump {v} in the song file"))?
        } else {
            0
        };
        let effect = self.small(15, "effect")?;
        let param = self.u8()?;
        Ok(Cell {
            note,
            instrument,
            jump,
            effect,
            param,
        })
    }

    fn instrument(&mut self, version: i32, ticks: Option<u8>) -> Result<(u32, Instrument), String> {
        let kind = self.i32()? as u32;
        self.short_string()?;
        let mut i = Instrument {
            // hUGETracker keeps only the bits each register field has.
            length: self.i32()? as u8,
            length_enabled: self.u8()? != 0,
            volume: self.u8()? & 15,
            volume_up: self.small(1, "volume direction")? == 0,
            volume_step: self.u8()? & 7,
            sweep_time: self.i32()? as u8 & 7,
            sweep_down: self.small(1, "sweep direction")? == 1,
            sweep_shift: self.i32()? as u8 & 7,
            duty: self.u8()? & 3,
            output_level: self.i32()? as u8 & 3,
            waveform: self.i32()? as u8 & 15,
            ..Instrument::default()
        };
        if version < 6 {
            self.i32()?; // shift clock frequency, unused
        }
        i.seven_bit = self.small(1, "counter step")? == 1;
        if version < 6 {
            self.i32()?; // dividing ratio, unused
        }
        if (4..6).contains(&version) {
            let mut table = vec![BLANK; 64];
            let mut any = false;
            for row in table.iter_mut().skip(1).take(6) {
                let v = self.u8()? as i8;
                if !(-31..=32).contains(&v) {
                    return Err(format!("bad noise macro step {v} in the song file"));
                }
                any |= v != 0;
                row.note = (36 + v) as u8;
            }
            // The macro holds its last row, as hUGETracker converts it.
            let wrap = ticks.filter(|t| (1..=6).contains(t)).unwrap_or(7);
            table[usize::from(wrap) - 1].jump = wrap;
            if any {
                i.table = Some(table);
            }
        }
        if version >= 6 {
            let enabled = self.u8()? != 0;
            let table = (0..64)
                .map(|_| self.cell(true, true))
                .collect::<Result<Vec<_>, _>>()?;
            if enabled {
                i.table = Some(table);
            }
        }
        Ok((kind, i))
    }
}

/// Reads a `.uge` file.
pub fn read(data: &[u8]) -> Result<Song, String> {
    let mut r = Reader { data, at: 0 };
    let version = r.i32()?;
    if !(0..=6).contains(&version) {
        return Err(format!(
            "this is song format version {version}; hUGETracker versions 1 to 6 work"
        ));
    }
    for _ in 0..3 {
        r.short_string()?;
    }
    // The instruments come before the tempo that noise macros need, so read them twice.
    let start = r.at;
    let instruments =
        |r: &mut Reader, ticks: Option<u8>| -> Result<Vec<(u32, Instrument)>, String> {
            let n = if version < 3 { 15 } else { 45 };
            (0..n).map(|_| r.instrument(version, ticks)).collect()
        };
    instruments(&mut r, None)?;
    let stride = if version < 3 { 33 } else { 32 };
    let mut waves = Vec::new();
    for _ in 0..16 {
        let b = r.bytes(stride)?;
        let mut w = [0u8; 32];
        for (s, &v) in w.iter_mut().zip(b) {
            if v > 15 {
                return Err(format!("bad wave sample {v} in the song file"));
            }
            *s = v;
        }
        waves.push(w);
    }
    let ticks = r.i32()?;
    let ticks_per_row = u8::try_from(ticks)
        .ok()
        .filter(|&t| t > 0)
        .or((ticks == 256).then_some(0))
        .ok_or_else(|| format!("bad tempo of {ticks} ticks per row in the song file"))?;
    let after_tempo = r.at;
    r.at = start;
    let insts = instruments(&mut r, Some(ticks_per_row))?;
    r.at = after_tempo;
    if version >= 6 {
        r.u8()?; // timer tempo enabled
        r.i32()?; // timer divider
    }
    let count = r.i32()?;
    let count = u32::try_from(count).map_err(|_| "bad pattern count in the song file")?;
    let mut patterns = HashMap::new();
    for i in 0..count {
        let id = if version >= 5 { r.i32()? as u32 } else { i };
        let rows = (0..64)
            .map(|_| r.cell(version >= 6, false))
            .collect::<Result<Vec<_>, _>>()?;
        // GB Studio 3.0.2 and older could repeat an ID; the first one wins.
        patterns.entry(id).or_insert(rows);
    }
    let mut orders: [Vec<u32>; 4] = Default::default();
    for order in &mut orders {
        let n = r.i32()?;
        let n = usize::try_from(n).map_err(|_| "bad order count in the song file")?;
        for k in 0..n {
            let p = r.i32()? as u32;
            // The last entry is padding.
            if k + 1 < n {
                order.push(p);
            }
        }
    }
    if version >= 2 {
        for _ in 0..16 {
            r.long_string()?;
        }
    }
    if r.at != data.len() {
        return Err("the song file has extra bytes at the end".into());
    }
    let (mut duty, mut wave, mut noise) = banks(version, insts);
    // Only noise instruments had macros.
    if (4..6).contains(&version) {
        for i in duty.iter_mut().chain(wave.iter_mut()) {
            i.table = None;
        }
    }
    if version <= 3 {
        convert_noise_notes(&mut patterns, &orders[3]);
    }
    // Pattern instrument numbers index each channel's own bank.
    for list in [&mut duty, &mut wave, &mut noise] {
        list.truncate(15);
    }
    Ok(Song {
        ticks_per_row,
        duty,
        wave,
        noise,
        waves,
        patterns,
        orders,
    })
}

/// Splits instruments into the duty, wave, and noise banks. Before version 3 there was one list
/// of 15, each slot going to the bank of its own type, the other banks keeping defaults there.
fn banks(
    version: i32,
    insts: Vec<(u32, Instrument)>,
) -> (Vec<Instrument>, Vec<Instrument>, Vec<Instrument>) {
    if version >= 3 {
        let mut it = insts.into_iter().map(|(_, i)| i);
        let duty = it.by_ref().take(15).collect();
        let wave = it.by_ref().take(15).collect();
        return (duty, wave, it.collect());
    }
    let mut duty: Vec<Instrument> = (0..15)
        .map(|_| Instrument {
            duty: 2,
            volume: 15,
            sweep_down: true,
            output_level: 1,
            ..Instrument::default()
        })
        .collect();
    let mut wave: Vec<Instrument> = (0..15)
        .map(|i| Instrument {
            output_level: 1,
            waveform: i,
            ..Instrument::default()
        })
        .collect();
    let mut noise: Vec<Instrument> = (0..15)
        .map(|_| Instrument {
            volume: 15,
            output_level: 0,
            ..Instrument::default()
        })
        .collect();
    for (i, (kind, inst)) in insts.into_iter().enumerate() {
        match kind {
            0 => duty[i] = inst,
            1 => wave[i] = inst,
            2 => noise[i] = inst,
            _ => {}
        }
    }
    (duty, wave, noise)
}

/// Before version 4, a noise note named a frequency band directly. Each played note becomes the
/// note that makes the same noise now.
fn convert_noise_notes(patterns: &mut HashMap<u32, Vec<Cell>>, order: &[u32]) {
    let mut done = Vec::new();
    for id in order {
        if done.contains(id) {
            continue;
        }
        done.push(*id);
        let Some(rows) = patterns.get_mut(id) else {
            continue;
        };
        for c in rows.iter_mut() {
            if c.instrument == 0 || c.note == NO_NOTE {
                continue;
            }
            let k = PERIODS[usize::from(c.note)] >> 7;
            c.note = match k {
                0..=11 => 11 + 4 * k as u8,
                12 => 59,
                13 => 61,
                14 => 62,
                _ => 63,
            };
        }
    }
}

/// The period of each note, C3 to B7, as hUGEDriver plays them.
pub const PERIODS: [u16; NOTES as usize] = [
    44, 156, 262, 363, 457, 547, 631, 710, 786, 854, 923, 986, 1046, 1102, 1155, 1205, 1253, 1297,
    1339, 1379, 1417, 1452, 1486, 1517, 1546, 1575, 1602, 1627, 1650, 1673, 1694, 1714, 1732, 1750,
    1767, 1783, 1798, 1812, 1825, 1837, 1849, 1860, 1871, 1881, 1890, 1899, 1907, 1915, 1923, 1930,
    1936, 1943, 1949, 1954, 1959, 1964, 1969, 1974, 1978, 1982, 1985, 1988, 1992, 1995, 1998, 2001,
    2004, 2006, 2009, 2011, 2013, 2015,
];

const ROUTINE: u8 = 6;

/// Packs a song for `std/sound.spk`.
pub fn pack(song: &Song) -> Result<Vec<u8>, String> {
    let n = song.orders[0].len();
    if n == 0 {
        return Err("the song has no orders".into());
    }
    if song.orders.iter().any(|o| o.len() != n) {
        return Err("the song's channels have order lists of different lengths".into());
    }
    if n > 256 {
        return Err(format!("the song has {n} orders; 256 fit"));
    }
    // Patterns in order of first use.
    let mut used: Vec<u32> = Vec::new();
    for row in 0..n {
        for ch in &song.orders {
            if !used.contains(&ch[row]) {
                used.push(ch[row]);
            }
        }
    }
    if used.len() > 256 {
        return Err(format!("the song plays {} patterns; 256 fit", used.len()));
    }
    for id in &used {
        let rows = song
            .patterns
            .get(id)
            .ok_or_else(|| format!("the song plays pattern {id}, which it does not have"))?;
        for (r, c) in rows.iter().enumerate() {
            check_cell(c, || format!("pattern {id}, row {r}"))?;
        }
    }
    let mut tables: Vec<Vec<Cell>> = Vec::new();
    let mut table_of = |i: &Instrument, what: String| -> Result<u8, String> {
        let Some(t) = &i.table else { return Ok(255) };
        for (r, c) in t.iter().take(32).enumerate() {
            check_cell(c, || format!("{what}, table row {r}"))?;
            if c.jump > 32 {
                return Err(format!(
                    "{what}, table row {r}: jump {} past row 32",
                    c.jump
                ));
            }
        }
        if tables.len() == 255 {
            return Err("the song has too many instrument tables".into());
        }
        tables.push(t.clone());
        Ok((tables.len() - 1) as u8)
    };
    let mut inst = Vec::new();
    for (k, i) in song.duty.iter().enumerate() {
        let table = table_of(i, format!("duty instrument {}", k + 1))?;
        inst.extend([
            i.sweep_shift | u8::from(i.sweep_down) << 3 | i.sweep_time << 4,
            i.length & 63 | i.duty << 6,
            envelope(i),
            highmask(i),
            table,
            0,
        ]);
    }
    for (k, i) in song.wave.iter().enumerate() {
        let table = table_of(i, format!("wave instrument {}", k + 1))?;
        inst.extend([
            i.length,
            i.output_level << 5,
            i.waveform,
            highmask(i),
            table,
            0,
        ]);
    }
    for (k, i) in song.noise.iter().enumerate() {
        let table = table_of(i, format!("noise instrument {}", k + 1))?;
        inst.extend([
            envelope(i),
            i.length & 63,
            if i.seven_bit { 8 } else { 0 },
            highmask(i),
            table,
            0,
        ]);
    }
    let header = 10;
    let orders_at = header;
    let patterns_at = orders_at + 4 * n;
    let inst_at = patterns_at + 192 * used.len();
    let waves_at = inst_at + inst.len();
    let tables_at = waves_at + 256;
    let end = tables_at + 96 * tables.len();
    if end > 0xFFFF {
        return Err(format!("the packed song is {end} bytes; 65535 fit"));
    }
    let mut out = vec![song.ticks_per_row, n as u8];
    for at in [orders_at, patterns_at, inst_at, tables_at] {
        out.extend((at as u16).to_le_bytes());
    }
    for row in 0..n {
        for ch in &song.orders {
            out.push(used.iter().position(|&p| p == ch[row]).expect("collected") as u8);
        }
    }
    for id in &used {
        for c in &song.patterns[id] {
            out.extend([c.note, c.instrument << 4 | c.effect, c.param]);
        }
    }
    out.extend(inst);
    for w in &song.waves {
        out.extend(w.chunks(2).map(|p| p[0] << 4 | p[1]));
    }
    for t in &tables {
        for (r, c) in t.iter().take(32).enumerate() {
            // Row 31 always jumps, so a table never runs past its end.
            let jump = if r == 31 && c.jump == 0 { 1 } else { c.jump };
            out.extend([
                c.note | (jump & 0x10) << 3,
                (jump & 15) << 4 | c.effect,
                c.param,
            ]);
        }
    }
    debug_assert_eq!(out.len(), end);
    Ok(out)
}

fn envelope(i: &Instrument) -> u8 {
    i.volume_step | u8::from(i.volume_up) << 3 | i.volume << 4
}

fn highmask(i: &Instrument) -> u8 {
    0x80 | u8::from(i.length_enabled) << 6
}

fn check_cell(c: &Cell, at: impl Fn() -> String) -> Result<(), String> {
    if c.effect == ROUTINE && c.param != 0 {
        return Err(format!(
            "{}: effect 6 calls a routine of assembly code, which Sprocket cannot run",
            at()
        ));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Writes a version 6 song: one instrument of each kind, the given patterns, and orders.
    pub fn uge(ticks: i32, patterns: &[(i32, Vec<Cell>)], orders: [&[i32]; 4]) -> Vec<u8> {
        let mut out = Vec::new();
        let int = |out: &mut Vec<u8>, v: i32| out.extend(v.to_le_bytes());
        int(&mut out, 6);
        out.extend([0u8; 256 * 3]);
        let cell = |out: &mut Vec<u8>, c: &Cell| {
            for v in [
                i32::from(c.note),
                i32::from(c.instrument),
                i32::from(c.jump),
                i32::from(c.effect),
            ] {
                out.extend(v.to_le_bytes());
            }
            out.push(c.param);
        };
        for k in 0..45 {
            int(&mut out, k / 15);
            out.extend([0u8; 256]);
            int(&mut out, 3); // length
            out.push(1); // length enabled
            out.push(12); // volume
            int(&mut out, 1); // down
            out.push(2); // volume step
            int(&mut out, 3); // sweep time
            int(&mut out, 1); // sweep down
            int(&mut out, 2); // sweep shift
            out.push(1); // duty
            int(&mut out, 2); // output level
            int(&mut out, k % 15); // waveform
            int(&mut out, i32::from(k == 30)); // 7-bit noise for the first noise instrument
            out.push(u8::from(k == 0)); // a table for duty instrument 1
            for r in 0..64 {
                let c = if k == 0 && r == 0 {
                    Cell {
                        note: 40,
                        instrument: 0,
                        jump: 0,
                        effect: 0,
                        param: 0,
                    }
                } else if k == 0 && r == 1 {
                    Cell {
                        note: NO_NOTE,
                        instrument: 0,
                        jump: 2,
                        effect: 0,
                        param: 0,
                    }
                } else {
                    BLANK
                };
                cell(&mut out, &c);
            }
        }
        for w in 0..16u8 {
            out.extend((0..32).map(|s| (s + w) & 15));
        }
        int(&mut out, ticks);
        out.push(0);
        int(&mut out, 0);
        int(&mut out, patterns.len() as i32);
        for (id, rows) in patterns {
            int(&mut out, *id);
            for r in 0..64 {
                cell(&mut out, rows.get(r).unwrap_or(&BLANK));
            }
        }
        for o in orders {
            int(&mut out, o.len() as i32 + 1);
            for &p in o {
                int(&mut out, p);
            }
            int(&mut out, 0);
        }
        for _ in 0..16 {
            int(&mut out, 0);
        }
        out
    }

    pub fn note(note: u8, instrument: u8, effect: u8, param: u8) -> Cell {
        Cell {
            note,
            instrument,
            jump: 0,
            effect,
            param,
        }
    }

    #[test]
    fn reads_and_packs_version_6() {
        let file = uge(
            5,
            &[
                (7, vec![note(24, 1, 0xC, 0x08)]),
                (3, vec![note(NO_NOTE, 0, 0xF, 3)]),
            ],
            [&[7, 3], &[3, 3], &[3, 7], &[3, 3]],
        );
        let song = read(&file).unwrap();
        assert_eq!(song.ticks_per_row, 5);
        assert_eq!(song.orders[0], [7, 3]);
        assert_eq!(song.duty[0].volume, 12);
        assert!(!song.duty[0].volume_up);
        assert!(song.duty[0].table.is_some() && song.duty[1].table.is_none());
        assert!(song.noise[0].seven_bit);
        let p = pack(&song).unwrap();
        assert_eq!(p[..2], [5, 2]);
        let at = |i: usize| usize::from(u16::from_le_bytes([p[i], p[i + 1]]));
        let (orders, patterns, inst, tables) = (at(2), at(4), at(6), at(8));
        // Pattern 7 is first used, so it is pattern 0.
        assert_eq!(p[orders..orders + 8], [0, 1, 1, 1, 1, 1, 0, 1]);
        assert_eq!(p[patterns..patterns + 3], [24, 0x1C, 0x08]);
        assert_eq!(p[patterns + 192..patterns + 195], [NO_NOTE, 0x0F, 3]);
        // Duty instrument 1: sweep 3 down by 2, length 3 at duty 1, volume 12 down by 2.
        assert_eq!(p[inst..inst + 6], [0x3A, 0x43, 0xC2, 0xC0, 0, 0]);
        assert_eq!(p[inst + 6 + 4], 255, "no table");
        let wave = inst + 15 * 6;
        assert_eq!(p[wave..wave + 6], [3, 0x40, 0, 0xC0, 255, 0]);
        let noise = inst + 30 * 6;
        assert_eq!(p[noise..noise + 6], [0xC2, 3, 8, 0xC0, 255, 0]);
        assert_eq!(p[noise + 6 + 2], 0, "15-bit noise");
        let waves = inst + 45 * 6;
        assert_eq!(p[waves..waves + 2], [0x01, 0x23]);
        assert_eq!(p[waves + 16], 0x12);
        assert_eq!(p[tables..tables + 6], [40, 0, 0, NO_NOTE, 0x20, 0]);
        // Row 31 jumps back to row 0 when nothing else is set.
        assert_eq!(p[tables + 93..tables + 96], [NO_NOTE, 0x10, 0]);
        assert_eq!(p.len(), tables + 96);
    }

    #[test]
    fn errors() {
        let routine = uge(6, &[(0, vec![note(1, 0, 6, 1)])], [&[0]; 4]);
        assert_eq!(
            pack(&read(&routine).unwrap()),
            Err("pattern 0, row 0: effect 6 calls a routine of assembly code, which Sprocket cannot run".into())
        );
        let missing = uge(6, &[(0, vec![])], [&[0], &[0], &[0], &[9]]);
        assert_eq!(
            pack(&read(&missing).unwrap()),
            Err("the song plays pattern 9, which it does not have".into())
        );
        let uneven = uge(6, &[(0, vec![])], [&[0], &[0, 0], &[0], &[0]]);
        assert_eq!(
            pack(&read(&uneven).unwrap()),
            Err("the song's channels have order lists of different lengths".into())
        );
        let mut bad = uge(6, &[(0, vec![])], [&[0]; 4]);
        bad[0] = 7;
        assert_eq!(
            read(&bad),
            Err("this is song format version 7; hUGETracker versions 1 to 6 work".into())
        );
        let good = uge(6, &[(0, vec![])], [&[0]; 4]);
        assert_eq!(
            read(&good[..good.len() - 1]),
            Err("the song file ends early".into())
        );
        let mut long = good.clone();
        long.push(0);
        assert_eq!(
            read(&long),
            Err("the song file has extra bytes at the end".into())
        );
        for i in (0..good.len()).step_by(97) {
            let _ = read(&good[..i]);
        }
    }

    /// hUGETracker's sample songs from every format version, installed by `scripts/install-tools.sh`.
    #[test]
    fn sample_songs() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tools/test-roms");
        let mut tables = 0;
        for name in ["v1", "v1_volume", "v3", "v4", "v5", "v6", "v6_tables"] {
            let path = dir.join(format!("song_{name}.uge"));
            let data = std::fs::read(&path).unwrap_or_else(|e| {
                panic!(
                    "cannot read {}: {e}; run `bash scripts/install-tools.sh`",
                    path.display()
                )
            });
            let song = read(&data).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(!song.orders[0].is_empty(), "{name}");
            assert!(song.duty.iter().all(|i| i.volume <= 15));
            tables += song
                .noise
                .iter()
                .chain(&song.duty)
                .filter(|i| i.table.is_some())
                .count();
            pack(&song).unwrap_or_else(|e| panic!("{name}: {e}"));
        }
        assert!(tables > 0, "some songs have instrument tables");
    }

    #[test]
    fn noise_notes_from_before_version_4() {
        let mut p = HashMap::new();
        p.insert(
            0,
            vec![note(0, 1, 0, 0), note(71, 1, 0, 0), note(30, 0, 0, 0)],
        );
        convert_noise_notes(&mut p, &[0]);
        // Note 0's period 44 is band 0; note 71's 2015 is band 15; no instrument is left alone.
        assert_eq!([p[&0][0].note, p[&0][1].note, p[&0][2].note], [11, 63, 30]);
    }
}

/// `std/sound.spk` playing packed songs, checked by the hardware writes it makes.
#[cfg(test)]
mod driver_tests {
    use super::tests::{note, uge};
    use super::{Cell, NO_NOTE};
    use crate::interp::{Access, Interp, Trace};

    /// Plays `file` for `ticks` ticks and returns the sound register writes of each tick.
    fn play(file: &[u8], ticks: u16) -> Vec<Vec<(u16, u8)>> {
        play_with(file, ticks, "").split_off(1)
    }

    /// Plays with `setup` run after `music_start`; its writes come first, then each tick's.
    fn play_with(file: &[u8], ticks: u16, setup: &str) -> Vec<Vec<(u16, u8)>> {
        let src = format!(
            "import \"std/sound.spk\";
            const u8 S[] = song(\"s.uge\");
            u8 MARK at(0xFF7F);
            void main() {{
                music_start(S);
                MARK = 0;
                {setup}
                for (u16 i = 0; i < {ticks}; i++) {{
                    MARK = 0;
                    music_tick(S);
                }}
            }}"
        );
        let (files, diags) =
            crate::load::load_mem_bytes(&[("main.spk", src.as_bytes()), ("s.uge", file)]);
        assert!(diags.is_empty(), "{diags:#?}");
        let (program, diags) = crate::sema::check(&files);
        let msgs: Vec<_> = diags.iter().map(|(_, d)| &d.message).collect();
        assert!(msgs.is_empty(), "{msgs:#?}");
        let module = crate::build::build(&files, &program);
        let mut interp = Interp::new(&module, Trace::default()).unwrap();
        interp.fuel = 100_000_000;
        interp.call(module.fn_named("main").unwrap(), &[]).unwrap();
        let mut out: Vec<Vec<(u16, u8)>> = Vec::new();
        for a in &interp.io.log {
            match *a {
                Access::Write(0xFF7F, _) => out.push(Vec::new()),
                Access::Write(addr, v) if (0xFF10..0xFF40).contains(&addr) => {
                    out.last_mut().expect("after a mark").push((addr, v))
                }
                _ => {}
            }
        }
        out
    }

    /// One pattern on every channel, with `rows` on channel 1.
    fn one(ticks: i32, rows: Vec<Cell>) -> Vec<u8> {
        uge(ticks, &[(0, rows), (1, vec![])], [&[0], &[1], &[1], &[1]])
    }

    #[test]
    fn note_with_instrument_and_table() {
        let t = play(&one(4, vec![note(24, 1, 0, 0)]), 3);
        // The instrument, the note (period 1546) with its restart, then table row 0 (note 40,
        // 4 above the base: period 1650) without restarting.
        assert_eq!(
            t[0],
            [
                (0xFF10, 0x3A),
                (0xFF11, 0x43),
                (0xFF12, 0xC2),
                (0xFF13, 0x0A),
                (0xFF14, 0xC6),
                (0xFF13, 0x72),
                (0xFF14, 0x46),
            ]
        );
        // Table row 1 has no note and jumps to itself.
        assert_eq!(t[1], []);
        assert_eq!(t[2], []);
    }

    #[test]
    fn rows_orders_and_speed() {
        // Rows 0 and 1 play notes 0 and 1 without an instrument; F02 sets two ticks per row.
        let rows = vec![note(0, 0, 0xF, 2), note(1, 0, 0, 0), note(2, 0, 0xD, 0x05)];
        let file = uge(
            3,
            &[(0, rows), (1, vec![note(3, 0, 0, 0)]), (2, vec![])],
            [&[0, 1], &[2, 2], &[2, 2], &[2, 2]],
        );
        let t = play(&file, 8);
        // The new speed counts at once: row 0 ends after 2 ticks.
        assert_eq!(t[0], [(0xFF13, 44), (0xFF14, 0)]);
        assert_eq!(t[1], []);
        assert_eq!(t[2], [(0xFF13, 156), (0xFF14, 0)]);
        assert_eq!(t[4], [(0xFF13, 6), (0xFF14, 1)]);
        // D05 goes on to row 4 of the next order, skipping pattern 1's note in row 0.
        assert_eq!(t[6], []);
        assert_eq!(t[7], []);
    }

    #[test]
    fn effects() {
        // 0x37: arpeggio +7, +3 on later ticks.
        let t = play(&one(4, vec![note(12, 0, 0, 0x37)]), 4);
        let p = |n: usize| super::PERIODS[n];
        let w = |period: u16, high: u8| {
            vec![(0xFF13, period as u8), (0xFF14, high | (period >> 8) as u8)]
        };
        // The phase is (counter - 1) mod 3, the counter starting at 0: +7, +7, +3, +0. Tick 0
        // writes the arpeggio, then the note itself plays.
        assert_eq!(t[0], [w(p(19), 0), w(p(12), 0)].concat());
        assert_eq!(t[1], w(p(19), 0));
        assert_eq!(t[2], w(p(15), 0));
        assert_eq!(t[3], w(p(12), 0));
        // Portamento up by 0x10 on later ticks.
        let t = play(&one(3, vec![note(12, 0, 1, 0x10)]), 3);
        assert_eq!(t[1], w(p(12) + 0x10, 0));
        assert_eq!(t[2], w(p(12) + 0x20, 0));
        // Note cut on tick 2.
        let t = play(&one(4, vec![note(12, 0, 0xE, 2)]), 3);
        assert_eq!(t[2], [(0xFF12, 0), (0xFF14, 0xFF)]);
        // Note delay to tick 1.
        let t = play(&one(4, vec![note(12, 0, 7, 1)]), 2);
        assert_eq!(t[0], []);
        assert_eq!(t[1], w(p(12), 0));
        // Master volume and panning.
        let t = play(
            &one(
                4,
                vec![note(NO_NOTE, 0, 5, 0x35), note(NO_NOTE, 0, 8, 0x0F)],
            ),
            5,
        );
        assert_eq!(t[0], [(0xFF24, 0x35)]);
        assert_eq!(t[4], [(0xFF25, 0x0F)]);
    }

    #[test]
    fn slides_volume_and_jumps() {
        let p = |n: usize| super::PERIODS[n];
        let w = |period: u16, high: u8| {
            vec![(0xFF13, period as u8), (0xFF14, high | (period >> 8) as u8)]
        };
        // Tone portamento from note 12 toward note 14 by 0x40 a tick, stopping there.
        let t = play(&one(3, vec![note(12, 0, 0, 0), note(14, 0, 3, 0x40)]), 7);
        assert_eq!(t[3], []);
        assert_eq!(t[4], w(p(12) + 0x40, 0));
        // 0x80 more would pass the target, so it stops there; row 2 is empty.
        assert_eq!(t[5], w(p(14), 0));
        assert_eq!(t[6], []);
        // Vibrato with speed mask 1 and depth 3: the base on odd counters.
        let t = play(&one(4, vec![note(12, 0, 4, 0x13)]), 3);
        assert_eq!(t[1], w(p(12), 0));
        assert_eq!(t[2], w(p(12) + 3, 0));
        // Volume slide down 2 with instrument 2: from the instrument's 12 to 10, restarted.
        let t = play(&one(4, vec![note(12, 2, 0xA, 0x02)]), 1);
        assert_eq!(
            t[0],
            [
                vec![
                    (0xFF10, 0x3A),
                    (0xFF11, 0x43),
                    (0xFF12, 0xC2),
                    (0xFF12, 0xA0),
                    (0xFF14, 0x80)
                ],
                w(p(12), 0xC0),
                w(p(12), 0xC0),
            ]
            .concat()
        );
        // C08: the volume is the low nibble, kept with the envelope bits.
        let t = play(&one(4, vec![note(12, 2, 0xC, 0x08)]), 1);
        assert_eq!(t[0][3], (0xFF12, 0x82));
        // B02 at row 0 jumps to order 1 (the parameter is the order plus one) at the row's end.
        let file = uge(
            2,
            &[
                (0, vec![note(NO_NOTE, 0, 0xB, 2)]),
                (1, vec![note(5, 0, 0, 0)]),
                (2, vec![note(9, 0, 0, 0)]),
                (3, vec![]),
            ],
            [&[0, 1, 2], &[3, 3, 3], &[3, 3, 3], &[3, 3, 3]],
        );
        let t = play(&file, 3);
        assert_eq!(t[2], w(p(5), 0));
    }

    #[test]
    fn wave_noise_and_mute() {
        // Channel 3 with wave instrument 1: waveform 0 loads once, with panning off meanwhile.
        let rows = |n: u8| vec![note(n, 1, 0, 0), note(n, 1, 0, 0)];
        let file = uge(1, &[(0, rows(30)), (1, vec![])], [&[1], &[1], &[0], &[1]]);
        let t = play(&file, 2);
        let mut want = vec![(0xFF1B, 3), (0xFF1C, 0x40), (0xFF25, 0), (0xFF1A, 0)];
        want.extend((0..16u16).map(|i| {
            (
                0xFF30 + i,
                ((2 * i as u8) & 15) << 4 | (2 * i as u8 + 1) & 15,
            )
        }));
        want.extend([
            (0xFF1A, 0x80),
            (0xFF25, 0),
            (0xFF1A, 0),
            (0xFF1A, 0xFF),
            (0xFF1D, p30lo()),
            (0xFF1E, 0xC0 | p30hi()),
        ]);
        assert_eq!(t[0], want);
        assert_eq!(
            t[1],
            [
                (0xFF1B, 3),
                (0xFF1C, 0x40),
                (0xFF1A, 0),
                (0xFF1A, 0xFF),
                (0xFF1D, p30lo()),
                (0xFF1E, 0xC0 | p30hi())
            ]
        );
        // Channel 4 with noise instrument 1 (7-bit): note 20 is 0x97 with the width bit.
        let file = uge(1, &[(0, rows(20)), (1, vec![])], [&[1], &[1], &[1], &[0]]);
        let t = play(&file, 1);
        assert_eq!(
            t[0],
            [(0xFF21, 0xC2), (0xFF20, 3), (0xFF22, 0x9F), (0xFF23, 0xC0)]
        );
        // A muted channel is left alone.
        let file = uge(1, &[(0, rows(12)), (1, vec![])], [&[0], &[1], &[1], &[1]]);
        let t = play_with(&file, 1, "music_mute(1, true);");
        assert_eq!(t[0], [(0xFF12, 0), (0xFF14, 0xFF)]);
        assert_eq!(t[1], []);
    }

    fn p30lo() -> u8 {
        super::PERIODS[30] as u8
    }

    fn p30hi() -> u8 {
        (super::PERIODS[30] >> 8) as u8
    }
}
