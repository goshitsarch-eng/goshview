//! `tailrtc/tests/test_sdp.c`, case for case and in its order. The offers it
//! spells out are in `testdata` under `c-*`.
//!
//! Two of its cases have no counterpart: NULL arguments, and a too-small answer
//! buffer (the answer is returned as a `String`).

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use super::*;

macro_rules! offer_text {
    ($name:literal) => {
        include_str!(concat!("../testdata/c-", $name, ".sdp"))
    };
}

fn parse(sdp: &str) -> Result<Offer, SdpError> {
    Offer::parse(sdp, CodecPreference::default())
}

/// The answer parameters the C test builds up as it goes.
struct Params {
    video_ssrc: u32,
    rtx_ssrc: u32,
    audio_ssrc: u32,
    accept_audio: bool,
    accept_data_channel: bool,
    session_version: u32,
    port: u16,
}

impl Params {
    fn answer(&self, offer: &Offer) -> String {
        generate_answer(&AnswerParams {
            offer,
            ice_ufrag: "locufrag",
            ice_pwd: "localpassword123456789012",
            fingerprint: "AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:\
                          AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99",
            dtls_server: true,
            video_ssrc: self.video_ssrc,
            rtx_ssrc: self.rtx_ssrc,
            audio_ssrc: self.audio_ssrc,
            accept_audio: self.accept_audio,
            accept_data_channel: self.accept_data_channel,
            session_version: self.session_version,
            port: self.port,
            host_ips: &[IpAddr::V4(Ipv4Addr::LOCALHOST)],
        })
        .unwrap()
    }
}

#[test]
fn test_sdp_c() {
    let offer = parse(offer_text!("sample")).unwrap();
    assert_eq!(offer.ice_ufrag, "remufrag");
    assert_eq!(offer.ice_pwd, "remotepassword1234567890");
    assert_eq!(offer.setup, Setup::ActPass);
    assert_eq!(offer.video.mid, "0");
    assert!(offer.video.rtcp_mux);
    assert_eq!(offer.video.playout_delay_ext_id, Some(5));
    // H.264 High 640032 (PT 104) beats Constrained Baseline 42e01f (PT 102).
    assert_eq!(offer.video.codec, VideoCodec::H264);
    assert_eq!(offer.video.pt, 104);
    assert_eq!(offer.video.h264_profile_level_id, "640032");
    assert_eq!(offer.video.h264_packetization_mode, 1);
    assert_eq!(offer.sections.len(), 2);
    assert_eq!(
        offer.candidates,
        [SocketAddr::from((Ipv4Addr::LOCALHOST, 54321))]
    );

    let mut ap = Params {
        video_ssrc: 0x1234_5678,
        rtx_ssrc: 0,
        audio_ssrc: 0,
        accept_audio: false,
        accept_data_channel: false,
        session_version: 0,
        port: 40123,
    };
    let answer = ap.answer(&offer);
    assert!(answer.contains("a=group:BUNDLE 0\r\n"));
    assert!(answer.contains("m=video 40123 UDP/TLS/RTP/SAVPF 104\r\n"));
    assert!(answer.contains("a=setup:passive\r\n"));
    assert!(answer.contains("a=sendonly\r\n"));
    assert!(answer.contains("a=rtcp-mux\r\n"));
    assert!(answer.contains("a=rtpmap:104 H264/90000\r\n"));
    assert!(
        answer
            .contains("a=extmap:5 http://www.webrtc.org/experiments/rtp-hdrext/playout-delay\r\n")
    );
    assert!(answer.contains("a=candidate:1 1 udp "));
    assert!(answer.contains(" 127.0.0.1 40123 typ host"));
    assert!(answer.contains("m=application 0 UDP/DTLS/SCTP webrtc-datachannel\r\n"));

    // Adversarial 1: empty input.
    assert!(parse("").is_err());

    // Adversarial 2: missing video, credentials or fingerprint.
    assert_eq!(
        parse(offer_text!("audio-only")),
        Err(SdpError::MissingVideo)
    );
    for sdp in [offer_text!("no-ufrag"), offer_text!("no-pwd")] {
        assert_eq!(parse(sdp), Err(SdpError::MissingIceCredentials));
    }
    assert_eq!(
        parse(offer_text!("no-fingerprint")),
        Err(SdpError::MissingFingerprint)
    );

    // Adversarial 3: payload type 128 and "H264/900000" are not codecs.
    assert_eq!(
        parse(offer_text!("pt-128")),
        Err(SdpError::NoSupportedCodec)
    );

    // Adversarial 4: a malformed m= line is not a section; ids 0 and 15 are
    // ignored.
    let offer = parse(offer_text!("malformed-mline")).unwrap();
    assert_eq!(offer.sections.len(), 1);
    assert_eq!(offer.video.playout_delay_ext_id, None);

    // Adversarial 5: direction-qualified extmap.
    let offer = parse(offer_text!("extmap-direction")).unwrap();
    assert_eq!(offer.video.playout_delay_ext_id, Some(7));

    // Adversarial 6: a=fmtp before a=rtpmap.
    let offer = parse(offer_text!("fmtp-before-rtpmap")).unwrap();
    assert_eq!(offer.video.pt, 104);
    assert_eq!(offer.video.h264_packetization_mode, 1);
    assert_eq!(offer.video.h264_profile_level_id, "640032");

    // Adversarial 7: H.264 without packetization mode 1.
    for sdp in [offer_text!("mode-0"), offer_text!("no-fmtp")] {
        assert_eq!(parse(sdp), Err(SdpError::NoSupportedCodec));
    }

    // Adversarial 9: 256-character credentials are kept, 257 rejected.
    let offer = parse(offer_text!("creds-256")).unwrap();
    assert_eq!(offer.ice_ufrag, "u".repeat(256));
    assert_eq!(offer.ice_pwd, "p".repeat(256));
    for sdp in [offer_text!("ufrag-257"), offer_text!("pwd-257")] {
        assert_eq!(parse(sdp), Err(SdpError::IceCredentialLength));
    }

    // M2: H.265 with RTX, transport-cc and feedback.
    let offer = Offer::parse(offer_text!("hevc"), CodecPreference::from_name("H265")).unwrap();
    assert_eq!(offer.video.codec, VideoCodec::H265);
    assert_eq!(offer.video.pt, 108);
    assert_eq!(offer.video.rtx_pt, Some(109));
    assert_eq!(offer.video.twcc_ext_id, Some(3));
    assert_eq!(offer.video.playout_delay_ext_id, Some(5));
    let fb = offer.video.feedback;
    assert!(fb.nack && fb.nack_pli && fb.transport_cc);

    ap.video_ssrc = 0x1111_2222;
    ap.rtx_ssrc = 0x3333_4444;
    let answer = ap.answer(&offer);
    assert!(answer.contains("m=video 40123 UDP/TLS/RTP/SAVPF 108 109\r\n"));
    assert!(answer.contains("a=rtpmap:108 H265/90000\r\n"));
    assert!(answer.contains("a=rtpmap:109 rtx/90000\r\n"));
    assert!(answer.contains("a=fmtp:109 apt=108\r\n"));
    assert!(answer.contains("a=rtcp-fb:108 nack\r\n"));
    assert!(answer.contains("a=rtcp-fb:108 transport-cc\r\n"));
    assert!(answer.contains("a=ssrc-group:FID 286335522 858997828\r\n"));
    assert!(answer.contains(
        "a=extmap:3 http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01\r\n"
    ));

    // NACK is only advertised along with RTX.
    ap.rtx_ssrc = 0;
    let answer = ap.answer(&offer);
    assert!(!answer.contains("a=rtcp-fb:108 nack\r\n"));
    assert!(answer.contains("a=rtcp-fb:108 nack pli\r\n"));

    // Asking for H.265 of an H.264-only offer falls back.
    let offer = Offer::parse(offer_text!("sample"), CodecPreference::H265).unwrap();
    assert_eq!(offer.video.codec, VideoCodec::H264);
    assert_eq!(offer.video.pt, 104);

    // Of several H.265 types, the highest level wins.
    let offer = Offer::parse(offer_text!("multi-hevc"), CodecPreference::H265).unwrap();
    assert_eq!(offer.video.codec, VideoCodec::H265);
    assert_eq!(offer.video.pt, 110);

    // Wildcard a=rtcp-fb:* and sprop-max-don-diff rewriting.
    let offer = Offer::parse(offer_text!("wildcard-donl"), CodecPreference::H265).unwrap();
    assert_eq!(offer.video.codec, VideoCodec::H265);
    assert_eq!(offer.video.pt, 108);
    assert_eq!(offer.video.rtx_pt, Some(109));
    let fb = offer.video.feedback;
    assert!(fb.nack && fb.nack_pli && fb.transport_cc);

    ap.video_ssrc = 0x1111_2222;
    ap.rtx_ssrc = 0x3333_4444;
    let answer = ap.answer(&offer);
    assert!(answer.contains("a=rtcp-fb:108 nack\r\n"));
    assert!(answer.contains("a=rtcp-fb:108 nack pli\r\n"));
    assert!(answer.contains("a=rtcp-fb:108 transport-cc\r\n"));
    assert!(!answer.contains("sprop-max-don-diff=32767"));
    assert!(
        answer
            .contains("a=fmtp:108 level-id=153;profile-id=1;sprop-max-don-diff=0;tx-mode=SRST\r\n")
    );

    // M3: video, data channel and audio in one BUNDLE.
    let offer = parse(offer_text!("bundle")).unwrap();
    assert_eq!(offer.video.mid, "0");
    let data = offer.data_channel.as_ref().unwrap();
    assert_eq!((data.mid.as_str(), data.sctp_port), ("1", 5000));
    let audio = offer.audio.as_ref().unwrap();
    assert!(offer.audio_send_enabled());
    assert_eq!(audio.mid, "2");
    assert_eq!(audio.opus_pt, Some(111));
    assert!(audio.stereo);

    ap.video_ssrc = 0x1111_2222;
    ap.rtx_ssrc = 0;
    ap.audio_ssrc = 0x5555_6666;
    ap.accept_data_channel = true;
    ap.accept_audio = true;
    ap.session_version = 3;
    let answer = ap.answer(&offer);
    assert!(answer.contains("o=- 4219847261 3 IN IP4 127.0.0.1\r\n"));
    assert!(answer.contains("a=group:BUNDLE 0 1 2\r\n"));
    assert!(answer.contains("a=msid-semantic: WMS desktop-video\r\n"));
    assert!(answer.contains("a=msid:desktop-video screen\r\n"));
    assert!(answer.contains("a=msid:desktop-video system-audio\r\n"));
    assert!(answer.contains("m=application 40123 UDP/DTLS/SCTP webrtc-datachannel\r\n"));
    assert!(answer.contains("a=sctp-port:5000\r\n"));
    assert!(answer.contains("a=max-message-size:262144\r\n"));
    assert!(answer.contains("m=audio 40123 UDP/TLS/RTP/SAVPF 111\r\n"));
    assert!(answer.contains("a=rtpmap:111 opus/48000/2\r\n"));
    assert!(answer.contains("a=fmtp:111 minptime=10;useinbandfec=1;stereo=1;sprop-stereo=1\r\n"));
    assert!(answer.contains("a=ssrc:1431660134 cname:tailrtc\r\n"));

    // P1-1: inactive audio is answered inactive, not rejected.
    let offer = parse(offer_text!("inactive-audio")).unwrap();
    assert!(!offer.audio_send_enabled());
    assert_eq!(offer.audio.as_ref().map(|a| a.section), Some(1));
    ap.accept_audio = false;
    ap.accept_data_channel = false;
    ap.port = 9;
    let answer = ap.answer(&offer);
    assert!(answer.contains("a=group:BUNDLE 0 1\r\n"));
    assert!(answer.contains("m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n"));
    let audio_section = &answer[answer.find("m=audio 9 ").unwrap()..];
    assert!(audio_section.contains("a=inactive\r\n"));
    assert!(!audio_section.contains("a=sendonly\r\n"));
    assert!(!audio_section.contains("a=ssrc:"));

    // P1-2: bundle-only sections with port 0 are active.
    let offer = parse(offer_text!("bundle-only")).unwrap();
    assert!(offer.audio_send_enabled());
    let audio = offer.audio.as_ref().unwrap();
    assert_eq!((audio.section, audio.opus_pt), (1, Some(111)));
    let data = offer.data_channel.as_ref().unwrap();
    assert_eq!((data.section, data.sctp_port), (2, 5000));
    assert_eq!(data.max_message_size, DEFAULT_MAX_MESSAGE_SIZE);
    ap.accept_audio = true;
    ap.accept_data_channel = true;
    ap.port = 9;
    let answer = ap.answer(&offer);
    assert!(answer.contains("a=group:BUNDLE 0 1 2\r\n"));
    assert!(answer.contains("m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n"));
    assert!(answer.contains("m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\n"));
    assert!(!answer.contains("a=bundle-only"));

    // P1-3: a stopped audio section followed by its replacement.
    let offer = parse(offer_text!("replaced-audio")).unwrap();
    assert!(offer.audio_send_enabled());
    let audio = offer.audio.as_ref().unwrap();
    assert_eq!((audio.section, audio.mid.as_str()), (2, "2"));
    ap.accept_audio = true;
    ap.accept_data_channel = false;
    ap.port = 40123;
    let answer = ap.answer(&offer);
    assert!(answer.contains("a=group:BUNDLE 0 2\r\n"));
    let rejected = answer.find("m=audio 0 UDP/TLS/RTP/SAVPF 111\r\n").unwrap();
    let accepted = answer
        .find("m=audio 40123 UDP/TLS/RTP/SAVPF 111\r\n")
        .unwrap();
    assert!(rejected < accepted);
    let mid1 = rejected + answer[rejected..].find("a=mid:1\r\n").unwrap();
    assert!(mid1 < accepted);
    let mids2: Vec<usize> = answer.match_indices("a=mid:2\r\n").map(|m| m.0).collect();
    assert_eq!(mids2.len(), 1);
    assert!(mids2[0] > accepted);

    // P1-7: a=max-message-size, explicit and 0 for unlimited.
    let offer = parse(offer_text!("small-mms")).unwrap();
    assert_eq!(offer.data_channel.unwrap().max_message_size, 4096);
    let offer = parse(offer_text!("zero-mms")).unwrap();
    assert_eq!(
        offer.data_channel.unwrap().max_message_size,
        MAX_MESSAGE_SIZE
    );

    // RFC 8843 7.3.1: the BUNDLE tag order survives a different m= order.
    let offer = parse(offer_text!("bundle-order")).unwrap();
    assert_eq!((offer.video.mid.as_str(), offer.video.section), ("v", 1));
    assert!(offer.audio_send_enabled());
    let audio = offer.audio.as_ref().unwrap();
    assert_eq!((audio.mid.as_str(), audio.section), ("a", 0));
    ap.accept_audio = true;
    ap.accept_data_channel = false;
    ap.port = 40123;
    let answer = ap.answer(&offer);
    assert!(answer.contains("a=group:BUNDLE v a\r\n"));
    assert!(answer.contains("m=audio 40123 UDP/TLS/RTP/SAVPF 111\r\n"));
    assert!(answer.contains("m=video 40123 UDP/TLS/RTP/SAVPF 104\r\n"));
    assert!(answer.contains("a=fmtp:111 minptime=10;useinbandfec=1;stereo=1;sprop-stereo=1\r\n"));

    // Opus stereo formatting and the direction helper.
    let mut offer = parse(offer_text!("chrome-default-audio")).unwrap();
    assert!(offer.audio_send_enabled());
    ap.accept_audio = true;
    assert!(
        ap.answer(&offer)
            .contains("a=fmtp:111 minptime=10;useinbandfec=1;stereo=1;sprop-stereo=1\r\n")
    );
    // An explicit stereo=0 stays, sprop-stereo=0 does not.
    offer.audio.as_mut().unwrap().fmtp =
        " minptime=10 ; stereo=0 ; sprop-stereo=0 ; useinbandfec=1 ; ".to_owned();
    assert!(
        ap.answer(&offer)
            .contains("a=fmtp:111 minptime=10;stereo=0;sprop-stereo=1;useinbandfec=1\r\n")
    );

    let mut offer = parse(offer_text!("spaced-stereo")).unwrap();
    assert!(offer.audio.as_ref().unwrap().stereo);
    assert!(offer.audio_send_enabled());
    let section = offer.audio.as_ref().unwrap().section;
    for (direction, enabled) in [
        (Direction::Inactive, false),
        (Direction::SendOnly, false),
        (Direction::RecvOnly, true),
    ] {
        offer.sections[section].direction = direction;
        assert_eq!(offer.audio_send_enabled(), enabled);
    }

    // HEVC Main10 negotiation and SDR fallback.
    let dual = offer_text!("hevc-dual");
    let offer = Offer::parse(dual, CodecPreference::from_name("H265")).unwrap();
    assert_eq!(offer.video.codec, VideoCodec::H265);
    assert_eq!((offer.video.pt, offer.video.rtx_pt), (114, Some(115)));
    assert_eq!(offer.video.h265_profile_id, 1);

    let offer = Offer::parse(dual, CodecPreference::from_name("H265-MAIN10")).unwrap();
    assert_eq!(offer.video.codec, VideoCodec::H265);
    assert_eq!((offer.video.pt, offer.video.rtx_pt), (116, Some(117)));
    assert_eq!(offer.video.h265_profile_id, 2);
    ap.rtx_ssrc = 0x3333_4444;
    ap.accept_audio = false;
    ap.accept_data_channel = false;
    let answer = ap.answer(&offer);
    assert!(answer.contains("a=rtpmap:116 H265/90000\r\n"));
    assert!(answer.contains("a=fmtp:116 level-id=120;profile-id=2;tier-flag=0;tx-mode=SRST\r\n"));
    assert!(answer.contains("a=fmtp:117 apt=116\r\n"));

    let offer = Offer::parse(offer_text!("hevc-sdr-only"), CodecPreference::H265Main10).unwrap();
    assert_eq!(offer.video.codec, VideoCodec::H265);
    assert_eq!((offer.video.pt, offer.video.h265_profile_id), (114, 1));

    // Control characters and out-of-range numbers.
    for sdp in [offer_text!("bare-cr"), offer_text!("control-char")] {
        assert_eq!(parse(sdp), Err(SdpError::ControlCharacter));
    }
    assert!(parse(offer_text!("huge-mode")).is_err());
    let offer = Offer::parse(offer_text!("huge-profile-id"), CodecPreference::H265).unwrap();
    assert_eq!((offer.video.h265_profile_id, offer.video.rtx_pt), (0, None));
}
