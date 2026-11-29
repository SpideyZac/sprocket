use std::path::Path;
use std::process::ExitCode;

const USAGE: &str = "usage: sprk check <file.spk>";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [cmd, path] if cmd == "check" => check(path),
        _ => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

fn check(path: &str) -> ExitCode {
    let (files, mut diags) = match sprk::load::load(Path::new(path), |p| std::fs::read_to_string(p))
    {
        Ok(loaded) => loaded,
        Err(err) => {
            eprintln!("error: cannot read {path}: {err}");
            return ExitCode::FAILURE;
        }
    };
    if diags.is_empty() {
        diags = sprk::sema::check(&files).1;
    }
    for (file, diag) in &diags {
        let file = &files[*file];
        eprint!(
            "{}",
            diag.render(&file.path.display().to_string(), &file.src)
        );
    }
    if diags.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
