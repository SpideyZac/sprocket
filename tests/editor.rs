//! The VS Code extension in `editors/vscode` stays in step with the compiler.

use std::path::Path;

use sprk::json::{self, Value};
use sprk::lexer::KEYWORDS;

fn read(rel: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("editors/vscode")
        .join(rel);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn parse(rel: &str) -> Value {
    json::parse(&read(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

#[test]
fn grammar_knows_every_keyword() {
    let grammar = parse("syntaxes/sprocket.tmLanguage.json");
    let mut words = Vec::new();
    for p in grammar.get("patterns").and_then(Value::as_array).unwrap() {
        let name = p.get("name").and_then(Value::as_str).unwrap_or("");
        let Some(m) = p.get("match").and_then(Value::as_str) else {
            continue;
        };
        if name.starts_with("keyword.control")
            || name.starts_with("keyword.other")
            || name.starts_with("constant.language")
        {
            let inner = m.trim_start_matches("\\b(").trim_end_matches(")\\b");
            words.extend(inner.split('|').map(String::from));
        }
    }
    for w in &words {
        assert!(KEYWORDS.iter().any(|k| k.0 == w), "`{w}` is not a keyword");
    }
    for (k, _) in KEYWORDS {
        assert!(
            words.iter().any(|w| w == k) || k == "void",
            "the grammar misses `{k}`"
        );
    }
}

#[test]
fn package_names_the_commands_and_pins_its_dependency() {
    let pkg = parse("package.json");
    let contributes = pkg.get("contributes").unwrap();
    let debugger = &contributes
        .get("debuggers")
        .and_then(Value::as_array)
        .unwrap()[0];
    assert_eq!(debugger.get("type").and_then(Value::as_str), Some("sprk"));
    let lang = &contributes
        .get("languages")
        .and_then(Value::as_array)
        .unwrap()[0];
    let exts = lang.get("extensions").and_then(Value::as_array).unwrap();
    assert_eq!(exts[0].as_str(), Some(".spk"));
    let deps = pkg.get("dependencies").unwrap();
    let Value::Object(deps) = deps else {
        panic!("dependencies is an object")
    };
    let lock = parse("package-lock.json");
    for (name, version) in deps {
        let version = version.as_str().unwrap();
        assert!(
            version.chars().all(|c| c.is_ascii_digit() || c == '.'),
            "{name} is not pinned"
        );
        let locked = lock
            .get("packages")
            .and_then(|p| p.get(&format!("node_modules/{name}")))
            .and_then(|p| p.get("version"))
            .and_then(Value::as_str);
        assert_eq!(locked, Some(version), "{name} differs in package-lock.json");
    }
    let js = read("extension.js");
    assert!(js.contains("[\"lsp\"]") && js.contains("[\"dap\"]"));
    parse("language-configuration.json");
}
