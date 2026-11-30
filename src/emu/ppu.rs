//! The picture processor. Timing runs per machine cycle; each visible line is drawn whole at the
//! end of its pixel transfer, from the registers and memory as they are then.

pub const WIDTH: usize = 160;
pub const HEIGHT: usize = 144;

const LINE_DOTS: u16 = 456;
const SEARCH_END: u16 = 80;
const TRANSFER_END: u16 = 252;

pub const IRQ_VBLANK: u8 = 1;
pub const IRQ_STAT: u8 = 2;

#[derive(Debug, Clone)]
pub struct Ppu {
    pub vram: Vec<u8>,
    pub oam: Vec<u8>,
    pub lcdc: u8,
    /// The writable interrupt-select bits 3-6 of `STAT`.
    stat: u8,
    pub scy: u8,
    pub scx: u8,
    pub lyc: u8,
    pub bgp: u8,
    pub obp0: u8,
    pub obp1: u8,
    pub wy: u8,
    pub wx: u8,
    ly: u8,
    dot: u16,
    mode: u8,
    /// `LY == LYC`, as last compared while the LCD was on.
    coincidence: bool,
    /// The level of the OR of all enabled `STAT` interrupt sources; the interrupt fires when it
    /// rises.
    stat_line: bool,
    /// `WY` matched `LY` at some line of this frame.
    wy_hit: bool,
    window_line: u8,
    /// Shades 0 (lightest) to 3, row by row.
    pub screen: Vec<u8>,
    /// A frame finished: vblank began, or the LCD was turned off.
    pub frame_done: bool,
}

impl Ppu {
    pub fn new() -> Ppu {
        Ppu {
            vram: vec![0; 0x2000],
            oam: vec![0; 0xA0],
            lcdc: 0x91,
            stat: 0,
            scy: 0,
            scx: 0,
            lyc: 0,
            bgp: 0xFC,
            obp0: 0xFF,
            obp1: 0xFF,
            wy: 0,
            wx: 0,
            ly: 0,
            dot: 0,
            mode: 2,
            coincidence: true,
            stat_line: false,
            wy_hit: false,
            window_line: 0,
            screen: vec![0; WIDTH * HEIGHT],
            frame_done: false,
        }
    }

    fn on(&self) -> bool {
        self.lcdc & 0x80 != 0
    }

    /// `LY` as the CPU sees it: on line 153 it reads 0 after the first cycle.
    fn ly_reg(&self) -> u8 {
        if self.ly == 153 && self.dot >= 4 {
            0
        } else {
            self.ly
        }
    }

    /// Whether the CPU can reach VRAM now.
    pub fn vram_open(&self) -> bool {
        !self.on() || self.mode != 3
    }

    /// Whether the CPU can reach OAM now.
    pub fn oam_open(&self) -> bool {
        !self.on() || self.mode < 2
    }

    /// Advances one machine cycle (4 dots). Returns the interrupts requested.
    pub fn cycle(&mut self) -> u8 {
        if !self.on() {
            return 0;
        }
        let mut irq = 0;
        self.dot += 4;
        if self.dot == LINE_DOTS {
            self.dot = 0;
            self.ly += 1;
            if self.ly == 154 {
                self.ly = 0;
                self.wy_hit = false;
                self.window_line = 0;
            }
        }
        if self.dot == 0 && self.ly < 144 && self.ly == self.wy {
            self.wy_hit = true;
        }
        let mode = if self.ly >= 144 {
            1
        } else if self.dot < SEARCH_END {
            2
        } else if self.dot < TRANSFER_END {
            3
        } else {
            0
        };
        if mode != self.mode {
            self.mode = mode;
            match mode {
                0 => self.draw_line(),
                1 => {
                    irq |= IRQ_VBLANK;
                    self.frame_done = true;
                }
                _ => {}
            }
        }
        irq | self.update_stat(self.ly == 144 && self.dot == 0)
    }

    /// Recomputes the `STAT` interrupt line. On the DMG, the line also rises at the start of
    /// vblank when the mode 2 source is selected.
    fn update_stat(&mut self, vblank_start: bool) -> u8 {
        self.coincidence = self.ly_reg() == self.lyc;
        let s = self.stat;
        let line = (s & 0x40 != 0 && self.coincidence)
            || (s & 0x08 != 0 && self.mode == 0)
            || (s & 0x10 != 0 && self.mode == 1)
            || (s & 0x20 != 0 && (self.mode == 2 || vblank_start));
        let rose = line && !self.stat_line;
        self.stat_line = line;
        if rose { IRQ_STAT } else { 0 }
    }

    pub fn read(&self, addr: u16) -> u8 {
        match addr {
            0xFF40 => self.lcdc,
            0xFF41 => {
                let mode = if self.on() { self.mode } else { 0 };
                0x80 | self.stat | (u8::from(self.coincidence) << 2) | mode
            }
            0xFF42 => self.scy,
            0xFF43 => self.scx,
            0xFF44 => self.ly_reg(),
            0xFF45 => self.lyc,
            0xFF47 => self.bgp,
            0xFF48 => self.obp0,
            0xFF49 => self.obp1,
            0xFF4A => self.wy,
            _ => self.wx,
        }
    }

    /// Writes a register. Returns the interrupts requested.
    pub fn write(&mut self, addr: u16, v: u8) -> u8 {
        match addr {
            0xFF40 => {
                let was_on = self.on();
                self.lcdc = v;
                if was_on && !self.on() {
                    self.ly = 0;
                    self.dot = 0;
                    self.mode = 0;
                    self.stat_line = false;
                    self.wy_hit = false;
                    self.window_line = 0;
                    self.screen.fill(0);
                    self.frame_done = true;
                } else if !was_on && self.on() {
                    self.mode = 2;
                    self.wy_hit = self.wy == 0;
                    return self.update_stat(false);
                }
                0
            }
            0xFF41 => {
                // The DMG briefly sees every source enabled while `STAT` is written.
                let mut irq = 0;
                if self.on() {
                    self.stat = 0x78;
                    irq = self.update_stat(false);
                }
                self.stat = v & 0x78;
                if self.on() {
                    self.update_stat(false);
                }
                irq
            }
            0xFF42 => {
                self.scy = v;
                0
            }
            0xFF43 => {
                self.scx = v;
                0
            }
            0xFF44 => 0,
            0xFF45 => {
                self.lyc = v;
                if self.on() {
                    self.update_stat(false)
                } else {
                    0
                }
            }
            0xFF47 => {
                self.bgp = v;
                0
            }
            0xFF48 => {
                self.obp0 = v;
                0
            }
            0xFF49 => {
                self.obp1 = v;
                0
            }
            0xFF4A => {
                self.wy = v;
                0
            }
            _ => {
                self.wx = v;
                0
            }
        }
    }

    /// The color index (0-3) of pixel (`x`, `y`) of a tile.
    fn tile_pixel(&self, addr: usize, y: usize, x: usize) -> u8 {
        let lo = self.vram[addr + y * 2];
        let hi = self.vram[addr + y * 2 + 1];
        let bit = 7 - x;
        (((hi >> bit) & 1) << 1) | ((lo >> bit) & 1)
    }

    /// The VRAM offset of a background or window tile.
    fn bg_tile(&self, n: u8) -> usize {
        if self.lcdc & 0x10 != 0 {
            usize::from(n) * 16
        } else {
            (0x1000 + i32::from(n as i8) * 16) as usize
        }
    }

    fn draw_line(&mut self) {
        let ly = usize::from(self.ly);
        let mut bg = [0u8; WIDTH];
        let mut row = [0u8; WIDTH];
        if self.lcdc & 1 != 0 {
            let wx = usize::from(self.wx);
            let window = self.lcdc & 0x20 != 0 && self.wy_hit && wx <= 166;
            let mut used_window = false;
            for x in 0..WIDTH {
                let (map, tx, ty) = if window && x + 7 >= wx {
                    used_window = true;
                    let map = if self.lcdc & 0x40 != 0 {
                        0x1C00
                    } else {
                        0x1800
                    };
                    (map, x + 7 - wx, usize::from(self.window_line))
                } else {
                    let map = if self.lcdc & 0x08 != 0 {
                        0x1C00
                    } else {
                        0x1800
                    };
                    let tx = (usize::from(self.scx) + x) & 255;
                    let ty = (usize::from(self.scy) + ly) & 255;
                    (map, tx, ty)
                };
                let tile = self.vram[map + (ty / 8) * 32 + tx / 8];
                let c = self.tile_pixel(self.bg_tile(tile), ty % 8, tx % 8);
                bg[x] = c;
                row[x] = (self.bgp >> (c * 2)) & 3;
            }
            if used_window {
                self.window_line += 1;
            }
        }
        if self.lcdc & 2 != 0 {
            self.draw_objects(ly, &bg, &mut row);
        }
        self.screen[ly * WIDTH..(ly + 1) * WIDTH].copy_from_slice(&row);
    }

    /// Draws up to 10 objects on line `ly`. Among overlapping objects, the one with the smaller
    /// X wins, then the one earlier in OAM, even when it is behind the background.
    fn draw_objects(&self, ly: usize, bg: &[u8; WIDTH], row: &mut [u8; WIDTH]) {
        let height = if self.lcdc & 4 != 0 { 16 } else { 8 };
        let mut objs: Vec<(u8, usize)> = (0..40)
            .filter(|&i| {
                let y = usize::from(self.oam[i * 4]);
                ly + 16 >= y && ly + 16 < y + height
            })
            .take(10)
            .map(|i| (self.oam[i * 4 + 1], i))
            .collect();
        objs.sort();
        for (x, px) in row.iter_mut().enumerate() {
            for &(ox, i) in &objs {
                let ox = usize::from(ox);
                if x + 8 < ox || x >= ox {
                    continue;
                }
                let o = &self.oam[i * 4..i * 4 + 4];
                let flags = o[3];
                let mut ty = ly + 16 - usize::from(o[0]);
                if flags & 0x40 != 0 {
                    ty = height - 1 - ty;
                }
                let mut tile = usize::from(o[2]);
                if height == 16 {
                    tile &= 0xFE;
                }
                let mut tx = x + 8 - ox;
                if flags & 0x20 != 0 {
                    tx = 7 - tx;
                }
                let c = self.tile_pixel(tile * 16, ty, tx);
                if c == 0 {
                    continue;
                }
                if flags & 0x80 == 0 || bg[x] == 0 {
                    let pal = if flags & 0x10 != 0 {
                        self.obp1
                    } else {
                        self.obp0
                    };
                    *px = (pal >> (c * 2)) & 3;
                }
                break;
            }
        }
    }
}

impl Default for Ppu {
    fn default() -> Self {
        Ppu::new()
    }
}
