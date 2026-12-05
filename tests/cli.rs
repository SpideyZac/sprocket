//! Runs the `sprk` binary on a small program.

use std::path::PathBuf;
use std::process::Command;

fn program(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sprk-cli-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("game.spk");
    std::fs::write(
        &path,
        "u8 score;
        u8 bump(u8 v) { return v + 1; }
        void main() { for (u8 i = 0; i < 3; i++) { score = bump(score); } }",
    )
    .unwrap();
    path
}

fn sprk(args: &[&str]) -> (bool, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_sprk"))
        .args(args)
        .output()
        .expect("sprk runs");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn build_reports_and_size_prints() {
    let path = program("build");
    let src = path.to_str().unwrap();
    let rom = path.with_extension("gb");
    let (ok, out, err) = sprk(&["build", src, "-O2", "--report"]);
    assert!(ok, "{err}");
    assert!(out.contains("main:\n  inlined `bump`"), "{out}");
    assert!(out.contains("unrolled a loop of 3 iterations"), "{out}");
    assert_eq!(std::fs::read(&rom).unwrap().len(), 0x8000);
    let (ok, out, _) = sprk(&["build", src, "--report"]);
    assert!(ok);
    assert_eq!(out, "-O0 optimizes nothing\n");
    let (ok, out, err) = sprk(&["size", src, "-Os"]);
    assert!(ok, "{err}");
    assert!(out.starts_with("ROM "), "{out}");
    assert!(out.contains("game.spk"), "{out}");
    let (ok, _, err) = sprk(&["build", src, "-O3"]);
    assert!(!ok);
    assert!(err.contains("levels: -O0 (default)"), "{err}");
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn pack_builds_verifies_and_labels() {
    let path = program("pack");
    let dir = path.parent().unwrap();
    std::fs::write(
        dir.join("sprocket.toml"),
        "main = \"game.spk\"\ntitle = \"Bump Bump\"\nbattery = true\nversion = 4\n",
    )
    .unwrap();
    let dir_arg = dir.to_str().unwrap();
    let label = dir.join("label.svg");
    let (ok, out, err) = sprk(&[
        "pack",
        dir_arg,
        "--verify",
        "--label",
        label.to_str().unwrap(),
    ]);
    assert!(ok, "{err}");
    assert!(
        out.contains("MBC1+RAM+BATTERY, 32 KiB ROM (2 banks), 8 KiB RAM"),
        "{out}"
    );
    assert!(out.contains("Title      BUMP BUMP\n"), "{out}");
    assert!(out.contains("Version    4\n"), "{out}");
    assert!(out.contains("verified: "), "{out}");
    let rom = std::fs::read(path.with_extension("gb")).unwrap();
    assert_eq!(&rom[0x134..0x13D], b"BUMP BUMP");
    assert!(
        std::fs::read_to_string(&label)
            .unwrap()
            .contains(">BUMP BUMP</text>")
    );
    // The same source builds the same ROM, in another process too.
    let again = dir.join("again.gb");
    let (ok, _, err) = sprk(&[
        "pack",
        path.to_str().unwrap(),
        "-o",
        again.to_str().unwrap(),
    ]);
    assert!(ok, "{err}");
    assert_eq!(std::fs::read(&again).unwrap(), rom, "reproducible");
    // `build` reads the manifest too; `--mbc` picks the controller.
    let built = dir.join("built.gb");
    let src = path.to_str().unwrap();
    let (ok, _, err) = sprk(&[
        "build",
        src,
        "-O2",
        "--mbc=mbc5",
        "-o",
        built.to_str().unwrap(),
    ]);
    assert!(ok, "{err}");
    let built = std::fs::read(&built).unwrap();
    assert_eq!(
        (built[0x147], &built[0x134..0x13D]),
        (0x1B, &b"BUMP BUMP"[..])
    );
    let (ok, _, err) = sprk(&["build", src, "--mbc=mbc2"]);
    assert!(
        !ok && err.contains("controller (build, pack, run)"),
        "{err}"
    );
    std::fs::write(dir.join("sprocket.toml"), "title = 5\n").unwrap();
    let (ok, _, err) = sprk(&["pack", dir_arg]);
    assert!(!ok);
    assert!(
        err.contains("sprocket.toml:1: `title` takes a string"),
        "{err}"
    );
    std::fs::write(dir.join("sprocket.toml"), "title = \"X\"\n").unwrap();
    let (ok, _, err) = sprk(&["pack", dir_arg]);
    assert!(!ok && err.contains("names no `main` file"), "{err}");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn fmt_rewrites_and_checks() {
    let dir = std::env::temp_dir().join(format!("sprk-fmt-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    let messy = dir.join("sub").join("messy.spk");
    std::fs::write(&messy, "void main(){u8 x=1;}").unwrap();
    std::fs::write(dir.join("notes.txt"), "not a program").unwrap();
    let dir_arg = dir.to_str().unwrap();
    let (ok, out, _) = sprk(&["fmt", "--check", dir_arg]);
    assert!(!ok);
    assert!(out.contains("messy.spk"), "{out}");
    let (ok, out, err) = sprk(&["fmt", dir_arg]);
    assert!(ok, "{err}");
    assert!(out.starts_with("formatted "), "{out}");
    assert_eq!(
        std::fs::read_to_string(&messy).unwrap(),
        "void main() { u8 x = 1; }\n"
    );
    let (ok, out, _) = sprk(&["fmt", "--check", dir_arg]);
    assert!(ok);
    assert_eq!(out, "");
    std::fs::write(&messy, "void main( {").unwrap();
    let (ok, _, err) = sprk(&["fmt", messy.to_str().unwrap()]);
    assert!(!ok);
    assert!(err.contains("messy.spk:1:"), "{err}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn repository_sources_are_formatted() {
    let root = env!("CARGO_MANIFEST_DIR");
    let dirs = ["std", "examples", "bench", "templates"].map(|d| format!("{root}/{d}"));
    let mut args = vec!["fmt", "--check"];
    args.extend(dirs.iter().map(String::as_str));
    let (ok, out, err) = sprk(&args);
    assert!(ok, "run `sprk fmt` on these:\n{out}{err}");
}

#[test]
fn disasm_and_symbols() {
    let path = program("disasm");
    let src = path.to_str().unwrap();
    let (ok, out, err) = sprk(&["disasm", src]);
    assert!(ok, "{err}");
    assert!(out.starts_with("start:\n"), "{out}");
    assert!(out.contains("\nbump:\n    ; "), "{out}");
    assert!(
        out.contains("game.spk:2: u8 bump(u8 v) { return v + 1; }"),
        "{out}"
    );
    assert!(out.contains("call $"), "{out}");
    let (ok, out, _) = sprk(&["disasm", src, "-O2"]);
    assert!(ok);
    assert!(!out.contains("\nbump:"), "inlined:\n{out}");
    let (ok, _, err) = sprk(&["build", src]);
    assert!(ok, "{err}");
    let sym = std::fs::read_to_string(path.with_extension("sym")).unwrap();
    assert!(sym.contains(" main\n") && sym.contains(" score\n"), "{sym}");
    assert!(sym.lines().skip(1).all(|l| l.starts_with("00:")), "{sym}");
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn budgets_and_limits() {
    let dir = std::env::temp_dir().join(format!("sprk-budget-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("b.spk");
    let src = "u8 t[8];
cycles(CYCLES) bytes(100) void fill() {
    for (u8 i = 0; i < 8; i++) {
        t[i] = i;
    }
}
void main() { fill(); }
";
    let p = path.to_str().unwrap();
    std::fs::write(&path, src.replace("CYCLES", "5000")).unwrap();
    let (ok, out, err) = sprk(&["size", p, "-O1"]);
    assert!(ok, "{err}");
    assert!(out.contains("Budgets\n  fill "), "{out}");
    assert!(out.contains(" of 5000, bytes "), "{out}");
    std::fs::write(&path, src.replace("CYCLES", "10")).unwrap();
    let (ok, _, err) = sprk(&["build", p]);
    assert!(!ok);
    assert!(
        err.contains("b.spk:2:1: error: a call of `fill` takes at least"),
        "{err}"
    );
    std::fs::write(&path, src.replace("CYCLES", "5000")).unwrap();
    let (ok, _, err) = sprk(&["build", p, "--max-ram=10"]);
    assert!(!ok);
    assert!(
        err.contains("bytes of work RAM, over its limit of 10"),
        "{err}"
    );
    let (ok, _, err) = sprk(&["build", p, "--max-rom=x"]);
    assert!(!ok);
    assert!(err.contains("usage:"), "{err}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn profile_headless() {
    let path = program("profile");
    let (ok, out, err) = sprk(&["profile", path.to_str().unwrap(), "-O1", "--frames", "3"]);
    assert!(ok, "{err}");
    assert!(out.starts_with("3 frames;"), "{out}");
    assert!(out.contains("\nhottest lines\n"), "{out}");
    assert!(out.contains("game.spk:3"), "{out}");
    let (ok, _, _) = sprk(&["profile", path.to_str().unwrap(), "--frames", "x"]);
    assert!(!ok);
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn profile_guided_builds() {
    let path = program("pgo");
    let src = path.to_str().unwrap();
    let prof = path.with_extension("prof");
    let prof = prof.to_str().unwrap();
    let (ok, _, err) = sprk(&["profile", src, "--frames", "5", "--save", prof]);
    assert!(ok, "{err}");
    let text = std::fs::read_to_string(prof).unwrap();
    assert!(
        text.starts_with("sprocket profile 1\ngame.spk 2:"),
        "{text}"
    );
    for args in [["--profile", prof], ["-O2", &format!("--profile={prof}")]] {
        let (ok, out, err) = sprk(&["build", src, "-O2", "--report", args[0], args[1]]);
        assert!(ok, "{err}");
        assert!(
            out.contains("among the hottest code in the profile"),
            "{out}"
        );
    }
    let (ok, _, err) = sprk(&["build", src, "--profile", "missing.prof"]);
    assert!(!ok && err.contains("missing.prof"), "{err}");
    std::fs::write(path.with_extension("bad"), "nonsense").unwrap();
    let bad = path.with_extension("bad");
    let (ok, _, err) = sprk(&["size", src, "--profile", bad.to_str().unwrap()]);
    assert!(!ok && err.contains("not a profile"), "{err}");
    let (ok, _, _) = sprk(&["build", src, "--profile"]);
    assert!(!ok);
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn opt_bisect_numbers_steps() {
    let path = program("bisect");
    let src = path.to_str().unwrap();
    let (ok, _, err) = sprk(&["build", src, "-O2", "--opt-bisect=3"]);
    assert!(ok, "{err}");
    let lines: Vec<&str> = err.lines().collect();
    assert!(
        lines[0].starts_with("ran step 1: folding and dead code in `"),
        "{err}"
    );
    assert!(lines[2].starts_with("ran step 3: "), "{err}");
    assert!(lines[3].starts_with("skipped step 4: "), "{err}");
    assert!(
        err.contains("skipped step") && err.contains("inline `bump` into `main`"),
        "{err}"
    );
    assert!(
        err.contains("block layout in `main`") && err.contains("peephole rewrites"),
        "{err}"
    );
    let (ok, _, err) = sprk(&["build", src, "-O2"]);
    assert!(ok && err.is_empty(), "{err}");
    let (ok, _, _) = sprk(&["build", src, "--opt-bisect=x"]);
    assert!(!ok);
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn test_runs_tests_and_shots() {
    let path = program("test");
    let dir = path.parent().unwrap().to_path_buf();
    std::fs::write(
        &path,
        "import \"std/gb.spk\";
        u8 twice(u8 v) { return v * 2; }
        test bool doubles() { return twice(4) == 8; }
        test bool wrong() { return twice(1) == 3; }
        test void out_of_bounds() { u8 a[2] = {1, 2}; a[twice(1)] = 0; }
        void main() {
            BGP = { .c0 = Shade.Black, .c1 = Shade.Black, .c2 = Shade.Black, .c3 = Shade.Black };
            if (pad_buttons()) { BGP = {}; }
            while (true) {}
        }
        bool pad_buttons() { return false; }",
    )
    .unwrap();
    std::fs::create_dir_all(dir.join("shots")).unwrap();
    std::fs::write(
        dir.join("shots/start.txt"),
        "wait 5
shot dark
",
    )
    .unwrap();
    let p = path.to_str().unwrap();
    let (ok, out, err) = sprk(&["test", p]);
    assert!(!ok, "{out}{err}");
    assert!(out.contains("test doubles ... ok"), "{out}");
    assert!(
        out.contains("test wrong ... FAILED: returned false"),
        "{out}"
    );
    assert!(
        out.contains("test out_of_bounds ... FAILED: trapped at") && out.contains("game.spk:5"),
        "{out}"
    );
    assert!(out.contains("dark ... wrote"), "{out}");
    assert!(out.contains("2 passed, 2 failed"), "{out}");
    let picture = std::fs::read(dir.join("shots/dark.png")).unwrap();
    let image = sprk::png::decode(&picture).unwrap();
    assert!(
        image.pixels.iter().all(|p| *p == [0, 0, 0, 255]),
        "a black screen"
    );
    // The picture now matches, at another level too.
    let (_, out, _) = sprk(&["test", p, "-O2"]);
    assert!(out.contains("dark ... ok"), "{out}");
    // A different screen fails and is kept beside the picture; --update takes it.
    std::fs::write(
        dir.join("shots/start.txt"),
        "shot dark
",
    )
    .unwrap();
    let (_, out, _) = sprk(&["test", p]);
    assert!(
        out.contains("dark ... FAILED: 23040 pixels differ"),
        "{out}"
    );
    assert!(dir.join("shots/dark.actual.png").exists());
    let (_, out, _) = sprk(&["test", p, "--update"]);
    assert!(out.contains("dark ... wrote"), "{out}");
    assert!(!dir.join("shots/dark.actual.png").exists());
    let (_, out, _) = sprk(&["test", p]);
    assert!(out.contains("dark ... ok"), "{out}");
    std::fs::write(
        dir.join("shots/start.txt"),
        "press a
",
    )
    .unwrap();
    let (ok, out, _) = sprk(&["test", p]);
    assert!(
        !ok && out.contains("line 1: unknown command `press a`"),
        "{out}"
    );
    std::fs::remove_dir_all(dir.join("shots")).unwrap();
    std::fs::write(&path, "void main() {}").unwrap();
    let (ok, out, _) = sprk(&["test", p]);
    assert!(ok && out.contains("no tests"), "{out}");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn superopt_prints_a_rule_table() {
    let path = program("superopt");
    let (ok, out, err) = sprk(&["superopt", path.to_str().unwrap()]);
    assert!(ok, "{err}");
    assert!(err.trim_end().ends_with(" rules"), "{err}");
    assert!(out.starts_with("//! Peephole rules"), "{out}");
    assert!(
        out.contains("pub(crate) const RULES: &[Rule] = &["),
        "{out}"
    );
    let (ok, _, _) = sprk(&["superopt"]);
    assert!(!ok);
    let (ok, _, err) = sprk(&["superopt", "missing.spk"]);
    assert!(!ok && err.contains("missing.spk"), "{err}");
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn debug_headless() {
    use std::io::Write;
    let dir = std::env::temp_dir().join(format!("sprk-debug-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("d.spk");
    std::fs::write(
        &path,
        "u8 g;
u8 add(u8 a, u8 b) {
    u8 s = a + b;
    return s;
}
void main() {
    g = add(g, 1);
    g = add(g, 2);
    u8 t[2] = {1, 2};
    g = t[g];
}
",
    )
    .unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_sprk"))
        .args(["debug", path.to_str().unwrap(), "--headless"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"break d.spk:3\nbreak nowhere\nc\nbt\np a + b\nlocals\ndisplay g\nn\nfinish\nc\nprint b * 10 + a\ndelete 1\nc\nbt\nfrobnicate\nq\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let out = String::from_utf8_lossy(&out.stdout).replace('\\', "/");
    for expect in [
        "breakpoint 1 at ",
        "no code at `nowhere`",
        "breakpoint 1, ",
        "d.spk:3 in add\n    3 |     u8 s = a + b;",
        "#0 add at ",
        "#1 main at ",
        "a + b = 1",
        "u8 a = 0\nu8 b = 1\n",
        "d.spk:4 in add\n    4 |     return s;\n1: g = 0",
        "d.spk:7 in main",
        "b * 10 + a = 21",
        "deleted breakpoint 1",
        "trap: an array index was out of bounds at ",
        "d.spk:10 in main",
        "unknown command `frobnicate`",
    ] {
        assert!(out.contains(expect), "missing {expect:?} in:\n{out}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn new_makes_a_game_that_passes_its_tests() {
    let dir = std::env::temp_dir().join(format!("sprk-cli-new-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let game = dir.join("my game");
    let g = game.to_str().unwrap();
    let (ok, out, err) = sprk(&["new", g]);
    assert!(ok, "{out}{err}");
    let manifest = std::fs::read_to_string(game.join("sprocket.toml")).unwrap();
    assert!(manifest.contains("title = \"MY GAME\""), "{manifest}");
    // The first run writes the picture; every level must then match it.
    let (ok, out, err) = sprk(&["test", g]);
    assert!(ok && out.contains("wrote"), "{out}{err}");
    for level in ["-O0", "-O1", "-O2", "-Os", "-Oz", "-Ocycles"] {
        let (ok, out, err) = sprk(&["test", g, level]);
        assert!(
            ok && out.contains("2 passed, 0 failed"),
            "{level}: {out}{err}"
        );
    }
    let (ok, out, err) = sprk(&["build", g]);
    assert!(ok, "{out}{err}");
    let (ok, _, err) = sprk(&["new", g]);
    assert!(!ok && err.contains("is not empty"), "{err}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn version_names_the_release() {
    let (ok, out, _) = sprk(&["--version"]);
    assert!(ok, "{out}");
    assert_eq!(out.trim(), format!("sprk {}", env!("CARGO_PKG_VERSION")));
}
