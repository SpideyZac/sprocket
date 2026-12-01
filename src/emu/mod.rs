//! The built-in DMG emulator: deterministic, headless, and driven by its caller one instruction
//! or one frame at a time. `sprk run` puts it in a window.

pub mod apu;
pub mod bus;
pub mod cart;
pub mod cpu;
pub mod ppu;
pub mod timer;

use bus::Bus;
use cart::Cart;
use cpu::Cpu;

pub use ppu::{HEIGHT, WIDTH};

/// T-cycles per frame: 154 lines of 456 dots.
pub const FRAME_CYCLES: u64 = 70224;
/// T-cycles per second.
pub const CLOCK_HZ: u64 = 4_194_304;

/// Button bits for [`Gameboy::set_buttons`].
pub mod button {
    pub const RIGHT: u8 = 1;
    pub const LEFT: u8 = 2;
    pub const UP: u8 = 4;
    pub const DOWN: u8 = 8;
    pub const A: u8 = 16;
    pub const B: u8 = 32;
    pub const SELECT: u8 = 64;
    pub const START: u8 = 128;
}

#[derive(Debug, Clone)]
pub struct Gameboy {
    pub cpu: Cpu,
    pub bus: Bus,
}

impl Gameboy {
    /// Powers on with `rom` inserted, in the state the DMG boot ROM hands over in.
    pub fn new(rom: Vec<u8>) -> Result<Gameboy, String> {
        Ok(Gameboy {
            cpu: Cpu::new(),
            bus: Bus::new(Cart::new(rom)?),
        })
    }

    /// Runs one instruction (or interrupt dispatch, or idle cycle).
    pub fn step(&mut self) {
        self.cpu.step(&mut self.bus);
    }

    /// Runs until the next frame is complete, or for one frame's worth of cycles when the LCD is
    /// off.
    pub fn run_frame(&mut self) {
        self.bus.ppu.frame_done = false;
        let end = self.bus.cycles + FRAME_CYCLES;
        while !self.bus.ppu.frame_done && self.bus.cycles < end {
            self.step();
        }
    }

    /// Runs for at least `cycles` T-cycles.
    pub fn run_cycles(&mut self, cycles: u64) {
        let end = self.bus.cycles + cycles;
        while self.bus.cycles < end {
            self.step();
        }
    }

    /// The screen as shades 0 (lightest) to 3, row by row.
    pub fn screen(&self) -> &[u8] {
        &self.bus.ppu.screen
    }

    pub fn set_buttons(&mut self, buttons: u8) {
        self.bus.set_buttons(buttons);
    }

    /// Bytes the program sent out of the serial port.
    pub fn serial(&self) -> &[u8] {
        &self.bus.serial_out
    }

    /// Whether the CPU is spinning in place on a `jr` or `jp` to itself, with interrupts off:
    /// nothing can change what it does next.
    pub fn idle(&self) -> bool {
        let pc = self.cpu.pc;
        let at = |o: u16| self.bus.peek(pc.wrapping_add(o));
        let spin = (at(0) == 0x18 && at(1) == 0xFE)
            || (at(0) == 0xC3 && u16::from_le_bytes([at(1), at(2)]) == pc);
        self.cpu.locked || (spin && !self.cpu.ime)
    }

    /// Where `addr` is with the banks mapped now, as a [`crate::codegen::Far`] address.
    pub fn far(&self, addr: u16) -> u32 {
        crate::codegen::far(self.bus.cart.high_bank() as u16, addr)
    }

    /// The byte at a [`crate::codegen::Far`] address: a ROM bank's whether mapped or not, else
    /// what the CPU reads there now. Reading changes nothing.
    pub fn peek_far(&self, at: u32) -> u8 {
        match at >> 16 {
            0 => self.bus.peek(at as u16),
            _ => self.bus.cart.rom_byte(crate::codegen::rom_offset(at)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A plain 32 KiB ROM with `code` at the entry point.
    fn gb(code: &[u8]) -> Gameboy {
        let mut rom = vec![0; 0x8000];
        rom[0x100..0x100 + code.len()].copy_from_slice(code);
        Gameboy::new(rom).unwrap()
    }

    /// Runs whole instructions until the CPU reaches `pc`.
    fn run_to(g: &mut Gameboy, pc: u16) {
        for _ in 0..10_000 {
            if g.cpu.pc == pc {
                return;
            }
            g.step();
        }
        panic!("never reached {pc:#06X}");
    }

    #[test]
    fn joypad_reads_selected_groups_and_interrupts() {
        let mut g = gb(&[]);
        g.bus.int_flag = 0;
        g.bus.write(0xFF00, 0x20);
        assert_eq!(g.bus.peek(0xFF00), 0xEF);
        g.set_buttons(button::RIGHT | button::START);
        assert_eq!(g.bus.peek(0xFF00), 0xEE, "the d-pad group shows right only");
        assert_eq!(g.bus.int_flag & 0x10, 0x10);
        g.bus.int_flag = 0;
        g.bus.write(0xFF00, 0x10);
        assert_eq!(g.bus.peek(0xFF00), 0xD7, "the button group shows start");
        assert_eq!(
            g.bus.int_flag & 0x10,
            0x10,
            "selecting a group with a pressed button"
        );
        g.bus.int_flag = 0;
        g.set_buttons(button::START);
        assert_eq!(g.bus.int_flag, 0, "releasing does not interrupt");
    }

    #[test]
    fn serial_without_a_partner_shifts_in_ones() {
        let mut g = gb(&[]);
        g.bus.int_flag = 0;
        g.bus.write(0xFF01, 0x41);
        g.bus.write(0xFF02, 0x81);
        assert_eq!(g.serial(), b"A");
        assert_eq!(g.bus.peek(0xFF02), 0xFF);
        for _ in 0..1023 {
            g.bus.cycle();
        }
        assert_eq!(g.bus.int_flag & 8, 0);
        g.bus.cycle();
        assert_eq!(g.bus.int_flag & 8, 8);
        assert_eq!(g.bus.peek(0xFF02), 0x7F);
        assert_eq!(g.bus.peek(0xFF01), 0xFF);
    }

    #[test]
    fn oam_dma_copies_and_blocks_the_bus() {
        let mut g = gb(&[]);
        g.bus.write(0xFF40, 0);
        for i in 0..0xA0u16 {
            g.bus.write(0xC100 + i, i as u8 ^ 0x5A);
        }
        g.bus.write(0xFF80, 7);
        g.bus.write(0xFF46, 0xC1);
        assert_eq!(g.bus.peek(0xFF46), 0xC1);
        assert_eq!(g.bus.read(0xC100), 0xFF, "WRAM is cut off during DMA");
        assert_eq!(g.bus.read(0xFF80), 7, "high RAM is not");
        for _ in 0..0xA0 {
            g.bus.cycle();
        }
        assert_eq!(
            g.bus.read(0xC100),
            0x5A,
            "done after 160 cycles and the start delay"
        );
        let want: Vec<u8> = (0..0xA0).map(|i| i as u8 ^ 0x5A).collect();
        assert_eq!(g.bus.ppu.oam, want);
    }

    #[test]
    fn vram_and_oam_close_while_the_lcd_reads_them() {
        let mut g = gb(&[]);
        g.bus.write(0xFF40, 0);
        g.bus.write(0x8000, 1);
        g.bus.write(0xFE00, 2);
        g.bus.write(0xFF40, 0x91);
        while g.bus.peek(0xFF41) & 3 != 2 {
            g.bus.cycle();
        }
        assert_eq!(g.bus.read(0xFE00), 0xFF, "mode 2 closes OAM");
        g.bus.write(0xFE00, 9);
        assert_eq!(g.bus.read(0x8000), 1, "mode 2 leaves VRAM open");
        while g.bus.peek(0xFF41) & 3 != 3 {
            g.bus.cycle();
        }
        assert_eq!(g.bus.read(0x8000), 0xFF, "mode 3 closes VRAM");
        g.bus.write(0x8000, 9);
        while g.bus.peek(0xFF41) & 3 != 0 {
            g.bus.cycle();
        }
        assert_eq!(g.bus.read(0x8000), 1, "the mode 3 write was dropped");
        assert_eq!(g.bus.read(0xFE00), 2, "the mode 2 write was dropped");
    }

    #[test]
    fn lcd_off_resets_the_line_and_blanks_the_screen() {
        let mut g = gb(&[]);
        g.bus.ppu.screen.fill(3);
        g.run_cycles(FRAME_CYCLES / 2);
        assert_ne!(g.bus.peek(0xFF44), 0);
        g.bus.write(0xFF40, 0x11);
        assert_eq!(g.bus.peek(0xFF44), 0);
        assert_eq!(g.bus.peek(0xFF41) & 3, 0);
        assert!(g.screen().iter().all(|&s| s == 0));
        g.run_cycles(FRAME_CYCLES);
        assert_eq!(g.bus.peek(0xFF44), 0, "LY stays 0 while off");
    }

    #[test]
    fn lyc_and_vblank_interrupts() {
        let mut g = gb(&[]);
        g.bus.write(0xFF45, 10);
        g.bus.write(0xFF41, 0x40);
        while g.bus.peek(0xFF44) != 0 {
            g.bus.cycle();
        }
        g.bus.int_flag = 0;
        while g.bus.peek(0xFF44) != 10 {
            g.bus.cycle();
            if g.bus.peek(0xFF44) < 10 {
                assert_eq!(g.bus.int_flag & 2, 0, "line {}", g.bus.peek(0xFF44));
            }
        }
        assert_eq!(g.bus.int_flag & 2, 2);
        assert_eq!(g.bus.peek(0xFF41) & 4, 4, "the coincidence flag");
        while g.bus.peek(0xFF44) != 144 {
            g.bus.cycle();
        }
        assert_eq!(g.bus.int_flag & 1, 1);
    }

    #[test]
    fn ei_takes_effect_after_the_next_instruction() {
        // ei; inc b; inc b
        let mut g = gb(&[0xFB, 0x04, 0x04]);
        g.bus.int_enable = 1;
        g.bus.int_flag = 1;
        g.cpu.b = 0;
        g.step();
        g.step();
        assert_eq!(g.cpu.b, 1);
        g.step();
        assert_eq!(g.cpu.pc, 0x40);
        assert_eq!(g.bus.int_flag & 1, 0, "dispatch acknowledges the interrupt");
        assert_eq!(g.cpu.sp, 0xFFFC);
        assert_eq!(g.bus.peek(0xFFFC), 0x02, "returns to the second inc");
    }

    #[test]
    fn halt_with_interrupts_off_wakes_without_dispatch() {
        // halt; inc b
        let mut g = gb(&[0x76, 0x04]);
        g.bus.int_enable = 4;
        g.bus.int_flag = 0;
        g.cpu.b = 0;
        g.bus.write(0xFF06, 0);
        g.bus.write(0xFF07, 0b101);
        g.step();
        assert!(g.cpu.halted);
        run_to(&mut g, 0x102);
        assert_eq!(g.cpu.b, 1);
        assert_eq!(g.bus.int_flag & 4, 4, "still requested");
    }

    #[test]
    fn halt_bug_runs_the_next_byte_twice() {
        // halt; inc b; nop
        let mut g = gb(&[0x76, 0x04, 0x00]);
        g.bus.int_enable = 1;
        g.bus.int_flag = 1;
        g.cpu.b = 0;
        run_to(&mut g, 0x103);
        assert_eq!(g.cpu.b, 2);
        assert!(!g.cpu.halted);
    }

    #[test]
    fn ei_then_halt_with_a_pending_interrupt_returns_to_the_halt() {
        // ei; halt
        let mut g = gb(&[0xFB, 0x76]);
        g.bus.int_enable = 1;
        g.bus.int_flag = 1;
        run_to(&mut g, 0x40);
        let ret = u16::from_le_bytes([g.bus.peek(g.cpu.sp), g.bus.peek(g.cpu.sp + 1)]);
        assert_eq!(ret, 0x101);
    }

    #[test]
    fn pushing_onto_ie_can_cancel_the_dispatch() {
        let mut g = gb(&[0x00]);
        g.bus.int_enable = 2;
        g.bus.int_flag = 2;
        g.cpu.ime = true;
        g.cpu.sp = 0x0000;
        g.step();
        assert_eq!(
            g.bus.int_enable, 0x01,
            "the return address's high byte landed in IE"
        );
        assert_eq!(g.cpu.pc, 0, "no interrupt left, so the CPU jumps to 0");
        assert_eq!(g.bus.int_flag & 2, 2, "nothing was acknowledged");
    }

    #[test]
    fn stop_waits_for_a_button() {
        // stop; inc b
        let mut g = gb(&[0x10, 0x00, 0x04]);
        g.cpu.b = 0;
        g.bus.write(0xFF00, 0x10);
        g.run_cycles(FRAME_CYCLES);
        assert!(g.cpu.stopped);
        assert_eq!(g.cpu.b, 0);
        assert_eq!(g.bus.peek(0xFF04), 0, "DIV reset and frozen");
        g.set_buttons(button::A);
        g.step();
        g.step();
        assert_eq!(g.cpu.b, 1);
    }

    #[test]
    fn undefined_opcodes_lock_up() {
        let mut g = gb(&[0xD3, 0x04]);
        g.cpu.b = 0;
        g.run_cycles(1000);
        assert!(g.cpu.locked && g.idle());
        assert_eq!(g.cpu.b, 0);
    }

    #[test]
    fn idle_spots_a_jump_to_itself() {
        let mut g = gb(&[0x00, 0x18, 0xFE]);
        assert!(!g.idle());
        g.step();
        assert!(g.idle());
        g.cpu.ime = true;
        assert!(!g.idle(), "an interrupt could still move it");
    }
}
