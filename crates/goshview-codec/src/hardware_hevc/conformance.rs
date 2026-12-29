//! The standard's own test streams, which exercise what no one encoder does.
//! They are not kept here: `tools/hevc-conformance.sh` fetches them and runs
//! this.

use std::path::Path;

use super::*;

/// Streams whose checksum is of other pictures than are shown here, and why.
const NOT_COMPARED: [(&str, &str); 5] = [
    // A decoder that holds pictures back to show them in order must drop the
    // ones still held when certain keyframes arrive. Pictures here are shown
    // as they are decoded, so those are shown too. Every picture the checksum
    // covers was compared with FFmpeg's and is the same.
    ("BUMPING_A", "drops pictures held back"),
    ("NoOutPrior_A", "drops pictures held back"),
    ("NoOutPrior_B", "drops pictures held back"),
    ("RAP_B", "drops pictures held back"),
    // Three of its 300 pictures differ from the standard's in a few pixels,
    // by 4 at most, on an Apple M5: it moves pictures between short and long
    // term more than any encoder does. GStreamer's decoder gets 25 wrong with
    // the same driver.
    (
        "RPS_E",
        "three pictures a few pixels out, on the one GPU tried",
    ),
];

/// Decodes every stream under `GOSHVIEW_HEVC_STREAMS`: a folder of folders
/// that each hold `stream.bit` and `md5`, the checksum of all its pictures in
/// the order they are shown, as planar 4:2:0. `GOSHVIEW_HEVC_ONLY` picks the
/// folders whose names contain it.
#[test]
#[ignore = "needs GOSHVIEW_HEVC_STREAMS; see tools/hevc-conformance.sh"]
fn streams_decode_to_their_checksums() {
    let folder = std::env::var_os("GOSHVIEW_HEVC_STREAMS").expect("GOSHVIEW_HEVC_STREAMS");
    let only = std::env::var("GOSHVIEW_HEVC_ONLY").unwrap_or_default();
    let mut folders: Vec<_> = std::fs::read_dir(&folder)
        .expect("a folder of streams")
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| path.join("stream.bit").exists())
        .collect();
    folders.sort();
    let (mut right, mut wrong) = (0, Vec::new());
    for path in folders {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if !name.contains(&only) {
            continue;
        }
        if let Some((_, why)) = NOT_COMPARED
            .iter()
            .find(|(stream, _)| name.starts_with(stream))
        {
            println!("left out  {name}: {why}");
            continue;
        }
        let decoded = decode(&path);
        if decoded.checksum == decoded.expected && decoded.errors == 0 {
            right += 1;
            println!("the same  {name}: {} pictures", decoded.pictures);
        } else {
            let refused = decoded.refused.unwrap_or_default();
            println!(
                "DIFFERENT {name}: {} pictures, {} refused. {refused}",
                decoded.pictures, decoded.errors
            );
            wrong.push(name);
        }
    }
    println!("{right} the same, {} different", wrong.len());
    assert!(right > 0, "no streams in {folder:?}");
    assert!(wrong.is_empty(), "{wrong:?}");
}

struct Decoded {
    checksum: String,
    expected: String,
    pictures: usize,
    errors: usize,
    /// What was wrong with the first access unit refused.
    refused: Option<String>,
}

fn decode(folder: &Path) -> Decoded {
    let stream = std::fs::read(folder.join("stream.bit")).expect("a stream");
    let expected = std::fs::read_to_string(folder.join("md5")).unwrap_or_default();
    let mut decoder = Decoder::new().expect("a GPU that decodes H.265");
    decoder.any_order = true;
    // Each picture with the sequence it is in and its place in that.
    let mut pictures: Vec<((u32, i32), Vec<u8>)> = Vec::new();
    let (mut errors, mut refused, mut sequence) = (0, None, 0);
    for unit in access_units(&stream) {
        match decoder.decode(&unit) {
            Ok(true) => {
                let (kind, order) = decoder.last;
                // Instantaneous and broken-link pictures start the count again.
                if (16..=20).contains(&kind) {
                    sequence += 1;
                }
                let frame = &decoder.frame;
                let mut planes = frame.y.clone();
                planes.extend(frame.uv.iter().step_by(2));
                planes.extend(frame.uv.iter().skip(1).step_by(2));
                pictures.push(((sequence, order), planes));
            }
            Ok(false) => {}
            Err(error) => {
                errors += 1;
                refused.get_or_insert_with(|| format!("{error:?}: {}", parts(&unit, &decoder)));
            }
        }
    }
    pictures.sort_by_key(|(order, _)| *order);
    let mut md5 = Md5::default();
    for (_, planes) in &pictures {
        md5.update(planes);
    }
    Decoded {
        checksum: md5.finish(),
        expected: expected.trim().to_lowercase(),
        pictures: pictures.len(),
        errors,
        refused,
    }
}

/// Cuts a stream where each picture's units begin.
fn access_units(stream: &[u8]) -> Vec<Vec<u8>> {
    let mut units = Vec::new();
    let (mut current, mut has_picture) = (Vec::new(), false);
    for unit in h264::nal_units(stream) {
        let Some(nal) = Nal::parse(unit) else {
            continue;
        };
        let slice = nal.is_slice() && nal.layer == 0;
        let begins = match nal.kind {
            // Parameter sets, delimiters and what else may only come first.
            32..=35 | 39 | 41..=44 | 48..=55 => true,
            _ => slice && unit.get(2).is_some_and(|byte| byte & 0x80 != 0),
        };
        if has_picture && begins {
            units.push(std::mem::take(&mut current));
            has_picture = false;
        }
        current.extend([0, 0, 0, 1]);
        current.extend(unit);
        has_picture |= slice;
    }
    units.extend((!current.is_empty()).then_some(current));
    units
}

/// Says which part of an access unit does not parse.
fn parts(access_unit: &[u8], decoder: &Decoder) -> String {
    let mut said = Vec::new();
    let (mut sequences, mut sets) = (decoder.sequences.clone(), decoder.pictures.clone());
    let mut before: Option<SliceHeader> = None;
    for unit in h264::nal_units(access_unit) {
        let Some(nal) = Nal::parse(unit) else {
            continue;
        };
        match nal.kind {
            h265::NAL_SPS => match Sps::parse(&unit[2..]) {
                Ok(sps) => {
                    let slot = sps.id as usize;
                    sequences[slot] = Some(sps);
                }
                Err(error) => said.push(format!("sequence set {error:?}")),
            },
            h265::NAL_PPS => match Pps::parse(&unit[2..]) {
                Ok(pps) => {
                    let slot = pps.id as usize;
                    sets[slot] = Some(pps);
                }
                Err(error) => said.push(format!("picture set {error:?}")),
            },
            _ if nal.is_slice() && nal.layer == 0 => {
                let sets = SliceHeader::pps_id(unit, nal).ok().and_then(|id| {
                    let pps = sets[id as usize].clone()?;
                    Some((sequences[pps.sps_id as usize].clone()?, pps))
                });
                let Some((sps, pps)) = sets else {
                    said.push("slice without its sets".to_owned());
                    continue;
                };
                match SliceHeader::parse(unit, nal, &sps, &pps, before.as_ref()) {
                    Ok(header) => {
                        said.push(format!("slice of kind {} at {}", nal.kind, header.address));
                        before = Some(header);
                    }
                    Err(error) => said.push(format!("slice of kind {} {error:?}", nal.kind)),
                }
            }
            _ => {}
        }
    }
    said.join("; ")
}

/// MD5, which is what the streams come with.
struct Md5 {
    state: [u32; 4],
    pending: Vec<u8>,
    length: u64,
}

impl Default for Md5 {
    fn default() -> Self {
        Self {
            state: [0x6745_2301, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476],
            pending: Vec::new(),
            length: 0,
        }
    }
}

impl Md5 {
    fn update(&mut self, data: &[u8]) {
        self.length += data.len() as u64;
        self.pending.extend_from_slice(data);
        let whole = self.pending.len() / 64 * 64;
        let pending = std::mem::take(&mut self.pending);
        for block in pending[..whole].as_chunks::<64>().0 {
            self.block(block);
        }
        self.pending = pending[whole..].to_vec();
    }

    fn finish(mut self) -> String {
        let bits = self.length * 8;
        let mut tail = std::mem::take(&mut self.pending);
        tail.push(0x80);
        while tail.len() % 64 != 56 {
            tail.push(0);
        }
        tail.extend(bits.to_le_bytes());
        for block in tail.as_chunks::<64>().0 {
            self.block(block);
        }
        let bytes = self.state.iter().flat_map(|word| word.to_le_bytes());
        bytes.map(|byte| format!("{byte:02x}")).collect()
    }

    fn block(&mut self, block: &[u8; 64]) {
        const SHIFTS: [u32; 16] = [7, 12, 17, 22, 5, 9, 14, 20, 4, 11, 16, 23, 6, 10, 15, 21];
        let mut words = [0u32; 16];
        for (word, bytes) in words.iter_mut().zip(block.as_chunks::<4>().0) {
            *word = u32::from_le_bytes(*bytes);
        }
        let [mut a, mut b, mut c, mut d] = self.state;
        for i in 0..64u32 {
            let (mixed, index) = match i / 16 {
                0 => ((b & c) | (!b & d), i),
                1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let constant = (f64::from(i + 1).sin().abs() * 4_294_967_296.0) as u32;
            let sum = a
                .wrapping_add(mixed)
                .wrapping_add(constant)
                .wrapping_add(words[index as usize]);
            let shift = SHIFTS[(i / 16 * 4 + i % 4) as usize];
            (a, d, c) = (d, c, b);
            b = b.wrapping_add(sum.rotate_left(shift));
        }
        for (state, add) in self.state.iter_mut().zip([a, b, c, d]) {
            *state = state.wrapping_add(add);
        }
    }
}

#[test]
fn md5_is_md5() {
    let mut md5 = Md5::default();
    md5.update(b"The quick brown fox jumps over the lazy dog");
    assert_eq!(md5.finish(), "9e107d9d372bb6826bd81d3542a419d6");
    assert_eq!(Md5::default().finish(), "d41d8cd98f00b204e9800998ecf8427e");
}

#[test]
fn a_stream_is_cut_at_each_picture() {
    // A parameter set, two slices of one picture, then a slice of the next.
    let stream = [
        &[0, 0, 0, 1, 33 << 1, 1, 9][..],
        &[0, 0, 1, 19 << 1, 1, 0x80],
        &[0, 0, 1, 19 << 1, 1, 0x40],
        &[0, 0, 0, 1, 1 << 1, 1, 0x80, 0],
    ]
    .concat();
    let units = access_units(&stream);
    assert_eq!(units.len(), 2);
    assert_eq!(h264::nal_units(&units[0]).count(), 3);
    assert_eq!(units[1], [0, 0, 0, 1, 2, 1, 0x80]);
}
