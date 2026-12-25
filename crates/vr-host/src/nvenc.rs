//! NVENC on the Direct3D 11 device, for the VR video: HEVC, one reference, no reordering,
//! lost pictures invalidated instead of answered with a keyframe. The settings follow the
//! desktop host's (`crates/host/src/nvenc.rs`), whose encoder takes CUDA memory.

use std::ffi::c_void;
use std::ptr;

use anyhow::{Context, Result, bail};
use nvenc_sys as nv;
use tracing::{info, warn};
use windows::core::Interface;

use crate::gpu::{Gpu, SLOTS, Slots};

/// About the QP of a frame that fits under the ceiling. Finer than the desktop's: the
/// lenses magnify the picture.
const TARGET_QUALITY: u8 = 21;
/// Pictures kept in the DPB: a loss up to this many back is recovered without a keyframe.
const DPB: u32 = 6;

pub struct Encoded {
    pub data: Vec<u8>,
    pub keyframe: bool,
    /// The first picture after an invalidation.
    pub recovery: bool,
}

pub struct Encoder {
    f: nv::NV_ENCODE_API_FUNCTION_LIST,
    enc: *mut c_void,
    inputs: [nv::NV_ENC_REGISTERED_PTR; SLOTS],
    bitstream: nv::NV_ENC_OUTPUT_PTR,
    size: (u32, u32),
    ten_bit: bool,
    fps: u32,
    bitrate: u32,
    split: u32,
    invalidation: bool,
    force_idr: bool,
    recovery: bool,
    /// The next frame's number: the one the network gives it too.
    next: u32,
    /// Losses before this frame are covered by an earlier invalidation or keyframe.
    recovered_from: u32,
    _lib: libloading::Library,
}

// SAFETY: the raw handles are only used by the thread that owns the encoder.
unsafe impl Send for Encoder {}

fn check(status: nv::NVENCSTATUS, what: &str) -> Result<()> {
    if status != nv::NV_ENC_SUCCESS {
        bail!("{what} failed with NVENCSTATUS {status}");
    }
    Ok(())
}

macro_rules! call {
    ($self:expr, $name:ident, $($arg:expr),*) => {{
        let f = $self.f.$name.context(concat!(stringify!($name), " missing"))?;
        // SAFETY: arguments are valid NVENC structures with their version fields set.
        check(unsafe { f($($arg),*) }, stringify!($name))
    }};
}

impl Encoder {
    /// `next`: the number of the first frame.
    pub fn new(gpu: &Gpu, slots: &Slots, fps: f32, bitrate: u32, next: u32) -> Result<Self> {
        let mut f = nv::NV_ENCODE_API_FUNCTION_LIST {
            version: nv::NV_ENCODE_API_FUNCTION_LIST_VER,
            ..Default::default()
        };
        // SAFETY: the NVIDIA driver's library; the symbol has the header's type.
        let lib = unsafe {
            // From System32 only: never one left next to the program.
            let lib = libloading::os::windows::Library::load_with_flags(
                "nvEncodeAPI64.dll",
                libloading::os::windows::LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
            .map(libloading::Library::from)
                .context("loading nvEncodeAPI64.dll (NVIDIA driver)")?;
            let create: libloading::Symbol<nv::PFN_NvEncodeAPICreateInstance> =
                lib.get(b"NvEncodeAPICreateInstance\0")?;
            check(create(&mut f), "NvEncodeAPICreateInstance")?;
            lib
        };
        let mut this = Self {
            f,
            enc: ptr::null_mut(),
            inputs: [ptr::null_mut(); SLOTS],
            bitstream: ptr::null_mut(),
            size: slots.format.size(),
            ten_bit: slots.format.ten_bit,
            fps: fps.round().max(1.0) as u32,
            bitrate,
            split: nv::NV_ENC_SPLIT_DISABLE_MODE as u32,
            invalidation: false,
            force_idr: true,
            recovery: false,
            next,
            recovered_from: next,
            _lib: lib,
        };
        let mut open = nv::NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS {
            version: nv::NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER,
            deviceType: nv::NV_ENC_DEVICE_TYPE_DIRECTX,
            device: gpu.device.as_raw(),
            apiVersion: nv::NVENCAPI_VERSION,
            ..Default::default()
        };
        call!(this, nvEncOpenEncodeSessionEx, &mut open, &mut this.enc)?;
        if this.ten_bit && this.cap(nv::NV_ENC_CAPS_SUPPORT_10BIT_ENCODE)? == 0 {
            bail!("this GPU does not encode 10-bit HEVC (connect with --eight-bit)");
        }
        let widest = this.cap(nv::NV_ENC_CAPS_WIDTH_MAX)? as u32;
        if this.size.0 > widest {
            bail!(
                "the video is {} pixels wide, this GPU encodes up to {widest}",
                this.size.0
            );
        }
        this.invalidation = this.cap(nv::NV_ENC_CAPS_SUPPORT_REF_PIC_INVALIDATION)? > 0;
        // Two encoder units (4070 Ti and up) share each frame: about half the time.
        let engines = this.cap(nv::NV_ENC_CAPS_NUM_ENCODER_ENGINES).unwrap_or(1);
        if engines > 1 && std::env::var_os("GLIDEDESK_VR_NO_SPLIT").is_none() {
            this.split = nv::NV_ENC_SPLIT_TWO_FORCED_MODE as u32;
        }
        let mut config = nv::NV_ENC_CONFIG::default();
        let mut init = this.params(&mut config)?;
        init.encodeConfig = &mut config;
        call!(this, nvEncInitializeEncoder, this.enc, &mut init)?;
        for i in 0..SLOTS {
            let mut reg = nv::NV_ENC_REGISTER_RESOURCE {
                version: nv::NV_ENC_REGISTER_RESOURCE_VER,
                resourceType: nv::NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX,
                width: this.size.0,
                height: this.size.1,
                resourceToRegister: slots.slots[i].texture.as_raw(),
                bufferFormat: this.format(),
                bufferUsage: nv::NV_ENC_INPUT_IMAGE,
                ..Default::default()
            };
            call!(this, nvEncRegisterResource, this.enc, &mut reg)?;
            this.inputs[i] = reg.registeredResource;
        }
        let mut bs = nv::NV_ENC_CREATE_BITSTREAM_BUFFER {
            version: nv::NV_ENC_CREATE_BITSTREAM_BUFFER_VER,
            ..Default::default()
        };
        call!(this, nvEncCreateBitstreamBuffer, this.enc, &mut bs)?;
        this.bitstream = bs.bitstreamBuffer;
        info!(
            width = this.size.0,
            height = this.size.1,
            fps = this.fps,
            mbps = bitrate / 1_000_000,
            ten_bit = this.ten_bit,
            engines,
            invalidation = this.invalidation,
            "NVENC ready"
        );
        Ok(this)
    }

    fn format(&self) -> nv::NV_ENC_BUFFER_FORMAT {
        if self.ten_bit {
            nv::NV_ENC_BUFFER_FORMAT_YUV420_10BIT
        } else {
            nv::NV_ENC_BUFFER_FORMAT_NV12
        }
    }

    fn cap(&self, which: nv::NV_ENC_CAPS) -> Result<i32> {
        let mut param = nv::NV_ENC_CAPS_PARAM {
            version: nv::NV_ENC_CAPS_PARAM_VER,
            capsToQuery: which,
            ..Default::default()
        };
        let mut value = 0;
        call!(
            self,
            nvEncGetEncodeCaps,
            self.enc,
            nv::NV_ENC_CODEC_HEVC_GUID,
            &mut param,
            &mut value
        )?;
        Ok(value)
    }

    fn params(&self, config: &mut nv::NV_ENC_CONFIG) -> Result<nv::NV_ENC_INITIALIZE_PARAMS> {
        let mut preset = nv::NV_ENC_PRESET_CONFIG {
            version: nv::NV_ENC_PRESET_CONFIG_VER,
            presetCfg: nv::NV_ENC_CONFIG {
                version: nv::NV_ENC_CONFIG_VER,
                ..Default::default()
            },
            ..Default::default()
        };
        call!(
            self,
            nvEncGetEncodePresetConfigEx,
            self.enc,
            nv::NV_ENC_CODEC_HEVC_GUID,
            nv::NV_ENC_PRESET_P1_GUID,
            nv::NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY,
            &mut preset
        )?;
        *config = preset.presetCfg;
        config.version = nv::NV_ENC_CONFIG_VER;
        config.gopLength = nv::NVENC_INFINITE_GOPLENGTH;
        config.frameIntervalP = 1;
        // Constant quality under a ceiling, with one frame of buffer: no frame takes longer
        // to send than its share of the link.
        let rc = &mut config.rcParams;
        rc.set_zeroReorderDelay(1);
        rc.rateControlMode = nv::NV_ENC_PARAMS_RC_VBR;
        rc.targetQuality = TARGET_QUALITY;
        rc.averageBitRate = 0;
        rc.maxBitRate = self.bitrate;
        rc.vbvBufferSize = self.bitrate / self.fps;
        rc.vbvInitialDelay = rc.vbvBufferSize;
        if self.ten_bit {
            config.profileGUID = nv::NV_ENC_HEVC_PROFILE_MAIN10_GUID;
        }
        // SAFETY: the union member matches the codec.
        unsafe {
            let h = &mut config.encodeCodecConfig.hevcConfig;
            h.idrPeriod = nv::NVENC_INFINITE_GOPLENGTH;
            h.set_repeatSPSPPS(1);
            h.set_chromaFormatIDC(1);
            let depth = if self.ten_bit {
                nv::NV_ENC_BIT_DEPTH_10
            } else {
                nv::NV_ENC_BIT_DEPTH_8
            };
            h.inputBitDepth = depth;
            h.outputBitDepth = depth;
            if self.invalidation {
                h.maxNumRefFramesInDPB = DPB;
                h.numRefL0 = nv::NV_ENC_NUM_REF_FRAMES_1;
            }
            let v = &mut h.hevcVUIParameters;
            v.videoSignalTypePresentFlag = 1;
            v.videoFullRangeFlag = 1;
            v.colourDescriptionPresentFlag = 1;
            v.colourPrimaries = nv::NV_ENC_VUI_COLOR_PRIMARIES_BT709;
            v.transferCharacteristics = nv::NV_ENC_VUI_TRANSFER_CHARACTERISTIC_BT709;
            v.colourMatrix = nv::NV_ENC_VUI_MATRIX_COEFFS_BT709;
        }
        let mut init = nv::NV_ENC_INITIALIZE_PARAMS {
            version: nv::NV_ENC_INITIALIZE_PARAMS_VER,
            encodeGUID: nv::NV_ENC_CODEC_HEVC_GUID,
            presetGUID: nv::NV_ENC_PRESET_P1_GUID,
            encodeWidth: self.size.0,
            encodeHeight: self.size.1,
            darWidth: self.size.0,
            darHeight: self.size.1,
            frameRateNum: self.fps,
            frameRateDen: 1,
            enablePTD: 1,
            tuningInfo: nv::NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY,
            ..Default::default()
        };
        init.set_splitEncodeMode(self.split);
        Ok(init)
    }

    /// Changes the bitrate ceiling in place (no keyframe).
    pub fn set_bitrate(&mut self, bps: u32) -> Result<()> {
        if self.bitrate == bps {
            return Ok(());
        }
        self.bitrate = bps;
        let mut config = nv::NV_ENC_CONFIG::default();
        let mut init = self.params(&mut config)?;
        init.encodeConfig = &mut config;
        let mut re = nv::NV_ENC_RECONFIGURE_PARAMS {
            version: nv::NV_ENC_RECONFIGURE_PARAMS_VER,
            reInitEncodeParams: init,
            ..Default::default()
        };
        call!(self, nvEncReconfigureEncoder, self.enc, &mut re)
    }

    pub fn request_keyframe(&mut self) {
        self.force_idr = true;
    }

    /// Frames from `first` on were lost: the next one references none of them (or is a
    /// keyframe, when that is not possible any more).
    pub fn invalidate_from(&mut self, first: u32) {
        let behind = self.next.wrapping_sub(first);
        if self.force_idr || behind == 0 || behind > u32::MAX / 2 {
            return;
        }
        if self.recovered_from.wrapping_sub(first).wrapping_sub(1) < u32::MAX / 2 {
            return; // from before the last recovery
        }
        if !self.invalidation || behind >= DPB {
            self.force_idr = true;
            return;
        }
        for i in 0..behind {
            let n = first.wrapping_add(i);
            if let Err(e) = self.invalidate(n) {
                warn!(%e, "Invalidating a reference failed");
                self.force_idr = true;
                return;
            }
        }
        self.recovery = true;
        self.recovered_from = self.next;
    }

    fn invalidate(&self, n: u32) -> Result<()> {
        call!(self, nvEncInvalidateRefFrames, self.enc, u64::from(n))
    }

    /// Encodes a slot. The frame's number is the one `new` was given, plus one each time.
    pub fn encode(&mut self, slot: usize) -> Result<Encoded> {
        let mut map = nv::NV_ENC_MAP_INPUT_RESOURCE {
            version: nv::NV_ENC_MAP_INPUT_RESOURCE_VER,
            registeredResource: self.inputs[slot],
            ..Default::default()
        };
        call!(self, nvEncMapInputResource, self.enc, &mut map)?;
        let mut pic = nv::NV_ENC_PIC_PARAMS {
            version: nv::NV_ENC_PIC_PARAMS_VER,
            inputWidth: self.size.0,
            inputHeight: self.size.1,
            inputPitch: self.size.0,
            inputBuffer: map.mappedResource,
            outputBitstream: self.bitstream,
            bufferFmt: self.format(),
            pictureStruct: nv::NV_ENC_PIC_STRUCT_FRAME,
            frameIdx: self.next,
            inputTimeStamp: u64::from(self.next),
            ..Default::default()
        };
        if self.force_idr {
            pic.encodePicFlags =
                (nv::NV_ENC_PIC_FLAG_FORCEIDR | nv::NV_ENC_PIC_FLAG_OUTPUT_SPSPPS) as u32;
        }
        let out = self.run(&mut pic);
        call!(self, nvEncUnmapInputResource, self.enc, map.mappedResource)?;
        if let Ok(e) = &out {
            if e.keyframe {
                self.recovered_from = self.next;
            }
            self.next = self.next.wrapping_add(1);
            self.force_idr = false;
            self.recovery = false;
        }
        out
    }

    fn run(&self, pic: &mut nv::NV_ENC_PIC_PARAMS) -> Result<Encoded> {
        call!(self, nvEncEncodePicture, self.enc, pic)?;
        let mut lock = nv::NV_ENC_LOCK_BITSTREAM {
            version: nv::NV_ENC_LOCK_BITSTREAM_VER,
            outputBitstream: self.bitstream,
            ..Default::default()
        };
        call!(self, nvEncLockBitstream, self.enc, &mut lock)?;
        // SAFETY: NVENC guarantees the locked pointer covers bitstreamSizeInBytes.
        let data = unsafe {
            std::slice::from_raw_parts(
                lock.bitstreamBufferPtr as *const u8,
                lock.bitstreamSizeInBytes as usize,
            )
        }
        .to_vec();
        let keyframe = lock.pictureType == nv::NV_ENC_PIC_TYPE_IDR;
        call!(self, nvEncUnlockBitstream, self.enc, self.bitstream)?;
        Ok(Encoded {
            data,
            keyframe,
            recovery: self.recovery,
        })
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        if self.enc.is_null() {
            return;
        }
        // SAFETY: handles of this session, released once, before the session.
        unsafe {
            if let (Some(f), false) = (self.f.nvEncDestroyBitstreamBuffer, self.bitstream.is_null())
            {
                f(self.enc, self.bitstream);
            }
            if let Some(f) = self.f.nvEncUnregisterResource {
                for r in self.inputs.into_iter().filter(|r| !r.is_null()) {
                    f(self.enc, r);
                }
            }
            if let Some(f) = self.f.nvEncDestroyEncoder {
                f(self.enc);
            }
        }
    }
}
