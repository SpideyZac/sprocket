//! Mutates valid programs at random (fixed seeds) and checks the front end never panics, the
//! syntax tree stays lossless, and every diagnostic renders.

use std::path::Path;

use sprk::codegen::OptLevel;
use sprk::interp::{Access, Error, Interp, Trace};
use sprk::ir::{FnId, GlobalId, Param};
use sprk::{build, fmt, load, opt, parser, sema};

const CORPUS: &[&str] = &[
    "struct Player { u8 x; u8 y; i8 vx; fix8_8 speed; u8 trail[4]; }
     enum Dir { Up, Down = 4, Left, }
     const u8 MAX = 4;
     const u8 TABLE[MAX] = {1, 2, 3, 4};
     u16 score = 0;
     Player players[MAX * 2] = {};
     u16 add(u16 a, u8 b) { return a + b; }
     void step(Player* p, Dir d) {
         p.x += 1;
         p.speed = p.speed + 1;
         switch (d) {
             case Dir.Up, Dir.Down: p.y--;
             case Dir.Left: p.vx = -1;
             default: break;
         }
     }",
    "void main() {
         u8 i = 0;
         for (u8 j = 0; j < 10; j++) {
             if (j == 2 && i != 0) { continue; } else { i = (u8)(j << 1); }
         }
         do { i--; } while (i > 0);
         bool f = i == 0 ? true : false;
         while (!f) { f = true; }
         u8 grid[4][8] = {};
         grid[1][2] = 0x1F | 0b101 ^ ~(u8)3;
         i16 big = (i16)grid[1][2] * -300 / 7 % 5;
     }",
    "u8 f(bool c) { u8 x; if (c) { x = 1; } else { x = 2; } return x; }
     public u8 g() { u8 s[3] = \"ab\\n\"; return s[0] >> 2; }
     /* block */ // line
     u8 h(u8* p) { return *p; }
     u8 LCDC at(0xFF40);
     u8 MAP[32][32] at(0x9800);
     void k(u8 t) { LCDC |= 0x80; MAP[t][31 - t % 32] = LCDC; }",
    "enum Mode { HBlank, VBlank, Search, Transfer }
     bits Stat: u8 { readonly Mode mode : 2; readonly bool lyc; u8 ints : 4; u8 _ : 1; }
     bits Wide: u16 { u16 lo : 12; writeonly u8 hi : 4; }
     Stat STAT at(0xFF41);
     Wide w = { .lo = 7 };
     void m(u8 n) {
         if (STAT.mode != Mode.VBlank && !STAT.lyc) { STAT.ints += n; }
         w = { .lo = (u16)n, .hi = 3 };
         Stat s = STAT;
         u8 r = (u8)s;
     }",
    "struct P { u8 x; i16 y; u8* p; }
     u8 g[4] = {1, 2, 3, 4};
     u8 MAP[32][32] at(0x9800);
     P make(u8 x, u8* p) { P r = {x, -5, p}; return r; }
     u8* pick(bool c, u8* a, u8* b) { return c ? a : b; }
     void put(io u8[32][32]* m, u8 i) { m[i % 32][31] = i; }
     u16 main(u8 i, bool c) {
         P a = make(i, &g[1]);
         P b = c ? a : make(2, &g[0]);
         u8 row[4] = {};
         u8[4]* r = &row;
         r[i % 4] = *b.p;
         u8* q = pick(c, &g[2], &row[0]);
         put(&MAP, *q);
         fix8_8 f = 3;
         f = f * f / 2;
         i8 n = -3;
         u16 s = (u16)(i16)f + (u16)(n >> 1) + (u16)(i % 3) + (u16)(i / 0x10);
         switch (i) { case 0, 1: s++; case 2: s += 2; default: s <<= 1; }
         while (s > 100) { s -= 7; if (s == 50) { break; } }
         return s + row[0] + (u16)a.y;
     }",
];

const INSERTS: &[&str] = &[
    ";",
    "{",
    "}",
    "(",
    ")",
    "[",
    "]",
    ",",
    ".",
    "=",
    "+=",
    "-",
    "*",
    "&",
    "!",
    "~",
    "<<",
    "?",
    ":",
    "->",
    "++",
    "u8",
    "void",
    "x",
    "Dir",
    "0",
    "255",
    "-128",
    "0xFFFFFFFFFFFFFFFFFFFFFF",
    "case",
    "switch",
    "default",
    "return",
    "break",
    "const",
    "public",
    "import",
    "\"",
    "/*",
    "//",
    "\n",
    "\n\n\n",
    "\r\n",
    " // note\n",
    "/* c */",
    " ",
    "\t",
    "é",
    "{}",
    "fix8_8",
    "cycles(9) ",
    "bytes(1) ",
    "fix0_0",
    "struct",
    "enum",
    "if",
    "else",
    "while",
];

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

fn mutate(src: &str, rng: &mut Rng) -> String {
    let mut chars: Vec<char> = src.chars().collect();
    for _ in 0..1 + rng.below(4) {
        let at = rng.below(chars.len() + 1);
        match rng.below(3) {
            0 => {
                let end = (at + 1 + rng.below(12)).min(chars.len());
                chars.drain(at.min(end)..end);
            }
            1 => {
                let insert = INSERTS[rng.below(INSERTS.len())];
                chars.splice(at..at, insert.chars());
            }
            _ => {
                let end = (at + rng.below(20)).min(chars.len());
                let copy: Vec<char> = chars[at.min(end)..end].to_vec();
                let to = rng.below(chars.len() + 1);
                chars.splice(to..to, copy);
            }
        }
    }
    chars.into_iter().collect()
}

fn check_all(src: &str) {
    let (root, _) = parser::parse(src);
    assert_eq!(
        root.text(src),
        src,
        "syntax tree is not lossless for:\n{src}"
    );
    match fmt::format(src) {
        Ok(out) => assert_eq!(
            fmt::format(&out).as_deref(),
            Ok(out.as_str()),
            "formatting is not idempotent for:\n{src}"
        ),
        Err(diags) => assert!(
            !diags[0].message.contains("formatter"),
            "formatting changed the tokens of:\n{src}"
        ),
    }
    let (files, mut diags) =
        load::load(Path::new("main.spk"), |_| Ok(src.as_bytes().to_vec())).expect("in memory");
    if diags.is_empty() {
        let (program, sema_diags) = sema::check(&files);
        diags = sema_diags;
        if diags.is_empty() {
            run_all(&build::build(&files, &program));
        }
    }
    for (file, diag) in &diags {
        diag.render("main.spk", &files[*file].src);
    }
}

/// Builds and verifies the IR, optimizes it, then runs every function with all-zero arguments
/// before and after optimizing: both must behave the same.
fn run_all(module: &sprk::ir::Module) {
    module.verify().unwrap_or_else(|e| panic!("{e}\n{module}"));
    let mut optimized = module.clone();
    opt::optimize(&mut optimized, OptLevel::O2);
    optimized
        .verify()
        .unwrap_or_else(|e| panic!("optimized: {e}\n{optimized}"));
    for test_dump in [false, true] {
        for opt in OptLevel::ALL {
            let options = sprk::codegen::Options {
                test_dump,
                opt,
                listing: test_dump,
                ..Default::default()
            };
            let _ = sprk::codegen::compile(module, &options);
        }
    }
    for (i, f) in module.fns.iter().enumerate() {
        if f.params.iter().any(|p| matches!(p, Param::Mem(_))) {
            continue;
        }
        let Some(before) = run(module, i) else { return };
        let after = run(&optimized, i).expect("same memory");
        if before.0 != Err(Error::OutOfFuel) {
            assert_eq!(
                before, after,
                "`{}` changed:\n{module}\n{optimized}",
                f.name
            );
        }
    }
}

type Run = (Result<Option<u16>, Error>, Vec<Vec<u8>>, Vec<Access>);

/// Calls function `f` with zero arguments: its result, the globals after, and the hardware log.
fn run(module: &sprk::ir::Module, f: usize) -> Option<Run> {
    let mut interp = match Interp::new(module, Trace::default()) {
        Ok(interp) => interp,
        Err(Error::OutOfMemory) => return None,
        Err(e) => panic!("{e:?}"),
    };
    interp.fuel = 10_000;
    let result = interp.call(FnId(f), &vec![0; module.fns[f].params.len()]);
    let globals = (0..module.globals.len())
        .map(|g| interp.global(GlobalId(g)).to_vec())
        .collect();
    Some((result, globals, interp.io.log))
}

#[test]
fn corpus_is_valid() {
    for src in CORPUS {
        let (files, diags) =
            load::load(Path::new("main.spk"), |_| Ok(src.as_bytes().to_vec())).unwrap();
        assert!(diags.is_empty(), "{diags:?}");
        let (program, diags) = sema::check(&files);
        assert!(diags.is_empty(), "{diags:?}");
        run_all(&build::build(&files, &program));
    }
}

#[test]
fn mutated_programs_never_panic() {
    let seeds =
        std::env::var("SPRK_FUZZ_SEEDS").map_or(4000u64, |s| s.parse().expect("a seed count"));
    let start: u64 = std::env::var("SPRK_FUZZ_START").map_or(1, |s| s.parse().expect("a seed"));
    for seed in start..start + seeds {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let base = CORPUS[rng.below(CORPUS.len())];
        let src = mutate(base, &mut rng);
        let result = std::panic::catch_unwind(|| check_all(&src));
        assert!(result.is_ok(), "seed {seed} panicked on:\n{src}");
    }
}
