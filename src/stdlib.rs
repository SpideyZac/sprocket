//! The standard library, built into the compiler: `import "std/gb.spk";` reads these files
//! instead of the disk. They import each other by relative paths, as any module does.

macro_rules! files {
    ($($name:literal),* $(,)?) => {
        /// Every file of the standard library, by its path from `std/`.
        pub const FILES: &[(&str, &[u8])] = &[
            $(($name, include_bytes!(concat!("../std/", $name)))),*
        ];
    };
}

files![
    "collide.spk",
    "gb.spk",
    "input.spk",
    "math.spk",
    "sound.spk",
    "sprite.spk",
    "text.spk"
];

/// The contents of `std/<name>`.
pub fn file(name: &str) -> Option<&'static [u8]> {
    FILES.iter().find(|(n, _)| *n == name).map(|(_, d)| *d)
}

#[cfg(test)]
mod tests {
    use super::FILES;
    use crate::codegen::{OptLevel, Options};

    #[test]
    fn every_module_compiles() {
        for (name, _) in FILES {
            let src = format!("import \"std/{name}\";\nvoid main() {{}}");
            let (files, diags) = crate::load::load_mem(&[("main.spk", &src)]);
            assert!(diags.is_empty(), "{name}: {diags:#?}");
            let (program, diags) = crate::sema::check(&files);
            let msgs: Vec<_> = diags
                .iter()
                .map(|(f, d)| format!("{}: {}", files[*f].path.display(), d.message))
                .collect();
            assert!(msgs.is_empty(), "{msgs:#?}");
            let module = crate::build::build(&files, &program);
            module.verify().unwrap();
            for opt in [OptLevel::O0, OptLevel::O1] {
                let opts = Options {
                    opt,
                    ..Options::default()
                };
                crate::codegen::compile(&module, &opts).unwrap();
            }
        }
    }
}
