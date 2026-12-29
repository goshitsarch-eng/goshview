//! Where H.265 is not decoded on the GPU yet, which is everywhere but Linux:
//! there is never a decoder, so a viewer asks hosts for H.264.

use std::convert::Infallible;

use crate::hardware::{Error, Frame};

pub(crate) fn available() -> bool {
    false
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
