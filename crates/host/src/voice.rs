//! The client's microphone in the session (protocol version 7): 48 kHz mono S16 from the
//! network, played by a source of the session's sound server.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

/// Samples per millisecond.
const MS: usize = 48;
/// Above this much sound waiting, the oldest is dropped: bursts and clock drift do not add up
/// to a delay.
const MAX_QUEUE: usize = 100 * MS;
/// Sound that has to be waiting before it plays, again each time it ran dry: covers the
/// jitter of the network.
const START: usize = 20 * MS;

#[derive(Default)]
struct Samples {
    waiting: VecDeque<i16>,
    playing: bool,
}

/// Where the network leaves the sound and the source takes it.
#[derive(Clone, Default)]
pub struct Queue(Arc<Mutex<Samples>>);

impl Queue {
    /// Adds S16LE samples.
    pub fn push(&self, pcm: &[u8]) {
        let mut q = self.0.lock().unwrap();
        let samples = pcm.as_chunks::<2>().0.iter();
        q.waiting.extend(samples.map(|s| i16::from_le_bytes(*s)));
        let extra = q.waiting.len().saturating_sub(MAX_QUEUE);
        q.waiting.drain(..extra);
    }

    /// Fills `out` with S16LE samples, silence when there are none.
    #[cfg_attr(not(feature = "gnome"), allow(dead_code))]
    pub fn fill(&self, out: &mut [u8]) {
        let mut q = self.0.lock().unwrap();
        q.playing |= q.waiting.len() >= START;
        for s in out.as_chunks_mut::<2>().0 {
            let next = if q.playing {
                q.waiting.pop_front()
            } else {
                None
            };
            q.playing &= next.is_some();
            *s = next.unwrap_or_default().to_le_bytes();
        }
    }
}

/// A microphone of the session; it is gone when this is dropped.
pub struct Voice {
    pub queue: Queue,
    #[cfg(feature = "gnome")]
    _stop: pipewire_source::Stop,
}

impl Voice {
    #[cfg(feature = "gnome")]
    pub fn start() -> anyhow::Result<Self> {
        let queue = Queue::default();
        let _stop = pipewire_source::start(queue.clone())?;
        Ok(Self { queue, _stop })
    }

    #[cfg(not(feature = "gnome"))]
    pub fn start() -> anyhow::Result<Self> {
        anyhow::bail!("only servers with PipeWire take the microphone")
    }
}

#[cfg(feature = "gnome")]
mod pipewire_source {
    use anyhow::{Context, Result, anyhow};
    use pipewire as pw;
    use pw::spa;
    use pw::spa::pod::Pod;
    use tracing::{debug, info, warn};

    use super::Queue;
    use crate::sound::RATE;

    const NAME: &str = "glidedesk-microphone";

    /// Ends the source's thread when dropped.
    pub struct Stop(pw::channel::Sender<()>);

    impl Drop for Stop {
        fn drop(&mut self) {
            let _ = self.0.send(());
        }
    }

    pub fn start(queue: Queue) -> Result<Stop> {
        let (stop, stopped) = pw::channel::channel();
        let (ready_tx, ready) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("microphone".into())
            .spawn(move || {
                if let Err(e) = run(queue, stopped, &ready_tx) {
                    let _ = ready_tx.send(Err(e));
                }
                debug!("Microphone gone");
            })?;
        ready.recv().context("the microphone's thread ended")??;
        Ok(Stop(stop))
    }

    fn run(
        queue: Queue,
        stopped: pw::channel::Receiver<()>,
        ready: &std::sync::mpsc::Sender<Result<()>>,
    ) -> Result<()> {
        pw::init();
        let mainloop = pw::main_loop::MainLoopRc::new(None)?;
        let context = pw::context::ContextRc::new(&mainloop, None)?;
        let core = context.connect_rc(None)?;
        let quit = mainloop.clone();
        let _stopped = stopped.attach(mainloop.loop_(), move |()| quit.quit());

        let stream = pw::stream::StreamRc::new(
            core.clone(),
            NAME,
            pw::properties::properties! {
                *pw::keys::MEDIA_TYPE => "Audio",
                *pw::keys::MEDIA_CLASS => "Audio/Source",
                *pw::keys::MEDIA_ROLE => "Communication",
                *pw::keys::NODE_NAME => NAME,
                *pw::keys::NODE_DESCRIPTION => "Client's microphone (glidedesk)",
                *pw::keys::NODE_LATENCY => "480/48000",
            },
        )?;
        let _listener = stream
            .add_local_listener_with_user_data(())
            .process(move |stream, ()| {
                let Some(mut buffer) = stream.dequeue_buffer() else {
                    return;
                };
                let requested = buffer.requested() as usize * 2;
                let Some(d) = buffer.datas_mut().first_mut() else {
                    return;
                };
                let Some(bytes) = d.data() else { return };
                let len = match requested {
                    0 => bytes.len(),
                    n => n.min(bytes.len()),
                } & !1;
                queue.fill(&mut bytes[..len]);
                let chunk = d.chunk_mut();
                *chunk.offset_mut() = 0;
                *chunk.stride_mut() = 2;
                *chunk.size_mut() = len as u32;
            })
            .register()?;

        let mut info = spa::param::audio::AudioInfoRaw::new();
        info.set_format(spa::param::audio::AudioFormat::S16LE);
        info.set_rate(RATE);
        info.set_channels(1);
        let mut position = [0; spa::sys::SPA_AUDIO_MAX_CHANNELS as usize];
        position[0] = spa::sys::SPA_AUDIO_CHANNEL_MONO;
        info.set_position(position);
        let pod = spa::pod::serialize::PodSerializer::serialize(
            std::io::Cursor::new(Vec::new()),
            &spa::pod::Value::Object(spa::pod::Object {
                type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
                id: spa::param::ParamType::EnumFormat.as_raw(),
                properties: info.into(),
            }),
        )
        .expect("serializing a fixed pod")
        .0
        .into_inner();
        let mut params = [Pod::from_bytes(&pod).ok_or_else(|| anyhow!("bad audio format pod"))?];
        stream.connect(
            spa::utils::Direction::Output,
            None,
            pw::stream::StreamFlags::MAP_BUFFERS,
            &mut params,
        )?;
        std::thread::spawn(make_default);
        let _ = ready.send(Ok(()));
        mainloop.run();
        Ok(())
    }

    /// The default input, so that applications record from it.
    fn make_default() {
        let value = format!("{{ \"name\": \"{NAME}\" }}");
        match std::process::Command::new("pw-metadata")
            .args([
                "0",
                "default.configured.audio.source",
                &value,
                "Spa:String:JSON",
            ])
            .output()
        {
            Ok(o) if o.status.success() => info!("The client's microphone is the default input"),
            Ok(o) => warn!(stderr = %String::from_utf8_lossy(&o.stderr), "pw-metadata failed"),
            Err(e) => warn!(%e, "pw-metadata not available: choose the microphone by hand"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm(n: usize) -> Vec<u8> {
        [7, 0].repeat(n)
    }

    #[test]
    fn waits_for_some_sound_and_keeps_little() {
        let q = Queue::default();
        let mut out = vec![0; 2 * 10 * MS];
        q.push(&pcm(10 * MS));
        q.fill(&mut out);
        assert_eq!(out, vec![0; out.len()], "too little to start");
        q.push(&pcm(10 * MS));
        for _ in 0..2 {
            q.fill(&mut out);
            assert_eq!(out, pcm(10 * MS));
        }
        // Dry: silence until there is enough again.
        q.fill(&mut out);
        q.push(&pcm(10 * MS));
        q.fill(&mut out);
        assert_eq!(out, vec![0; out.len()]);
        q.push(&pcm(500 * MS));
        assert_eq!(q.0.lock().unwrap().waiting.len(), MAX_QUEUE);
        // An odd byte at the end is left out.
        q.push(&[1]);
    }
}
