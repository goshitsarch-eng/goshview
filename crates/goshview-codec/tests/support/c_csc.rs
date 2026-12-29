//! The C colour conversion, compiled when the tests run.

#![allow(unsafe_code)]

use std::path::Path;
use std::process::Command;

use goshview_media::PixelFormat;
use libloading::Library;

use super::Buffer;

type ToI420 = unsafe extern "C" fn(
    *const u8,
    usize,
    u32,
    u32,
    u32,
    u32,
    i32,
    u32,
    u32,
    *mut u8,
    u32,
    *mut u8,
    *mut u8,
    u32,
) -> i32;

pub struct CConverter {
    to_i420: ToI420,
    _library: Library,
}

/// The planes without their padding.
#[derive(Debug, PartialEq, Eq)]
pub struct Planes {
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
}

fn fourcc(format: PixelFormat) -> u32 {
    use PixelFormat as F;
    let code = match format {
        F::Xrgb8888 => b"XR24",
        F::Argb8888 => b"AR24",
        F::Xbgr8888 => b"XB24",
        F::Abgr8888 => b"AB24",
        F::Bgrx8888 => b"BX24",
        F::Bgra8888 => b"BA24",
        F::Rgbx8888 => b"RX24",
        F::Rgba8888 => b"RA24",
        F::Xbgr2101010 => b"XB30",
        F::Abgr2101010 => b"AB30",
    };
    u32::from_le_bytes(*code)
}

impl CConverter {
    /// `None`, after saying why, once the C sources are gone or if there is no
    /// compiler.
    pub fn build(name: &str) -> Option<Self> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let source = root.join("linux/src/encoder/tr_sw_csc.c");
        if !source.exists() {
            eprintln!("skipping the comparison with C: {source:?} is gone");
            return None;
        }
        let output = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("libcsc-{name}-{}.so", std::process::id()));
        let status = Command::new("cc")
            .args(["-O2", "-shared", "-fPIC", "-o"])
            .arg(&output)
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/c/csc_shim.c"))
            .arg(&source)
            .arg("-I")
            .arg(root.join("linux/include"))
            .arg("-I")
            .arg(root.join("linux/src/encoder"))
            .status();
        match status {
            Ok(status) => assert!(status.success(), "the C conversion did not compile"),
            Err(error) => {
                eprintln!("skipping the comparison with C: no compiler ({error})");
                return None;
            }
        }
        // SAFETY: the library was just built from the shim, whose signature
        // `ToI420` repeats.
        let library = unsafe { Library::new(&output) }.unwrap();
        // SAFETY: as above.
        let to_i420 = unsafe { *library.get::<ToI420>("csc_to_i420").unwrap() };
        // The mapping outlives the file.
        std::fs::remove_file(&output).ok();
        Some(Self {
            to_i420,
            _library: library,
        })
    }

    /// Converts as the C encoder would, or `None` where it refuses the frame.
    pub fn convert(&self, buffer: &Buffer, width: u32, height: u32) -> Option<Planes> {
        assert!(width % 2 == 0 && height % 2 == 0);
        let (w, h) = (width as usize, height as usize);
        let mut planes = Planes {
            y: vec![0; w * h],
            u: vec![0; w / 2 * (h / 2)],
            v: vec![0; w / 2 * (h / 2)],
        };
        // SAFETY: the source is as long as we say, and each output plane holds
        // the rows and strides given.
        let result = unsafe {
            (self.to_i420)(
                buffer.data.as_ptr(),
                buffer.data.len(),
                buffer.width,
                buffer.height,
                buffer.stride,
                fourcc(buffer.format),
                i32::from(buffer.bottom_up),
                width,
                height,
                planes.y.as_mut_ptr(),
                width,
                planes.u.as_mut_ptr(),
                planes.v.as_mut_ptr(),
                width / 2,
            )
        };
        (result == 0).then_some(planes)
    }
}
