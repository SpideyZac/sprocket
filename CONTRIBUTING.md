# Contributing

Thank you for helping. Bug reports, examples, documentation, and code are all welcome.

## Building and testing

You need a stable Rust toolchain and bash (Git Bash on Windows). On Linux, the emulator tests also need Xvfb and the libraries listed in `.github/workflows/ci.yml`.

```sh
bash scripts/install-tools.sh   # RGBDS, mGBA, and the accuracy test ROMs, into tools/
cargo test                      # everything, including both emulators
cargo clippy --all-targets -- -D warnings
cargo fmt
cargo run --release -- bench --check
```

`bench --check` fails when a change makes a benchmark's ROM, RAM, or cycles grow. If the growth is worth it, record the new numbers with `sprk bench --save` and commit `bench/baseline.json` with the change.

Longer campaigns, which CI also runs nightly:

```sh
SPRK_FUZZ_SEEDS=N cargo test --release --test fuzz                     # the front end
SPRK_EMU_FUZZ=N cargo test --release --test emulator random            # random programs in both emulators
SPRK_OPT_FUZZ=N cargo test --release --test emulator optimize_like     # optimized IR against the original
```

`SPRK_FUZZ_START=N` starts any of them from seed N.

## Changes

- Everything must work on Windows, macOS, and Linux; CI runs all three.
- Commit messages are short [Conventional Commits](https://www.conventionalcommits.org) one-liners: `fix: ...`, `feat: ...`, `docs: ...`.
- Add a test for every bug you fix. A miscompilation, where compiled code does something other than the language says, becomes a permanent regression test.
- Optimizations must never change what a program does. `interp` runs the IR and is the reference that compiled code is checked against.
- Keep dependencies few and pinned. External tools are for testing only, and install into `tools/` through `scripts/install-tools.sh` with pinned versions and checksums.
- User documentation is the site in `docs/`. Its programs are compiled by the tests.

`PROJECT.md` is the full design, and `CLAUDE.md` maps the source code.

## Proposing a language change

The language is stable within a major version (see the [stability policy](https://spideyzac.github.io/sprocket/language.html#stability)), so changes to syntax, meaning, or the standard library's public items start with a proposal, not a pull request.

1. Open an issue with the **Language proposal** template. Say what problem the change solves, show code before and after, and describe what it does to existing programs, generated code, and the tools (formatter, language server, debugger).
2. Discussion settles the design. A maintainer marks it accepted or declined, with the reasons.
3. An accepted proposal is implemented with tests and documentation, and listed in `CHANGELOG.md`. A change that would break programs waits for the next major version.

Fixes that make the compiler follow the documented rules do not need a proposal.
