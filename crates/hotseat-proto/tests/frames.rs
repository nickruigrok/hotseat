//! The stream's wire format against `testdata/frames.json`, the byte-exact
//! vectors `@hotseat/viewer` is tested against too, so both sides agree.
#![cfg(test)]

use std::collections::BTreeMap;

use hotseat_proto::{
    CursorImage, InputEvent, MouseButton, ProtocolError, SeatMode, StreamFrame, Viewport,
};

const VECTORS: &str = include_str!("../testdata/frames.json");

/// One frame of each kind, named as in `testdata/frames.json`.
fn frames() -> BTreeMap<&'static str, StreamFrame> {
    server_frames().into_iter().chain(client_frames()).collect()
}

/// Frames the server sends (clipboard goes both ways).
fn server_frames() -> [(&'static str, StreamFrame); 8] {
    [
        (
            "config",
            StreamFrame::Config {
                viewport: Viewport {
                    width: 1440,
                    height: 900,
                    dpr: 1.5,
                },
                video_codec: "avc1.42E01F".to_owned(),
                audio_codec: "opus".to_owned(),
                mode: SeatMode::Observe,
            },
        ),
        (
            "tile",
            StreamFrame::Tile {
                x: 10,
                y: 20,
                width: 64,
                height: 32,
                webp: b"RIFF\0\0\0\0WEBP".to_vec(),
            },
        ),
        (
            "video",
            StreamFrame::Video {
                ts_us: 1_700_000_000_000_000,
                keyframe: true,
                h264: vec![0, 0, 0, 1, 0x67],
            },
        ),
        (
            "cursor_css",
            StreamFrame::Cursor {
                hot_x: 1,
                hot_y: 2,
                image: CursorImage::Css("text".to_owned()),
            },
        ),
        (
            "cursor_rgba",
            StreamFrame::Cursor {
                hot_x: 0,
                hot_y: 1,
                image: CursorImage::Rgba {
                    width: 2,
                    height: 1,
                    pixels: vec![255, 0, 0, 255, 0, 255, 0, 128],
                },
            },
        ),
        (
            "clipboard",
            StreamFrame::Clipboard {
                mime: "text/plain;charset=utf-8".to_owned(),
                data: "héllo 👋".as_bytes().to_vec(),
            },
        ),
        (
            "audio",
            StreamFrame::Audio {
                ts_us: 20_000,
                opus: vec![0xfc, 0xff, 0xfe],
            },
        ),
        (
            "file_download",
            StreamFrame::FileDownload {
                path: "reports/q1.pdf".to_owned(),
            },
        ),
    ]
}

/// Frames the viewer sends (mode goes both ways).
fn client_frames() -> [(&'static str, StreamFrame); 15] {
    [
        (
            "input_pointer_move",
            StreamFrame::Input(InputEvent::PointerMove { x: 0, y: u16::MAX }),
        ),
        (
            "input_pointer_down",
            StreamFrame::Input(InputEvent::PointerDown {
                x: 5,
                y: 6,
                button: MouseButton::Right,
            }),
        ),
        (
            "input_pointer_up",
            StreamFrame::Input(InputEvent::PointerUp {
                x: 5,
                y: 6,
                button: MouseButton::Middle,
            }),
        ),
        (
            "input_wheel",
            StreamFrame::Input(InputEvent::Wheel {
                x: 1,
                y: 1,
                dx: -120,
                dy: i32::MAX,
                continuous: true,
            }),
        ),
        ("request_keyframe", StreamFrame::RequestKeyframe),
        ("watch_active", StreamFrame::Watch { active: true }),
        ("watch_inactive", StreamFrame::Watch { active: false }),
        (
            "time_zone",
            StreamFrame::TimeZone {
                name: "America/St_Johns".to_owned(),
                offset_minutes: -150,
            },
        ),
        (
            "time_zone_unnamed",
            StreamFrame::TimeZone {
                name: String::new(),
                offset_minutes: 840,
            },
        ),
        (
            "input_key_down",
            StreamFrame::Input(InputEvent::KeyDown {
                keysym: 0x61,
                code: "KeyA".to_owned(),
            }),
        ),
        (
            "input_key_up",
            StreamFrame::Input(InputEvent::KeyUp {
                keysym: 0xff0d,
                code: "Enter".to_owned(),
            }),
        ),
        (
            "file_drop",
            StreamFrame::FileDrop {
                x: 300,
                y: 2,
                paths: vec!["a.txt".to_owned(), "dir/b é.png".to_owned()],
            },
        ),
        (
            "resize",
            StreamFrame::Resize(Viewport {
                width: 800,
                height: 600,
                dpr: 2.0,
            }),
        ),
        (
            "mode_with_reason",
            StreamFrame::Mode {
                mode: SeatMode::Agent,
                actor_id: "user_1".to_owned(),
                reason: Some("MFA completed".to_owned()),
            },
        ),
        (
            "mode_without_reason",
            StreamFrame::Mode {
                mode: SeatMode::Human,
                actor_id: String::new(),
                reason: None,
            },
        ),
    ]
}

fn vectors() -> BTreeMap<String, Vec<u8>> {
    let hex: BTreeMap<String, String> = serde_json::from_str(VECTORS).expect("valid JSON");
    hex.into_iter()
        .map(|(name, hex)| (name, from_hex(&hex)))
        .collect()
}

fn from_hex(hex: &str) -> Vec<u8> {
    (0..hex.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).expect("hex digits"))
        .collect()
}

#[test]
fn every_vector_names_a_frame() {
    let names: Vec<_> = vectors().into_keys().collect();
    let expected: Vec<_> = frames().into_keys().map(str::to_owned).collect();
    assert_eq!(names, expected);
}

#[test]
fn frames_encode_to_their_vectors() {
    let vectors = vectors();
    for (name, frame) in frames() {
        assert_eq!(frame.encode().as_ref(), Ok(&vectors[name]), "{name}");
    }
}

#[test]
fn vectors_decode_to_their_frames() {
    let frames = frames();
    for (name, bytes) in vectors() {
        assert_eq!(
            StreamFrame::decode(&bytes),
            Ok((frames[name.as_str()].clone(), bytes.len())),
            "{name}"
        );
    }
}

#[test]
fn decode_reads_a_stream_frame_by_frame() {
    let frames: Vec<_> = frames().into_values().collect();
    let stream: Vec<u8> = frames
        .iter()
        .flat_map(|frame| frame.encode().expect("encodes"))
        .collect();

    let mut rest = stream.as_slice();
    let mut decoded = Vec::new();
    while !rest.is_empty() {
        let (frame, used) = StreamFrame::decode(rest).expect("decodes");
        decoded.push(frame);
        rest = &rest[used..];
    }
    assert_eq!(decoded, frames);
}

#[test]
fn a_partial_frame_asks_for_more_bytes() {
    for (name, frame) in frames() {
        let bytes = frame.encode().expect("encodes");
        for cut in 0..bytes.len() {
            assert!(
                matches!(
                    StreamFrame::decode(&bytes[..cut]),
                    Err(ProtocolError::Incomplete { .. })
                ),
                "{name} cut at {cut}"
            );
        }
    }
}
