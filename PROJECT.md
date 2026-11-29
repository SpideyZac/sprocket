# Sprocket: A Production-Grade Game Boy Compiler in Rust

**Spec version:** 0.3 (draft)
**Target:** Original Game Boy (DMG, Sharp SM83 CPU)
**Implementation language:** Rust
**Source language:** Sprocket, a C-style language

---

## Table of Contents

1. [Summary](#1-summary)
2. [Goals and non-goals](#2-goals-and-non-goals)
3. [Optimization goals](#3-optimization-goals)
4. [The language](#4-the-language)
5. [Compiler architecture](#5-compiler-architecture)
6. [Optimization pipeline in detail](#6-optimization-pipeline-in-detail)
7. [Asset pipeline](#7-asset-pipeline)
8. [Tooling](#8-tooling)
9. [Emulator integration](#9-emulator-integration)
10. [Cartridge export and hardware](#10-cartridge-export-and-hardware)
11. [Quality and production practices](#11-quality-and-production-practices)
12. [Standard library](#12-standard-library)
13. [Milestones](#13-milestones)
14. [Success criteria for 1.0](#14-success-criteria-for-10)
15. [Main risks](#15-main-risks)

---

## 1. Summary

**Sprocket** is a small, statically typed, C-style language and a complete toolchain that compiles it to real Game Boy ROMs. It has its own compiler middle and back end (no LLVM, no assembler or C compiler underneath), an embedded emulator with a visual debugger, and a packager that produces cartridge-ready ROMs.

The goal is for someone who knows basic C to write a game, run it in an emulator with real tooling, and put it on an actual Game Boy. The generated code should be fast and small enough that the language is a credible alternative to hand-written assembly for most of a game.

The compiler and tools are written in Rust. The language Sprocket compiles is C-like.

**Scope:** the original Game Boy (DMG) only. Game Boy Color support is planned after 1.0. No other consoles or CPU backends are in scope.

---

## 2. Goals and non-goals

### Goals

- **Familiar language.** Looks and feels like simple C, with a few modern safety features, mapping predictably onto 8-bit hardware.
- **Excellent generated code.** A hand-built compiler with its own IR, an SM83-specific optimizer, and a register allocator, with measurable targets for size, speed, and RAM (see section 3).
- **Game development as a first-class concern.** Tiles, sprites, maps, interrupts, banking, and save data are built into the language and toolchain.
- **One tool.** A single `sprk` binary covering build, run, test, debug, profile, format, language server, and packaging.
- **Real hardware output.** ROMs that work on emulators, flash cartridges, and real consoles.
- **Visible performance.** Cycle counts, size, and RAM usage are visible at compile time, in the editor, and in the profiler, so developers can reason about performance without guessing.
- **Trustworthy correctness.** Optimizations never change program behavior. This is enforced through differential testing and fuzzing.
- **Production practices.** Deterministic builds, versioned diagnostics, fuzzing, CI, semantic versioning, and documentation.
- **Fast compiler.** Full builds of typical games finish in well under a second, and incremental builds feel instant.
- **Welcoming to newcomers.** Clear error messages, a hardware primer, and a tutorial that takes someone from install to a running game quickly.

### Non-goals

- Compatibility with real C. Sprocket is C-style, not C: no preprocessor, no header files, no undefined behavior.
- Garbage collection, a heap, or dynamic dispatch. The hardware has 8 KB of work RAM.
- Pointer arithmetic and unrestricted pointers.
- Other consoles or CPU backends.
- Cycle-exact reproduction of every hardware quirk in the built-in emulator. It targets "correct for well-behaved games and the standard accuracy test ROMs."

---

## 3. Optimization goals

Optimization is a headline goal of the project, not an afterthought. The compiler is designed around the idea that on an 8-bit CPU with 8 KB of RAM and a 4 MHz clock, every byte and every cycle matters.

### 3.1 What we optimize for

| Dimension | Why it matters on Game Boy | Primary techniques |
|---|---|---|
| **ROM size** | Fewer banks, cheaper cartridges, less bank switching | Inlining by cost model, dead code and dead data elimination, function merging, tile deduplication, compressed assets, shared tail code |
| **Execution speed (cycles)** | Frame budget is about 70,224 cycles, and vblank work is limited to about 1,140 | Instruction selection, register allocation, loop transforms, strength reduction, inlining, hot-path placement in fast memory |
| **RAM usage** | Only 8 KB of work RAM and 127 bytes of high RAM | Static frame overlay, variable lifetime analysis, range-based type narrowing, packing of booleans and small fields |
| **Bank-switch overhead** | Cross-bank calls cost cycles and complicate code | Call-graph clustering, hot-pair co-location, trampoline minimization |
| **Compile time** | Fast iteration keeps developers productive | Incremental compilation, parallel passes, cached asset conversion |

### 3.2 Optimization levels

| Flag | Meaning |
|---|---|
| `-O0` | No optimization. Fastest compile, most debuggable. Default for `sprk build` in dev mode. |
| `-O1` | Cheap local optimizations (folding, dead code, peephole). |
| `-O2` | Full speed-oriented pipeline. Default for release. |
| `-Os` | Size-oriented: prefers smaller code over faster code when they conflict. |
| `-Oz` | Aggressive size reduction, accepting meaningful slowdowns (for projects at the ROM limit). |
| `-Ocycles` | Speed-oriented beyond `-O2`, willing to spend ROM and RAM to save cycles. |

Individual functions can override the global setting with attributes such as `optimize(size)`, `optimize(speed)`, or `hot` and `cold` hints. A vblank handler can be pinned to speed while menu code is pinned to size.

### 3.3 Measurable targets

These are tracked on a published benchmark suite and checked in CI, so regressions fail the build.

- **Code size:** at `-Os`, within 15% of expert hand-written assembly on the benchmark suite, and at least 25% smaller than a typical C compiler for the same CPU on the same logic.
- **Speed:** at `-O2`, within 1.5x of hand-written assembly on hot loops (sprite updates, collision, scrolling), and faster than a typical C compiler for the same CPU on the whole suite.
- **RAM:** static frame overlay reduces total variable RAM by at least 30% on the sample games compared with naive per-function allocation.
- **Compile time:** a clean build of a 5,000-line game in under one second on a typical laptop, and incremental rebuilds under 100 milliseconds.
- **Correctness:** zero known miscompilations at release, with every fixed miscompilation turned into a permanent regression test.

### 3.4 Optimization is visible and controllable

- `sprk size` reports ROM, RAM, and tile usage by function, module, and bank.
- `sprk build --report` produces an **optimization report** listing what was inlined, what was removed, which loops were transformed, which checks were eliminated, and why an expected optimization was *not* applied.
- **Cycle budgets** let a developer assert limits (for example, "this vblank handler must fit in 1,100 cycles"), and the compiler fails the build if a provable or probable violation is found.
- **Size budgets** do the same for ROM banks and RAM regions.
- **Hover costs** in the editor show the cycle and byte cost of each function and line.
- **Profile-guided optimization:** the emulator can record a run, and `sprk build --profile run.prof` uses real execution counts to guide inlining, hot and cold block placement, and register allocation priorities.
- **Superoptimizer mode (experimental):** an offline search that finds provably shortest or fastest instruction sequences for small, frequently used patterns, then adds them to the peephole table.
- **Optimization bisecting:** `sprk build --opt-bisect=N` enables only the first N optimization decisions, so a miscompilation or surprising result can be isolated to a single transformation.

### 3.5 Optimization and correctness together

- Every optimization pass has a stated invariant and is covered by unit tests.
- A **reference interpreter** for the mid-level IR runs the same programs as the compiled ROM, and the toolchain checks that outputs match at every optimization level.
- **Translation validation (stretch):** for selected passes, the compiler checks after the fact that the transformed IR is equivalent to the original on a set of inputs.
- Randomly generated programs run through all optimization levels continuously, and any disagreement is a compiler bug.

---

## 4. The language

Sprocket uses C syntax: curly braces, semicolons, `type name` declarations, and familiar operators. It stays deliberately small.

- **Types:** `u8`, `i8`, `u16`, `i16`, `bool`, fixed-point types (for example `fix8_8`) for smooth movement, fixed-size arrays, `struct`, and `enum`. Tagged unions are available for the rare case where an enum needs data.
- **Familiar declarations:** `u8 lives = 3;`, `const u8 MAX_ENEMIES = 8;`, and `struct Player { u8 x; u8 y; i8 vx; }`.
- **Pointers, made safe:** pointers exist but are simple. They can be passed, dereferenced, and compared, but there is no pointer arithmetic. Indexing uses arrays and slices. Array accesses are bounds-checked in debug builds, and in release builds the compiler removes checks it can prove unnecessary.
- **No undefined behavior:** integer overflow wraps (and is documented), uninitialized variables are a compile error, and implicit narrowing conversions require a cast. Defined behavior gives the optimizer clear rules to work with and keeps the differential testing sound.
- **Memory model:** no heap and no recursion by default. Because of this, every function's locals can live at fixed addresses, which suits the SM83 far better than stack-relative addressing. The compiler overlays the frames of functions that can never be active at the same time.
- **Control flow:** `if`, `else`, `while`, `for`, `do while`, `switch` (no silent fallthrough, exhaustive over enums), `break`, `continue`, and `return`.
- **Modules instead of headers:** each file is a module. `import "player.spk";` brings in another file, and `public` marks what other modules can see. No preprocessor and no include guards.
- **Compile-time evaluation:** `const` functions and tables, so lookup tables (sine, easing curves, collision masks) are computed at build time and baked into ROM.
- **Optimization attributes:** `inline`, `noinline`, `hot`, `cold`, `optimize(size)`, `optimize(speed)`, `cycles(max)` and `bytes(max)` budgets, and `fast_ram` to request high-RAM placement for a variable.
- **Hardware as language features:**
  - `interrupt` handlers (vblank, stat, timer, serial, joypad) with automatic save and restore of only the registers they use.
  - `bank(n)` attributes or automatic bank placement, where cross-bank calls compile to generated trampolines.
  - `sram` variables for battery-backed save data, with an automatic checksum wrapper.
  - Typed access to hardware registers, so writing an invalid value to a register is a compile error.
  - `asm { }` blocks with typed inputs and outputs for the rare hand-tuned routine.
- **Asset literals:** `tiles("hero.png")`, `tilemap("level1.tmx")`, and `palette(...)` are language-level expressions checked and converted at compile time.

A game loop looks like this:

```c
import "player.spk";

void main() {
    Player player = player_new(80, 72);
    while (true) {
        wait_vblank();
        u8 pad = joypad_read();
        player_update(&player, pad);
        sprite_draw(player_sprite(&player), player.x, player.y);
    }
}
```

---

## 5. Compiler architecture

The compiler is a classic multi-stage pipeline written entirely in Rust, with no external compiler framework. A C-style grammar keeps the front end simple, which leaves more effort for the back end where the project's value is.

1. **Lexer and parser:** hand-written recursive descent producing a lossless syntax tree that keeps comments and whitespace, so the formatter and language server share one parser. The grammar avoids C's classic ambiguities (no typedef-dependent parsing, no declaration-versus-expression guessing), and the parser recovers from errors so one typo doesn't hide every other diagnostic.
2. **Semantic analysis:** name resolution, type checking, switch exhaustiveness checking, definite-assignment checking, value-range analysis, and const evaluation, with source-spanned diagnostics.
3. **High-level IR:** a typed, desugared form where loops are normalized and switches are lowered to jump tables or decision trees.
4. **Mid-level IR (the core of the project):** a custom control-flow-graph IR in three-address form with virtual registers of 8-bit and 16-bit classes, designed for this CPU class instead of being a general-purpose IR. Most machine-independent optimization happens here (see section 6).
5. **SM83 instruction selection:** pattern-based lowering that knows the quirks of the CPU, including the accumulator's special role, the `HL` memory-pointer pair, cheap `ldh` access to high RAM, and the lack of 16-bit arithmetic beyond a few operations.
6. **Register allocation:** a custom allocator that understands the SM83's irregular register set (`A`, `B`/`C`, `D`/`E`, `H`/`L`, and pairs), preferring to keep hot values in registers and spilling to high RAM before regular RAM.
7. **Static frame allocation:** computes the call graph, overlays locals of mutually exclusive functions, and places the hottest variables in high RAM.
8. **Peephole pass:** a final cleanup over emitted instructions using a table of known-good rewrites, extended over time by the superoptimizer.
9. **Linker and bank packer:** places code and data into ROM banks, minimizes cross-bank calls by clustering related functions, generates trampolines, and chooses the memory bank controller.
10. **Encoder:** emits machine code directly and produces the ROM image, so no external assembler is involved.

**Compiler outputs:** the ROM, a human-readable assembly listing, a symbol file, a memory map, an optimization report, and debug information (source line mappings, variable locations, and function boundaries).

**Static cost model:** the compiler knows the cycle count and byte size of every instruction, so it can report per-function and per-block costs. Functions can carry budget annotations, such as a vblank handler limited to the roughly 1,140 machine cycles available during vertical blanking. A handler that provably or probably exceeds its budget produces a warning or error, which makes the notoriously fiddly timing of Game Boy development visible at compile time.

**Incremental compilation:** the compiler caches parsed modules, type information, IR, and converted assets, keyed by content hash. Only what changed is recompiled, and independent passes run in parallel.

---

## 6. Optimization pipeline in detail

### 6.1 Machine-independent passes (mid-level IR)

- Constant folding and propagation
- Copy propagation and common subexpression elimination
- Dead code, dead store, and dead data elimination
- Unreachable code removal and function-level garbage collection of unused symbols
- **Value-range analysis**, feeding bounds-check elimination and 16-to-8-bit narrowing
- Inlining guided by the size and cycle cost model, with different thresholds per optimization level
- Strength reduction (multiplies and divides by constants become shifts, adds, and lookup tables)
- **Loop optimizations:** loop-invariant code motion, induction variable simplification, counting down so loops can use `dec` and `jr nz`, and unrolling when the cycle savings justify the bytes
- Tail-call optimization, which is safe and valuable given the static frame model
- Branch simplification and jump threading
- Merging of identical functions and identical constant data
- Switch lowering selection (jump table versus comparison chain) chosen by cost

### 6.2 SM83-specific passes

- **Instruction selection by cost:** multiple candidate sequences are scored by cycles, bytes, or a blend, depending on the optimization level.
- **Accumulator-aware scheduling:** reorders independent operations to reduce moves through `A`.
- **Register allocation:** graph-coloring or linear-scan with SM83 constraints, pair coalescing for 16-bit values, and spill placement guided by loop depth and profile data.
- **High-RAM placement:** hot variables are assigned to the cheaper `ldh` addressing range, ranked by static or profiled access counts.
- **Static frame overlay:** call-graph analysis finds mutually exclusive functions and shares RAM between their locals.
- **Variable packing:** booleans and small enums share bytes where the access cost is justified.
- **Flag reuse:** avoids redundant compares when a previous instruction already set the needed flags.
- **Peephole rewrites:** a table-driven pass, with entries generated by hand and by the offline superoptimizer.
- **Hot and cold layout:** frequently executed blocks are placed together, and rarely executed blocks (such as error paths) are moved out of the way to shorten jumps.
- **Bank-aware layout:** the packer clusters functions by call frequency so common calls stay within one bank.

### 6.3 Asset-level optimization

- Tile deduplication, including flipped variants
- Map compression with a bundled decompressor, chosen per asset by size versus decode cost
- Palette and shade reduction with warnings when the image loses information
- Audio data packing in the sound driver's native format

### 6.4 Governing principle

Optimizations are never allowed to change observable behavior. Because Sprocket has no undefined behavior, the optimizer has exact semantics to preserve, and the differential testing setup can prove it did.

---

## 7. Asset pipeline

Assets are processed by the compiler itself, so changing a PNG rebuilds only what depends on it.

- **Graphics:** PNG to 2-bit tile data with deduplication, palette validation, and clear errors for images that don't fit the hardware's four-shade limit.
- **Maps:** import from the Tiled map format, with automatic tile-budget checks.
- **Sprites and animation:** sprite sheets with named animation sequences compiled to compact tables.
- **Audio:** import from a common Game Boy tracker format and a bundled sound driver, with music and sound effects exposed as typed language calls.
- **Fonts and text:** font tiles from images and string literals compiled to tile indices.
- **Budget reports:** `sprk size` shows tile usage, ROM usage per bank, RAM usage, and what would not fit.
- **Caching:** converted assets are cached by content hash and shared across builds.

---

## 8. Tooling

Everything ships as one binary named `sprk`, configured by a project manifest.

| Command | What it does |
|---|---|
| `sprk new` | Create a project from a template (platformer, top-down, puzzle) |
| `sprk build` | Compile to a ROM with debug info, in dev or release mode |
| `sprk check` | Fast type-check with no code generation |
| `sprk run` | Build and launch in the built-in emulator |
| `sprk test` | Run unit tests and screenshot tests headlessly |
| `sprk debug` | Build and open the debugger |
| `sprk profile` | Run the game, record execution counts, and show a cycle heat map |
| `sprk size` | ROM, RAM, tile, and cycle budget report |
| `sprk bench` | Run the benchmark suite and compare against a saved baseline |
| `sprk fmt` | Format source code |
| `sprk disasm` | Inspect compiled output alongside source |
| `sprk pack` | Produce a cartridge-ready ROM (see section 10) |
| `sprk flash` | Write to a supported cartridge writer (optional) |
| `sprk lsp` | Start the language server |
| `sprk doc` | Generate documentation from doc comments |

### Editor support

- A **language server** providing diagnostics, go-to-definition, hover with inferred types and cycle and byte costs, rename, completion, and inlay hints. A VS Code extension is the reference client.
- A **formatter** with one canonical style and no configuration.
- A **debug adapter** so any compatible editor can set breakpoints and step through Sprocket source on the emulator.

### Diagnostics

- Compiler errors in the style of the best modern compilers: source snippets, underlines, explanations, and suggested fixes. They also catch the classic C mistakes explicitly, such as `=` in a condition, a missing `break`, or an implicit narrowing.
- **Performance diagnostics** (lints) flag costly patterns, such as a 16-bit loop counter that could be 8 bits or a hot function stuck in a far bank.
- Every error and warning has a stable code and a documentation page.

---

## 9. Emulator integration

A reference emulator is built into the toolchain, because tight integration is what makes the whole system feel professional. It sits behind a backend interface, so the toolchain doesn't depend on one specific core.

### Built-in emulator

- A DMG emulator in Rust covering the CPU, timers, interrupts, PPU, joypad, basic audio, memory bank controllers, and battery saves.
- Deterministic, so the same inputs always produce the same frames. This is essential for testing and profiling.
- Validated against community accuracy test ROMs for CPU instructions, timing, and interrupts, with the pass list published in the repository.
- Runs in a window with audio and keyboard or gamepad input.

### Developer features on top of the emulator

- **Source-level debugging:** breakpoints, stepping, watch expressions, and call stacks in terms of Sprocket code, not raw addresses.
- **Visual inspectors:** live views of tile data, tile maps, sprite memory, palettes, and registers.
- **Cycle profiler:** a heat overlay showing where each frame's cycles go, mapped back to functions in the source, with a frame budget bar. Profiles feed back into the compiler for profile-guided optimization.
- **Save states and rewind** for debugging.
- **Hot reload:** rebuild on save and restart the ROM instantly, keeping battery-save data.
- **Input recording and replay,** which also feeds the test and profiling systems.

### Testing through the emulator

- Functions marked `test` run headlessly, reporting results through a debug port the emulator exposes.
- **Screenshot tests** compare rendered frames against approved reference images after scripted input.
- **Differential testing:** a reference interpreter for the mid-level IR runs the same programs as the compiled ROM in the emulator, at every optimization level, and any mismatch is a compiler bug. Randomly generated programs make this a continuous fuzzing setup.
- **Performance regression tests:** recorded input runs are replayed on each commit, and cycle counts are compared against baselines.

### Other emulators

- Symbol files are emitted in the formats commonly read by popular emulators (BGB, SameBoy, mGBA, Emulicious), so people can debug with whichever they prefer.
- `sprk run --emulator <name>` launches an installed external emulator with the right ROM and symbols.

---

## 10. Cartridge export and hardware

`sprk pack` turns a build into something that works on real hardware.

- **Valid ROM header:** title, Nintendo logo bytes, cartridge type, ROM and RAM size codes, region, and both checksums, all computed and verified automatically.
- **Automatic memory bank controller selection** based on ROM size and save needs (no controller, MBC1, MBC3, or MBC5), with an override.
- **Battery-backed save support** declared in the manifest and reflected in the header.
- **Size handling:** padding to a valid ROM size and warnings when a bank is nearly full. Because the optimizer can shrink ROMs, `sprk pack` also reports the smallest valid cartridge size that fits the game.
- **Output formats:** a standard ROM file for flash cartridges (copy it to the card and play) and for cartridge-writing hardware.
- **Verification step:** `sprk pack --verify` re-reads the output ROM, checks the header and checksums, and runs a smoke test in the emulator.
- **Cartridge writer support:** an optional `sprk flash` command targeting open-source cartridge writers, implemented only after testing on physical hardware.
- **Release extras:** a generated printable cartridge label and a ROM info card (title, size, banks, build hash) for sharing.

Release builds are **reproducible**: the same source and toolchain version produce a byte-identical ROM.

---

## 11. Quality and production practices

- Continuous integration on all major platforms, with builds, tests, linting, and formatting checks.
- **Test layers:** parser and type-checker unit tests, snapshot tests for diagnostics and generated assembly, emulator accuracy ROMs, screenshot tests, differential tests across optimization levels, and compiler fuzzing.
- **Performance tracking:** compile-time benchmarks, plus code-size, RAM, and cycle-count benchmarks on a suite of sample programs, so optimization regressions show up in pull requests with a clear before-and-after table.
- **Safety nets:** a fuzzing corpus that grows over time, and a policy that every reported miscompilation becomes a permanent test before it is fixed.
- **Semantic versioning,** a changelog, and a documented language stability policy.
- **Documentation:** a language guide (with a "Sprocket for C programmers" page listing the differences), a hardware primer for newcomers, an optimization guide explaining how to read reports and use budgets, a tutorial that builds a full game, and a reference for the standard library.
- **Example games:** a platformer, a puzzle game, and a top-down adventure, all of which double as integration tests and benchmarks.
- **Security and supply chain:** minimal dependencies, pinned and audited, with signed release binaries.
- **Distribution** as a single static binary, installable via a package manager or a prebuilt release.
- **Community readiness:** contribution guide, issue templates, a code of conduct, and a documented process for proposing language changes.

---

## 12. Standard library

A small, zero-overhead library covering joypad input, sprites and OAM management, background and window layers, scrolling, fixed-point math, random numbers, collision helpers, text rendering, timers, save data, and the sound driver. All of it is written in Sprocket itself, so it serves as both a toolkit and a compiler stress test. Library functions are tuned with the same optimization attributes available to users, and unused functions cost nothing in the final ROM.

---

## 13. Milestones

1. **Core compiler:** lexer, parser, type checker, mid-level IR, and a code generator that can run "hello world" and arithmetic. Output is checked in an external emulator.
2. **Real programs:** control flow, structs, enums, register allocation, static frame allocation, and the first optimizations (folding, dead code, peephole).
3. **Built-in emulator:** CPU, PPU, timers, and a window. Passes the CPU accuracy ROMs. `sprk run` works.
4. **Game features:** the asset pipeline, interrupts, sprites, the standard library, and sound.
5. **Optimizer build-out:** value-range analysis, inlining cost model, loop optimizations, high-RAM placement, frame overlay, optimization levels, reports, and the benchmark suite with CI tracking.
6. **Tooling:** formatter, language server, debugger, inspectors, profiler, and cycle and size budgets.
7. **Packaging and banking:** the linker, bank packing, memory bank controllers, saves, `sprk pack`, and verification on real hardware.
8. **Advanced optimization:** profile-guided optimization, hot and cold layout, bank-aware clustering, and the experimental superoptimizer.
9. **Hardening:** differential fuzzing across optimization levels, screenshot tests, documentation, example games, and the 1.0 release.

---

## 14. Success criteria for 1.0

- A complete playable game, written entirely in Sprocket, boots on at least one real Game Boy through a flash cartridge.
- The optimization targets in section 3.3 are met on the published benchmark suite, and the results are published openly.
- The built-in emulator passes the published accuracy suite subset.
- Differential testing across all optimization levels shows no known miscompilations.
- Reproducible builds are verified in CI.
- A newcomer who knows C can go from install to a running game in the emulator in under ten minutes by following the tutorial.

---

## 15. Main risks

- **Emulator scope creep:** mitigated by targeting "correct for real games and the standard accuracy tests" and keeping the backend interface so an external core can substitute.
- **Register allocation on the SM83:** its irregular registers make this hard, so start with a simple allocator and improve it against the benchmark suite.
- **Optimizer bugs:** aggressive optimization on an unusual CPU is a source of subtle miscompilations. Mitigated by differential testing, optimization bisecting, and the policy of turning every bug into a regression test.
- **Optimization versus debuggability:** heavily optimized code is harder to debug. Mitigated by keeping `-O0` as the dev default and by emitting accurate debug info at higher levels.
- **Bank trampolines and timing:** cross-bank calls cost cycles, so the packer's clustering heuristic and the cost reporting need early attention.
- **Real hardware differences:** emulators are forgiving, so testing on actual cartridges has to happen early rather than at the end.
- **C expectations:** people will assume real C behavior, so the "Sprocket for C programmers" guide and targeted diagnostics need to cover the differences from day one.
- **Scope:** this is a large project. If time is limited, the first cut line is advanced optimization (profile-guided and superoptimizer work), then the language server, then flash cartridge writer support.