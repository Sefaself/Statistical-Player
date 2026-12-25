//! Audio sinks: CpalSink for real-time hardware output and NullSink for tests/CI.
//!
//! Enforces real-time audio safety:
//! - Zero heap allocations
//! - Zero locks
//! - Zero logging
//! - Zero panics

use anyhow::{Context, Result, anyhow};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, Stream, StreamConfig};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

/// Linear fade-out duration on flush (seek, track change, stop) or pause, in milliseconds.
pub const FADE_OUT_MS: f32 = 10.0;

/// Linear fade-in duration after a flush or on resume, in milliseconds.
pub const FADE_IN_MS: f32 = 10.0;

/// Real-time safe state shared between player core and audio callback.
#[derive(Debug)]
pub struct CallbackShared {
    /// Total sample frames consumed monotonically by the audio sink from the ring buffer.
    pub frames_consumed: AtomicU64,
    /// Silence frames rendered during hardware drain tail after `end_of_audio_frame`.
    pub drain_frames_consumed: AtomicU64,
    /// Discard target frame for lock-free flush on seek/track change.
    pub discard_target: AtomicU64,
    /// Audio end frame: frames consumed beyond this represent device drain silence.
    pub end_of_audio_frame: AtomicU64,
    /// Linear volume gain as f32 bits.
    pub volume_target_bits: AtomicU32,
    /// Counter of underrun occurrences.
    pub underruns: AtomicU64,
    /// Whether a dry callback frame counts as a real starvation episode.
    /// The audio thread sets this once audio has been refilled after the last
    /// flush/load/seek, and clears it on flush, pause and stop.
    pub underrun_armed: AtomicBool,
    /// Peak amplitude of Left channel in current block, before volume (f32 bits).
    pub peak_l_bits: AtomicU32,
    /// Peak amplitude of Right channel in current block, before volume (f32 bits).
    pub peak_r_bits: AtomicU32,
    /// Whether output is currently paused (fading to silence).
    pub paused: AtomicBool,
    /// Whether audible output is enabled. Set to `false` during pre-roll after
    /// load/seek so the callback outputs silence without consuming frames,
    /// advancing position, or counting underruns.
    pub output_enabled: AtomicBool,
}

impl Default for CallbackShared {
    fn default() -> Self {
        Self {
            frames_consumed: AtomicU64::new(0),
            drain_frames_consumed: AtomicU64::new(0),
            discard_target: AtomicU64::new(0),
            end_of_audio_frame: AtomicU64::new(u64::MAX),
            volume_target_bits: AtomicU32::new(1.0_f32.to_bits()),
            underruns: AtomicU64::new(0),
            underrun_armed: AtomicBool::new(false),
            peak_l_bits: AtomicU32::new(0.0_f32.to_bits()),
            peak_r_bits: AtomicU32::new(0.0_f32.to_bits()),
            paused: AtomicBool::new(false),
            output_enabled: AtomicBool::new(true),
        }
    }
}

impl CallbackShared {
    pub fn volume_gain(&self) -> f32 {
        f32::from_bits(self.volume_target_bits.load(Ordering::Relaxed))
    }

    pub fn set_volume_gain(&self, gain: f32) {
        self.volume_target_bits
            .store(gain.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    pub fn peak_left(&self) -> f32 {
        f32::from_bits(self.peak_l_bits.load(Ordering::Relaxed))
    }

    pub fn peak_right(&self) -> f32 {
        f32::from_bits(self.peak_r_bits.load(Ordering::Relaxed))
    }
}

/// Common trait for audio output sinks.
pub trait AudioSink: Send + 'static {
    fn sample_rate(&self) -> u32;
    fn channels(&self) -> u16;
    fn play(&self) -> Result<()>;
    fn pause(&self) -> Result<()>;
}

/// Real hardware audio sink using CPAL.
pub struct CpalSink {
    _stream: Stream,
    sample_rate: u32,
    channels: u16,
    shared: Arc<CallbackShared>,
}

impl CpalSink {
    /// Opens the system default output device, creates a 1.5s ring buffer for the device rate, and builds an output stream.
    pub fn new(shared: Arc<CallbackShared>) -> Result<(Self, rtrb::Producer<f32>)> {
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or_else(|| anyhow!("No audio output device found"))?;

        let default_config = device
            .default_output_config()
            .context("Failed to get default output audio config")?;

        let sample_rate = default_config.sample_rate();
        let channels = default_config.channels();
        let sample_format = default_config.sample_format();
        let stream_config: StreamConfig = default_config.into();

        // 1.5 s * device rate * 2 channels
        let ring_capacity = (1.5 * sample_rate as f64 * 2.0).ceil() as usize;
        let (producer, mut consumer) = rtrb::RingBuffer::new(ring_capacity);

        let shared_cb = Arc::clone(&shared);

        // Internal volume state inside callback to ramp smoothly over FADE_OUT_MS / FADE_IN_MS
        let mut current_gain = shared.volume_gain();
        // Whether the callback is currently starved (used to count one underrun per episode).
        let mut dry = false;
        let ramp_rate = 1.0 / (sample_rate as f32 * (FADE_OUT_MS / 1000.0));

        let err_fn = move |_err| {
            // Callback real-time rule: do not log or panic inside callback thread
        };

        let stream = match sample_format {
            SampleFormat::F32 => device.build_output_stream(
                stream_config,
                move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                    render_callback_f32(
                        data,
                        &mut consumer,
                        &shared_cb,
                        &mut current_gain,
                        &mut dry,
                        ramp_rate,
                    );
                },
                err_fn,
                None,
            )?,
            SampleFormat::I16 => device.build_output_stream(
                stream_config,
                move |data: &mut [i16], _: &cpal::OutputCallbackInfo| {
                    render_callback_i16(
                        data,
                        &mut consumer,
                        &shared_cb,
                        &mut current_gain,
                        &mut dry,
                        ramp_rate,
                    );
                },
                err_fn,
                None,
            )?,
            SampleFormat::I32 => device.build_output_stream(
                stream_config,
                move |data: &mut [i32], _: &cpal::OutputCallbackInfo| {
                    render_callback_i32(
                        data,
                        &mut consumer,
                        &shared_cb,
                        &mut current_gain,
                        &mut dry,
                        ramp_rate,
                    );
                },
                err_fn,
                None,
            )?,
            other => return Err(anyhow!("Unsupported sample format: {:?}", other)),
        };

        stream
            .play()
            .context("Failed to start audio output stream")?;

        Ok((
            Self {
                _stream: stream,
                sample_rate,
                channels,
                shared,
            },
            producer,
        ))
    }

    pub fn shared(&self) -> &Arc<CallbackShared> {
        &self.shared
    }
}

impl AudioSink for CpalSink {
    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn channels(&self) -> u16 {
        self.channels
    }

    fn play(&self) -> Result<()> {
        self.shared.paused.store(false, Ordering::Relaxed);
        Ok(())
    }

    fn pause(&self) -> Result<()> {
        self.shared.paused.store(true, Ordering::Relaxed);
        Ok(())
    }
}

#[inline(always)]
fn drain_discard(consumer: &mut rtrb::Consumer<f32>, shared: &CallbackShared) {
    let discard_target = shared.discard_target.load(Ordering::Relaxed);
    let mut current_consumed = shared.frames_consumed.load(Ordering::Relaxed);

    while current_consumed < discard_target {
        let l = consumer.pop();
        let r = consumer.pop();
        if l.is_ok() && r.is_ok() {
            current_consumed += 1;
        } else {
            current_consumed = discard_target;
            break;
        }
    }
    shared
        .frames_consumed
        .store(current_consumed, Ordering::Relaxed);
}

#[inline(always)]
fn drain_to_target(
    consumer: &mut rtrb::Consumer<f32>,
    discard_target: u64,
    current_consumed: &mut u64,
) {
    while *current_consumed < discard_target {
        if consumer.pop().is_ok() && consumer.pop().is_ok() {
            *current_consumed += 1;
        } else {
            *current_consumed = discard_target;
            break;
        }
    }
}

/// Returns `(out_l, out_r, meter_l, meter_r)`.
///
/// `out_*` has the current gain applied (this is what reaches the device).
/// `meter_*` is the sample before volume, or zero for silence/flush so the VU
/// does not show discarded old audio.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn next_output_frame(
    consumer: &mut rtrb::Consumer<f32>,
    shared: &CallbackShared,
    current_gain: &mut f32,
    ramp_rate: f32,
    target_gain: f32,
    paused: bool,
    discard_target: u64,
    current_consumed: &mut u64,
    drain_frames_rendered: &mut u64,
    end_of_audio: u64,
    initial_drain: u64,
    dry: &mut bool,
) -> (f32, f32, f32, f32) {
    // 1. If a flush is pending, fade out old audio before discarding the remainder
    if *current_consumed < discard_target {
        if *current_gain > 0.0 {
            if let (Ok(l), Ok(r)) = (consumer.pop(), consumer.pop()) {
                *current_consumed += 1;
                *dry = false;
                *current_gain = (*current_gain - ramp_rate).max(0.0);
                let out_l = l * *current_gain;
                let out_r = r * *current_gain;
                if *current_gain <= 0.0 {
                    drain_to_target(consumer, discard_target, current_consumed);
                }
                return (out_l, out_r, 0.0, 0.0);
            } else {
                *current_consumed = discard_target;
                *current_gain = 0.0;
                return (0.0, 0.0, 0.0, 0.0);
            }
        } else {
            drain_to_target(consumer, discard_target, current_consumed);
            *current_gain = 0.0;
        }
    }

    // 1b. Pre-roll gate: after any pending flush discard completes, output silence
    // without popping samples, advancing position, or counting underruns until the
    // engine enables output. Keep current_gain at 0.0 so release fades in over 10 ms.
    if !shared.output_enabled.load(Ordering::Relaxed) {
        *current_gain = 0.0;
        *dry = false;
        return (0.0, 0.0, 0.0, 0.0);
    }

    // 1c. Pause gate: once the fade-out has reached silence, stop consuming
    // buffered audio so resuming continues at the paused position instead of
    // skipping ahead by whatever was silently drained while paused.
    if paused && *current_gain <= 0.0 {
        *dry = false;
        return (0.0, 0.0, 0.0, 0.0);
    }

    // 2. Normal playback (including fade-in from 0.0 after flush or resume, and fade-out on pause)
    if let (Ok(l), Ok(r)) = (consumer.pop(), consumer.pop()) {
        *current_consumed += 1;
        *dry = false;
        // Ramp only while real audio is playing. After a seek the ring buffer can be
        // empty for a few milliseconds while the decoder refills; ramping during that
        // silence would reach full gain before the first new sample and click.
        if *current_gain < target_gain {
            *current_gain = (*current_gain + ramp_rate).min(target_gain);
        } else if *current_gain > target_gain {
            *current_gain = (*current_gain - ramp_rate).max(target_gain);
        }
        (l * *current_gain, r * *current_gain, l, r)
    } else {
        let current_frame = *current_consumed + initial_drain + *drain_frames_rendered;
        if current_frame < end_of_audio {
            // One underrun per starvation episode: only the first dry frame of an
            // episode counts. Paused/stopped/refilling states are not episodes.
            if shared.underrun_armed.load(Ordering::Relaxed)
                && !shared.paused.load(Ordering::Relaxed)
            {
                if !*dry {
                    shared.underruns.fetch_add(1, Ordering::Relaxed);
                }
                *dry = true;
            } else {
                *dry = false;
            }
        } else {
            *drain_frames_rendered += 1;
        }
        (0.0, 0.0, 0.0, 0.0)
    }
}

#[inline(always)]
fn render_callback_impl<T, F>(
    data: &mut [T],
    consumer: &mut rtrb::Consumer<f32>,
    shared: &CallbackShared,
    current_gain: &mut f32,
    dry: &mut bool,
    ramp_rate: f32,
    convert: F,
) where
    F: Fn(f32) -> T,
{
    let paused = shared.paused.load(Ordering::Relaxed);
    let target_gain = if paused {
        0.0
    } else {
        f32::from_bits(shared.volume_target_bits.load(Ordering::Relaxed))
    };

    let frames = data.len() / 2;
    let mut block_peak_l = 0.0_f32;
    let mut block_peak_r = 0.0_f32;
    let mut current_consumed = shared.frames_consumed.load(Ordering::Relaxed);
    let discard_target = shared.discard_target.load(Ordering::Relaxed);
    let initial_drain = shared.drain_frames_consumed.load(Ordering::Relaxed);
    let end_of_audio = shared.end_of_audio_frame.load(Ordering::Relaxed);
    let mut drain_frames_rendered = 0_u64;

    for i in 0..frames {
        let (out_l, out_r, meter_l, meter_r) = next_output_frame(
            consumer,
            shared,
            current_gain,
            ramp_rate,
            target_gain,
            paused,
            discard_target,
            &mut current_consumed,
            &mut drain_frames_rendered,
            end_of_audio,
            initial_drain,
            dry,
        );

        let abs_l = meter_l.abs();
        let abs_r = meter_r.abs();
        if abs_l > block_peak_l {
            block_peak_l = abs_l;
        }
        if abs_r > block_peak_r {
            block_peak_r = abs_r;
        }

        data[i * 2] = convert(out_l);
        data[i * 2 + 1] = convert(out_r);
    }

    // Plain store of this block's peak: the UI reads the latest block once per
    // frame, so there is no need to accumulate across blocks with fetch_max.
    shared
        .peak_l_bits
        .store(block_peak_l.to_bits(), Ordering::Relaxed);
    shared
        .peak_r_bits
        .store(block_peak_r.to_bits(), Ordering::Relaxed);
    shared
        .frames_consumed
        .store(current_consumed, Ordering::Relaxed);
    if drain_frames_rendered > 0 {
        shared
            .drain_frames_consumed
            .fetch_add(drain_frames_rendered, Ordering::Relaxed);
    }
}

/// Real-time audio render callback for `f32` buffers.
#[inline(always)]
pub fn render_callback_f32(
    data: &mut [f32],
    consumer: &mut rtrb::Consumer<f32>,
    shared: &CallbackShared,
    current_gain: &mut f32,
    dry: &mut bool,
    ramp_rate: f32,
) {
    render_callback_impl(data, consumer, shared, current_gain, dry, ramp_rate, |s| s);
}

/// Real-time audio render callback for `i16` buffers.
#[inline(always)]
pub fn render_callback_i16(
    data: &mut [i16],
    consumer: &mut rtrb::Consumer<f32>,
    shared: &CallbackShared,
    current_gain: &mut f32,
    dry: &mut bool,
    ramp_rate: f32,
) {
    render_callback_impl(data, consumer, shared, current_gain, dry, ramp_rate, |s| {
        (s * 32767.0).clamp(-32768.0, 32767.0) as i16
    });
}

/// Real-time audio render callback for `i32` buffers.
#[inline(always)]
pub fn render_callback_i32(
    data: &mut [i32],
    consumer: &mut rtrb::Consumer<f32>,
    shared: &CallbackShared,
    current_gain: &mut f32,
    dry: &mut bool,
    ramp_rate: f32,
) {
    render_callback_impl(data, consumer, shared, current_gain, dry, ramp_rate, |s| {
        (s * 2147483647.0).clamp(-2147483648.0, 2147483647.0) as i32
    });
}

/// Null audio sink for tests and headless CI environments.
pub struct NullSink {
    sample_rate: u32,
    channels: u16,
    consumer: std::sync::Mutex<Option<rtrb::Consumer<f32>>>,
    shared: Arc<CallbackShared>,
    current_gain: std::sync::Mutex<f32>,
    /// Whether the last rendered frame was dry (one underrun per episode).
    dry: std::sync::Mutex<bool>,
}

impl NullSink {
    pub fn new(
        consumer: rtrb::Consumer<f32>,
        shared: Arc<CallbackShared>,
        sample_rate: u32,
    ) -> Self {
        let initial_gain = shared.volume_gain();
        Self {
            sample_rate,
            channels: 2,
            consumer: std::sync::Mutex::new(Some(consumer)),
            shared,
            current_gain: std::sync::Mutex::new(initial_gain),
            dry: std::sync::Mutex::new(false),
        }
    }

    /// Renders stereo f32 samples into `data` using the real `render_callback_f32`
    /// (including fade-out on flush, fade-in, and pause/resume ramps).
    pub fn step_into(&self, data: &mut [f32]) -> usize {
        let mut guard = self.consumer.lock().unwrap();
        let Some(ref mut consumer) = *guard else {
            return 0;
        };
        let mut gain = self.current_gain.lock().unwrap();
        let mut dry = self.dry.lock().unwrap();
        let ramp_rate = 1.0 / (self.sample_rate as f32 * (FADE_OUT_MS / 1000.0));
        render_callback_f32(data, consumer, &self.shared, &mut gain, &mut dry, ramp_rate);
        data.len() / 2
    }

    /// Manually consume `frames` from the ring buffer in tests.
    pub fn step(&self, frames: usize) -> usize {
        let mut guard = self.consumer.lock().unwrap();
        let Some(ref mut consumer) = *guard else {
            return 0;
        };

        drain_discard(consumer, &self.shared);
        let mut dry = self.dry.lock().unwrap();
        if !self.shared.output_enabled.load(Ordering::Relaxed) {
            *dry = false;
            return 0;
        }

        let mut consumed = 0;
        let mut drained = 0;
        let mut block_peak_l = 0.0_f32;
        let mut block_peak_r = 0.0_f32;
        let initial_consumed = self.shared.frames_consumed.load(Ordering::Relaxed);
        let initial_drain = self.shared.drain_frames_consumed.load(Ordering::Relaxed);
        let end_of_audio = self.shared.end_of_audio_frame.load(Ordering::Relaxed);

        for _ in 0..frames {
            let l = consumer.pop();
            let r = consumer.pop();
            if let (Ok(l), Ok(r)) = (l, r) {
                block_peak_l = block_peak_l.max(l.abs());
                block_peak_r = block_peak_r.max(r.abs());
                *dry = false;
                consumed += 1;
            } else {
                let current_frame = initial_consumed + initial_drain + (consumed + drained) as u64;
                if current_frame < end_of_audio {
                    if self.shared.underrun_armed.load(Ordering::Relaxed)
                        && !self.shared.paused.load(Ordering::Relaxed)
                    {
                        if !*dry {
                            self.shared.underruns.fetch_add(1, Ordering::Relaxed);
                        }
                        *dry = true;
                    } else {
                        *dry = false;
                    }
                    break;
                } else {
                    drained += 1;
                }
            }
        }

        self.shared
            .peak_l_bits
            .store(block_peak_l.to_bits(), Ordering::Relaxed);
        self.shared
            .peak_r_bits
            .store(block_peak_r.to_bits(), Ordering::Relaxed);
        self.shared
            .frames_consumed
            .fetch_add(consumed as u64, Ordering::Relaxed);
        if drained > 0 {
            self.shared
                .drain_frames_consumed
                .fetch_add(drained as u64, Ordering::Relaxed);
        }
        consumed
    }

    pub fn shared(&self) -> &Arc<CallbackShared> {
        &self.shared
    }
}

impl AudioSink for NullSink {
    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn channels(&self) -> u16 {
        self.channels
    }

    fn play(&self) -> Result<()> {
        self.shared.paused.store(false, Ordering::Relaxed);
        Ok(())
    }

    fn pause(&self) -> Result<()> {
        self.shared.paused.store(true, Ordering::Relaxed);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(
        samples: &[f32],
        volume: f32,
        ramp_rate: f32,
        discard_frames: u64,
        out: &mut [f32],
    ) -> [f32; 2] {
        let (mut producer, mut consumer) = rtrb::RingBuffer::new(64);
        for &sample in samples {
            producer.push(sample).unwrap();
        }
        let shared = CallbackShared::default();
        shared
            .volume_target_bits
            .store(volume.to_bits(), Ordering::Relaxed);
        shared
            .discard_target
            .store(discard_frames, Ordering::Relaxed);
        let mut gain = 1.0_f32;
        let mut dry = false;
        render_callback_f32(out, &mut consumer, &shared, &mut gain, &mut dry, ramp_rate);
        [shared.peak_left(), shared.peak_right()]
    }

    #[test]
    fn callback_peak_is_before_volume_and_handles_mono() {
        let mut out = [0.0_f32; 4];
        let peaks = render(&[0.8, -0.4, -0.2, 0.6], 0.25, 10.0, 0, &mut out);
        assert!((peaks[0] - 0.8).abs() < 1e-6, "left peak {}", peaks[0]);
        assert!((peaks[1] - 0.6).abs() < 1e-6, "right peak {}", peaks[1]);
        assert!((out[0] - 0.2).abs() < 1e-6, "output should be attenuated");
        assert!((out[1] + 0.1).abs() < 1e-6, "output should be attenuated");

        // Mono content arrives as identical L/R samples; both peaks match.
        let mut out = [0.0_f32; 4];
        let peaks = render(&[0.5, 0.5, -0.25, -0.25], 1.0, 1.0, 0, &mut out);
        assert!((peaks[0] - 0.5).abs() < 1e-6);
        assert!((peaks[1] - 0.5).abs() < 1e-6);
    }

    #[test]
    fn callback_peak_is_zero_on_silence_and_flush() {
        let mut out = [0.0_f32; 4];
        let peaks = render(&[], 1.0, 1.0, 0, &mut out);
        assert_eq!(peaks, [0.0, 0.0]);
        assert_eq!(out, [0.0; 4]);

        // Flush fades the old block out but publishes zero meter peaks.
        let mut out = [0.0_f32; 4];
        let peaks = render(&[0.9, -0.9, 0.8, -0.8], 1.0, 0.1, 2, &mut out);
        assert_eq!(peaks, [0.0, 0.0]);
        assert!(out[0] > 0.0, "flush still fades old audio");
    }
}
