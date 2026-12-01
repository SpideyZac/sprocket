//! Cartridges: plain ROM, MBC1, MBC3 (without the clock), and MBC5, with optional
//! battery-backed RAM.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mbc {
    None,
    Mbc1,
    Mbc3,
    Mbc5,
}

#[derive(Debug, Clone)]
pub struct Cart {
    rom: Vec<u8>,
    ram: Vec<u8>,
    mbc: Mbc,
    battery: bool,
    ram_on: bool,
    /// MBC1: the 5-bit ROM bank register. MBC3: the 7-bit ROM bank. MBC5: the 9-bit ROM bank.
    rom_bank: u16,
    /// MBC1: the 2-bit upper bank register. MBC3 and MBC5: the RAM bank.
    upper: u8,
    /// MBC1's banking mode.
    mode: bool,
}

impl Cart {
    /// Reads the header and sets up the memory bank controller.
    pub fn new(mut rom: Vec<u8>) -> Result<Cart, String> {
        if rom.len() < 0x150 {
            return Err(format!(
                "the ROM is {} bytes, too small to hold a header",
                rom.len()
            ));
        }
        let kind = rom[0x147];
        let (mbc, has_ram, battery) = match kind {
            0x00 => (Mbc::None, false, false),
            0x08 => (Mbc::None, true, false),
            0x09 => (Mbc::None, true, true),
            0x01 => (Mbc::Mbc1, false, false),
            0x02 => (Mbc::Mbc1, true, false),
            0x03 => (Mbc::Mbc1, true, true),
            0x11 => (Mbc::Mbc3, false, false),
            0x12 => (Mbc::Mbc3, true, false),
            0x13 => (Mbc::Mbc3, true, true),
            0x19 | 0x1C => (Mbc::Mbc5, false, false),
            0x1A | 0x1D => (Mbc::Mbc5, true, false),
            0x1B | 0x1E => (Mbc::Mbc5, true, true),
            _ => {
                return Err(format!(
                    "cartridge type {kind:#04X} is not supported (plain ROM, MBC1, MBC3 without \
                     the clock, and MBC5 are)"
                ));
            }
        };
        let ram_size = match (has_ram, rom[0x149]) {
            (false, _) | (_, 0) => 0,
            (_, 1) => 0x800,
            (_, 2) => 0x2000,
            (_, 3) => 0x8000,
            (_, 4) => 0x20000,
            (_, 5) => 0x10000,
            (_, n) => return Err(format!("RAM size code {n:#04X} is not valid")),
        };
        let size = rom.len().max(0x8000).next_power_of_two();
        rom.resize(size, 0xFF);
        Ok(Cart {
            rom,
            ram: vec![0; ram_size],
            mbc,
            battery,
            ram_on: mbc == Mbc::None,
            rom_bank: 1,
            upper: 0,
            mode: false,
        })
    }

    /// Whether the cartridge RAM keeps its contents when the power is off.
    pub fn battery(&self) -> bool {
        self.battery && !self.ram.is_empty()
    }

    pub fn ram(&self) -> &[u8] {
        &self.ram
    }

    /// Restores saved RAM. A save of the wrong size changes nothing and is an error.
    pub fn load_ram(&mut self, data: &[u8]) -> Result<(), String> {
        if data.len() != self.ram.len() {
            return Err(format!(
                "the save is {} bytes, but the cartridge has {} bytes of RAM",
                data.len(),
                self.ram.len()
            ));
        }
        self.ram.copy_from_slice(data);
        Ok(())
    }

    /// The byte at `offset` in the ROM file, wrapped to its size.
    pub fn rom_byte(&self, offset: usize) -> u8 {
        self.rom[offset & (self.rom.len() - 1)]
    }

    fn rom_at(&self, bank: usize, addr: u16) -> u8 {
        let i = bank * 0x4000 + usize::from(addr & 0x3FFF);
        self.rom[i & (self.rom.len() - 1)]
    }

    /// The ROM bank mapped at `0x4000`, wrapped to the ROM's size.
    pub fn high_bank(&self) -> usize {
        let bank = match self.mbc {
            Mbc::None => 1,
            Mbc::Mbc1 => usize::from(self.upper) << 5 | usize::from(self.rom_bank.max(1)),
            Mbc::Mbc3 => usize::from(self.rom_bank.max(1)),
            Mbc::Mbc5 => usize::from(self.rom_bank),
        };
        bank & (self.rom.len() / 0x4000 - 1)
    }

    pub fn read_rom(&self, addr: u16) -> u8 {
        let bank = match self.mbc {
            _ if addr >= 0x4000 => self.high_bank(),
            Mbc::Mbc1 if self.mode => usize::from(self.upper) << 5,
            _ => 0,
        };
        self.rom_at(bank, addr)
    }

    fn ram_index(&self, addr: u16) -> Option<usize> {
        if !self.ram_on || self.ram.is_empty() || (self.mbc == Mbc::Mbc3 && self.upper > 3) {
            return None;
        }
        let bank = match self.mbc {
            Mbc::None => 0,
            Mbc::Mbc1 if self.mode => usize::from(self.upper),
            Mbc::Mbc1 => 0,
            Mbc::Mbc3 | Mbc::Mbc5 => usize::from(self.upper),
        };
        Some((bank * 0x2000 + usize::from(addr & 0x1FFF)) % self.ram.len())
    }

    pub fn read_ram(&self, addr: u16) -> u8 {
        self.ram_index(addr).map_or(0xFF, |i| self.ram[i])
    }

    pub fn write_ram(&mut self, addr: u16, v: u8) {
        if let Some(i) = self.ram_index(addr) {
            self.ram[i] = v;
        }
    }

    /// A write to the ROM area, which sets the controller's registers.
    pub fn write_rom(&mut self, addr: u16, v: u8) {
        match (self.mbc, addr >> 13) {
            (Mbc::None, _) => {}
            (Mbc::Mbc1, 0) => self.ram_on = v & 0x0F == 0x0A,
            (Mbc::Mbc1, 1) => self.rom_bank = u16::from(v & 0x1F),
            (Mbc::Mbc1, 2) => self.upper = v & 3,
            (Mbc::Mbc1, _) => self.mode = v & 1 == 1,
            (Mbc::Mbc3, 0) => self.ram_on = v & 0x0F == 0x0A,
            (Mbc::Mbc3, 1) => self.rom_bank = u16::from(v & 0x7F),
            // Values 8 and up select clock registers, which this cartridge does not have.
            (Mbc::Mbc3, 2) => self.upper = v & 0x0F,
            (Mbc::Mbc3, _) => {}
            (Mbc::Mbc5, 0) => self.ram_on = v == 0x0A,
            (Mbc::Mbc5, 1) if addr < 0x3000 => {
                self.rom_bank = (self.rom_bank & 0x100) | u16::from(v)
            }
            (Mbc::Mbc5, 1) => self.rom_bank = (self.rom_bank & 0xFF) | (u16::from(v & 1) << 8),
            (Mbc::Mbc5, 2) => self.upper = v & 0x0F,
            (Mbc::Mbc5, _) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A ROM of `banks` 16 KiB banks whose bytes hold their bank number.
    fn rom(kind: u8, banks: usize, ram: u8) -> Cart {
        let mut rom: Vec<u8> = (0..banks * 0x4000).map(|i| (i / 0x4000) as u8).collect();
        rom[0x147] = kind;
        rom[0x149] = ram;
        Cart::new(rom).unwrap()
    }

    #[test]
    fn mbc1_banks() {
        let mut c = rom(0x03, 128, 3);
        assert_eq!(c.read_rom(0x4000), 1);
        c.write_rom(0x2000, 0);
        assert_eq!(c.read_rom(0x4000), 1, "bank 0 reads as bank 1");
        c.write_rom(0x2000, 0x13);
        c.write_rom(0x4000, 2);
        assert_eq!(c.read_rom(0x4000), 0x53);
        assert_eq!(c.read_rom(0x0000), 0, "mode 0: the low area is bank 0");
        c.write_rom(0x6000, 1);
        assert_eq!(
            c.read_rom(0x0000),
            0x40,
            "mode 1: the upper bits apply to the low area"
        );
        c.write_rom(0x2000, 0x20);
        assert_eq!(
            c.read_rom(0x4000),
            0x41,
            "only 5 bits are kept, and 0 is still 1"
        );

        assert_eq!(c.read_ram(0xA000), 0xFF, "RAM starts disabled");
        c.write_ram(0xA000, 7);
        c.write_rom(0x0000, 0x0A);
        assert_eq!(
            c.read_ram(0xA000),
            0,
            "the write while disabled was dropped"
        );
        c.write_ram(0xA000, 7);
        assert_eq!(c.ram()[2 * 0x2000], 7, "mode 1 banks RAM");
        c.write_rom(0x6000, 0);
        assert_eq!(c.read_ram(0xA000), 0);
        assert!(c.battery());
        assert!(c.load_ram(&[1; 3]).is_err());
        assert_eq!(c.ram()[2 * 0x2000], 7, "a bad save changes nothing");
        c.load_ram(&vec![5; 0x8000]).unwrap();
        assert_eq!(c.read_ram(0xA000), 5);
    }

    #[test]
    fn mbc5_banks() {
        let mut c = rom(0x1B, 512, 4);
        c.write_rom(0x2000, 0);
        assert_eq!(c.read_rom(0x4000), 0, "MBC5 can map bank 0 high");
        c.write_rom(0x2000, 0x05);
        c.write_rom(0x3000, 1);
        assert_eq!(c.read_rom(0x4000), 5, "bank 0x105 holds 0x105 as a byte");
        c.write_rom(0x0000, 0x0A);
        c.write_rom(0x4000, 3);
        c.write_ram(0xA001, 9);
        assert_eq!(c.ram()[3 * 0x2000 + 1], 9);
    }

    #[test]
    fn mbc3_banks() {
        let mut c = rom(0x13, 128, 3);
        c.write_rom(0x2000, 0);
        assert_eq!(c.read_rom(0x4000), 1, "bank 0 reads as bank 1");
        assert_eq!(c.high_bank(), 1);
        c.write_rom(0x2000, 0xFF);
        assert_eq!(c.read_rom(0x4000), 0x7F, "7 bits are kept");
        assert_eq!(c.read_rom(0x0000), 0);
        c.write_rom(0x0000, 0x0A);
        c.write_rom(0x4000, 2);
        c.write_ram(0xA003, 4);
        assert_eq!(c.ram()[2 * 0x2000 + 3], 4);
        c.write_rom(0x4000, 8);
        assert_eq!(c.read_ram(0xA003), 0xFF, "no clock registers");
    }

    #[test]
    fn rejects_unsupported_carts() {
        let mut r = vec![0; 0x8000];
        r[0x147] = 0x0F;
        assert!(Cart::new(r).unwrap_err().contains("0x0F"));
        assert!(Cart::new(vec![0; 0x100]).is_err());
    }
}
