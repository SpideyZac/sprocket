//! The memory map and everything clocked alongside the CPU: timer, picture processor, serial
//! port, joypad, and OAM DMA.

use super::cart::Cart;
use super::ppu::Ppu;
use super::timer::Timer;

pub const IRQ_TIMER: u8 = 4;
pub const IRQ_SERIAL: u8 = 8;
pub const IRQ_JOYPAD: u8 = 16;

/// T-cycles per machine cycle.
const DOTS: u64 = 4;

/// The bits of each sound register that read back; the others read as 1.
const APU_MASK: [u8; 0x17] = [
    0x7F, 0xC0, 0xFF, 0x00, 0x40, // NR10-NR14
    0x00, 0xC0, 0xFF, 0x00, 0x40, // unused, NR21-NR24
    0x80, 0x00, 0x60, 0x00, 0x40, // NR30-NR34
    0x00, 0x00, 0xFF, 0xFF, 0x40, // unused, NR41-NR44
    0xFF, 0xFF, 0x8F, // NR50-NR52
];

#[derive(Debug, Clone)]
struct Dma {
    source: u16,
    index: u16,
    /// Cycles before the first byte moves.
    delay: u8,
}

#[derive(Debug, Clone)]
pub struct Bus {
    pub cart: Cart,
    pub ppu: Ppu,
    pub timer: Timer,
    wram: Vec<u8>,
    hram: [u8; 0x7F],
    pub int_flag: u8,
    pub int_enable: u8,
    /// Pressed buttons: right, left, up, down, A, B, select, start from bit 0.
    buttons: u8,
    /// `P1` bits 4-5, which select the button groups to read.
    p1_select: u8,
    sb: u8,
    sc: u8,
    /// Machine cycles until the serial transfer in progress ends.
    serial_left: u32,
    /// Every byte the program sent out of the serial port.
    pub serial_out: Vec<u8>,
    sound: [u8; 0x17],
    wave: [u8; 0x10],
    dma: Option<Dma>,
    dma_reg: u8,
    /// T-cycles since power-on.
    pub cycles: u64,
}

impl Bus {
    pub fn new(cart: Cart) -> Bus {
        let mut bus = Bus {
            cart,
            ppu: Ppu::new(),
            timer: Timer::new(),
            wram: vec![0; 0x2000],
            hram: [0; 0x7F],
            int_flag: 0x01,
            int_enable: 0,
            buttons: 0,
            p1_select: 0x30,
            sb: 0,
            sc: 0,
            serial_left: 0,
            serial_out: Vec::new(),
            sound: [0; 0x17],
            wave: [0; 0x10],
            dma: None,
            dma_reg: 0xFF,
            cycles: 0,
        };
        let boot = [
            0x80, 0xBF, 0xF3, 0xFF, 0xBF, 0xFF, 0x3F, 0x00, 0xFF, 0xBF, 0x7F, 0xFF, 0x9F, 0xFF,
            0xBF, 0xFF, 0xFF, 0x00, 0x00, 0xBF, 0x77, 0xF3, 0x80,
        ];
        bus.sound.copy_from_slice(&boot);
        bus
    }

    /// The interrupts both requested and enabled.
    pub fn pending(&self) -> u8 {
        self.int_flag & self.int_enable & 0x1F
    }

    /// Advances the machine one cycle.
    pub fn cycle(&mut self) {
        self.cycles += DOTS;
        if self.timer.cycle() {
            self.int_flag |= IRQ_TIMER;
        }
        self.int_flag |= self.ppu.cycle();
        if self.serial_left > 0 {
            self.serial_left -= 1;
            if self.serial_left == 0 {
                self.sb = 0xFF;
                self.sc &= 0x7F;
                self.int_flag |= IRQ_SERIAL;
            }
        }
        if let Some(dma) = &mut self.dma {
            if dma.delay > 0 {
                dma.delay -= 1;
            } else {
                let (source, index) = (dma.source, dma.index);
                if index + 1 == 0xA0 {
                    self.dma = None;
                } else {
                    dma.index += 1;
                }
                let v = self.dma_read(source + index);
                self.ppu.oam[usize::from(index)] = v;
            }
        }
    }

    /// Passes a cycle with the clock stopped (`stop` mode): nothing but the cycle count moves.
    pub fn idle(&mut self) {
        self.cycles += DOTS;
    }

    pub fn reset_div(&mut self) {
        self.timer.write(0xFF04, 0);
    }

    /// `P1`'s low nibble: a 0 bit is a pressed button in a selected group.
    pub fn joypad_lines(&self) -> u8 {
        let mut lines = 0x0F;
        if self.p1_select & 0x10 == 0 {
            lines &= !self.buttons & 0x0F;
        }
        if self.p1_select & 0x20 == 0 {
            lines &= !(self.buttons >> 4);
        }
        lines
    }

    /// Sets the pressed buttons; a newly pressed button in a selected group interrupts.
    pub fn set_buttons(&mut self, buttons: u8) {
        let before = self.joypad_lines();
        self.buttons = buttons;
        if before & !self.joypad_lines() != 0 {
            self.int_flag |= IRQ_JOYPAD;
        }
    }

    fn dma_busy(&self) -> bool {
        self.dma.as_ref().is_some_and(|d| d.delay == 0)
    }

    fn dma_read(&self, addr: u16) -> u8 {
        let addr = if addr >= 0xE000 { addr - 0x2000 } else { addr };
        self.peek(addr)
    }

    /// A CPU read: one cycle, then the access.
    pub fn read(&mut self, addr: u16) -> u8 {
        self.cycle();
        if self.dma_busy() && addr < 0xFF00 {
            return 0xFF;
        }
        match addr {
            0x8000..=0x9FFF if !self.ppu.vram_open() => 0xFF,
            0xFE00..=0xFEFF if !self.ppu.oam_open() => 0xFF,
            _ => self.peek(addr),
        }
    }

    /// A CPU write: one cycle, then the access.
    pub fn write(&mut self, addr: u16, v: u8) {
        self.cycle();
        if self.dma_busy() && addr < 0xFF00 {
            return;
        }
        match addr {
            0x0000..=0x7FFF => self.cart.write_rom(addr, v),
            0x8000..=0x9FFF => {
                if self.ppu.vram_open() {
                    self.ppu.vram[usize::from(addr - 0x8000)] = v;
                }
            }
            0xA000..=0xBFFF => self.cart.write_ram(addr, v),
            0xC000..=0xFDFF => self.wram[usize::from(addr & 0x1FFF)] = v,
            0xFE00..=0xFE9F => {
                if self.ppu.oam_open() {
                    self.ppu.oam[usize::from(addr - 0xFE00)] = v;
                }
            }
            0xFEA0..=0xFEFF => {}
            0xFF00 => {
                let before = self.joypad_lines();
                self.p1_select = v & 0x30;
                if before & !self.joypad_lines() != 0 {
                    self.int_flag |= IRQ_JOYPAD;
                }
            }
            0xFF01 => self.sb = v,
            0xFF02 => {
                self.sc = v & 0x81;
                if v & 0x81 == 0x81 {
                    self.serial_out.push(self.sb);
                    self.serial_left = 8 * 128;
                }
            }
            0xFF04..=0xFF07 => self.timer.write(addr, v),
            0xFF0F => self.int_flag = v & 0x1F,
            0xFF10..=0xFF26 => self.write_sound(addr, v),
            0xFF30..=0xFF3F => self.wave[usize::from(addr - 0xFF30)] = v,
            0xFF46 => {
                self.dma_reg = v;
                self.dma = Some(Dma {
                    source: u16::from(v) << 8,
                    index: 0,
                    delay: 1,
                });
            }
            0xFF40..=0xFF4B => self.int_flag |= self.ppu.write(addr, v),
            0xFF80..=0xFFFE => self.hram[usize::from(addr - 0xFF80)] = v,
            0xFFFF => self.int_enable = v,
            _ => {}
        }
    }

    fn write_sound(&mut self, addr: u16, v: u8) {
        let i = usize::from(addr - 0xFF10);
        let powered = self.sound[0x16] & 0x80 != 0;
        if addr == 0xFF26 {
            if powered && v & 0x80 == 0 {
                self.sound = [0; 0x17];
            }
            self.sound[0x16] = v & 0x80;
        } else if powered {
            self.sound[i] = v;
        }
    }

    /// Reads memory as the CPU would with nothing blocking it, without side effects.
    pub fn peek(&self, addr: u16) -> u8 {
        match addr {
            0x0000..=0x7FFF => self.cart.read_rom(addr),
            0x8000..=0x9FFF => self.ppu.vram[usize::from(addr - 0x8000)],
            0xA000..=0xBFFF => self.cart.read_ram(addr),
            0xC000..=0xFDFF => self.wram[usize::from(addr & 0x1FFF)],
            0xFE00..=0xFE9F => self.ppu.oam[usize::from(addr - 0xFE00)],
            0xFEA0..=0xFEFF => 0,
            0xFF00 => 0xC0 | self.p1_select | self.joypad_lines(),
            0xFF01 => self.sb,
            0xFF02 => self.sc | 0x7E,
            0xFF04..=0xFF07 => self.timer.read(addr),
            0xFF0F => self.int_flag | 0xE0,
            0xFF10..=0xFF26 => {
                let i = usize::from(addr - 0xFF10);
                self.sound[i] | !APU_MASK[i]
            }
            0xFF30..=0xFF3F => self.wave[usize::from(addr - 0xFF30)],
            0xFF46 => self.dma_reg,
            0xFF40..=0xFF4B => self.ppu.read(addr),
            0xFF80..=0xFFFE => self.hram[usize::from(addr - 0xFF80)],
            0xFFFF => self.int_enable,
            _ => 0xFF,
        }
    }
}
