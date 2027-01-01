//! The little of VideoToolbox the viewer needs: H.264 or HEVC in, NV12 out.

use goshview_media::Codec;
use std::ffi::c_void;
use std::ptr::{self, NonNull};

use objc2_core_foundation::{CFBoolean, CFDictionary, CFNumber, CFRetained, CFString};
use objc2_core_media::{
    CMBlockBuffer, CMFormatDescription, CMSampleBuffer, CMTime,
    CMVideoFormatDescriptionCreateFromH264ParameterSets,
    CMVideoFormatDescriptionCreateFromHEVCParameterSets, kCMBlockBufferAssureMemoryNowFlag,
    kCMVideoCodecType_H264, kCMVideoCodecType_HEVC,
};
use objc2_core_video::{
    CVImageBuffer, CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRowOfPlane,
    CVPixelBufferGetHeight, CVPixelBufferGetHeightOfPlane, CVPixelBufferGetPlaneCount,
    CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags,
    CVPixelBufferUnlockBaseAddress, kCVPixelBufferPixelFormatTypeKey,
    kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
};
use objc2_video_toolbox::{
    VTDecodeFrameFlags, VTDecodeInfoFlags, VTDecompressionOutputCallbackRecord,
    VTDecompressionSession, VTIsHardwareDecodeSupported,
    kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder,
};

pub(crate) fn available(codec: Codec) -> bool {
    let code = match codec {
        Codec::H264 => kCMVideoCodecType_H264,
        Codec::H265 => kCMVideoCodecType_HEVC,
    };
    // SAFETY: both are defined CoreMedia codec identifiers.
    unsafe { VTIsHardwareDecodeSupported(code) }
}

/// A picture in NV12, both planes `width` bytes a row.
#[derive(Default)]
pub(crate) struct Frame {
    pub width: usize,
    pub height: usize,
    pub y: Vec<u8>,
    pub uv: Vec<u8>,
}

/// A decompression session for one set of parameter sets.
pub(crate) struct Session {
    session: CFRetained<VTDecompressionSession>,
    format: CFRetained<CMFormatDescription>,
}

/// Where the callback leaves what was decoded.
struct Output<'a> {
    frame: &'a mut Frame,
    filled: bool,
}

impl Session {
    /// A session for the stream that `parameter_sets`, sequence sets first,
    /// describe.
    pub(crate) fn new(codec: Codec, parameter_sets: &[&[u8]]) -> Option<Self> {
        let pointers = parameter_sets
            .iter()
            .map(|set| NonNull::new(set.as_ptr().cast_mut()))
            .collect::<Option<Vec<_>>>()?;
        let sizes: Vec<usize> = parameter_sets.iter().map(|set| set.len()).collect();
        let mut format = ptr::null();
        // SAFETY: both arrays have the length given and, like the sets they
        // point to, live through the call, which only reads them.
        let status = unsafe {
            match codec {
                Codec::H265 => CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                    None,
                    pointers.len(),
                    NonNull::new(pointers.as_ptr().cast_mut())?,
                    NonNull::new(sizes.as_ptr().cast_mut())?,
                    4,
                    None,
                    NonNull::from(&mut format),
                ),
                Codec::H264 => CMVideoFormatDescriptionCreateFromH264ParameterSets(
                    None,
                    pointers.len(),
                    NonNull::new(pointers.as_ptr().cast_mut())?,
                    NonNull::new(sizes.as_ptr().cast_mut())?,
                    4,
                    NonNull::from(&mut format),
                ),
            }
        };
        let format = NonNull::new(format.cast_mut()).filter(|_| status == 0)?;
        // SAFETY: it was just created, and the one reference is ours.
        let format: CFRetained<CMFormatDescription> = unsafe { CFRetained::from_raw(format) };

        let nv12 = CFNumber::new_i32(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange as i32);
        // SAFETY: a constant of CoreVideo's.
        let key: &CFString = unsafe { kCVPixelBufferPixelFormatTypeKey };
        let attributes = CFDictionary::from_slices(&[key], &[&*nv12]);
        // SAFETY: a VideoToolbox constant. CPU fallback belongs to the call planner.
        let require =
            unsafe { kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder };
        let specification = CFDictionary::from_slices(&[require], &[CFBoolean::new(true)]);
        let callback = VTDecompressionOutputCallbackRecord {
            decompressionOutputCallback: Some(decoded),
            decompressionOutputRefCon: ptr::null_mut(),
        };
        let mut session = ptr::null_mut();
        // SAFETY: the arguments live through the call; the record is copied,
        // and its callback is a function, so there is nothing to outlive.
        let status = unsafe {
            VTDecompressionSession::create(
                None,
                &format,
                Some(specification.as_opaque()),
                Some(attributes.as_opaque()),
                &callback,
                NonNull::from(&mut session),
            )
        };
        let session = NonNull::new(session).filter(|_| status == 0)?;
        // SAFETY: it was just created, and the one reference is ours.
        let session = unsafe { CFRetained::from_raw(session) };
        Some(Self { session, format })
    }

    /// Decodes one access unit, its NAL units each behind a four byte length,
    /// into `frame`. `Ok(false)` if there was no picture for it, and the
    /// system's status if it was refused.
    pub(crate) fn decode(&self, sample: &[u8], frame: &mut Frame) -> Result<bool, i32> {
        let buffer = self.sample_buffer(sample)?;
        let mut output = Output {
            frame,
            filled: false,
        };
        // SAFETY: with neither asynchronous flag set, the callback has run by
        // the time this returns, so `output` outlives its use.
        let status = unsafe {
            self.session.decode_frame(
                &buffer,
                VTDecodeFrameFlags::empty(),
                (&raw mut output).cast(),
                ptr::null_mut(),
            )
        };
        match status {
            0 => Ok(output.filled),
            status => Err(status),
        }
    }

    /// `sample` in memory of CoreMedia's own, described as one frame.
    fn sample_buffer(&self, sample: &[u8]) -> Result<CFRetained<CMSampleBuffer>, i32> {
        let mut block = ptr::null_mut();
        // SAFETY: given no memory, CoreMedia allocates its own, at once.
        let status = unsafe {
            CMBlockBuffer::create_with_memory_block(
                None,
                ptr::null_mut(),
                sample.len(),
                None,
                ptr::null(),
                0,
                sample.len(),
                kCMBlockBufferAssureMemoryNowFlag,
                NonNull::from(&mut block),
            )
        };
        let block = NonNull::new(block).filter(|_| status == 0).ok_or(status)?;
        // SAFETY: it was just created, and the one reference is ours.
        let block: CFRetained<CMBlockBuffer> = unsafe { CFRetained::from_raw(block) };
        let bytes = NonNull::new(sample.as_ptr().cast_mut()).ok_or(-1)?;
        // SAFETY: both hold `sample.len()` bytes.
        let status =
            unsafe { CMBlockBuffer::replace_data_bytes(bytes.cast(), &block, 0, sample.len()) };
        if status != 0 {
            return Err(status);
        }
        let size = sample.len();
        let mut buffer = ptr::null_mut();
        // SAFETY: one sample, no timing and one size, which is read at once.
        let status = unsafe {
            CMSampleBuffer::create_ready(
                None,
                Some(&block),
                Some(&self.format),
                1,
                0,
                ptr::null(),
                1,
                &size,
                NonNull::from(&mut buffer),
            )
        };
        let buffer = NonNull::new(buffer).filter(|_| status == 0).ok_or(status)?;
        // SAFETY: it was just created, and the one reference is ours.
        Ok(unsafe { CFRetained::from_raw(buffer) })
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: nothing is being decoded, every decode having been waited for.
        unsafe { self.session.invalidate() };
    }
}

/// VideoToolbox's answer to one `decode_frame`.
unsafe extern "C-unwind" fn decoded(
    _session: *mut c_void,
    output: *mut c_void,
    status: i32,
    _flags: VTDecodeInfoFlags,
    image: *mut CVImageBuffer,
    _time: CMTime,
    _duration: CMTime,
) {
    // SAFETY: `output` is the `Output` that `decode` passed with this frame and
    // still holds, and `image` is a pixel buffer or null.
    let (output, image) = unsafe { (&mut *output.cast::<Output<'_>>(), image.as_ref()) };
    if status == 0
        && let Some(image) = image
    {
        output.filled = copy(image, output.frame);
    }
}

/// Copies a pixel buffer out, without its padding.
fn copy(image: &CVImageBuffer, frame: &mut Frame) -> bool {
    let read_only = CVPixelBufferLockFlags::ReadOnly;
    // SAFETY: the buffer is alive for the length of the callback.
    if unsafe { CVPixelBufferLockBaseAddress(image, read_only) } != 0 {
        return false;
    }
    let (width, height) = (CVPixelBufferGetWidth(image), CVPixelBufferGetHeight(image));
    // 4:2:0 cropping is by twos, so chroma's rows are as long as luma's.
    let whole = width % 2 == 0
        && height % 2 == 0
        && CVPixelBufferGetPlaneCount(image) == 2
        && plane(image, 0, width, height, &mut frame.y)
        && plane(image, 1, width, height / 2, &mut frame.uv);
    if whole {
        (frame.width, frame.height) = (width, height);
    }
    // SAFETY: locked above, with the same flags.
    unsafe { CVPixelBufferUnlockBaseAddress(image, read_only) };
    whole
}

/// Copies `rows` rows of `length` bytes from a plane of a locked buffer.
fn plane(
    image: &CVImageBuffer,
    index: usize,
    length: usize,
    rows: usize,
    out: &mut Vec<u8>,
) -> bool {
    let base = CVPixelBufferGetBaseAddressOfPlane(image, index).cast::<u8>();
    let stride = CVPixelBufferGetBytesPerRowOfPlane(image, index);
    if base.is_null() || stride < length || CVPixelBufferGetHeightOfPlane(image, index) < rows {
        return false;
    }
    out.clear();
    out.reserve(length * rows);
    for row in 0..rows {
        // SAFETY: the plane has at least `rows` rows, `stride` bytes apart,
        // each at least `length` long, and stays locked while this runs.
        out.extend_from_slice(unsafe {
            std::slice::from_raw_parts(base.add(row * stride), length)
        });
    }
    true
}
