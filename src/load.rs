//! Loads a program: the root file and every file it imports, transitively.

use std::io;
use std::path::{Component, Path, PathBuf};

use std::collections::HashMap;

use crate::ast::{ItemKind, Module, asset_path, walk_exprs};
use crate::diag::Diagnostic;
use crate::lower::parse_module;

pub struct SourceFile {
    pub path: PathBuf,
    pub src: String,
    pub module: Module,
    /// The file each `import` item refers to, in source order; `None` if it could not be loaded.
    pub imports: Vec<Option<usize>>,
    /// The contents of each file an asset call such as `tiles("hero.png")` names, by the path as
    /// written, or why it could not be read.
    pub assets: HashMap<String, Result<Vec<u8>, String>>,
    /// Part of the built-in standard library.
    pub std: bool,
}

/// A diagnostic in one of the loaded files.
pub type FileDiagnostic = (usize, Diagnostic);

/// Reads and parses `root` and its imports. Import paths are relative to the importing file.
/// Asset files named in a module are read too, relative to it. File 0 is the root. Fails only if
/// the root cannot be read.
pub fn load(
    root: &Path,
    mut read: impl FnMut(&Path) -> io::Result<Vec<u8>>,
) -> io::Result<(Vec<SourceFile>, Vec<FileDiagnostic>)> {
    let mut files = Vec::new();
    let mut keys = Vec::new();
    let mut diags = Vec::new();
    let root = normalize(root);
    let src = text(read(&root)?)?;
    let key = file_key(&root);
    add(&mut files, &mut keys, &mut diags, key, root, src);
    let mut i = 0;
    while i < files.len() {
        read_assets(&mut files[i], &mut read);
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
            // `std/...` names the built-in standard library, whose files import each other.
            let std = files[i].std || rel.starts_with("std/");
            let path = if rel.starts_with("std/") && !files[i].std {
                normalize(Path::new(&rel))
            } else {
                normalize(&dir.join(&rel))
            };
            let key = if std {
                Path::new("<std>").join(&path)
            } else {
                file_key(&path)
            };
            let index = match keys.iter().position(|k| *k == key) {
                Some(j) if j == i => {
                    diags.push((i, Diagnostic::error("a file cannot import itself", span)));
                    None
                }
                Some(j) => Some(j),
                None => match if std { read_std(&path) } else { read(&path) }.and_then(text) {
                    Ok(src) => {
                        let j = add(&mut files, &mut keys, &mut diags, key, path, src);
                        files[j].std = std;
                        Some(j)
                    }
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
    key: PathBuf,
    path: PathBuf,
    src: String,
) -> usize {
    let (module, parse_diags) = parse_module(&src);
    let index = files.len();
    diags.extend(parse_diags.into_iter().map(|d| (index, d)));
    keys.push(key);
    files.push(SourceFile {
        path,
        src,
        module,
        imports: Vec::new(),
        assets: HashMap::new(),
        std: false,
    });
    index
}

/// A standard library file, by its path such as `std/gb.spk`.
fn read_std(path: &Path) -> io::Result<Vec<u8>> {
    let mut parts = path.components().map(|c| c.as_os_str().to_string_lossy());
    let name = match parts.next() {
        Some(first) if first == "std" => parts.collect::<Vec<_>>().join("/"),
        _ => String::new(),
    };
    crate::stdlib::file(&name)
        .map(<[u8]>::to_vec)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "the standard library has no such file",
            )
        })
}

/// Source files must be UTF-8.
fn text(bytes: Vec<u8>) -> io::Result<String> {
    String::from_utf8(bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "it is not UTF-8 text"))
}

fn read_assets(file: &mut SourceFile, read: &mut impl FnMut(&Path) -> io::Result<Vec<u8>>) {
    let std = file.std;
    let dir = file.path.parent().unwrap_or(Path::new("")).to_path_buf();
    let mut paths = Vec::new();
    walk_exprs(&file.module, &mut |e| {
        if let Some((_, path)) = asset_path(e) {
            paths.push(path.to_string());
        }
    });
    for path in paths {
        if let std::collections::hash_map::Entry::Vacant(slot) = file.assets.entry(path) {
            let path = normalize(&dir.join(slot.key()));
            let data = if std { read_std(&path) } else { read(&path) };
            let data = data.map_err(|e| e.to_string());
            slot.insert(data);
        }
    }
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

/// Loads in-memory source files; the first is the root.
pub fn load_mem(files: &[(&str, &str)]) -> (Vec<SourceFile>, Vec<FileDiagnostic>) {
    let files: Vec<(&str, &[u8])> = files.iter().map(|(p, s)| (*p, s.as_bytes())).collect();
    load_mem_bytes(&files)
}

/// Loads in-memory files, sources and assets alike; the first is the root.
pub fn load_mem_bytes(files: &[(&str, &[u8])]) -> (Vec<SourceFile>, Vec<FileDiagnostic>) {
    let map: HashMap<PathBuf, Vec<u8>> = files
        .iter()
        .map(|(p, s)| (normalize(Path::new(p)), s.to_vec()))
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
    fn std_imports_come_from_the_built_in_library() {
        let (files, diags) = load_mem(&[
            (
                "game/main.spk",
                "import \"std/gb.spk\"; import \"std/nope.spk\"; import \"std/../x.spk\"; import \"std/text.spk\";",
            ),
            ("game/std/gb.spk", "this file on disk is not the library"),
        ]);
        // `text.spk` imports `gb.spk` too: one copy of it loads.
        assert_eq!(files.len(), 3);
        assert!(files[1].std);
        assert_eq!(files[2].imports, [Some(1)]);
        assert_eq!(files[1].path, Path::new("std/gb.spk"));
        assert_eq!(files[0].imports, [Some(1), None, None, Some(2)]);
        let msgs: Vec<&str> = diags.iter().map(|(_, d)| d.message.as_str()).collect();
        assert_eq!(
            msgs,
            [
                "cannot read `std/nope.spk`: the standard library has no such file",
                "cannot read `std/../x.spk`: the standard library has no such file",
            ]
        );
    }

    #[test]
    fn normalizes_paths() {
        assert_eq!(normalize(Path::new("a/./b/../c.spk")), Path::new("a/c.spk"));
        assert_eq!(normalize(Path::new("../x.spk")), Path::new("../x.spk"));
    }
}
