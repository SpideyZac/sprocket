use std::path::{Path, PathBuf};
use std::process::ExitCode;

use sprk::load::SourceFile;

const USAGE: &str = "usage: sprk check <file.spk>
       sprk build <file.spk> [-o <out.gb>] [-O0 | -O1] [--test-dump]";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [cmd, path] if cmd == "check" => match check(path) {
            Some(_) => ExitCode::SUCCESS,
            None => ExitCode::FAILURE,
        },
        [cmd, path, rest @ ..] if cmd == "build" => build(path, rest),
        _ => usage(),
    }
}

fn usage() -> ExitCode {
    eprintln!("{USAGE}");
    ExitCode::from(2)
}

/// Loads and checks a program, printing any diagnostics.
fn check(path: &str) -> Option<(Vec<SourceFile>, sprk::sema::Program)> {
    let (files, mut diags) = match sprk::load::load(Path::new(path), |p| std::fs::read_to_string(p))
    {
        Ok(loaded) => loaded,
        Err(err) => {
            eprintln!("error: cannot read {path}: {err}");
            return None;
        }
    };
    let mut program = None;
    if diags.is_empty() {
        let (p, d) = sprk::sema::check(&files);
        diags = d;
        program = Some(p);
    }
    for (file, diag) in &diags {
        let file = &files[*file];
        eprint!(
            "{}",
            diag.render(&file.path.display().to_string(), &file.src)
        );
    }
    match program {
        Some(p) if diags.is_empty() => Some((files, p)),
        _ => None,
    }
}

fn build(path: &str, rest: &[String]) -> ExitCode {
    let mut out = PathBuf::from(path).with_extension("gb");
    let mut opts = sprk::codegen::Options::default();
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "-o" if i + 1 < rest.len() => {
                out = PathBuf::from(&rest[i + 1]);
                i += 1;
            }
            "--test-dump" => opts.test_dump = true,
            "-O0" => opts.opt = sprk::codegen::OptLevel::O0,
            "-O1" => opts.opt = sprk::codegen::OptLevel::O1,
            _ => return usage(),
        }
        i += 1;
    }
    let Some((files, program)) = check(path) else {
        return ExitCode::FAILURE;
    };
    let module = sprk::build::build(&files, &program);
    match sprk::codegen::compile(&module, &opts) {
        Ok(rom) => match std::fs::write(&out, rom.bytes) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("error: cannot write {}: {err}", out.display());
                ExitCode::FAILURE
            }
        },
        Err(msg) => {
            eprintln!("error: {msg}");
            ExitCode::FAILURE
        }
    }
}
