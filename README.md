# Sprocket

A small C-style language and toolchain that compiles to Game Boy (DMG) ROMs and runs them in a built-in emulator. Written in Rust. See `PROJECT.md` for the full spec and `site/` for the documentation website.

Status: milestone 3 (built-in emulator and `sprk run`).

## Build

```sh
cargo build
sprk run examples/snake.spk -O1
```

## Dev tools

```sh
bash scripts/install-tools.sh   # RGBDS, mGBA, and accuracy test ROMs into tools/ (Windows via Git Bash, macOS, Linux x86_64)
cargo test
```

## License

Apache-2.0. See `LICENSE`.
