//! One PipeWire stream on a thread loop of its own.

use std::ffi::{CStr, c_char, c_void};
use std::io;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicPtr, Ordering};

use goshview_media::BoxError;

use super::{ffi, pod};
use crate::SAMPLE_RATE;

pub(super) struct Stream {
    api: &'static ffi::Api,
    thread_loop: NonNull<c_void>,
    stream: *mut c_void,
}

/// What a stream is for.
pub(super) struct Setup<'a> {
    pub name: &'a CStr,
    pub properties: &'a [(&'a CStr, &'a CStr)],
    /// A PipeWire server other than the default one.
    pub remote: Option<&'a CStr>,
    pub direction: std::ffi::c_int,
    pub events: &'static ffi::StreamEvents,
}

impl Stream {
    /// Connects a stream of interleaved stereo float and starts its thread.
    /// The stream is put in `handle` before any callback can run.
    ///
    /// # Safety
    ///
    /// `data` must be what the callbacks of `setup.events` expect, and must
    /// outlive the returned stream.
    #[allow(unsafe_code)]
    pub unsafe fn connect(
        api: &'static ffi::Api,
        setup: &Setup<'_>,
        data: *mut c_void,
        handle: &AtomicPtr<c_void>,
    ) -> Result<Self, BoxError> {
        // SAFETY: the name is a string and properties are optional.
        let thread_loop = unsafe { (api.loop_new)(setup.name.as_ptr(), ptr::null()) };
        let mut this = Self {
            api,
            thread_loop: NonNull::new(thread_loop)
                .ok_or_else(|| last_error("could not create a thread loop"))?,
            stream: ptr::null_mut(),
        };
        // SAFETY: the loop was just made. Its lock is held while the stream is
        // made, and released before `this` can be dropped.
        unsafe { (api.loop_lock)(thread_loop) };
        // SAFETY: the caller's promise, and the loop is locked.
        let opened = unsafe { this.open(setup, data, handle) };
        // SAFETY: locked above.
        unsafe { (api.loop_unlock)(thread_loop) };
        opened?;
        Ok(this)
    }

    /// # Safety
    ///
    /// As [`connect`](Self::connect), with the loop locked.
    #[allow(unsafe_code)]
    unsafe fn open(
        &mut self,
        setup: &Setup<'_>,
        data: *mut c_void,
        handle: &AtomicPtr<c_void>,
    ) -> Result<(), BoxError> {
        let api = self.api;
        // SAFETY: a null key ends the list, so this makes empty properties.
        let props = unsafe { (api.properties_new)(ptr::null::<c_char>()) };
        if props.is_null() {
            return Err(last_error("could not create stream properties"));
        }
        let remote = setup.remote.map(|name| (c"remote.name", name));
        for (key, value) in setup.properties.iter().copied().chain(remote) {
            // SAFETY: both are strings, which are copied.
            unsafe { (api.properties_set)(props, key.as_ptr(), value.as_ptr()) };
        }
        // SAFETY: the loop is live; the stream takes the properties even if it
        // fails; the events are static; and the caller vouches for the data.
        self.stream = unsafe {
            (api.stream_new_simple)(
                (api.loop_get)(self.thread_loop.as_ptr()),
                setup.name.as_ptr(),
                props,
                setup.events,
                data,
            )
        };
        if self.stream.is_null() {
            return Err(last_error("could not create a stream"));
        }
        handle.store(self.stream, Ordering::Release);

        let format = pod::Format::stereo_f32(SAMPLE_RATE);
        let mut params = [format.0.as_ptr().cast::<c_void>()];
        // SAFETY: one parameter, a complete and aligned pod that is copied
        // during the call.
        let connected = unsafe {
            (api.stream_connect)(
                self.stream,
                setup.direction,
                ffi::ID_ANY,
                ffi::FLAG_AUTOCONNECT | ffi::FLAG_MAP_BUFFERS,
                params.as_mut_ptr(),
                1,
            )
        };
        if connected < 0 {
            let error = io::Error::from_raw_os_error(-connected);
            return Err(format!("could not connect to PipeWire: {error}").into());
        }
        // SAFETY: the loop is live and not yet running.
        if unsafe { (api.loop_start)(self.thread_loop.as_ptr()) } < 0 {
            return Err(last_error("could not start the PipeWire thread"));
        }
        Ok(())
    }
}

fn last_error(what: &str) -> BoxError {
    format!("{what}: {}", io::Error::last_os_error()).into()
}

impl Drop for Stream {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        // SAFETY: stopping, without the lock held, joins the loop's thread, so
        // no callback runs while the stream and loop are destroyed, each once.
        unsafe {
            (self.api.loop_stop)(self.thread_loop.as_ptr());
            if !self.stream.is_null() {
                (self.api.stream_destroy)(self.stream);
            }
            (self.api.loop_destroy)(self.thread_loop.as_ptr());
        }
    }
}

/// Why a stream stopped working, for a `state_changed` callback: `None` while
/// it still works.
///
/// # Safety
///
/// `error` is null or a string.
#[allow(unsafe_code)]
pub(super) unsafe fn failure(
    old: std::ffi::c_int,
    new: std::ffi::c_int,
    error: *const c_char,
) -> Option<String> {
    let lost = new == ffi::STATE_UNCONNECTED && old != ffi::STATE_UNCONNECTED;
    if new != ffi::STATE_ERROR && !lost {
        return None;
    }
    Some(if error.is_null() {
        "PipeWire disconnected the stream".to_owned()
    } else {
        // SAFETY: the caller's promise.
        unsafe { CStr::from_ptr(error) }
            .to_string_lossy()
            .into_owned()
    })
}
