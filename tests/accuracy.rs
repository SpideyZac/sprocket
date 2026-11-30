//! Runs community accuracy test ROMs (installed by `scripts/install-tools.sh`) in the built-in
//! emulator: Blargg's CPU instruction and timing tests, which report over the serial port, the
//! sound tests, which report in cartridge RAM, and dmg-acid2, whose screen must match the
//! reference image.

use std::path::PathBuf;

use sprk::emu::{CLOCK_HZ, Gameboy, HEIGHT, WIDTH};

fn rom(name: &str) -> Vec<u8> {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tools/test-roms")
        .join(name);
    std::fs::read(&p).unwrap_or_else(|e| {
        panic!(
            "cannot read {}: {e}; run `bash scripts/install-tools.sh`",
            p.display()
        )
    })
}

/// Runs a Blargg test until it prints its verdict.
fn blargg(name: &str) {
    let mut gb = Gameboy::new(rom(name)).unwrap();
    let limit = 120 * CLOCK_HZ;
    loop {
        gb.run_cycles(CLOCK_HZ / 10);
        let out = String::from_utf8_lossy(gb.serial()).into_owned();
        if out.contains("Passed") {
            return;
        }
        assert!(!out.contains("Failed"), "{name}:\n{out}");
        assert!(
            gb.bus.cycles < limit,
            "{name}: no verdict after 120 seconds:\n{out}"
        );
    }
}

macro_rules! blargg_tests {
    ($($test:ident => $file:literal,)*) => {
        $(
            #[test]
            fn $test() {
                blargg($file);
            }
        )*
    };
}

blargg_tests! {
    cpu_instrs_01_special => "cpu_instrs_01.gb",
    cpu_instrs_02_interrupts => "cpu_instrs_02.gb",
    cpu_instrs_03_op_sp_hl => "cpu_instrs_03.gb",
    cpu_instrs_04_op_r_imm => "cpu_instrs_04.gb",
    cpu_instrs_05_op_rp => "cpu_instrs_05.gb",
    cpu_instrs_06_ld_r_r => "cpu_instrs_06.gb",
    cpu_instrs_07_jumps => "cpu_instrs_07.gb",
    cpu_instrs_08_misc => "cpu_instrs_08.gb",
    cpu_instrs_09_op_r_r => "cpu_instrs_09.gb",
    cpu_instrs_10_bit_ops => "cpu_instrs_10.gb",
    cpu_instrs_11_op_a_hl => "cpu_instrs_11.gb",
    instr_timing => "instr_timing.gb",
    mem_timing_01_read => "mem_timing_01.gb",
    mem_timing_02_write => "mem_timing_02.gb",
    mem_timing_03_modify => "mem_timing_03.gb",
}

/// Runs a Blargg test that reports in cartridge RAM: a signature at `$A001`, a status at
/// `$A000` (0x80 while running, then 0 for a pass), and text from `$A004`.
fn blargg_ram(name: &str) {
    let mut gb = Gameboy::new(rom(name)).unwrap();
    let limit = 120 * CLOCK_HZ;
    let mut running = false;
    loop {
        gb.run_cycles(CLOCK_HZ / 100);
        let ram = gb.bus.cart.ram();
        let signed = ram.len() >= 4 && ram[1..4] == [0xDE, 0xB0, 0x61];
        running |= signed && ram[0] == 0x80;
        if running && ram[0] != 0x80 {
            let text: Vec<u8> = ram[4..].iter().take_while(|&&b| b != 0).copied().collect();
            let text = String::from_utf8_lossy(&text);
            assert_eq!(ram[0], 0, "{name}: status {}:\n{text}", ram[0]);
            return;
        }
        assert!(
            gb.bus.cycles < limit,
            "{name}: no verdict after 120 seconds"
        );
    }
}

macro_rules! blargg_ram_tests {
    ($($test:ident => $file:literal,)*) => {
        $(
            #[test]
            fn $test() {
                blargg_ram($file);
            }
        )*
    };
}

blargg_ram_tests! {
    dmg_sound_01_registers => "dmg_sound_01.gb",
    dmg_sound_02_len_ctr => "dmg_sound_02.gb",
    dmg_sound_03_trigger => "dmg_sound_03.gb",
    dmg_sound_04_sweep => "dmg_sound_04.gb",
    dmg_sound_05_sweep_details => "dmg_sound_05.gb",
    dmg_sound_06_overflow_on_trigger => "dmg_sound_06.gb",
    dmg_sound_07_len_sweep_period_sync => "dmg_sound_07.gb",
    dmg_sound_08_len_ctr_during_power => "dmg_sound_08.gb",
    dmg_sound_09_wave_read_while_on => "dmg_sound_09.gb",
    dmg_sound_10_wave_trigger_while_on => "dmg_sound_10.gb",
    dmg_sound_11_regs_after_power => "dmg_sound_11.gb",
    dmg_sound_12_wave_write_while_on => "dmg_sound_12.gb",
}

#[test]
fn dmg_acid2() {
    let mut gb = Gameboy::new(rom("dmg-acid2.gb")).unwrap();
    for _ in 0..60 {
        gb.run_frame();
    }
    let want = png_shades(&rom("dmg-acid2.png"));
    let got = gb.screen();
    let diff: Vec<(usize, usize)> = (0..WIDTH * HEIGHT)
        .filter(|&i| got[i] != want[i])
        .map(|i| (i % WIDTH, i / WIDTH))
        .collect();
    assert!(
        diff.is_empty(),
        "{} pixels differ, first at {:?}",
        diff.len(),
        &diff[..diff.len().min(10)]
    );
}

/// Decodes a 160x144 2-bit grayscale PNG into shades 0 (white) to 3 (black).
fn png_shades(png: &[u8]) -> Vec<u8> {
    assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
    let mut at = 8;
    let mut idat = Vec::new();
    while at < png.len() {
        let len = u32::from_be_bytes(png[at..at + 4].try_into().unwrap()) as usize;
        let kind = &png[at + 4..at + 8];
        let data = &png[at + 8..at + 8 + len];
        match kind {
            b"IHDR" => assert_eq!(&data[8..13], &[2, 0, 0, 0, 0], "2-bit grayscale"),
            b"IDAT" => idat.extend_from_slice(data),
            _ => {}
        }
        at += 12 + len;
    }
    let raw = inflate(&idat[2..]);
    let stride = WIDTH / 4;
    let mut prev = vec![0u8; stride];
    let mut shades = Vec::with_capacity(WIDTH * HEIGHT);
    for y in 0..HEIGHT {
        let line = &raw[y * (stride + 1)..(y + 1) * (stride + 1)];
        let mut cur = line[1..].to_vec();
        for i in 0..stride {
            let a = if i > 0 { cur[i - 1] } else { 0 };
            let b = prev[i];
            let c = if i > 0 { prev[i - 1] } else { 0 };
            let pred = match line[0] {
                0 => 0,
                1 => a,
                2 => b,
                3 => ((u16::from(a) + u16::from(b)) / 2) as u8,
                _ => {
                    let p = i16::from(a) + i16::from(b) - i16::from(c);
                    let (pa, pb, pc) = (
                        (p - i16::from(a)).abs(),
                        (p - i16::from(b)).abs(),
                        (p - i16::from(c)).abs(),
                    );
                    if pa <= pb && pa <= pc {
                        a
                    } else if pb <= pc {
                        b
                    } else {
                        c
                    }
                }
            };
            cur[i] = cur[i].wrapping_add(pred);
        }
        for x in 0..WIDTH {
            let v = (cur[x / 4] >> (6 - 2 * (x % 4))) & 3;
            shades.push(3 - v);
        }
        prev = cur;
    }
    shades
}

struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
}

impl Bits<'_> {
    fn bit(&mut self) -> u32 {
        let b = (self.data[self.pos / 8] >> (self.pos % 8)) & 1;
        self.pos += 1;
        u32::from(b)
    }

    fn bits(&mut self, n: u32) -> u32 {
        (0..n).fold(0, |v, i| v | (self.bit() << i))
    }
}

/// A canonical Huffman code: symbol counts per length, and symbols ordered by code.
struct Huffman {
    counts: [u16; 16],
    symbols: Vec<u16>,
}

impl Huffman {
    fn new(lengths: &[u8]) -> Huffman {
        let mut counts = [0u16; 16];
        for &l in lengths {
            counts[usize::from(l)] += 1;
        }
        counts[0] = 0;
        let mut symbols: Vec<(u8, u16)> = lengths
            .iter()
            .enumerate()
            .filter(|&(_, &l)| l > 0)
            .map(|(s, &l)| (l, s as u16))
            .collect();
        symbols.sort();
        Huffman {
            counts,
            symbols: symbols.into_iter().map(|(_, s)| s).collect(),
        }
    }

    fn decode(&self, bits: &mut Bits) -> u16 {
        let (mut code, mut first, mut index) = (0i32, 0i32, 0i32);
        for len in 1..16 {
            code |= bits.bit() as i32;
            let count = i32::from(self.counts[len]);
            if code - count < first {
                return self.symbols[(index + code - first) as usize];
            }
            index += count;
            first = (first + count) << 1;
            code <<= 1;
        }
        panic!("bad Huffman code");
    }
}

/// Decompresses a raw deflate stream.
fn inflate(data: &[u8]) -> Vec<u8> {
    const LEN_BASE: [u16; 29] = [
        3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115,
        131, 163, 195, 227, 258,
    ];
    const LEN_EXTRA: [u32; 29] = [
        0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
    ];
    const DIST_BASE: [u16; 30] = [
        1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
        2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
    ];
    const DIST_EXTRA: [u32; 30] = [
        0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12,
        13, 13,
    ];
    let mut bits = Bits { data, pos: 0 };
    let mut out: Vec<u8> = Vec::new();
    loop {
        let last = bits.bit() == 1;
        match bits.bits(2) {
            0 => {
                bits.pos = bits.pos.div_ceil(8) * 8;
                let len = bits.bits(16) as usize;
                bits.bits(16);
                let start = bits.pos / 8;
                out.extend_from_slice(&data[start..start + len]);
                bits.pos += len * 8;
            }
            kind => {
                let (lit, dist) = if kind == 1 {
                    let mut l = [8u8; 288];
                    l[144..256].fill(9);
                    l[256..280].fill(7);
                    (Huffman::new(&l), Huffman::new(&[5; 30]))
                } else {
                    let hlit = bits.bits(5) as usize + 257;
                    let hdist = bits.bits(5) as usize + 1;
                    let hclen = bits.bits(4) as usize + 4;
                    const ORDER: [usize; 19] = [
                        16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
                    ];
                    let mut cl = [0u8; 19];
                    for &i in &ORDER[..hclen] {
                        cl[i] = bits.bits(3) as u8;
                    }
                    let cl = Huffman::new(&cl);
                    let mut lengths = Vec::new();
                    while lengths.len() < hlit + hdist {
                        match cl.decode(&mut bits) {
                            s @ 0..=15 => lengths.push(s as u8),
                            16 => {
                                let prev = *lengths.last().unwrap();
                                let n = 3 + bits.bits(2);
                                lengths.extend((0..n).map(|_| prev));
                            }
                            17 => {
                                let n = 3 + bits.bits(3);
                                lengths.extend((0..n).map(|_| 0));
                            }
                            _ => {
                                let n = 11 + bits.bits(7);
                                lengths.extend((0..n).map(|_| 0));
                            }
                        }
                    }
                    (
                        Huffman::new(&lengths[..hlit]),
                        Huffman::new(&lengths[hlit..]),
                    )
                };
                loop {
                    let s = usize::from(lit.decode(&mut bits));
                    if s < 256 {
                        out.push(s as u8);
                    } else if s == 256 {
                        break;
                    } else {
                        let s = s - 257;
                        let len = usize::from(LEN_BASE[s]) + bits.bits(LEN_EXTRA[s]) as usize;
                        let d = usize::from(dist.decode(&mut bits));
                        let back = usize::from(DIST_BASE[d]) + bits.bits(DIST_EXTRA[d]) as usize;
                        for _ in 0..len {
                            out.push(out[out.len() - back]);
                        }
                    }
                }
            }
        }
        if last {
            return out;
        }
    }
}
