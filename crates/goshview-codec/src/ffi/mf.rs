//! Windows hardware-only video decoding. Require a matching D3D11 profile
//! and DXGI output so a software MFT cannot jump ahead of the other GPU codec.
use goshview_media::Codec;
use std::mem::ManuallyDrop;
use windows::{
    Win32::{
        Foundation::{E_FAIL, HMODULE},
        Graphics::{Direct3D::D3D_DRIVER_TYPE_HARDWARE, Direct3D11::*},
        Media::MediaFoundation::*,
        System::Com::*,
    },
    core::{Interface, Result},
};

#[derive(Default)]
pub(crate) struct Frame {
    pub width: usize,
    pub height: usize,
    pub y: Vec<u8>,
    pub uv: Vec<u8>,
}

// The decode thread owns all COM objects. Release them before shutting down MF.
struct Runtime;

impl Drop for Runtime {
    fn drop(&mut self) {
        // SAFETY: created only after both startup calls succeeded on this thread.
        unsafe {
            let _ = MFShutdown();
            CoUninitialize();
        }
    }
}

struct Gpu {
    transform: IMFTransform,
    _manager: IMFDXGIDeviceManager,
    _runtime: Runtime,
}

impl Gpu {
    fn open(codec: Codec) -> Result<Self> {
        // SAFETY: objects stay on this thread. Out pointers are initialized by
        // Windows. The device manager outlives the transform using its pointer.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) {
                CoUninitialize();
                return Err(e);
            }
            let runtime = Runtime;
            let (profile, clsid) = match codec {
                Codec::H265 => (D3D11_DECODER_PROFILE_HEVC_VLD_MAIN, CLSID_MSH265DecoderMFT),
                Codec::H264 => (D3D11_DECODER_PROFILE_H264_VLD_NOFGT, CLSID_MSH264DecoderMFT),
            };
            let mut device = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )?;
            let device = device.ok_or(E_FAIL)?;
            let video: ID3D11VideoDevice = device.cast()?;
            if !(0..video.GetVideoDecoderProfileCount())
                .any(|i| video.GetVideoDecoderProfile(i) == Ok(profile))
            {
                return Err(E_FAIL.into());
            }
            let _ = device
                .cast::<ID3D11Multithread>()?
                .SetMultithreadProtected(true);
            let (mut token, mut manager) = (0, None);
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.ok_or(E_FAIL)?;
            manager.ResetDevice(&device, token)?;
            let transform: IMFTransform = CoCreateInstance(&clsid, None, CLSCTX_INPROC_SERVER)?;
            transform.GetAttributes()?.SetUINT32(&MF_LOW_LATENCY, 1)?;
            transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;
            Ok(Self {
                transform,
                _manager: manager,
                _runtime: runtime,
            })
        }
    }
}

pub(crate) fn available(codec: Codec) -> bool {
    Gpu::open(codec).is_ok()
}

pub(crate) struct Session {
    gpu: Gpu,
    size: (usize, usize),
    packet: Vec<u8>,
    time: i64,
    pixels: Vec<u8>,
}

fn nv12(transform: &IMFTransform) -> Result<()> {
    // SAFETY: use only media types returned for this transform's output stream.
    unsafe {
        for index in 0..64 {
            let format = transform.GetOutputAvailableType(0, index)?;
            if format.GetGUID(&MF_MT_SUBTYPE)? == MFVideoFormat_NV12 {
                return transform.SetOutputType(0, &format, 0);
            }
        }
    }
    Err(E_FAIL.into())
}

impl Session {
    pub(crate) fn new(codec: Codec, sets: &[&[u8]]) -> Option<Self> {
        let (subtype, (width, height)) = match codec {
            Codec::H264 => (
                MFVideoFormat_H264,
                crate::h264::Sps::parse(sets.first()?.get(1..)?)
                    .ok()?
                    .size(),
            ),
            Codec::H265 => (
                MFVideoFormat_HEVC,
                crate::h265::Sps::parse(sets.get(1)?.get(2..)?).ok()?.size(),
            ),
        };
        let gpu = Gpu::open(codec).ok()?;
        let transform = &gpu.transform;
        // SAFETY: the media type is retained by SetInputType. No async callbacks.
        unsafe {
            let input = MFCreateMediaType().ok()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).ok()?;
            input.SetGUID(&MF_MT_SUBTYPE, &subtype).ok()?;
            input
                .SetUINT64(
                    &MF_MT_FRAME_SIZE,
                    (u64::from(width) << 32) | u64::from(height),
                )
                .ok()?;
            input
                .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .ok()?;
            transform.SetInputType(0, &input, 0).ok()?;
            nv12(transform).ok()?;
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .ok()?;
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .ok()?;
        }
        let mut packet = Vec::new();
        for set in sets {
            packet.extend_from_slice(&[0, 0, 0, 1]);
            packet.extend_from_slice(set);
        }
        Some(Self {
            gpu,
            size: (width as usize, height as usize),
            packet,
            time: 0,
            pixels: Vec::new(),
        })
    }

    pub(crate) fn decode(
        &mut self,
        mut sample: &[u8],
        frame: &mut Frame,
    ) -> std::result::Result<bool, i32> {
        while !sample.is_empty() {
            let (len, rest) = sample.split_first_chunk::<4>().ok_or(-1)?;
            let (unit, rest) = rest
                .split_at_checked(u32::from_be_bytes(*len) as usize)
                .ok_or(-1)?;
            self.packet.extend_from_slice(&[0, 0, 0, 1]);
            self.packet.extend_from_slice(unit);
            sample = rest;
        }
        let result = self.process(frame);
        self.packet.clear();
        result.map_err(|e| e.code().0)
    }

    fn process(&mut self, frame: &mut Frame) -> Result<bool> {
        let transform = &self.gpu.transform;
        let length = u32::try_from(self.packet.len()).map_err(|_| E_FAIL)?;
        // SAFETY: the locked buffer is freshly allocated for exactly this many
        // bytes. All returned COM references, including events, are consumed once.
        unsafe {
            let bytes = MFCreateMemoryBuffer(length)?;
            let mut dst = std::ptr::null_mut();
            bytes.Lock(&mut dst, None, None)?;
            std::ptr::copy_nonoverlapping(self.packet.as_ptr(), dst, self.packet.len());
            bytes.Unlock()?;
            bytes.SetCurrentLength(length)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&bytes)?;
            sample.SetSampleTime(self.time)?;
            sample.SetSampleDuration(166_667)?;
            self.time += 166_667;
            transform.ProcessInput(0, &sample, 0)?;
            for _ in 0..3 {
                let mut out = [MFT_OUTPUT_DATA_BUFFER::default()];
                let result = transform.ProcessOutput(0, &mut out, &mut 0);
                let sample = ManuallyDrop::take(&mut out[0].pSample);
                drop(ManuallyDrop::take(&mut out[0].pEvents));
                match result {
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        nv12(transform)?;
                        continue;
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(false),
                    other => other?,
                }
                let buffer = sample.ok_or(E_FAIL)?.GetBufferByIndex(0)?;
                buffer.cast::<IMFDXGIBuffer>()?;
                let image: IMF2DBuffer = buffer.cast()?;
                let size = transform
                    .GetOutputCurrentType(0)?
                    .GetUINT64(&MF_MT_FRAME_SIZE)?;
                let (stride, rows) = ((size >> 32) as usize, size as u32 as usize);
                let (width, height) = self.size;
                let len = image.GetContiguousLength()? as usize;
                if stride < width
                    || rows < height
                    || stride > 16384
                    || rows > 16384
                    || width % 2 != 0
                    || height % 2 != 0
                    || len != stride * rows * 3 / 2
                {
                    return Err(E_FAIL.into());
                }
                self.pixels.resize(len, 0);
                image.ContiguousCopyTo(&mut self.pixels)?;
                let (y, uv) = self.pixels.split_at(stride * rows);
                frame.width = width;
                frame.height = height;
                for (dest, src, count) in
                    [(&mut frame.y, y, height), (&mut frame.uv, uv, height / 2)]
                {
                    dest.clear();
                    for row in src.chunks_exact(stride).take(count) {
                        dest.extend_from_slice(&row[..width]);
                    }
                }
                return Ok(true);
            }
        }
        Err(E_FAIL.into())
    }
}
