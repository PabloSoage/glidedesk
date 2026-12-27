# Third-party code

| Component | Where | License |
|---|---|---|
| NVIDIA Video Codec SDK header `nvEncodeAPI.h` 13.0, from FFmpeg's [nv-codec-headers](https://github.com/FFmpeg/nv-codec-headers) n13.0.19.0 | `crates/nvenc-sys/include/` | MIT (notice in the file) |
| [OpenVR SDK](https://github.com/ValveSoftware/openvr) 2.18.4 headers | `third_party/openvr/` | BSD-3-Clause (`LICENSE` beside them) |
| [IronRDP](https://github.com/Devolutions/IronRDP) | dependency | MIT or Apache-2.0 |
| [pipewire-rs](https://gitlab.freedesktop.org/pipewire/pipewire-rs) | dependency | MIT |
| [WinFsp](https://winfsp.dev) (Bill Zissimopoulos) | installed separately to mount shared folders on Windows, not shipped; its library is loaded when it is needed | GPL-3.0 with a FLOSS exception |
| [winfsp](https://github.com/SnowflakePowered/winfsp-rs) bindings | dependency on Windows, with WinFsp's import library | GPL-3.0; bindings LGPL-3.0 |
| [fuser](https://github.com/cberner/fuser) | dependency on Linux (mounting shared folders) | MIT |
| [cap-std](https://github.com/bytecodealliance/cap-std) | dependency (shared folders cannot be left) | Apache-2.0 WITH LLVM-exception, Apache-2.0 or MIT |
| [zbus](https://github.com/dbus2/zbus) | dependency | MIT |
| [cudarc](https://github.com/coreylowman/cudarc) | dependency | MIT or Apache-2.0 |
| [ash](https://github.com/ash-rs/ash) (Vulkan bindings) | host dependency (`vulkan-video` feature) | MIT or Apache-2.0 |
| [FFmpeg](https://ffmpeg.org) (libavcodec, libavutil) | host encoders (system library); desktop client decoders, linked statically into the Windows build (vcpkg, decoders only, no GPL parts) | LGPL-2.1-or-later |
| [str0m](https://github.com/algesten/str0m) (WebRTC) | host dependency (web front end) | MIT |
| [opus](https://github.com/SpaceManiac/opus-rs) bindings, libopus | host dependency (web front end sound) | MIT or Apache-2.0; libopus BSD-3-Clause |
| [rusty_enet](https://github.com/jabuwu/rusty_enet) (ENet 1.3 in Rust) | host dependency (Moonlight control stream) | MIT |
| [evdev](https://github.com/cmr/evdev) | host dependency on Linux (virtual gamepads through uinput) | Apache-2.0 OR MIT |
| [vigem-client](https://github.com/CasualX/vigem-client) | host dependency on Windows (virtual gamepads through ViGEmBus) | MIT |
| [SudoVDA](https://github.com/SudoMaker/SudoVDA) virtual display driver | installed separately for `--virtual-display` on Windows, not shipped; its control codes and structures (`Common/Include/sudovda-ioctl.h`, commit `a4b09fa`) are in `crates/host/src/winvdisplay.rs` | MIT |
| [inputtino](https://github.com/games-on-whales/inputtino) DualSense report descriptor and feature reports | `crates/host/src/gamestream/dualsense.rs` | MIT (notice in the file) |
| `crates/desktop/src/probe.hevc`: a 256×144 HEVC test frame made with FFmpeg's `testsrc2` | desktop client | generated, no license |
| [Shizuku API](https://github.com/RikkaApps/Shizuku-API) 13.1.5 (`dev.rikka.shizuku:api`, `:provider`) | Android app dependency (the phone server's privileged helper as a user service) | MIT |
| [scrcpy](https://github.com/Genymobile/scrcpy) server: hidden API calls for displays and input, the encoder format | adapted into `android/app/src/main/java/io/github/pablosoage/glidedesk/shell/` and `server/VideoEncoder.kt` (see below) | Apache-2.0 (notice in the files) |

Code adapted from [Sunshine](https://github.com/LizardByte/Sunshine) or
[Moonlight](https://github.com/moonlight-stream) (GPL-3.0) is listed here with the source file
and commit, and marked in the file header.

| Our file | Adapted from | Commit |
|---|---|---|
| `crates/host/src/gamestream/pair.rs` (GameStream pairing) | Sunshine `src/nvhttp.cpp`, `src/crypto.cpp` | `224c6be` |
| `crates/host/src/gamestream/mod.rs` (`/serverinfo`, `/applist`, version strings, codec bits) | Sunshine `src/nvhttp.cpp`, `src/nvhttp.h`; moonlight-common-c `src/Limelight.h` | `224c6be`; `b4ee1ce` |
| `crates/host/src/gamestream/identity.rs` (RSA-2048 self-signed identity) | Sunshine `src/httpcommon.cpp` | `224c6be` |
| `crates/host/src/gamestream/mod.rs` (`/launch`, `/resume`, `/cancel`) | Sunshine `src/nvhttp.cpp` | `224c6be` |
| `crates/host/src/gamestream/rtsp.rs` (RTSP handshake, `DESCRIBE` SDP, Opus layouts) | Sunshine `src/rtsp.cpp`, `src/audio.cpp`; moonlight-common-c `src/RtspConnection.c`, `src/SdpGenerator.c` | `224c6be`; `b4ee1ce` |
| `crates/host/src/gamestream/stream.rs` (video packets, frame header, ports, video encryption) | Sunshine `src/stream.cpp`; moonlight-common-c `src/Video.h`, `src/RtpVideoQueue.c`, `src/VideoDepacketizer.c` | `224c6be`; `b4ee1ce` |
| `crates/host/src/gamestream/control.rs` (control stream encryption, message types) | Sunshine `src/stream.cpp`; moonlight-common-c `src/ControlStream.c` | `224c6be`; `b4ee1ce` |
| `crates/host/src/gamestream/audio.rs` (audio packets, encryption, Opus layouts and bitrates) | Sunshine `src/stream.cpp`, `src/audio.cpp`; moonlight-common-c `src/AudioStream.c`, `src/RtpAudioQueue.c` | `224c6be`; `b4ee1ce` |
| `crates/host/src/gamestream/fec.rs` (Reed-Solomon parity: GF(2^8) 0x11d, Cauchy matrix) | [nanors](https://github.com/sleepybishop/nanors) `rs.c` (MIT); Sunshine `src/stream.cpp` (`fec::encode`, which fields parity covers) | `a9b1636`; `224c6be` |
| `crates/host/src/gamestream/input.rs` (input message layouts) | moonlight-common-c `src/Input.h`, `src/InputStream.c`; Sunshine `src/input.cpp` | `b4ee1ce`; `224c6be` |
| `crates/host/src/gamestream/gamepad.rs` (controller message, button bits, rumble message) | moonlight-common-c `src/Input.h`, `src/Limelight.h`, `src/ControlStream.c`; Sunshine `src/input.cpp`, `src/stream.cpp` | `b4ee1ce`; `224c6be` |
| `crates/host/src/wind3d.rs` (FFmpeg D3D11VA device around our own `ID3D11Device`, QSV device derived from it, render-target frames, QSV frames mapped to D3D11 to be written) | Sunshine `src/video.cpp`, `src/platform/windows/display_vram.cpp` | `224c6be` |
| `crates/host/src/gamestream/dualsense.rs` (virtual DualSense over UHID: report descriptor, feature and input reports, rumble) | [inputtino](https://github.com/games-on-whales/inputtino) `src/uhid/joypad_ps5.cpp`, `src/uhid/include/uhid/ps5.hpp` (MIT) | `d28ec79` |
| `crates/host/src/winservice.rs` (service starting the host in the console session with its SYSTEM token, job object, restart on console session changes) | Sunshine `tools/sunshinesvc.cpp` | `224c6be` |
| `crates/host/src/winsession.rs` (following the input desktop before duplication and SendInput; SeIncreaseBasePriorityPrivilege, realtime GPU priority and `SetGPUThreadPriority`) | Sunshine `src/platform/windows/misc.cpp` (`syncThreadDesktop`), `src/platform/windows/display_base.cpp` | `224c6be` |
| `crates/host/src/winvdisplay.rs` (SudoVDA control: opening the device, watchdog ping, the new monitor's GDI name, its mode) | [Apollo](https://github.com/ClassicOldSong/Apollo) `third-party/sudovda/sudovda.h`, `src/platform/windows/virtual_display.cpp` (GPL-3.0) | `adc5c5a` |
| `android/.../shell/Hidden.kt` (shell context, mirror and new displays through `DisplayManager` and `SurfaceControl`) | [scrcpy](https://github.com/Genymobile/scrcpy) `server/.../FakeContext.java`, `wrappers/DisplayManager.java`, `wrappers/SurfaceControl.java`, `video/ScreenCapture.java`, `video/NewDisplayCapture.java` (Apache-2.0) | `c939183` |
| `android/.../shell/ShellInput.kt` (touch, mouse, scroll and key injection) | scrcpy `server/.../control/Controller.java`, `device/Device.java`, `wrappers/InputManager.java` (Apache-2.0) | `c939183` |
| `android/.../shell/ShellMain.kt` (content provider lookup and call from the shell user) | scrcpy `server/.../wrappers/ActivityManager.java`, `wrappers/ContentProvider.java` (Apache-2.0) | `c939183` |
| `android/.../server/VideoEncoder.kt` (MediaCodec surface encoder format, output loop) | scrcpy `server/.../video/SurfaceEncoder.java` (Apache-2.0) | `c939183` |

The native protocol's reference-frame invalidation follows Sunshine `src/nvenc/nvenc_base.cpp` and
moonlight-common-c `src/ControlStream.c` (design, no code copied).

The Vulkan Video encoder (`crates/host/src/vkenc.rs`) follows the call sequence of FFmpeg
`libavcodec/vulkan_encode.c`, `vulkan_encode_h264.c`, `vulkan_encode_h265.c` (LGPL-2.1-or-later,
commit `7fdb4c2`) and the Khronos
[Vulkan-Video-Samples](https://github.com/KhronosGroup/Vulkan-Video-Samples) encoder
(Apache-2.0, commit `9239ae2`); no code copied.
