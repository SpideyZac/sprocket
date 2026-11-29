use std::process::ExitCode;

use sprk::lexer::{self, LexError};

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
    let src = match std::fs::read_to_string(path) {
        Ok(src) => src,
        Err(err) => {
            eprintln!("error: cannot read {path}: {err}");
            return ExitCode::FAILURE;
        }
    };
    let (_, errors) = lexer::lex(&src);
    for err in &errors {
        report(path, &src, err);
    }
    if errors.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn report(path: &str, src: &str, err: &LexError) {
    let before = &src[..err.span.start];
    let line = before.matches('\n').count() + 1;
    let col = before.len() - before.rfind('\n').map_or(0, |i| i + 1) + 1;
    eprintln!("{path}:{line}:{col}: error: {:?}", err.kind);
}
