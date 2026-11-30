//! Plays the emulator's sound on the default output device. The emulator pushes stereo samples
//! into a queue the device drains; [`Audio::push`] nudges the emulator's sample rate so the
//! queue stays near a short target, which absorbs the drift between the two clocks.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample, Stream, StreamConfig};

/// Queued samples, left then right.
type Queue = Arc<Mutex<VecDeque<f32>>>;

pub struct Audio {
    _stream: Stream,
    queue: Queue,
    device_rate: f64,
}

impl Audio {
    pub fn open() -> Result<Audio, String> {
        let device = cpal::default_host()
            .default_output_device()
            .ok_or("no audio output device")?;
        let supported = device.default_output_config().map_err(|e| e.to_string())?;
        let config = supported.config();
        let rate = f64::from(config.sample_rate);
        // Start with the target amount of silence queued.
        let queue: Queue = Arc::new(Mutex::new(VecDeque::from(vec![0.0; 2 * target(rate)])));
        let q = queue.clone();
        let stream = match supported.sample_format() {
            SampleFormat::F32 => build::<f32>(&device, config, q),
            SampleFormat::F64 => build::<f64>(&device, config, q),
            SampleFormat::I16 => build::<i16>(&device, config, q),
            SampleFormat::U16 => build::<u16>(&device, config, q),
            SampleFormat::I32 => build::<i32>(&device, config, q),
            SampleFormat::U32 => build::<u32>(&device, config, q),
            SampleFormat::I8 => build::<i8>(&device, config, q),
            SampleFormat::U8 => build::<u8>(&device, config, q),
            other => Err(format!("unsupported sample format {other}")),
        }?;
        stream.play().map_err(|e| e.to_string())?;
        Ok(Audio {
            _stream: stream,
            queue,
            device_rate: rate,
        })
    }

    /// Queues stereo samples, and returns the sample rate the emulator should produce next so
    /// the queue holds about three video frames' worth.
    pub fn push(&self, samples: &[f32]) -> f64 {
        let target = target(self.device_rate) as f64;
        let mut q = self
            .queue
            .lock()
            .expect("the audio callback does not panic");
        q.extend(samples);
        // Far ahead (the device stalled): drop the oldest so sound stays in sync.
        let max = 2 * (4.0 * target) as usize;
        if q.len() > max {
            let extra = q.len() - max;
            q.drain(..extra);
        }
        let queued = (q.len() / 2) as f64;
        let error = ((target - queued) / target).clamp(-1.0, 1.0);
        self.device_rate * (1.0 + 0.005 * error)
    }
}

/// Stereo frames to keep queued: three video frames' worth.
fn target(rate: f64) -> usize {
    (rate / 20.0) as usize
}

fn build<T>(device: &cpal::Device, config: StreamConfig, queue: Queue) -> Result<Stream, String>
where
    T: SizedSample + FromSample<f32>,
{
    let channels = usize::from(config.channels);
    device
        .build_output_stream(
            config,
            move |data: &mut [T], _| {
                let mut q = queue
                    .lock()
                    .expect("the emulator does not panic holding the queue");
                for frame in data.chunks_mut(channels) {
                    let (l, r) = match (q.pop_front(), q.pop_front()) {
                        (Some(l), Some(r)) => (l, r),
                        _ => (0.0, 0.0),
                    };
                    for (i, s) in frame.iter_mut().enumerate() {
                        let v = match (channels, i) {
                            (1, _) => (l + r) / 2.0,
                            (_, 0) => l,
                            (_, 1) => r,
                            _ => 0.0,
                        };
                        *s = T::from_sample(v);
                    }
                }
            },
            |e| eprintln!("warning: audio: {e}"),
            None,
        )
        .map_err(|e| e.to_string())
}
