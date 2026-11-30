//! The built-in DMG emulator: deterministic, headless, and driven by its caller one instruction
//! or one frame at a time. `sprk run` puts it in a window.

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
}
