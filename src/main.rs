mod audio;
mod window;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use sprk::codegen::{OptLevel, Options, Rom};
use sprk::ir::Module;
use sprk::load::SourceFile;

const USAGE: &str = "usage: sprk check <file.spk>
       sprk build <file.spk> [-o <out.gb>] [-O<level>] [--report] [--test-dump]
       sprk run <file.spk | file.gb> [-O<level>]
       sprk size <file.spk> [-O<level>]
       sprk bench [dir] [--check | --save]
levels: -O0 (default), -O1, -O2, -Os, -Oz, -Ocycles";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [cmd, path] if cmd == "check" => match check(path) {
            Some(_) => ExitCode::SUCCESS,
            None => ExitCode::FAILURE,
        },
        [cmd, path, rest @ ..] if cmd == "build" => build(path, rest),
        [cmd, path, rest @ ..] if cmd == "run" => run(path, rest),
        [cmd, path, rest @ ..] if cmd == "size" => size(path, rest),
        [cmd, rest @ ..] if cmd == "bench" => bench(rest),
        _ => usage(),
    }
}

fn usage() -> ExitCode {
    eprintln!("{USAGE}");
    ExitCode::from(2)
}

/// Loads and checks a program, printing any diagnostics.
fn check(path: &str) -> Option<(Vec<SourceFile>, sprk::sema::Program)> {
    let (files, mut diags) = match sprk::load::load(Path::new(path), |p| std::fs::read(p)) {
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

/// Checks and compiles a program, printing any errors. Also returns the IR and the files, for
/// reports.
fn compile(path: &str, opts: &Options) -> Option<(Rom, Module, Vec<SourceFile>)> {
    let (files, program) = check(path)?;
    let module = sprk::build::build(&files, &program);
    match sprk::codegen::compile(&module, opts) {
        Ok(rom) => Some((rom, module, files)),
        Err(msg) => {
            eprintln!("error: {msg}");
            None
        }
    }
}

fn opt_flag(arg: &str, opts: &mut Options) -> bool {
    match OptLevel::from_flag(arg) {
        Some(level) => opts.opt = level,
        None => return false,
    }
    true
}

fn build(path: &str, rest: &[String]) -> ExitCode {
    let mut out = PathBuf::from(path).with_extension("gb");
    let mut opts = Options::default();
    let mut report = false;
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "-o" if i + 1 < rest.len() => {
                out = PathBuf::from(&rest[i + 1]);
                i += 1;
            }
            "--test-dump" => opts.test_dump = true,
            "--report" => report = true,
            arg if opt_flag(arg, &mut opts) => {}
            _ => return usage(),
        }
        i += 1;
    }
    let Some((rom, _, _)) = compile(path, &opts) else {
        return ExitCode::FAILURE;
    };
    if report {
        if opts.opt == OptLevel::O0 {
            println!("-O0 optimizes nothing");
        } else if rom.report.notes.is_empty() {
            println!("the optimizer found nothing to report");
        } else {
            print!("{}", rom.report);
        }
    }
    match std::fs::write(&out, rom.bytes) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: cannot write {}: {err}", out.display());
            ExitCode::FAILURE
        }
    }
}

/// Prints where a program's ROM and RAM go.
fn size(path: &str, rest: &[String]) -> ExitCode {
    let mut opts = Options::default();
    if !rest.iter().all(|a| opt_flag(a, &mut opts)) {
        return usage();
    }
    let Some((rom, module, files)) = compile(path, &opts) else {
        return ExitCode::FAILURE;
    };
    let names: Vec<String> = files
        .iter()
        .map(|f| f.path.display().to_string().replace('\\', "/"))
        .collect();
    print!("{}", rom.usage.table(&module, &names));
    ExitCode::SUCCESS
}

/// Runs the benchmark programs in `dir` (default `bench`) at every level and compares them with
/// `baseline.json` there. `--check` fails if any measure grew; `--save` records the results.
fn bench(rest: &[String]) -> ExitCode {
    let mut dir = PathBuf::from("bench");
    let (mut check, mut save) = (false, false);
    for arg in rest {
        match arg.as_str() {
            "--check" => check = true,
            "--save" => save = true,
            a if !a.starts_with('-') => dir = PathBuf::from(a),
            _ => return usage(),
        }
    }
    if check && save {
        return usage();
    }
    let results = match sprk::bench::measure_dir(&dir) {
        Ok(r) => r,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::FAILURE;
        }
    };
    let file = dir.join("baseline.json");
    let baseline = match std::fs::read_to_string(&file) {
        Ok(src) => match sprk::bench::from_json(&src) {
            Ok(b) => b,
            Err(err) => {
                eprintln!("error: {}: {err}", file.display());
                return ExitCode::FAILURE;
            }
        },
        Err(_) => Vec::new(),
    };
    print!("{}", sprk::bench::table(&results, &baseline));
    if save {
        if let Err(err) = std::fs::write(&file, sprk::bench::to_json(&results)) {
            eprintln!("error: cannot write {}: {err}", file.display());
            return ExitCode::FAILURE;
        }
        println!("saved {}", file.display());
    }
    if check {
        let worse = sprk::bench::regressions(&results, &baseline);
        for w in &worse {
            eprintln!("regression: {w}");
        }
        if !worse.is_empty() {
            eprintln!("if these are intended, run `sprk bench --save` and commit the baseline");
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}

/// Runs a ROM, or a program compiled on the fly, in the built-in emulator.
fn run(path: &str, rest: &[String]) -> ExitCode {
    let mut opts = Options::default();
    if !rest.iter().all(|a| opt_flag(a, &mut opts)) {
        return usage();
    }
    let p = Path::new(path);
    let rom = if p.extension().is_some_and(|e| e == "gb") {
        match std::fs::read(p) {
            Ok(rom) => rom,
            Err(err) => {
                eprintln!("error: cannot read {path}: {err}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        match compile(path, &opts) {
            Some((rom, _, _)) => rom.bytes,
            None => return ExitCode::FAILURE,
        }
    };
    let name = p.file_name().map_or(path.into(), |n| n.to_string_lossy());
    eprintln!("{}", window::CONTROLS);
    match window::run(&format!("sprk: {name}"), rom, &p.with_extension("sav")) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}
