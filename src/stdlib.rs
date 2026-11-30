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

files!["gb.spk"];

/// The contents of `std/<name>`.
pub fn file(name: &str) -> Option<&'static [u8]> {
    FILES.iter().find(|(n, _)| *n == name).map(|(_, d)| *d)
}
