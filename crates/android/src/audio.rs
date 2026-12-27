//! The session's sound (PCM S16LE, 48 kHz, stereo) through AAudio, with a short queue in
//! front as in the desktop client (`crates/desktop/src/audio.rs`): above [`MAX_QUEUE_MS`]
//! the oldest samples go, so that a burst never becomes a delay. And the phone's microphone
//! for the session.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ndk::audio::{
    AudioCallbackResult, AudioDirection, AudioFormat, AudioInputPreset, AudioPerformanceMode, AudioStream,
    AudioStreamBuilder,
};
use tracing::{info, warn};

const RATE: i32 = 48_000;
const MAX_QUEUE_MS: usize = 80;
/// Between attempts to open the output.
const TRY_AGAIN: Duration = Duration::from_secs(2);

/// Kept only so that it plays, and closed on drop.
struct Output(#[expect(dead_code)] AudioStream);

// SAFETY: AAudio's streams belong to no thread; this one is only closed, by whoever has the
// `Player` for itself.
unsafe impl Send for Output {}

/// The microphone, recording until dropped.
pub struct Microphone(#[expect(dead_code)] AudioStream);

// SAFETY: as [`Output`].
unsafe impl Send for Microphone {}

impl Microphone {
    /// `voice` gets blocks of 10 ms, 48 kHz mono S16LE. The app must have the permission to
    /// record.
    pub fn start(mut voice: impl FnMut(Vec<u8>) + Send + 'static) -> Result<Self, ndk::audio::AudioError> {
        const BLOCK: usize = RATE as usize / 100 * 2;
        let mut block = Vec::with_capacity(BLOCK);
        let stream = AudioStreamBuilder::new()?
            .direction(AudioDirection::Input)
            .sample_rate(RATE)
            .channel_count(1)
            .format(AudioFormat::PCM_I16)
            // Without the echo of what the session plays.
            .input_preset(AudioInputPreset::VoiceCommunication)
            .data_callback(Box::new(move |_, samples, frames| {
                // SAFETY: AAudio's buffer of `frames` mono 16-bit frames, ours for the call.
                let samples = unsafe {
                    std::slice::from_raw_parts(samples.cast::<i16>(), frames.max(0) as usize)
                };
                for s in samples {
                    block.extend(s.to_le_bytes());
                    if block.len() == BLOCK {
                        voice(std::mem::replace(&mut block, Vec::with_capacity(BLOCK)));
                    }
                }
                AudioCallbackResult::Continue
            }))
            .error_callback(Box::new(|_, e| warn!(%e, "The microphone went away")))
            .open_stream()?;
        stream.request_start()?;
        info!("Microphone on");
        Ok(Self(stream))
    }
}

#[derive(Default)]
pub struct Player {
    queue: Arc<Mutex<VecDeque<i16>>>,
    stream: Option<Output>,
    /// The output went away (headphones pulled out): another has to be opened.
    lost: Arc<AtomicBool>,
    tried: Option<Instant>,
}

impl Player {
    /// Queues interleaved bytes; opens the output with the first.
    pub fn push(&mut self, pcm: &[u8]) {
        if self.lost.swap(false, Ordering::Relaxed) {
            self.stream = None;
            self.tried = None;
        }
        if self.stream.is_none() && self.tried.is_none_or(|t| t.elapsed() > TRY_AGAIN) {
            self.tried = Some(Instant::now());
            match self.open() {
                Ok(s) => self.stream = Some(Output(s)),
                Err(e) => warn!(%e, "No sound"),
            }
        }
        let mut q = self.queue.lock().unwrap();
        q.extend(
            pcm.as_chunks::<2>()
                .0
                .iter()
                .map(|s| i16::from_le_bytes(*s)),
        );
        let max = RATE as usize * 2 * MAX_QUEUE_MS / 1000;
        let extra = q.len().saturating_sub(max) & !1;
        q.drain(..extra);
    }

    fn open(&self) -> Result<AudioStream, ndk::audio::AudioError> {
        let (queue, lost) = (Arc::clone(&self.queue), Arc::clone(&self.lost));
        let stream = AudioStreamBuilder::new()?
            .direction(AudioDirection::Output)
            .sample_rate(RATE)
            .channel_count(2)
            .format(AudioFormat::PCM_I16)
            .performance_mode(AudioPerformanceMode::LowLatency)
            .data_callback(Box::new(move |_, out, frames| {
                // SAFETY: AAudio's buffer of `frames` stereo 16-bit frames, ours for the
                // call.
                let out = unsafe {
                    std::slice::from_raw_parts_mut(out.cast::<i16>(), frames.max(0) as usize * 2)
                };
                let mut q = queue.lock().unwrap();
                for s in out {
                    *s = q.pop_front().unwrap_or(0);
                }
                AudioCallbackResult::Continue
            }))
            .error_callback(Box::new(move |_, _| lost.store(true, Ordering::Relaxed)))
            .open_stream()?;
        stream.request_start()?;
        info!("Sound output");
        Ok(stream)
    }
}
