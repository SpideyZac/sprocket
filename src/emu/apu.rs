//! The audio processing unit: two square channels (the first with a frequency sweep), a wave
//! channel, and a noise channel, mixed to stereo. Registers behave as on the DMG, quirks
//! included, and the frame sequencer steps on falling edges of `DIV` bit 4.

/// The bits of each register from `NR10` to `NR52` that read back; the others read as 1.
const READ_MASK: [u8; 0x17] = [
    0x7F, 0xC0, 0xFF, 0x00, 0x40, // NR10-NR14
    0x00, 0xC0, 0xFF, 0x00, 0x40, // unused, NR21-NR24
    0x80, 0x00, 0x60, 0x00, 0x40, // NR30-NR34
    0x00, 0x00, 0xFF, 0xFF, 0x40, // unused, NR41-NR44
    0xFF, 0xFF, 0x8F, // NR50-NR52
];

const DUTY: [u8; 4] = [0b0000_0001, 0b1000_0001, 0b1000_0111, 0b0111_1110];

/// A length counter: it turns its channel off when it runs out, if enabled.
#[derive(Debug, Clone, Default)]
struct Length {
    left: u16,
    enabled: bool,
}

#[derive(Debug, Clone, Default)]
struct Envelope {
    /// `NRx2` as written.
    reg: u8,
    volume: u8,
    timer: u8,
}

impl Envelope {
    fn dac_on(&self) -> bool {
        self.reg & 0xF8 != 0
    }

    fn trigger(&mut self) {
        self.volume = self.reg >> 4;
        self.timer = self.reg & 7;
    }

    fn clock(&mut self) {
        let period = self.reg & 7;
        if period == 0 {
            return;
        }
        self.timer = self.timer.saturating_sub(1);
        if self.timer == 0 {
            self.timer = period;
            if self.reg & 8 != 0 && self.volume < 15 {
                self.volume += 1;
            } else if self.reg & 8 == 0 && self.volume > 0 {
                self.volume -= 1;
            }
        }
    }
}

#[derive(Debug, Clone, Default)]
struct Sweep {
    /// `NR10` as written.
    reg: u8,
    shadow: u16,
    timer: u8,
    enabled: bool,
    /// A subtraction was computed since the last trigger; clearing negate then disables the
    /// channel.
    negated: bool,
}

#[derive(Debug, Clone, Default)]
struct Square {
    on: bool,
    duty: u8,
    pos: u8,
    freq: u16,
    /// T-cycles until the next duty step.
    timer: u32,
    length: Length,
    env: Envelope,
}

impl Square {
    fn period(&self) -> u32 {
        (2048 - u32::from(self.freq)) * 4
    }

    fn step(&mut self) {
        if self.timer <= 4 {
            self.timer += self.period() - 4;
            self.pos = (self.pos + 1) & 7;
        } else {
            self.timer -= 4;
        }
    }

    fn output(&self) -> u8 {
        if self.on && DUTY[usize::from(self.duty)] >> (7 - self.pos) & 1 != 0 {
            self.env.volume
        } else {
            0
        }
    }
}

#[derive(Debug, Clone, Default)]
struct Wave {
    on: bool,
    dac: bool,
    /// `NR32`'s volume code.
    level: u8,
    freq: u16,
    /// T-cycles until the next sample.
    timer: u32,
    /// The sample (nibble) index, 0 to 31.
    pos: u8,
    /// The wave RAM byte last read.
    buffer: u8,
    /// The T-cycle the channel last read wave RAM.
    read_at: u64,
    length: Length,
}

impl Wave {
    fn period(&self) -> u32 {
        (2048 - u32::from(self.freq)) * 2
    }

    fn output(&self) -> u8 {
        if !self.on {
            return 0;
        }
        let nibble = if self.pos & 1 == 0 {
            self.buffer >> 4
        } else {
            self.buffer & 0x0F
        };
        match self.level {
            0 => 0,
            l => nibble >> (l - 1),
        }
    }
}

#[derive(Debug, Clone, Default)]
struct Noise {
    on: bool,
    /// `NR43` as written.
    reg: u8,
    lfsr: u16,
    timer: u32,
    length: Length,
    env: Envelope,
}

impl Noise {
    fn period(&self) -> u32 {
        let divisor = match self.reg & 7 {
            0 => 8,
            r => u32::from(r) * 16,
        };
        divisor << (self.reg >> 4)
    }

    fn step(&mut self) {
        if self.timer > 4 {
            self.timer -= 4;
            return;
        }
        self.timer += self.period() - 4;
        // Shifts of 14 and 15 stop the clock.
        if self.reg >> 4 >= 14 {
            return;
        }
        let bit = (self.lfsr ^ (self.lfsr >> 1)) & 1;
        self.lfsr = (self.lfsr >> 1) | (bit << 14);
        if self.reg & 8 != 0 {
            self.lfsr = (self.lfsr & !(1 << 6)) | (bit << 6);
        }
    }

    fn output(&self) -> u8 {
        if self.on && self.lfsr & 1 == 0 {
            self.env.volume
        } else {
            0
        }
    }
}

/// Turns digital output into samples at the host's rate: each sample averages the mix over its
/// span, then a high-pass filter removes the DC offset as the hardware's capacitor does.
#[derive(Debug, Clone)]
struct Resampler {
    /// T-cycles per output sample.
    step: f64,
    /// T-cycles until the next sample.
    left: f64,
    sum: [f32; 2],
    count: u32,
    cap: [f32; 2],
    /// The capacitor's charge factor per sample.
    charge: f32,
}

#[derive(Debug, Clone)]
pub struct Apu {
    powered: bool,
    ch1: Square,
    sweep: Sweep,
    ch2: Square,
    ch3: Wave,
    ch4: Noise,
    nr50: u8,
    nr51: u8,
    /// The frame sequencer step to run next, 0 to 7.
    frame_step: u8,
    pub wave_ram: [u8; 16],
    /// T-cycles since power-on, for the wave channel's timing.
    now: u64,
    resampler: Option<Resampler>,
    /// Stereo samples, left then right, at the rate from [`Apu::set_sample_rate`].
    pub samples: Vec<f32>,
}

impl Default for Apu {
    fn default() -> Self {
        Apu::new()
    }
}

impl Apu {
    /// The state the DMG boot ROM leaves: channel 1 just played its chime and has faded out.
    pub fn new() -> Apu {
        let mut apu = Apu {
            powered: true,
            ch1: Square::default(),
            sweep: Sweep::default(),
            ch2: Square::default(),
            ch3: Wave::default(),
            ch4: Noise::default(),
            nr50: 0x77,
            nr51: 0xF3,
            frame_step: 0,
            wave_ram: [0; 16],
            now: 0,
            resampler: None,
            samples: Vec::new(),
        };
        apu.ch1.on = true;
        apu.ch1.duty = 2;
        apu.ch1.env.reg = 0xF3;
        apu.ch1.freq = 0x7C1;
        apu.ch1.timer = apu.ch1.period();
        apu.ch2.env.reg = 0x00;
        apu.ch3.level = 0;
        apu.ch4.lfsr = 0x7FFF;
        apu
    }

    /// Produces samples at `hz` per second into [`Apu::samples`]. Changing the rate while
    /// running keeps the output continuous, so a player can nudge it to match its device.
    pub fn set_sample_rate(&mut self, hz: f64) {
        let step = super::CLOCK_HZ as f64 / hz;
        let charge = 0.999_958f32.powf(step as f32);
        match &mut self.resampler {
            Some(r) => {
                r.step = step;
                r.charge = charge;
            }
            None => {
                self.resampler = Some(Resampler {
                    step,
                    left: step,
                    sum: [0.0; 2],
                    count: 0,
                    cap: [0.0; 2],
                    charge,
                })
            }
        }
    }

    /// Advances one machine cycle.
    pub fn cycle(&mut self) {
        self.now += 4;
        if self.powered {
            self.ch1.step();
            self.ch2.step();
            self.ch4.step();
            for half in 0..2 {
                self.wave_step(self.now - 2 + half * 2);
            }
        }
        if self.resampler.is_some() {
            self.mix();
        }
    }

    /// Two T-cycles of the wave channel, ending at T-cycle `at`.
    fn wave_step(&mut self, at: u64) {
        let w = &mut self.ch3;
        if !w.on {
            return;
        }
        if w.timer > 2 {
            w.timer -= 2;
            return;
        }
        w.timer += w.period() - 2;
        w.pos = (w.pos + 1) & 31;
        w.buffer = self.wave_ram[usize::from(w.pos >> 1)];
        w.read_at = at;
    }

    fn mix(&mut self) {
        let outs = [
            (self.ch1.output(), self.ch1.env.dac_on()),
            (self.ch2.output(), self.ch2.env.dac_on()),
            (self.ch3.output(), self.ch3.dac),
            (self.ch4.output(), self.ch4.env.dac_on()),
        ];
        let mut side = [0.0f32; 2];
        for (i, (digital, dac)) in outs.into_iter().enumerate() {
            if !dac || !self.powered {
                continue;
            }
            let analog = 1.0 - f32::from(digital) / 7.5;
            if self.nr51 & (1 << (i + 4)) != 0 {
                side[0] += analog;
            }
            if self.nr51 & (1 << i) != 0 {
                side[1] += analog;
            }
        }
        let volume = [
            f32::from((self.nr50 >> 4 & 7) + 1),
            f32::from((self.nr50 & 7) + 1),
        ];
        let r = self.resampler.as_mut().expect("checked by the caller");
        for s in 0..2 {
            r.sum[s] += side[s] * volume[s] / 32.0;
        }
        r.count += 1;
        r.left -= 4.0;
        if r.left > 0.0 {
            return;
        }
        r.left += r.step;
        for s in 0..2 {
            let x = r.sum[s] / r.count as f32;
            let out = x - r.cap[s];
            r.cap[s] = x - out * r.charge;
            self.samples.push(out);
        }
        r.sum = [0.0; 2];
        r.count = 0;
    }

    /// A falling edge of `DIV` bit 4: runs one frame sequencer step.
    pub fn frame_tick(&mut self) {
        if !self.powered {
            return;
        }
        let step = self.frame_step;
        self.frame_step = (step + 1) & 7;
        if step.is_multiple_of(2) {
            clock_length(&mut self.ch1.length, &mut self.ch1.on);
            clock_length(&mut self.ch2.length, &mut self.ch2.on);
            clock_length(&mut self.ch3.length, &mut self.ch3.on);
            clock_length(&mut self.ch4.length, &mut self.ch4.on);
        }
        if step == 2 || step == 6 {
            self.clock_sweep();
        }
        if step == 7 {
            self.ch1.env.clock();
            self.ch2.env.clock();
            self.ch4.env.clock();
        }
    }

    fn clock_sweep(&mut self) {
        let s = &mut self.sweep;
        if s.timer == 0 {
            return;
        }
        s.timer -= 1;
        if s.timer > 0 {
            return;
        }
        let period = s.reg >> 4 & 7;
        s.timer = if period == 0 { 8 } else { period };
        if s.enabled && period != 0 {
            let next = self.sweep_calc();
            if next <= 2047 && self.sweep.reg & 7 != 0 {
                self.sweep.shadow = next;
                self.ch1.freq = next;
                self.sweep_calc();
            }
        }
    }

    /// The next swept frequency; past 2047 it turns channel 1 off.
    fn sweep_calc(&mut self) -> u16 {
        let s = &mut self.sweep;
        let delta = s.shadow >> (s.reg & 7);
        let next = if s.reg & 8 != 0 {
            s.negated = true;
            s.shadow - delta
        } else {
            s.shadow + delta
        };
        if next > 2047 {
            self.ch1.on = false;
        }
        next
    }

    /// Whether the next frame sequencer step leaves length counters alone.
    fn length_skipped_next(&self) -> bool {
        self.frame_step % 2 == 1
    }

    /// The shared part of writing `NRx4`: the length enable, then the trigger. Returns whether
    /// the channel triggers.
    fn control(&self, length: &mut Length, on: &mut bool, v: u8, max: u16) -> bool {
        let was = length.enabled;
        length.enabled = v & 0x40 != 0;
        let trigger = v & 0x80 != 0;
        let extra = self.length_skipped_next();
        if !was && length.enabled && extra && length.left > 0 {
            length.left -= 1;
            if length.left == 0 && !trigger {
                *on = false;
            }
        }
        if trigger && length.left == 0 {
            length.left = if length.enabled && extra {
                max - 1
            } else {
                max
            };
        }
        trigger
    }

    pub fn read(&self, addr: u16) -> u8 {
        match addr {
            0xFF10..=0xFF26 => {
                let i = usize::from(addr - 0xFF10);
                self.reg(addr) | !READ_MASK[i]
            }
            0xFF30..=0xFF3F => self.read_wave(addr),
            _ => 0xFF,
        }
    }

    /// While channel 3 plays, the CPU sees wave RAM only in the cycle the channel reads it, and
    /// then the byte it reads.
    fn read_wave(&self, addr: u16) -> u8 {
        if !self.ch3.on {
            return self.wave_ram[usize::from(addr - 0xFF30)];
        }
        if self.wave_window() {
            self.ch3.buffer
        } else {
            0xFF
        }
    }

    fn wave_window(&self) -> bool {
        self.now - self.ch3.read_at < 2
    }

    /// A register's value before the read mask.
    fn reg(&self, addr: u16) -> u8 {
        let (c1, c2, c3, c4) = (&self.ch1, &self.ch2, &self.ch3, &self.ch4);
        let len = |l: &Length| u8::from(l.enabled) << 6;
        match addr {
            0xFF10 => self.sweep.reg,
            0xFF11 => c1.duty << 6,
            0xFF12 => c1.env.reg,
            0xFF14 => len(&c1.length),
            0xFF16 => c2.duty << 6,
            0xFF17 => c2.env.reg,
            0xFF19 => len(&c2.length),
            0xFF1A => u8::from(c3.dac) << 7,
            0xFF1C => c3.level << 5,
            0xFF1E => len(&c3.length),
            0xFF21 => c4.env.reg,
            0xFF22 => c4.reg,
            0xFF23 => len(&c4.length),
            0xFF24 => self.nr50,
            0xFF25 => self.nr51,
            0xFF26 => {
                u8::from(self.powered) << 7
                    | u8::from(c1.on)
                    | u8::from(c2.on) << 1
                    | u8::from(c3.on) << 2
                    | u8::from(c4.on) << 3
            }
            _ => 0,
        }
    }

    pub fn write(&mut self, addr: u16, v: u8) {
        if let 0xFF30..=0xFF3F = addr {
            self.write_wave(addr, v);
            return;
        }
        if addr == 0xFF26 {
            self.set_power(v & 0x80 != 0);
            return;
        }
        if !self.powered {
            // The DMG still takes length counter writes while the APU is off.
            match addr {
                0xFF11 => self.ch1.length.left = 64 - u16::from(v & 63),
                0xFF16 => self.ch2.length.left = 64 - u16::from(v & 63),
                0xFF1B => self.ch3.length.left = 256 - u16::from(v),
                0xFF20 => self.ch4.length.left = 64 - u16::from(v & 63),
                _ => {}
            }
            return;
        }
        match addr {
            0xFF10 => {
                let was_negative = self.sweep.reg & 8 != 0;
                self.sweep.reg = v;
                if was_negative && v & 8 == 0 && self.sweep.negated {
                    self.ch1.on = false;
                }
            }
            0xFF11 => {
                self.ch1.duty = v >> 6;
                self.ch1.length.left = 64 - u16::from(v & 63);
            }
            0xFF12 => {
                self.ch1.env.reg = v;
                self.ch1.on &= self.ch1.env.dac_on();
            }
            0xFF13 => self.ch1.freq = self.ch1.freq & 0x700 | u16::from(v),
            0xFF14 => {
                self.ch1.freq = self.ch1.freq & 0xFF | u16::from(v & 7) << 8;
                let mut ch = std::mem::take(&mut self.ch1);
                let trigger = self.control(&mut ch.length, &mut ch.on, v, 64);
                self.ch1 = ch;
                if trigger {
                    self.trigger_square(true);
                }
            }
            0xFF16 => {
                self.ch2.duty = v >> 6;
                self.ch2.length.left = 64 - u16::from(v & 63);
            }
            0xFF17 => {
                self.ch2.env.reg = v;
                self.ch2.on &= self.ch2.env.dac_on();
            }
            0xFF18 => self.ch2.freq = self.ch2.freq & 0x700 | u16::from(v),
            0xFF19 => {
                self.ch2.freq = self.ch2.freq & 0xFF | u16::from(v & 7) << 8;
                let mut ch = std::mem::take(&mut self.ch2);
                let trigger = self.control(&mut ch.length, &mut ch.on, v, 64);
                self.ch2 = ch;
                if trigger {
                    self.trigger_square(false);
                }
            }
            0xFF1A => {
                self.ch3.dac = v & 0x80 != 0;
                self.ch3.on &= self.ch3.dac;
            }
            0xFF1B => self.ch3.length.left = 256 - u16::from(v),
            0xFF1C => self.ch3.level = v >> 5 & 3,
            0xFF1D => self.ch3.freq = self.ch3.freq & 0x700 | u16::from(v),
            0xFF1E => {
                self.ch3.freq = self.ch3.freq & 0xFF | u16::from(v & 7) << 8;
                let mut ch = std::mem::take(&mut self.ch3);
                let trigger = self.control(&mut ch.length, &mut ch.on, v, 256);
                self.ch3 = ch;
                if trigger {
                    self.trigger_wave();
                }
            }
            0xFF20 => self.ch4.length.left = 64 - u16::from(v & 63),
            0xFF21 => {
                self.ch4.env.reg = v;
                self.ch4.on &= self.ch4.env.dac_on();
            }
            0xFF22 => self.ch4.reg = v,
            0xFF23 => {
                let mut ch = std::mem::take(&mut self.ch4);
                let trigger = self.control(&mut ch.length, &mut ch.on, v, 64);
                self.ch4 = ch;
                if trigger {
                    let c = &mut self.ch4;
                    c.on = c.env.dac_on();
                    c.env.trigger();
                    c.lfsr = 0x7FFF;
                    c.timer = c.period();
                }
            }
            0xFF24 => self.nr50 = v,
            0xFF25 => self.nr51 = v,
            _ => {}
        }
    }

    fn write_wave(&mut self, addr: u16, v: u8) {
        if !self.ch3.on {
            self.wave_ram[usize::from(addr - 0xFF30)] = v;
        } else if self.wave_window() {
            self.wave_ram[usize::from(self.ch3.pos >> 1)] = v;
        }
    }

    fn trigger_square(&mut self, first: bool) {
        let c = if first { &mut self.ch1 } else { &mut self.ch2 };
        c.on = c.env.dac_on();
        c.env.trigger();
        c.timer = c.period();
        if first {
            let s = &mut self.sweep;
            s.shadow = self.ch1.freq;
            let period = s.reg >> 4 & 7;
            s.timer = if period == 0 { 8 } else { period };
            s.enabled = period != 0 || s.reg & 7 != 0;
            s.negated = false;
            if s.reg & 7 != 0 {
                self.sweep_calc();
            }
        }
    }

    fn trigger_wave(&mut self) {
        // Retriggering on the DMG just as the channel reads wave RAM corrupts its first bytes.
        if self.ch3.on && self.ch3.timer == 2 {
            let at = usize::from((self.ch3.pos + 1) & 31) >> 1;
            if at < 4 {
                self.wave_ram[0] = self.wave_ram[at];
            } else {
                let block = at & !3;
                self.wave_ram.copy_within(block..block + 4, 0);
            }
        }
        let w = &mut self.ch3;
        w.on = w.dac;
        w.pos = 0;
        // The first sample comes a little late.
        w.timer = w.period() + 6;
    }

    fn set_power(&mut self, on: bool) {
        if on == self.powered {
            return;
        }
        if on {
            self.powered = true;
            self.frame_step = 0;
            self.ch1.pos = 0;
            self.ch2.pos = 0;
            self.ch3.buffer = 0;
            return;
        }
        // Everything but wave RAM and, on the DMG, the length counters clears.
        let lengths = [
            self.ch1.length.left,
            self.ch2.length.left,
            self.ch3.length.left,
            self.ch4.length.left,
        ];
        *self = Apu {
            powered: false,
            wave_ram: self.wave_ram,
            now: self.now,
            resampler: self.resampler.take(),
            samples: std::mem::take(&mut self.samples),
            ..Apu::new()
        };
        self.ch1 = Square::default();
        self.ch2 = Square::default();
        self.ch3 = Wave::default();
        self.ch4 = Noise::default();
        self.nr50 = 0;
        self.nr51 = 0;
        self.ch1.length.left = lengths[0];
        self.ch2.length.left = lengths[1];
        self.ch3.length.left = lengths[2];
        self.ch4.length.left = lengths[3];
    }
}

fn clock_length(l: &mut Length, on: &mut bool) {
    if l.enabled && l.left > 0 {
        l.left -= 1;
        if l.left == 0 {
            *on = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs `apu` for `cycles` machine cycles, stepping the frame sequencer at 512 Hz.
    fn run(apu: &mut Apu, cycles: u32) {
        for i in 1..=cycles {
            apu.cycle();
            if i % 2048 == 0 {
                apu.frame_tick();
            }
        }
    }

    /// Sign changes in one side of the stereo output.
    fn crossings(samples: &[f32], side: usize) -> usize {
        let s: Vec<f32> = samples.iter().skip(side).step_by(2).copied().collect();
        s.windows(2)
            .filter(|w| (w[0] < 0.0) != (w[1] < 0.0))
            .count()
    }

    #[test]
    fn square_wave_plays_at_its_frequency_on_its_side() {
        let mut apu = Apu::new();
        apu.set_sample_rate(32768.0);
        apu.write(0xFF25, 0x20); // channel 2 on the left only
        apu.write(0xFF16, 0x80); // 50% duty
        apu.write(0xFF17, 0xF0); // full volume, no envelope
        // 4 * (2048 - 1792) T-cycles per step, 8 steps: 512 Hz.
        apu.write(0xFF18, 0x00);
        apu.write(0xFF19, 0x87);
        run(&mut apu, 1 << 20);
        assert_eq!(apu.samples.len(), 2 * 32768);
        let left = crossings(&apu.samples, 0);
        assert!((1020..=1026).contains(&left), "{left} crossings");
        let right_peak = apu
            .samples
            .iter()
            .skip(1)
            .step_by(2)
            .fold(0f32, |m, s| m.max(s.abs()));
        assert!(right_peak < 1e-3, "right side plays: {right_peak}");
    }

    #[test]
    fn noise_and_wave_channels_sound_and_power_off_silences() {
        for setup in [
            &[(0xFF21, 0xF0), (0xFF22, 0x22), (0xFF23, 0x80)][..],
            &[
                (0xFF1A, 0x80),
                (0xFF1C, 0x20),
                (0xFF1D, 0x00),
                (0xFF1E, 0x87),
            ][..],
        ] {
            let mut apu = Apu::new();
            apu.set_sample_rate(32768.0);
            for i in 0..16 {
                apu.wave_ram[i] = if i < 8 { 0xFF } else { 0x00 };
            }
            for &(addr, v) in setup {
                apu.write(addr, v);
            }
            run(&mut apu, 1 << 16);
            assert!(crossings(&apu.samples, 0) > 20, "{setup:02X?}");
            apu.write(0xFF26, 0);
            apu.samples.clear();
            // Only the filter capacitor discharging is left.
            run(&mut apu, 1 << 18);
            assert_eq!(crossings(&apu.samples, 0), 0, "{setup:02X?}");
            let tail = &apu.samples[apu.samples.len() / 2..];
            assert!(
                tail.iter().all(|s| s.abs() < 1e-3),
                "{setup:02X?}: not silent"
            );
        }
    }
}
