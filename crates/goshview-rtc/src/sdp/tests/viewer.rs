//! The viewer side: our offer, through the ported host, back to our answer
//! parser.

use std::net::{IpAddr, SocketAddr};

use super::*;

const VIEWER_FINGERPRINT: &str = "01:23:45:67:89:AB:CD:EF:01:23:45:67:89:AB:CD:EF:\
                                  01:23:45:67:89:AB:CD:EF:01:23:45:67:89:AB:CD:EF";
const HOST_FINGERPRINT: &str = "FE:DC:BA:98:76:54:32:10:FE:DC:BA:98:76:54:32:10:\
                                FE:DC:BA:98:76:54:32:10:FE:DC:BA:98:76:54:32:10";
const VIDEO_SSRC: u32 = 0x1111_2222;
const RTX_SSRC: u32 = 0x3333_4444;
const AUDIO_SSRC: u32 = 0x5555_6666;
const ALL_CODECS: [OfferCodec; 3] = [
    OfferCodec::H264_HIGH,
    OfferCodec::H265_MAIN,
    OfferCodec::H265_MAIN10,
];

fn viewer_candidates() -> [SocketAddr; 2] {
    [
        "100.64.0.2:50000".parse().unwrap(),
        "[fd7a:115c:a1e0::2]:50000".parse().unwrap(),
    ]
}

fn offer_params<'a>(candidates: &'a [SocketAddr], codecs: &'a [OfferCodec]) -> OfferParams<'a> {
    OfferParams {
        ice_ufrag: "viewUfrg",
        ice_pwd: "viewerPassword0123456789",
        fingerprint: VIEWER_FINGERPRINT,
        candidates,
        video_codecs: codecs,
        audio: true,
        session_version: 2,
    }
}

fn answer_params(offer: &Offer) -> AnswerParams<'_> {
    AnswerParams {
        offer,
        ice_ufrag: "hostUfrg",
        ice_pwd: "hostPassword012345678901",
        fingerprint: HOST_FINGERPRINT,
        dtls_server: true,
        video_ssrc: VIDEO_SSRC,
        rtx_ssrc: RTX_SSRC,
        audio_ssrc: AUDIO_SSRC,
        accept_audio: true,
        accept_data_channel: true,
        session_version: 2,
        port: 40123,
        host_ips: &[],
    }
}

const HOST_IPS: [IpAddr; 1] = [IpAddr::V4(std::net::Ipv4Addr::new(100, 64, 0, 1))];

/// The offers checked against the C in the golden test are the ones
/// [`create_offer`] writes.
#[test]
fn golden_viewer_offers_are_current() {
    let candidates = viewer_candidates();
    let all = create_offer(&offer_params(&candidates, &ALL_CODECS)).unwrap();
    assert_eq!(all, include_str!("../testdata/viewer-all-codecs.sdp"));

    let mut params = offer_params(&candidates, &ALL_CODECS[..1]);
    params.audio = false;
    let h264 = create_offer(&params).unwrap();
    assert_eq!(h264, include_str!("../testdata/viewer-h264-no-audio.sdp"));
}

#[test]
fn round_trip() {
    let candidates = viewer_candidates();
    let sdp = create_offer(&offer_params(&candidates, &ALL_CODECS)).unwrap();

    // (preference, codec, payload type, fmtp the answer must carry)
    let cases = [
        (
            CodecPreference::H264,
            VideoCodec::H264,
            96,
            "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=640034",
        ),
        (
            CodecPreference::H265,
            VideoCodec::H265,
            98,
            "level-id=156;profile-id=1;tier-flag=0;tx-mode=SRST",
        ),
        (
            CodecPreference::H265Main10,
            VideoCodec::H265,
            100,
            "level-id=156;profile-id=2;tier-flag=0;tx-mode=SRST",
        ),
    ];
    for (preference, codec, pt, fmtp) in cases {
        let offer = Offer::parse(&sdp, preference).unwrap();
        assert_eq!(offer.ice_ufrag, "viewUfrg");
        assert_eq!(offer.ice_pwd, "viewerPassword0123456789");
        assert_eq!(offer.fingerprint, VIEWER_FINGERPRINT);
        assert_eq!(offer.setup, Setup::ActPass);
        assert_eq!(offer.candidates, candidates);
        assert_eq!(offer.bundle_mids, ["0", "1", "2"]);
        assert!(offer.video_send_enabled());
        assert!(offer.audio_send_enabled());
        assert!(offer.video.rtcp_mux);
        assert!(offer.audio.as_ref().unwrap().stereo);

        let answer = generate_answer(&AnswerParams {
            host_ips: &HOST_IPS,
            ..answer_params(&offer)
        })
        .unwrap();
        let answer = Answer::parse(&answer).unwrap();

        assert_eq!(
            answer,
            Answer {
                ice_ufrag: "hostUfrg".to_owned(),
                ice_pwd: "hostPassword012345678901".to_owned(),
                fingerprint: HOST_FINGERPRINT.to_owned(),
                setup: Setup::Passive,
                candidates: vec![SocketAddr::new(HOST_IPS[0], 40123)],
                video: AnswerVideo {
                    mid: "0".to_owned(),
                    codec,
                    pt,
                    rtx_pt: Some(pt + 1),
                    ssrc: Some(VIDEO_SSRC),
                    rtx_ssrc: Some(RTX_SSRC),
                    fmtp: fmtp.to_owned(),
                    feedback: Feedback {
                        nack: true,
                        nack_pli: true,
                        ccm_fir: true,
                        transport_cc: true,
                    },
                    playout_delay_ext_id: Some(5),
                    twcc_ext_id: Some(3),
                    direction: Direction::SendOnly,
                },
                audio: Some(AnswerAudio {
                    mid: "1".to_owned(),
                    pt: 111,
                    ssrc: Some(AUDIO_SSRC),
                    fmtp: "minptime=10;useinbandfec=1;stereo=1;sprop-stereo=1".to_owned(),
                    stereo: true,
                }),
                data_channel: Some(AnswerDataChannel {
                    mid: "2".to_owned(),
                    sctp_port: DEFAULT_SCTP_PORT,
                    max_message_size: MAX_MESSAGE_SIZE,
                }),
            }
        );
    }
}

#[test]
fn round_trip_with_parts_turned_down() {
    let candidates = viewer_candidates();
    let mut params = offer_params(&candidates, &ALL_CODECS[1..2]);
    params.audio = false;
    let sdp = create_offer(&params).unwrap();
    // Only H.265 is offered, so it is used whatever the host prefers.
    let offer = Offer::parse(&sdp, CodecPreference::H264).unwrap();
    assert_eq!(offer.video.codec, VideoCodec::H265);
    assert!(!offer.audio_send_enabled());

    let answer = generate_answer(&AnswerParams {
        host_ips: &HOST_IPS,
        dtls_server: false,
        rtx_ssrc: 0,
        accept_data_channel: false,
        ..answer_params(&offer)
    })
    .unwrap();
    let answer = Answer::parse(&answer).unwrap();
    assert_eq!(answer.setup, Setup::Active);
    assert_eq!(answer.video.rtx_pt, None);
    assert_eq!(answer.video.rtx_ssrc, None);
    assert_eq!(answer.video.ssrc, Some(VIDEO_SSRC));
    assert!(!answer.video.feedback.nack);
    assert_eq!(answer.audio, None);
    assert_eq!(answer.data_channel, None);
}

#[test]
fn offer_bounds_its_candidates_and_checks_its_values() {
    let many: Vec<SocketAddr> = (1..=20u8)
        .map(|i| SocketAddr::from(([10, 0, 0, i], 1000)))
        .collect();
    let sdp = create_offer(&offer_params(&many, &ALL_CODECS)).unwrap();
    assert_eq!(sdp.matches("a=candidate:").count(), MAX_CANDIDATES);

    let good = offer_params(&[], &ALL_CODECS);
    assert!(create_offer(&good).is_ok());
    let injected = "viewUfrg\r\na=setup:passive";
    let short_pwd = "p".repeat(21);
    let short_fingerprint = &VIEWER_FINGERPRINT[3..];
    let too_many = [OfferCodec::H264_HIGH; 8];
    for (bad, name) in [
        (
            OfferParams {
                ice_ufrag: injected,
                ..good
            },
            "ice_ufrag",
        ),
        (
            OfferParams {
                ice_pwd: &short_pwd,
                ..good
            },
            "ice_pwd",
        ),
        (
            OfferParams {
                fingerprint: short_fingerprint,
                ..good
            },
            "fingerprint",
        ),
        (
            OfferParams {
                video_codecs: &[],
                ..good
            },
            "video_codecs",
        ),
        (
            OfferParams {
                video_codecs: &too_many,
                ..good
            },
            "video_codecs",
        ),
    ] {
        assert_eq!(create_offer(&bad), Err(SdpError::InvalidParameter(name)));
    }
    // Seven codecs still leave Opus its payload type.
    let seven = offer_params(&[], &too_many[..7]);
    let sdp = create_offer(&seven).unwrap();
    assert!(sdp.contains("SAVPF 96 97 98 99 100 101 102 103 104 105 106 107 108 109\r\n"));
}

#[test]
fn answer_parser_rejects_bad_answers() {
    let good = "v=0\r\n\
                m=video 9 UDP/TLS/RTP/SAVPF 96\r\n\
                a=ice-ufrag:uf\r\n\
                a=ice-pwd:pw\r\n\
                a=fingerprint:sha-256 aa:bb\r\n\
                a=setup:active\r\n\
                a=rtpmap:96 H264/90000\r\n";
    let answer = Answer::parse(good).unwrap();
    assert_eq!(answer.fingerprint, "AA:BB");
    assert_eq!(answer.video.direction, Direction::SendRecv);
    assert_eq!(answer.video.ssrc, None);

    let error = |from: &str, to: &str| Answer::parse(&good.replace(from, to)).unwrap_err();
    assert_eq!(error("m=video 9", "m=video 0"), SdpError::MissingVideo);
    assert_eq!(error("m=video 9", "m=video x"), SdpError::MissingVideo);
    assert_eq!(error("H264", "VP8"), SdpError::NoSupportedCodec);
    assert_eq!(error("SAVPF 96", "SAVPF 97"), SdpError::NoSupportedCodec);
    assert_eq!(
        error("a=ice-ufrag:uf\r\n", ""),
        SdpError::MissingIceCredentials
    );
    assert_eq!(
        error("ufrag:uf", &format!("ufrag:{}", "u".repeat(257))),
        SdpError::IceCredentialLength
    );
    assert_eq!(error("sha-256", "sha-1"), SdpError::MissingFingerprint);
    assert_eq!(error("active", "actpass"), SdpError::MissingSetup);
    assert_eq!(error("v=0", "v=\x1b"), SdpError::ControlCharacter);
    assert_eq!(error("v=0", "v=\0"), SdpError::ControlCharacter);
}

#[test]
fn answer_parser_takes_session_level_transport() {
    let sdp = "v=0\n\
               a=ice-ufrag:uf\n\
               a=ice-pwd:pw\n\
               a=fingerprint:sha-256 AA\n\
               a=setup:passive\n\
               m=video 9 UDP/TLS/RTP/SAVPF 100 101\n\
               a=rtpmap:100 H265/90000\n\
               a=rtpmap:101 rtx/90000\n\
               a=fmtp:101 apt=100\n\
               a=rtcp-fb:* nack\n\
               a=ssrc:5 cname:x\n\
               a=ssrc:6 cname:x\n\
               m=application 9 UDP/DTLS/SCTP webrtc-datachannel\n\
               a=max-message-size:0\n";
    let answer = Answer::parse(sdp).unwrap();
    assert_eq!(answer.setup, Setup::Passive);
    assert_eq!(answer.video.rtx_pt, Some(101));
    assert_eq!((answer.video.ssrc, answer.video.rtx_ssrc), (Some(5), None));
    assert!(answer.video.feedback.nack);
    let data = answer.data_channel.unwrap();
    assert_eq!(data.sctp_port, DEFAULT_SCTP_PORT);
    assert_eq!(data.max_message_size, MAX_MESSAGE_SIZE);
}

/// Truncating and corrupting descriptions must not panic.
#[test]
fn parsers_survive_damaged_input() {
    let candidates = viewer_candidates();
    let offer_sdp = create_offer(&offer_params(&candidates, &ALL_CODECS)).unwrap();
    let offer = Offer::parse(&offer_sdp, CodecPreference::H265).unwrap();
    let answer_sdp = generate_answer(&AnswerParams {
        host_ips: &HOST_IPS,
        ..answer_params(&offer)
    })
    .unwrap();

    for sdp in [offer_sdp, answer_sdp] {
        assert!(sdp.is_ascii());
        let try_both = |text: &str| {
            let _ = Offer::parse(text, CodecPreference::H265Main10);
            let _ = Answer::parse(text);
        };
        for at in 0..sdp.len() {
            try_both(&sdp[..at]);
            try_both(&sdp[at..]);
            for inserted in [" ", "\u{e9}", "99999999999999999999", "="] {
                let mut damaged = sdp.clone();
                damaged.insert_str(at, inserted);
                try_both(&damaged);
            }
        }
    }
}

/// The viewer reads every answer the C host wrote for the golden offers.
#[test]
fn parses_the_c_hosts_answers() {
    let mut parsed = 0;
    for entry in std::fs::read_dir(testdata()).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|ext| ext != "golden") {
            continue;
        }
        let golden = std::fs::read_to_string(&path).unwrap();
        // Each answer is preceded by "answer <n> <length>".
        for (at, _) in golden.match_indices("\nanswer ") {
            let (header, rest) = golden[at + 1..].split_once('\n').unwrap();
            let len: usize = header.rsplit_once(' ').unwrap().1.parse().unwrap();
            let sdp = &rest[..len];
            let answer =
                Answer::parse(sdp).unwrap_or_else(|e| panic!("{}: {e}\n{sdp}", path.display()));
            assert_eq!(answer.ice_ufrag, "locufrag");
            let video_line = sdp
                .lines()
                .find(|line| line.starts_with("m=video ") && !line.starts_with("m=video 0 "))
                .unwrap();
            assert_eq!(
                video_line.split(' ').nth(3).unwrap(),
                answer.video.pt.to_string()
            );
            parsed += 1;
        }
    }
    assert!(parsed > 300, "only {parsed} answers");
}
