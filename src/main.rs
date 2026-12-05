mod audio;
mod dap;
mod lsp;
mod repl;
mod window;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use sprk::budget::Limits;
use sprk::codegen::{Listing, OptLevel, Options, Rom};
use sprk::ir::Module;
use sprk::load::SourceFile;

const USAGE: &str = "usage: sprk new <dir>  (a new game to start from)
       sprk --version
       sprk check <file.spk | dir>
       sprk build <file.spk | dir> [-o <out.gb>] [-O<level>] [--report] [--test-dump]
       sprk pack <file.spk | dir> [-o <out.gb>] [-O<level>] [--verify] [--label <out.svg>]
       sprk run <file.spk | dir | file.gb> [-O<level>]
       sprk test <file.spk | dir> [-O<level>] [--update]  (test functions and shots/*.txt)
       sprk size <file.spk | dir> [-O<level>]
       sprk disasm <file.spk | dir> [-O<level>]
       sprk profile <file.spk | dir> [-O<level>] [--frames <n>] [--save <run.prof>]
       sprk debug <file.spk | dir> [-O<level>] [--headless]
       sprk dap  (the debugger for editors, over the Debug Adapter Protocol)
       sprk lsp  (the language server for editors)
       sprk bench [dir] [--check | --save]  (bench/ and the games in examples/ by default)
       sprk superopt <file.spk | dir>...  (searches for peephole rules; prints src/rules.rs)
       sprk fmt [--check] <file.spk | dir>...
levels: -O0 (default), -O1, -O2, -Os, -Oz, -Ocycles; pack builds at -O2 unless told
optimizer (build, pack, run, size, disasm, profile, debug): --profile <run.prof> guides it with
  counts `sprk profile --save` recorded; --opt-bisect=N runs only its first N steps
limits (build, pack, run, size, disasm): --max-rom=N, --max-ram=N, --max-hram=N bytes
controller (build, pack, run): --mbc=none|mbc1|mbc3|mbc5, else the smallest that fits
a dir is a game: its sprocket.toml names the root file and describes the cartridge";

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    while let Some(i) = args.iter().position(|a| a == "--profile") {
        if i + 1 >= args.len() {
            return usage();
        }
        let file = args.remove(i + 1);
        args[i] = format!("--profile={file}");
    }
    // A game's folder stands for the file its manifest names as `main`.
    let takes_root = [
        "check", "build", "pack", "run", "test", "size", "disasm", "profile", "debug",
    ];
    if args.len() >= 2 && takes_root.contains(&args[0].as_str()) && Path::new(&args[1]).is_dir() {
        match root_of(&args[1]) {
            Some(root) => args[1] = root.to_string_lossy().into_owned(),
            None => return ExitCode::FAILURE,
        }
    }
    match args.as_slice() {
        [cmd, path] if cmd == "check" => match check(path) {
            Some(_) => ExitCode::SUCCESS,
            None => ExitCode::FAILURE,
        },
        [cmd, path, rest @ ..] if cmd == "build" => build(path, rest),
        [cmd, path, rest @ ..] if cmd == "pack" => pack(path, rest),
        [cmd, path] if cmd == "new" => new(path),
        [cmd, path, rest @ ..] if cmd == "test" => test(path, rest),
        [cmd, path, rest @ ..] if cmd == "run" => run(path, rest),
        [cmd, path, rest @ ..] if cmd == "size" => size(path, rest),
        [cmd, path, rest @ ..] if cmd == "disasm" => disasm(path, rest),
        [cmd, path, rest @ ..] if cmd == "profile" => profile(path, rest),
        [cmd, path, rest @ ..] if cmd == "debug" => debug(path, rest),
        [cmd, rest @ ..] if cmd == "bench" => bench(rest),
        [cmd, rest @ ..] if cmd == "superopt" && !rest.is_empty() => superopt(rest),
        [cmd, rest @ ..] if cmd == "fmt" => fmt(rest),
        [cmd] if cmd == "--version" || cmd == "version" => {
            println!("sprk {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        [cmd] if cmd == "dap" => {
            dap::serve();
            ExitCode::SUCCESS
        }
        [cmd] if cmd == "lsp" => match lsp::serve() {
            true => ExitCode::SUCCESS,
            false => ExitCode::FAILURE,
        },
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

/// Checks and compiles a program, printing any errors and budget warnings. Also returns the IR
/// and the files, for reports.
/// A compiled program, with what went into it.
struct Built {
    rom: Rom,
    module: Module,
    files: Vec<SourceFile>,
    program: sprk::sema::Program,
}

/// Builds the program at `path`, guided by the profile at `profile` if one is given.
fn compile(path: &str, opts: &Options, limits: &Limits, profile: Option<&Path>) -> Option<Built> {
    let root = Path::new(path);
    let mut opts = opts.clone();
    match sprk::manifest::beside(root, |p| std::fs::read(p)) {
        Ok(m) => m.apply(root, &mut opts),
        Err(msg) => {
            eprintln!("error: {msg}");
            return None;
        }
    }
    let (files, program) = check(path)?;
    if let Some(p) = profile {
        opts.profile = Some(load_profile(p, &files)?);
    }
    let module = sprk::build::build(&files, &program);
    let rom = match sprk::codegen::compile(&module, &opts) {
        Ok(rom) => rom,
        Err(msg) => {
            eprintln!("error: {msg}");
            return None;
        }
    };
    let mut failed = false;
    for (file, diag) in sprk::budget::check(&module, &files, &rom) {
        let file = &files[file];
        eprint!(
            "{}",
            diag.render(&file.path.display().to_string(), &file.src)
        );
        failed |= !diag.warning;
    }
    for msg in limits.check(&rom.usage) {
        eprintln!("error: {msg}");
        failed = true;
    }
    (!failed).then_some(Built {
        rom,
        module,
        files,
        program,
    })
}

/// Reads the profile at `p`, printing what is wrong with it.
fn load_profile(p: &Path, files: &[SourceFile]) -> Option<std::sync::Arc<sprk::freq::Counts>> {
    let counts = std::fs::read_to_string(p)
        .map_err(|e| format!("cannot read {}: {e}", p.display()))
        .and_then(|text| sprk::freq::Counts::parse(&text, files));
    match counts {
        Ok(c) => Some(std::sync::Arc::new(c)),
        Err(msg) => {
            eprintln!("error: {}: {msg}", p.display());
            None
        }
    }
}

/// The root file `path` means: the file itself, or the `main` file of the folder's manifest.
fn root_of(path: &str) -> Option<PathBuf> {
    let dir = Path::new(path);
    let manifest = match sprk::manifest::beside(&dir.join("x.spk"), |p| std::fs::read(p)) {
        Ok(m) => m,
        Err(msg) => {
            eprintln!("error: {msg}");
            return None;
        }
    };
    match &manifest.main {
        Some(main) => Some(dir.join(main)),
        None => {
            eprintln!(
                "error: {} names no `main` file",
                dir.join(sprk::manifest::FILE).display()
            );
            None
        }
    }
}

/// Starts a game in a new folder `path`: a program, a test, a screenshot script, and a manifest.
fn new(path: &str) -> ExitCode {
    let dir = Path::new(path);
    if std::fs::read_dir(dir).is_ok_and(|mut d| d.next().is_some()) {
        eprintln!("error: {path} is not empty");
        return ExitCode::FAILURE;
    }
    let name = std::path::absolute(dir)
        .ok()
        .and_then(|d| d.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_default();
    // The cartridge title: printable ASCII, at most 15 characters.
    let mut title: String = name
        .chars()
        .map(|c| c.to_ascii_uppercase())
        .filter(|c| (' '..='~').contains(c) && *c != '"' && *c != '\\')
        .take(15)
        .collect();
    if title.trim().is_empty() {
        title = "GAME".into();
    }
    let files = [
        (
            "sprocket.toml",
            format!("main = \"game.spk\"\ntitle = \"{}\"\n", title.trim()),
        ),
        ("game.spk", include_str!("../templates/new/game.spk").into()),
        (
            "shots/start.txt",
            include_str!("../templates/new/shots/start.txt").into(),
        ),
        (".gitignore", "*.gb\n*.sav\n*.actual.png\n".into()),
    ];
    for (file, text) in files {
        let at = dir.join(file);
        let written = std::fs::create_dir_all(at.parent().expect("a folder"))
            .and_then(|()| std::fs::write(&at, text));
        if let Err(err) = written {
            eprintln!("error: cannot write {}: {err}", at.display());
            return ExitCode::FAILURE;
        }
    }
    println!("made {path}: play it with `sprk run {path}`, check it with `sprk test {path}`");
    ExitCode::SUCCESS
}

/// Runs the program's `test` functions and its screenshot scripts in the emulator.
fn test(path: &str, rest: &[String]) -> ExitCode {
    let root = PathBuf::from(path);
    let mut opts = Options::default();
    let mut limits = Limits::default();
    let mut profile = None;
    let mut update = false;
    for arg in rest {
        if arg == "--update" {
            update = true;
        } else if !opt_flag(arg, &mut opts, &mut limits, &mut profile) {
            return usage();
        }
    }
    if let Err(msg) = sprk::manifest::beside(&root, |p| std::fs::read(p)).map(|m| {
        m.apply(&root, &mut opts);
    }) {
        eprintln!("error: {msg}");
        return ExitCode::FAILURE;
    }
    let root_str = root.to_string_lossy().into_owned();
    let Some((files, program)) = check(&root_str) else {
        return ExitCode::FAILURE;
    };
    if let Some(p) = &profile {
        match load_profile(p, &files) {
            Some(c) => opts.profile = Some(c),
            None => return ExitCode::FAILURE,
        }
    }
    let module = sprk::build::build(&files, &program);
    let (mut passed, mut failed) = (0, 0);
    let mut report = |ok: bool, line: String| {
        println!("{line}");
        if ok {
            passed += 1;
        } else {
            failed += 1;
        }
    };
    for f in sprk::testing::tests(&program) {
        let name = &program.fns[f].name;
        match sprk::testing::run_test(&files, &program, &module, f, &opts) {
            Ok(None) => report(true, format!("test {name} ... ok")),
            Ok(Some(why)) => report(false, format!("test {name} ... FAILED: {why}")),
            Err(msg) => report(false, format!("test {name} ... FAILED: {msg}")),
        }
    }
    let scripts = sprk::testing::scripts(&root);
    let slashes = |p: &Path| p.display().to_string().replace('\\', "/");
    if !scripts.is_empty() {
        let rom = match sprk::codegen::compile(&module, &opts) {
            Ok(rom) => rom,
            Err(msg) => {
                eprintln!("error: {msg}");
                return ExitCode::FAILURE;
            }
        };
        let dir = sprk::testing::shots_dir(&root);
        let mut names: Vec<String> = Vec::new();
        for script in &scripts {
            let shown = slashes(script);
            let steps = std::fs::read_to_string(script)
                .map_err(|e| format!("cannot read it: {e}"))
                .and_then(|text| sprk::testing::parse(&text));
            let steps = match steps {
                Ok(steps) => steps,
                Err(msg) => {
                    report(false, format!("{shown} ... FAILED: {msg}"));
                    continue;
                }
            };
            let mut clash = None;
            for (n, step) in &steps {
                if let sprk::testing::Step::Shot(name) = step {
                    if names.contains(name) {
                        clash = Some(format!("line {n}: shot `{name}` is taken already"));
                    }
                    names.push(name.clone());
                }
            }
            if let Some(msg) = clash {
                report(false, format!("{shown} ... FAILED: {msg}"));
                continue;
            }
            match sprk::testing::run_script(&rom, &steps, &dir, update) {
                Ok(shots) => {
                    for (name, shot) in shots {
                        let pic = slashes(&dir.join(format!("{name}.png")));
                        match shot {
                            sprk::testing::Shot::Matched => {
                                report(true, format!("{shown}: {name} ... ok"))
                            }
                            sprk::testing::Shot::Written => report(
                                true,
                                format!(
                                    "{shown}: {name} ... wrote {pic}; look at it, then commit it"
                                ),
                            ),
                            sprk::testing::Shot::Differs(n) => report(
                                false,
                                format!(
                                    "{shown}: {name} ... FAILED: {n} pixels differ from {pic}; \
                                     the screen is in {name}.actual.png beside it (--update \
                                     accepts it)"
                                ),
                            ),
                        }
                    }
                }
                Err(msg) => report(false, format!("{shown} ... FAILED: {msg}")),
            }
        }
    }
    if passed + failed == 0 {
        println!(
            "no tests: mark functions `test`, or put scripts in {}",
            slashes(&sprk::testing::shots_dir(&root))
        );
    } else {
        println!("{passed} passed, {failed} failed");
    }
    if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// Reads an optimization level, a `--max-*` limit, `--mbc=`, `--opt-bisect=`, or
/// `--profile=` (which `main` also accepts as two arguments).
fn opt_flag(
    arg: &str,
    opts: &mut Options,
    limits: &mut Limits,
    profile: &mut Option<PathBuf>,
) -> bool {
    if let Some(ok) = limits.flag(arg) {
        return ok;
    }
    if let Some(file) = arg.strip_prefix("--profile=") {
        *profile = Some(PathBuf::from(file));
        return !file.is_empty();
    }
    if let Some(n) = arg.strip_prefix("--opt-bisect=") {
        opts.opt_bisect = n.parse().ok();
        return opts.opt_bisect.is_some();
    }
    if let Some(name) = arg.strip_prefix("--mbc=") {
        opts.mbc = sprk::cartridge::Mbc::from_name(name);
        return opts.mbc.is_some();
    }
    match OptLevel::from_flag(arg) {
        Some(level) => opts.opt = level,
        None => return false,
    }
    true
}

fn build(path: &str, rest: &[String]) -> ExitCode {
    let mut out = PathBuf::from(path).with_extension("gb");
    let mut opts = Options::default();
    let mut limits = Limits::default();
    let mut profile = None;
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
            arg if opt_flag(arg, &mut opts, &mut limits, &mut profile) => {}
            _ => return usage(),
        }
        i += 1;
    }
    let Some(Built { rom, .. }) = compile(path, &opts, &limits, profile.as_deref()) else {
        return ExitCode::FAILURE;
    };
    for step in &rom.bisect {
        eprintln!("{step}");
    }
    if report {
        if opts.opt == OptLevel::O0 {
            println!("-O0 optimizes nothing");
        } else if rom.report.notes.is_empty() {
            println!("the optimizer found nothing to report");
        } else {
            print!("{}", rom.report);
        }
    }
    let sym = out.with_extension("sym");
    match std::fs::write(&out, rom.bytes).and_then(|()| std::fs::write(&sym, symbols(&rom.debug))) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: cannot write {}: {err}", out.display());
            ExitCode::FAILURE
        }
    }
}

/// Builds a ROM to put on a cartridge, at the manifest's level (or `-O2`), and describes it:
/// the cartridge, the use of each bank, and the info card. `--verify` reads the file back and
/// checks it; `--label` draws a label for the cartridge. `path` is the root file, or a directory
/// whose manifest names it.
fn pack(path: &str, rest: &[String]) -> ExitCode {
    let root = PathBuf::from(path);
    let manifest = match sprk::manifest::beside(&root, |p| std::fs::read(p)) {
        Ok(m) => m,
        Err(msg) => {
            eprintln!("error: {msg}");
            return ExitCode::FAILURE;
        }
    };
    let mut out = root.with_extension("gb");
    let mut opts = Options {
        opt: manifest.opt.unwrap_or(OptLevel::O2),
        ..Options::default()
    };
    let mut limits = Limits::default();
    let mut profile = None;
    let mut verify = false;
    let mut label = None;
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "-o" if i + 1 < rest.len() => {
                out = PathBuf::from(&rest[i + 1]);
                i += 1;
            }
            "--label" if i + 1 < rest.len() => {
                label = Some(PathBuf::from(&rest[i + 1]));
                i += 1;
            }
            "--verify" => verify = true,
            arg if opt_flag(arg, &mut opts, &mut limits, &mut profile) => {}
            _ => return usage(),
        }
        i += 1;
    }
    let root_str = root.to_string_lossy().into_owned();
    let Some(Built { rom, .. }) = compile(&root_str, &opts, &limits, profile.as_deref()) else {
        return ExitCode::FAILURE;
    };
    let written = std::fs::write(&out, &rom.bytes)
        .and_then(|()| std::fs::write(out.with_extension("sym"), symbols(&rom.debug)));
    if let Err(err) = written {
        eprintln!("error: cannot write {}: {err}", out.display());
        return ExitCode::FAILURE;
    }
    let info = match sprk::cartridge::verify(&rom.bytes) {
        Ok(info) => info,
        Err(errors) => {
            for e in errors {
                eprintln!("error: {e}");
            }
            return ExitCode::FAILURE;
        }
    };
    println!("{}: {}", out.display(), sprk::pack::describe(&info));
    for w in sprk::pack::warnings(&rom) {
        eprintln!("warning: {w}");
    }
    print!("{}", sprk::pack::card(&rom, &info));
    if verify {
        let trap = rom
            .debug
            .symbols
            .iter()
            .find(|s| s.1 == "trap")
            .map(|s| s.0);
        let check = std::fs::read(&out)
            .map_err(|e| vec![format!("cannot read {}: {e}", out.display())])
            .and_then(|bytes| sprk::pack::verify(&bytes, trap));
        match check {
            Ok(_) => println!("verified: the header, both checksums, and a run in the emulator"),
            Err(errors) => {
                for e in errors {
                    eprintln!("error: {e}");
                }
                return ExitCode::FAILURE;
            }
        }
    }
    if let Some(path) = label {
        let art = match &manifest.label {
            Some(file) => {
                let at = root.parent().unwrap_or(Path::new("")).join(file);
                match std::fs::read(&at) {
                    Ok(bytes) => Some(bytes),
                    Err(err) => {
                        eprintln!("error: cannot read {}: {err}", at.display());
                        return ExitCode::FAILURE;
                    }
                }
            }
            None => None,
        };
        let svg = match sprk::pack::label(&info, sprk::pack::hash(&rom.bytes), art.as_deref()) {
            Ok(svg) => svg,
            Err(err) => {
                eprintln!("error: the label picture: {err}");
                return ExitCode::FAILURE;
            }
        };
        if let Err(err) = std::fs::write(&path, svg) {
            eprintln!("error: cannot write {}: {err}", path.display());
            return ExitCode::FAILURE;
        }
        println!("label: {}", path.display());
    }
    ExitCode::SUCCESS
}

/// Prints where a program's ROM and RAM go.
fn size(path: &str, rest: &[String]) -> ExitCode {
    let mut opts = Options::default();
    let mut limits = Limits::default();
    let mut profile = None;
    if !rest
        .iter()
        .all(|a| opt_flag(a, &mut opts, &mut limits, &mut profile))
    {
        return usage();
    }
    let Some(Built {
        rom, module, files, ..
    }) = compile(path, &opts, &limits, profile.as_deref())
    else {
        return ExitCode::FAILURE;
    };
    let names: Vec<String> = files
        .iter()
        .map(|f| f.path.display().to_string().replace('\\', "/"))
        .collect();
    print!("{}", rom.usage.table(&module, &names));
    print!("{}", sprk::budget::report(&module, &rom));
    ExitCode::SUCCESS
}

/// Runs the benchmark programs in `dir` (default `bench`) at every level and compares them with
/// `baseline.json` there. `--check` fails if any measure grew; `--save` records the results.
fn bench(rest: &[String]) -> ExitCode {
    let mut dir = PathBuf::from("bench");
    let mut games = Some(PathBuf::from("examples"));
    let (mut check, mut save) = (false, false);
    for arg in rest {
        match arg.as_str() {
            "--check" => check = true,
            "--save" => save = true,
            a if !a.starts_with('-') => {
                dir = PathBuf::from(a);
                games = None;
            }
            _ => return usage(),
        }
    }
    if check && save {
        return usage();
    }
    let measured = sprk::bench::measure_dir(&dir).and_then(|mut all| {
        if let Some(games) = &games {
            all.extend(sprk::bench::measure_games(games)?);
        }
        Ok(all)
    });
    let results = match measured {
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
    let mut limits = Limits::default();
    let mut profile = None;
    if !rest
        .iter()
        .all(|a| opt_flag(a, &mut opts, &mut limits, &mut profile))
    {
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
        match compile(path, &opts, &limits, profile.as_deref()) {
            Some(Built { rom, .. }) => rom.bytes,
            None => return ExitCode::FAILURE,
        }
    };
    let name = p.file_name().map_or(path.into(), |n| n.to_string_lossy());
    eprintln!("{}", window::CONTROLS);
    let gb = match sprk::emu::Gameboy::new(rom) {
        Ok(gb) => gb,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::FAILURE;
        }
    };
    let title = format!("sprk: {name}");
    match window::run(&title, &p.with_extension("sav"), &mut window::Plain(gb)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

/// Formats `.spk` files in place, or with `--check` lists the ones that are not formatted.
fn fmt(rest: &[String]) -> ExitCode {
    let check = rest.iter().any(|a| a == "--check");
    let paths: Vec<&String> = rest.iter().filter(|a| *a != "--check").collect();
    if paths.is_empty() || paths.iter().any(|a| a.starts_with('-')) {
        return usage();
    }
    let mut files = Vec::new();
    for path in paths {
        if let Err(err) = spk_files(Path::new(path), &mut files) {
            eprintln!("error: cannot read {path}: {err}");
            return ExitCode::FAILURE;
        }
    }
    let mut failed = false;
    for file in files {
        let name = file.display().to_string();
        let src = match std::fs::read_to_string(&file) {
            Ok(src) => src,
            Err(err) => {
                eprintln!("error: cannot read {name}: {err}");
                failed = true;
                continue;
            }
        };
        let out = match sprk::fmt::format(&src) {
            Ok(out) => out,
            Err(diags) => {
                for d in diags {
                    eprint!("{}", d.render(&name, &src));
                }
                failed = true;
                continue;
            }
        };
        if out == src {
            continue;
        }
        if check {
            println!("{name}");
            failed = true;
        } else if let Err(err) = std::fs::write(&file, out) {
            eprintln!("error: cannot write {name}: {err}");
            failed = true;
        } else {
            println!("formatted {name}");
        }
    }
    if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// Compiles each program (or each `.spk` file in each folder) at `-O1` and up, mines the runs
/// of register instructions they use, searches each for a better sequence, and prints the rule
/// table. Progress goes to standard error.
fn superopt(paths: &[String]) -> ExitCode {
    let mut files = Vec::new();
    for p in paths {
        let path = Path::new(p);
        let found = if path.is_dir() {
            std::fs::read_dir(path).map(|d| {
                let mut v: Vec<PathBuf> = d
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.extension().is_some_and(|e| e == "spk"))
                    .collect();
                v.sort();
                v
            })
        } else {
            std::fs::metadata(path).map(|_| vec![path.to_path_buf()])
        };
        match found {
            Ok(v) => files.extend(v),
            Err(err) => {
                eprintln!("error: cannot read {p}: {err}");
                return ExitCode::FAILURE;
            }
        }
    }
    let mut windows = std::collections::HashMap::new();
    for file in &files {
        for level in [OptLevel::O1, OptLevel::O2, OptLevel::Os, OptLevel::Oz] {
            let opts = Options {
                opt: level,
                listing: true,
                skip_rules: true,
                ..Options::default()
            };
            let Some(built) = compile(&file.to_string_lossy(), &opts, &Limits::default(), None)
            else {
                return ExitCode::FAILURE;
            };
            let listing = built.rom.listing.unwrap_or_default();
            sprk::superopt::mine(&listing, 1, 3, &mut windows);
        }
    }
    let rules = sprk::superopt::rules(&windows, |i, n| {
        if i % 50 == 0 {
            eprintln!("searching {i} of {n} runs");
        }
    });
    eprintln!("{} rules", rules.len());
    print!("{}", sprk::superopt::table_source(&rules));
    ExitCode::SUCCESS
}

/// Collects `path` if it is a file, or the `.spk` files under it, sorted.
fn spk_files(path: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    if !path.is_dir() {
        std::fs::metadata(path)?;
        out.push(path.to_path_buf());
        return Ok(());
    }
    let mut entries: Vec<PathBuf> = std::fs::read_dir(path)?
        .map(|e| e.map(|e| e.path()))
        .collect::<Result<_, _>>()?;
    entries.sort();
    for entry in entries {
        if entry.is_dir() || entry.extension().is_some_and(|e| e == "spk") {
            spk_files(&entry, out)?;
        }
    }
    Ok(())
}

/// A symbol file in the format BGB, SameBoy, mGBA, and Emulicious read.
fn symbols(debug: &sprk::codegen::DebugMap) -> String {
    let mut out = String::from("; sprk symbols\n");
    for (at, name) in &debug.symbols {
        out.push_str(&format!("{:02X}:{:04X} {name}\n", at >> 16, *at as u16));
    }
    out
}

/// Prints the compiled code as assembly, with the source lines it comes from.
fn disasm(path: &str, rest: &[String]) -> ExitCode {
    let mut opts = Options {
        listing: true,
        ..Options::default()
    };
    let mut limits = Limits::default();
    let mut profile = None;
    if !rest
        .iter()
        .all(|a| opt_flag(a, &mut opts, &mut limits, &mut profile))
    {
        return usage();
    }
    let Some(Built { rom, files, .. }) = compile(path, &opts, &limits, profile.as_deref()) else {
        return ExitCode::FAILURE;
    };
    let lines: Vec<sprk::debug::Lines> = files
        .iter()
        .map(|f| sprk::debug::Lines::new(&f.src))
        .collect();
    let mut shown = None;
    for item in rom.listing.expect("asked for a listing") {
        match item {
            Listing::Label(name) => {
                println!("{name}:");
                shown = None;
            }
            Listing::Pos(p) => {
                let file = p.file as usize;
                let line = lines[file].line(p.at);
                if shown == Some((file, line)) {
                    continue;
                }
                shown = Some((file, line));
                let src = &files[file].src;
                let start = lines[file].start(line).unwrap_or(0) as usize;
                let text = src[start..].lines().next().unwrap_or("").trim();
                let name = files[file].path.display().to_string().replace('\\', "/");
                println!("    ; {name}:{}: {text}", line + 1);
            }
            Listing::Code { addr, bytes, text } => {
                let hex: Vec<String> = bytes.iter().map(|b| format!("{b:02X}")).collect();
                let addr = sprk::codegen::show_far(addr);
                println!("    {addr:>8}  {:<9} {text}", hex.join(" "));
            }
        }
    }
    ExitCode::SUCCESS
}

/// Profiles in the window, showing how busy the CPU is in the title.
struct Profiling<'a> {
    gb: sprk::emu::Gameboy,
    profile: sprk::profile::Profile,
    info: &'a sprk::debug::Info,
}

impl window::Hooks for Profiling<'_> {
    fn machine(&mut self) -> &mut sprk::emu::Gameboy {
        &mut self.gb
    }

    fn advance(&mut self) {
        self.profile.frame(&mut self.gb, self.info);
    }

    fn status(&mut self) -> Option<String> {
        let busy = self.profile.last_busy()?;
        Some(format!("CPU {busy:.0}% busy"))
    }
}

/// Runs a program and reports where its cycles go: in a window until it closes, or headless for
/// `--frames N`.
fn profile(path: &str, rest: &[String]) -> ExitCode {
    let mut opts = Options::default();
    let mut limits = Limits::default();
    let mut profile = None;
    let mut frames = None;
    let mut save = None;
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--save" if i + 1 < rest.len() => {
                save = Some(PathBuf::from(&rest[i + 1]));
                i += 1;
            }
            "--frames" if i + 1 < rest.len() => {
                match rest[i + 1].parse::<u32>() {
                    Ok(n) => frames = Some(n),
                    Err(_) => return usage(),
                }
                i += 1;
            }
            arg if opt_flag(arg, &mut opts, &mut limits, &mut profile) => {}
            _ => return usage(),
        }
        i += 1;
    }
    let Some(built) = compile(path, &opts, &limits, profile.as_deref()) else {
        return ExitCode::FAILURE;
    };
    let info = sprk::debug::Info::new(&built.files, &built.program, &built.module, &built.rom);
    let gb = match sprk::emu::Gameboy::new(built.rom.bytes.clone()) {
        Ok(gb) => gb,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::FAILURE;
        }
    };
    let mut hooks = Profiling {
        gb,
        profile: sprk::profile::Profile::default(),
        info: &info,
    };
    match frames {
        Some(n) => {
            for _ in 0..n {
                hooks.profile.frame(&mut hooks.gb, &info);
            }
        }
        None => {
            eprintln!("{}", window::CONTROLS);
            let p = Path::new(path);
            let name = p.file_name().map_or(path.into(), |n| n.to_string_lossy());
            let title = format!("sprk profile: {name}");
            if let Err(err) = window::run(&title, &p.with_extension("sav"), &mut hooks) {
                eprintln!("error: {err}");
                return ExitCode::FAILURE;
            }
        }
    }
    print!("{}", hooks.profile.report(&info));
    if let Some(out) = save {
        let counts = sprk::freq::Counts::from_runs(&info, &hooks.profile.runs);
        if let Err(err) = std::fs::write(&out, counts.write(&built.files)) {
            eprintln!("error: cannot write {}: {err}", out.display());
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}

/// Debugs a program at a prompt, with the game in a window or `--headless`.
fn debug(path: &str, rest: &[String]) -> ExitCode {
    let mut opts = Options::default();
    let mut limits = Limits::default();
    let mut profile = None;
    let mut headless = false;
    for arg in rest {
        match arg.as_str() {
            "--headless" => headless = true,
            a if opt_flag(a, &mut opts, &mut limits, &mut profile) => {}
            _ => return usage(),
        }
    }
    let Some(built) = compile(path, &opts, &limits, profile.as_deref()) else {
        return ExitCode::FAILURE;
    };
    let info = sprk::debug::Info::new(&built.files, &built.program, &built.module, &built.rom);
    let gb = match sprk::emu::Gameboy::new(built.rom.bytes) {
        Ok(gb) => gb,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::FAILURE;
        }
    };
    let repl = repl::Repl::new(sprk::debugger::Debugger::new(gb, info));
    if headless {
        repl::headless(repl);
        return ExitCode::SUCCESS;
    }
    eprintln!("{}", window::CONTROLS);
    let p = Path::new(path);
    let name = p.file_name().map_or(path.into(), |n| n.to_string_lossy());
    match repl::windowed(
        repl,
        &format!("sprk debug: {name}"),
        &p.with_extension("sav"),
    ) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}
