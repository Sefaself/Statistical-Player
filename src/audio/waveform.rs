//! Waveform bucket logic for the seekbar.
//!
//! Input is interleaved stereo `f32` samples. Left and right are averaged into
//! a mono mix, then each bucket stores the minimum and maximum sample.
//!
//! Quantization is symmetric: the mono sample is clamped to `[-1.0, 1.0]`,
//! multiplied by `127.0` and rounded to the nearest integer. Silence is `0`,
//! positive full scale is `+127`, and negative full scale is `-127` (`-128`
//! is never produced).

/// Fixed number of waveform buckets per track.
pub const BUCKETS: usize = 4096;

/// Converts one mono sample to the signed-byte waveform scale.
pub fn quantize_sample(sample: f32) -> i8 {
    let clamped = if sample.is_finite() {
        sample.clamp(-1.0, 1.0)
    } else {
        0.0
    };
    (clamped * 127.0).round() as i8
}

/// Streaming builder that fills `BUCKETS` min/max buckets from stereo chunks.
///
/// All storage is allocated in `new`; `feed` does not allocate.
pub struct WaveformBuilder {
    total_frames: u64,
    peaks: Vec<(i8, i8)>,
    frame_index: u64,
    current_bucket: usize,
    current_min: f32,
    current_max: f32,
    current_has_sample: bool,
    pending_left: Option<f32>,
}

impl WaveformBuilder {
    /// Creates a builder for a track whose expected length is `total_frames`.
    pub fn new(total_frames: u64) -> Self {
        Self {
            total_frames,
            peaks: vec![(0, 0); BUCKETS],
            frame_index: 0,
            current_bucket: 0,
            current_min: 0.0,
            current_max: 0.0,
            current_has_sample: false,
            pending_left: None,
        }
    }

    /// Feeds interleaved stereo samples (L, R, L, R, ...).
    ///
    /// A chunk may end in the middle of a stereo frame; the left sample is
    /// held until the next chunk starts.
    pub fn feed(&mut self, interleaved_stereo: &[f32]) {
        for &sample in interleaved_stereo {
            if let Some(left) = self.pending_left.take() {
                self.feed_mono(mono_mix(left, sample));
            } else {
                self.pending_left = Some(sample);
            }
        }
    }

    /// Finishes and returns the buckets. Missing frames (decoder shorter than
    /// expected) leave the remaining buckets at `(0, 0)`.
    pub fn finish(mut self) -> Vec<(i8, i8)> {
        self.finish_current_bucket();
        self.peaks
    }

    fn feed_mono(&mut self, mono: f32) {
        if self.total_frames == 0 || self.frame_index >= self.total_frames {
            return;
        }

        while self.current_bucket < BUCKETS
            && self.frame_index >= bucket_end_frame(self.current_bucket, self.total_frames)
        {
            self.finish_current_bucket();
            self.current_bucket += 1;
        }

        if self.current_bucket < BUCKETS {
            if self.current_has_sample {
                if mono < self.current_min {
                    self.current_min = mono;
                }
                if mono > self.current_max {
                    self.current_max = mono;
                }
            } else {
                self.current_min = mono;
                self.current_max = mono;
                self.current_has_sample = true;
            }
        }
        self.frame_index += 1;
    }

    fn finish_current_bucket(&mut self) {
        if self.current_bucket < BUCKETS && self.current_has_sample {
            let a = quantize_sample(self.current_min);
            let b = quantize_sample(self.current_max);
            self.peaks[self.current_bucket] = (a.min(b), a.max(b));
        }
        self.current_has_sample = false;
    }
}

fn mono_mix(left: f32, right: f32) -> f32 {
    let mono = (left + right) * 0.5;
    if mono.is_finite() { mono } else { 0.0 }
}

/// First frame index that belongs to the next bucket.
fn bucket_end_frame(bucket: usize, total_frames: u64) -> u64 {
    let next_bucket = bucket as u128 + 1;
    let frames = total_frames as u128;
    let buckets = BUCKETS as u128;
    (next_bucket * frames).div_ceil(buckets) as u64
}

/// Re-buckets `peaks` for a horizontal width in pixels.
///
/// When there are more buckets than pixels, neighbors are combined with
/// min/max. When there are fewer, buckets are repeated (nearest-neighbor
/// stretch). A zero width returns an empty vector.
pub fn rebucket(peaks: &[(i8, i8)], width: usize) -> Vec<(i8, i8)> {
    if width == 0 {
        return Vec::new();
    }
    if peaks.is_empty() {
        return vec![(0, 0); width];
    }
    if width == peaks.len() {
        return peaks.to_vec();
    }

    let mut out = Vec::with_capacity(width);
    if width < peaks.len() {
        for x in 0..width {
            let start = x * peaks.len() / width;
            let end = (((x + 1) * peaks.len() / width).max(start + 1)).min(peaks.len());
            let mut lo = peaks[start].0.min(peaks[start].1);
            let mut hi = peaks[start].0.max(peaks[start].1);
            for &(a, b) in &peaks[start + 1..end] {
                lo = lo.min(a.min(b));
                hi = hi.max(a.max(b));
            }
            out.push((lo, hi));
        }
    } else {
        for x in 0..width {
            let index = x * peaks.len() / width;
            out.push(peaks[index]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::TAU;

    fn stereo_sine(frames: u64, sample_rate: f32, freq: f32, amplitude: f32) -> Vec<f32> {
        let mut samples = Vec::with_capacity(frames as usize * 2);
        for i in 0..frames {
            let t = i as f32 / sample_rate;
            let value = (TAU * freq * t).sin() * amplitude;
            samples.push(value);
            samples.push(value);
        }
        samples
    }

    #[test]
    fn quantization_scaling_is_symmetric() {
        assert_eq!(quantize_sample(0.0), 0);
        assert_eq!(quantize_sample(1.0), 127);
        assert_eq!(quantize_sample(-1.0), -127);
        assert_eq!(quantize_sample(2.0), 127);
        assert_eq!(quantize_sample(-2.0), -127);
        assert_eq!(quantize_sample(0.5), 64);
        assert_eq!(quantize_sample(f32::NAN), 0);
    }

    #[test]
    fn sine_of_known_amplitude_hits_expected_peaks() {
        let frames = 44_100;
        let samples = stereo_sine(frames, 44_100.0, 440.0, 0.5);
        let mut builder = WaveformBuilder::new(frames);
        // Feed in uneven chunks, including an odd-sized chunk split mid-frame.
        for chunk in samples.chunks(1023) {
            builder.feed(chunk);
        }
        let peaks = builder.finish();
        assert_eq!(peaks.len(), BUCKETS);

        let mut overall_min = i8::MAX;
        let mut overall_max = i8::MIN;
        for &(lo, hi) in &peaks {
            assert!(lo <= hi);
            overall_min = overall_min.min(lo);
            overall_max = overall_max.max(hi);
        }
        assert!((62..=64).contains(&overall_max), "max was {overall_max}");
        assert!((-64..=-62).contains(&overall_min), "min was {overall_min}");
    }

    #[test]
    fn silence_stays_zero() {
        let frames = 10_000;
        let mut builder = WaveformBuilder::new(frames);
        builder.feed(&vec![0.0; frames as usize * 2]);
        let peaks = builder.finish();
        assert_eq!(peaks.len(), BUCKETS);
        assert!(peaks.iter().all(|&p| p == (0, 0)));
    }

    #[test]
    fn very_short_track_uses_sparse_buckets() {
        let frames = 10;
        let mut samples = Vec::new();
        for _ in 0..frames {
            samples.push(0.5);
            samples.push(0.5);
        }
        let mut builder = WaveformBuilder::new(frames);
        builder.feed(&samples);
        let peaks = builder.finish();
        assert_eq!(peaks.len(), BUCKETS);
        let non_zero: Vec<_> = peaks.iter().filter(|&&p| p != (0, 0)).collect();
        assert_eq!(non_zero.len(), frames as usize);
        assert!(non_zero.iter().all(|&&p| p == (64, 64)));
    }

    #[test]
    fn shorter_decoder_output_leaves_tail_empty() {
        let expected_frames = 1000;
        let decoded_frames = 400;
        let mut samples = Vec::new();
        for _ in 0..decoded_frames {
            samples.push(0.25);
            samples.push(0.25);
        }
        let mut builder = WaveformBuilder::new(expected_frames);
        builder.feed(&samples);
        let peaks = builder.finish();
        assert_eq!(peaks.len(), BUCKETS);

        let non_zero: Vec<_> = peaks.iter().filter(|&&p| p != (0, 0)).collect();
        assert_eq!(non_zero.len(), decoded_frames as usize);
        assert!(non_zero.iter().all(|&&p| p == (32, 32)));
        assert!(peaks[1640..].iter().all(|&p| p == (0, 0)));
        assert_eq!(peaks[0], (32, 32));
    }

    #[test]
    fn rebucket_combines_neighbors_when_narrower() {
        let peaks = [
            (-10, 10),
            (5, 20),
            (-30, -5),
            (0, 1),
            (-1, 2),
            (3, 4),
            (-5, 5),
            (7, 8),
        ];
        assert_eq!(
            rebucket(&peaks, 4),
            vec![(-10, 20), (-30, 1), (-1, 4), (-5, 8)]
        );
        assert_eq!(rebucket(&peaks, 3), vec![(-10, 20), (-30, 2), (-5, 8)]);
        assert_eq!(rebucket(&peaks, 8), peaks.to_vec());
    }

    #[test]
    fn rebucket_stretches_when_wider() {
        let peaks = [(-7, 3), (2, 9)];
        assert_eq!(
            rebucket(&peaks, 5),
            vec![(-7, 3), (-7, 3), (-7, 3), (2, 9), (2, 9)]
        );
        assert_eq!(rebucket(&peaks, 0), Vec::new());
        assert_eq!(rebucket(&[], 3), vec![(0, 0); 3]);
    }
}
