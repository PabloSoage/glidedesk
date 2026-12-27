//! JNI bridge of the Android app.
//!
//! Client: Kotlin (`io.github.pablosoage.glidedesk.NativeSession`) opens a session, hands
//! over the `Surface` of its view and forwards touch and keyboard input. Video never crosses
//! JNI: each H.264 access unit from the session goes to an `AMediaCodec` decoder that renders
//! straight into that `Surface`.
//!
//! Server ([`server`], `server_jni.rs`): the phone's own screen, encoded by MediaCodec in
//! Kotlin, served over the native protocol.

#[cfg(target_os = "android")]
mod audio;
pub mod server;
#[cfg(target_os = "android")]
mod server_jni;

#[cfg(target_os = "android")]
mod android {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use glidedesk_client::gfx::{SharedSink, VideoCodec, VideoSink};
    use glidedesk_client::session::{ConnectOptions, Input, run};
    use glidedesk_client::trust::Trust;
    use glidedesk_tunnel::forward::{Forwards, State};
    use glidedesk_tunnel::folder::{Folders, Spec};
    use glidedesk_tunnel::usb::Shares;
    use jni::JNIEnv;
    use jni::objects::{JClass, JObject, JObjectArray, JString};
    use jni::sys::{jboolean, jint, jlong, jobjectArray, jstring};
    use ndk::media::media_codec::{
        DequeuedInputBufferResult, DequeuedOutputBufferInfoResult, MediaCodec, MediaCodecDirection,
    };
    use ndk::media::media_format::MediaFormat;
    use ndk::native_window::NativeWindow;
    use tokio::sync::mpsc;

    /// Decodes into the view's surface. Without a surface (app in the background) frames are
    /// dropped and the next keyframe restarts the picture.
    struct Decoder {
        window: Option<NativeWindow>,
        mc: Option<MediaCodec>,
        size: (u32, u32),
        codec: VideoCodec,
        pts_us: u64,
        frames: u64,
    }

    // MediaCodec and NativeWindow are used from the session thread and the JNI thread,
    // always under the mutex.
    unsafe impl Send for Decoder {}

    impl Decoder {
        fn start(&mut self) {
            self.mc = None;
            let (Some(window), (w, h)) = (&self.window, self.size) else {
                return;
            };
            if w == 0 || h == 0 {
                return;
            }
            let mime = match self.codec {
                VideoCodec::H264 => "video/avc",
                VideoCodec::Hevc => "video/hevc",
            };
            let Some(codec) = MediaCodec::from_decoder_type(mime) else {
                return;
            };
            let mut format = MediaFormat::new();
            format.set_str("mime", mime);
            format.set_i32("width", w as i32);
            format.set_i32("height", h as i32);
            // Ask the decoder not to hold frames back (Android 11+; ignored before).
            format.set_i32("low-latency", 1);
            format.set_i32("priority", 0);
            if codec
                .configure(&format, Some(window), MediaCodecDirection::Decoder)
                .is_ok()
                && codec.start().is_ok()
            {
                self.mc = Some(codec);
            } else if let Some(fallback) = MediaCodec::from_decoder_type(mime) {
                // Fallback without optional low-latency/priority keys for codecs that reject them (e.g. WSA, emulator).
                let mut fallback_format = MediaFormat::new();
                fallback_format.set_str("mime", mime);
                fallback_format.set_i32("width", w as i32);
                fallback_format.set_i32("height", h as i32);
                if fallback
                    .configure(&fallback_format, Some(window), MediaCodecDirection::Decoder)
                    .is_ok()
                    && fallback.start().is_ok()
                {
                    self.mc = Some(fallback);
                }
            }
        }
    }

    impl VideoSink for Decoder {
        fn reset(&mut self, width: u32, height: u32, codec: VideoCodec) {
            self.size = (width, height);
            self.codec = codec;
            self.start();
        }

        fn frame(&mut self, h264: &[u8]) {
            let Some(codec) = &self.mc else { return };
            self.frames += 1;
            if let Ok(DequeuedInputBufferResult::Buffer(mut buf)) =
                codec.dequeue_input_buffer(Duration::from_millis(5))
            {
                let dst = buf.buffer_mut();
                let n = h264.len().min(dst.len());
                for (d, s) in dst[..n].iter_mut().zip(&h264[..n]) {
                    d.write(*s);
                }
                self.pts_us += 16_667;
                let _ = codec.queue_input_buffer(buf, 0, n, self.pts_us, 0);
            }
            // Render whatever is decoded right away: no presentation clock, lowest latency.
            while let Ok(out) = codec.dequeue_output_buffer(Duration::ZERO) {
                match out {
                    DequeuedOutputBufferInfoResult::Buffer(b) => {
                        let _ = codec.release_output_buffer(b, true);
                    }
                    DequeuedOutputBufferInfoResult::TryAgainLater => break,
                    _ => {}
                }
            }
        }
    }

    #[derive(Default)]
    struct Status {
        connected: bool,
        ended: bool,
        error: Option<String>,
        /// The link is poor (native protocol): a line to show over the desktop.
        warning: Option<String>,
        /// Copied in the session and not yet put on the phone's clipboard.
        clip_text: Option<String>,
        clip_html: Option<String>,
        clip_files: Option<Vec<String>>,
        /// Files sent from the session.
        received: Vec<String>,
        notice: Option<String>,
        /// The session is hearing the microphone.
        microphone: bool,
        /// The fingerprint of a server that is not the one trusted: ask the user.
        untrusted: Option<String>,
        /// The apps the server can open (native protocol).
        apps: Vec<String>,
    }

    struct Session {
        runtime: tokio::runtime::Runtime,
        input: mpsc::UnboundedSender<Input>,
        decoder: Arc<Mutex<Decoder>>,
        status: Arc<Mutex<Status>>,
        usb: Shares,
        folders: Folders,
    }

    /// Tracks the first frame to report "connected".
    struct Sink {
        player: crate::audio::Player,
        decoder: Arc<Mutex<Decoder>>,
        status: Arc<Mutex<Status>>,
        input: mpsc::UnboundedSender<Input>,
        microphone: Option<crate::audio::Microphone>,
    }

    impl VideoSink for Sink {
        fn microphone(&mut self, on: bool) {
            self.microphone = None;
            if on {
                let tx = self.input.clone();
                let voice = move |pcm| {
                    let _ = tx.send(Input::Voice(pcm));
                };
                match crate::audio::Microphone::start(voice) {
                    Ok(m) => self.microphone = Some(m),
                    Err(e) => {
                        self.notice(&format!("No microphone: {e}"));
                        let _ = self.input.send(Input::Microphone(false));
                    }
                }
            }
            self.status.lock().unwrap().microphone = self.microphone.is_some();
        }
        fn reset(&mut self, width: u32, height: u32, codec: VideoCodec) {
            self.status.lock().unwrap().connected = true;
            self.decoder.lock().unwrap().reset(width, height, codec);
        }
        fn frame(&mut self, h264: &[u8]) {
            self.decoder.lock().unwrap().frame(h264);
        }
        fn audio(&mut self, pcm: &[u8]) {
            self.player.push(pcm);
        }
        fn link_warning(&mut self, warning: Option<&str>) {
            self.status.lock().unwrap().warning = warning.map(str::to_owned);
        }
        fn content(&mut self, c: glidedesk_client::Content) {
            // A picture goes to other apps as a file does.
            if let Some(png) = &c.png {
                match glidedesk_client::native::save_picture(png) {
                    Ok(path) => self.files(vec![path]),
                    Err(e) => tracing::warn!(%e, "Could not keep the picture"),
                }
                return;
            }
            let mut s = self.status.lock().unwrap();
            (s.clip_text, s.clip_html) = (c.text, c.html);
        }
        fn files(&mut self, paths: Vec<std::path::PathBuf>) {
            self.status.lock().unwrap().clip_files =
                Some(paths.iter().map(|p| p.to_string_lossy().into_owned()).collect());
        }
        fn received(&mut self, paths: Vec<std::path::PathBuf>) {
            let paths = paths.iter().map(|p| p.to_string_lossy().into_owned());
            self.status.lock().unwrap().received.extend(paths);
        }
        fn notice(&mut self, text: &str) {
            self.status.lock().unwrap().notice = Some(text.to_owned());
        }
        fn apps(&mut self, names: &[String]) {
            self.status.lock().unwrap().apps = names.to_vec();
        }
    }

    fn session<'a>(handle: jlong) -> Option<&'a Session> {
        // SAFETY: handles come from nativeConnect and stay valid until nativeClose.
        (handle != 0).then(|| unsafe { &*(handle as *const Session) })
    }

    fn string(env: &mut JNIEnv, s: &JString) -> String {
        env.get_string(s).map(Into::into).unwrap_or_default()
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_io_github_pablosoage_glidedesk_NativeSession_nativeConnect(
        mut env: JNIEnv,
        _class: JClass,
        host: JString,
        port: jint,
        user: JString,
        password: JString,
        width: jint,
        height: jint,
        native: jboolean,
        refresh: jint,
        app: JString,
        fingerprint: JString,
        forwards: JString,
    ) -> jlong {
        let app = Some(string(&mut env, &app)).filter(|a| !a.trim().is_empty());
        let saved = glidedesk_client::trust::parse_fingerprint(&string(&mut env, &fingerprint)).ok();
        let forwards = Forwards::of(
            string(&mut env, &forwards)
                .lines()
                .filter_map(|l| l.parse().ok()),
        );
        let status: Arc<Mutex<Status>> = Arc::default();
        // The app asks: a server that is not the one saved ends this attempt, and the user's
        // yes starts another with its fingerprint.
        let seen = Arc::clone(&status);
        let trust = Trust {
            pinned: None,
            confirm: Some(Arc::new(move |fp| {
                let ok = saved == Some(*fp);
                if !ok {
                    seen.lock().unwrap().untrusted = Some(glidedesk_client::trust::hex(fp));
                }
                ok
            })),
        };
        let opts = ConnectOptions {
            host: string(&mut env, &host),
            port: port as u16,
            username: string(&mut env, &user),
            password: string(&mut env, &password),
            width: width.clamp(200, 8192) as u16 & !1,
            height: height.clamp(200, 8192) as u16 & !1,
            trust,
        };
        let native = native != 0;
        let Ok(runtime) = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
        else {
            return 0;
        };
        let decoder = Arc::new(Mutex::new(Decoder {
            window: None,
            mc: None,
            size: (0, 0),
            codec: VideoCodec::H264,
            pts_us: 0,
            frames: 0,
        }));
        let (tx, rx) = mpsc::unbounded_channel();
        let usb = Shares::default();
        let shares = usb.clone();
        let folders = Folders::default();
        let shared_folders = folders.clone();
        let sink: SharedSink = Arc::new(Mutex::new(Sink {
            player: Default::default(),
            decoder: Arc::clone(&decoder),
            status: Arc::clone(&status),
            input: tx.clone(),
            microphone: None,
        }));
        let st = Arc::clone(&status);
        runtime.spawn(async move {
            let r = if native {
                // The low-latency protocol; MediaCodec decodes HEVC as well as H.264.
                let opts = glidedesk_client::native::NativeOptions {
                    host: opts.host,
                    port: opts.port,
                    username: opts.username,
                    password: opts.password,
                    width: opts.width,
                    height: opts.height,
                    codecs: vec![VideoCodec::Hevc, VideoCodec::H264],
                    refresh: refresh.clamp(30, 240) as u32,
                    trust: opts.trust,
                    app,
                    monitors: Vec::new(),
                    forwards,
                    usb: shares,
                    folders: shared_folders,
                    // Kotlin moves them to the phone's downloads.
                    downloads: Some(std::env::temp_dir().join("received")),
                };
                glidedesk_client::native::run(opts, sink, rx)
                    .await
                    .map(|_| ())
            } else {
                run(opts, sink, rx).await
            };
            let mut s = st.lock().unwrap();
            s.ended = true;
            if let Err(e) = r {
                s.error = Some(format!("{e:#}"));
            }
        });
        Box::into_raw(Box::new(Session {
            runtime,
            input: tx,
            decoder,
            status,
            usb,
            folders,
        })) as jlong
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_io_github_pablosoage_glidedesk_NativeSession_nativeSetSurface(
        env: JNIEnv,
        _class: JClass,
        handle: jlong,
        surface: JObject,
    ) {
        let Some(s) = session(handle) else { return };
        let window = if surface.is_null() {
            None
        } else {
            // SAFETY: a valid JNIEnv and android.view.Surface from the caller.
            unsafe {
                NativeWindow::from_surface(env.get_raw() as *mut _, surface.as_raw() as *mut _)
            }
        };
        let mut d = s.decoder.lock().unwrap();
        d.window = window;
        d.start();
    }

    fn send(handle: jlong, ev: Input) {
        if let Some(s) = session(handle) {
            let _ = s.input.send(ev);
        }
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_io_github_pablosoage_glidedesk_NativeSession_nativeMouseMove(
        _env: JNIEnv,
        _c: JClass,
        h: jlong,
        x: jint,
        y: jint,
    ) {
        send(
            h,
            Input::MouseMove {
                x: x.max(0) as u16,
                y: y.max(0) as u16,
            },
        );
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_io_github_pablosoage_glidedesk_NativeSession_nativeMouseButton(
        _env: JNIEnv,
        _c: JClass,
        h: jlong,
        button: jint,
        pressed: jboolean,
    ) {
        send(
            h,
            Input::MouseButton {
                button: button as u8,
                pressed: pressed != 0,
            },
        );
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_io_github_pablosoage_glidedesk_NativeSession_nativeWheel(
        _env: JNIEnv,
        _c: JClass,
        h: jlong,
        vertical: jboolean,
        units: jint,
    ) {
        send(
            h,
            Input::Wheel {
                vertical: vertical != 0,
                units: units as i16,
            },
        );
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_io_github_pablosoage_glidedesk_NativeSession_nativeKey(
        _env: JNIEnv,
        _c: JClass,
        h: jlong,
        scancode: jint,
        extended: jboolean,
        pressed: jboolean,
    ) {
        send(
            h,
            Input::Key {
                scancode: scancode as u16,
                extended: extended != 0,
                pressed: pressed != 0,
            },
        );
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_io_github_pablosoage_glidedesk_NativeSession_nativeUnicode(
        _env: JNIEnv,
        _c: JClass,
        h: jlong,
        codepoint: jint,
        pressed: jboolean,
    ) {
        if let Some(ch) = char::from_u32(codepoint as u32) {
            send(
                h,
                Input::Unicode {
                    ch,
                    pressed: pressed != 0,
                },
            );
        }
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_io_github_pablosoage_glidedesk_NativeSession_nativeResize(
        _env: JNIEnv,
        _c: JClass,
        h: jlong,
        width: jint,
        height: jint,
    ) {
        send(
            h,
            Input::Resize {
                width: (width.max(200) as u32) & !1,
                height: (height.max(200) as u32) & !1,
            },
        );
    }

    /// 0 connecting, 1 showing the desktop, 2 ended, 3 failed (see nativeError).
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_io_github_pablosoage_glidedesk_NativeSession_nativeState(
        _env: JNIEnv,
        _c: JClass,
        h: jlong,
    ) -> jint {
        let Some(s) = session(h) else { return 2 };
        let st = s.status.lock().unwrap();
        match (st.ended, st.error.is_some(), st.connected) {
            (true, true, _) => 3,
            (true, false, _) => 2,
            (false, _, true) => 1,
            _ => 0,
        }
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_io_github_pablosoage_glidedesk_NativeSession_nativeError(
        env: JNIEnv,
        _c: JClass,
        h: jlong,
    ) -> jstring {
        let msg = session(h)
            .and_then(|s| s.status.lock().unwrap().error.clone())
            .unwrap_or_default();
        env.new_string(msg)
            .map(|s| s.into_raw())
            .unwrap_or(std::ptr::null_mut())
    }

    /// The fingerprint of a server that is not the one trusted, or null.
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_io_github_pablosoage_glidedesk_NativeSession_nativeUntrusted(
        env: JNIEnv,
        _c: JClass,
        h: jlong,
    ) -> jstring {
        let Some(fp) = session(h).and_then(|s| s.status.lock().unwrap().untrusted.clone()) else {
            return std::ptr::null_mut();
        };
        env.new_string(fp)
            .map(|s| s.into_raw())
            .unwrap_or(std::ptr::null_mut())
    }

    /// The link warning to show, or null when the link is good.
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_io_github_pablosoage_glidedesk_NativeSession_nativeWarning(
        env: JNIEnv,
        _c: JClass,
        h: jlong,
    ) -> jstring {
        let Some(msg) = session(h).and_then(|s| s.status.lock().unwrap().warning.clone()) else {
            return std::ptr::null_mut();
        };
        env.new_string(msg)
            .map(|s| s.into_raw())
            .unwrap_or(std::ptr::null_mut())
    }

    /// Text copied in the session since the last call, followed by its HTML if it has any; or
    /// null.
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_io_github_pablosoage_glidedesk_NativeSession_nativeTakeClipboard(
        mut env: JNIEnv,
        _c: JClass,
        h: jlong,
    ) -> jobjectArray {
        let taken = session(h).and_then(|s| {
            let mut s = s.status.lock().unwrap();
            let html = s.clip_html.take();
            Some([s.clip_text.take()?].into_iter().chain(html).collect::<Vec<_>>())
        });
        match taken {
            Some(t) => string_array(&mut env, &t),
            None => std::ptr::null_mut(),
        }
    }

    fn string_array(env: &mut JNIEnv, items: &[String]) -> jobjectArray {
        let Ok(array) = env.new_object_array(items.len() as i32, "java/lang/String", JObject::null())
        else {
            return std::ptr::null_mut();
        };
        for (i, item) in items.iter().enumerate() {
            let Ok(s) = env.new_string(item) else {
                return std::ptr::null_mut();
            };
            if env.set_object_array_element(&array, i as i32, &s).is_err() {
                return std::ptr::null_mut();
            }
        }
        array.into_raw()
    }

    /// Files copied in the session and fetched since the last call (paths in the app's
    /// cache), or null.
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_io_github_pablosoage_glidedesk_NativeSession_nativeTakeFiles(
        mut env: JNIEnv,
        _c: JClass,
        h: jlong,
    ) -> jobjectArray {
        let Some(files) = session(h).and_then(|s| s.status.lock().unwrap().clip_files.take()) else {
            return std::ptr::null_mut();
        };
        string_array(&mut env, &files)
    }

    /// The apps the server offers (empty until logged in, or with older servers).
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_io_github_pablosoage_glidedesk_NativeSession_nativeApps(
        mut env: JNIEnv,
        _c: JClass,
        h: jlong,
    ) -> jobjectArray {
        let apps = session(h)
            .map(|s| s.status.lock().unwrap().apps.clone())
            .unwrap_or_default();
        string_array(&mut env, &apps)
    }

    /// What is wrong with something shared; nothing if it is in the server.
    fn problem(s: State) -> String {
        match s {
            State::Waiting => "connecting".to_owned(),
            State::Active => String::new(),
            State::Failed(why) => why,
        }
    }

    /// Plugs a USB device of the phone into the server. `fd`: of its `UsbDeviceConnection`,
    /// which can be closed after this.
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_io_github_pablosoage_glidedesk_NativeSession_nativeUsbAdd(
        mut env: JNIEnv,
        _c: JClass,
        h: jlong,
        id: JString,
        name: JString,
        fd: jint,
    ) {
        use std::os::fd::BorrowedFd;
        let (id, name) = (string(&mut env, &id), string(&mut env, &name));
        // SAFETY: open for as long as this call.
        let copy = (fd >= 0).then(|| unsafe { BorrowedFd::borrow_raw(fd) }.try_clone_to_owned());
        if let (Some(s), Some(Ok(fd))) = (session(h), copy) {
            s.usb.add(&id, &name, fd);
        }
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_io_github_pablosoage_glidedesk_NativeSession_nativeUsbRemove(
        mut env: JNIEnv,
        _c: JClass,
        h: jlong,
        id: JString,
    ) {
        let id = string(&mut env, &id);
        if let Some(s) = session(h) {
            s.usb.remove(&id);
        }
    }

    /// The devices added, two texts each: its id, and what is wrong with it (empty: it is in
    /// the server).
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_io_github_pablosoage_glidedesk_NativeSession_nativeUsbList(
        mut env: JNIEnv,
        _c: JClass,
        h: jlong,
    ) -> jobjectArray {
        let shares = session(h).map(|s| s.usb.list()).unwrap_or_default();
        let list: Vec<String> = shares
            .into_iter()
            .flat_map(|s| [s.id, problem(s.state)])
            .collect();
        string_array(&mut env, &list)
    }

    /// Shares a folder of the phone with the server: `here:/path`, or `here-ro:/path` to let
    /// nobody write.
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_io_github_pablosoage_glidedesk_NativeSession_nativeFolderAdd(
        mut env: JNIEnv,
        _c: JClass,
        h: jlong,
        spec: JString,
    ) {
        let spec = Spec::parse(&string(&mut env, &spec));
        if let (Some(s), Ok(spec)) = (session(h), spec) {
            s.folders.add(spec);
        }
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_io_github_pablosoage_glidedesk_NativeSession_nativeFolderRemove(
        mut env: JNIEnv,
        _c: JClass,
        h: jlong,
        spec: JString,
    ) {
        let spec = Spec::parse(&string(&mut env, &spec));
        if let (Some(s), Ok(spec)) = (session(h), spec) {
            s.folders.remove(&spec);
        }
    }

    /// The folders added, two texts each: as they were added, and what is wrong with it (empty:
    /// it is in the server).
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_io_github_pablosoage_glidedesk_NativeSession_nativeFolderList(
        mut env: JNIEnv,
        _c: JClass,
        h: jlong,
    ) -> jobjectArray {
        let list = session(h).map(|s| s.folders.list()).unwrap_or_default();
        let list: Vec<String> = list
            .into_iter()
            .flat_map(|f| [f.spec.to_string(), problem(f.state)])
            .collect();
        string_array(&mut env, &list)
    }

    /// Asks the server to take the phone's microphone, or not any more.
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_io_github_pablosoage_glidedesk_NativeSession_nativeMicrophone(
        _env: JNIEnv,
        _c: JClass,
        h: jlong,
        on: jboolean,
    ) {
        send(h, Input::Microphone(on != 0));
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_io_github_pablosoage_glidedesk_NativeSession_nativeMicrophoneOn(
        _env: JNIEnv,
        _c: JClass,
        h: jlong,
    ) -> jboolean {
        session(h).is_some_and(|s| s.status.lock().unwrap().microphone).into()
    }

    /// Text copied on the phone, and its HTML (empty if it has none).
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_io_github_pablosoage_glidedesk_NativeSession_nativeClipboard(
        mut env: JNIEnv,
        _c: JClass,
        h: jlong,
        text: JString,
        html: JString,
    ) {
        let text = Some(string(&mut env, &text));
        let html = Some(string(&mut env, &html)).filter(|h| !h.is_empty());
        send(
            h,
            Input::Content(glidedesk_client::Content {
                text,
                html,
                png: None,
            }),
        );
    }

    fn paths(env: &mut JNIEnv, paths: &JObjectArray) -> Vec<std::path::PathBuf> {
        let mut list = Vec::new();
        for i in 0..env.get_array_length(paths).unwrap_or(0) {
            if let Ok(o) = env.get_object_array_element(paths, i) {
                list.push(string(env, &JString::from(o)).into());
            }
        }
        list
    }

    /// Files copied on the phone, copied into the app's cache first (paths).
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_io_github_pablosoage_glidedesk_NativeSession_nativeFiles(
        mut env: JNIEnv,
        _c: JClass,
        h: jlong,
        files: JObjectArray,
    ) {
        let list = paths(&mut env, &files);
        if !list.is_empty() {
            send(h, Input::Files(list));
        }
    }

    /// Files for the server's downloads folder, from the app's cache too.
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_io_github_pablosoage_glidedesk_NativeSession_nativeSendFiles(
        mut env: JNIEnv,
        _c: JClass,
        h: jlong,
        files: JObjectArray,
    ) {
        let list = paths(&mut env, &files);
        if !list.is_empty() {
            send(h, Input::SendFiles(list));
        }
    }

    /// Files the server sent since the last call, or null.
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_io_github_pablosoage_glidedesk_NativeSession_nativeTakeReceived(
        mut env: JNIEnv,
        _c: JClass,
        h: jlong,
    ) -> jobjectArray {
        let files = session(h)
            .map(|s| std::mem::take(&mut s.status.lock().unwrap().received))
            .unwrap_or_default();
        if files.is_empty() {
            return std::ptr::null_mut();
        }
        string_array(&mut env, &files)
    }

    /// Something to tell the user since the last call, or null.
    #[unsafe(no_mangle)]
    pub extern "system" fn Java_io_github_pablosoage_glidedesk_NativeSession_nativeTakeNotice(
        env: JNIEnv,
        _c: JClass,
        h: jlong,
    ) -> jstring {
        let notice = session(h).and_then(|s| s.status.lock().unwrap().notice.take());
        notice
            .and_then(|n| env.new_string(n).ok())
            .map_or(std::ptr::null_mut(), |s| s.into_raw())
    }

    #[unsafe(no_mangle)]
    pub extern "system" fn Java_io_github_pablosoage_glidedesk_NativeSession_nativeClose(
        _env: JNIEnv,
        _c: JClass,
        h: jlong,
    ) {
        if h == 0 {
            return;
        }
        // SAFETY: the handle is not used again by the Kotlin side after close.
        let s = unsafe { Box::from_raw(h as *mut Session) };
        let _ = s.input.send(Input::Disconnect);
        s.runtime.shutdown_timeout(Duration::from_secs(2));
    }
}
