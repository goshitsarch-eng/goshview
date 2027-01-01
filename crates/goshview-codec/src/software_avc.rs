//! Low-delay bundled software H.264 encoder, with a single temporal layer and
//! no lookahead, so every platform can encode H.264 even without a GPU or
//! external library.
use crate::{BackendEncoder, EncodeError, convert::I420, software};
use goshview_media::{Codec, EncoderConfig, Frame};
use nc_common::{PlaneView, RawFrame};
use nc_encoder::{Encoder, FrameRate, FrameType, RateControlConfig};
use nc_h264::H264Backend;

pub(crate) struct Avc {
    encoder: Encoder<H264Backend>,
    picture: I420,
    output: Vec<u8>,
    keyframe_wanted: bool,
}

impl Avc {
    pub(crate) fn new(config: &EncoderConfig) -> Result<Self, EncodeError> {
        if config.codec != Codec::H264 || config.hdr {
            return Err(EncodeError::Unsupported("software AVC requires H.264 SDR"));
        }
        let software::Settings {
            width,
            height,
            fps,
            bitrate_bps,
        } = software::sized(config)?;
        let params = nc_encoder::preset_params(nc_encoder::Codec::H264, 1, "faster")
            .or_else(|_| nc_encoder::preset_params(nc_encoder::Codec::H264, 1, "fast"))
            .or_else(|_| nc_encoder::preset_params(nc_encoder::Codec::H264, 1, "medium"))
            .map_err(|_| EncodeError::Start("H.264 low-delay preset unavailable"))?;
        let encoder = Encoder::new(nc_encoder::EncoderConfig {
            codec: nc_encoder::Codec::H264,
            width: width as usize,
            height: height as usize,
            frame_rate: FrameRate { num: fps, den: 1 },
            quantizer: 28,
            intra_period: fps * 5,
            block_log2: 4,
            key_qp_offset: None,
            temporal_layers: 1,
            signal: Default::default(),
            params,
        })
        .map_err(|_| EncodeError::Start("software H.264 refused the video settings"))?;
        let mut avc = Self {
            encoder,
            picture: I420::new(width, height),
            output: Vec::new(),
            keyframe_wanted: false,
        };
        avc.set_bitrate(bitrate_bps)?;
        Ok(avc)
    }
}

impl BackendEncoder for Avc {
    fn encode(&mut self, frame: &Frame<'_>, force: bool) -> Result<Option<bool>, EncodeError> {
        self.keyframe_wanted |= force;
        let p = &mut self.picture;
        p.load(frame).map_err(EncodeError::Frame)?;
        let (w, h) = (p.width() as usize, p.height() as usize);
        let raw = RawFrame::i420(
            PlaneView::new(p.y(), p.y_stride(), w, h).expect("allocated luma"),
            PlaneView::new(p.u(), p.uv_stride(), w / 2, h / 2).expect("allocated U"),
            PlaneView::new(p.v(), p.uv_stride(), w / 2, h / 2).expect("allocated V"),
        );
        if self.keyframe_wanted {
            self.encoder.request_keyframe();
        }
        let packet = self
            .encoder
            .encode_raw(&raw)
            .map_err(|_| EncodeError::Output("software H.264 rejected picture"))?;
        self.output = packet.data;
        let is_key = packet.metadata.frame_type == FrameType::Key;
        if !self.output.is_empty() && is_key {
            self.keyframe_wanted = false;
        }
        Ok((!self.output.is_empty()).then_some(is_key))
    }

    fn output(&self) -> &[u8] {
        &self.output
    }

    fn set_bitrate(&mut self, rate: u32) -> Result<(), EncodeError> {
        self.encoder
            .set_rate_control(RateControlConfig::new(software::clamp_bitrate(rate).into()))
            .map_err(|_| EncodeError::Unsupported("software H.264 refused the bitrate"))
    }
}
