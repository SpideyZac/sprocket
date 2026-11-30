//! Builds every example at each optimization level and plays it in the built-in emulator, checking
//! what ends up on screen. Set `SPRK_SHOTS=<dir>` to save the final screens as PNG files.

use std::path::{Path, PathBuf};

use sprk::codegen::{self, OptLevel, Options};
use sprk::emu::{Gameboy, HEIGHT, WIDTH, button};
use sprk::{build, load, sema};

fn examples() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("examples")
}

fn rom(name: &str, opt: OptLevel) -> Vec<u8> {
    let path = examples().join(name);
    let (files, diags) = load::load(&path, |p| std::fs::read_to_string(p)).unwrap();
    assert!(diags.is_empty(), "{name}: {diags:#?}");
    let (program, diags) = sema::check(&files);
    let msgs: Vec<_> = diags.iter().map(|(_, d)| &d.message).collect();
    assert!(msgs.is_empty(), "{name}: {msgs:#?}");
    let module = build::build(&files, &program);
    codegen::compile(
        &module,
        &Options {
            opt,
            ..Options::default()
        },
    )
    .unwrap_or_else(|e| panic!("{name}: {e}"))
    .bytes
}

/// Runs an example at both optimization levels, calling `play` with each machine.
fn play(name: &str, mut play: impl FnMut(&mut Gameboy, OptLevel)) {
    for opt in [OptLevel::O0, OptLevel::O1] {
        let mut gb = Gameboy::new(rom(name, opt)).unwrap();
        play(&mut gb, opt);
        if let Ok(dir) = std::env::var("SPRK_SHOTS") {
            let file = format!("{}-{opt:?}.png", name.trim_end_matches(".spk"));
            std::fs::write(Path::new(&dir).join(file), png(gb.screen())).unwrap();
        }
    }
}

fn frames(gb: &mut Gameboy, n: u32) {
    for _ in 0..n {
        gb.run_frame();
    }
}

/// Runs until `main` returns, then one more frame so the screen shows the final state.
fn finish(gb: &mut Gameboy, limit: u32) {
    for _ in 0..limit {
        if gb.idle() {
            gb.run_frame();
            return;
        }
        gb.run_frame();
    }
    panic!("`main` did not return within {limit} frames");
}

fn shade(gb: &Gameboy, x: usize, y: usize) -> u8 {
    gb.screen()[y * WIDTH + x]
}

/// The bounding box (left, top, right, bottom) of pixels in `shades` within a region.
fn find(gb: &Gameboy, shades: &[u8], top: usize, bottom: usize) -> Option<[usize; 4]> {
    let mut b: Option<[usize; 4]> = None;
    for y in top..bottom {
        for x in 0..WIDTH {
            if shades.contains(&shade(gb, x, y)) {
                let r = b.get_or_insert([x, y, x, y]);
                *r = [r[0].min(x), r[1].min(y), r[2].max(x), r[3].max(y)];
            }
        }
    }
    b
}

/// Every `.spk` file in `examples/` is a program or a module some program imports, and each
/// program has a test here.
#[test]
fn every_example_is_tested() {
    let mut names: Vec<String> = std::fs::read_dir(examples())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".spk"))
        .collect();
    names.sort();
    let src = include_str!("examples.rs");
    for name in names {
        let quoted = format!("\"{name}\"");
        let imported = std::fs::read_dir(examples()).unwrap().any(|e| {
            std::fs::read_to_string(e.unwrap().path())
                .unwrap()
                .contains(&format!("import {quoted}"))
        });
        assert!(
            imported || src.contains(&format!("play({quoted}")),
            "examples/{name} has no test in tests/examples.rs"
        );
    }
}

/// Every `<code class="program">` block on the documentation site compiles, with `gb.spk`
/// importable beside it.
#[test]
fn site_programs_compile() {
    let site = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs");
    let gb = std::fs::read_to_string(examples().join("gb.spk")).unwrap();
    let mut count = 0;
    for page in std::fs::read_dir(site).unwrap() {
        let path = page.unwrap().path();
        let html = std::fs::read_to_string(&path).unwrap();
        for block in html.split("<code class=\"program\">").skip(1) {
            let src = block.split("</code>").next().unwrap();
            let src = src
                .replace("&lt;", "<")
                .replace("&gt;", ">")
                .replace("&amp;", "&");
            let (files, diags) = load::load_mem(&[("main.spk", &src), ("gb.spk", &gb)]);
            assert!(diags.is_empty(), "{}:\n{src}\n{diags:#?}", path.display());
            let (program, diags) = sema::check(&files);
            let msgs: Vec<_> = diags.iter().map(|(_, d)| &d.message).collect();
            assert!(msgs.is_empty(), "{}:\n{src}\n{msgs:#?}", path.display());
            let module = build::build(&files, &program);
            for opt in [OptLevel::O0, OptLevel::O1] {
                let options = Options {
                    opt,
                    ..Options::default()
                };
                codegen::compile(&module, &options).unwrap_or_else(|e| panic!("{src}\n{e}"));
            }
            count += 1;
        }
    }
    assert!(count >= 5, "found only {count} programs");
}

#[test]
fn hello() {
    play("hello.spk", |gb, _| {
        finish(gb, 600);
        let text = find(gb, &[3], 0, HEIGHT).expect("text on screen");
        assert_eq!(
            text,
            [33, 64, 124, 70],
            "HELLO WORLD! on map row 8, columns 4-15"
        );
    });
}

#[test]
fn bounce() {
    play("bounce.spk", |gb, opt| {
        frames(gb, 300);
        let floor = find(gb, &[2], 136, 144).expect("bricks");
        assert_eq!(
            (floor[1], floor[3]),
            (136, 143),
            "{opt:?}: bricks along the bottom row"
        );
        let ball = |gb: &Gameboy| find(gb, &[3], 0, 136).expect("the ball");
        let a = ball(gb);
        assert_eq!((a[2] - a[0], a[3] - a[1]), (7, 7), "{opt:?}: an 8x8 ball");
        assert!(find(gb, &[1], 0, 136).is_some(), "{opt:?}: it shines");
        frames(gb, 2);
        assert_ne!(ball(gb), a, "{opt:?}: the ball moves");
        // Let it come to rest on the floor, then kick it.
        frames(gb, 1200);
        let rest = ball(gb);
        assert!(rest[3] >= 130, "{opt:?}: resting on the floor: {rest:?}");
        gb.set_buttons(button::A);
        frames(gb, 20);
        gb.set_buttons(0);
        assert!(ball(gb)[3] < 100, "{opt:?}: kicked up high");
    });
}

const DIGITS: [[u8; 8]; 10] = [
    [0x3C, 0x66, 0x6E, 0x76, 0x66, 0x66, 0x3C, 0x00],
    [0x18, 0x38, 0x18, 0x18, 0x18, 0x18, 0x7E, 0x00],
    [0x3C, 0x66, 0x06, 0x0C, 0x30, 0x60, 0x7E, 0x00],
    [0x3C, 0x66, 0x06, 0x1C, 0x06, 0x66, 0x3C, 0x00],
    [0x0C, 0x1C, 0x3C, 0x6C, 0x7E, 0x0C, 0x0C, 0x00],
    [0x7E, 0x60, 0x7C, 0x06, 0x06, 0x66, 0x3C, 0x00],
    [0x3C, 0x60, 0x7C, 0x66, 0x66, 0x66, 0x3C, 0x00],
    [0x7E, 0x06, 0x0C, 0x18, 0x30, 0x30, 0x30, 0x00],
    [0x3C, 0x66, 0x66, 0x3C, 0x66, 0x66, 0x3C, 0x00],
    [0x3C, 0x66, 0x66, 0x3E, 0x06, 0x0C, 0x38, 0x00],
];

/// Reads the number printed in shade `s` with [`DIGITS`] in tile columns `cols` of tile row `row`.
fn read_number(gb: &Gameboy, row: usize, cols: std::ops::Range<usize>, s: u8) -> Option<u32> {
    cols.map(|c| {
        let rows: Vec<u8> = (0..8)
            .map(|y| {
                (0..8).fold(0u8, |b, x| {
                    b << 1 | u8::from(shade(gb, c * 8 + x, row * 8 + y) == s)
                })
            })
            .collect();
        DIGITS.iter().position(|d| d[..] == rows[..])
    })
    .try_fold(0, |n, d| Some(n * 10 + d? as u32))
}

#[test]
fn life() {
    const W: usize = 20;
    const H: usize = 17;
    type Grid = [[bool; W]; H];
    fn step(g: &Grid) -> Grid {
        let mut n = [[false; W]; H];
        for y in 0..H {
            for x in 0..W {
                let count = (0..9)
                    .filter(|&i| i != 4)
                    .filter(|&i| g[(y + H - 1 + i / 3) % H][(x + W - 1 + i % 3) % W])
                    .count();
                n[y][x] = count == 3 || (count == 2 && g[y][x]);
            }
        }
        n
    }
    let mut seed = [[false; W]; H];
    for (y, x) in [
        (0, 1),
        (1, 2),
        (2, 0),
        (2, 1),
        (2, 2),
        (7, 10),
        (7, 11),
        (8, 9),
        (8, 10),
        (9, 10),
    ] {
        seed[y][x] = true;
    }
    play("life.spk", |gb, opt| {
        let mut grids = vec![seed];
        let mut shown = None;
        let target = if opt == OptLevel::O0 { 4 } else { 20 };
        for _ in 0..3000 {
            gb.run_frame();
            let Some(generation) = read_number(gb, 0, 0..4, 2) else {
                assert!(shown.is_none(), "{opt:?}: the counter vanished");
                continue;
            };
            let g = generation as usize;
            let last = shown.unwrap_or(0);
            assert!(
                g == last || g == last + 1,
                "{opt:?}: generation {last} then {g}"
            );
            while grids.len() <= g {
                grids.push(step(grids.last().unwrap()));
            }
            for (y, row) in grids[g].iter().enumerate() {
                for (x, &want) in row.iter().enumerate() {
                    let alive = shade(gb, x * 8 + 3, (y + 1) * 8 + 3) == 3;
                    assert_eq!(alive, want, "{opt:?}: generation {g}, cell {x},{y}");
                }
            }
            shown = Some(g);
            if g == target {
                return;
            }
        }
        panic!("{opt:?}: only reached generation {shown:?}");
    });
}

#[test]
fn snake() {
    /// Tile cells whose center has shade `s`.
    fn cells(gb: &Gameboy, s: u8) -> Vec<(usize, usize)> {
        (0..18)
            .flat_map(|y| (0..20).map(move |x| (x, y)))
            .filter(|&(x, y)| shade(gb, x * 8 + 3, y * 8 + 3) == s)
            .collect()
    }
    play("snake.spk", |gb, opt| {
        // The game is ready once the food is out.
        for _ in 0..600 {
            if cells(gb, 1).len() == 1 {
                break;
            }
            gb.run_frame();
        }
        assert_eq!(cells(gb, 1).len(), 1, "{opt:?}: one piece of food");
        assert_eq!(
            cells(gb, 3),
            [(4, 9)],
            "{opt:?}: the head starts in the middle"
        );
        assert_eq!(cells(gb, 2), [(2, 9), (3, 9)], "{opt:?}: two body segments");
        let mut moved = 0;
        while cells(gb, 3) == [(4, 9)] {
            gb.run_frame();
            moved += 1;
            assert!(moved <= 9, "{opt:?}: moves every 8 frames");
        }
        assert_eq!(cells(gb, 3), [(5, 9)], "{opt:?}: moving right");
        assert_eq!(cells(gb, 2), [(3, 9), (4, 9)], "{opt:?}: the tail follows");

        // Steer straight at the food: across, then down or up.
        let mut eaten = 0;
        let mut food = Some(cells(gb, 1)[0]);
        for _ in 0..3000 {
            let heads = cells(gb, 3);
            let foods = cells(gb, 1);
            assert!(
                heads.len() <= 1 && foods.len() <= 1,
                "{opt:?}: {heads:?} {foods:?}"
            );
            if let (&[head], Some(f)) = (&heads[..], food)
                && head == f
            {
                eaten += 1;
                food = None;
            }
            if food.is_none() && foods.len() == 1 {
                food = Some(foods[0]);
                assert_eq!(cells(gb, 2).len(), 2 + eaten, "{opt:?}: grew");
                if eaten == 5 {
                    return;
                }
            }
            if let (&[head], Some(f)) = (&heads[..], food) {
                gb.set_buttons(if f.0 > head.0 {
                    button::RIGHT
                } else if f.0 < head.0 {
                    button::LEFT
                } else if f.1 > head.1 {
                    button::DOWN
                } else {
                    button::UP
                });
            }
            gb.run_frame();
        }
        panic!("{opt:?}: only ate {eaten}");
    });
}

/// Encodes shades as a grayscale PNG with uncompressed deflate blocks.
fn png(shades: &[u8]) -> Vec<u8> {
    fn crc(data: &[u8]) -> u32 {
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
    fn chunk(out: &mut Vec<u8>, kind: &[u8], data: &[u8]) {
        out.extend((data.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend(kind);
        out.extend(data);
        let c = crc(&out[start..]);
        out.extend(c.to_be_bytes());
    }
    let mut raw = Vec::new();
    for row in shades.chunks(WIDTH) {
        raw.push(0);
        raw.extend(row.iter().map(|&s| 255 - s * 85));
    }
    let mut z = vec![0x78, 0x01];
    let blocks: Vec<&[u8]> = raw.chunks(0xFFFF).collect();
    for (i, b) in blocks.iter().enumerate() {
        z.push(u8::from(i + 1 == blocks.len()));
        let len = b.len() as u16;
        z.extend(len.to_le_bytes());
        z.extend((!len).to_le_bytes());
        z.extend(*b);
    }
    let (mut a, mut b) = (1u32, 0u32);
    for &x in &raw {
        a = (a + u32::from(x)) % 65521;
        b = (b + a) % 65521;
    }
    z.extend(((b << 16) | a).to_be_bytes());
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::new();
    ihdr.extend((WIDTH as u32).to_be_bytes());
    ihdr.extend((HEIGHT as u32).to_be_bytes());
    ihdr.extend([8, 0, 0, 0, 0]);
    chunk(&mut out, b"IHDR", &ihdr);
    chunk(&mut out, b"IDAT", &z);
    chunk(&mut out, b"IEND", &[]);
    out
}
