//! The video streams a sharing session hands out, and which output each shows.

use std::collections::HashMap;

use goshview_media::Display;
use zbus::{OwnedVariant, Variant};

use crate::bus::Results;

/// What the portal says about one stream.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SharedStream {
    /// The PipeWire node to connect to.
    pub node: u32,
    /// Where the source is in the compositor's logical space.
    pub position: Option<(i32, i32)>,
    /// Its size in that space.
    pub size: Option<(u32, u32)>,
    pub id: String,
    /// Names the matching region of an input device.
    pub mapping_id: String,
}

fn field<T>(properties: &HashMap<String, OwnedVariant>, name: &str) -> Option<T>
where
    T: TryFrom<Variant<'static>>,
{
    let value: &Variant<'static> = properties.get(name)?;
    T::try_from(value.try_clone().ok()?).ok()
}

/// The streams in the results of `Start`.
pub(crate) fn parse(results: &Results) -> Vec<SharedStream> {
    let Some(listed) = field::<Vec<(u32, HashMap<String, OwnedVariant>)>>(results, "streams")
    else {
        return Vec::new();
    };
    listed
        .into_iter()
        .filter(|&(node, _)| node != 0)
        .map(|(node, properties)| SharedStream {
            node,
            position: field::<(i32, i32)>(&properties, "position"),
            size: field::<(i32, i32)>(&properties, "size").and_then(|(width, height)| {
                (width > 0 && height > 0).then_some((width as u32, height as u32))
            }),
            id: field::<String>(&properties, "id").unwrap_or_default(),
            mapping_id: field::<String>(&properties, "mapping_id").unwrap_or_default(),
        })
        .collect()
}

/// For each stream, the index of the output it shows, if that can be told:
/// first by name, then by where it is, or because there is only one of each.
pub(crate) fn match_outputs(streams: &[SharedStream], outputs: &[Display]) -> Vec<Option<usize>> {
    let mut matches: Vec<Option<usize>> = vec![None; streams.len()];
    for (i, stream) in streams.iter().enumerate() {
        matches[i] = [&stream.mapping_id, &stream.id]
            .into_iter()
            .filter(|name| !name.is_empty())
            .find_map(|name| {
                (0..outputs.len()).find(|&j| outputs[j].id == *name && !matches.contains(&Some(j)))
            });
    }
    let only = streams.len() == 1 && outputs.len() == 1;
    for (i, stream) in streams.iter().enumerate() {
        if matches[i].is_none() {
            matches[i] = (0..outputs.len()).find(|&j| {
                (only || stream.position == Some((outputs[j].x, outputs[j].y)))
                    && !matches.contains(&Some(j))
            });
        }
    }
    matches
}

/// The displays being shared, one for each stream and in the same order. A
/// stream that matches no output is listed as a display of its own.
pub(crate) fn displays(streams: &[SharedStream], outputs: &[Display]) -> Vec<Display> {
    match_outputs(streams, outputs)
        .into_iter()
        .zip(streams)
        .enumerate()
        .map(|(i, (matched, stream))| {
            let mut display = match matched {
                Some(j) => outputs[j].clone(),
                None => {
                    let (x, y) = stream.position.unwrap_or_default();
                    let (width, height) = stream.size.unwrap_or_default();
                    Display {
                        id: if stream.id.is_empty() {
                            format!("PORTAL-{}", i + 1)
                        } else {
                            format!("PORTAL-{}", stream.id)
                        },
                        name: format!("Shared display {}", i + 1),
                        x,
                        y,
                        width,
                        height,
                        refresh_hz: 0,
                        scale: 1.0,
                        primary: false,
                        headless: false,
                    }
                }
            };
            display.primary = i == 0;
            display
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(id: &str, x: i32, y: i32) -> Display {
        Display {
            id: id.into(),
            name: format!("Monitor {id}"),
            x,
            y,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            scale: 1.0,
            primary: false,
            headless: false,
        }
    }

    fn stream(node: u32, position: Option<(i32, i32)>) -> SharedStream {
        SharedStream {
            node,
            position,
            size: Some((1920, 1080)),
            ..SharedStream::default()
        }
    }

    fn value<'a, T: Into<Variant<'a>>>(value: T) -> OwnedVariant {
        OwnedVariant::try_from(value.into()).unwrap()
    }

    #[test]
    fn reads_the_streams_of_a_started_session() {
        let properties: HashMap<&str, Variant<'_>> = HashMap::from([
            ("position", Variant::from((1920i32, 0i32))),
            ("size", Variant::from((2560i32, 1440i32))),
            ("source_type", Variant::from(1u32)),
            ("mapping_id", Variant::from("DP-2")),
        ]);
        let listed = vec![
            (0u32, HashMap::new()),
            (42u32, properties),
            (43u32, HashMap::new()),
        ];
        let results = Results::from([("streams".to_owned(), value(listed))]);
        assert_eq!(
            parse(&results),
            [
                SharedStream {
                    node: 42,
                    position: Some((1920, 0)),
                    size: Some((2560, 1440)),
                    id: String::new(),
                    mapping_id: "DP-2".into(),
                },
                SharedStream {
                    node: 43,
                    ..SharedStream::default()
                },
            ]
        );
        assert_eq!(parse(&Results::new()), []);
        let wrong = Results::from([("streams".to_owned(), value(7u32))]);
        assert_eq!(parse(&wrong), []);
    }

    #[test]
    fn matches_by_name_before_position() {
        let outputs = [output("DP-1", 0, 0), output("DP-2", 1920, 0)];
        let mut named = stream(1, Some((0, 0)));
        named.mapping_id = "DP-2".into();
        // The named stream claims its output although the other came first.
        let streams = [stream(2, Some((1920, 0))), named];
        assert_eq!(match_outputs(&streams, &outputs), [None, Some(1)]);

        let streams = [stream(1, Some((1920, 0))), stream(2, Some((0, 0)))];
        assert_eq!(match_outputs(&streams, &outputs), [Some(1), Some(0)]);
    }

    #[test]
    fn one_stream_of_one_output_needs_no_position() {
        let outputs = [output("eDP-1", 0, 0)];
        assert_eq!(match_outputs(&[stream(1, None)], &outputs), [Some(0)]);
        // Two streams cannot both be it.
        assert_eq!(
            match_outputs(
                &[stream(1, Some((0, 0))), stream(2, Some((0, 0)))],
                &outputs
            ),
            [Some(0), None]
        );
    }

    #[test]
    fn lists_what_matches_no_output_by_itself() {
        let outputs = [output("DP-1", 0, 0), output("DP-2", 1920, 0)];
        let mut lost = stream(5, Some((9000, 0)));
        lost.id = "window".into();
        let found = displays(&[stream(4, Some((1920, 0))), lost], &outputs);
        assert_eq!(found[0].id, "DP-2");
        assert!(found[0].primary);
        assert_eq!(found[1].id, "PORTAL-window");
        assert_eq!(found[1].name, "Shared display 2");
        assert_eq!((found[1].x, found[1].width), (9000, 1920));
        assert!(!found[1].primary);
        assert_eq!(displays(&[stream(4, None)], &outputs)[0].id, "PORTAL-1");
    }
}
