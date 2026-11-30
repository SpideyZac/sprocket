//! `DIV`, `TIMA`, `TMA`, and `TAC`. `TIMA` counts falling edges of one bit of the internal
//! 16-bit divider, so writes to `DIV` and `TAC` can bump it, as on the hardware.

#[derive(Debug, Clone)]
pub struct Timer {
    /// The internal counter; `DIV` is its high byte.
    pub div: u16,
    pub tima: u8,
    pub tma: u8,
    pub tac: u8,
    /// `TIMA` overflowed in the last cycle; it reloads from `TMA` in this one.
    overflowed: bool,
    /// `TIMA` reloaded in this cycle, so writes to it are ignored and writes to `TMA` go
    /// through to it.
    reloading: bool,
}

impl Timer {
    pub fn new() -> Timer {
        Timer {
            div: 0xABCC,
            tima: 0,
            tma: 0,
            tac: 0xF8,
            overflowed: false,
            reloading: false,
        }
    }

    fn signal(&self) -> bool {
        const BIT: [u16; 4] = [1 << 9, 1 << 3, 1 << 5, 1 << 7];
        self.tac & 4 != 0 && self.div & BIT[usize::from(self.tac & 3)] != 0
    }

    fn increment(&mut self) {
        let (v, over) = self.tima.overflowing_add(1);
        self.tima = v;
        self.overflowed = over;
    }

    /// Advances one machine cycle. Returns whether the timer interrupt fires.
    pub fn cycle(&mut self) -> bool {
        self.reloading = false;
        let mut irq = false;
        if self.overflowed {
            self.overflowed = false;
            self.reloading = true;
            self.tima = self.tma;
            irq = true;
        }
        let before = self.signal();
        self.div = self.div.wrapping_add(4);
        if before && !self.signal() {
            self.increment();
        }
        irq
    }

    pub fn read(&self, addr: u16) -> u8 {
        match addr {
            0xFF04 => (self.div >> 8) as u8,
            0xFF05 => self.tima,
            0xFF06 => self.tma,
            _ => self.tac | 0xF8,
        }
    }

    pub fn write(&mut self, addr: u16, v: u8) {
        let before = self.signal();
        match addr {
            0xFF04 => self.div = 0,
            0xFF05 => {
                if !self.reloading {
                    self.tima = v;
                    self.overflowed = false;
                }
            }
            0xFF06 => {
                self.tma = v;
                if self.reloading {
                    self.tima = v;
                }
            }
            _ => self.tac = v & 7,
        }
        if before && !self.signal() {
            self.increment();
        }
    }
}

impl Default for Timer {
    fn default() -> Self {
        Timer::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(t: &mut Timer, cycles: u32) -> u32 {
        (0..cycles).filter(|_| t.cycle()).count() as u32
    }

    #[test]
    fn counts_at_the_selected_rate() {
        let mut t = Timer::new();
        t.write(0xFF04, 0);
        t.write(0xFF07, 0b101);
        run(&mut t, 4 * 10);
        assert_eq!(t.tima, 10);
        t.write(0xFF07, 0b100);
        t.write(0xFF04, 0);
        let before = t.tima;
        run(&mut t, 256);
        assert_eq!(t.tima, before + 1);
    }

    #[test]
    fn overflow_reloads_one_cycle_later_and_interrupts() {
        let mut t = Timer::new();
        t.write(0xFF04, 0);
        t.write(0xFF06, 0x80);
        t.write(0xFF05, 0xFF);
        t.write(0xFF07, 0b101);
        assert_eq!(run(&mut t, 4), 0);
        assert_eq!(t.tima, 0, "zero for one cycle after overflowing");
        assert!(t.cycle());
        assert_eq!(t.tima, 0x80);
    }

    #[test]
    fn writing_tima_during_the_overflow_cycle_cancels_the_reload() {
        let mut t = Timer::new();
        t.write(0xFF04, 0);
        t.write(0xFF06, 0x80);
        t.write(0xFF05, 0xFF);
        t.write(0xFF07, 0b101);
        run(&mut t, 4);
        t.write(0xFF05, 0x12);
        assert!(!t.cycle());
        assert_eq!(t.tima, 0x12);
    }

    #[test]
    fn writes_in_the_reload_cycle() {
        let mut t = Timer::new();
        t.write(0xFF04, 0);
        t.write(0xFF06, 0x80);
        t.write(0xFF05, 0xFF);
        t.write(0xFF07, 0b101);
        run(&mut t, 4);
        assert!(t.cycle());
        t.write(0xFF05, 0x12);
        assert_eq!(t.tima, 0x80, "a TIMA write in the reload cycle is ignored");
        t.write(0xFF06, 0x33);
        assert_eq!(t.tima, 0x33, "a TMA write in the reload cycle reaches TIMA");
    }

    #[test]
    fn div_and_tac_writes_can_bump_tima() {
        let mut t = Timer::new();
        t.write(0xFF04, 0);
        t.write(0xFF07, 0b101);
        run(&mut t, 2);
        assert_eq!(t.tima, 0);
        t.write(0xFF04, 0);
        assert_eq!(
            t.tima, 1,
            "resetting DIV while the bit is set is a falling edge"
        );
        run(&mut t, 2);
        t.write(0xFF07, 0b001);
        assert_eq!(
            t.tima, 2,
            "disabling the timer while the bit is set is a falling edge"
        );
        assert_eq!(t.read(0xFF07), 0xF9);
    }
}
