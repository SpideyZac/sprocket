# Sprocket

A small C-style language and a Rust toolchain, `sprk`, that compiles straight to original Game Boy (DMG) ROMs: no assembler, no C compiler, no LLVM. One binary holds the compiler, six optimization levels, an accurate emulator, a debugger, a profiler, a formatter, a language server, tests with screenshots, and cartridge packaging.

```c
import "std/gb.spk";
import "std/input.spk";

u8 frames;

interrupt(vblank) void on_vblank() {
    frames++;
}

void main() {
    IE = { .vblank = true };
    enable_interrupts();
    while (true) {
        halt();
        pad_update();
        if ((pad_pressed & A) != 0) {
            SCX += 8;
        }
    }
}
```

## Start

```sh
cargo install --git https://github.com/SpideyZac/sprocket sprk   # or download a release
sprk new mygame
sprk run mygame
```

The documentation is at **https://spideyzac.github.io/sprocket/**, from [`docs/`](docs/): a [tutorial](docs/tutorial.html) that builds a whole game, the [language guide](docs/language.html), [Sprocket for C programmers](docs/c.html), a [hardware primer](docs/hardware.html), [optimizing](docs/optimizing.html), the [standard library](docs/library.html), and the [tools](docs/tools.html). Example programs and games are in [`examples/`](examples/).

## Real hardware

Sprocket has not been tried on a physical Game Boy or flash cartridge yet: the project has no hardware to test with. ROMs are verified against RGBDS's header checks and run in mGBA and the built-in emulator, but there is no `sprk flash`. If you run a Sprocket ROM on hardware, please open an issue to say how it went.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for building and testing the compiler and for proposing language changes, [CHANGELOG.md](CHANGELOG.md) for releases, and [PROJECT.md](PROJECT.md) for the full design.

## License

Apache-2.0. See [LICENSE](LICENSE).
