# Changelog

Every release, newest first. Sprocket follows [semantic versioning](https://semver.org); the [stability policy](https://spideyzac.github.io/sprocket/language.html#stability) says what that covers.

## [1.0.1] - 2026-12-04

- Fixed: the test that checks the tutorial's listing against `examples/dodge` failed on Windows checkouts with CRLF line endings.

## [1.0.0] - 2026-12-04

The first stable release.

- The language: `u8 i8 u16 i16 bool` and signed fixed point, structs, enums, `bits` types, arrays, slices, pointers, `io` pointers, modules with `public` items, `switch` without fallthrough, and no undefined behavior.
- Hardware as language features: `at(addr)` globals, interrupt handlers, `fast_ram`, `oam_dma`, `sram` globals with `save()`, and `bank(n)`.
- Assets at compile time: PNG tiles, tilesets and tilemaps, Tiled maps, Aseprite animations, and hUGETracker songs.
- A compiler that emits SM83 machine code itself, with six optimization levels (`-O0` to `-Ocycles`), profile-guided optimization, superoptimizer rules, cycle and byte budgets, optimization reports, `--opt-bisect`, and automatic bank placement with MBC1, MBC3, and MBC5.
- The standard library: hardware registers, sprites, input, text, math, sound and music, and collisions.
- Tools in one binary: `new`, `run`, `test` (test functions and screenshot scripts), `check`, `build`, `pack`, `size`, `disasm`, `profile`, `debug`, `fmt`, `bench`, `superopt`, a language server, and a debug adapter, with a VS Code extension.
- A built-in emulator that passes Blargg's `cpu_instrs`, `instr_timing`, `mem_timing`, and `dmg_sound`, and `dmg-acid2`.
- Example games, a documentation site with a tutorial, and release binaries with build attestations.
- Not yet tried on real Game Boy hardware.
