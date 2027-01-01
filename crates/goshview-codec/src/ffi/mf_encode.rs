//! Windows Media Foundation H.264 and HEVC encoding.
//!
//! Hardware MFTs are preferred (with a D3D11 DXGI device manager); for H.264
//! the built-in Windows software MFT is used if no hardware encoder activates.

use std::mem::ManuallyDrop;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use goshview_media::{Codec, EncoderConfig, Frame};
use windows::Win32::Foundation::{E_FAIL, HMODULE};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Multithread,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonBufferSize, CODECAPI_AVEncCommonMaxBitRate,
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncH264CABACEnable, CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize,
    CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode, ICodecAPI, IMFActivate,
    IMFMediaEventGenerator, IMFShutdown, IMFTransform, MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS,
    MEError, METransformHaveOutput, METransformNeedInput, MF_E_NO_EVENTS_AVAILABLE,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_EVENT_FLAG_NO_WAIT,
    MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_MT_TRANSFER_FUNCTION,
    MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_VIDEO_PRIMARIES, MF_MT_YUV_MATRIX, MF_TRANSFORM_ASYNC,
    MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION, MFCreateDXGIDeviceManager, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFNominalRange_16_235,
    MFSTARTUP_NOSOCKET, MFSampleExtension_CleanPoint, MFStartup, MFT_CATEGORY_VIDEO_ENCODER,
    MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT,
    MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_END_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_DATA_BUFFER_INCOMPLETE, MFT_OUTPUT_DATA_BUFFER_NO_SAMPLE,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive, MFVideoPrimaries_BT709, MFVideoTransFunc_709,
    MFVideoTransFunc_sRGB, MFVideoTransferMatrix_BT709, eAVEncCommonRateControlMode_CBR,
    eAVEncCommonRateControlMode_PeakConstrainedVBR, eAVEncH264VProfile_Base,
    eAVEncH264VProfile_ConstrainedBase, eAVEncH264VProfile_High, eAVEncH264VProfile_Main,
    eAVEncH265VProfile_Main_420_8,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, Interface};

use crate::convert::I420;
use crate::{BackendEncoder, EncodeError, software};

const CLSID_MS_H264_ENCODER_MFT: GUID = GUID::from_u128(0x6ca50344_051a_4ded_9779_a43305165e35);

/// Initializes COM (MTA) and Media Foundation once per process so encoders can
/// move across threads without mismatched `CoUninitialize`/`MFShutdown`.
fn ensure_mf_started() -> windows::core::Result<()> {
    static STARTED: OnceLock<Result<(), windows::core::HRESULT>> = OnceLock::new();
    let res = *STARTED.get_or_init(|| {
        // SAFETY: one-time process-wide COM MTA + Media Foundation startup.
        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            if hr.is_err() && hr.0 != -2147417850i32 {
                return Err(hr);
            }
            MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).map_err(|e| e.code())
        }
    });
    res.map_err(windows::core::Error::from)
}

fn pack_u64(hi: u32, lo: u32) -> u64 {
    (u64::from(hi) << 32) | u64::from(lo)
}

fn set_codec_u32(api: &Option<ICodecAPI>, prop: &GUID, value: u32) {
    if let Some(api) = api {
        let variant = VARIANT::from(value);
        // SAFETY: `prop` and `variant` live through the COM call.
        unsafe {
            let _ = api.SetValue(prop, &variant);
        }
    }
}

fn set_codec_bool(api: &Option<ICodecAPI>, prop: &GUID, value: bool) {
    if let Some(api) = api {
        let variant = VARIANT::from(value);
        // SAFETY: `prop` and `variant` live through the COM call.
        unsafe {
            let _ = api.SetValue(prop, &variant);
        }
    }
}

fn enumerate_and_activate(
    subtype: GUID,
    hardware: bool,
) -> windows::core::Result<Option<IMFTransform>> {
    let out_info = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: subtype,
    };
    let flags = if hardware {
        MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER
    } else {
        MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER
    };
    let mut activates: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: MFTEnumEx allocates an array of `count` IMFActivate pointers freed below.
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            flags,
            None,
            Some(&out_info),
            &mut activates,
            &mut count,
        )?;
        let mut chosen = None;
        if !activates.is_null() {
            let slice = std::slice::from_raw_parts_mut(activates, count as usize);
            for slot in slice.iter_mut() {
                if let Some(activate) = slot.take()
                    && chosen.is_none()
                    && let Ok(mft) = activate.ActivateObject::<IMFTransform>()
                {
                    chosen = Some(mft);
                }
            }
            CoTaskMemFree(Some(activates.cast()));
        }
        Ok(chosen)
    }
}

fn probe_codec(codec: Codec) -> bool {
    if ensure_mf_started().is_err() {
        return false;
    }
    let subtype = match codec {
        Codec::H264 => MFVideoFormat_H264,
        Codec::H265 => MFVideoFormat_HEVC,
    };
    if enumerate_and_activate(subtype, true)
        .ok()
        .flatten()
        .is_some()
    {
        return true;
    }
    if codec == Codec::H264 {
        if enumerate_and_activate(subtype, false)
            .ok()
            .flatten()
            .is_some()
        {
            return true;
        }
        // SAFETY: probe-creating the inbox Microsoft H.264 MFT.
        return unsafe {
            CoCreateInstance::<_, IMFTransform>(
                &CLSID_MS_H264_ENCODER_MFT,
                None,
                CLSCTX_INPROC_SERVER,
            )
            .is_ok()
        };
    }
    false
}

pub(crate) fn available(codec: Codec) -> bool {
    static H264: OnceLock<bool> = OnceLock::new();
    static H265: OnceLock<bool> = OnceLock::new();
    match codec {
        Codec::H264 => *H264.get_or_init(|| probe_codec(Codec::H264)),
        Codec::H265 => *H265.get_or_init(|| probe_codec(Codec::H265)),
    }
}

/// Media Foundation H.264 / HEVC encoder for Windows.
pub(crate) struct MfEncoder {
    transform: IMFTransform,
    codec_api: Option<ICodecAPI>,
    events: Option<IMFMediaEventGenerator>,
    input_credits: u32,
    in_stream: u32,
    out_stream: u32,
    provides_samples: bool,
    out_buffer_size: u32,
    intel_vbr: bool,
    bitrate_bps: u32,
    codec: Codec,
    picture: I420,
    nv12: Vec<u8>,
    output: Vec<u8>,
    frame_duration: i64,
    time: i64,
    keyframe_wanted: bool,
    _manager: Option<windows::Win32::Media::MediaFoundation::IMFDXGIDeviceManager>,
}

// SAFETY: `MfEncoder` is owned by a single video encoding thread (`Video::run`)
// and COM was initialized with `COINIT_MULTITHREADED`.
unsafe impl Send for MfEncoder {}

impl MfEncoder {
    pub(crate) fn new(config: &EncoderConfig) -> Result<Self, EncodeError> {
        if config.hdr {
            return Err(EncodeError::Unsupported(
                "Media Foundation HDR is not enabled",
            ));
        }
        let software::Settings {
            width,
            height,
            fps,
            bitrate_bps,
        } = software::sized(config)?;
        Self::open(
            config.codec,
            width,
            height,
            fps,
            bitrate_bps,
            config.h264_profile_idc,
            true,
        )
        .map_err(|_| EncodeError::Start("Media Foundation encoder failed to start"))
    }

    fn open(
        codec: Codec,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
        h264_profile_idc: u8,
        try_hardware: bool,
    ) -> windows::core::Result<Self> {
        ensure_mf_started()?;
        let subtype = match codec {
            Codec::H264 => MFVideoFormat_H264,
            Codec::H265 => MFVideoFormat_HEVC,
        };

        let mut hardware = try_hardware;
        let hw_mft = if try_hardware {
            enumerate_and_activate(subtype, true)?
        } else {
            None
        };
        let transform = match hw_mft {
            Some(mft) => mft,
            None if codec == Codec::H264 => {
                hardware = false;
                if let Some(mft) = enumerate_and_activate(subtype, false)? {
                    mft
                } else {
                    // SAFETY: inbox Microsoft H.264 software encoder CLSID.
                    unsafe {
                        CoCreateInstance(&CLSID_MS_H264_ENCODER_MFT, None, CLSCTX_INPROC_SERVER)?
                    }
                }
            }
            None => return Err(E_FAIL.into()),
        };

        // SAFETY: all COM interfaces belong to this encoder and are released in Drop order.
        unsafe {
            let mut events = None;
            if let Ok(attrs) = transform.GetAttributes()
                && attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0
            {
                attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
                events = Some(transform.cast::<IMFMediaEventGenerator>()?);
            }

            let mut manager = None;
            let mut vendor_id = 0u32;
            if hardware {
                let mut device = None;
                if D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_HARDWARE,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    None,
                )
                .is_ok()
                    && let Some(device) = device
                {
                    if let Ok(dxgi_dev) = device.cast::<IDXGIDevice>()
                        && let Ok(adapter) = dxgi_dev.GetAdapter()
                        && let Ok(desc) = adapter.GetDesc()
                    {
                        vendor_id = desc.VendorId;
                    }
                    if let Ok(mt) = device.cast::<ID3D11Multithread>() {
                        let _ = mt.SetMultithreadProtected(true);
                    }
                    let mut token = 0u32;
                    let mut dxgi_mgr = None;
                    if MFCreateDXGIDeviceManager(&mut token, &mut dxgi_mgr).is_ok()
                        && let Some(dxgi_mgr) = dxgi_mgr
                        && dxgi_mgr.ResetDevice(&device, token).is_ok()
                    {
                        let _ = transform.ProcessMessage(
                            MFT_MESSAGE_SET_D3D_MANAGER,
                            dxgi_mgr.as_raw() as usize,
                        );
                        manager = Some(dxgi_mgr);
                    }
                }
            }

            let intel_vbr = hardware && vendor_id == 0x8086;
            let nvenc_vbr = hardware && vendor_id == 0x10DE;
            let amd = hardware && vendor_id == 0x1002;

            let (mut in_stream, mut out_stream) = (0u32, 0u32);
            let (mut in_count, mut out_count) = (0u32, 0u32);
            if transform
                .GetStreamCount(&mut in_count, &mut out_count)
                .is_ok()
                && in_count > 0
                && out_count > 0
            {
                let mut in_ids = vec![0u32; in_count as usize];
                let mut out_ids = vec![0u32; out_count as usize];
                if transform.GetStreamIDs(&mut in_ids, &mut out_ids).is_ok() {
                    in_stream = in_ids[0];
                    out_stream = out_ids[0];
                }
            }

            let codec_api = transform.cast::<ICodecAPI>().ok();
            let rc_mode = if intel_vbr || nvenc_vbr {
                eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32
            } else {
                eAVEncCommonRateControlMode_CBR.0 as u32
            };
            set_codec_u32(&codec_api, &CODECAPI_AVEncCommonRateControlMode, rc_mode);
            if intel_vbr {
                set_codec_u32(
                    &codec_api,
                    &CODECAPI_AVEncCommonMaxBitRate,
                    bitrate_bps.saturating_mul(2).min(100_000_000),
                );
            } else {
                set_codec_u32(
                    &codec_api,
                    &CODECAPI_AVEncCommonBufferSize,
                    (bitrate_bps / 2).max(1),
                );
            }
            set_codec_u32(&codec_api, &CODECAPI_AVEncCommonMeanBitRate, bitrate_bps);
            if !intel_vbr {
                set_codec_u32(&codec_api, &CODECAPI_AVEncCommonMaxBitRate, bitrate_bps);
            }
            set_codec_bool(&codec_api, &CODECAPI_AVLowLatencyMode, true);
            set_codec_u32(&codec_api, &CODECAPI_AVEncMPVDefaultBPictureCount, 0);
            set_codec_u32(&codec_api, &CODECAPI_AVEncMPVGOPSize, fps.saturating_mul(4));
            if codec == Codec::H264 {
                let cabac = matches!(h264_profile_idc, 0 | 77 | 100);
                set_codec_bool(&codec_api, &CODECAPI_AVEncH264CABACEnable, cabac);
            }

            let mut sdr_transfer = if amd {
                MFVideoTransFunc_709.0 as u32
            } else {
                MFVideoTransFunc_sRGB.0 as u32
            };

            let out_type = MFCreateMediaType()?;
            out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            out_type.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
            out_type.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_bps)?;
            out_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width, height))?;
            out_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps, 1))?;
            out_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))?;
            out_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            let _ = out_type.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32);
            let _ = out_type.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32);
            let _ = out_type.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32);

            let apply_out = |transfer: u32| -> windows::core::Result<()> {
                let _ = out_type.SetUINT32(&MF_MT_TRANSFER_FUNCTION, transfer);
                if codec == Codec::H265 {
                    let _ = out_type
                        .SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH265VProfile_Main_420_8.0 as u32);
                    if transform.SetOutputType(out_stream, &out_type, 0).is_ok() {
                        return Ok(());
                    }
                } else {
                    let profiles = [
                        eAVEncH264VProfile_High.0 as u32,
                        eAVEncH264VProfile_Main.0 as u32,
                        eAVEncH264VProfile_ConstrainedBase.0 as u32,
                        eAVEncH264VProfile_Base.0 as u32,
                    ];
                    let start = match h264_profile_idc {
                        100 | 0 => 0,
                        77 => 1,
                        _ => 2,
                    };
                    for &profile in &profiles[start..] {
                        let _ = out_type.SetUINT32(&MF_MT_MPEG2_PROFILE, profile);
                        if transform.SetOutputType(out_stream, &out_type, 0).is_ok() {
                            return Ok(());
                        }
                    }
                }
                let _ = out_type.DeleteItem(&MF_MT_MPEG2_PROFILE);
                transform.SetOutputType(out_stream, &out_type, 0)
            };

            if apply_out(sdr_transfer).is_err() {
                sdr_transfer = MFVideoTransFunc_709.0 as u32;
                apply_out(sdr_transfer)?;
            }

            let in_type = MFCreateMediaType()?;
            in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            in_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width, height))?;
            in_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps, 1))?;
            in_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))?;
            in_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            let _ = in_type.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32);
            let _ = in_type.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32);
            let _ = in_type.SetUINT32(&MF_MT_TRANSFER_FUNCTION, sdr_transfer);
            let _ = in_type.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32);
            if transform.SetInputType(in_stream, &in_type, 0).is_err() {
                sdr_transfer = MFVideoTransFunc_709.0 as u32;
                let _ = apply_out(sdr_transfer);
                let _ = in_type.SetUINT32(&MF_MT_TRANSFER_FUNCTION, sdr_transfer);
                transform.SetInputType(in_stream, &in_type, 0)?;
            }

            set_codec_u32(&codec_api, &CODECAPI_AVEncCommonRateControlMode, rc_mode);
            if intel_vbr {
                set_codec_u32(
                    &codec_api,
                    &CODECAPI_AVEncCommonMaxBitRate,
                    bitrate_bps.saturating_mul(2).min(100_000_000),
                );
            } else if nvenc_vbr {
                set_codec_u32(
                    &codec_api,
                    &CODECAPI_AVEncCommonBufferSize,
                    (bitrate_bps / 2).max(1),
                );
            }
            set_codec_bool(&codec_api, &CODECAPI_AVLowLatencyMode, true);
            if codec == Codec::H264 {
                let cabac = matches!(h264_profile_idc, 0 | 77 | 100);
                set_codec_bool(&codec_api, &CODECAPI_AVEncH264CABACEnable, cabac);
            }
            set_codec_u32(&codec_api, &CODECAPI_AVEncCommonMeanBitRate, bitrate_bps);
            if !intel_vbr {
                set_codec_u32(&codec_api, &CODECAPI_AVEncCommonMaxBitRate, bitrate_bps);
            }

            let info = transform.GetOutputStreamInfo(out_stream)?;
            let provides_samples = (info.dwFlags
                & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                    as u32)
                != 0;
            let out_buffer_size = info.cbSize.max(1024 * 1024);

            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;

            let frame_duration = (10_000_000i64 / i64::from(fps.max(1))).max(1);
            Ok(Self {
                transform,
                codec_api,
                events,
                input_credits: 0,
                in_stream,
                out_stream,
                provides_samples,
                out_buffer_size,
                intel_vbr,
                bitrate_bps,
                codec,
                picture: I420::new(width, height),
                nv12: vec![0u8; (width as usize) * (height as usize) * 3 / 2],
                output: Vec::with_capacity(256 * 1024),
                frame_duration,
                time: 0,
                keyframe_wanted: true,
                _manager: manager,
            })
        }
    }

    fn pack_nv12(&mut self) {
        let width = self.picture.width() as usize;
        let height = self.picture.height() as usize;
        let y_stride = self.picture.y_stride();
        let uv_stride = self.picture.uv_stride();
        let y_src = self.picture.y();
        let u_src = self.picture.u();
        let v_src = self.picture.v();

        let (y_dst, uv_dst) = self.nv12.split_at_mut(width * height);
        for (row, dst) in y_src
            .chunks_exact(y_stride)
            .take(height)
            .zip(y_dst.chunks_exact_mut(width))
        {
            dst.copy_from_slice(&row[..width]);
        }
        let cw = width / 2;
        let ch = height / 2;
        for row_idx in 0..ch {
            let u_row = &u_src[row_idx * uv_stride..row_idx * uv_stride + cw];
            let v_row = &v_src[row_idx * uv_stride..row_idx * uv_stride + cw];
            let dst_row = &mut uv_dst[row_idx * width..(row_idx + 1) * width];
            for col in 0..cw {
                dst_row[col * 2] = u_row[col];
                dst_row[col * 2 + 1] = v_row[col];
            }
        }
    }

    fn make_input_sample(
        &mut self,
    ) -> windows::core::Result<windows::Win32::Media::MediaFoundation::IMFSample> {
        let len = u32::try_from(self.nv12.len()).map_err(|_| E_FAIL)?;
        // SAFETY: freshly created MF memory buffer locked for exact length of `self.nv12`.
        unsafe {
            let buffer = MFCreateMemoryBuffer(len)?;
            let mut dst = std::ptr::null_mut();
            buffer.Lock(&mut dst, None, None)?;
            std::ptr::copy_nonoverlapping(self.nv12.as_ptr(), dst, self.nv12.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(len)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(self.time)?;
            sample.SetSampleDuration(self.frame_duration)?;
            self.time = self.time.saturating_add(self.frame_duration);
            Ok(sample)
        }
    }

    fn pull_output(&mut self) -> windows::core::Result<Option<bool>> {
        let is_async = self.events.is_some();
        let max_attempts = if is_async { 1 } else { 2 };
        // SAFETY: allocates output buffer when MFT does not provide its own, consumes returned sample.
        unsafe {
            for _ in 0..max_attempts {
                let prealloc = if self.provides_samples {
                    None
                } else {
                    let sample = MFCreateSample()?;
                    let buf = MFCreateMemoryBuffer(self.out_buffer_size)?;
                    sample.AddBuffer(&buf)?;
                    Some(sample)
                };
                let mut out = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: self.out_stream,
                    pSample: ManuallyDrop::new(prealloc),
                    dwStatus: 0,
                    pEvents: ManuallyDrop::new(None),
                }];
                let mut status = 0u32;
                let result = self.transform.ProcessOutput(0, &mut out, &mut status);
                let out_status = out[0].dwStatus & !(MFT_OUTPUT_DATA_BUFFER_INCOMPLETE.0 as u32);
                let sample = ManuallyDrop::take(&mut out[0].pSample);
                drop(ManuallyDrop::take(&mut out[0].pEvents));
                match result {
                    Ok(()) => {}
                    Err(error) if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                        return Ok(None);
                    }
                    Err(error) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        if let Ok(new_type) =
                            self.transform.GetOutputAvailableType(self.out_stream, 0)
                        {
                            let _ = self.transform.SetOutputType(self.out_stream, &new_type, 0);
                            if let Ok(info) = self.transform.GetOutputStreamInfo(self.out_stream) {
                                self.provides_samples = (info.dwFlags
                                    & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                                        | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                                        as u32)
                                    != 0;
                                self.out_buffer_size = info.cbSize.max(1024 * 1024);
                            }
                        }
                        if is_async {
                            return Ok(None);
                        }
                        continue;
                    }
                    Err(error) => return Err(error),
                }
                if out_status == MFT_OUTPUT_DATA_BUFFER_NO_SAMPLE.0 as u32 {
                    return Ok(None);
                }
                let Some(sample) = sample else {
                    return Ok(None);
                };
                let buffer = sample.ConvertToContiguousBuffer()?;
                let mut ptr = std::ptr::null_mut();
                let mut cur_len = 0u32;
                buffer.Lock(&mut ptr, None, Some(&mut cur_len))?;
                self.output.clear();
                if !ptr.is_null() && cur_len > 0 {
                    self.output
                        .extend_from_slice(std::slice::from_raw_parts(ptr, cur_len as usize));
                }
                buffer.Unlock()?;
                if self.output.is_empty() {
                    return Ok(None);
                }
                let clean = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
                let keyframe = clean || is_annex_b_keyframe(self.codec, &self.output);
                return Ok(Some(keyframe));
            }
            Ok(None)
        }
    }
}

impl Drop for MfEncoder {
    fn drop(&mut self) {
        // SAFETY: shuts down the MFT before releasing DXGI manager and Media Foundation.
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            if self._manager.is_some() {
                let _ = self
                    .transform
                    .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
            }
            if let Ok(shutdown) = self.transform.cast::<IMFShutdown>() {
                let _ = shutdown.Shutdown();
            }
        }
    }
}

impl BackendEncoder for MfEncoder {
    fn encode(
        &mut self,
        frame: &Frame<'_>,
        force_keyframe: bool,
    ) -> Result<Option<bool>, EncodeError> {
        self.keyframe_wanted |= force_keyframe;
        self.picture.load(frame).map_err(EncodeError::Frame)?;
        self.pack_nv12();
        let sample = self
            .make_input_sample()
            .map_err(|_| EncodeError::Output("Media Foundation input sample failed"))?;
        if self.keyframe_wanted {
            set_codec_u32(&self.codec_api, &CODECAPI_AVEncVideoForceKeyFrame, 1);
        }

        let got = if let Some(events) = self.events.clone() {
            // Async hardware MFT: consume an input credit (waiting for one if needed),
            // submit the frame, and keep accumulating future credits until output arrives.
            let mut sent = false;
            if self.input_credits > 0 {
                // SAFETY: sample is valid for ProcessInput.
                unsafe { self.transform.ProcessInput(self.in_stream, &sample, 0) }
                    .map_err(|_| EncodeError::Output("Media Foundation ProcessInput failed"))?;
                self.input_credits -= 1;
                sent = true;
            }
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                // SAFETY: non-blocking GetEvent on unlocked async MFT.
                let event = match unsafe {
                    events.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(
                        MF_EVENT_FLAG_NO_WAIT.0,
                    ))
                } {
                    Ok(event) => event,
                    Err(error) if error.code() == MF_E_NO_EVENTS_AVAILABLE => {
                        if Instant::now() >= deadline {
                            return Err(EncodeError::Output("Media Foundation timed out"));
                        }
                        std::thread::sleep(Duration::from_millis(1));
                        continue;
                    }
                    Err(_) => {
                        return Err(EncodeError::Output("Media Foundation event failed"));
                    }
                };
                let kind = unsafe { event.GetType() }
                    .map_err(|_| EncodeError::Output("Media Foundation event type failed"))?;
                if kind == MEError.0 as u32 {
                    return Err(EncodeError::Output("Media Foundation async error"));
                } else if kind == METransformNeedInput.0 as u32 {
                    if !sent {
                        // SAFETY: sample is valid for ProcessInput.
                        unsafe { self.transform.ProcessInput(self.in_stream, &sample, 0) }
                            .map_err(|_| {
                                EncodeError::Output("Media Foundation ProcessInput failed")
                            })?;
                        sent = true;
                    } else {
                        self.input_credits += 1;
                    }
                } else if kind == METransformHaveOutput.0 as u32 {
                    let result = self.pull_output().map_err(|_| {
                        EncodeError::Output("Media Foundation ProcessOutput failed")
                    })?;
                    if sent && result.is_some() {
                        break result;
                    }
                }
            }
        } else {
            // Synchronous MFT.
            // SAFETY: sample is valid for ProcessInput.
            unsafe { self.transform.ProcessInput(self.in_stream, &sample, 0) }
                .map_err(|_| EncodeError::Output("Media Foundation ProcessInput failed"))?;
            self.pull_output()
                .map_err(|_| EncodeError::Output("Media Foundation ProcessOutput failed"))?
        };

        if got == Some(true) {
            self.keyframe_wanted = false;
        }
        Ok(got)
    }

    fn output(&self) -> &[u8] {
        &self.output
    }

    fn set_bitrate(&mut self, bitrate_bps: u32) -> Result<(), EncodeError> {
        let clamped = software::clamp_bitrate(bitrate_bps);
        if self.intel_vbr {
            let max_rate = clamped.saturating_mul(2).min(100_000_000);
            if clamped >= self.bitrate_bps {
                set_codec_u32(&self.codec_api, &CODECAPI_AVEncCommonMaxBitRate, max_rate);
                set_codec_u32(&self.codec_api, &CODECAPI_AVEncCommonMeanBitRate, clamped);
            } else {
                set_codec_u32(&self.codec_api, &CODECAPI_AVEncCommonMeanBitRate, clamped);
                set_codec_u32(&self.codec_api, &CODECAPI_AVEncCommonMaxBitRate, max_rate);
            }
        } else if clamped >= self.bitrate_bps {
            set_codec_u32(&self.codec_api, &CODECAPI_AVEncCommonMaxBitRate, clamped);
            set_codec_u32(&self.codec_api, &CODECAPI_AVEncCommonMeanBitRate, clamped);
            set_codec_u32(
                &self.codec_api,
                &CODECAPI_AVEncCommonBufferSize,
                (clamped / 2).max(1),
            );
        } else {
            set_codec_u32(
                &self.codec_api,
                &CODECAPI_AVEncCommonBufferSize,
                (clamped / 2).max(1),
            );
            set_codec_u32(&self.codec_api, &CODECAPI_AVEncCommonMeanBitRate, clamped);
            set_codec_u32(&self.codec_api, &CODECAPI_AVEncCommonMaxBitRate, clamped);
        }
        self.bitrate_bps = clamped;
        Ok(())
    }
}

fn is_annex_b_keyframe(codec: Codec, data: &[u8]) -> bool {
    let mut i = 0;
    while i + 4 < data.len() {
        let start = if data[i..].starts_with(&[0, 0, 0, 1]) {
            4
        } else if data[i..].starts_with(&[0, 0, 1]) {
            3
        } else {
            i += 1;
            continue;
        };
        let header = data[i + start];
        let is_key = match codec {
            Codec::H264 => (header & 0x1f) == 5,
            Codec::H265 => {
                let kind = (header >> 1) & 0x3f;
                (16..=21).contains(&kind)
            }
        };
        if is_key {
            return true;
        }
        i += start + 1;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use goshview_media::{PixelFormat, Pixels};

    #[test]
    fn software_h264_mft_encodes_every_frame_and_changes_bitrate() {
        let mut enc = MfEncoder::open(Codec::H264, 320, 180, 30, 2_000_000, 66, false).unwrap();
        let pixels = vec![0x60u8; 320 * 180 * 4];
        let frame = Frame {
            width: 320,
            height: 180,
            pixels: Pixels::Memory {
                data: &pixels,
                stride: 320 * 4,
                format: PixelFormat::Xrgb8888,
            },
            captured: Instant::now(),
            y_invert: false,
            settle: false,
            cursor_shape: None,
        };
        let mut dec = crate::decode::Decoder::software_for(Codec::H264).unwrap();
        let mut decoded = 0usize;
        for i in 0..10 {
            if i == 5 {
                enc.set_bitrate(4_000_000).unwrap();
            }
            let key = enc.encode(&frame, i == 0 || i == 6).unwrap();
            assert!(key.is_some(), "software MFT frame {i} produced no output");
            if i == 0 || i == 6 {
                assert_eq!(key, Some(true), "frame {i} should be keyframe");
            }
            if dec.decode(enc.output()).unwrap().is_some() {
                decoded += 1;
            }
        }
        while dec.flush().unwrap().is_some() {
            decoded += 1;
        }
        assert_eq!(decoded, 10);
        for requested in [66u8, 77, 100] {
            let mut e =
                MfEncoder::open(Codec::H264, 320, 240, 30, 2_000_000, requested, false).unwrap();
            let key = e.encode(&frame, true).unwrap();
            assert_eq!(key, Some(true));
            let idx = e
                .output()
                .windows(5)
                .position(|w| w[..4] == [0, 0, 0, 1] && (w[4] & 0x1f) == 7)
                .unwrap();
            let idc = e.output()[idx + 5];
            let iop = e.output()[idx + 6];
            assert_eq!(idc, requested);
            if requested == 66 {
                assert_ne!(iop & 0x40, 0);
            }
            let pps = e
                .output()
                .windows(5)
                .position(|w| w[..4] == [0, 0, 0, 1] && (w[4] & 0x1f) == 8)
                .unwrap();
            let pps_byte = e.output()[pps + 5];
            // For pps_id=0 (1) and sps_id=0 (1), entropy_coding_mode_flag is bit 5 (0x20).
            let cabac = (pps_byte & 0x20) != 0;
            assert_eq!(
                cabac,
                requested != 66,
                "requested={requested}, pps_byte=0x{pps_byte:02x}"
            );
        }
    }
}
