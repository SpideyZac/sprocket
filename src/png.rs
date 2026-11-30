//! PNG decoding for image assets, and a plain encoder for screenshots and tests. Every color
//! type, bit depth, palette, transparency chunk, and Adam7 interlacing decodes to 8-bit RGBA.

use crate::zlib;

/// Larger images are refused; Game Boy assets are far smaller.
const MAX_PIXELS: usize = 1 << 24;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    pub width: usize,
    pub height: usize,
    /// RGBA, row by row.
    pub pixels: Vec<[u8; 4]>,
}

impl Image {
    pub fn at(&self, x: usize, y: usize) -> [u8; 4] {
        self.pixels[y * self.width + x]
    }
}

const SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

struct Header {
    width: usize,
    height: usize,
    depth: u8,
    color: u8,
    interlaced: bool,
}

impl Header {
    fn channels(&self) -> usize {
        match self.color {
            0 | 3 => 1,
            4 => 2,
            2 => 3,
            _ => 4,
        }
    }

    fn bits_per_pixel(&self) -> usize {
        self.channels() * usize::from(self.depth)
    }

    fn row_bytes(&self, width: usize) -> usize {
        (width * self.bits_per_pixel()).div_ceil(8)
    }
}

pub fn decode(data: &[u8]) -> Result<Image, String> {
    if data.len() < 8 || &data[..8] != SIGNATURE {
        return Err("not a PNG file".into());
    }
    let mut at = 8;
    let mut header = None;
    let mut palette: Vec<[u8; 4]> = Vec::new();
    let mut trns: Option<Vec<u8>> = None;
    let mut idat = Vec::new();
    let mut ended = false;
    while !ended {
        let len = data
            .get(at..at + 4)
            .map(|b| u32::from_be_bytes(b.try_into().expect("four bytes")) as usize)
            .ok_or("the PNG file ends early")?;
        let body = data
            .get(at + 4..at + 8 + len)
            .ok_or("the PNG file ends early")?;
        let crc = data
            .get(at + 8 + len..at + 12 + len)
            .ok_or("the PNG file ends early")?;
        if zlib::crc32(body) != u32::from_be_bytes(crc.try_into().expect("four bytes")) {
            return Err("a PNG chunk is corrupt (bad CRC)".into());
        }
        let (kind, chunk) = (&body[..4], &body[4..]);
        at += 12 + len;
        if header.is_none() && kind != b"IHDR" {
            return Err("the PNG file does not start with a header".into());
        }
        match kind {
            b"IHDR" => header = Some(parse_header(chunk)?),
            b"PLTE" => {
                if chunk.len() % 3 != 0 || chunk.is_empty() || chunk.len() > 768 {
                    return Err("bad PNG palette".into());
                }
                palette = chunk.chunks(3).map(|c| [c[0], c[1], c[2], 255]).collect();
            }
            b"tRNS" => trns = Some(chunk.to_vec()),
            b"IDAT" => idat.extend_from_slice(chunk),
            b"IEND" => ended = true,
            // Unknown critical chunks (uppercase first letter) change how to decode.
            k if k[0].is_ascii_uppercase() => {
                let name = String::from_utf8_lossy(k);
                return Err(format!("unsupported PNG chunk `{name}`"));
            }
            _ => {}
        }
    }
    let h = header.expect("checked at the first chunk");
    if h.color == 3 {
        if palette.is_empty() {
            return Err("the PNG file has no palette".into());
        }
        if let Some(t) = &trns {
            if t.len() > palette.len() {
                return Err("bad PNG transparency".into());
            }
            for (p, &a) in palette.iter_mut().zip(t) {
                p[3] = a;
            }
        }
    }
    let raw = zlib::zlib(&idat).map_err(|e| format!("bad PNG image data: {e}"))?;
    let mut pixels = vec![[0u8; 4]; h.width * h.height];
    let passes: &[(usize, usize, usize, usize)] = if h.interlaced {
        &[
            (0, 0, 8, 8),
            (4, 0, 8, 8),
            (0, 4, 4, 8),
            (2, 0, 4, 4),
            (0, 2, 2, 4),
            (1, 0, 2, 2),
            (0, 1, 1, 2),
        ]
    } else {
        &[(0, 0, 1, 1)]
    };
    let mut at = 0;
    for &(x0, y0, dx, dy) in passes {
        let w = (h.width + dx - 1 - x0) / dx;
        let rows = (h.height + dy - 1 - y0) / dy;
        if w == 0 || rows == 0 {
            continue;
        }
        let stride = h.row_bytes(w);
        let size = rows * (stride + 1);
        let pass = raw
            .get(at..at + size)
            .ok_or("the PNG image data is short")?;
        at += size;
        let lines = unfilter(pass, stride, h.bits_per_pixel().div_ceil(8), rows)?;
        for (r, line) in lines.chunks(stride).enumerate() {
            for c in 0..w {
                let px = pixel(&h, line, c, &palette, trns.as_deref())?;
                pixels[(y0 + r * dy) * h.width + x0 + c * dx] = px;
            }
        }
    }
    if at != raw.len() {
        return Err("the PNG image data has extra bytes".into());
    }
    Ok(Image {
        width: h.width,
        height: h.height,
        pixels,
    })
}

fn parse_header(c: &[u8]) -> Result<Header, String> {
    if c.len() != 13 {
        return Err("bad PNG header".into());
    }
    let dim = |b: &[u8]| u32::from_be_bytes(b.try_into().expect("four bytes")) as usize;
    let h = Header {
        width: dim(&c[0..4]),
        height: dim(&c[4..8]),
        depth: c[8],
        color: c[9],
        interlaced: c[12] == 1,
    };
    let depth_ok = match h.color {
        0 => matches!(h.depth, 1 | 2 | 4 | 8 | 16),
        3 => matches!(h.depth, 1 | 2 | 4 | 8),
        2 | 4 | 6 => matches!(h.depth, 8 | 16),
        _ => false,
    };
    if !depth_ok || c[10] != 0 || c[11] != 0 || c[12] > 1 {
        return Err("bad PNG header".into());
    }
    if h.width == 0 || h.height == 0 || h.width.saturating_mul(h.height) > MAX_PIXELS {
        return Err(format!(
            "a {}x{} image is too large to load",
            h.width, h.height
        ));
    }
    Ok(h)
}

/// Undoes the per-row filters of `rows` rows of `stride` bytes, each with a filter byte first.
fn unfilter(data: &[u8], stride: usize, bpp: usize, rows: usize) -> Result<Vec<u8>, String> {
    let mut out = vec![0u8; rows * stride];
    for r in 0..rows {
        let line = &data[r * (stride + 1)..(r + 1) * (stride + 1)];
        let (done, rest) = out.split_at_mut(r * stride);
        let prev = if r > 0 {
            &done[(r - 1) * stride..]
        } else {
            &[][..]
        };
        let cur = &mut rest[..stride];
        cur.copy_from_slice(&line[1..]);
        for i in 0..stride {
            let a = if i >= bpp { cur[i - bpp] } else { 0 };
            let b = prev.get(i).copied().unwrap_or(0);
            let c = if i >= bpp {
                prev.get(i - bpp).copied().unwrap_or(0)
            } else {
                0
            };
            let pred = match line[0] {
                0 => 0,
                1 => a,
                2 => b,
                3 => ((u16::from(a) + u16::from(b)) / 2) as u8,
                4 => {
                    let p = i16::from(a) + i16::from(b) - i16::from(c);
                    let (pa, pb, pc) = (
                        (p - i16::from(a)).abs(),
                        (p - i16::from(b)).abs(),
                        (p - i16::from(c)).abs(),
                    );
                    if pa <= pb && pa <= pc {
                        a
                    } else if pb <= pc {
                        b
                    } else {
                        c
                    }
                }
                f => return Err(format!("bad PNG row filter {f}")),
            };
            cur[i] = cur[i].wrapping_add(pred);
        }
    }
    Ok(out)
}

/// Pixel `x` of an unfiltered row, as RGBA.
fn pixel(
    h: &Header,
    line: &[u8],
    x: usize,
    palette: &[[u8; 4]],
    trns: Option<&[u8]>,
) -> Result<[u8; 4], String> {
    let d = usize::from(h.depth);
    // Sample `i` of this pixel at full depth.
    let sample = |i: usize| -> u16 {
        let bit = (x * h.channels() + i) * d;
        match d {
            16 => u16::from_be_bytes([line[bit / 8], line[bit / 8 + 1]]),
            8 => u16::from(line[bit / 8]),
            _ => u16::from(line[bit / 8] >> (8 - d - bit % 8)) & ((1 << d) - 1),
        }
    };
    let to8 = |v: u16| -> u8 {
        match d {
            16 => (v >> 8) as u8,
            _ => (u32::from(v) * 255 / ((1 << d) - 1)) as u8,
        }
    };
    let key = |i: usize| -> Option<u16> {
        let t = trns?;
        Some(u16::from_be_bytes([*t.get(2 * i)?, *t.get(2 * i + 1)?]))
    };
    Ok(match h.color {
        0 => {
            let v = sample(0);
            let a = if key(0) == Some(v) { 0 } else { 255 };
            let g = to8(v);
            [g, g, g, a]
        }
        2 => {
            let (r, g, b) = (sample(0), sample(1), sample(2));
            let opaque = (0..3).map(key).collect::<Option<Vec<u16>>>() != Some(vec![r, g, b]);
            [to8(r), to8(g), to8(b), if opaque { 255 } else { 0 }]
        }
        3 => *palette
            .get(usize::from(sample(0)))
            .ok_or("a PNG pixel is outside its palette")?,
        4 => {
            let g = to8(sample(0));
            [g, g, g, to8(sample(1))]
        }
        _ => [
            to8(sample(0)),
            to8(sample(1)),
            to8(sample(2)),
            to8(sample(3)),
        ],
    })
}

fn chunk(out: &mut Vec<u8>, kind: &[u8], data: &[u8]) {
    out.extend((data.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend(kind);
    out.extend(data);
    let crc = zlib::crc32(&out[start..]);
    out.extend(crc.to_be_bytes());
}

/// Encodes an RGBA image, uncompressed.
pub fn encode(image: &Image) -> Vec<u8> {
    let mut raw = Vec::new();
    for row in image.pixels.chunks(image.width) {
        raw.push(0);
        raw.extend(row.iter().flatten());
    }
    let mut out = SIGNATURE.to_vec();
    let mut ihdr = Vec::new();
    ihdr.extend((image.width as u32).to_be_bytes());
    ihdr.extend((image.height as u32).to_be_bytes());
    ihdr.extend([8, 6, 0, 0, 0]);
    chunk(&mut out, b"IHDR", &ihdr);
    chunk(&mut out, b"IDAT", &zlib::zlib_stored(&raw));
    chunk(&mut out, b"IEND", &[]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(w: usize, h: usize) -> Image {
        Image {
            width: w,
            height: h,
            pixels: (0..w * h)
                .map(|i| {
                    [
                        (i * 37) as u8,
                        (i * 11) as u8,
                        (i * 3) as u8,
                        (i * 101) as u8,
                    ]
                })
                .collect(),
        }
    }

    #[test]
    fn round_trips_rgba() {
        for (w, h) in [(1, 1), (8, 3), (13, 7)] {
            let img = image(w, h);
            assert_eq!(decode(&encode(&img)).unwrap(), img);
        }
    }

    /// Builds a PNG by hand from a header and the filtered, uncompressed scanlines.
    fn png(ihdr: [u8; 13], extra: &[(&[u8], &[u8])], raw: &[u8]) -> Vec<u8> {
        let mut out = SIGNATURE.to_vec();
        chunk(&mut out, b"IHDR", &ihdr);
        for (kind, data) in extra {
            chunk(&mut out, kind, data);
        }
        chunk(&mut out, b"IDAT", &zlib::zlib_stored(raw));
        chunk(&mut out, b"IEND", &[]);
        out
    }

    fn ihdr(w: u32, h: u32, depth: u8, color: u8, interlace: u8) -> [u8; 13] {
        let mut b = [0u8; 13];
        b[..4].copy_from_slice(&w.to_be_bytes());
        b[4..8].copy_from_slice(&h.to_be_bytes());
        b[8] = depth;
        b[9] = color;
        b[12] = interlace;
        b
    }

    #[test]
    fn low_depth_gray_palette_and_transparency() {
        // 2-bit gray, 4 pixels: 0, 1, 2, 3; value 2 is transparent.
        let img = decode(&png(
            ihdr(4, 1, 2, 0, 0),
            &[(b"tRNS", &[0, 2])],
            &[0, 0b00_01_10_11],
        ))
        .unwrap();
        let px: Vec<[u8; 4]> = img.pixels;
        assert_eq!(
            px,
            [
                [0, 0, 0, 255],
                [85, 85, 85, 255],
                [170, 170, 170, 0],
                [255, 255, 255, 255]
            ]
        );
        // 1-bit palette with index 0 half transparent. Filters work on whole bytes, so Sub leaves
        // a one-byte row alone and Up adds the row above.
        let img = decode(&png(
            ihdr(3, 2, 1, 3, 0),
            &[(b"PLTE", &[255, 0, 0, 0, 0, 255]), (b"tRNS", &[128])],
            &[1, 0b1010_0000, 2, 0b0100_0000],
        ))
        .unwrap();
        let (blue, red) = ([0, 0, 255, 255], [255, 0, 0, 128]);
        assert_eq!(img.pixels, [blue, red, blue, blue, blue, blue]);
        // 16-bit RGB with a transparent color key.
        let img = decode(&png(
            ihdr(2, 1, 16, 2, 0),
            &[(b"tRNS", &[0x12, 0x34, 0, 0, 0xFF, 0xFF])],
            &[0, 0x12, 0x34, 0, 0, 0xFF, 0xFF, 0x80, 0, 0x40, 0, 0x20, 0],
        ))
        .unwrap();
        assert_eq!(img.pixels, [[0x12, 0, 0xFF, 0], [0x80, 0x40, 0x20, 255]]);
    }

    #[test]
    fn adam7_matches_the_plain_image() {
        // 3x3 8-bit gray, pixel value = index. Pass 1 holds (0,0); pass 4 (2,0); pass 5 (0,2),
        // (2,2); pass 6 (1,0), (1,2); pass 7 row 1.
        let raw = [
            0, 0, // pass 1: row 0, x 0
            0, 2, // pass 4: row 0, x 2
            0, 6, 8, // pass 5: row 2, x 0 and 2
            0, 1, 0, 7, // pass 6: rows 0 and 2, x 1
            0, 3, 4, 5, // pass 7: row 1
        ];
        let img = decode(&png(ihdr(3, 3, 8, 0, 1), &[], &raw)).unwrap();
        let gray: Vec<u8> = img.pixels.iter().map(|p| p[0]).collect();
        assert_eq!(gray, [0, 1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn errors() {
        let good = encode(&image(2, 2));
        assert_eq!(decode(b"GIF89a"), Err("not a PNG file".into()));
        let mut bad = good.clone();
        bad[20] ^= 1;
        assert_eq!(decode(&bad), Err("a PNG chunk is corrupt (bad CRC)".into()));
        assert_eq!(decode(&good[..40]), Err("the PNG file ends early".into()));
        assert_eq!(
            decode(&png(ihdr(1, 1, 3, 0, 0), &[], &[0, 0])),
            Err("bad PNG header".into())
        );
        assert_eq!(
            decode(&png(ihdr(1, 1, 8, 3, 0), &[], &[0, 0])),
            Err("the PNG file has no palette".into())
        );
        assert_eq!(
            decode(&png(ihdr(2, 1, 8, 0, 0), &[], &[5, 0, 0])),
            Err("bad PNG row filter 5".into())
        );
        assert_eq!(
            decode(&png(ihdr(2, 1, 8, 0, 0), &[], &[0, 0])),
            Err("the PNG image data is short".into())
        );
        // Truncating or flipping any byte never panics.
        for i in 0..good.len() {
            let _ = decode(&good[..i]);
            let mut b = good.clone();
            b[i] ^= 0x40;
            let _ = decode(&b);
        }
    }
}
