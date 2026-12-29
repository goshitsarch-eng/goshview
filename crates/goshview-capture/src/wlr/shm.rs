//! Memory shared with the compositor. All the unsafe code of this crate is
//! here and where it calls into here.

use std::io;
use std::os::fd::OwnedFd;
use std::ptr::{self, NonNull};

use rustix::fs::{MemfdFlags, SealFlags, fcntl_add_seals, ftruncate, memfd_create};
use rustix::mm::{MapFlags, ProtFlags, mmap, munmap};

/// A mapped anonymous file that the compositor writes frames into.
#[derive(Debug)]
pub(crate) struct Mapping {
    start: NonNull<u8>,
    len: usize,
}

// SAFETY: the mapping is owned by this value alone within this process and is
// not tied to the thread that made it. Access goes through `&self` for reads
// and `&mut self` for writes.
unsafe impl Send for Mapping {}
// SAFETY: as above; `&Mapping` only permits reads.
unsafe impl Sync for Mapping {}

impl Mapping {
    /// Returns the mapping and the file to hand to the compositor.
    pub fn new(len: usize) -> io::Result<(Self, OwnedFd)> {
        let file = memfd_create(
            "goshview-shm",
            MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
        )?;
        ftruncate(&file, len as u64)?;
        // The compositor gets the file too: without this, its shrinking the
        // file would turn our reads into a SIGBUS.
        fcntl_add_seals(&file, SealFlags::SHRINK | SealFlags::SEAL)?;
        // SAFETY: a new shared mapping at an address the kernel chooses
        // overlaps nothing, and the file is `len` bytes and cannot shrink.
        let start = unsafe {
            mmap(
                ptr::null_mut(),
                len,
                ProtFlags::READ | ProtFlags::WRITE,
                MapFlags::SHARED,
                &file,
                0,
            )
        }?;
        let start = NonNull::new(start.cast()).ok_or_else(|| io::Error::other("mmap gave null"))?;
        Ok((Self { start, len }, file))
    }

    /// The contents.
    ///
    /// # Safety
    ///
    /// The compositor must not be writing: no copy into this buffer may be
    /// outstanding for as long as the slice lives.
    pub unsafe fn bytes(&self) -> &[u8] {
        // SAFETY: `start` points to `len` mapped, initialized bytes until drop,
        // and the caller rules out concurrent writes by the other process.
        unsafe { std::slice::from_raw_parts(self.start.as_ptr(), self.len) }
    }

    /// The contents, writable.
    ///
    /// # Safety
    ///
    /// As for [`bytes`](Self::bytes).
    pub unsafe fn bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: as in `bytes`; `&mut self` rules out other slices here.
        unsafe { std::slice::from_raw_parts_mut(self.start.as_ptr(), self.len) }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: this is the mapping made in `new`, and no slice of it can
        // outlive `self`. A failure would only leak it.
        let _ = unsafe { munmap(self.start.as_ptr().cast(), self.len) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_writable_memory_that_cannot_be_shrunk_under_us() {
        let (mut mapping, file) = Mapping::new(10_000).unwrap();
        assert!(ftruncate(&file, 10).is_err());
        drop(file);
        // SAFETY: nothing else has the file.
        unsafe {
            assert!(mapping.bytes().iter().all(|&b| b == 0));
            mapping.bytes_mut()[9999] = 7;
            assert_eq!(mapping.bytes()[9999], 7);
        }
    }

    #[test]
    fn an_empty_mapping_is_an_error() {
        assert!(Mapping::new(0).is_err());
    }
}
