//! The microphone (the default input) as the session wants it: 48 kHz mono S16.

use anyhow::{Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use tracing::{info, warn};

const RATE: u32 = 48_000;
/// Samples per packet: 10 ms.
const BLOCK: usize = RATE as usize / 100;

/// Records until the returned stream is dropped; `voice` gets S16LE blocks of 10 ms.
pub fn start(voice: impl FnMut(Vec<u8>) + Send + 'static) -> Result<cpal::Stream> {
    let device = cpal::default_host()
        .default_input_device()
        .context("this computer has no microphone")?;
    let supported = device.default_input_config()?;
    let channels = usize::from(supported.channels()).max(1);
    let mut config = supported.config();
    config.sample_rate = RATE;
    let mut mix = Mixer::new(channels, voice);
    let err = |e| warn!(%e, "Microphone error");
    let stream = match supported.sample_format() {
        cpal::SampleFormat::F32 => device.build_input_stream(
            config,
            move |data: &[f32], _: &_| mix.push(data.iter().copied()),
            err,
            None,
        )?,
        cpal::SampleFormat::I16 => device.build_input_stream(
            config,
            move |data: &[i16], _: &_| mix.push(data.iter().map(|s| f32::from(*s) / 32768.0)),
            err,
            None,
        )?,
        other => anyhow::bail!("microphone format {other:?} is not handled"),
    };
    stream.play()?;
    info!(channels, "Microphone on");
    Ok(stream)
}

/// Interleaved samples to mono blocks.
struct Mixer<F> {
    channels: usize,
    frame: Vec<f32>,
    block: Vec<u8>,
    voice: F,
}

impl<F: FnMut(Vec<u8>)> Mixer<F> {
    fn new(channels: usize, voice: F) -> Self {
        Self {
            channels,
            frame: Vec::with_capacity(channels),
            block: Vec::with_capacity(BLOCK * 2),
            voice,
        }
    }

    fn push(&mut self, samples: impl Iterator<Item = f32>) {
        for s in samples {
            self.frame.push(s);
            if self.frame.len() < self.channels {
                continue;
            }
            let mean = self.frame.iter().sum::<f32>() / self.channels as f32;
            self.frame.clear();
            let s = (mean * 32767.0).round().clamp(-32768.0, 32767.0) as i16;
            self.block.extend(s.to_le_bytes());
            if self.block.len() == BLOCK * 2 {
                let next = Vec::with_capacity(BLOCK * 2);
                (self.voice)(std::mem::replace(&mut self.block, next));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixes_to_mono_in_blocks() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut m = Mixer::new(2, move |b| tx.send(b).unwrap());
        // Frames cut in the middle by the device's buffers.
        let data: Vec<f32> = [1.0, 0.0].repeat(BLOCK + 10);
        for part in data.chunks(333) {
            m.push(part.iter().copied());
        }
        let block = rx.try_recv().unwrap();
        assert_eq!(block, 16384i16.to_le_bytes().repeat(BLOCK));
        assert!(rx.try_recv().is_err());
    }
}
