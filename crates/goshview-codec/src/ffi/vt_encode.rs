//! macOS VideoToolbox H.264 and HEVC hardware encoding.
//!
//! Converts incoming memory frames to NV12 `CVPixelBuffer`s, encodes through a
//! real-time low-latency `VTCompressionSession`, and emits Annex B access units
//! with VPS/SPS/PPS prepended on keyframes.

use std::ffi::c_void;
use std::ptr;

use goshview_media::{Codec, EncoderConfig, Frame};
use objc2_core_foundation::{CFBoolean, CFDictionary, CFNumber, CFRetained, CFString};
use objc2_core_media::{
    CMBlockBuffer, CMFormatDescription, CMSampleBuffer, CMTime, kCMVideoCodecType_H264,
    kCMVideoCodecType_HEVC,
};
use objc2_core_video::{
    CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRowOfPlane,
    CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
    kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
};

use crate::convert::I420;
use crate::{BackendEncoder, EncodeError, software};

#[repr(C)]
struct VTCompressionSessionOpaque {
    _private: [u8; 0],
}

type VTCompressionSessionRef = *mut VTCompressionSessionOpaque;
type CVPixelBufferRef = *mut c_void;
type CFTypeRef = *const c_void;
type CFDictionaryRef = *const c_void;
type CFStringRef = *const c_void;
type CFAllocatorRef = *const c_void;
type OSStatus = i32;

type VTCompressionOutputCallback = unsafe extern "C-unwind" fn(
    output_callback_ref_con: *mut c_void,
    source_frame_ref_con: *mut c_void,
    status: OSStatus,
    info_flags: u32,
    sample_buffer: *mut CMSampleBuffer,
);

const VT_ENCODE_INFO_FRAME_DROPPED: u32 = 1 << 1;

#[link(name = "VideoToolbox", kind = "framework")]
unsafe extern "C" {
    static kVTCompressionPropertyKey_RealTime: CFStringRef;
    static kVTCompressionPropertyKey_AllowFrameReordering: CFStringRef;
    static kVTCompressionPropertyKey_AverageBitRate: CFStringRef;
    static kVTCompressionPropertyKey_ExpectedFrameRate: CFStringRef;
    static kVTCompressionPropertyKey_MaxKeyFrameInterval: CFStringRef;
    static kVTCompressionPropertyKey_ProfileLevel: CFStringRef;
    static kVTEncodeFrameOptionKey_ForceKeyFrame: CFStringRef;
    static kVTProfileLevel_H264_Baseline_AutoLevel: CFStringRef;
    static kVTProfileLevel_H264_Main_AutoLevel: CFStringRef;
    static kVTProfileLevel_H264_High_AutoLevel: CFStringRef;
    static kVTProfileLevel_HEVC_Main_AutoLevel: CFStringRef;

    fn VTCompressionSessionCreate(
        allocator: CFAllocatorRef,
        width: i32,
        height: i32,
        codec_type: u32,
        encoder_specification: CFDictionaryRef,
        source_image_buffer_attributes: CFDictionaryRef,
        compressed_data_allocator: CFAllocatorRef,
        output_callback: Option<VTCompressionOutputCallback>,
        output_callback_ref_con: *mut c_void,
        compression_session_out: *mut VTCompressionSessionRef,
    ) -> OSStatus;

    fn VTSessionSetProperty(
        session: VTCompressionSessionRef,
        property_key: CFStringRef,
        property_value: CFTypeRef,
    ) -> OSStatus;

    fn VTCompressionSessionPrepareToEncodeFrames(session: VTCompressionSessionRef) -> OSStatus;

    fn VTCompressionSessionEncodeFrame(
        session: VTCompressionSessionRef,
        image_buffer: CVPixelBufferRef,
        presentation_time_stamp: CMTime,
        duration: CMTime,
        frame_properties: CFDictionaryRef,
        source_frame_ref_con: *mut c_void,
        info_flags_out: *mut u32,
    ) -> OSStatus;

    fn VTCompressionSessionCompleteFrames(
        session: VTCompressionSessionRef,
        complete_until_presentation_time_stamp: CMTime,
    ) -> OSStatus;

    fn VTCompressionSessionInvalidate(session: VTCompressionSessionRef);
}

#[link(name = "CoreVideo", kind = "framework")]
unsafe extern "C" {
    fn CVPixelBufferCreate(
        allocator: CFAllocatorRef,
        width: usize,
        height: usize,
        pixel_format_type: u32,
        pixel_buffer_attributes: CFDictionaryRef,
        pixel_buffer_out: *mut CVPixelBufferRef,
    ) -> OSStatus;
    fn CVPixelBufferRelease(texture: CVPixelBufferRef);
}

#[link(name = "CoreMedia", kind = "framework")]
unsafe extern "C" {
    fn CMSampleBufferGetFormatDescription(
        sbuf: *const CMSampleBuffer,
    ) -> *const CMFormatDescription;
    fn CMSampleBufferGetDataBuffer(sbuf: *const CMSampleBuffer) -> *const CMBlockBuffer;
    fn CMBlockBufferGetDataPointer(
        the_buffer: *const CMBlockBuffer,
        offset: usize,
        length_at_offset_out: *mut usize,
        total_length_out: *mut usize,
        data_pointer_out: *mut *mut u8,
    ) -> OSStatus;
    fn CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
        video_desc: *const CMFormatDescription,
        parameter_set_index: usize,
        parameter_set_pointer_out: *mut *const u8,
        parameter_set_size_out: *mut usize,
        parameter_set_count_out: *mut usize,
        nal_unit_header_length_out: *mut i32,
    ) -> OSStatus;
    fn CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
        video_desc: *const CMFormatDescription,
        parameter_set_index: usize,
        parameter_set_pointer_out: *mut *const u8,
        parameter_set_size_out: *mut usize,
        parameter_set_count_out: *mut usize,
        nal_unit_header_length_out: *mut i32,
    ) -> OSStatus;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(cf: CFTypeRef);
}

pub(crate) fn available(codec: Codec) -> bool {
    matches!(codec, Codec::H264 | Codec::H265)
}

struct CallbackOut {
    codec: Codec,
    data: Vec<u8>,
    keyframe: bool,
    produced: bool,
}

pub(crate) struct VtEncoder {
    session: VTCompressionSessionRef,
    picture: I420,
    fps: u32,
    frame_index: i64,
    keyframe_wanted: bool,
    out: Box<CallbackOut>,
}

// SAFETY: `VtEncoder` is exclusively owned by the host video thread; calls to
// `VTCompressionSessionEncodeFrame` are synchronized with `CompleteFrames`.
unsafe impl Send for VtEncoder {}

impl VtEncoder {
    pub(crate) fn new(config: &EncoderConfig) -> Result<Self, EncodeError> {
        if config.hdr {
            return Err(EncodeError::Unsupported("VideoToolbox HDR is not enabled"));
        }
        let software::Settings {
            width,
            height,
            fps,
            bitrate_bps,
        } = software::sized(config)?;
        let codec_type = match config.codec {
            Codec::H264 => kCMVideoCodecType_H264,
            Codec::H265 => kCMVideoCodecType_HEVC,
        };
        let mut out = Box::new(CallbackOut {
            codec: config.codec,
            data: Vec::with_capacity(256 * 1024),
            keyframe: false,
            produced: false,
        });
        let mut session: VTCompressionSessionRef = ptr::null_mut();
        // SAFETY: `out` is heap-allocated and pinned in place for the lifetime of `VtEncoder`.
        let status = unsafe {
            VTCompressionSessionCreate(
                ptr::null(),
                width as i32,
                height as i32,
                codec_type,
                ptr::null(),
                ptr::null(),
                ptr::null(),
                Some(encoded_callback),
                (&raw mut *out).cast(),
                &mut session,
            )
        };
        if status != 0 || session.is_null() {
            return Err(EncodeError::Start("VideoToolbox encoder failed to start"));
        }
        // SAFETY: `session` is valid and owned by this struct.
        unsafe {
            let yes = CFBoolean::new(true);
            let no = CFBoolean::new(false);
            let _ = VTSessionSetProperty(
                session,
                kVTCompressionPropertyKey_RealTime,
                (yes as *const CFBoolean).cast(),
            );
            let _ = VTSessionSetProperty(
                session,
                kVTCompressionPropertyKey_AllowFrameReordering,
                (no as *const CFBoolean).cast(),
            );
            let profile = match (config.codec, config.h264_profile_idc) {
                (Codec::H265, _) => kVTProfileLevel_HEVC_Main_AutoLevel,
                (Codec::H264, 66) => kVTProfileLevel_H264_Baseline_AutoLevel,
                (Codec::H264, 77) => kVTProfileLevel_H264_Main_AutoLevel,
                (Codec::H264, _) => kVTProfileLevel_H264_High_AutoLevel,
            };
            let _ = VTSessionSetProperty(session, kVTCompressionPropertyKey_ProfileLevel, profile);
            let rate_num: CFRetained<CFNumber> = CFNumber::new_i32(bitrate_bps as i32);
            let _ = VTSessionSetProperty(
                session,
                kVTCompressionPropertyKey_AverageBitRate,
                (&*rate_num as *const CFNumber).cast(),
            );
            let fps_num: CFRetained<CFNumber> = CFNumber::new_i32(fps as i32);
            let _ = VTSessionSetProperty(
                session,
                kVTCompressionPropertyKey_ExpectedFrameRate,
                (&*fps_num as *const CFNumber).cast(),
            );
            let gop_num: CFRetained<CFNumber> =
                CFNumber::new_i32((fps.saturating_mul(240).min(7200).max(fps)) as i32);
            let _ = VTSessionSetProperty(
                session,
                kVTCompressionPropertyKey_MaxKeyFrameInterval,
                (&*gop_num as *const CFNumber).cast(),
            );
            let prep = VTCompressionSessionPrepareToEncodeFrames(session);
            if prep != 0 {
                VTCompressionSessionInvalidate(session);
                CFRelease(session.cast());
                return Err(EncodeError::Start("VideoToolbox failed to prepare"));
            }
        }
        Ok(Self {
            session,
            picture: I420::new(width, height),
            fps,
            frame_index: 0,
            keyframe_wanted: true,
            out,
        })
    }

    fn make_pixel_buffer(&self) -> Result<CVPixelBufferRef, EncodeError> {
        let width = self.picture.width() as usize;
        let height = self.picture.height() as usize;
        let mut pb: CVPixelBufferRef = ptr::null_mut();
        // SAFETY: allocates a new NV12 CVPixelBuffer owned by caller.
        let status = unsafe {
            CVPixelBufferCreate(
                ptr::null(),
                width,
                height,
                kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                ptr::null(),
                &mut pb,
            )
        };
        if status != 0 || pb.is_null() {
            return Err(EncodeError::Output("CVPixelBufferCreate failed"));
        }
        // SAFETY: `pb` is a valid CVPixelBufferRef locked for writing until unlocked below.
        unsafe {
            let image = &*(pb.cast::<objc2_core_video::CVImageBuffer>());
            if CVPixelBufferLockBaseAddress(image, CVPixelBufferLockFlags::empty()) != 0 {
                CVPixelBufferRelease(pb);
                return Err(EncodeError::Output("CVPixelBufferLockBaseAddress failed"));
            }
            let y_base = CVPixelBufferGetBaseAddressOfPlane(image, 0).cast::<u8>();
            let y_dst_stride = CVPixelBufferGetBytesPerRowOfPlane(image, 0);
            let uv_base = CVPixelBufferGetBaseAddressOfPlane(image, 1).cast::<u8>();
            let uv_dst_stride = CVPixelBufferGetBytesPerRowOfPlane(image, 1);

            if !y_base.is_null()
                && !uv_base.is_null()
                && y_dst_stride >= width
                && uv_dst_stride >= width
            {
                let y_src = self.picture.y();
                let y_stride = self.picture.y_stride();
                for row in 0..height {
                    ptr::copy_nonoverlapping(
                        y_src.as_ptr().add(row * y_stride),
                        y_base.add(row * y_dst_stride),
                        width,
                    );
                }
                let u_src = self.picture.u();
                let v_src = self.picture.v();
                let uv_stride = self.picture.uv_stride();
                let cw = width / 2;
                let ch = height / 2;
                for row in 0..ch {
                    let dst_row =
                        std::slice::from_raw_parts_mut(uv_base.add(row * uv_dst_stride), width);
                    let u_row = &u_src[row * uv_stride..row * uv_stride + cw];
                    let v_row = &v_src[row * uv_stride..row * uv_stride + cw];
                    for col in 0..cw {
                        dst_row[col * 2] = u_row[col];
                        dst_row[col * 2 + 1] = v_row[col];
                    }
                }
            }
            CVPixelBufferUnlockBaseAddress(image, CVPixelBufferLockFlags::empty());
        }
        Ok(pb)
    }
}

impl Drop for VtEncoder {
    fn drop(&mut self) {
        // SAFETY: invalidates and releases the compression session before `self.out` drops.
        unsafe {
            VTCompressionSessionInvalidate(self.session);
            CFRelease(self.session.cast());
        }
    }
}

impl BackendEncoder for VtEncoder {
    fn encode(
        &mut self,
        frame: &Frame<'_>,
        force_keyframe: bool,
    ) -> Result<Option<bool>, EncodeError> {
        self.keyframe_wanted |= force_keyframe;
        self.picture.load(frame).map_err(EncodeError::Frame)?;
        let pb = self.make_pixel_buffer()?;

        self.out.data.clear();
        self.out.keyframe = false;
        self.out.produced = false;

        let pts = CMTime {
            value: self.frame_index,
            timescale: self.fps.max(1) as i32,
            flags: objc2_core_media::CMTimeFlags::Valid,
            epoch: 0,
        };
        let duration = CMTime {
            value: 1,
            timescale: self.fps.max(1) as i32,
            flags: objc2_core_media::CMTimeFlags::Valid,
            epoch: 0,
        };
        self.frame_index += 1;

        let force_dict = if self.keyframe_wanted {
            // SAFETY: VideoToolbox key constant.
            let key: &CFString = unsafe { &*kVTEncodeFrameOptionKey_ForceKeyFrame.cast() };
            Some(CFDictionary::from_slices(&[key], &[CFBoolean::new(true)]))
        } else {
            None
        };
        let props_ptr = force_dict
            .as_ref()
            .map_or(ptr::null(), |d| ptr::from_ref(d.as_opaque()).cast());

        let mut flags = 0u32;
        // SAFETY: `pb` is released immediately after CompleteFrames; callback writes into `self.out` synchronously before CompleteFrames returns.
        let status = unsafe {
            let enc = VTCompressionSessionEncodeFrame(
                self.session,
                pb,
                pts,
                duration,
                props_ptr,
                ptr::null_mut(),
                &mut flags,
            );
            let done = if enc == 0 {
                VTCompressionSessionCompleteFrames(self.session, pts)
            } else {
                enc
            };
            CVPixelBufferRelease(pb);
            done
        };
        if status != 0 {
            return Err(EncodeError::Output("VideoToolbox encode failed"));
        }
        if !self.out.produced || self.out.data.is_empty() {
            return Ok(None);
        }
        if self.out.keyframe {
            self.keyframe_wanted = false;
        }
        Ok(Some(self.out.keyframe))
    }

    fn output(&self) -> &[u8] {
        &self.out.data
    }

    fn set_bitrate(&mut self, bitrate_bps: u32) -> Result<(), EncodeError> {
        let clamped = software::clamp_bitrate(bitrate_bps);
        let rate_num: CFRetained<CFNumber> = CFNumber::new_i32(clamped as i32);
        // SAFETY: valid session and CFNumber property.
        unsafe {
            let _ = VTSessionSetProperty(
                self.session,
                kVTCompressionPropertyKey_AverageBitRate,
                (&*rate_num as *const CFNumber).cast(),
            );
        }
        Ok(())
    }
}

unsafe extern "C-unwind" fn encoded_callback(
    output_callback_ref_con: *mut c_void,
    _source_frame_ref_con: *mut c_void,
    status: OSStatus,
    info_flags: u32,
    sample_buffer: *mut CMSampleBuffer,
) {
    if status != 0 || (info_flags & VT_ENCODE_INFO_FRAME_DROPPED) != 0 || sample_buffer.is_null() {
        return;
    }
    // SAFETY: `output_callback_ref_con` points to the live `CallbackOut` owned by `VtEncoder`.
    let out = unsafe { &mut *output_callback_ref_con.cast::<CallbackOut>() };
    // SAFETY: `sample_buffer` is valid for the duration of the callback.
    let (block, format) = unsafe {
        (
            CMSampleBufferGetDataBuffer(sample_buffer),
            CMSampleBufferGetFormatDescription(sample_buffer),
        )
    };
    if block.is_null() {
        return;
    }
    let mut length_at_offset = 0usize;
    let mut total_length = 0usize;
    let mut data_ptr: *mut u8 = ptr::null_mut();
    // SAFETY: queries contiguous data pointer inside CMBlockBuffer.
    let got = unsafe {
        CMBlockBufferGetDataPointer(
            block,
            0,
            &mut length_at_offset,
            &mut total_length,
            &mut data_ptr,
        )
    };
    if got != 0 || data_ptr.is_null() || total_length == 0 || length_at_offset < total_length {
        return;
    }
    // SAFETY: `data_ptr` has `total_length` valid bytes.
    let raw = unsafe { std::slice::from_raw_parts(data_ptr, total_length) };

    // Determine whether this sample contains an IDR / IRAP slice.
    let mut is_key = false;
    let mut pos = 0usize;
    while pos + 4 <= raw.len() {
        let len = u32::from_be_bytes([raw[pos], raw[pos + 1], raw[pos + 2], raw[pos + 3]]) as usize;
        pos += 4;
        if len == 0 || pos + len > raw.len() {
            break;
        }
        let header = raw[pos];
        match out.codec {
            Codec::H264 if (header & 0x1f) == 5 => is_key = true,
            Codec::H265 if (16..=21).contains(&((header >> 1) & 0x3f)) => is_key = true,
            _ => {}
        }
        pos += len;
    }

    out.data.clear();
    if is_key && !format.is_null() {
        append_parameter_sets(out.codec, format, &mut out.data);
    }

    pos = 0;
    while pos + 4 <= raw.len() {
        let len = u32::from_be_bytes([raw[pos], raw[pos + 1], raw[pos + 2], raw[pos + 3]]) as usize;
        pos += 4;
        if len == 0 || pos + len > raw.len() {
            break;
        }
        out.data.extend_from_slice(&[0, 0, 0, 1]);
        out.data.extend_from_slice(&raw[pos..pos + len]);
        pos += len;
    }

    out.keyframe = is_key;
    out.produced = !out.data.is_empty();
}

fn append_parameter_sets(codec: Codec, format: *const CMFormatDescription, out: &mut Vec<u8>) {
    let mut count = 0usize;
    let mut nal_len = 0i32;
    // SAFETY: queries parameter set count from valid CMFormatDescription.
    let status = unsafe {
        match codec {
            Codec::H264 => CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                format,
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                &mut count,
                &mut nal_len,
            ),
            Codec::H265 => CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
                format,
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                &mut count,
                &mut nal_len,
            ),
        }
    };
    if status != 0 {
        return;
    }
    for i in 0..count {
        let mut ptr_out: *const u8 = ptr::null();
        let mut size_out = 0usize;
        // SAFETY: reads parameter set `i` (< `count`) from valid format description.
        let ok = unsafe {
            match codec {
                Codec::H264 => CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                    format,
                    i,
                    &mut ptr_out,
                    &mut size_out,
                    ptr::null_mut(),
                    ptr::null_mut(),
                ),
                Codec::H265 => CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
                    format,
                    i,
                    &mut ptr_out,
                    &mut size_out,
                    ptr::null_mut(),
                    ptr::null_mut(),
                ),
            }
        };
        if ok == 0 && !ptr_out.is_null() && size_out > 0 {
            out.extend_from_slice(&[0, 0, 0, 1]);
            // SAFETY: `ptr_out` is valid for `size_out` bytes while `format` lives.
            out.extend_from_slice(unsafe { std::slice::from_raw_parts(ptr_out, size_out) });
        }
    }
}
