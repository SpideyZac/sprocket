//! `sprk run`: the built-in emulator in a window with sound, paced to the Game Boy's frame
//! rate.

use std::path::Path;
use std::time::{Duration, Instant};

use minifb::{Key, Scale, ScaleMode, Window, WindowOptions};
use sprk::emu::{CLOCK_HZ, FRAME_CYCLES, Gameboy, HEIGHT, WIDTH, button};

/// Shades 0 (lightest) to 3 as RGB.
const PALETTE: [u32; 4] = [0xE0F8D0, 0x88C070, 0x346856, 0x081820];

pub const CONTROLS: &str =
    "controls: arrows = d-pad, X = A, Z = B, Enter = start, Backspace = select, Esc = quit";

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
    /// Runs the machine for about a frame.
    fn advance(&mut self, gb: &mut Gameboy) {
        gb.run_frame();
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
pub struct Plain;

impl Hooks for Plain {}

/// Runs `gb` until the window closes or `hooks` is done. Battery-backed cartridge RAM is loaded
/// from and saved to `save`.
pub fn run(
    title: &str,
    gb: &mut Gameboy,
    save: &Path,
    hooks: &mut dyn Hooks,
) -> Result<(), String> {
    let battery = gb.bus.cart.battery();
    if battery
        && let Ok(data) = std::fs::read(save)
        && let Err(e) = gb.bus.cart.load_ram(&data)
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
            gb.bus.apu.set_sample_rate(a.push(&[]));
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
    while window.is_open() && !window.is_key_down(Key::Escape) && !hooks.done() {
        let pressed = KEYS
            .iter()
            .filter(|(k, _)| window.is_key_down(*k))
            .fold(0, |b, (_, v)| b | v);
        gb.set_buttons(pressed);
        hooks.advance(gb);
        if second.elapsed() >= Duration::from_secs(1) {
            second = Instant::now();
            if let Some(s) = hooks.status() {
                window.set_title(&format!("{title}: {s}"));
            }
        }
        if let Some(a) = &audio {
            let rate = a.push(&gb.bus.apu.samples);
            gb.bus.apu.samples.clear();
            gb.bus.apu.set_sample_rate(rate);
        }
        for (p, &s) in pixels.iter_mut().zip(gb.screen()) {
            *p = PALETTE[usize::from(s)];
        }
        window
            .update_with_buffer(&pixels, WIDTH, HEIGHT)
            .map_err(|e| format!("cannot draw: {e}"))?;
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
        std::fs::write(save, gb.bus.cart.ram())
            .map_err(|e| format!("cannot write {}: {e}", save.display()))?;
    }
    Ok(())
}
