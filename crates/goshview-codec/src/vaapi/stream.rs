//! Takes apart what a driver encoded, and puts it together the way the host
//! sends it: one access unit, with parameter sets in front of every keyframe.

use super::sps;

const START_CODE: [u8; 4] = [0, 0, 0, 1];

/// What the driver was asked to encode, which is how its output is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Format {
    /// `constrained` if the profile asked for was constrained baseline.
    H264 {
        constrained: bool,
    },
    Hevc,
}

/// What a NAL unit is, as far as the encoder cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// An access unit delimiter, which has to stay first.
    Delimiter,
    Vps,
    Sps,
    Pps,
    /// A slice of a picture a decoder can start from.
    KeyframeSlice,
    Slice,
    Other,
}

fn kind(format: Format, nal: &[u8]) -> Kind {
    match format {
        Format::H264 { .. } => match nal[0] & 0x1f {
            1 => Kind::Slice,
            5 => Kind::KeyframeSlice,
            7 => Kind::Sps,
            8 => Kind::Pps,
            9 => Kind::Delimiter,
            _ => Kind::Other,
        },
        Format::Hevc => match nal[0] >> 1 & 0x3f {
            // BLA, IDR and CRA pictures. Nothing follows one of these that
            // needs a picture from before it, as there are no B pictures.
            16..=21 => Kind::KeyframeSlice,
            0..=31 => Kind::Slice,
            32 => Kind::Vps,
            33 => Kind::Sps,
            34 => Kind::Pps,
            35 => Kind::Delimiter,
            _ => Kind::Other,
        },
    }
}

/// Whether a slice is the first of its picture.
fn starts_picture(format: Format, nal: &[u8]) -> bool {
    match format {
        // `first_mb_in_slice` of zero is coded as a single one bit.
        Format::H264 { .. } => nal.get(1).is_some_and(|byte| byte & 0x80 != 0),
        // `first_slice_segment_in_pic_flag`.
        Format::Hevc => nal.get(2).is_some_and(|byte| byte & 0x80 != 0),
    }
}

/// The NAL units of an Annex B stream, without their start codes or the zeros
/// that trail them. `None` if the stream does not begin with a start code.
fn units(data: &[u8]) -> Option<Vec<&[u8]>> {
    let mut starts = Vec::new();
    let mut at = 0;
    while at + 3 <= data.len() {
        match data[at + 2] {
            1 if data[at] == 0 && data[at + 1] == 0 => {
                starts.push(at + 3);
                at += 3;
            }
            0 => at += 1,
            _ => at += 3,
        }
    }
    let first = *starts.first()?;
    if data[..first - 1].iter().any(|&byte| byte != 0) {
        return None;
    }
    let units = starts
        .iter()
        .enumerate()
        .map(|(index, &start)| {
            let mut end = starts.get(index + 1).map_or(data.len(), |next| next - 3);
            while end > start && data[end - 1] == 0 {
                end -= 1;
            }
            &data[start..end]
        })
        .filter(|nal| !nal.is_empty())
        .collect();
    Some(units)
}

fn push(out: &mut Vec<u8>, nal: &[u8]) {
    out.extend_from_slice(&START_CODE);
    out.extend_from_slice(nal);
}

/// The stream's parameter sets, each kind as it was last sent, in Annex B.
#[derive(Debug, Default)]
pub(super) struct Sets {
    vps: Vec<u8>,
    sps: Vec<u8>,
    pps: Vec<u8>,
}

/// What an access unit turned out to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Unit {
    pub keyframe: bool,
    /// For HEVC, how many bits pictures are counted in, if the unit said.
    pub order_count_bits: Option<u32>,
}

/// The sequence parameter set as it is sent on, if that is not as it came:
/// with what the driver left out of it.
fn completed(format: Format, nal: &[u8]) -> Option<Vec<u8>> {
    match format {
        Format::H264 { constrained } => sps::h264_completed(nal, constrained),
        Format::Hevc => sps::hevc_completed(nal),
    }
}

const NOT_ANNEX_B: &str = "the driver's output is not an Annex B stream";

/// Whether an access unit is a keyframe, and whether it holds parameter sets.
/// It has to be one picture, neither more nor less.
fn examine(format: Format, data: &[u8]) -> Result<(bool, bool), &'static str> {
    let (mut pictures, mut keyframe, mut has_sets) = (0, false, false);
    for nal in units(data).ok_or(NOT_ANNEX_B)? {
        match kind(format, nal) {
            kind @ (Kind::Slice | Kind::KeyframeSlice) => {
                pictures += u32::from(starts_picture(format, nal));
                keyframe |= kind == Kind::KeyframeSlice;
            }
            Kind::Vps | Kind::Sps | Kind::Pps => has_sets = true,
            Kind::Delimiter | Kind::Other => {}
        }
    }
    if pictures != 1 {
        return Err("the driver did not give one picture for the one it was given");
    }
    Ok((keyframe, has_sets))
}

/// Turns what the driver made of one picture, in `raw`, into the access unit
/// to send, in `out`. `raw` is left in no particular state.
///
/// Parameter sets are remembered, and put in front of every keyframe whether
/// or not the driver repeated them.
pub(super) fn assemble(
    format: Format,
    raw: &mut Vec<u8>,
    sets: &mut Sets,
    out: &mut Vec<u8>,
) -> Result<Unit, &'static str> {
    out.clear();
    let (keyframe, has_sets) = examine(format, raw)?;
    if !keyframe && !has_sets {
        std::mem::swap(raw, out);
        return Ok(Unit {
            keyframe,
            order_count_bits: None,
        });
    }
    let nals = units(raw).ok_or(NOT_ANNEX_B)?;
    let kinds: Vec<Kind> = nals.iter().map(|nal| kind(format, nal)).collect();

    let mut order_count_bits = None;
    let mut fresh = Sets::default();
    for (nal, kind) in nals.iter().zip(&kinds) {
        match kind {
            Kind::Vps => push(&mut fresh.vps, nal),
            Kind::Sps => {
                if format == Format::Hevc {
                    order_count_bits = sps::hevc(nal).map(|sps| sps.order_count_bits);
                }
                push(
                    &mut fresh.sps,
                    completed(format, nal).as_deref().unwrap_or(nal),
                );
            }
            Kind::Pps => push(&mut fresh.pps, nal),
            _ => {}
        }
    }
    for (kept, fresh) in [
        (&mut sets.vps, fresh.vps),
        (&mut sets.sps, fresh.sps),
        (&mut sets.pps, fresh.pps),
    ] {
        if !fresh.is_empty() {
            *kept = fresh;
        }
    }

    if keyframe {
        let missing = sets.sps.is_empty()
            || sets.pps.is_empty()
            || (format == Format::Hevc && sets.vps.is_empty());
        if missing {
            return Err("the driver made a keyframe without parameter sets");
        }
        let delimited = kinds[0] == Kind::Delimiter;
        if delimited {
            push(out, nals[0]);
        }
        out.extend_from_slice(&sets.vps);
        out.extend_from_slice(&sets.sps);
        out.extend_from_slice(&sets.pps);
        for (nal, kind) in nals.iter().zip(&kinds).skip(delimited.into()) {
            if !matches!(kind, Kind::Vps | Kind::Sps | Kind::Pps) {
                push(out, nal);
            }
        }
    } else {
        // Sets sent between keyframes stay where the driver put them.
        for (nal, kind) in nals.iter().zip(&kinds) {
            match kind {
                Kind::Sps => push(out, completed(format, nal).as_deref().unwrap_or(nal)),
                _ => push(out, nal),
            }
        }
    }
    Ok(Unit {
        keyframe,
        order_count_bits,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn annex_b(nals: &[&[u8]]) -> Vec<u8> {
        let mut data = Vec::new();
        for nal in nals {
            push(&mut data, nal);
        }
        data
    }

    const H264: Format = Format::H264 { constrained: false };

    fn types(format: Format, data: &[u8]) -> Vec<u8> {
        units(data)
            .unwrap()
            .iter()
            .map(|nal| match format {
                Format::H264 { .. } => nal[0] & 0x1f,
                Format::Hevc => nal[0] >> 1 & 0x3f,
            })
            .collect()
    }

    /// Parameter sets too short to be read, which are passed on as they are.
    const SPS: &[u8] = &[0x67, 0x42];
    const PPS: &[u8] = &[0x68, 0xce];
    const IDR: &[u8] = &[0x65, 0x88, 0x80];
    const P: &[u8] = &[0x41, 0x9a, 0x02];

    #[test]
    fn start_codes_of_either_length_are_found() {
        let data = [
            0, 0, 0, 1, 9, 0x10, 0, 0, 1, 0x41, 0x9a, 0, 0, 3, 1, 0, 0, 0, 0, 1, 6, 5, 0,
        ];
        assert_eq!(
            units(&data).unwrap(),
            [&[9, 0x10][..], &[0x41, 0x9a, 0, 0, 3, 1], &[6, 5]]
        );
        assert_eq!(units(&[0, 0, 1]).unwrap(), Vec::<&[u8]>::new());
        assert!(units(&[]).is_none());
        assert!(units(&[1, 0, 0, 1, 0x41]).is_none());
        assert!(units(&[0x41, 0x9a, 0x02]).is_none());
    }

    #[test]
    fn keyframes_get_the_parameter_sets_the_driver_left_out() {
        let mut sets = Sets::default();
        let mut out = Vec::new();
        let mut assemble =
            |nals: &[&[u8]], out: &mut Vec<u8>| assemble(H264, &mut annex_b(nals), &mut sets, out);

        // Nothing to put in front of it yet.
        assert!(assemble(&[IDR], &mut out).is_err());

        let unit = assemble(&[SPS, PPS, IDR], &mut out).unwrap();
        assert!(unit.keyframe);
        assert_eq!(types(H264, &out), [7, 8, 5]);

        let unit = assemble(&[P], &mut out).unwrap();
        assert!(!unit.keyframe);
        assert_eq!(out, annex_b(&[P]));

        // Bare, and behind a delimiter and a message.
        assert!(assemble(&[IDR], &mut out).unwrap().keyframe);
        assert_eq!(out, annex_b(&[SPS, PPS, IDR]));
        let (delimiter, message) = (&[9, 0x10][..], &[6, 5, 1, 0x80][..]);
        assert!(
            assemble(&[delimiter, message, IDR], &mut out)
                .unwrap()
                .keyframe
        );
        assert_eq!(out, annex_b(&[delimiter, SPS, PPS, message, IDR]));

        // A set that changes replaces the one kept, whatever it comes with.
        let other: &[u8] = &[0x68, 0xee];
        assert!(!assemble(&[other, P], &mut out).unwrap().keyframe);
        assert_eq!(out, annex_b(&[other, P]));
        assemble(&[IDR], &mut out).unwrap();
        assert_eq!(out, annex_b(&[SPS, other, IDR]));
    }

    #[test]
    fn anything_but_one_picture_is_refused() {
        let mut sets = Sets::default();
        let mut out = Vec::new();
        for (nals, one) in [
            (&[SPS, PPS][..], false),
            (&[SPS, PPS, IDR, P], false),
            (&[P, P], false),
            // A second slice that is not the first of a picture is fine.
            (&[P, &[0x41, 0x1a]], true),
        ] {
            let result = assemble(H264, &mut annex_b(nals), &mut sets, &mut out);
            assert_eq!(result.is_ok(), one, "{nals:?}");
        }
        assert!(assemble(H264, &mut vec![1, 2, 3], &mut sets, &mut out).is_err());
        assert!(assemble(H264, &mut Vec::new(), &mut sets, &mut out).is_err());
    }

    #[test]
    fn hevc_keyframes_need_all_three_sets() {
        let (vps, sps, pps) = (&[0x40, 1, 0x0c][..], &[0x42, 1][..], &[0x44, 1, 0xc0][..]);
        let (idr, trailing) = (&[0x28, 1, 0xaf][..], &[0x02, 1, 0xd0][..]);
        let mut sets = Sets::default();
        let mut out = Vec::new();
        let mut assemble = |nals: &[&[u8]], out: &mut Vec<u8>| {
            assemble(Format::Hevc, &mut annex_b(nals), &mut sets, out)
        };

        assert!(assemble(&[sps, pps, idr], &mut out).is_err());
        assert!(assemble(&[vps, sps, pps, idr], &mut out).unwrap().keyframe);
        assert_eq!(types(Format::Hevc, &out), [32, 33, 34, 20]);
        assert!(!assemble(&[trailing], &mut out).unwrap().keyframe);
        assert!(assemble(&[idr], &mut out).unwrap().keyframe);
        assert_eq!(out, annex_b(&[vps, sps, pps, idr]));
    }
}
