//! Runs the `sprk` binary on a small program.

use std::path::PathBuf;
use std::process::Command;

fn program() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sprk-cli-{}", std::process::id()));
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
    let path = program();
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
