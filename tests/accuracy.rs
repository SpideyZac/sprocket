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

/// Decodes a 160x144 grayscale PNG into shades 0 (white) to 3 (black).
fn png_shades(png: &[u8]) -> Vec<u8> {
    let img = sprk::png::decode(png).unwrap();
    assert_eq!((img.width, img.height), (WIDTH, HEIGHT));
    img.pixels.iter().map(|p| 3 - p[0] / 85).collect()
}
