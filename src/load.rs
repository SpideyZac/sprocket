//! Loads a program: the root file and every file it imports, transitively.

use std::io;
use std::path::{Component, Path, PathBuf};

use crate::ast::{ItemKind, Module};
use crate::diag::Diagnostic;
use crate::lower::parse_module;

pub struct SourceFile {
    pub path: PathBuf,
    pub src: String,
    pub module: Module,
    /// The file each `import` item refers to, in source order; `None` if it could not be loaded.
    pub imports: Vec<Option<usize>>,
}

/// A diagnostic in one of the loaded files.
pub type FileDiagnostic = (usize, Diagnostic);

/// Reads and parses `root` and its imports. Import paths are relative to the importing file.
/// File 0 is the root. Fails only if the root cannot be read.
pub fn load(
    root: &Path,
    mut read: impl FnMut(&Path) -> io::Result<String>,
) -> io::Result<(Vec<SourceFile>, Vec<FileDiagnostic>)> {
    let mut files = Vec::new();
    let mut keys = Vec::new();
    let mut diags = Vec::new();
    let root = normalize(root);
    let src = read(&root)?;
    add(&mut files, &mut keys, &mut diags, root, src);
    let mut i = 0;
    while i < files.len() {
        let wanted: Vec<_> = files[i]
            .module
            .items
            .iter()
            .filter_map(|item| match &item.kind {
                ItemKind::Import(path) => Some((path.clone(), item.span.clone())),
                _ => None,
            })
            .collect();
        let dir = files[i]
            .path
            .parent()
            .unwrap_or(Path::new(""))
            .to_path_buf();
        for (rel, span) in wanted {
            let path = normalize(&dir.join(&rel));
            let key = file_key(&path);
            let index = match keys.iter().position(|k| *k == key) {
                Some(j) if j == i => {
                    diags.push((i, Diagnostic::error("a file cannot import itself", span)));
                    None
                }
                Some(j) => Some(j),
                None => match read(&path) {
                    Ok(src) => Some(add(&mut files, &mut keys, &mut diags, path, src)),
                    Err(err) => {
                        let msg = format!("cannot read `{rel}`: {err}");
                        diags.push((i, Diagnostic::error(msg, span)));
                        None
                    }
                },
            };
            files[i].imports.push(index);
        }
        i += 1;
    }
    Ok((files, diags))
}

fn add(
    files: &mut Vec<SourceFile>,
    keys: &mut Vec<PathBuf>,
    diags: &mut Vec<FileDiagnostic>,
    path: PathBuf,
    src: String,
) -> usize {
    let (module, parse_diags) = parse_module(&src);
    let index = files.len();
    diags.extend(parse_diags.into_iter().map(|d| (index, d)));
    keys.push(file_key(&path));
    files.push(SourceFile {
        path,
        src,
        module,
        imports: Vec::new(),
    });
    index
}

/// Identifies a file so two spellings of one path load it once.
fn file_key(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Removes `.` and folds `..` lexically, keeping paths readable in diagnostics.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir
                if matches!(out.components().next_back(), Some(Component::Normal(_))) =>
            {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// Loads in-memory files; the first is the root.
#[cfg(test)]
pub(crate) fn load_mem(files: &[(&str, &str)]) -> (Vec<SourceFile>, Vec<FileDiagnostic>) {
    let map: std::collections::HashMap<PathBuf, String> = files
        .iter()
        .map(|(p, s)| (normalize(Path::new(p)), s.to_string()))
        .collect();
    load(Path::new(files[0].0), |p| {
        map.get(p)
            .cloned()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "not found"))
    })
    .expect("root exists")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn follows_imports_relative_to_the_importer() {
        let (files, diags) = load_mem(&[
            ("game/main.spk", "import \"lib/a.spk\"; import \"b.spk\";"),
            ("game/lib/a.spk", "import \"../b.spk\";"),
            ("game/b.spk", "import \"./lib/a.spk\";"),
        ]);
        assert!(diags.is_empty(), "{diags:?}");
        assert_eq!(files.len(), 3);
        assert_eq!(files[0].imports, [Some(1), Some(2)]);
        assert_eq!(files[1].imports, [Some(2)]);
        assert_eq!(files[2].imports, [Some(1)]);
    }

    #[test]
    fn reports_missing_and_self_imports() {
        let (files, diags) = load_mem(&[("main.spk", "import \"nope.spk\"; import \"main.spk\";")]);
        assert_eq!(files[0].imports, [None, None]);
        assert_eq!(diags[0].1.message, "cannot read `nope.spk`: not found");
        assert_eq!(diags[1].1.message, "a file cannot import itself");
    }

    #[test]
    fn normalizes_paths() {
        assert_eq!(normalize(Path::new("a/./b/../c.spk")), Path::new("a/c.spk"));
        assert_eq!(normalize(Path::new("../x.spk")), Path::new("../x.spk"));
    }
}
