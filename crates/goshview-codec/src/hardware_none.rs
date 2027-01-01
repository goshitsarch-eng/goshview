//! On systems with neither VA-API nor VideoToolbox, nothing is decoded on the
//! GPU yet: there is never a decoder, so the viewer decodes in software.

use std::convert::Infallible;

#[allow(dead_code)]
pub(crate) enum Error {
    Damaged,
    Unable(&'static str),
}

pub(crate) struct Frame {
    pub width: usize,
    pub height: usize,
    pub y: Vec<u8>,
    pub uv: Vec<u8>,
}

pub(crate) struct Decoder {
    pub frame: Frame,
    never: Infallible,
}

impl Decoder {
    pub fn new() -> Option<Self> {
        None
    }

    pub fn reset(&mut self) {
        match self.never {}
    }

    pub fn decode(&mut self, _access_unit: &[u8]) -> Result<bool, Error> {
        match self.never {}
    }
}

pub(crate) fn available() -> bool {
    false
}
