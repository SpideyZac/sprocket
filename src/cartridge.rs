//! Cartridges: the memory bank controller a ROM needs, and its header.

use crate::bank::BANK_SIZE;

/// A memory bank controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Mbc {
    /// A plain 32 KiB ROM.
    None,
    Mbc1,
    /// Without the clock.
    Mbc3,
    Mbc5,
}

impl Mbc {
    pub const ALL: [Mbc; 4] = [Mbc::None, Mbc::Mbc1, Mbc::Mbc3, Mbc::Mbc5];

    pub fn name(self) -> &'static str {
        match self {
            Mbc::None => "none",
            Mbc::Mbc1 => "mbc1",
            Mbc::Mbc3 => "mbc3",
            Mbc::Mbc5 => "mbc5",
        }
    }

    pub fn from_name(name: &str) -> Option<Mbc> {
        Mbc::ALL.into_iter().find(|m| m.name() == name)
    }

    /// The most 16 KiB ROM banks it can address. MBC1 is held to 512 KiB, where it can still
    /// bank RAM.
    pub fn max_banks(self) -> u32 {
        match self {
            Mbc::None => 2,
            Mbc::Mbc1 => 32,
            Mbc::Mbc3 => 128,
            Mbc::Mbc5 => 512,
        }
    }

    /// The most bytes of cartridge RAM it can address.
    pub fn max_ram(self) -> u32 {
        match self {
            Mbc::None => 0,
            Mbc::Mbc1 | Mbc::Mbc3 => 0x8000,
            Mbc::Mbc5 => 0x20000,
        }
    }

    /// The header's cartridge type.
    fn kind(self, ram: bool, battery: bool) -> u8 {
        match (self, ram, battery) {
            (Mbc::None, ..) => 0x00,
            (Mbc::Mbc1, false, _) => 0x01,
            (Mbc::Mbc1, true, false) => 0x02,
            (Mbc::Mbc1, true, true) => 0x03,
            (Mbc::Mbc3, false, _) => 0x11,
            (Mbc::Mbc3, true, false) => 0x12,
            (Mbc::Mbc3, true, true) => 0x13,
            (Mbc::Mbc5, false, _) => 0x19,
            (Mbc::Mbc5, true, false) => 0x1A,
            (Mbc::Mbc5, true, true) => 0x1B,
        }
    }

    fn from_kind(kind: u8) -> Option<(Mbc, bool, bool)> {
        Mbc::ALL.into_iter().find_map(|m| {
            [(false, false), (true, false), (true, true)]
                .into_iter()
                .find(|&(r, b)| m.kind(r, b) == kind && (m != Mbc::None || !r))
                .map(|(r, b)| (m, r, b))
        })
    }
}

/// What the header says beyond what the program needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    /// Up to 15 characters of printable ASCII.
    pub title: String,
    /// Sold in Japan (destination code 0) rather than elsewhere (1).
    pub japan: bool,
    /// The mask ROM version.
    pub version: u8,
}

impl Default for Header {
    fn default() -> Header {
        Header {
            title: "SPROCKET".into(),
            japan: false,
            version: 0,
        }
    }
}

/// The cartridge a program needs: its controller, ROM banks, and RAM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cart {
    pub mbc: Mbc,
    /// 16 KiB banks: a power of two, at least 2.
    pub banks: u32,
    /// Bytes of cartridge RAM: 0, 8 KiB, 32 KiB, or 128 KiB.
    pub ram: u32,
    pub battery: bool,
}

impl Cart {
    /// The smallest cartridge for `used` banks (at least 2) and `ram` bytes of RAM. `want` is a
    /// controller asked for; otherwise MBC1 when it can do, and MBC5 when it cannot. `banked` says
    /// the program switches banks, so it needs a controller even in 32 KiB.
    pub fn choose(
        used: u32,
        banked: bool,
        ram: u32,
        battery: bool,
        want: Option<Mbc>,
    ) -> Result<Cart, String> {
        let banks = used.max(2).next_power_of_two();
        let ram = match ram {
            0 => 0,
            1..=0x2000 => 0x2000,
            0x2001..=0x8000 => 0x8000,
            _ => 0x20000,
        };
        let fits =
            |m: Mbc| banks <= m.max_banks() && ram <= m.max_ram() && (m != Mbc::None || !banked);
        let mbc = match want {
            Some(m) if fits(m) => m,
            Some(m) => {
                let why = if banks > m.max_banks() {
                    format!("needs {} KiB of ROM", banks * 16)
                } else if m == Mbc::None && banked {
                    "switches banks".to_string()
                } else if banks > m.max_banks() {
                    format!("needs {} KiB of ROM", banks * 16)
                } else {
                    format!("needs {} KiB of cartridge RAM", ram / 1024)
                };
                let most = match m {
                    Mbc::None => "a cartridge without a controller holds 32 KiB of ROM and no RAM"
                        .to_string(),
                    m => format!(
                        "{} reaches {} KiB of ROM and {} KiB of RAM",
                        m.name().to_uppercase(),
                        m.max_banks() * 16,
                        m.max_ram() / 1024
                    ),
                };
                return Err(format!("the program {why}, but {most}"));
            }
            None if !banked && ram == 0 && banks == 2 => Mbc::None,
            None if fits(Mbc::Mbc1) => Mbc::Mbc1,
            None if fits(Mbc::Mbc5) => Mbc::Mbc5,
            None => {
                return Err(format!(
                    "the program needs {} KiB of ROM, but cartridges reach 8192 KiB",
                    banks * 16
                ));
            }
        };
        Ok(Cart {
            mbc,
            banks,
            ram,
            battery: battery && ram > 0,
        })
    }

    /// Writes the header into `rom` and fills in both checksums. The code starts at `0x150`.
    pub fn write_header(&self, rom: &mut [u8], h: &Header) {
        rom[0x100..0x104].copy_from_slice(&[0x00, 0xC3, 0x50, 0x01]);
        rom[0x104..0x134].copy_from_slice(&LOGO);
        let title = title_bytes(&h.title);
        rom[0x134..0x144].copy_from_slice(&title);
        rom[0x144..0x147].fill(0);
        rom[0x147] = self.mbc.kind(self.ram > 0, self.battery);
        rom[0x148] = self.banks.trailing_zeros() as u8 - 1;
        rom[0x149] = match self.ram {
            0 => 0,
            0x2000 => 2,
            0x8000 => 3,
            _ => 4,
        };
        rom[0x14A] = u8::from(!h.japan);
        rom[0x14B] = 0;
        rom[0x14C] = h.version;
        rom[0x14D] = header_checksum(rom);
        let sum = global_checksum(rom);
        rom[0x14E..0x150].copy_from_slice(&sum.to_be_bytes());
    }
}

/// The DMG boot ROM checks these bytes at `0x104`.
pub const LOGO: [u8; 48] = [
    0xCE, 0xED, 0x66, 0x66, 0xCC, 0x0D, 0x00, 0x0B, 0x03, 0x73, 0x00, 0x83, 0x00, 0x0C, 0x00, 0x0D,
    0x00, 0x08, 0x11, 0x1F, 0x88, 0x89, 0x00, 0x0E, 0xDC, 0xCC, 0x6E, 0xE6, 0xDD, 0xDD, 0xD9, 0x99,
    0xBB, 0xBB, 0x67, 0x63, 0x6E, 0x0E, 0xEC, 0xCC, 0xDD, 0xDC, 0x99, 0x9F, 0xBB, 0xB9, 0x33, 0x3E,
];

/// A title as the header holds it: upper-case printable ASCII, at most 15 bytes, padded with
/// zeros to 16. Other characters become `_`.
fn title_bytes(title: &str) -> [u8; 16] {
    let mut out = [0u8; 16];
    for (o, c) in out.iter_mut().zip(title.chars().take(15)) {
        *o = match c.to_ascii_uppercase() {
            c @ ' '..='~' => c as u8,
            _ => b'_',
        };
    }
    out
}

/// The checksum the boot ROM checks: over `0x134..0x14D`.
pub fn header_checksum(rom: &[u8]) -> u8 {
    rom[0x134..0x14D]
        .iter()
        .fold(0u8, |c, &b| c.wrapping_sub(b).wrapping_sub(1))
}

/// The sum of every byte but the checksum's own two.
pub fn global_checksum(rom: &[u8]) -> u16 {
    rom.iter()
        .enumerate()
        .filter(|&(i, _)| i != 0x14E && i != 0x14F)
        .fold(0u16, |s, (_, &b)| s.wrapping_add(u16::from(b)))
}

/// What a ROM's header says, read back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Info {
    pub title: String,
    pub cart: Cart,
    pub japan: bool,
    pub version: u8,
    pub header_checksum: u8,
    pub global_checksum: u16,
}

/// Reads a ROM's header and checks it: the logo, the codes, the size, and both checksums. Every
/// problem found is listed.
pub fn verify(rom: &[u8]) -> Result<Info, Vec<String>> {
    let mut errors = Vec::new();
    if rom.len() < 0x8000 || !rom.len().is_power_of_two() {
        errors.push(format!(
            "the ROM is {} bytes; a cartridge holds a power of two from 32 KiB",
            rom.len()
        ));
        if rom.len() < 0x150 {
            return Err(errors);
        }
    }
    if rom[0x104..0x134] != LOGO {
        errors.push("the logo at $0104 is not the one the boot ROM checks".into());
    }
    let kind = Mbc::from_kind(rom[0x147]);
    if kind.is_none() {
        errors.push(format!(
            "cartridge type ${:02X} is not one Sprocket makes",
            rom[0x147]
        ));
    }
    let banks = match rom[0x148] {
        n @ 0..=8 => 2u32 << n,
        n => {
            errors.push(format!("ROM size code ${n:02X} is not valid"));
            0
        }
    };
    if banks as usize * BANK_SIZE as usize != rom.len() {
        errors.push(format!(
            "the header says {} KiB of ROM, but the file is {} KiB",
            banks * 16,
            rom.len() / 1024
        ));
    }
    let ram = match rom[0x149] {
        0 => 0,
        2 => 0x2000,
        3 => 0x8000,
        4 => 0x20000,
        5 => 0x10000,
        n => {
            errors.push(format!("RAM size code ${n:02X} is not valid"));
            0
        }
    };
    if let Some((mbc, has_ram, _)) = kind
        && has_ram != (ram > 0)
    {
        errors.push(format!(
            "the cartridge type says {} RAM, but the RAM size is {} KiB",
            if has_ram { "it has" } else { "no" },
            ram / 1024
        ));
        let _ = mbc;
    }
    if let Some((mbc, ..)) = kind
        && (banks > mbc.max_banks() || ram > mbc.max_ram())
    {
        errors.push(format!(
            "{} cannot reach {} KiB of ROM and {} KiB of RAM",
            mbc.name().to_uppercase(),
            banks * 16,
            ram / 1024
        ));
    }
    if rom[0x14A] > 1 {
        errors.push(format!("destination code ${:02X} is not valid", rom[0x14A]));
    }
    let hc = header_checksum(rom);
    if rom[0x14D] != hc {
        errors.push(format!(
            "the header checksum is ${:02X}, but the header sums to ${hc:02X}",
            rom[0x14D]
        ));
    }
    let gc = global_checksum(rom);
    let stored = u16::from_be_bytes([rom[0x14E], rom[0x14F]]);
    if stored != gc {
        errors.push(format!(
            "the global checksum is ${stored:04X}, but the ROM sums to ${gc:04X}"
        ));
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    let (mbc, _, battery) = kind.expect("checked above");
    let title = rom[0x134..0x144]
        .iter()
        .take_while(|&&b| b != 0)
        .map(|&b| b as char)
        .collect();
    Ok(Info {
        title,
        cart: Cart {
            mbc,
            banks,
            ram,
            battery,
        },
        japan: rom[0x14A] == 0,
        version: rom[0x14C],
        header_checksum: hc,
        global_checksum: gc,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choosing_a_cartridge() {
        let c = |used, banked, ram, want| Cart::choose(used, banked, ram, true, want);
        assert_eq!(c(2, false, 0, None).unwrap().mbc, Mbc::None);
        let small = c(2, false, 100, None).unwrap();
        assert_eq!(
            (small.mbc, small.ram, small.battery),
            (Mbc::Mbc1, 0x2000, true)
        );
        let banked = c(5, true, 0, None).unwrap();
        assert_eq!((banked.mbc, banked.banks), (Mbc::Mbc1, 8));
        assert_eq!(c(33, true, 0, None).unwrap().mbc, Mbc::Mbc5);
        assert_eq!(c(3, true, 0x8001, None).unwrap().mbc, Mbc::Mbc5);
        assert_eq!(c(3, true, 0, Some(Mbc::Mbc3)).unwrap().mbc, Mbc::Mbc3);
        assert_eq!(
            c(2, true, 0, Some(Mbc::None)).unwrap_err(),
            "the program switches banks, but a cartridge without a controller holds 32 KiB of \
             ROM and no RAM"
        );
        assert_eq!(
            c(40, true, 0, Some(Mbc::Mbc1)).unwrap_err(),
            "the program needs 1024 KiB of ROM, but MBC1 reaches 512 KiB of ROM and 32 KiB of RAM"
        );
        assert!(c(600, true, 0, None).is_err());
        assert!(!Cart::choose(2, false, 100, false, None).unwrap().battery);
    }

    #[test]
    fn headers_verify() {
        let cart = Cart::choose(5, true, 0x2000, true, None).unwrap();
        let mut rom = vec![0u8; cart.banks as usize * 0x4000];
        let h = Header {
            title: "my game: Ünder".into(),
            japan: true,
            version: 2,
        };
        cart.write_header(&mut rom, &h);
        let info = verify(&rom).unwrap();
        assert_eq!(info.title, "MY GAME: _NDER");
        assert_eq!(info.cart, cart);
        assert!(info.japan);
        assert_eq!(info.version, 2);
        rom[0x200] = 1;
        rom[0x147] = 0x05;
        rom[0x105] = 0;
        let errors = verify(&rom).unwrap_err();
        assert_eq!(errors.len(), 4, "{errors:?}");
        assert!(verify(&rom[..0x9000]).is_err());
    }
}
