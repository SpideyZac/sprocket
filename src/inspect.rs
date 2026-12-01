//! Inspectors: pictures of the machine's state for the second window of `sprk run`, `profile`,
//! and `debug`. Tile data, the two background maps (with the visible part outlined), sprites,
//! and registers with palettes.

use crate::emu::Gameboy;

/// Shades 0 (lightest) to 3 as RGB, as the main window shows them.
pub const PALETTE: [u32; 4] = [0xE0F8D0, 0x88C070, 0x346856, 0x081820];
const BACK: u32 = 0xF8F8F0;
const INK: u32 = 0x202020;
const GRID: u32 = 0xC8C8C0;
const MARK: u32 = 0xD03030;

/// Inspector pictures are this many pixels square.
pub const SIZE: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Tiles,
    Map0,
    Map1,
    Sprites,
    Registers,
}

impl View {
    pub const ALL: [View; 5] = [
        View::Tiles,
        View::Map0,
        View::Map1,
        View::Sprites,
        View::Registers,
    ];

    pub fn name(self) -> &'static str {
        match self {
            View::Tiles => "tiles",
            View::Map0 => "map 9800",
            View::Map1 => "map 9C00",
            View::Sprites => "sprites",
            View::Registers => "registers",
        }
    }
}

pub struct Image {
    pub pixels: Vec<u32>,
}

impl Image {
    fn new() -> Image {
        Image {
            pixels: vec![BACK; SIZE * SIZE],
        }
    }

    fn set(&mut self, x: usize, y: usize, c: u32) {
        if x < SIZE && y < SIZE {
            self.pixels[y * SIZE + x] = c;
        }
    }

    pub fn get(&self, x: usize, y: usize) -> u32 {
        self.pixels[y * SIZE + x]
    }

    fn rect(&mut self, x: usize, y: usize, w: usize, h: usize, c: u32) {
        for i in 0..w {
            self.set(x + i, y, c);
            self.set(x + i, y + h - 1, c);
        }
        for j in 0..h {
            self.set(x, y + j, c);
            self.set(x + w - 1, y + j, c);
        }
    }

    fn fill(&mut self, x: usize, y: usize, w: usize, h: usize, c: u32) {
        for j in 0..h {
            for i in 0..w {
                self.set(x + i, y + j, c);
            }
        }
    }

    /// Writes `text` in the 3x5 font, 4 pixels to a character, from `(x, y)`.
    fn text(&mut self, x: usize, y: usize, text: &str) {
        for (i, ch) in text.chars().enumerate() {
            let rows = glyph(ch.to_ascii_uppercase());
            for (r, bits) in rows.iter().enumerate() {
                for c in 0..3 {
                    if bits & (4 >> c) != 0 {
                        self.set(x + 4 * i + c, y + r, INK);
                    }
                }
            }
        }
    }
}

/// A character of the 3x5 font: five rows of three bits, left bit first.
fn glyph(c: char) -> [u8; 5] {
    match c {
        '0' => [7, 5, 5, 5, 7],
        '1' => [2, 6, 2, 2, 7],
        '2' => [7, 1, 7, 4, 7],
        '3' => [7, 1, 7, 1, 7],
        '4' => [5, 5, 7, 1, 1],
        '5' => [7, 4, 7, 1, 7],
        '6' => [7, 4, 7, 5, 7],
        '7' => [7, 1, 1, 1, 1],
        '8' => [7, 5, 7, 5, 7],
        '9' => [7, 5, 7, 1, 7],
        'A' => [2, 5, 7, 5, 5],
        'B' => [6, 5, 6, 5, 6],
        'C' => [3, 4, 4, 4, 3],
        'D' => [6, 5, 5, 5, 6],
        'E' => [7, 4, 6, 4, 7],
        'F' => [7, 4, 6, 4, 4],
        'G' => [3, 4, 5, 5, 3],
        'H' => [5, 5, 7, 5, 5],
        'I' => [7, 2, 2, 2, 7],
        'J' => [1, 1, 1, 5, 2],
        'K' => [5, 5, 6, 5, 5],
        'L' => [4, 4, 4, 4, 7],
        'M' => [5, 7, 7, 5, 5],
        'N' => [6, 5, 5, 5, 5],
        'O' => [2, 5, 5, 5, 2],
        'P' => [6, 5, 6, 4, 4],
        'Q' => [2, 5, 5, 6, 3],
        'R' => [6, 5, 6, 5, 5],
        'S' => [3, 4, 2, 1, 6],
        'T' => [7, 2, 2, 2, 2],
        'U' => [5, 5, 5, 5, 7],
        'V' => [5, 5, 5, 5, 2],
        'W' => [5, 5, 7, 7, 5],
        'X' => [5, 5, 2, 5, 5],
        'Y' => [5, 5, 2, 2, 2],
        'Z' => [7, 1, 2, 4, 7],
        ':' => [0, 2, 0, 2, 0],
        '$' => [3, 6, 2, 3, 6],
        '=' => [0, 7, 0, 7, 0],
        '.' => [0, 0, 0, 0, 2],
        '-' => [0, 0, 7, 0, 0],
        '/' => [1, 1, 2, 4, 4],
        '(' => [1, 2, 2, 2, 1],
        ')' => [4, 2, 2, 2, 4],
        '%' => [5, 1, 2, 4, 5],
        '+' => [0, 2, 7, 2, 0],
        _ => [0; 5],
    }
}

fn vram(gb: &Gameboy, addr: u16) -> u8 {
    gb.bus.ppu.vram[usize::from(addr - 0x8000)]
}

fn io(gb: &Gameboy, addr: u16) -> u8 {
    gb.bus.peek(addr)
}

/// The color number (0 to 3) of pixel `(x, y)` of the tile at `addr`.
fn tile_pixel(gb: &Gameboy, addr: u16, x: usize, y: usize) -> u8 {
    let lo = vram(gb, addr + 2 * y as u16);
    let hi = vram(gb, addr + 2 * y as u16 + 1);
    let b = 7 - x;
    ((hi >> b) & 1) << 1 | ((lo >> b) & 1)
}

/// A color number through a palette register.
fn shade(palette: u8, color: u8) -> u32 {
    PALETTE[usize::from((palette >> (2 * color)) & 3)]
}

pub fn render(gb: &Gameboy, view: View) -> Image {
    let mut img = Image::new();
    match view {
        View::Tiles => tiles(gb, &mut img),
        View::Map0 => map(gb, &mut img, 0x9800),
        View::Map1 => map(gb, &mut img, 0x9C00),
        View::Sprites => sprites(gb, &mut img),
        View::Registers => registers_view(gb, &mut img),
    }
    img
}

/// All 384 tiles as raw color numbers, 16 to a row, numbered by address.
fn tiles(gb: &Gameboy, img: &mut Image) {
    for t in 0..384usize {
        let (tx, ty) = (t % 16, t / 16);
        let addr = 0x8000 + 16 * t as u16;
        for y in 0..8 {
            for x in 0..8 {
                let c = tile_pixel(gb, addr, x, y);
                img.set(tx * 9 + x, ty * 9 + y, PALETTE[usize::from(c)]);
            }
        }
    }
    for ty in 0..24 {
        img.text(148, ty * 9 + 1, &format!("{:04X}", 0x8000 + ty * 256));
    }
    img.text(0, 24 * 9 + 6, "TILES 8000-97FF, RAW COLORS");
}

/// A background map through `BGP`, with the screen's view outlined on the map the background
/// uses and the window's on the map it uses.
fn map(gb: &Gameboy, img: &mut Image, base: u16) {
    let lcdc = io(gb, 0xFF40);
    let bgp = io(gb, 0xFF47);
    for ty in 0..32u16 {
        for tx in 0..32u16 {
            let t = vram(gb, base + ty * 32 + tx);
            let addr = if lcdc & 0x10 != 0 {
                0x8000 + 16 * u16::from(t)
            } else {
                (0x9000i32 + 16 * i32::from(t as i8)) as u16
            };
            for y in 0..8 {
                for x in 0..8 {
                    let c = tile_pixel(gb, addr, x, y);
                    img.set(
                        usize::from(tx) * 8 + x,
                        usize::from(ty) * 8 + y,
                        shade(bgp, c),
                    );
                }
            }
        }
    }
    let uses = |bit: u8| (lcdc & bit != 0) == (base == 0x9C00);
    if uses(0x08) {
        let (sx, sy) = (usize::from(io(gb, 0xFF43)), usize::from(io(gb, 0xFF42)));
        for i in 0..160 {
            img.set((sx + i) % 256, sy, MARK);
            img.set((sx + i) % 256, (sy + 143) % 256, MARK);
        }
        for j in 0..144 {
            img.set(sx, (sy + j) % 256, MARK);
            img.set((sx + 159) % 256, (sy + j) % 256, MARK);
        }
    }
    if uses(0x40) && lcdc & 0x20 != 0 {
        let wx = usize::from(io(gb, 0xFF4B)).saturating_sub(7);
        let wy = usize::from(io(gb, 0xFF4A));
        if wx < 160 && wy < 144 {
            img.rect(0, 0, 160 - wx, 144 - wy, GRID);
        }
    }
}

/// The 40 objects in OAM, each with its position, tile, and flags.
fn sprites(gb: &Gameboy, img: &mut Image) {
    let tall = io(gb, 0xFF40) & 0x04 != 0;
    let (obp0, obp1) = (io(gb, 0xFF48), io(gb, 0xFF49));
    for (i, obj) in gb.bus.ppu.oam.chunks(4).enumerate() {
        let (y, x, tile, flags) = (obj[0], obj[1], obj[2], obj[3]);
        let (cx, cy) = ((i % 4) * 64, (i / 4) * 24 + 4);
        img.fill(cx + 1, cy, 8, 16, GRID);
        let height = if tall { 16 } else { 8 };
        let first = if tall { tile & 0xFE } else { tile };
        let palette = if flags & 0x10 != 0 { obp1 } else { obp0 };
        for py in 0..height {
            for px in 0..8 {
                let sy = if flags & 0x40 != 0 {
                    height - 1 - py
                } else {
                    py
                };
                let sx = if flags & 0x20 != 0 { 7 - px } else { px };
                let addr = 0x8000 + 16 * u16::from(first) + 16 * (sy / 8) as u16;
                let c = tile_pixel(gb, addr, sx, sy % 8);
                if c != 0 {
                    img.set(cx + 1 + px, cy + py, shade(palette, c));
                }
            }
        }
        img.text(cx + 11, cy, &format!("{i:02} X{x:02X} Y{y:02X}"));
        img.text(cx + 11, cy + 7, &format!("T{tile:02X} F{flags:02X}"));
    }
}

/// The CPU's registers and the hardware's, as lines of text.
pub fn registers(gb: &Gameboy) -> Vec<String> {
    let c = &gb.cpu;
    let r = |a: u16| io(gb, a);
    let pair = |hi: u8, lo: u8| u16::from_le_bytes([lo, hi]);
    vec![
        format!(
            "AF {:04X}  BC {:04X}  DE {:04X}  HL {:04X}",
            pair(c.a, c.f),
            pair(c.b, c.c),
            pair(c.d, c.e),
            pair(c.h, c.l)
        ),
        format!(
            "SP {:04X}  PC {:04X}  IME {}  HALT {}",
            c.sp,
            c.pc,
            u8::from(c.ime),
            u8::from(c.halted)
        ),
        format!(
            "LCDC {:02X}  STAT {:02X}  LY {:02X}  LYC {:02X}",
            r(0xFF40),
            r(0xFF41),
            r(0xFF44),
            r(0xFF45)
        ),
        format!(
            "SCY {:02X}  SCX {:02X}  WY {:02X}  WX {:02X}",
            r(0xFF42),
            r(0xFF43),
            r(0xFF4A),
            r(0xFF4B)
        ),
        format!(
            "DIV {:02X}  TIMA {:02X}  TMA {:02X}  TAC {:02X}",
            r(0xFF04),
            r(0xFF05),
            r(0xFF06),
            r(0xFF07)
        ),
        format!(
            "IE {:02X}  IF {:02X}  P1 {:02X}",
            r(0xFFFF),
            r(0xFF0F),
            r(0xFF00)
        ),
        format!("BGP {:02X}", r(0xFF47)),
        format!("OBP0 {:02X}", r(0xFF48)),
        format!("OBP1 {:02X}", r(0xFF49)),
    ]
}

fn registers_view(gb: &Gameboy, img: &mut Image) {
    let lines = registers(gb);
    for (i, line) in lines.iter().enumerate() {
        img.text(4, 4 + 10 * i, line);
    }
    // Each palette's four shades, color 0 first.
    for (i, addr) in [0xFF47, 0xFF48, 0xFF49].into_iter().enumerate() {
        let p = io(gb, addr);
        let y = 4 + 10 * (lines.len() - 3 + i);
        for c in 0..4 {
            img.fill(48 + 10 * c, y - 1, 8, 7, shade(p, c as u8));
            img.rect(48 + 10 * c, y - 1, 8, 7, INK);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gb() -> Gameboy {
        Gameboy::new(vec![0; 0x8000]).unwrap()
    }

    #[test]
    fn tiles_show_raw_colors() {
        let mut g = gb();
        // Tile 1, row 0: colors 0, 1, 2, 3, then zeros.
        g.bus.ppu.vram[16] = 0b0101_0000;
        g.bus.ppu.vram[17] = 0b0011_0000;
        let img = render(&g, View::Tiles);
        let row: Vec<u32> = (9..13).map(|x| img.get(x, 0)).collect();
        assert_eq!(row, PALETTE);
        assert_eq!(img.get(0, 0), PALETTE[0]);
    }

    #[test]
    fn maps_use_the_palette_and_outline_the_screen() {
        let mut g = gb();
        g.bus.ppu.vram[16] = 0xFF;
        g.bus.ppu.vram[17] = 0xFF;
        g.bus.ppu.vram[0x1800 + 33] = 1;
        g.bus.write(0xFF40, 0x91);
        g.bus.write(0xFF47, 0b0001_1011);
        g.bus.write(0xFF42, 16);
        g.bus.write(0xFF43, 200);
        let img = render(&g, View::Map0);
        // Map tile (1, 1) is tile 1, whose top row is color 3, which BGP makes shade 0.
        assert_eq!(img.get(9, 8), PALETTE[0]);
        assert_eq!(img.get(0, 40), PALETTE[3]);
        // The screen's outline wraps around the right edge.
        assert_eq!(img.get(200, 16), MARK);
        assert_eq!(img.get(10, 16), MARK);
        assert_eq!(img.get(200 + 159 - 256, 30), MARK);
        let other = render(&g, View::Map1);
        assert_ne!(other.get(200, 16), MARK);
    }

    #[test]
    fn sprites_flip_and_skip_color_0() {
        let mut g = gb();
        g.bus.ppu.vram[32] = 0x80;
        g.bus.ppu.vram[33] = 0x80;
        g.bus.write(0xFF48, 0b1110_0100);
        g.bus.ppu.oam[4..8].copy_from_slice(&[16, 8, 2, 0x20]);
        let img = render(&g, View::Sprites);
        // Object 1 sits in the second cell; flipped, its one colored pixel is on the right.
        assert_eq!(img.get(64 + 1 + 7, 4), PALETTE[3]);
        assert_eq!(img.get(64 + 1, 4), GRID);
    }

    #[test]
    fn registers_read_without_side_effects() {
        let mut g = gb();
        g.bus.write(0xFF45, 0x42);
        let lines = registers(&g);
        assert!(lines[1].starts_with("SP FFFE  PC 0100"), "{lines:?}");
        assert!(lines[2].contains("LYC 42"), "{lines:?}");
        let img = render(&g, View::Registers);
        assert!(img.pixels.contains(&INK));
    }
}
