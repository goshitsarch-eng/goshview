//! Low-delay HEVC Main, with a single temporal layer and no lookahead.
use crate::{BackendEncoder, EncodeError, convert::I420, software};
use goshview_media::{Codec, EncoderConfig, Frame};
use nc_common::{PlaneView, RawFrame};
use nc_encoder::{Encoder, FrameRate, FrameType, RateControlConfig};
use nc_hevc::HevcBackend;

pub(crate) struct Hevc {
    encoder: Encoder<HevcBackend>,
    picture: I420,
    output: Vec<u8>,
}

impl Hevc {
    pub(crate) fn new(config: &EncoderConfig) -> Result<Self, EncodeError> {
        if config.codec != Codec::H265 || config.hdr {
            return Err(EncodeError::Unsupported(
                "software HEVC requires HEVC Main SDR",
            ));
        }
        let software::Settings {
            width,
            height,
            fps,
            bitrate_bps,
        } = software::sized(config)?;
        let encoder = Encoder::new(nc_encoder::EncoderConfig {
            codec: nc_encoder::Codec::Hevc,
            width: width as usize,
            height: height as usize,
            frame_rate: FrameRate { num: fps, den: 1 },
            quantizer: 30,
            intra_period: fps * 5,
            block_log2: 6,
            key_qp_offset: None,
            temporal_layers: 1,
            signal: Default::default(),
            params: nc_encoder::preset_params(nc_encoder::Codec::Hevc, 1, "faster")
                .map_err(|_| EncodeError::Start("HEVC low-delay preset unavailable"))?,
        })
        .map_err(|_| EncodeError::Start("software HEVC refused the video settings"))?;
        let mut hevc = Self {
            encoder,
            picture: I420::new(width, height),
            output: Vec::new(),
        };
        hevc.set_bitrate(bitrate_bps)?;
        Ok(hevc)
    }
}

impl BackendEncoder for Hevc {
    fn encode(&mut self, frame: &Frame<'_>, force: bool) -> Result<Option<bool>, EncodeError> {
        let p = &mut self.picture;
        p.load(frame).map_err(EncodeError::Frame)?;
        let (w, h) = (p.width() as usize, p.height() as usize);
        let raw = RawFrame::i420(
            PlaneView::new(p.y(), p.y_stride(), w, h).expect("allocated luma"),
            PlaneView::new(p.u(), p.uv_stride(), w / 2, h / 2).expect("allocated U"),
            PlaneView::new(p.v(), p.uv_stride(), w / 2, h / 2).expect("allocated V"),
        );
        if force {
            self.encoder.request_keyframe();
        }
        let packet = self
            .encoder
            .encode_raw(&raw)
            .map_err(|_| EncodeError::Output("software HEVC rejected picture"))?;
        self.output = packet.data;
        Ok((!self.output.is_empty()).then_some(packet.metadata.frame_type == FrameType::Key))
    }
    fn output(&self) -> &[u8] {
        &self.output
    }
    fn set_bitrate(&mut self, rate: u32) -> Result<(), EncodeError> {
        self.encoder
            .set_rate_control(RateControlConfig::new(software::clamp_bitrate(rate).into()))
            .map_err(|_| EncodeError::Unsupported("software HEVC refused the bitrate"))
    }
}
