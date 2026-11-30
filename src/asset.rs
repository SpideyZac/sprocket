//! Converts asset files into the data Game Boy hardware reads: PNG images into 2-bit tiles and
//! tile maps, and Tiled maps into tile maps.
//!
//! An image's shades come from brightness: each opaque color takes the nearest of the four
//! shades, from 0 (lightest) to 3 (darkest), and fully transparent pixels are color 0, which
//! objects show as transparent. Two colors with the same shade, a fifth color, or a partly
//! transparent pixel is an error, so no image loses information silently.

use crate::png::{self, Image};
use crate::{json, xml, zlib};

/// One 8x8 tile in the hardware's format: per row, the low bits of its 8 pixels, then the high
/// bits, leftmost pixel in bit 7.
pub type Tile = [u8; 16];

/// Every pixel's shade, row by row.
fn shades(img: &Image) -> Result<Vec<u8>, String> {
    let mut colors: Vec<([u8; 3], u8)> = Vec::new();
    let mut out = Vec::with_capacity(img.pixels.len());
    for (i, &[r, g, b, a]) in img.pixels.iter().enumerate() {
        match a {
            0 => {
                out.push(0);
                continue;
            }
            255 => {}
            _ => {
                let (x, y) = (i % img.width, i / img.width);
                return Err(format!(
                    "the pixel at ({x}, {y}) is partly transparent; use fully opaque or fully transparent pixels"
                ));
            }
        }
        let rgb = [r, g, b];
        let shade = match colors.iter().find(|(c, _)| *c == rgb) {
            Some(&(_, s)) => s,
            None => {
                let luma = (299 * u32::from(r) + 587 * u32::from(g) + 114 * u32::from(b)) / 1000;
                let s = (((255 - luma) * 3 + 127) / 255) as u8;
                if let Some((other, _)) = colors.iter().find(|&&(_, t)| t == s) {
                    return Err(format!(
                        "colors {} and {} both map to shade {s}; use one color per shade",
                        hex(*other),
                        hex(rgb)
                    ));
                }
                colors.push((rgb, s));
                s
            }
        };
        out.push(shade);
    }
    Ok(out)
}

fn hex([r, g, b]: [u8; 3]) -> String {
    format!("#{r:02X}{g:02X}{b:02X}")
}

fn decode(data: &[u8]) -> Result<(Image, Vec<u8>), String> {
    let img = png::decode(data)?;
    if img.width % 8 != 0 || img.height % 8 != 0 {
        return Err(format!(
            "the image is {}x{} pixels; tiles need both sides to be multiples of 8",
            img.width, img.height
        ));
    }
    let s = shades(&img)?;
    Ok((img, s))
}

/// The 8x8 tile whose top left pixel is at (`x`, `y`).
fn tile_at(img: &Image, shades: &[u8], x: usize, y: usize) -> Tile {
    let mut t = [0u8; 16];
    for row in 0..8 {
        for col in 0..8 {
            let s = shades[(y + row) * img.width + x + col];
            t[row * 2] |= (s & 1) << (7 - col);
            t[row * 2 + 1] |= (s >> 1) << (7 - col);
        }
    }
    t
}

/// Every tile of a PNG image, in reading order. With `height` 16, each 8x16 block gives its top
/// tile and then its bottom one, the order 8x16 objects use.
pub fn tiles(data: &[u8], height: usize) -> Result<Vec<Tile>, String> {
    let (img, s) = decode(data)?;
    if img.height % height != 0 {
        return Err(format!(
            "the image is {} pixels tall; 8x{height} tiles need a multiple of {height}",
            img.height
        ));
    }
    let mut out = Vec::new();
    for by in (0..img.height).step_by(height) {
        for x in (0..img.width).step_by(8) {
            for y in (by..by + height).step_by(8) {
                out.push(tile_at(&img, &s, x, y));
            }
        }
    }
    Ok(out)
}

/// A PNG image as a background: its distinct tiles in order of first appearance, and the map
/// of tile indexes, row by row.
pub fn tile_image(data: &[u8]) -> Result<(Vec<Tile>, Vec<Vec<u8>>), String> {
    let (img, s) = decode(data)?;
    let mut set: Vec<Tile> = Vec::new();
    let mut map = Vec::new();
    for y in (0..img.height).step_by(8) {
        let mut row = Vec::new();
        for x in (0..img.width).step_by(8) {
            let t = tile_at(&img, &s, x, y);
            let i = match set.iter().position(|u| *u == t) {
                Some(i) => i,
                None => {
                    set.push(t);
                    set.len() - 1
                }
            };
            row.push(i);
        }
        map.push(row);
    }
    if set.len() > 256 {
        return Err(format!(
            "the image has {} distinct tiles; a background map can index 256",
            set.len()
        ));
    }
    let map = map
        .into_iter()
        .map(|r| r.into_iter().map(|i| i as u8).collect())
        .collect();
    Ok((set, map))
}

/// A tile layer of a Tiled map (`.tmx`) as tile indexes, row by row. A tile's index is its
/// number within its tileset; empty cells are 0. `layer` names the layer when the map has more
/// than one.
pub fn tmx(data: &[u8], layer: Option<&str>) -> Result<Vec<Vec<u8>>, String> {
    let text = std::str::from_utf8(data).map_err(|_| "the map is not UTF-8 text")?;
    let map = xml::parse(text)?;
    if map.name != "map" {
        return Err("not a Tiled map: the root element is not `<map>`".into());
    }
    let orientation = map.attr("orientation").unwrap_or("orthogonal");
    if orientation != "orthogonal" {
        return Err(format!(
            "the map is {orientation}; only orthogonal maps work"
        ));
    }
    let tw = number(&map, "tilewidth")?;
    let th = number(&map, "tileheight")?;
    if (tw, th) != (8, 8) {
        return Err(format!(
            "the map's tiles are {tw}x{th} pixels; they must be 8x8"
        ));
    }
    let mut firstgids: Vec<u32> = map
        .children_named("tileset")
        .map(|t| number(t, "firstgid"))
        .collect::<Result<_, _>>()?;
    firstgids.sort_unstable();
    let mut layers = Vec::new();
    tile_layers(&map, &mut layers);
    let chosen = match layer {
        Some(name) => layers
            .iter()
            .find(|l| l.attr("name") == Some(name))
            .ok_or_else(|| format!("the map has no tile layer named `{name}`"))?,
        None => match layers.as_slice() {
            [one] => one,
            [] => return Err("the map has no tile layers".into()),
            many => {
                let names: Vec<String> = many
                    .iter()
                    .map(|l| format!("`{}`", l.attr("name").unwrap_or("")))
                    .collect();
                return Err(format!(
                    "the map has {} tile layers ({}); name the one to use, as in `tilemap(\"map.tmx\", \"{}\")`",
                    many.len(),
                    names.join(", "),
                    many[0].attr("name").unwrap_or("")
                ));
            }
        },
    };
    let data = chosen
        .children_named("data")
        .next()
        .ok_or("the layer has no `<data>`")?;
    // Infinite maps store chunks; the result covers them all.
    let chunks: Vec<&xml::Element> = data.children_named("chunk").collect();
    let parts: Vec<(i64, i64, usize, usize, Vec<u32>)> = if chunks.is_empty() {
        let w = number(chosen, "width")? as usize;
        let h = number(chosen, "height")? as usize;
        vec![(0, 0, w, h, gids(data, data)?)]
    } else {
        chunks
            .iter()
            .map(|c| {
                Ok((
                    signed(c, "x")?,
                    signed(c, "y")?,
                    number(c, "width")? as usize,
                    number(c, "height")? as usize,
                    gids(data, c)?,
                ))
            })
            .collect::<Result<_, String>>()?
    };
    let x0 = parts.iter().map(|p| p.0).min().expect("at least one part");
    let y0 = parts.iter().map(|p| p.1).min().expect("at least one part");
    let x1 = parts
        .iter()
        .map(|p| p.0 + p.2 as i64)
        .max()
        .expect("at least one part");
    let y1 = parts
        .iter()
        .map(|p| p.1 + p.3 as i64)
        .max()
        .expect("at least one part");
    let (w, h) = ((x1 - x0) as usize, (y1 - y0) as usize);
    if w == 0 || h == 0 || w.saturating_mul(h) > 1 << 20 {
        return Err(format!("the layer is {w}x{h} tiles"));
    }
    let mut out = vec![vec![0u8; w]; h];
    for (px, py, pw, ph, ids) in parts {
        if ids.len() != pw * ph {
            return Err(format!(
                "the layer data has {} tiles; a {pw}x{ph} area needs {}",
                ids.len(),
                pw * ph
            ));
        }
        for (i, gid) in ids.into_iter().enumerate() {
            let (x, y) = (px - x0 + (i % pw) as i64, py - y0 + (i / pw) as i64);
            let (mx, my) = (x + x0, y + y0);
            if gid >> 28 != 0 {
                return Err(format!(
                    "the tile at ({mx}, {my}) is flipped or rotated; background tiles cannot be"
                ));
            }
            if gid == 0 {
                continue;
            }
            let first = firstgids
                .iter()
                .rev()
                .find(|&&f| f <= gid)
                .ok_or_else(|| format!("the tile at ({mx}, {my}) is in no tileset"))?;
            let index = gid - first;
            out[y as usize][x as usize] = u8::try_from(index).map_err(|_| {
                format!(
                    "the tile at ({mx}, {my}) is tile {index} of its tileset; a map can index 256"
                )
            })?;
        }
    }
    Ok(out)
}

fn tile_layers<'a>(e: &'a xml::Element, out: &mut Vec<&'a xml::Element>) {
    for c in &e.children {
        match c.name.as_str() {
            "layer" => out.push(c),
            "group" => tile_layers(c, out),
            _ => {}
        }
    }
}

fn number(e: &xml::Element, attr: &str) -> Result<u32, String> {
    let v = e
        .attr(attr)
        .ok_or_else(|| format!("`<{}>` has no `{attr}`", e.name))?;
    v.trim()
        .parse()
        .map_err(|_| format!("`{attr}` of `<{}>` is not a number: `{v}`", e.name))
}

fn signed(e: &xml::Element, attr: &str) -> Result<i64, String> {
    let v = e
        .attr(attr)
        .ok_or_else(|| format!("`<{}>` has no `{attr}`", e.name))?;
    v.trim()
        .parse()
        .map_err(|_| format!("`{attr}` of `<{}>` is not a number: `{v}`", e.name))
}

/// The global tile ids of a layer's `<data>`, or of one of its chunks, in any of Tiled's
/// encodings.
fn gids(data: &xml::Element, part: &xml::Element) -> Result<Vec<u32>, String> {
    match (data.attr("encoding"), data.attr("compression")) {
        (None, _) => part
            .children_named("tile")
            .map(|t| match t.attr("gid") {
                Some(_) => number(t, "gid"),
                None => Ok(0),
            })
            .collect(),
        (Some("csv"), _) => part
            .text
            .split(',')
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| {
                s.parse()
                    .map_err(|_| format!("bad tile id `{s}` in the layer data"))
            })
            .collect(),
        (Some("base64"), compression) => {
            let raw = xml::base64(&part.text)?;
            let bytes = match compression {
                None | Some("") => raw,
                Some("zlib") => zlib::zlib(&raw)?,
                Some("gzip") => zlib::gzip(&raw)?,
                Some(other) => {
                    return Err(format!(
                        "the layer data is {other}-compressed; save it as CSV, or Base64 with zlib or gzip"
                    ));
                }
            };
            if bytes.len() % 4 != 0 {
                return Err("the layer data is not a whole number of tiles".into());
            }
            Ok(bytes
                .chunks(4)
                .map(|b| u32::from_le_bytes(b.try_into().expect("four bytes")))
                .collect())
        }
        (Some(other), _) => Err(format!("unknown layer encoding `{other}`")),
    }
}

/// A named animation from an Aseprite sprite sheet's JSON data: per step of one cycle, the frame
/// number and how many video frames it shows (at 59.73 per second, 1 to 255). Ping-pong
/// animations list the way back too.
pub fn animation(data: &[u8], tag: &str) -> Result<Vec<[u8; 2]>, String> {
    let text = std::str::from_utf8(data).map_err(|_| "the sheet data is not UTF-8 text")?;
    let root = json::parse(text)?;
    let frames: Vec<&json::Value> = match root.get("frames") {
        Some(json::Value::Array(items)) => items.iter().collect(),
        Some(json::Value::Object(fields)) => fields.iter().map(|(_, v)| v).collect(),
        _ => return Err("not Aseprite sprite sheet data: there is no `frames` list".into()),
    };
    let tags = match root.get("meta").and_then(|m| m.get("frameTags")) {
        Some(json::Value::Array(tags)) => tags.as_slice(),
        _ => &[],
    };
    let named = |t: &&json::Value| t.get("name").and_then(json::Value::as_str) == Some(tag);
    let Some(found) = tags.iter().find(named) else {
        let names: Vec<String> = tags
            .iter()
            .filter_map(|t| t.get("name").and_then(json::Value::as_str))
            .map(|n| format!("`{n}`"))
            .collect();
        return Err(if names.is_empty() {
            format!("the sheet has no tag `{tag}`; it has no tags")
        } else {
            format!("the sheet has no tag `{tag}`; it has {}", names.join(", "))
        });
    };
    let index = |key: &str| -> Result<usize, String> {
        let v = found.get(key).and_then(json::Value::as_f64);
        match v {
            Some(n) if n >= 0.0 && n.fract() == 0.0 && (n as usize) < frames.len() => {
                Ok(n as usize)
            }
            _ => Err(format!("tag `{tag}` has a bad `{key}`")),
        }
    };
    let (from, to) = (index("from")?, index("to")?);
    if from > to {
        return Err(format!("tag `{tag}` ends before it starts"));
    }
    let up: Vec<usize> = (from..=to).collect();
    let down: Vec<usize> = up.iter().rev().copied().collect();
    let inner = |v: &[usize]| v[1..v.len().saturating_sub(1).max(1)].to_vec();
    let steps: Vec<usize> = match found.get("direction").and_then(json::Value::as_str) {
        None | Some("forward") => up,
        Some("reverse") => down,
        Some("pingpong") if up.len() > 1 => [up.clone(), inner(&down)].concat(),
        Some("pingpong_reverse") if up.len() > 1 => [down.clone(), inner(&up)].concat(),
        Some("pingpong" | "pingpong_reverse") => up,
        Some(d) => return Err(format!("tag `{tag}` has an unknown direction `{d}`")),
    };
    steps
        .into_iter()
        .map(|f| {
            let ms = frames[f]
                .get("duration")
                .and_then(json::Value::as_f64)
                .ok_or_else(|| format!("frame {f} has no `duration`"))?;
            let frame = u8::try_from(f).map_err(|_| {
                format!("tag `{tag}` uses frame {f}; tables can name frames 0 to 255")
            })?;
            let shown = (ms * 59.7275 / 1000.0).round().clamp(1.0, 255.0) as u8;
            Ok([frame, shown])
        })
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A PNG from rows of characters: `.` white, `1` light, `2` dark, `3` black, ` ` transparent.
    pub fn art(rows: &[&str]) -> Vec<u8> {
        let pixels = rows
            .iter()
            .flat_map(|r| r.chars())
            .map(|c| match c {
                '.' => [0xFF, 0xFF, 0xFF, 0xFF],
                '1' => [0xAA, 0xAA, 0xAA, 0xFF],
                '2' => [0x55, 0x55, 0x55, 0xFF],
                '3' => [0, 0, 0, 0xFF],
                _ => [0, 0, 0, 0],
            })
            .collect();
        png::encode(&Image {
            width: rows[0].len(),
            height: rows.len(),
            pixels,
        })
    }

    /// An image of `w`x`h` tiles, each a solid shade given by `shade(tx, ty)`.
    pub fn blocks(w: usize, h: usize, shade: impl Fn(usize, usize) -> char) -> Vec<u8> {
        let rows: Vec<String> = (0..h * 8)
            .map(|y| (0..w * 8).map(|x| shade(x / 8, y / 8)).collect())
            .collect();
        let rows: Vec<&str> = rows.iter().map(|s| s.as_str()).collect();
        art(&rows)
    }

    /// The tile filled with one shade.
    pub fn solid(s: u8) -> Tile {
        let lo = if s & 1 != 0 { 0xFF } else { 0 };
        let hi = if s & 2 != 0 { 0xFF } else { 0 };
        let mut t = [0; 16];
        for r in 0..8 {
            t[r * 2] = lo;
            t[r * 2 + 1] = hi;
        }
        t
    }

    #[test]
    fn encodes_2bpp_rows() {
        let img = art(&[
            ".123 321", "........", "........", "........", "........", "........", "........",
            "3333333.",
        ]);
        let t = tiles(&img, 8).unwrap();
        assert_eq!(t.len(), 1);
        // Shades 0 1 2 3 0 3 2 1: low bits 0 1 0 1 0 1 0 1, high bits 0 0 1 1 0 1 1 0.
        assert_eq!(t[0][..2], [0b0101_0101, 0b0011_0110]);
        assert_eq!(t[0][14..], [0b1111_1110, 0b1111_1110]);
    }

    #[test]
    fn tile_orders() {
        // 2x2 tiles: shades 0 1 / 2 3.
        let img = blocks(2, 2, |x, y| ['.', '1', '2', '3'][y * 2 + x]);
        let by8: Vec<Tile> = (0..4).map(solid).collect();
        assert_eq!(tiles(&img, 8).unwrap(), by8);
        assert_eq!(
            tiles(&img, 16).unwrap(),
            [solid(0), solid(2), solid(1), solid(3)]
        );
        assert_eq!(
            tiles(&blocks(1, 3, |_, _| '.'), 16),
            Err("the image is 24 pixels tall; 8x16 tiles need a multiple of 16".into())
        );
    }

    #[test]
    fn backgrounds_share_repeated_tiles() {
        let img = blocks(3, 2, |x, y| if (x + y) % 2 == 0 { '3' } else { '.' });
        let (set, map) = tile_image(&img).unwrap();
        assert_eq!(set, [solid(3), solid(0)]);
        assert_eq!(map, [vec![0, 1, 0], vec![1, 0, 1]]);
        let many = {
            let rows: Vec<String> = (0..8 * 17)
                .map(|y| {
                    (0..8 * 16)
                        .map(|x| {
                            let t = (y / 8) * 16 + x / 8;
                            // Tile t has a distinct dot pattern in its first rows.
                            let bit = (y % 8) * 8 + x % 8;
                            if bit < 12 && t >> bit & 1 != 0 {
                                '3'
                            } else {
                                '.'
                            }
                        })
                        .collect()
                })
                .collect();
            let rows: Vec<&str> = rows.iter().map(|s| s.as_str()).collect();
            art(&rows)
        };
        assert_eq!(
            tile_image(&many),
            Err("the image has 272 distinct tiles; a background map can index 256".into())
        );
    }

    fn map(layers: &str) -> String {
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>
<map version=\"1.10\" orientation=\"orthogonal\" width=\"3\" height=\"2\" tilewidth=\"8\" tileheight=\"8\" infinite=\"0\">
 <tileset firstgid=\"1\" source=\"a.tsx\"/>
 <tileset firstgid=\"10\" source=\"b.tsx\"/>
{layers}
</map>"
        )
    }

    #[test]
    fn tiled_maps_in_every_encoding() {
        let want = vec![vec![0, 1, 8], vec![0, 2, 0]];
        let csv = map(
            "<layer id=\"1\" name=\"g\" width=\"3\" height=\"2\"><data encoding=\"csv\">
1,2,9,
10,12,0
</data></layer>",
        );
        assert_eq!(tmx(csv.as_bytes(), None).unwrap(), want);
        let ids: Vec<u8> = [1u32, 2, 9, 10, 12, 0]
            .iter()
            .flat_map(|g| g.to_le_bytes())
            .collect();
        let b64 = |bytes: &[u8]| {
            const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let mut s = String::new();
            for c in bytes.chunks(3) {
                let n = c
                    .iter()
                    .enumerate()
                    .fold(0u32, |n, (i, &b)| n | u32::from(b) << (16 - 8 * i));
                for i in 0..4 {
                    s.push(if i <= c.len() {
                        A[(n >> (18 - 6 * i) & 63) as usize] as char
                    } else {
                        '='
                    });
                }
            }
            s
        };
        for (compression, data) in [("", ids.clone()), ("zlib", zlib::zlib_stored(&ids))] {
            let attr = if compression.is_empty() {
                String::new()
            } else {
                format!(" compression=\"{compression}\"")
            };
            let doc = map(&format!(
                "<layer name=\"g\" width=\"3\" height=\"2\"><data encoding=\"base64\"{attr}>
   {}
  </data></layer>",
                b64(&data)
            ));
            assert_eq!(tmx(doc.as_bytes(), None).unwrap(), want, "{compression}");
        }
        let xml = map(
            "<layer name=\"g\" width=\"3\" height=\"2\"><data><tile gid=\"1\"/><tile gid=\"2\"/><tile gid=\"9\"/><tile gid=\"10\"/><tile gid=\"12\"/><tile/></data></layer>",
        );
        assert_eq!(tmx(xml.as_bytes(), None).unwrap(), want);
        // An infinite map's chunks, placed from the leftmost and topmost.
        let inf = map(
            "<group name=\"x\"><layer name=\"g\" width=\"3\" height=\"2\"><data encoding=\"csv\"><chunk x=\"-2\" y=\"0\" width=\"2\" height=\"1\">1,2</chunk><chunk x=\"0\" y=\"1\" width=\"1\" height=\"1\">3</chunk></data></layer></group>",
        );
        assert_eq!(
            tmx(inf.as_bytes(), None).unwrap(),
            [vec![0, 1, 0], vec![0, 0, 2]]
        );
    }

    #[test]
    fn tiled_map_errors() {
        let layer = |name: &str, data: &str| {
            format!(
                "<layer name=\"{name}\" width=\"3\" height=\"2\"><data encoding=\"csv\">{data}</data></layer>"
            )
        };
        let two = map(&format!(
            "{}{}",
            layer("a", "1,1,1,1,1,1"),
            layer("b", "2,2,2,2,2,2")
        ));
        assert_eq!(
            tmx(two.as_bytes(), Some("b")).unwrap(),
            [vec![1; 3], vec![1; 3]]
        );
        assert_eq!(
            tmx(two.as_bytes(), None),
            Err("the map has 2 tile layers (`a`, `b`); name the one to use, as in `tilemap(\"map.tmx\", \"a\")`".into())
        );
        assert_eq!(
            tmx(two.as_bytes(), Some("c")),
            Err("the map has no tile layer named `c`".into())
        );
        let flipped = map(&layer("a", "1,2147483649,1,1,1,1"));
        assert_eq!(
            tmx(flipped.as_bytes(), None),
            Err("the tile at (1, 0) is flipped or rotated; background tiles cannot be".into())
        );
        let big = map(&layer("a", "1,300,1,1,1,1"));
        assert_eq!(
            tmx(big.as_bytes(), None),
            Err("the tile at (1, 0) is tile 290 of its tileset; a map can index 256".into())
        );
        let short = map(&layer("a", "1,2"));
        assert_eq!(
            tmx(short.as_bytes(), None),
            Err("the layer data has 2 tiles; a 3x2 area needs 6".into())
        );
        let zstd = map(
            "<layer name=\"a\" width=\"3\" height=\"2\"><data encoding=\"base64\" compression=\"zstd\">AAAA</data></layer>",
        );
        assert_eq!(
            tmx(zstd.as_bytes(), None),
            Err(
                "the layer data is zstd-compressed; save it as CSV, or Base64 with zlib or gzip"
                    .into()
            )
        );
        let wide = map(&layer("a", "1,1,1,1,1,1")).replace("tilewidth=\"8\"", "tilewidth=\"16\"");
        assert_eq!(
            tmx(wide.as_bytes(), None),
            Err("the map's tiles are 16x8 pixels; they must be 8x8".into())
        );
        let iso = map(&layer("a", "1,1,1,1,1,1")).replace("orthogonal", "isometric");
        assert_eq!(
            tmx(iso.as_bytes(), None),
            Err("the map is isometric; only orthogonal maps work".into())
        );
        assert_eq!(
            tmx(b"<tileset/>", None),
            Err("not a Tiled map: the root element is not `<map>`".into())
        );
    }

    #[test]
    fn aseprite_animations() {
        let sheet = |frames: &str| {
            format!(
                r#"{{"frames": {frames}, "meta": {{"frameTags": [
                    {{"name": "walk", "from": 1, "to": 3, "direction": "forward"}},
                    {{"name": "back", "from": 1, "to": 3, "direction": "reverse"}},
                    {{"name": "bob", "from": 0, "to": 3, "direction": "pingpong"}},
                    {{"name": "bob2", "from": 0, "to": 2, "direction": "pingpong_reverse"}},
                    {{"name": "one", "from": 2, "to": 2, "direction": "pingpong"}},
                    {{"name": "odd", "from": 0, "to": 1, "direction": "sideways"}}
                ]}}}}"#
            )
        };
        let array =
            sheet(r#"[{"duration": 100}, {"duration": 50}, {"duration": 1000}, {"duration": 4}]"#);
        let hash = sheet(
            r#"{"a 0": {"duration": 100}, "a 1": {"duration": 50}, "a 2": {"duration": 1000}, "a 3": {"duration": 4}}"#,
        );
        for s in [&array, &hash] {
            let anim = |tag: &str| animation(s.as_bytes(), tag);
            assert_eq!(anim("walk").unwrap(), [[1, 3], [2, 60], [3, 1]]);
            assert_eq!(anim("back").unwrap(), [[3, 1], [2, 60], [1, 3]]);
            let frames = |v: Vec<[u8; 2]>| v.iter().map(|s| s[0]).collect::<Vec<u8>>();
            assert_eq!(frames(anim("bob").unwrap()), [0, 1, 2, 3, 2, 1]);
            assert_eq!(frames(anim("bob2").unwrap()), [2, 1, 0, 1]);
            assert_eq!(frames(anim("one").unwrap()), [2]);
            assert_eq!(
                anim("odd"),
                Err("tag `odd` has an unknown direction `sideways`".into())
            );
            assert_eq!(
                anim("run"),
                Err("the sheet has no tag `run`; it has `walk`, `back`, `bob`, `bob2`, `one`, `odd`".into())
            );
        }
        assert_eq!(
            animation(br#"{"frames": [{"duration": 1}]}"#, "x"),
            Err("the sheet has no tag `x`; it has no tags".into())
        );
        assert_eq!(
            animation(
                br#"{"frames": [], "meta": {"frameTags": [{"name": "x", "from": 0, "to": 0}]}}"#,
                "x"
            ),
            Err("tag `x` has a bad `from`".into())
        );
        assert!(animation(b"[]", "x").is_err());
    }

    #[test]
    fn shade_errors() {
        let rgba = |px: Vec<[u8; 4]>| {
            png::encode(&Image {
                width: 8,
                height: 8,
                pixels: (0..64).map(|i| px[i % px.len()]).collect(),
            })
        };
        assert_eq!(
            tiles(&rgba(vec![[255, 255, 255, 255], [250, 250, 250, 255]]), 8),
            Err("colors #FFFFFF and #FAFAFA both map to shade 0; use one color per shade".into())
        );
        assert_eq!(
            tiles(&rgba(vec![[0, 0, 0, 255], [0, 0, 0, 128]]), 8),
            Err("the pixel at (1, 0) is partly transparent; use fully opaque or fully transparent pixels".into())
        );
        // A Game Boy green palette maps by brightness.
        let greens = [
            [0xE0, 0xF8, 0xD0, 255],
            [0x88, 0xC0, 0x70, 255],
            [0x34, 0x68, 0x56, 255],
            [0x08, 0x18, 0x20, 255],
        ];
        let t = tiles(&rgba(greens.to_vec()), 8).unwrap();
        assert_eq!(t[0][..2], [0b0101_0101, 0b0011_0011]);
        assert_eq!(
            tiles(&art(&["....", "...."]), 8),
            Err("the image is 4x2 pixels; tiles need both sides to be multiples of 8".into())
        );
    }
}
