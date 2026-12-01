//! The save format: how the `sram` globals sit in battery-backed cartridge RAM.
//!
//! Cartridge RAM holds two copies, at `0xA000` and `0xB000`. `save` writes the older one, so a
//! power cut while saving leaves the newer one whole. A copy is a header and then the `sram`
//! globals' bytes in order:
//!
//! | offset | bytes                                                        |
//! |--------|--------------------------------------------------------------|
//! | 0      | `S`, `V`, written last                                       |
//! | 2      | checksum of everything from offset 4: two running byte sums  |
//! | 4      | layout hash of the `sram` globals' names and sizes           |
//! | 6      | sequence number, one more for each save (wrapping)           |
//! | 7      | 0                                                            |
//! | 8      | the data                                                     |
//!
//! At startup a program takes the newer valid copy whose layout hash matches its own, and keeps
//! its initial values when there is none.

use crate::ir::Module;

/// Where the two copies start in cartridge RAM.
pub const COPIES: [u16; 2] = [0xA000, 0xB000];
pub const MAGIC: [u8; 2] = *b"SV";
pub const HEADER: u16 = 8;

/// The `sram` globals of a program: their layout hash and total size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    pub hash: u16,
    pub len: u16,
}

impl Layout {
    /// The layout of `m`'s `sram` globals, if it has any.
    pub fn of(m: &Module) -> Option<Layout> {
        let mut hash: u32 = 0x811C_9DC5;
        let mut len = 0u16;
        let mut any = false;
        for g in m.globals.iter().filter(|g| g.sram) {
            any = true;
            len += g.size;
            for b in g.name.bytes().chain([0]).chain(g.size.to_le_bytes()) {
                hash = (hash ^ u32::from(b)).wrapping_mul(0x0100_0193);
            }
        }
        any.then_some(Layout {
            hash: (hash ^ (hash >> 16)) as u16,
            len,
        })
    }

    /// The data of the newest valid copy in a cartridge RAM image, if there is one.
    pub fn read(&self, ram: &[u8]) -> Option<Vec<u8>> {
        let mut best: Option<(u8, Vec<u8>)> = None;
        for base in COPIES {
            let at = usize::from(base - 0xA000);
            let end = at + usize::from(HEADER + self.len);
            let Some(copy) = ram.get(at..end) else {
                continue;
            };
            let valid = copy[..2] == MAGIC
                && copy[2..4] == checksum(&copy[4..])
                && copy[4..6] == self.hash.to_le_bytes();
            if !valid {
                continue;
            }
            let seq = copy[6];
            if best
                .as_ref()
                .is_none_or(|(s, _)| (seq.wrapping_sub(*s) as i8) > 0)
            {
                best = Some((seq, copy[8..].to_vec()));
            }
        }
        best.map(|(_, data)| data)
    }

    /// A cartridge RAM image of `size` bytes holding one copy of `data`, as the first save of a
    /// program would leave it.
    pub fn write(&self, data: &[u8], size: usize) -> Vec<u8> {
        assert_eq!(data.len(), usize::from(self.len));
        let mut ram = vec![0; size];
        let mut copy = MAGIC.to_vec();
        let mut rest = self.hash.to_le_bytes().to_vec();
        rest.extend([0, 0]);
        rest.extend(data);
        copy.extend(checksum(&rest));
        copy.extend(rest);
        ram[..copy.len()].copy_from_slice(&copy);
        ram
    }
}

/// Two running byte sums: the first of the bytes, the second of the first after each byte.
pub fn checksum(bytes: &[u8]) -> [u8; 2] {
    let (mut s1, mut s2) = (0u8, 0u8);
    for &b in bytes {
        s1 = s1.wrapping_add(b);
        s2 = s2.wrapping_add(s1);
    }
    [s1, s2]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_newest_valid_copy() {
        let layout = Layout {
            hash: 0x1234,
            len: 3,
        };
        let mut ram = layout.write(&[1, 2, 3], 0x2000);
        assert_eq!(layout.read(&ram), Some(vec![1, 2, 3]));
        assert_eq!(
            Layout { hash: 1, len: 3 }.read(&ram),
            None,
            "another layout"
        );
        let second = layout.write(&[4, 5, 6], 0x2000);
        ram[0x1000..0x1000 + 11].copy_from_slice(&second[..11]);
        ram[0x1000 + 6] = 1;
        let sum = checksum(&ram[0x1004..0x100B]);
        ram[0x1002..0x1004].copy_from_slice(&sum);
        assert_eq!(
            layout.read(&ram),
            Some(vec![4, 5, 6]),
            "sequence 1 is newer"
        );
        ram[0x1000 + 9] ^= 1;
        assert_eq!(
            layout.read(&ram),
            Some(vec![1, 2, 3]),
            "a broken copy is skipped"
        );
        assert_eq!(layout.read(&[0; 0x2000]), None);
    }
}
