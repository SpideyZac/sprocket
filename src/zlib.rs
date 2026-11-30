//! Decompression for assets: raw deflate, and the zlib and gzip wrappers around it, with their
//! checksums. Malformed input is an error, never a panic.

/// Output larger than this is refused, so a tiny malicious file cannot exhaust memory.
const MAX_OUT: usize = 64 << 20;

struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
}

impl Bits<'_> {
    fn bit(&mut self) -> Result<u32, String> {
        let byte = self
            .data
            .get(self.pos / 8)
            .ok_or("compressed data ends early")?;
        let b = (byte >> (self.pos % 8)) & 1;
        self.pos += 1;
        Ok(u32::from(b))
    }

    fn bits(&mut self, n: u32) -> Result<u32, String> {
        let mut v = 0;
        for i in 0..n {
            v |= self.bit()? << i;
        }
        Ok(v)
    }
}

/// A canonical Huffman code: symbol counts per length, and symbols ordered by code.
struct Huffman {
    counts: [u16; 16],
    symbols: Vec<u16>,
}

impl Huffman {
    fn new(lengths: &[u8]) -> Result<Huffman, String> {
        let mut counts = [0u16; 16];
        for &l in lengths {
            counts[usize::from(l)] += 1;
        }
        counts[0] = 0;
        let mut left = 1i32;
        for &c in &counts[1..] {
            left = left * 2 - i32::from(c);
            if left < 0 {
                return Err("bad Huffman code lengths".into());
            }
        }
        let mut symbols: Vec<(u8, u16)> = lengths
            .iter()
            .enumerate()
            .filter(|&(_, &l)| l > 0)
            .map(|(s, &l)| (l, s as u16))
            .collect();
        symbols.sort();
        Ok(Huffman {
            counts,
            symbols: symbols.into_iter().map(|(_, s)| s).collect(),
        })
    }

    fn decode(&self, bits: &mut Bits) -> Result<u16, String> {
        let (mut code, mut first, mut index) = (0i32, 0i32, 0i32);
        for len in 1..16 {
            code |= bits.bit()? as i32;
            let count = i32::from(self.counts[len]);
            if code - count < first {
                return Ok(self.symbols[(index + code - first) as usize]);
            }
            index += count;
            first = (first + count) << 1;
            code <<= 1;
        }
        Err("bad Huffman code".into())
    }
}

const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LEN_EXTRA: [u32; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u32; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

/// Decompresses a raw deflate stream. Returns the data and how many input bytes it used.
pub fn inflate(data: &[u8]) -> Result<(Vec<u8>, usize), String> {
    let mut bits = Bits { data, pos: 0 };
    let mut out: Vec<u8> = Vec::new();
    loop {
        let last = bits.bit()? == 1;
        match bits.bits(2)? {
            0 => {
                bits.pos = bits.pos.div_ceil(8) * 8;
                let len = bits.bits(16)? as usize;
                let nlen = bits.bits(16)? as usize;
                if len != !nlen & 0xFFFF {
                    return Err("bad stored block length".into());
                }
                let start = bits.pos / 8;
                let block = data
                    .get(start..start + len)
                    .ok_or("compressed data ends early")?;
                out.extend_from_slice(block);
                bits.pos += len * 8;
            }
            3 => return Err("bad deflate block type".into()),
            kind => {
                let (lit, dist) = if kind == 1 {
                    let mut l = [8u8; 288];
                    l[144..256].fill(9);
                    l[256..280].fill(7);
                    (Huffman::new(&l)?, Huffman::new(&[5; 30])?)
                } else {
                    dynamic_codes(&mut bits)?
                };
                loop {
                    let s = usize::from(lit.decode(&mut bits)?);
                    if s < 256 {
                        out.push(s as u8);
                    } else if s == 256 {
                        break;
                    } else {
                        let s = s - 257;
                        if s >= 29 {
                            return Err("bad length code".into());
                        }
                        let len = usize::from(LEN_BASE[s]) + bits.bits(LEN_EXTRA[s])? as usize;
                        let d = usize::from(dist.decode(&mut bits)?);
                        if d >= 30 {
                            return Err("bad distance code".into());
                        }
                        let back = usize::from(DIST_BASE[d]) + bits.bits(DIST_EXTRA[d])? as usize;
                        if back > out.len() {
                            return Err("distance reaches before the start".into());
                        }
                        for _ in 0..len {
                            out.push(out[out.len() - back]);
                        }
                    }
                    if out.len() > MAX_OUT {
                        return Err("decompressed data is too large".into());
                    }
                }
            }
        }
        if out.len() > MAX_OUT {
            return Err("decompressed data is too large".into());
        }
        if last {
            return Ok((out, bits.pos.div_ceil(8)));
        }
    }
}

fn dynamic_codes(bits: &mut Bits) -> Result<(Huffman, Huffman), String> {
    const ORDER: [usize; 19] = [
        16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
    ];
    let hlit = bits.bits(5)? as usize + 257;
    let hdist = bits.bits(5)? as usize + 1;
    let hclen = bits.bits(4)? as usize + 4;
    let mut cl = [0u8; 19];
    for &i in &ORDER[..hclen] {
        cl[i] = bits.bits(3)? as u8;
    }
    let cl = Huffman::new(&cl)?;
    let mut lengths = Vec::new();
    while lengths.len() < hlit + hdist {
        let (value, n) = match cl.decode(bits)? {
            s @ 0..=15 => (s as u8, 1),
            16 => {
                let prev = *lengths.last().ok_or("bad code length repeat")?;
                (prev, 3 + bits.bits(2)?)
            }
            17 => (0, 3 + bits.bits(3)?),
            _ => (0, 11 + bits.bits(7)?),
        };
        lengths.extend((0..n).map(|_| value));
    }
    if lengths.len() != hlit + hdist {
        return Err("bad code length repeat".into());
    }
    Ok((
        Huffman::new(&lengths[..hlit])?,
        Huffman::new(&lengths[hlit..])?,
    ))
}

/// Decompresses a zlib stream, checking its header and checksum.
pub fn zlib(data: &[u8]) -> Result<Vec<u8>, String> {
    let [cmf, flg, ..] = *data else {
        return Err("zlib data ends early".into());
    };
    if cmf & 0x0F != 8 || (u16::from(cmf) << 8 | u16::from(flg)) % 31 != 0 || flg & 0x20 != 0 {
        return Err("bad zlib header".into());
    }
    let (out, used) = inflate(&data[2..])?;
    let sum = data
        .get(2 + used..2 + used + 4)
        .ok_or("zlib data ends early")?;
    if u32::from_be_bytes(sum.try_into().expect("four bytes")) != adler32(&out) {
        return Err("zlib checksum mismatch".into());
    }
    Ok(out)
}

/// Decompresses a gzip member, checking its CRC.
pub fn gzip(data: &[u8]) -> Result<Vec<u8>, String> {
    if data.len() < 18 || data[..3] != [0x1F, 0x8B, 8] {
        return Err("bad gzip header".into());
    }
    let flags = data[3];
    let mut at = 10;
    if flags & 4 != 0 {
        let n = usize::from(u16::from_le_bytes([data[at], data[at + 1]]));
        at += 2 + n;
    }
    for flag in [8, 16] {
        if flags & flag != 0 {
            while *data.get(at).ok_or("gzip data ends early")? != 0 {
                at += 1;
            }
            at += 1;
        }
    }
    if flags & 2 != 0 {
        at += 2;
    }
    let (out, used) = inflate(data.get(at..).ok_or("gzip data ends early")?)?;
    let tail = data
        .get(at + used..at + used + 8)
        .ok_or("gzip data ends early")?;
    if u32::from_le_bytes(tail[..4].try_into().expect("four bytes")) != crc32(&out) {
        return Err("gzip checksum mismatch".into());
    }
    Ok(out)
}

pub fn crc32(data: &[u8]) -> u32 {
    let mut c = !0u32;
    for &b in data {
        c ^= u32::from(b);
        for _ in 0..8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
        }
    }
    !c
}

pub fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &x in data {
        a = (a + u32::from(x)) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

/// A zlib stream of `data` in stored (uncompressed) blocks.
pub fn zlib_stored(data: &[u8]) -> Vec<u8> {
    let mut z = vec![0x78, 0x01];
    let blocks: Vec<&[u8]> = data.chunks(0xFFFF).collect();
    if blocks.is_empty() {
        z.extend([1, 0, 0, 0xFF, 0xFF]);
    }
    for (i, b) in blocks.iter().enumerate() {
        z.push(u8::from(i + 1 == blocks.len()));
        let len = b.len() as u16;
        z.extend(len.to_le_bytes());
        z.extend((!len).to_le_bytes());
        z.extend(*b);
    }
    z.extend(adler32(data).to_be_bytes());
    z
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_stored_blocks() {
        for len in [0, 1, 100, 0xFFFF, 0x1_0001] {
            let data: Vec<u8> = (0..len).map(|i| (i * 7 % 251) as u8).collect();
            assert_eq!(zlib(&zlib_stored(&data)).unwrap(), data, "{len}");
        }
    }

    /// `gzip -9 -n` of `printf 'hello hello hello hello'`: one fixed Huffman block.
    const HELLO_GZ: [u8; 28] = [
        0x1F, 0x8B, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x03, 0xCB, 0x48, 0xCD, 0xC9, 0xC9,
        0x57, 0xC8, 0x40, 0x27, 0x01, 0xE3, 0x51, 0x3D, 0x8D, 0x17, 0x00, 0x00, 0x00,
    ];

    /// Wraps a gzip member's deflate stream in zlib instead.
    fn rewrap(gz: &[u8], data: &[u8]) -> Vec<u8> {
        let mut z = vec![0x78, 0xDA];
        z.extend(&gz[10..gz.len() - 8]);
        z.extend(adler32(data).to_be_bytes());
        z
    }

    #[test]
    fn decodes_fixed_and_dynamic_huffman() {
        let hello = b"hello hello hello hello";
        let gz = &HELLO_GZ;
        assert_eq!(gzip(gz).unwrap(), hello);
        assert_eq!(zlib(&rewrap(gz, hello)).unwrap(), hello);
        // `gzip -9 -n` of this text: dynamic Huffman blocks.
        let fox: String = (1..=400)
            .map(|i| format!("fox {} jumps {}. ", i * i % 997, i * 31 % 89))
            .collect();
        let gz = include_bytes!("../tests/data/fox.gz");
        assert_eq!(gz[10] >> 1 & 3, 2, "a dynamic block");
        assert_eq!(gzip(gz).unwrap(), fox.as_bytes());
        assert_eq!(zlib(&rewrap(gz, fox.as_bytes())).unwrap(), fox.as_bytes());
    }

    #[test]
    fn rejects_corrupt_input_without_panicking() {
        let good = zlib_stored(b"some data to corrupt");
        for i in 0..good.len() {
            for bit in 0..8 {
                let mut bad = good.clone();
                bad[i] ^= 1 << bit;
                let _ = zlib(&bad);
            }
            let _ = zlib(&good[..i]);
        }
        assert!(zlib(&[0x78, 0x9C, 0xFF]).is_err());
        assert_eq!(
            zlib(&good[..good.len() - 1]),
            Err("zlib data ends early".into())
        );
    }
}
