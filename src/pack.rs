//! Packaging for cartridges: what `sprk pack` says about a ROM, the checks it runs on the file it
//! wrote, and the label it draws.

use std::fmt::Write;

use crate::cartridge::{self, Info, Mbc};
use crate::codegen::{Far, Rom};
use crate::emu::{FRAME_CYCLES, Gameboy};

/// Share of a bank in use from which `sprk pack` warns.
const NEARLY_FULL: u32 = 90;

/// The CRC-32 of the ROM, which identifies a build.
pub fn hash(bytes: &[u8]) -> u32 {
    crate::zlib::crc32(bytes)
}

/// The cartridge in words: `MBC1+RAM+BATTERY, 128 KiB ROM (8 banks), 8 KiB RAM`.
pub fn describe(info: &Info) -> String {
    let c = &info.cart;
    let mut kind = match c.mbc {
        Mbc::None => "no controller".to_string(),
        m => m.name().to_uppercase(),
    };
    if c.ram > 0 {
        kind.push_str("+RAM");
    }
    if c.battery {
        kind.push_str("+BATTERY");
    }
    let ram = match c.ram {
        0 => String::new(),
        r => format!(", {} KiB RAM", r / 1024),
    };
    format!("{kind}, {} KiB ROM ({} banks){ram}", c.banks * 16, c.banks)
}

/// The ROM info card: title, cartridge, use of each bank, checksums, and build hash.
pub fn card(rom: &Rom, info: &Info) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "Title      {}", info.title);
    let _ = writeln!(out, "Cartridge  {}", describe(info));
    let _ = writeln!(
        out,
        "Used       {} of {} bytes ({}%)",
        rom.usage.rom,
        rom.usage.rom_size,
        percent(rom.usage.rom, rom.usage.rom_size)
    );
    if !rom.usage.banks.is_empty() {
        let banks: Vec<String> = rom
            .usage
            .banks
            .iter()
            .enumerate()
            .map(|(b, &u)| format!("{b}: {}%", percent(u, 0x4000)))
            .collect();
        let _ = writeln!(out, "Banks      {}", banks.join(", "));
    }
    let _ = writeln!(
        out,
        "Checksums  header ${:02X}, global ${:04X}",
        info.header_checksum, info.global_checksum
    );
    let _ = writeln!(out, "Version    {}", info.version);
    let _ = writeln!(out, "Build      {:08X} (CRC-32)", hash(&rom.bytes));
    out
}

fn percent(n: u32, of: u32) -> u32 {
    (u64::from(n) * 100 / u64::from(of.max(1))) as u32
}

/// Warnings about room: banks nearly full, or a ROM without banking nearly at 32 KiB.
pub fn warnings(rom: &Rom) -> Vec<String> {
    let mut out = Vec::new();
    if rom.usage.banks.is_empty() {
        let p = percent(rom.usage.rom, 0x8000);
        if p >= NEARLY_FULL {
            out.push(format!(
                "the ROM is {p}% full; past 32 KiB the program goes into banks"
            ));
        }
    }
    for (b, &u) in rom.usage.banks.iter().enumerate() {
        let p = percent(u, 0x4000);
        if p >= NEARLY_FULL {
            out.push(format!("bank {b} is {p}% full"));
        }
    }
    out
}

/// Checks a ROM file before it goes on a cartridge: its header and checksums, then ten seconds
/// in the emulator, which must not lock up or reach `trap` (an array index out of bounds).
pub fn verify(bytes: &[u8], trap: Option<Far>) -> Result<Info, Vec<String>> {
    let info = cartridge::verify(bytes)?;
    let mut gb = Gameboy::new(bytes.to_vec()).map_err(|e| vec![e])?;
    for _ in 0..600 {
        let end = gb.bus.cycles + FRAME_CYCLES;
        while gb.bus.cycles < end {
            if gb.cpu.locked {
                return Err(vec![format!(
                    "the emulator locked up: an opcode the CPU does not have, near ${:04X}",
                    gb.cpu.pc
                )]);
            }
            if trap.is_some_and(|t| gb.far(gb.cpu.pc) == t) {
                return Err(vec![
                    "the program trapped in the emulator: an array index out of bounds".into(),
                ]);
            }
            if gb.idle() {
                return Ok(info);
            }
            gb.step();
        }
    }
    Ok(info)
}

/// A printable cartridge label, 44 by 37 millimetres: the picture if there is one (a PNG),
/// the title, and the version and build.
pub fn label(info: &Info, build: u32, art: Option<&[u8]>) -> Result<String, String> {
    let mut out = String::from(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"44mm\" height=\"37mm\" \
         viewBox=\"0 0 440 370\">\n\
         <rect x=\"1\" y=\"1\" width=\"438\" height=\"368\" rx=\"14\" fill=\"#fff\" \
         stroke=\"#222\" stroke-width=\"2\"/>\n",
    );
    match art {
        Some(png) => {
            let image = crate::png::decode(png)?;
            let _ = writeln!(
                out,
                "<image x=\"20\" y=\"20\" width=\"400\" height=\"250\" \
                 preserveAspectRatio=\"xMidYMid meet\" style=\"image-rendering:pixelated\" \
                 href=\"data:image/png;base64,{}\"><title>{}x{}</title></image>",
                base64(png),
                image.width,
                image.height
            );
        }
        None => out.push_str(
            "<rect x=\"20\" y=\"20\" width=\"400\" height=\"250\" rx=\"8\" fill=\"#8bac0f\"/>\n",
        ),
    }
    let _ = writeln!(
        out,
        "<text x=\"220\" y=\"318\" text-anchor=\"middle\" font-family=\"sans-serif\" \
         font-size=\"40\" font-weight=\"bold\" fill=\"#222\">{}</text>",
        escape(&info.title)
    );
    let _ = writeln!(
        out,
        "<text x=\"220\" y=\"352\" text-anchor=\"middle\" font-family=\"monospace\" \
         font-size=\"18\" fill=\"#555\">v{} \u{b7} {build:08X}</text>",
        info.version
    );
    out.push_str("</svg>\n");
    Ok(out)
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn base64(data: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, &b)| n | u32::from(b) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ABC[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codegen::Options;

    fn rom(src: &str) -> Rom {
        let (files, _) = crate::load::load_mem(&[("main.spk", src)]);
        let (program, diags) = crate::sema::check(&files);
        assert!(diags.is_empty(), "{diags:?}");
        let module = crate::build::build(&files, &program);
        crate::codegen::compile(&module, &Options::default()).unwrap()
    }

    #[test]
    fn verifies_and_describes() {
        let r = rom("sram u8 best; u8 main() { best = 3; save(); return 1; }");
        let info = verify(&r.bytes, None).unwrap();
        assert_eq!(
            describe(&info),
            "MBC1+RAM+BATTERY, 32 KiB ROM (2 banks), 8 KiB RAM"
        );
        let text = card(&r, &info);
        assert!(text.starts_with("Title      SPROCKET\n"), "{text}");
        assert!(
            text.contains(&format!("Build      {:08X}", hash(&r.bytes))),
            "{text}"
        );
        let mut broken = r.bytes.clone();
        broken[0x300] ^= 1;
        let errors = verify(&broken, None).unwrap_err();
        assert!(errors[0].starts_with("the global checksum"), "{errors:?}");
    }

    #[test]
    fn the_smoke_test_catches_traps() {
        let r = rom("u8 t[2]; u8 main() { u8 i = 5; return t[i]; }");
        let trap = r.debug.symbols.iter().find(|s| s.1 == "trap").map(|s| s.0);
        assert_eq!(
            verify(&r.bytes, trap).unwrap_err(),
            ["the program trapped in the emulator: an array index out of bounds"]
        );
    }

    #[test]
    fn warns_of_full_banks() {
        let r = rom("const u8 T[30000] = {}; u8 main() { u8 i = 2; return T[i]; }");
        assert_eq!(warnings(&r).len(), 1);
        assert!(
            warnings(&r)[0].starts_with("the ROM is 9"),
            "{:?}",
            warnings(&r)
        );
    }

    #[test]
    fn labels_embed_the_art() {
        assert_eq!(base64(b"Man"), "TWFu");
        assert_eq!(base64(b"Ma"), "TWE=");
        assert_eq!(base64(b"M"), "TQ==");
        let r = rom("void main() {}");
        let info = cartridge::verify(&r.bytes).unwrap();
        let image = crate::png::Image {
            width: 2,
            height: 1,
            pixels: vec![[0, 0, 0, 255], [255, 255, 255, 255]],
        };
        let png = crate::png::encode(&image);
        let svg = label(&info, 0xABCD, Some(&png)).unwrap();
        assert!(svg.contains("data:image/png;base64,"), "{svg}");
        assert!(svg.contains(">SPROCKET</text>"));
        assert!(svg.contains("0000ABCD"));
        assert!(label(&info, 0, Some(b"not a png")).is_err());
        assert!(label(&info, 0, None).unwrap().contains("#8bac0f"));
    }
}
