//! The SM83 core. Every memory access takes one machine cycle through [`Bus`], so the rest of the
//! machine sees reads and writes at the cycle the hardware makes them.

use super::bus::Bus;

const Z: u8 = 0x80;
const N: u8 = 0x40;
const H: u8 = 0x20;
const C: u8 = 0x10;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cpu {
    pub a: u8,
    pub f: u8,
    pub b: u8,
    pub c: u8,
    pub d: u8,
    pub e: u8,
    pub h: u8,
    pub l: u8,
    pub sp: u16,
    pub pc: u16,
    pub ime: bool,
    /// `ei` ran: interrupts turn on after the next instruction.
    ei_pending: bool,
    pub halted: bool,
    /// `halt` ran with interrupts off and one already pending: the next opcode byte is read
    /// twice.
    halt_bug: bool,
    pub stopped: bool,
    /// An undefined opcode ran; the CPU hangs until reset.
    pub locked: bool,
}

impl Cpu {
    /// The registers as the DMG boot ROM leaves them.
    pub fn new() -> Cpu {
        Cpu {
            a: 0x01,
            f: 0xB0,
            b: 0x00,
            c: 0x13,
            d: 0x00,
            e: 0xD8,
            h: 0x01,
            l: 0x4D,
            sp: 0xFFFE,
            pc: 0x0100,
            ime: false,
            ei_pending: false,
            halted: false,
            halt_bug: false,
            stopped: false,
            locked: false,
        }
    }

    /// Runs one instruction, one interrupt dispatch, or one idle cycle.
    pub fn step(&mut self, bus: &mut Bus) {
        if self.locked {
            bus.cycle();
            return;
        }
        if self.stopped {
            if bus.joypad_lines() != 0x0F {
                self.stopped = false;
            } else {
                bus.idle();
                return;
            }
        }
        if self.halted {
            bus.cycle();
            if bus.pending() == 0 {
                return;
            }
            self.halted = false;
        }
        let enable = self.ei_pending;
        if self.ime && bus.pending() != 0 {
            self.dispatch(bus);
            return;
        }
        let op = self.fetch(bus);
        self.exec(op, bus);
        if enable && self.ei_pending {
            self.ime = true;
            self.ei_pending = false;
        }
    }

    fn dispatch(&mut self, bus: &mut Bus) {
        self.ime = false;
        if self.halt_bug {
            self.halt_bug = false;
            self.pc = self.pc.wrapping_sub(1);
        }
        bus.cycle();
        bus.cycle();
        self.sp = self.sp.wrapping_sub(1);
        bus.write(self.sp, (self.pc >> 8) as u8);
        // Pushing the high byte onto IE can cancel the interrupt; the CPU then jumps to 0.
        let pending = bus.pending();
        self.sp = self.sp.wrapping_sub(1);
        bus.write(self.sp, self.pc as u8);
        if pending == 0 {
            self.pc = 0;
        } else {
            let bit = pending.trailing_zeros() as u8;
            bus.int_flag &= !(1 << bit);
            self.pc = 0x40 + 8 * u16::from(bit);
        }
        bus.cycle();
    }

    fn fetch(&mut self, bus: &mut Bus) -> u8 {
        let v = bus.read(self.pc);
        if self.halt_bug {
            self.halt_bug = false;
        } else {
            self.pc = self.pc.wrapping_add(1);
        }
        v
    }

    fn fetch16(&mut self, bus: &mut Bus) -> u16 {
        let lo = self.fetch(bus);
        let hi = self.fetch(bus);
        u16::from_le_bytes([lo, hi])
    }

    fn hl(&self) -> u16 {
        u16::from_be_bytes([self.h, self.l])
    }

    fn set_hl(&mut self, v: u16) {
        [self.h, self.l] = v.to_be_bytes();
    }

    /// `BC`, `DE`, `HL`, `SP` by their encoding.
    fn rr(&self, i: u8) -> u16 {
        match i {
            0 => u16::from_be_bytes([self.b, self.c]),
            1 => u16::from_be_bytes([self.d, self.e]),
            2 => self.hl(),
            _ => self.sp,
        }
    }

    fn set_rr(&mut self, i: u8, v: u16) {
        match i {
            0 => [self.b, self.c] = v.to_be_bytes(),
            1 => [self.d, self.e] = v.to_be_bytes(),
            2 => self.set_hl(v),
            _ => self.sp = v,
        }
    }

    /// `B C D E H L (HL) A` by their encoding.
    fn r(&mut self, bus: &mut Bus, i: u8) -> u8 {
        match i {
            0 => self.b,
            1 => self.c,
            2 => self.d,
            3 => self.e,
            4 => self.h,
            5 => self.l,
            6 => bus.read(self.hl()),
            _ => self.a,
        }
    }

    fn set_r(&mut self, bus: &mut Bus, i: u8, v: u8) {
        match i {
            0 => self.b = v,
            1 => self.c = v,
            2 => self.d = v,
            3 => self.e = v,
            4 => self.h = v,
            5 => self.l = v,
            6 => bus.write(self.hl(), v),
            _ => self.a = v,
        }
    }

    fn flags(&mut self, z: bool, n: bool, h: bool, c: bool) {
        self.f = (u8::from(z) << 7) | (u8::from(n) << 6) | (u8::from(h) << 5) | (u8::from(c) << 4);
    }

    fn carry(&self) -> u8 {
        (self.f >> 4) & 1
    }

    /// `NZ Z NC C` by their encoding.
    fn cond(&self, i: u8) -> bool {
        match i & 3 {
            0 => self.f & Z == 0,
            1 => self.f & Z != 0,
            2 => self.f & C == 0,
            _ => self.f & C != 0,
        }
    }

    fn push(&mut self, bus: &mut Bus, v: u16) {
        self.sp = self.sp.wrapping_sub(1);
        bus.write(self.sp, (v >> 8) as u8);
        self.sp = self.sp.wrapping_sub(1);
        bus.write(self.sp, v as u8);
    }

    fn pop(&mut self, bus: &mut Bus) -> u16 {
        let lo = bus.read(self.sp);
        self.sp = self.sp.wrapping_add(1);
        let hi = bus.read(self.sp);
        self.sp = self.sp.wrapping_add(1);
        u16::from_le_bytes([lo, hi])
    }

    /// `ADD ADC SUB SBC AND XOR OR CP` by their encoding.
    fn alu(&mut self, op: u8, v: u8) {
        let a = self.a;
        match op {
            0 | 1 => {
                let c = if op == 1 { self.carry() } else { 0 };
                let r = u16::from(a) + u16::from(v) + u16::from(c);
                self.a = r as u8;
                self.flags(
                    r as u8 == 0,
                    false,
                    (a & 0xF) + (v & 0xF) + c > 0xF,
                    r > 0xFF,
                );
            }
            2 | 3 | 7 => {
                let c = if op == 3 { self.carry() } else { 0 };
                let r = i16::from(a) - i16::from(v) - i16::from(c);
                let h = i16::from(a & 0xF) - i16::from(v & 0xF) - i16::from(c) < 0;
                self.flags(r as u8 == 0, true, h, r < 0);
                if op != 7 {
                    self.a = r as u8;
                }
            }
            4 => {
                self.a &= v;
                self.flags(self.a == 0, false, true, false);
            }
            5 => {
                self.a ^= v;
                self.flags(self.a == 0, false, false, false);
            }
            _ => {
                self.a |= v;
                self.flags(self.a == 0, false, false, false);
            }
        }
    }

    /// `RLC RRC RL RR SLA SRA SWAP SRL` by their encoding; sets Z from the result.
    fn shift(&mut self, op: u8, v: u8) -> u8 {
        let (r, c) = match op {
            0 => (v.rotate_left(1), v >> 7),
            1 => (v.rotate_right(1), v & 1),
            2 => ((v << 1) | self.carry(), v >> 7),
            3 => ((v >> 1) | (self.carry() << 7), v & 1),
            4 => (v << 1, v >> 7),
            5 => ((v >> 1) | (v & 0x80), v & 1),
            6 => (v.rotate_left(4), 0),
            _ => (v >> 1, v & 1),
        };
        self.flags(r == 0, false, false, c == 1);
        r
    }

    fn add_sp(&mut self, bus: &mut Bus) -> u16 {
        let e = self.fetch(bus);
        let sp = self.sp;
        let h = (sp & 0xF) + u16::from(e & 0xF) > 0xF;
        let c = (sp & 0xFF) + u16::from(e) > 0xFF;
        self.flags(false, false, h, c);
        sp.wrapping_add(e as i8 as u16)
    }

    fn exec(&mut self, op: u8, bus: &mut Bus) {
        let y = (op >> 3) & 7;
        let z = op & 7;
        match op {
            0x00 => {}
            0x76 => {
                if !self.ime && bus.pending() != 0 {
                    self.halt_bug = true;
                } else {
                    self.halted = true;
                }
            }
            0x40..=0x7F => {
                let v = self.r(bus, z);
                self.set_r(bus, y, v);
            }
            0x80..=0xBF => {
                let v = self.r(bus, z);
                self.alu(y, v);
            }
            0x01 | 0x11 | 0x21 | 0x31 => {
                let v = self.fetch16(bus);
                self.set_rr(op >> 4, v);
            }
            0x02 | 0x12 => bus.write(self.rr(op >> 4), self.a),
            0x0A | 0x1A => self.a = bus.read(self.rr(op >> 4)),
            0x22 | 0x32 | 0x2A | 0x3A => {
                let hl = self.hl();
                if op & 8 == 0 {
                    bus.write(hl, self.a);
                } else {
                    self.a = bus.read(hl);
                }
                let step = if op & 0x10 == 0 { 1 } else { 0xFFFF };
                self.set_hl(hl.wrapping_add(step));
            }
            0x03 | 0x13 | 0x23 | 0x33 | 0x0B | 0x1B | 0x2B | 0x3B => {
                let i = (op >> 4) & 3;
                let step = if op & 8 == 0 { 1 } else { 0xFFFF };
                self.set_rr(i, self.rr(i).wrapping_add(step));
                bus.cycle();
            }
            0x04 | 0x0C | 0x14 | 0x1C | 0x24 | 0x2C | 0x34 | 0x3C => {
                let v = self.r(bus, y).wrapping_add(1);
                self.f =
                    (self.f & C) | if v == 0 { Z } else { 0 } | if v & 0xF == 0 { H } else { 0 };
                self.set_r(bus, y, v);
            }
            0x05 | 0x0D | 0x15 | 0x1D | 0x25 | 0x2D | 0x35 | 0x3D => {
                let v = self.r(bus, y).wrapping_sub(1);
                self.f = (self.f & C)
                    | N
                    | if v == 0 { Z } else { 0 }
                    | if v & 0xF == 0xF { H } else { 0 };
                self.set_r(bus, y, v);
            }
            0x06 | 0x0E | 0x16 | 0x1E | 0x26 | 0x2E | 0x36 | 0x3E => {
                let v = self.fetch(bus);
                self.set_r(bus, y, v);
            }
            0x07 | 0x0F | 0x17 | 0x1F => {
                let a = self.shift(y, self.a);
                self.a = a;
                self.f &= !Z;
            }
            0x08 => {
                let addr = self.fetch16(bus);
                bus.write(addr, self.sp as u8);
                bus.write(addr.wrapping_add(1), (self.sp >> 8) as u8);
            }
            0x09 | 0x19 | 0x29 | 0x39 => {
                let hl = self.hl();
                let v = self.rr(op >> 4);
                let (r, c) = hl.overflowing_add(v);
                let h = (hl & 0xFFF) + (v & 0xFFF) > 0xFFF;
                self.f = (self.f & Z) | if h { H } else { 0 } | if c { C } else { 0 };
                self.set_hl(r);
                bus.cycle();
            }
            0x10 => {
                self.fetch(bus);
                bus.reset_div();
                if bus.joypad_lines() == 0x0F {
                    self.stopped = true;
                }
            }
            0x18 => {
                let e = self.fetch(bus) as i8;
                self.pc = self.pc.wrapping_add(e as u16);
                bus.cycle();
            }
            0x20 | 0x28 | 0x30 | 0x38 => {
                let e = self.fetch(bus) as i8;
                if self.cond(y) {
                    self.pc = self.pc.wrapping_add(e as u16);
                    bus.cycle();
                }
            }
            0x27 => {
                let mut a = self.a;
                let mut c = self.f & C != 0;
                if self.f & N == 0 {
                    if c || a > 0x99 {
                        a = a.wrapping_add(0x60);
                        c = true;
                    }
                    if self.f & H != 0 || a & 0xF > 9 {
                        a = a.wrapping_add(6);
                    }
                } else {
                    if c {
                        a = a.wrapping_sub(0x60);
                    }
                    if self.f & H != 0 {
                        a = a.wrapping_sub(6);
                    }
                }
                self.a = a;
                self.f = (self.f & N) | if a == 0 { Z } else { 0 } | if c { C } else { 0 };
            }
            0x2F => {
                self.a = !self.a;
                self.f |= N | H;
            }
            0x37 => self.f = (self.f & Z) | C,
            0x3F => self.f = (self.f & Z) | ((self.f & C) ^ C),
            0xC0 | 0xC8 | 0xD0 | 0xD8 => {
                bus.cycle();
                if self.cond(y) {
                    self.pc = self.pop(bus);
                    bus.cycle();
                }
            }
            0xC9 | 0xD9 => {
                self.pc = self.pop(bus);
                bus.cycle();
                if op == 0xD9 {
                    self.ime = true;
                }
            }
            0xC1 | 0xD1 | 0xE1 | 0xF1 => {
                let v = self.pop(bus);
                match (op >> 4) & 3 {
                    3 => [self.a, self.f] = [(v >> 8) as u8, v as u8 & 0xF0],
                    i => self.set_rr(i, v),
                }
            }
            0xC5 | 0xD5 | 0xE5 | 0xF5 => {
                let v = match (op >> 4) & 3 {
                    3 => u16::from_be_bytes([self.a, self.f]),
                    i => self.rr(i),
                };
                bus.cycle();
                self.push(bus, v);
            }
            0xC2 | 0xCA | 0xD2 | 0xDA | 0xC3 => {
                let addr = self.fetch16(bus);
                if op == 0xC3 || self.cond(y) {
                    self.pc = addr;
                    bus.cycle();
                }
            }
            0xE9 => self.pc = self.hl(),
            0xC4 | 0xCC | 0xD4 | 0xDC | 0xCD => {
                let addr = self.fetch16(bus);
                if op == 0xCD || self.cond(y) {
                    bus.cycle();
                    self.push(bus, self.pc);
                    self.pc = addr;
                }
            }
            0xC6 | 0xCE | 0xD6 | 0xDE | 0xE6 | 0xEE | 0xF6 | 0xFE => {
                let v = self.fetch(bus);
                self.alu(y, v);
            }
            0xC7 | 0xCF | 0xD7 | 0xDF | 0xE7 | 0xEF | 0xF7 | 0xFF => {
                bus.cycle();
                self.push(bus, self.pc);
                self.pc = u16::from(y) * 8;
            }
            0xCB => {
                let cb = self.fetch(bus);
                let (y, z) = ((cb >> 3) & 7, cb & 7);
                let v = self.r(bus, z);
                match cb >> 6 {
                    0 => {
                        let r = self.shift(y, v);
                        self.set_r(bus, z, r);
                    }
                    1 => self.f = (self.f & C) | H | if v & (1 << y) == 0 { Z } else { 0 },
                    2 => self.set_r(bus, z, v & !(1 << y)),
                    _ => self.set_r(bus, z, v | (1 << y)),
                }
            }
            0xE0 | 0xF0 => {
                let addr = 0xFF00 | u16::from(self.fetch(bus));
                if op == 0xE0 {
                    bus.write(addr, self.a);
                } else {
                    self.a = bus.read(addr);
                }
            }
            0xE2 => bus.write(0xFF00 | u16::from(self.c), self.a),
            0xF2 => self.a = bus.read(0xFF00 | u16::from(self.c)),
            0xEA | 0xFA => {
                let addr = self.fetch16(bus);
                if op == 0xEA {
                    bus.write(addr, self.a);
                } else {
                    self.a = bus.read(addr);
                }
            }
            0xE8 => {
                self.sp = self.add_sp(bus);
                bus.cycle();
                bus.cycle();
            }
            0xF8 => {
                let v = self.add_sp(bus);
                self.set_hl(v);
                bus.cycle();
            }
            0xF9 => {
                self.sp = self.hl();
                bus.cycle();
            }
            0xF3 => {
                self.ime = false;
                self.ei_pending = false;
            }
            0xFB => self.ei_pending = true,
            _ => self.locked = true,
        }
    }
}

impl Default for Cpu {
    fn default() -> Self {
        Cpu::new()
    }
}
