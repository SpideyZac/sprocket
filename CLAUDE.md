# CLAUDE.md

Sprocket: a C-style language and Rust toolchain (`sprk`) that compiles to original Game Boy (DMG, SM83) ROMs. Full spec in `PROJECT.md`; read the relevant section before starting a feature.

## Rules

- Never add Claude (or any AI) as a co-author on commits. No `Co-Authored-By` lines.
- Commit messages: short Conventional Commits one-liners (`feat: ...`, `fix: ...`). No body.
- Commit frequently, after every change big or small.
- Comments only where code isn't self-explanatory. No obvious comments, no section banners (`// ---- vars ----`).
- Keep docs small. No large README or `docs/` folders.
- External tools (assemblers, emulators, etc.) install into `tools/`, which is gitignored. Add them via `scripts/install-tools.sh` (pinned versions and SHA-256), never system-wide.
- Everything must work on Windows, macOS, and Linux: code, scripts, and tests. Scripts are bash (Git Bash on Windows). CI (`.github/workflows/ci.yml`) runs all three.

## Project specs

- No LLVM, no external assembler or C compiler in the pipeline: the compiler emits machine code itself. External tools are for testing only.
- Sprocket has no undefined behavior: integer overflow wraps, uninitialized variables are errors, narrowing needs a cast.
- No heap, no recursion by default: locals live at static addresses, frames overlaid by call graph.
- Optimizations must never change observable behavior.
- Keep dependencies minimal and pinned.
- Current milestone: 1 (core compiler: lexer, parser, type checker, mid-level IR, codegen for hello world and arithmetic, checked in an external emulator).

## Layout

- `src/main.rs`: `sprk` CLI entry.
- `src/lib.rs`: compiler library; one module per pipeline stage (`lexer`, `parser`, ...).
- `scripts/install-tools.sh`: installs `tools/rgbds` (reference assembler for encoder cross-checks) and `tools/mgba` (external emulator: `mgba-sdl.exe`/`mGBA.exe` on Windows, `mGBA.app` on macOS, `mgba.AppImage` on Linux).

## Commands

- `cargo build`, `cargo test`, `cargo clippy -- -D warnings`, `cargo fmt`
- `bash scripts/install-tools.sh`
