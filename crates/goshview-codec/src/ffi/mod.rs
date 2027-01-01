//! The codec libraries, loaded at run time. All of the crate's `unsafe` code is
//! in this module.

#![allow(unsafe_code)]

#[cfg(target_os = "windows")]
pub(crate) mod mf_encode;
pub(crate) mod openh264;
pub(crate) mod openh264_decode;
#[cfg(target_os = "macos")]
#[path = "vt.rs"]
pub(crate) mod system;
#[cfg(target_os = "windows")]
#[path = "mf.rs"]
pub(crate) mod system;
#[cfg(target_os = "linux")]
pub(crate) mod va;
#[cfg(target_os = "linux")]
pub(crate) mod va_encode;
#[cfg(target_os = "macos")]
pub(crate) mod vt_encode;
pub(crate) mod x264;

use libloading::Library;

/// Loads the first of `names` that the dynamic loader can find.
fn load(names: &[&str]) -> Option<Library> {
    names.iter().find_map(|name| {
        // SAFETY: loading a library runs its initializers. The names are those
        // of the codec libraries the C host loads the same way, resolved by
        // the system's own search path.
        unsafe { Library::new(*name) }.ok()
    })
}

/// Looks up a function or returns `None`.
///
/// # Safety
///
/// `T` must be the function pointer type of the symbol called `name`, and the
/// result must not be called after `library` is dropped.
unsafe fn symbol<T: Copy>(library: &Library, name: &str) -> Option<T> {
    // SAFETY: the caller vouches for the type.
    unsafe { library.get::<T>(name) }.ok().map(|symbol| *symbol)
}

#[cfg(test)]
pub(crate) mod abi_check;
