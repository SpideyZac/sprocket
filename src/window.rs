//! `sprk run`: the built-in emulator in a window with sound, paced to the Game Boy's frame
//! rate.

use std::path::Path;
use std::time::{Duration, Instant};

use minifb::{Key, KeyRepeat, Scale, ScaleMode, Window, WindowOptions};
use sprk::emu::{CLOCK_HZ, FRAME_CYCLES, Gameboy, HEIGHT, WIDTH, button};
use sprk::inspect::{self, View};

pub const CONTROLS: &str = "controls: arrows = d-pad, X = A, Z = B, Enter = start, \
    Backspace = select, Tab = inspector (1-5 pick a view), Esc = quit";

const KEYS: [(Key, u8); 9] = [
    (Key::Right, button::RIGHT),
    (Key::Left, button::LEFT),
    (Key::Up, button::UP),
    (Key::Down, button::DOWN),
    (Key::X, button::A),
    (Key::Z, button::B),
    (Key::Backspace, button::SELECT),
    (Key::RightShift, button::SELECT),
    (Key::Enter, button::START),
];

/// What a session in the window does each frame.
pub trait Hooks {
    fn machine(&mut self) -> &mut Gameboy;

    /// Runs the machine for about a frame.
    fn advance(&mut self) {
        self.machine().run_frame();
    }

    /// Text for the title bar, asked for once a second.
    fn status(&mut self) -> Option<String> {
        None
    }

    /// Whether the session is over.
    fn done(&mut self) -> bool {
        false
    }
}

/// Just runs the program.
pub struct Plain(pub Gameboy);

impl Hooks for Plain {
    fn machine(&mut self) -> &mut Gameboy {
        &mut self.0
    }
}

/// Runs `hooks`' machine until the window closes or `hooks` is done. Battery-backed cartridge RAM is loaded
/// from and saved to `save`.
pub fn run(title: &str, save: &Path, hooks: &mut dyn Hooks) -> Result<(), String> {
    let battery = hooks.machine().bus.cart.battery();
    if battery
        && let Ok(data) = std::fs::read(save)
        && let Err(e) = hooks.machine().bus.cart.load_ram(&data)
    {
        eprintln!("warning: {}: {e}; starting with empty RAM", save.display());
    }
    let mut window = Window::new(
        title,
        WIDTH,
        HEIGHT,
        WindowOptions {
            resize: true,
            scale: Scale::X4,
            scale_mode: ScaleMode::AspectRatioStretch,
            ..WindowOptions::default()
        },
    )
    .map_err(|e| format!("cannot open a window: {e}"))?;
    window.set_target_fps(0);
    let audio = match crate::audio::Audio::open() {
        Ok(a) => {
            hooks.machine().bus.apu.set_sample_rate(a.push(&[]));
            Some(a)
        }
        Err(e) => {
            eprintln!("warning: no sound: {e}");
            None
        }
    };
    let frame = Duration::from_nanos(FRAME_CYCLES * 1_000_000_000 / CLOCK_HZ);
    let mut pixels = vec![0u32; WIDTH * HEIGHT];
    let mut next = Instant::now();
    let mut second = Instant::now();
    let mut inspector: Option<Inspector> = None;
    while window.is_open() && !window.is_key_down(Key::Escape) && !hooks.done() {
        let pressed = KEYS
            .iter()
            .filter(|(k, _)| window.is_key_down(*k))
            .fold(0, |b, (_, v)| b | v);
        hooks.machine().set_buttons(pressed);
        hooks.advance();
        if second.elapsed() >= Duration::from_secs(1) {
            second = Instant::now();
            if let Some(s) = hooks.status() {
                window.set_title(&format!("{title}: {s}"));
            }
        }
        if let Some(a) = &audio {
            let rate = a.push(&hooks.machine().bus.apu.samples);
            hooks.machine().bus.apu.samples.clear();
            hooks.machine().bus.apu.set_sample_rate(rate);
        }
        for (p, &s) in pixels.iter_mut().zip(hooks.machine().screen()) {
            *p = inspect::PALETTE[usize::from(s)];
        }
        window
            .update_with_buffer(&pixels, WIDTH, HEIGHT)
            .map_err(|e| format!("cannot draw: {e}"))?;
        if window.is_key_pressed(Key::Tab, KeyRepeat::No) {
            inspector = match inspector {
                Some(_) => None,
                None => Some(Inspector::open()?),
            };
        }
        if let Some(ins) = &mut inspector {
            if ins.window.is_open() {
                ins.update(hooks.machine())?;
            } else {
                inspector = None;
            }
        }
        next += frame;
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        } else if now - next > frame * 4 {
            // Far behind (the window was dragged, or the host stalled): drop the backlog.
            next = now;
        }
    }
    if battery {
        std::fs::write(save, hooks.machine().bus.cart.ram())
            .map_err(|e| format!("cannot write {}: {e}", save.display()))?;
    }
    Ok(())
}

/// The second window: one inspector view at a time.
struct Inspector {
    window: Window,
    view: View,
}

impl Inspector {
    fn open() -> Result<Inspector, String> {
        let mut window = Window::new(
            "sprk inspector",
            inspect::SIZE,
            inspect::SIZE,
            WindowOptions {
                resize: true,
                scale: Scale::X2,
                scale_mode: ScaleMode::AspectRatioStretch,
                ..WindowOptions::default()
            },
        )
        .map_err(|e| format!("cannot open the inspector: {e}"))?;
        window.set_title(&format!("sprk inspector: {}", View::Tiles.name()));
        Ok(Inspector {
            window,
            view: View::Tiles,
        })
    }

    fn update(&mut self, gb: &Gameboy) -> Result<(), String> {
        const NUMBERS: [Key; 5] = [Key::Key1, Key::Key2, Key::Key3, Key::Key4, Key::Key5];
        for (key, view) in NUMBERS.iter().zip(View::ALL) {
            if self.window.is_key_pressed(*key, KeyRepeat::No) && self.view != view {
                self.view = view;
                self.window
                    .set_title(&format!("sprk inspector: {}", view.name()));
            }
        }
        let img = inspect::render(gb, self.view);
        self.window
            .update_with_buffer(&img.pixels, inspect::SIZE, inspect::SIZE)
            .map_err(|e| format!("cannot draw the inspector: {e}"))
    }
}
