//! Builds every example at each optimization level and plays it in the built-in emulator, checking
//! what ends up on screen. Set `SPRK_SHOTS=<dir>` to save the final screens as PNG files.

use std::path::{Path, PathBuf};

use sprk::codegen::{self, OptLevel, Options};
use sprk::emu::{Gameboy, HEIGHT, WIDTH, button};
use sprk::testing::{self, Shot};
use sprk::{build, fmt, load, sema};

fn examples() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("examples")
}

fn rom(name: &str, opt: OptLevel) -> Vec<u8> {
    let path = examples().join(name);
    let (files, diags) = load::load(&path, |p| std::fs::read(p)).unwrap();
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

/// Runs an example at every optimization level, calling `play` with each machine.
fn play(name: &str, mut play: impl FnMut(&mut Gameboy, OptLevel)) {
    for opt in OptLevel::ALL {
        let mut gb = Gameboy::new(rom(name, opt)).unwrap();
        play(&mut gb, opt);
        if let Ok(dir) = std::env::var("SPRK_SHOTS") {
            let file = format!("{}-{opt:?}.png", name.trim_end_matches(".spk"));
            std::fs::write(Path::new(&dir).join(file), png(gb.screen())).unwrap();
        }
    }
}

/// Runs a game in `examples/<dir>` at every optimization level: its `test` functions must pass and
/// its screenshot scripts must match the approved pictures, so every level plays frame for frame
/// the same.
fn game(dir: &str) {
    let root = examples().join(dir).join("game.spk");
    let (files, diags) = load::load(&root, |p| std::fs::read(p)).unwrap();
    assert!(diags.is_empty(), "{dir}: {diags:#?}");
    let (program, diags) = sema::check(&files);
    let msgs: Vec<_> = diags.iter().map(|(_, d)| &d.message).collect();
    assert!(msgs.is_empty(), "{dir}: {msgs:#?}");
    let module = build::build(&files, &program);
    let tests = testing::tests(&program);
    let scripts = testing::scripts(&root);
    assert!(
        !tests.is_empty() && !scripts.is_empty(),
        "{dir} needs tests and shots"
    );
    for opt in OptLevel::ALL {
        let opts = Options {
            opt,
            ..Options::default()
        };
        for &f in &tests {
            let failed = testing::run_test(&files, &program, &module, f, &opts).unwrap();
            assert_eq!(failed, None, "{dir} {opt:?}: test {}", program.fns[f].name);
        }
        let rom = codegen::compile(&module, &opts).unwrap();
        for script in &scripts {
            let steps = testing::parse(&std::fs::read_to_string(script).unwrap()).unwrap();
            let shots = testing::run_script(&rom, &steps, &testing::shots_dir(&root), false);
            for (name, shot) in shots.unwrap() {
                assert_eq!(shot, Shot::Matched, "{dir} {opt:?}: shot {name}");
            }
        }
    }
}

#[test]
fn platformer() {
    game("platformer");
}

#[test]
fn puzzle() {
    game("puzzle");
}

#[test]
fn adventure() {
    game("adventure");
}

/// The game the tutorial builds; the tutorial's last listing must be this file.
#[test]
fn dodge() {
    game("dodge");
    let tutorial =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/tutorial.html"))
            .unwrap();
    let listing = tutorial
        .split("<code class=\"program\" id=\"dodge\">")
        .nth(1)
        .and_then(|rest| rest.split("</code>").next())
        .expect("the tutorial's full listing")
        .replace("\r\n", "\n")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&");
    let file = std::fs::read_to_string(examples().join("dodge/game.spk")).unwrap();
    assert_eq!(listing.trim(), file.replace("\r\n", "\n").trim());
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
        .collect();
    names.sort();
    let src = include_str!("examples.rs");
    for name in names {
        if examples().join(&name).join("game.spk").is_file() {
            assert!(
                src.contains(&format!("game(\"{name}\")")),
                "examples/{name}/ has no test in tests/examples.rs"
            );
            continue;
        }
        if !name.ends_with(".spk") {
            continue;
        }
        let quoted = format!("\"{name}\"");
        let imported = std::fs::read_dir(examples()).unwrap().any(|e| {
            let path = e.unwrap().path();
            path.extension().is_some_and(|x| x == "spk")
                && std::fs::read_to_string(path)
                    .unwrap()
                    .contains(&format!("import {quoted}"))
        });
        assert!(
            imported || src.contains(&format!("play({quoted}")),
            "examples/{name} has no test in tests/examples.rs"
        );
    }
}

/// The same source always builds the same ROM, at every level.
#[test]
fn builds_are_reproducible() {
    for opt in OptLevel::ALL {
        assert!(rom("catch.spk", opt) == rom("catch.spk", opt), "{opt:?}");
    }
}

/// Checks that a documented program is formatted, compiles at every level, and keeps its budgets.
fn check_program(src: &str, origin: &str) {
    let formatted = fmt::format(src).unwrap_or_else(|d| panic!("{origin}:\n{src}\n{d:#?}"));
    assert_eq!(formatted.trim_end(), src.trim(), "{origin}: not formatted");
    let (files, diags) = load::load_mem(&[("main.spk", src)]);
    assert!(diags.is_empty(), "{origin}:\n{src}\n{diags:#?}");
    let (program, diags) = sema::check(&files);
    let msgs: Vec<_> = diags.iter().map(|(_, d)| &d.message).collect();
    assert!(msgs.is_empty(), "{origin}:\n{src}\n{msgs:#?}");
    let module = build::build(&files, &program);
    for opt in OptLevel::ALL {
        let options = Options {
            opt,
            ..Options::default()
        };
        let rom =
            codegen::compile(&module, &options).unwrap_or_else(|e| panic!("{origin}:\n{src}\n{e}"));
        let over: Vec<_> = sprk::budget::check(&module, &files, &rom)
            .into_iter()
            .map(|(_, d)| d.message)
            .collect();
        assert!(over.is_empty(), "{origin}:\n{src}\n{opt:?}: {over:#?}");
    }
}

/// Every `<code class="program">` block on the documentation site compiles.
#[test]
fn site_programs_compile() {
    let site = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs");
    let mut count = 0;
    for page in std::fs::read_dir(site).unwrap() {
        let path = page.unwrap().path();
        let html = std::fs::read_to_string(&path).unwrap();
        for block in html.split("<code class=\"program\"").skip(1) {
            let block = &block[block.find('>').expect("the tag ends") + 1..];
            let src = block.split("</code>").next().unwrap();
            let src = src
                .replace("&lt;", "<")
                .replace("&gt;", ">")
                .replace("&amp;", "&");
            check_program(&src, &path.display().to_string());
            count += 1;
        }
    }
    assert!(count >= 5, "found only {count} programs");
}

/// The README's program compiles too.
#[test]
fn readme_program_compiles() {
    let readme =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("README.md")).unwrap();
    let readme = readme.replace("\r\n", "\n");
    let src = readme
        .split("```c\n")
        .nth(1)
        .and_then(|rest| rest.split("```").next())
        .expect("a program in the README");
    check_program(src, "README.md");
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

/// Encodes shades as a grayscale PNG.
fn png(shades: &[u8]) -> Vec<u8> {
    sprk::png::encode(&sprk::png::Image {
        width: WIDTH,
        height: HEIGHT,
        pixels: shades
            .iter()
            .map(|&s| {
                let v = 255 - s * 85;
                [v, v, v, 255]
            })
            .collect(),
    })
}

#[test]
fn catch() {
    play("catch.spk", |gb, opt| {
        // Filling the map and loading the font take a few seconds unoptimized.
        frames(gb, 400);
        let sounding = (0..60).any(|_| {
            gb.run_frame();
            gb.bus.peek(0xFF26) & 0x0F != 0
        });
        assert!(sounding, "{opt:?}: the music plays");
        let map = |gb: &Gameboy, x: u16, y: u16| gb.bus.peek(0x9800 + 32 * y + x);
        let label: Vec<u8> = (1..6).map(|x| map(gb, x, 0)).collect();
        assert_eq!(
            label, b"SCORE",
            "{opt:?}: the label, in font tiles that match ASCII"
        );
        assert_eq!(map(gb, 0, 16), 5, "{opt:?}: grass from the Tiled map");
        gb.set_buttons(button::RIGHT);
        frames(gb, 90);
        gb.set_buttons(0);
        frames(gb, 2);
        assert_eq!(
            gb.bus.peek(0xFE01),
            160,
            "{opt:?}: walked to the right edge"
        );
        // Sweeping back and forth catches stars.
        for _ in 0..8 {
            gb.set_buttons(button::LEFT);
            frames(gb, 76);
            gb.set_buttons(button::RIGHT);
            frames(gb, 76);
        }
        let first = map(gb, 7, 0);
        assert!(
            (b'1'..=b'9').contains(&first),
            "{opt:?}: caught a star, and the handler drew the score ({first})"
        );
        // The first game shows no best score; the next shows this one's, from the save.
        assert_eq!(map(gb, 16, 0), b'0', "{opt:?}");
        let score: Vec<u8> = (7..10).map(|x| map(gb, x, 0)).collect();
        let ram = gb.bus.cart.ram().to_vec();
        let mut next = Gameboy::new(rom("catch.spk", opt)).unwrap();
        next.bus.cart.load_ram(&ram).unwrap();
        frames(&mut next, 400);
        let best: Vec<u8> = (16..19).map(|x| next.bus.peek(0x9800 + x)).collect();
        assert_eq!(best, score, "{opt:?}: the best score came back");
    });
}

/// Every public item of the standard library is in the library reference.
#[test]
fn library_reference_names_every_public_item() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let page = std::fs::read_to_string(root.join("docs/library.html")).unwrap();
    let mut missing = vec![];
    for entry in std::fs::read_dir(root.join("std")).unwrap() {
        let path = entry.unwrap().path();
        for line in std::fs::read_to_string(&path).unwrap().lines() {
            let Some(item) = line.strip_prefix("public ") else {
                continue;
            };
            let head = item.split(['(', '[', '=', ';', '{', ':']).next().unwrap();
            let head = head.trim().trim_end_matches(" at");
            let name = head.rsplit(' ').next().unwrap();
            if !page.contains(&format!("<code>{name}</code>"))
                && !page.contains(&format!(" {name}("))
                && !page.contains(&format!(" {name}["))
                && !page.contains(&format!(" {name} {{"))
                && !page.contains(&format!(" {name}</code>"))
                && !page.contains(&format!("<code>{name}("))
                && !page.contains(&format!("<code>{name}["))
            {
                missing.push(format!("{}: {name}", path.display()));
            }
        }
    }
    assert!(missing.is_empty(), "not in docs/library.html: {missing:#?}");
}

/// Every page has the same navigation bar, marking itself as the current page.
#[test]
fn site_pages_share_navigation() {
    let site = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs");
    let nav = |html: &str| {
        let start = html.find("<nav>").expect("a nav");
        html[start..html.find("</nav>").expect("a nav end")].replace("\r\n", "\n")
    };
    let index = std::fs::read_to_string(site.join("index.html")).unwrap();
    let shared = nav(&index).replace(" aria-current=\"page\"", "");
    let mut pages = 0;
    for entry in std::fs::read_dir(&site).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|e| e != "html") {
            continue;
        }
        let name = path.file_name().unwrap().to_str().unwrap().to_string();
        let html = std::fs::read_to_string(&path).unwrap();
        let link = format!("<a href=\"{name}\">");
        assert!(shared.contains(&link), "{name} is not in the navigation");
        let mine = shared.replace(&link, &format!("<a href=\"{name}\" aria-current=\"page\">"));
        assert_eq!(nav(&html), mine, "{name}: navigation differs");
        pages += 1;
    }
    assert_eq!(
        pages,
        shared.matches("<a ").count(),
        "a page is linked but missing"
    );
}
