//! The part of VA-API the hardware decoder uses, declared by hand and checked
//! against `<va/va.h>` by this module's tests. libva is loaded at run time, so
//! it is needed neither to build nor to start.

use std::ffi::{c_char, c_int, c_uint, c_void};
use std::fs::File;
use std::os::fd::AsRawFd;
use std::ptr::NonNull;

use libloading::Library;

pub(crate) mod hevc;

pub(crate) const PROFILE_H264_MAIN: c_int = 6;
pub(crate) const PROFILE_H264_HIGH: c_int = 7;
pub(crate) const PROFILE_H264_CONSTRAINED_BASELINE: c_int = 13;
const ENTRYPOINT_VLD: c_int = 1;
const RT_FORMAT_YUV420: c_uint = 1;
const PROGRESSIVE: c_int = 1;
const PICTURE_PARAMETER_BUFFER: c_int = 0;
const IQ_MATRIX_BUFFER: c_int = 1;
const SLICE_PARAMETER_BUFFER: c_int = 4;
const SLICE_DATA_BUFFER: c_int = 5;
const FOURCC_NV12: u32 = u32::from_le_bytes(*b"NV12");
const LSB_FIRST: u32 = 1;

pub(crate) const PICTURE_INVALID: u32 = 0x01;
pub(crate) const PICTURE_SHORT_TERM: u32 = 0x08;
pub(crate) const PICTURE_LONG_TERM: u32 = 0x10;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct Picture {
    pub surface: u32,
    pub frame_idx: u32,
    pub flags: u32,
    pub top_poc: i32,
    pub bottom_poc: i32,
    reserved: [u32; 4],
}

impl Picture {
    /// An entry with no picture in it.
    pub(crate) const NONE: Self = Self::new(u32::MAX, 0, PICTURE_INVALID, 0, 0);

    pub(crate) const fn new(
        surface: u32,
        frame_idx: u32,
        flags: u32,
        top_poc: i32,
        bottom_poc: i32,
    ) -> Self {
        Self {
            surface,
            frame_idx,
            flags,
            top_poc,
            bottom_poc,
            reserved: [0; 4],
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct PictureParameters {
    pub current: Picture,
    pub references: [Picture; 16],
    pub width_in_mbs_minus1: u16,
    pub height_in_mbs_minus1: u16,
    pub bit_depth_luma_minus8: u8,
    pub bit_depth_chroma_minus8: u8,
    pub num_ref_frames: u8,
    pub sequence_fields: u32,
    /// Flexible macroblock ordering, which is not handled.
    pub slice_groups: [u8; 2],
    pub slice_group_change_rate: u16,
    pub pic_init_qp_minus26: i8,
    pub pic_init_qs_minus26: i8,
    pub chroma_qp_index_offset: i8,
    pub second_chroma_qp_index_offset: i8,
    pub picture_fields: u32,
    pub frame_num: u16,
    pub reserved: [u32; 8],
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct IqMatrix {
    pub list_4x4: [[u8; 16]; 6],
    pub list_8x8: [[u8; 64]; 2],
    reserved: [u32; 4],
}

impl IqMatrix {
    /// What a stream without scaling matrices means.
    pub(crate) const FLAT: Self = Self {
        list_4x4: [[16; 16]; 6],
        list_8x8: [[16; 64]; 2],
        reserved: [0; 4],
    };
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct SliceParameters {
    pub data_size: u32,
    pub data_offset: u32,
    pub data_flag: u32,
    pub data_bit_offset: u16,
    pub first_mb: u16,
    pub slice_type: u8,
    pub direct_spatial_mv_pred: u8,
    pub num_ref_idx_l0_minus1: u8,
    pub num_ref_idx_l1_minus1: u8,
    pub cabac_init_idc: u8,
    pub qp_delta: i8,
    pub deblocking_idc: u8,
    pub alpha_offset_div2: i8,
    pub beta_offset_div2: i8,
    pub list0: [Picture; 32],
    pub list1: [Picture; 32],
    pub weights: Weights,
    pub reserved: [u32; 4],
}

/// Weighted prediction, which is never asked for.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct Weights {
    luma_log2_denom: u8,
    chroma_log2_denom: u8,
    luma_l0_flag: u8,
    luma_l0: [[i16; 32]; 2],
    chroma_l0_flag: u8,
    chroma_l0: [[[i16; 2]; 32]; 2],
    luma_l1_flag: u8,
    luma_l1: [[i16; 32]; 2],
    chroma_l1_flag: u8,
    chroma_l1: [[[i16; 2]; 32]; 2],
}

/// Gives a structure the value C's `{0}` would, for the caller to fill in.
macro_rules! zeroed_default {
    ($($name:ty),*) => {$(
        impl Default for $name {
            fn default() -> Self {
                // SAFETY: the structure holds only integers and arrays of them.
                unsafe { std::mem::zeroed() }
            }
        }
    )*};
}
zeroed_default!(PictureParameters, SliceParameters, Image, ImageFormat);

#[repr(C)]
#[derive(Clone, Copy)]
struct ImageFormat {
    fourcc: u32,
    byte_order: u32,
    bits_per_pixel: u32,
    depth: u32,
    masks: [u32; 4],
    reserved: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Image {
    id: u32,
    format: ImageFormat,
    buffer: u32,
    width: u16,
    height: u16,
    data_size: u32,
    num_planes: u32,
    pitches: [u32; 3],
    offsets: [u32; 3],
    num_palette_entries: i32,
    entry_bytes: i32,
    component_order: [i8; 4],
    reserved: [u32; 4],
}

type Handle = *mut c_void;
type Status = c_int;
type Callback = Option<unsafe extern "C" fn(*mut c_void, *const c_char)>;

/// Declares the functions of a library and loads them all or none.
macro_rules! functions {
    ($api:ident { $($field:ident: $symbol:literal fn($($argument:ty),*) -> $result:ty;)* }) => {
        struct $api {
            $($field: unsafe extern "C" fn($($argument),*) -> $result,)*
        }

        impl $api {
            fn load(library: &Library) -> Option<Self> {
                // SAFETY: the types are those of the headers, and the library
                // outlives the pointers.
                unsafe {
                    Some(Self {
                        $($field: super::symbol(library, $symbol)?,)*
                    })
                }
            }
        }
    };
}

functions!(Api {
    set_info_callback: "vaSetInfoCallback" fn(Handle, Callback, *mut c_void) -> Callback;
    initialize: "vaInitialize" fn(Handle, *mut c_int, *mut c_int) -> Status;
    terminate: "vaTerminate" fn(Handle) -> Status;
    max_entrypoints: "vaMaxNumEntrypoints" fn(Handle) -> c_int;
    query_entrypoints: "vaQueryConfigEntrypoints" fn(Handle, c_int, *mut c_int, *mut c_int) -> Status;
    create_config: "vaCreateConfig" fn(Handle, c_int, c_int, *mut c_void, c_int, *mut u32) -> Status;
    destroy_config: "vaDestroyConfig" fn(Handle, u32) -> Status;
    create_surfaces: "vaCreateSurfaces" fn(Handle, c_uint, c_uint, c_uint, *mut u32, c_uint, *mut c_void, c_uint) -> Status;
    destroy_surfaces: "vaDestroySurfaces" fn(Handle, *mut u32, c_int) -> Status;
    create_context: "vaCreateContext" fn(Handle, u32, c_int, c_int, c_int, *mut u32, c_int, *mut u32) -> Status;
    destroy_context: "vaDestroyContext" fn(Handle, u32) -> Status;
    create_buffer: "vaCreateBuffer" fn(Handle, u32, c_int, c_uint, c_uint, *mut c_void, *mut u32) -> Status;
    destroy_buffer: "vaDestroyBuffer" fn(Handle, u32) -> Status;
    begin_picture: "vaBeginPicture" fn(Handle, u32, u32) -> Status;
    render_picture: "vaRenderPicture" fn(Handle, u32, *mut u32, c_int) -> Status;
    end_picture: "vaEndPicture" fn(Handle, u32) -> Status;
    sync_surface: "vaSyncSurface" fn(Handle, u32) -> Status;
    create_image: "vaCreateImage" fn(Handle, *mut ImageFormat, c_int, c_int, *mut Image) -> Status;
    get_image: "vaGetImage" fn(Handle, u32, c_int, c_int, c_uint, c_uint, u32) -> Status;
    destroy_image: "vaDestroyImage" fn(Handle, u32) -> Status;
    map_buffer: "vaMapBuffer" fn(Handle, u32, *mut *mut c_void) -> Status;
    unmap_buffer: "vaUnmapBuffer" fn(Handle, u32) -> Status;
});

functions!(DrmApi {
    get_display: "vaGetDisplayDRM" fn(c_int) -> Handle;
});

/// A libva call failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Failed(pub &'static str);

fn check(status: Status, call: &'static str) -> Result<(), Failed> {
    (status == 0).then_some(()).ok_or(Failed(call))
}

/// A GPU's decoder, opened through VA-API.
pub(crate) struct Display {
    api: Api,
    handle: NonNull<c_void>,
    _node: File,
    _libraries: [Library; 2],
}

/// What it takes to decode pictures of one size. The surfaces are numbered from
/// zero; [`Display::surface`] gives what libva calls them.
pub(crate) struct Session {
    config: u32,
    context: u32,
    surfaces: Vec<u32>,
    /// Where surfaces are copied to, to be read. The driver makes it in
    /// ordinary memory; a surface mapped in place can be very slow to read.
    image: Option<Image>,
    width: u32,
    height: u32,
}

// SAFETY: libva allows a display to be used from any thread, and every call
// goes through `&self` or `&mut self` of the one owner.
unsafe impl Send for Display {}

impl Display {
    /// The first render node whose driver decodes H.264, if any.
    pub(crate) fn open() -> Option<Self> {
        (128..136).find_map(|number| Self::open_node(&format!("/dev/dri/renderD{number}")))
    }

    fn open_node(path: &str) -> Option<Self> {
        let node = File::options().read(true).write(true).open(path).ok()?;
        let libraries = [
            super::load(&["libva.so.2"])?,
            super::load(&["libva-drm.so.2"])?,
        ];
        let api = Api::load(&libraries[0])?;
        let drm = DrmApi::load(&libraries[1])?;
        // SAFETY: the descriptor is a render node, kept open with the display.
        let handle = NonNull::new(unsafe { (drm.get_display)(node.as_raw_fd()) })?;
        let (mut major, mut minor) = (0, 0);
        // SAFETY: a new display; no callback stops libva reporting progress.
        let status = unsafe {
            (api.set_info_callback)(handle.as_ptr(), None, std::ptr::null_mut());
            (api.initialize)(handle.as_ptr(), &mut major, &mut minor)
        };
        if status != 0 {
            // SAFETY: a display that would not start is still to be freed.
            unsafe { (api.terminate)(handle.as_ptr()) };
            return None;
        }
        let display = Self {
            api,
            handle,
            _node: node,
            _libraries: libraries,
        };
        display
            .decodes(PROFILE_H264_CONSTRAINED_BASELINE)
            .then_some(display)
    }

    pub(crate) fn decodes(&self, profile: c_int) -> bool {
        // SAFETY: the display is initialized.
        let limit = unsafe { (self.api.max_entrypoints)(self.handle.as_ptr()) };
        let mut entrypoints = vec![0; usize::try_from(limit).unwrap_or(0)];
        let mut count = 0;
        // SAFETY: there is room for as many entries as libva asked for.
        let status = unsafe {
            (self.api.query_entrypoints)(
                self.handle.as_ptr(),
                profile,
                entrypoints.as_mut_ptr(),
                &mut count,
            )
        };
        let count = usize::try_from(count).unwrap_or(0).min(entrypoints.len());
        status == 0 && entrypoints[..count].contains(&ENTRYPOINT_VLD)
    }

    /// A session for coded pictures of `width` by `height` with `count`
    /// surfaces. It is to be handed back to [`Display::close`].
    pub(crate) fn session(
        &mut self,
        profile: c_int,
        width: u32,
        height: u32,
        count: usize,
    ) -> Result<Session, Failed> {
        let handle = self.handle.as_ptr();
        let mut session = Session {
            config: u32::MAX,
            context: u32::MAX,
            surfaces: vec![u32::MAX; count],
            image: None,
            width,
            height,
        };
        // SAFETY: with no attributes, libva takes the profile's defaults.
        check(
            unsafe {
                (self.api.create_config)(
                    handle,
                    profile,
                    ENTRYPOINT_VLD,
                    std::ptr::null_mut(),
                    0,
                    &mut session.config,
                )
            },
            "vaCreateConfig",
        )?;
        // SAFETY: there is room for `count` surfaces.
        let surfaces = check(
            unsafe {
                (self.api.create_surfaces)(
                    handle,
                    RT_FORMAT_YUV420,
                    width,
                    height,
                    session.surfaces.as_mut_ptr(),
                    count as c_uint,
                    std::ptr::null_mut(),
                    0,
                )
            },
            "vaCreateSurfaces",
        );
        if let Err(failed) = surfaces {
            session.surfaces.clear();
            self.close(session);
            return Err(failed);
        }
        // SAFETY: the surfaces were just made.
        let context = check(
            unsafe {
                (self.api.create_context)(
                    handle,
                    session.config,
                    width as c_int,
                    height as c_int,
                    PROGRESSIVE,
                    session.surfaces.as_mut_ptr(),
                    count as c_int,
                    &mut session.context,
                )
            },
            "vaCreateContext",
        );
        if let Err(failed) = context {
            session.context = u32::MAX;
            self.close(session);
            return Err(failed);
        }
        let mut format = ImageFormat {
            fourcc: FOURCC_NV12,
            byte_order: LSB_FIRST,
            bits_per_pixel: 12,
            ..ImageFormat::default()
        };
        let mut image = Image::default();
        // SAFETY: both arguments are writable.
        let created = check(
            unsafe {
                (self.api.create_image)(
                    handle,
                    &mut format,
                    width as c_int,
                    height as c_int,
                    &mut image,
                )
            },
            "vaCreateImage",
        );
        if let Err(failed) = created {
            self.close(session);
            return Err(failed);
        }
        session.image = Some(image);
        Ok(session)
    }

    pub(crate) fn close(&mut self, mut session: Session) {
        let handle = self.handle.as_ptr();
        // SAFETY: each was made for this display and is destroyed once.
        unsafe {
            if let Some(image) = session.image {
                (self.api.destroy_image)(handle, image.id);
            }
            if session.context != u32::MAX {
                (self.api.destroy_context)(handle, session.context);
            }
            if !session.surfaces.is_empty() {
                let count = session.surfaces.len() as c_int;
                (self.api.destroy_surfaces)(handle, session.surfaces.as_mut_ptr(), count);
            }
            if session.config != u32::MAX {
                (self.api.destroy_config)(handle, session.config);
            }
        }
    }

    /// Decodes one picture, made of `slices`, into surface number `target`.
    pub(crate) fn decode(
        &mut self,
        session: &Session,
        target: usize,
        picture: &PictureParameters,
        slices: &[(SliceParameters, &[u8])],
    ) -> Result<(), Failed> {
        let mut buffers = Vec::with_capacity(2 + 2 * slices.len());
        let result = self.render(session, target, picture, slices, &mut buffers);
        for buffer in buffers {
            // SAFETY: made by `render`, and the driver has finished with it.
            unsafe { (self.api.destroy_buffer)(self.handle.as_ptr(), buffer) };
        }
        result?;
        // SAFETY: the surface is one of this session's.
        check(
            unsafe { (self.api.sync_surface)(self.handle.as_ptr(), session.surfaces[target]) },
            "vaSyncSurface",
        )
    }

    /// Makes a buffer holding a copy of `size` bytes from `data`.
    fn buffer(
        &self,
        session: &Session,
        kind: c_int,
        data: *const u8,
        size: usize,
        buffers: &mut Vec<u32>,
    ) -> Result<(), Failed> {
        let size = c_uint::try_from(size).map_err(|_| Failed("vaCreateBuffer"))?;
        let mut buffer = 0;
        // SAFETY: the callers pass `size` readable bytes, which libva copies
        // and does not write.
        let status = unsafe {
            (self.api.create_buffer)(
                self.handle.as_ptr(),
                session.context,
                kind,
                size,
                1,
                data.cast_mut().cast(),
                &mut buffer,
            )
        };
        check(status, "vaCreateBuffer")?;
        buffers.push(buffer);
        Ok(())
    }

    fn render(
        &self,
        session: &Session,
        target: usize,
        picture: &PictureParameters,
        slices: &[(SliceParameters, &[u8])],
        buffers: &mut Vec<u32>,
    ) -> Result<(), Failed> {
        self.buffer(
            session,
            PICTURE_PARAMETER_BUFFER,
            (&raw const *picture).cast(),
            size_of::<PictureParameters>(),
            buffers,
        )?;
        let flat = IqMatrix::FLAT;
        self.buffer(
            session,
            IQ_MATRIX_BUFFER,
            (&raw const flat).cast(),
            size_of::<IqMatrix>(),
            buffers,
        )?;
        for (parameters, data) in slices {
            self.buffer(
                session,
                SLICE_PARAMETER_BUFFER,
                (&raw const *parameters).cast(),
                size_of::<SliceParameters>(),
                buffers,
            )?;
            self.buffer(
                session,
                SLICE_DATA_BUFFER,
                data.as_ptr(),
                data.len(),
                buffers,
            )?;
        }
        self.submit(session, target, buffers)
    }

    /// Hands the driver the buffers of one picture, to decode into surface
    /// number `target`.
    fn submit(&self, session: &Session, target: usize, buffers: &mut [u32]) -> Result<(), Failed> {
        let handle = self.handle.as_ptr();
        // SAFETY: the context and surface are this session's.
        check(
            unsafe { (self.api.begin_picture)(handle, session.context, session.surfaces[target]) },
            "vaBeginPicture",
        )?;
        // SAFETY: the list holds that many buffers.
        let rendered = check(
            unsafe {
                (self.api.render_picture)(
                    handle,
                    session.context,
                    buffers.as_mut_ptr(),
                    buffers.len() as c_int,
                )
            },
            "vaRenderPicture",
        );
        // SAFETY: a picture was begun, and is ended even after a failure.
        let ended = check(
            unsafe { (self.api.end_picture)(handle, session.context) },
            "vaEndPicture",
        );
        rendered.and(ended)
    }

    /// What libva calls surface number `index`.
    pub(crate) fn surface(session: &Session, index: usize) -> u32 {
        session.surfaces[index]
    }

    /// Copies a decoded surface out as NV12. `crop` is where the wanted picture
    /// starts and `size` how large it is, all even. Rows of `y` and `uv` are
    /// `size.0` long, with no padding.
    pub(crate) fn read(
        &mut self,
        session: &Session,
        index: usize,
        crop: (usize, usize),
        size: (usize, usize),
        y: &mut Vec<u8>,
        uv: &mut Vec<u8>,
    ) -> Result<(), Failed> {
        let image = session.image.as_ref().ok_or(Failed("vaCreateImage"))?;
        // SAFETY: the surface is this session's and the image is as large.
        check(
            unsafe {
                (self.api.get_image)(
                    self.handle.as_ptr(),
                    session.surfaces[index],
                    0,
                    0,
                    session.width,
                    session.height,
                    image.id,
                )
            },
            "vaGetImage",
        )?;
        self.copy(image, crop, size, y, uv)
    }

    fn copy(
        &self,
        image: &Image,
        (left, top): (usize, usize),
        (width, height): (usize, usize),
        y: &mut Vec<u8>,
        uv: &mut Vec<u8>,
    ) -> Result<(), Failed> {
        let handle = self.handle.as_ptr();
        let mut mapped = std::ptr::null_mut();
        // SAFETY: the buffer is the image's.
        check(
            unsafe { (self.api.map_buffer)(handle, image.buffer, &mut mapped) },
            "vaMapBuffer",
        )?;
        let data = if mapped.is_null() {
            &[]
        } else {
            // SAFETY: a mapped image buffer is `data_size` bytes, until it is
            // unmapped below.
            unsafe { std::slice::from_raw_parts(mapped.cast::<u8>(), image.data_size as usize) }
        };
        let plane = |plane: usize, first_row: usize, rows: usize, out: &mut Vec<u8>| {
            let pitch = image.pitches[plane] as usize;
            let start = image.offsets[plane] as usize + first_row * pitch + left;
            out.clear();
            out.reserve(width * rows);
            for row in 0..rows {
                let from = start + row * pitch;
                out.extend_from_slice(data.get(from..from + width)?);
            }
            Some(())
        };
        let copied = plane(0, top, height, y).and_then(|()| plane(1, top / 2, height / 2, uv));
        // SAFETY: mapped above; `data` is not used again.
        unsafe { (self.api.unmap_buffer)(handle, image.buffer) };
        copied.ok_or(Failed("an image smaller than its picture"))
    }
}

impl Drop for Display {
    fn drop(&mut self) {
        // SAFETY: the display is initialized and terminated once, before the
        // libraries unload.
        unsafe { (self.api.terminate)(self.handle.as_ptr()) };
    }
}

#[cfg(test)]
mod tests {
    use std::mem::{offset_of, size_of};

    use super::*;
    use crate::ffi::abi_check;

    /// The value of a bitfield word with one member set.
    macro_rules! bit {
        ($union:literal, $member:literal) => {
            concat!(
                "({ VAPictureParameterBufferH264 p = {0}; p.",
                $union,
                ".bits.",
                $member,
                " = 1; p.",
                $union,
                ".value; })"
            )
        };
    }

    #[test]
    fn declarations_match_the_headers() {
        use crate::hardware::{picture_bits as picture, sequence_bits as sequence};
        let checks = [
            ("sizeof(VAPictureH264)", size_of::<Picture>()),
            (
                "offsetof(VAPictureH264, BottomFieldOrderCnt)",
                offset_of!(Picture, bottom_poc),
            ),
            (
                "sizeof(VAPictureParameterBufferH264)",
                size_of::<PictureParameters>(),
            ),
            (
                "offsetof(VAPictureParameterBufferH264, picture_width_in_mbs_minus1)",
                offset_of!(PictureParameters, width_in_mbs_minus1),
            ),
            (
                "offsetof(VAPictureParameterBufferH264, num_ref_frames)",
                offset_of!(PictureParameters, num_ref_frames),
            ),
            (
                "offsetof(VAPictureParameterBufferH264, seq_fields)",
                offset_of!(PictureParameters, sequence_fields),
            ),
            (
                "offsetof(VAPictureParameterBufferH264, pic_init_qp_minus26)",
                offset_of!(PictureParameters, pic_init_qp_minus26),
            ),
            (
                "offsetof(VAPictureParameterBufferH264, pic_fields)",
                offset_of!(PictureParameters, picture_fields),
            ),
            (
                "offsetof(VAPictureParameterBufferH264, frame_num)",
                offset_of!(PictureParameters, frame_num),
            ),
            ("sizeof(VAIQMatrixBufferH264)", size_of::<IqMatrix>()),
            (
                "sizeof(VASliceParameterBufferH264)",
                size_of::<SliceParameters>(),
            ),
            (
                "offsetof(VASliceParameterBufferH264, slice_data_bit_offset)",
                offset_of!(SliceParameters, data_bit_offset),
            ),
            (
                "offsetof(VASliceParameterBufferH264, slice_type)",
                offset_of!(SliceParameters, slice_type),
            ),
            (
                "offsetof(VASliceParameterBufferH264, slice_beta_offset_div2)",
                offset_of!(SliceParameters, beta_offset_div2),
            ),
            (
                "offsetof(VASliceParameterBufferH264, RefPicList0)",
                offset_of!(SliceParameters, list0),
            ),
            (
                "offsetof(VASliceParameterBufferH264, RefPicList1)",
                offset_of!(SliceParameters, list1),
            ),
            ("sizeof(VAImageFormat)", size_of::<ImageFormat>()),
            ("sizeof(VAImage)", size_of::<Image>()),
            ("offsetof(VAImage, buf)", offset_of!(Image, buffer)),
            ("offsetof(VAImage, data_size)", offset_of!(Image, data_size)),
            ("offsetof(VAImage, pitches)", offset_of!(Image, pitches)),
            ("offsetof(VAImage, offsets)", offset_of!(Image, offsets)),
            ("VAProfileH264Main", PROFILE_H264_MAIN as usize),
            ("VAProfileH264High", PROFILE_H264_HIGH as usize),
            (
                "VAProfileH264ConstrainedBaseline",
                PROFILE_H264_CONSTRAINED_BASELINE as usize,
            ),
            ("VAEntrypointVLD", ENTRYPOINT_VLD as usize),
            ("VA_RT_FORMAT_YUV420", RT_FORMAT_YUV420 as usize),
            ("VA_PROGRESSIVE", PROGRESSIVE as usize),
            (
                "VAPictureParameterBufferType",
                PICTURE_PARAMETER_BUFFER as usize,
            ),
            ("VAIQMatrixBufferType", IQ_MATRIX_BUFFER as usize),
            (
                "VASliceParameterBufferType",
                SLICE_PARAMETER_BUFFER as usize,
            ),
            ("VASliceDataBufferType", SLICE_DATA_BUFFER as usize),
            ("VA_FOURCC_NV12", FOURCC_NV12 as usize),
            ("VA_LSB_FIRST", LSB_FIRST as usize),
            ("VA_PICTURE_H264_INVALID", PICTURE_INVALID as usize),
            (
                "VA_PICTURE_H264_SHORT_TERM_REFERENCE",
                PICTURE_SHORT_TERM as usize,
            ),
            (
                "VA_PICTURE_H264_LONG_TERM_REFERENCE",
                PICTURE_LONG_TERM as usize,
            ),
            (
                bit!("seq_fields", "chroma_format_idc"),
                sequence::CHROMA_420 as usize,
            ),
            (
                bit!("seq_fields", "gaps_in_frame_num_value_allowed_flag"),
                1 << sequence::GAPS_ALLOWED,
            ),
            (
                bit!("seq_fields", "frame_mbs_only_flag"),
                1 << sequence::FRAMES_ONLY,
            ),
            (
                bit!("seq_fields", "direct_8x8_inference_flag"),
                1 << sequence::DIRECT_8X8,
            ),
            (
                bit!("seq_fields", "MinLumaBiPredSize8x8"),
                1 << sequence::MIN_BIPRED_8X8,
            ),
            (
                bit!("seq_fields", "log2_max_frame_num_minus4"),
                1 << sequence::FRAME_NUM_BITS,
            ),
            (
                bit!("seq_fields", "pic_order_cnt_type"),
                1 << sequence::POC_TYPE,
            ),
            (
                bit!("seq_fields", "log2_max_pic_order_cnt_lsb_minus4"),
                1 << sequence::POC_LSB_BITS,
            ),
            (
                bit!("pic_fields", "entropy_coding_mode_flag"),
                1 << picture::CABAC,
            ),
            (
                bit!("pic_fields", "weighted_pred_flag"),
                1 << picture::WEIGHTED_PRED,
            ),
            (
                bit!("pic_fields", "weighted_bipred_idc"),
                1 << picture::WEIGHTED_BIPRED,
            ),
            (
                bit!("pic_fields", "transform_8x8_mode_flag"),
                1 << picture::TRANSFORM_8X8,
            ),
            (
                bit!("pic_fields", "constrained_intra_pred_flag"),
                1 << picture::CONSTRAINED_INTRA,
            ),
            (
                bit!("pic_fields", "pic_order_present_flag"),
                1 << picture::BOTTOM_FIELD_POC,
            ),
            (
                bit!("pic_fields", "deblocking_filter_control_present_flag"),
                1 << picture::DEBLOCKING_CONTROL,
            ),
            (
                bit!("pic_fields", "redundant_pic_cnt_present_flag"),
                1 << picture::REDUNDANT_COUNT,
            ),
            (
                bit!("pic_fields", "reference_pic_flag"),
                1 << picture::REFERENCE,
            ),
        ];
        let expressions: Vec<&str> = checks.iter().map(|&(c, _)| c).collect();
        if let Some(actual) = abi_check::evaluate("va", "#include <va/va.h>", None, &expressions) {
            abi_check::compare("VA-API", &checks, &actual);
        }
    }
}
