# CLAUDE.md

Sprocket: a C-style language and Rust toolchain (`sprk`) that compiles to original Game Boy (DMG, SM83) ROMs. Full spec in `PROJECT.md`; read the relevant section before starting a feature.

## Rules

- Never add Claude (or any AI) as a co-author on commits. No `Co-Authored-By` lines.
- Commit messages: short Conventional Commits one-liners (`feat: ...`, `fix: ...`). No body.
- Commit frequently, after every change big or small.
- Comments only where code isn't self-explanatory. No obvious comments, no section banners (`// ---- vars ----`).
- Keep docs small. No large README. User documentation is the small static website in `docs/`, nothing else.
- External tools (assemblers, emulators, etc.) install into `tools/`, which is gitignored. Add them via `scripts/install-tools.sh` (pinned versions and SHA-256), never system-wide.
- Everything must work on Windows, macOS, and Linux: code, scripts, and tests. Scripts are bash (Git Bash on Windows). CI (`.github/workflows/ci.yml`) runs all three.
- Finish everything. No partial features, no known gaps, no "deferred" or "left for later", no bugs left behind. If a task exposes a gap or bug anywhere, even outside the task, fix it in the same session. Never end a report with a list of open problems.
- Hunt for bugs constantly: review every new or touched piece of code for edge cases and interactions with existing features, and add a test that would catch each bug found.
- Search code with CodeGraph first (`codegraph_explore` MCP tool, or `codegraph explore "<query>"`); fall back to grep/Read only when it misses.

## Project specs

- No LLVM, no external assembler or C compiler in the pipeline: the compiler emits machine code itself. External tools are for testing only.
- Sprocket has no undefined behavior: integer overflow wraps, uninitialized variables are errors, narrowing needs a cast.
- No heap, no recursion by default: locals live at static addresses, frames overlaid by call graph.
- Optimizations must never change observable behavior.
- Keep dependencies minimal and pinned.
- Current milestone: 8 (advanced optimization: profile-guided optimization, hot and cold layout, bank-aware clustering, superoptimizer).

## Syntax decisions (not in PROJECT.md)

- Assignment, compound assignment, and `x++`/`x--` are statements, not expressions. No prefix `++`.
- `.` reaches through pointers; `->` is a parse error with a hint.
- C-style casts `(T)x` only for built-in scalar types (`u8 i8 u16 i16 bool fixI_F`).
- A statement starting `T x` or `T* x` is a declaration.
- Arrays use C declarators: `u8 grid[4][8];`. Initializer lists `{1, 2}` only after `=` (in a declaration or a plain assignment). A declaration initialized with a list or string may leave out the first length: `u8 a[] = {1, 2};`.
- A parameter `T name[]` (optionally `const` and/or `io`) is a slice: a 4-byte aggregate of start address and `u16` length. Arrays convert to it implicitly (mutable slices need a mutable array). `.len` works on arrays (constant), pointers to arrays, and slices. Slices can only be indexed, measured, and passed on.
- `switch` cases: `case A, B:` and `default:`; no fallthrough.
- `struct`/`enum` closing `}` takes an optional `;`.
- Enum variants are written `Dir.Up`. Enums are stored as `u8`; values must fit.
- `fixI_F` is signed; `I` counts the sign bit, `I + F` is 8 or 16.
- Conditions must be `bool`. Integer literals are untyped and must fit the type they meet.
- Implicit conversions only widen: `u8`→`u16`/`i16`, `i8`→`i16`. Mixed `u8`/`i8` operands meet at `i16`.
- Arithmetic happens in the operands' common type, or in the expected type (initializer, assignment target, argument, return) when operands widen to it. It wraps.
- Global initializers must be constant. Globals without one start zeroed, so pointer globals need one. `&g`, `&g.f` and `&g[3]` of a non-`const` global are constants.
- Enum values may use the variants above them: `B = (u8)E.A + 1`.
- Locals must be definitely assigned before use. Writing an element or field of an unassigned local counts as a use. `&x` (or `&x.f`, `&x[i]`) on a possibly unassigned local zeroes it at its declaration instead (not for types with no zero value).
- Decimal literals cannot have leading zeros (`010` is an error, not octal).
- Nesting deeper than 128 levels (statements, expressions, operator chains, types) is an error, so no input can overflow the compiler's stack.
- An untyped literal whose value is not constant (`c ? 1 : 2`, `1 << n`) takes the expected type, or is an error without one.
- `= {}` zero-fills an array or struct (not one containing pointers or enums without a 0 variant). Otherwise initializer lists give every element or field.
- `oam_dma(&g)` (built-in): `g` a work-RAM global of at least 160 bytes, placed at a multiple of 256. Codegen copies an 8-byte routine to HRAM at startup; outside handlers it runs with `di` and restores interrupts from an HRAM shadow of IME kept by `enable_interrupts`/`disable_interrupts`.
- `T name at(addr);` places a global in VRAM, cartridge RAM, OAM, IO or IE (not WRAM/HRAM). No initializer, not `const`, only types where every bit pattern is valid. Every access to it is observable: one access per source access, in order, never removed.
- `&` of an `at` global (or a field or element of one) is an `io T*`. Accesses through `io` pointers are observable like `at` accesses. `T*` converts implicitly to `io T*`, never back, and only at the top level.
- Pointers cannot outlive locals (`escape` pass): a function cannot return a pointer that may point to its own locals. Storing a pointer in a global or through a pointer requires one that points only to globals; pointers from parameters may point to a caller's locals.
- Types may carry array dimensions before `*`: `u8[3]* p` points to a `u8[3]`, and `io u8[32][32]* map` points to a hardware `u8 m[32][32]`. A statement shaped `a[i] * b ...` therefore reads as a declaration.
- Evaluation is left to right: operands, arguments, then an assignment's target before its value.
- `x / 0` is all ones and `x % 0` is `x`. Signed division truncates toward zero. Shift amounts are read as unsigned; shifting by the width or more gives 0 (or all sign bits for signed `>>`).
- Fixed-point `*` and `/` keep full precision, then round down (`*`) or toward zero (`/`), then wrap.
- An out-of-bounds array index traps.
- `bits Name: u8 { bool a; Mode m : 2; readonly u8 n : 3; u8 _ : 2; }` packs fields from bit 0 up into a `u8` or `u16`; widths must add up exactly. Fields are `bool`, `u8`/`u16` with a width, or an enum with a variant for every value of its width. `readonly`/`writeonly` are enforced. Setting one field is one read and one write of the whole value, and an error if the type has write-only fields. `x = { .a = true };` sets the whole value, omitted fields 0. A constant too wide for a field is an error; a run-time value wraps to the width.
- Attributes are keywords before an item (after `public`, any order): `interrupt(x)`, and `inline noinline hot cold optimize(size|speed)` on functions, `fast_ram` on non-`const`, non-`at` globals (high RAM, every level; 99 bytes at `0xFF9C`). Function attributes guide `-O2` and above only. `cycles(n)` and `bytes(n)` (contextual: `cycles`/`bytes` before `(` at an item's start) are budgets checked at every level against the compiled code (`budget`; M-cycles, handlers include dispatch and entry). `bank(n)` (contextual too, 0-511) on functions and `const` globals; a `bank(n)` function is never inlined into another bank.
- `sram` globals (every-bit-pattern-valid types, at most `SAVE_MAX` bytes, not `const`/`at`/`fast_ram`, not `oam_dma` sources) live together in WRAM; startup loads the newest valid save copy, built-in `save()` (not in handlers) writes the older of two copies at `0xA000`/`0xB000` (`save` module: format, `Layout`). Cartridge-RAM `at` globals turn cartridge RAM on at startup and must not overlap the copies.

## Layout

- `src/main.rs`: `sprk` CLI entry.
- `src/lib.rs`: compiler library; one module per pipeline stage, plus `diag` (shared diagnostics).
- Front end: `lexer` → `parser` builds the lossless `syntax` tree (all tokens and trivia; formatter and LSP use it) → `lower` turns it into the `ast` for sema. There is one parser; grammar changes touch `parser` and `lower`. The tree must always round-trip to the exact source, even for broken input.
- `build` turns sema's `Program` plus the AST into the mid-level `ir`: per-function CFGs over 8- and 16-bit virtual registers (not SSA). Scalar locals are registers; aggregates and address-taken locals get static frame slots. `interp` runs the IR and is the reference for what compiled code must do, including the order of hardware accesses.
- `load` reads the root file, its imports (paths relative to the importer), and the files asset calls name (`tiles`, `tileset`, `tilemap`, `song`, `animation`; `asset` converts PNGs via `png`/`zlib` and Tiled maps via `xml`, Aseprite animation tags via `json`; `song` reads hUGETracker `.uge` files and packs them for `std/sound.spk`) → `sema` checks all files together, then runs `escape`. Diagnostics carry a file index.
- Imports bring in the imported file's `public` items, not transitively. A file's own items shadow imports; a name imported from two files is an error only when used.
- `codegen` turns the IR into a ROM, `link` lays out sections and resolves labels, `cartridge` picks the controller (none, MBC1 up to 512 KiB, MBC5 beyond; MBC3 on request) and writes and verifies headers. Code is emitted with `Item::Piece` markers; if it fits 32 KiB without `bank(n)` it is linked flat, otherwise `bank` places functions and data: a context-sensitive pointer analysis (contexts = mapped bank) decides which bank each piece of read-only data can live in, handlers and their callees stay in bank 0, shared functions and functions given read-only data addresses go to bank 0, and *data calls* (banked code calling bank 0 with read-only data addresses) may map another bank through a trampoline. Trampolines (`name_bankN`) jump to `bank_call`, which keeps the mapped bank in HRAM `BANK_NOW` (nine bits when over 256 banks). If banking fails at `-O2`+, compile retries keeping calls to data routines. Debug addresses are `Far` (`bank << 16 | addr`; `Gameboy::far`, `peek_far`). `Options::spread` (tests) gives each function its own bank, at disjoint addresses so the interpreter holds the whole ROM. `-O0` (default) gives every virtual register its own RAM bytes. `-O1` runs `opt` (constant folding along feasible edges, power-of-two strength reduction, loads of constant data, dead code, CFG cleanup), `regalloc` (homes in `B`-`E`/`BC`/`DE` or shared frame bytes; `A` and `HL` stay scratch; registers live across calls and runtime routines go to memory), fuses compare-and-branch (reusing `Z` from an 8-bit ALU result), lays blocks out for fallthrough, drops functions `main` never reaches and unused constant data, then `peephole` and `jr` relaxation. Statements carry `ir::Inst::Pos` markers (no effect; passes look through them, marker-only blocks count as empty) that become `Item::Loc`, giving `Rom.debug` (`DebugMap`: line table, code ranges, symbols, loop bounds, `-O0` variable addresses) and `Options::listing`.
- `-O2`, `-Os`, `-Oz`, `-Ocycles` (`OptLevel::full`) add, per function aim (`opt::Aim` from level and `FnHints`): `inline` (bottom-up, `cost` model), multiplications by constants as shifts and adds, `range` (circular intervals; decides comparisons and bounds checks), `narrow` (16-bit registers that fit in a byte), `loops` (peeling-based unrolling, invariant hoisting, count-down counters, rotation), byte compares, then in codegen `plan_hram` (busiest globals and register frames into high RAM) and, at `-Oz`, `outline` (repeated instruction runs become shared subroutines). Passes write `opt::Report` notes; `Rom` carries the report and `Usage` (`sprk build --report`, `sprk size`). Frames overlap by call graph (`ir::Module::frame_offsets`). Multiply, divide and run-time shifts call 32-bit runtime routines in high RAM scratch (`build` scales array indexes by element sizes with up to four set bits using shifts and adds, so indexing usually avoids them). `sm83` encodes instructions (checked against `rgbasm`).
- `main` takes no parameters and returns `void` or a scalar; after it returns the CPU idles. A trap also idles. `Options::test_dump` builds a cartridge with 32 KiB of battery RAM whose exit saves WRAM, VRAM, OAM, IO and the result to RAM banks 1-3 (`codegen::Dump`; bank 0 holds the program's save).
- `tests/emulator.rs` runs test ROMs in the built-in emulator at every level and in mGBA at `-O0` and `-O2` (audio/video sync off; Linux under `xvfb-run`), and checks result, globals and hardware state against `interp` on the unoptimized IR, laid out like the ROM (`Interp::with_layout`).
- `emu` is the built-in DMG emulator: `cpu` (SM83; every memory access is one machine cycle through `bus`), `bus` (memory map, serial, joypad, OAM DMA), `apu` (four channels with DMG quirks, frame sequencer on `DIV` bit 4, optional resampled stereo output), `ppu` (mode timing, whole lines drawn at the end of mode 3), `timer`, `cart` (plain, MBC1, MBC5). No boot ROM: it starts in the post-boot state. `src/window.rs` (binary only) is `sprk run`: minifb, paced to 59.7 fps; `src/audio.rs` plays the APU's samples through cpal, nudging the sample rate to keep a short queue. `tests/accuracy.rs` runs Blargg `cpu_instrs`, `instr_timing`, `mem_timing` (verdict over serial), `dmg_sound` (verdict in cartridge RAM) and `dmg-acid2` (pixel match against the reference PNG).
- `manifest` reads `sprocket.toml` beside the root file (title, mbc, battery, japan, version, opt, label, main) for every command that builds; `pack` has `sprk pack`'s info card, bank warnings, verification (header plus an emulator smoke test), and SVG label.
- Tooling: `fmt` (formatter: keeps line breaks and comments, checks it keeps every token), `debug` (`Info`: lines, functions, variables, watch expressions), `timing` (static cycle bounds from ROM bytes; loop bounds from `loops::bounds`), `budget`, `profile`, `inspect` (pictures of VRAM, OAM, registers), `debugger` (breakpoints, stepping, shadow call stack), `ide` (analysis for the editor over sema's `Program.index`). Binary-only: `repl` (`sprk debug`), `dap`, `lsp`. `editors/vscode` is the VS Code extension (`tests/editor.rs` keeps it in step).
- `std/`: the standard library, written in Sprocket and built into the binary (`src/stdlib.rs`); `import "std/x.spk"` reads it, and its files import each other relatively. `std/gb.spk` is the hardware module.
- `bench/`: benchmark programs and `baseline.json`; `bench` measures them at every level in `emu` (`sprk bench --check` in CI, `--save` to accept a change).
- `examples/`: programs. `tests/examples.rs` plays each one in `emu` at both levels and checks the screen; every example needs a test there. `docs/` is the static documentation website (deployed by `.github/workflows/pages.yml`); its `<code class="program">` blocks must compile, be formatted, and keep their budgets (tested).
- `scripts/install-tools.sh`: installs `tools/rgbds` (reference assembler and `rgbfix` header check), `tools/mgba` (external emulator: `mgba-sdl.exe` on Windows, `mGBA.app` on macOS, the AppImage extracted to `app/AppRun` on Linux), and `tools/test-roms` (accuracy ROMs).

## Commands

- `cargo build`, `cargo test`, `cargo clippy -- -D warnings`, `cargo fmt`
- `sprk build file.spk [-o out.gb] [-O0|-O1|-O2|-Os|-Oz|-Ocycles] [--report] [--mbc=...]`, `sprk pack file.spk|dir [--verify] [--label out.svg]`, `sprk run file.spk|file.gb [-O...]`, `sprk size file.spk [-O...]`, `sprk bench [--check|--save]`, `sprk fmt [--check] paths`, `sprk disasm`, `sprk profile [--frames N]`, `sprk debug [--headless]`, `sprk lsp`, `sprk dap`; `--max-rom/ram/hram=N` limits
- `bash scripts/install-tools.sh` (needed by `cargo test`; Linux also needs Xvfb and the libraries listed in CI)
- `SPRK_FUZZ_SEEDS=N cargo test --release --test fuzz` runs a longer fuzz campaign. `SPRK_EMU_FUZZ=N cargo test --release --test emulator random` runs N random programs in mGBA and the built-in emulator against the interpreter. `SPRK_SHOTS=dir cargo test --test examples` saves example screens as PNGs. `SPRK_OPT_FUZZ=N cargo test --release --test emulator optimize_like` checks N random programs' optimized IR against the original in the interpreter.
