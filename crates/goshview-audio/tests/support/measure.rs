/// The peak of the left channel of interleaved stereo, and its frequency, by
/// counting how often it rises through zero.
pub fn measure(samples: &[f32]) -> (f32, f32) {
    let (mut peak, mut rises, mut below) = (0.0f32, 0u32, false);
    for &[left, _] in samples.as_chunks::<2>().0 {
        peak = peak.max(left.abs());
        // A margin either side, so that noise about zero does not count.
        if left < -0.02 {
            below = true;
        } else if left > 0.02 && below {
            below = false;
            rises += 1;
        }
    }
    let seconds = (samples.len() / 2) as f32 / goshview_audio::SAMPLE_RATE as f32;
    (peak, rises as f32 / seconds.max(f32::EPSILON))
}
