//! Just enough of an Annex B H.264 parser to check what the encoders signal.

/// The NAL units of an access unit, without their start codes.
pub fn nals(data: &[u8]) -> Vec<&[u8]> {
    let starts: Vec<usize> = data
        .windows(3)
        .enumerate()
        .filter(|(_, w)| *w == [0, 0, 1])
        .map(|(i, _)| i + 3)
        .collect();
    assert!(
        matches!(data, [0, 0, 1, ..] | [0, 0, 0, 1, ..]),
        "not Annex B: {:?}",
        &data[..data.len().min(8)]
    );
    starts
        .iter()
        .enumerate()
        .map(|(i, &start)| {
            let mut end = starts.get(i + 1).map_or(data.len(), |next| next - 3);
            while data[end - 1] == 0 {
                end -= 1;
            }
            &data[start..end]
        })
        .collect()
}

/// The `nal_unit_type` of each NAL unit.
pub fn nal_types(data: &[u8]) -> Vec<u8> {
    nals(data).iter().map(|nal| nal[0] & 0x1f).collect()
}

struct Bits {
    bytes: Vec<u8>,
    at: usize,
}

impl Bits {
    /// The payload of a NAL unit, emulation prevention removed.
    fn new(nal: &[u8]) -> Self {
        let mut bytes: Vec<u8> = Vec::new();
        for &byte in &nal[1..] {
            if byte == 3 && bytes.ends_with(&[0, 0]) {
                continue;
            }
            bytes.push(byte);
        }
        Self { bytes, at: 0 }
    }

    fn get(&mut self, count: u32) -> u32 {
        (0..count).fold(0, |value, _| {
            let bit = self.bytes[self.at / 8] >> (7 - self.at % 8) & 1;
            self.at += 1;
            value << 1 | u32::from(bit)
        })
    }

    fn flag(&mut self) -> bool {
        self.get(1) == 1
    }

    fn unsigned(&mut self) -> u32 {
        let mut zeros = 0;
        while !self.flag() {
            zeros += 1;
        }
        (1 << zeros) - 1 + self.get(zeros)
    }

    fn signed(&mut self) -> i32 {
        let value = self.unsigned();
        let half = value.div_ceil(2) as i32;
        if value % 2 == 1 { half } else { -half }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Colour {
    pub full_range: bool,
    pub primaries: u8,
    pub transfer: u8,
    pub matrix: u8,
}

#[derive(Debug)]
pub struct Sps {
    pub profile_idc: u8,
    /// The byte of `constraint_set` flags.
    pub profile_iop: u8,
    pub level_idc: u8,
    pub colour: Option<Colour>,
}

fn skip_scaling_list(bits: &mut Bits, size: u32) {
    let (mut last, mut next) = (8i32, 8i32);
    for _ in 0..size {
        if next != 0 {
            next = (last + bits.signed() + 256) % 256;
        }
        if next != 0 {
            last = next;
        }
    }
}

/// Reads the sequence parameter set of an access unit that has one.
pub fn sps(access_unit: &[u8]) -> Sps {
    let nal = nals(access_unit)
        .into_iter()
        .find(|nal| nal[0] & 0x1f == 7)
        .expect("no SPS");
    let mut bits = Bits::new(nal);
    let profile_idc = bits.get(8) as u8;
    let profile_iop = bits.get(8) as u8;
    let level_idc = bits.get(8) as u8;
    bits.unsigned(); // seq_parameter_set_id
    if [100, 110, 122, 244, 44, 83, 86, 118, 128].contains(&profile_idc) {
        let chroma = bits.unsigned();
        if chroma == 3 {
            bits.flag();
        }
        bits.unsigned();
        bits.unsigned();
        bits.flag();
        if bits.flag() {
            for list in 0..if chroma == 3 { 12 } else { 8 } {
                if bits.flag() {
                    skip_scaling_list(&mut bits, if list < 6 { 16 } else { 64 });
                }
            }
        }
    }
    bits.unsigned(); // log2_max_frame_num_minus4
    match bits.unsigned() {
        0 => {
            bits.unsigned();
        }
        1 => {
            bits.flag();
            bits.signed();
            bits.signed();
            for _ in 0..bits.unsigned() {
                bits.signed();
            }
        }
        _ => {}
    }
    bits.unsigned(); // max_num_ref_frames
    bits.flag();
    bits.unsigned(); // width
    bits.unsigned(); // height
    if !bits.flag() {
        bits.flag();
    }
    bits.flag();
    if bits.flag() {
        for _ in 0..4 {
            bits.unsigned(); // cropping
        }
    }
    let mut colour = None;
    if bits.flag() {
        // vui_parameters
        if bits.flag() && bits.get(8) == 255 {
            bits.get(32);
        }
        if bits.flag() {
            bits.flag(); // overscan
        }
        if bits.flag() {
            bits.get(3); // video_format
            let full_range = bits.flag();
            if bits.flag() {
                colour = Some(Colour {
                    full_range,
                    primaries: bits.get(8) as u8,
                    transfer: bits.get(8) as u8,
                    matrix: bits.get(8) as u8,
                });
            }
        }
    }
    Sps {
        profile_idc,
        profile_iop,
        level_idc,
        colour,
    }
}

/// Whether the picture parameter set asks for CABAC.
pub fn cabac(access_unit: &[u8]) -> bool {
    let nal = nals(access_unit)
        .into_iter()
        .find(|nal| nal[0] & 0x1f == 8)
        .expect("no PPS");
    let mut bits = Bits::new(nal);
    bits.unsigned(); // pic_parameter_set_id
    bits.unsigned(); // seq_parameter_set_id
    bits.flag()
}
