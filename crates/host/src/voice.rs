//! The client's microphone in the session (protocol version 7): 48 kHz mono S16 from the
//! network, played by a source of the session's sound server: PipeWire's, or a pipe that
//! PulseAudio reads (Termux, older desktops). Windows has no such sources without a driver: there
//! it is played into a virtual cable, if one is installed.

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
    #[cfg(unix)]
    _source: Source,
    #[cfg(windows)]
    _cable: cable::Stop,
}

/// Ends when dropped.
#[cfg(unix)]
#[allow(dead_code)]
enum Source {
    #[cfg(feature = "gnome")]
    PipeWire(pipewire_source::Stop),
    Pulse(pulse_source::Pipe),
}

impl Voice {
    #[cfg(unix)]
    pub fn start() -> anyhow::Result<Self> {
        let queue = Queue::default();
        #[cfg(feature = "gnome")]
        match pipewire_source::start(queue.clone()) {
            Ok(s) => {
                return Ok(Self {
                    queue,
                    _source: Source::PipeWire(s),
                });
            }
            Err(e) => tracing::debug!(error = format!("{e:#}"), "No PipeWire: trying PulseAudio"),
        }
        let _source = Source::Pulse(pulse_source::start(queue.clone())?);
        Ok(Self { queue, _source })
    }

    #[cfg(windows)]
    pub fn start() -> anyhow::Result<Self> {
        let queue = Queue::default();
        let _cable = cable::start(queue.clone())?;
        Ok(Self { queue, _cable })
    }
}

/// The output of a virtual sound cable: what plays there, programs record from its other end.
#[cfg(windows)]
mod cable {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use anyhow::{Context, Result, bail};
    use tracing::{debug, info, warn};
    use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
    use windows::Win32::Media::Audio::{
        AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
        AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE_ACTIVE, IAudioClient,
        IAudioRenderClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, WAVE_FORMAT_PCM,
        WAVEFORMATEX, eConsole, eRender,
    };
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, STGM_READ,
    };

    use super::{MS, Queue};
    use crate::sound::RATE;

    /// Outputs with an input at the other end, as their names start: VB-Cable and Steam's.
    const CABLES: [&str; 2] = ["CABLE Input", "Speakers (Steam Streaming Microphone)"];
    /// Sound kept in the device, in milliseconds.
    const AHEAD: usize = 30;

    /// Ends the thread when dropped.
    pub struct Stop(Arc<AtomicBool>);

    impl Drop for Stop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    struct Cable {
        client: IAudioClient,
        render: IAudioRenderClient,
        /// Frames that fit.
        size: usize,
    }

    fn name(device: &IMMDevice) -> windows::core::Result<String> {
        // SAFETY: a COM call that hands over the value, which frees itself.
        unsafe {
            let store = device.OpenPropertyStore(STGM_READ)?;
            Ok(store.GetValue(&PKEY_Device_FriendlyName)?.to_string())
        }
    }

    fn open() -> Result<(Cable, String)> {
        // SAFETY: COM calls on this thread, which stays in the multithreaded apartment.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            let devices: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let outputs = devices.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
            // The session's sound is taken from the default output: they would hear themselves.
            let default = devices
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .and_then(|d| Ok(d.GetId()?.to_hstring()))
                .ok();
            let (mut found, mut taken) = (None, None);
            for i in 0..outputs.GetCount()? {
                let device = outputs.Item(i)?;
                let name = name(&device).unwrap_or_default();
                if CABLES.iter().any(|c| name.starts_with(c)) {
                    if default.is_some() && default == device.GetId().map(|id| id.to_hstring()).ok()
                    {
                        taken = Some(name);
                        continue;
                    }
                    found = Some((device, name));
                    break;
                }
            }
            let Some((device, name)) = found else {
                if let Some(name) = taken {
                    bail!(
                        "{name} is the server's default output: choose another one for its sound"
                    );
                }
                bail!("Windows needs a virtual sound cable for the microphone, such as VB-Cable");
            };
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            let format = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_PCM as u16,
                nChannels: 1,
                nSamplesPerSec: RATE,
                nAvgBytesPerSec: RATE * 2,
                nBlockAlign: 2,
                wBitsPerSample: 16,
                cbSize: 0,
            };
            // 100 ms of buffer (in 100 ns units).
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                    1_000_000,
                    0,
                    &format,
                    None,
                )
                .with_context(|| format!("opening {name}"))?;
            let render = client.GetService()?;
            let size = client.GetBufferSize()? as usize;
            client.Start()?;
            Ok((Cable { client, render, size }, name))
        }
    }

    impl Cable {
        /// Tops up what the device has waiting.
        fn play(&self, queue: &Queue) -> windows::core::Result<()> {
            // SAFETY: the buffer is written within the frames asked for, and then released.
            unsafe {
                let waiting = self.client.GetCurrentPadding()? as usize;
                let frames = (AHEAD * MS).min(self.size).saturating_sub(waiting);
                if frames > 0 {
                    let data = self.render.GetBuffer(frames as u32)?;
                    queue.fill(std::slice::from_raw_parts_mut(data, frames * 2));
                    self.render.ReleaseBuffer(frames as u32, 0)?;
                }
            }
            Ok(())
        }
    }

    impl Drop for Cable {
        fn drop(&mut self) {
            // SAFETY: stopping a started client.
            let _ = unsafe { self.client.Stop() };
        }
    }

    pub fn start(queue: Queue) -> Result<Stop> {
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let (ready_tx, ready) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("microphone".into())
            .spawn(move || {
                let cable = match open() {
                    Ok((cable, name)) => {
                        let _ = ready_tx.send(Ok(name));
                        cable
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                while !stopped.load(Ordering::Relaxed) {
                    if let Err(e) = cable.play(&queue) {
                        warn!(%e, "The microphone's cable stopped");
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                debug!("Microphone gone");
            })?;
        let name = ready.recv().context("the microphone's thread ended")??;
        info!(cable = name, "Playing the client's microphone into a virtual cable");
        Ok(Stop(stop))
    }
}

/// A source that PulseAudio reads from a pipe (`module-pipe-source`).
#[cfg(unix)]
mod pulse_source {
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use anyhow::{Context, Result, bail};
    use tracing::{debug, info};

    use super::{MS, Queue};

    const NAME: &str = "glidedesk_microphone";
    const BLOCK: usize = 10;

    /// The source, taken away when dropped.
    pub struct Pipe {
        module: String,
        /// The input there was before.
        before: Option<String>,
        path: PathBuf,
        stop: Arc<AtomicBool>,
    }

    fn pactl(args: &[&str]) -> Result<String> {
        let o = Command::new("pactl").args(args).output().context("starting pactl (PulseAudio)")?;
        if !o.status.success() {
            bail!("PulseAudio: {}", String::from_utf8_lossy(&o.stderr).trim());
        }
        Ok(String::from_utf8_lossy(&o.stdout).trim().to_owned())
    }

    pub fn start(queue: Queue) -> Result<Pipe> {
        // Only this user can look in: it is what they say.
        let dir = std::env::var_os("XDG_RUNTIME_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
        let path = dir.join(format!("glidedesk-microphone-{}", std::process::id()));
        let c_path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())?;
        let _ = std::fs::remove_file(&path);
        // SAFETY: a path that ends in zero.
        if unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) } != 0 {
            return Err(std::io::Error::last_os_error()).context("making a pipe for the microphone");
        }
        let mut pipe = Pipe {
            module: String::new(),
            before: pactl(&["get-default-source"]).ok(),
            path,
            stop: Arc::default(),
        };
        // Of a host that was killed.
        for l in pactl(&["list", "short", "modules"]).unwrap_or_default().lines() {
            if let Some((id, _)) = l.split_once('\t')
                && l.contains(&format!("source_name={NAME}"))
            {
                let _ = pactl(&["unload-module", id]);
            }
        }
        pipe.module = pactl(&[
            "load-module",
            "module-pipe-source",
            &format!("source_name={NAME}"),
            &format!("file={}", pipe.path.display()),
            "format=s16le",
            "rate=48000",
            "channels=1",
            "source_properties=device.description=Client-microphone-(glidedesk)",
        ])?;
        // Read and write, so that opening does not wait for the other end; without waiting for
        // room either, as what does not fit is late.
        let mut out = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&pipe.path)?;
        // As little as there can be waiting in it: 43 ms.
        // SAFETY: a descriptor of ours; failing leaves it larger.
        unsafe { libc::fcntl(out.as_raw_fd(), libc::F_SETPIPE_SZ, 4096) };
        let stop = Arc::clone(&pipe.stop);
        std::thread::Builder::new()
            .name("microphone".into())
            .spawn(move || {
                let mut block = [0; BLOCK * MS * 2];
                let mut next = Instant::now();
                while !stop.load(Ordering::Relaxed) {
                    queue.fill(&mut block);
                    // With nobody recording the pipe fills up, and the rest is dropped.
                    let _ = out.write(&block);
                    next += Duration::from_millis(BLOCK as u64);
                    std::thread::sleep(next.saturating_duration_since(Instant::now()));
                }
                debug!("Microphone gone");
            })?;
        pactl(&["set-default-source", NAME])?;
        info!("The client's microphone is the default input");
        Ok(pipe)
    }

    impl Drop for Pipe {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if !self.module.is_empty() {
                if let Some(b) = &self.before {
                    let _ = pactl(&["set-default-source", b]);
                }
                let _ = pactl(&["unload-module", &self.module]);
            }
            let _ = std::fs::remove_file(&self.path);
        }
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
