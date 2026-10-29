use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use tracing::debug;
use xingyi_core::ModelType;

use crate::{AudioError, Pcm16ChunkAssembler, StreamingPcmResampler};

const OUTPUT_BUFFER_SECONDS: usize = 5;
const OUTPUT_PRIME: Duration = Duration::from_millis(120);
const OUTPUT_TAIL_FLUSH: Duration = Duration::from_millis(240);
const OUTPUT_EDGE_FADE: Duration = Duration::from_millis(5);
const QWEN_OUTPUT_PRIME: Duration = Duration::from_millis(180);
const QWEN_OUTPUT_MAX_PRIME: Duration = Duration::from_millis(480);
const QWEN_OUTPUT_PRIME_STEP: Duration = Duration::from_millis(80);
const QWEN_OUTPUT_STABLE_DECAY: Duration = Duration::from_secs(3);
const QWEN_OUTPUT_START_FADE: Duration = Duration::from_millis(8);
const QWEN_OUTPUT_UNDERRUN_FADE: Duration = Duration::from_millis(25);

#[derive(Debug)]
struct AdaptiveBufferConfig {
    max_prime_frames: usize,
    prime_step_frames: usize,
    stable_decay_frames: usize,
}

/// Time-aware PCM playback buffer with startup/underrun edge fades.
#[derive(Debug)]
pub struct TimedPcmBuffer {
    pending: VecDeque<i16>,
    capacity: usize,
    prime_frames: usize,
    base_prime_frames: usize,
    tail_flush: Duration,
    fade_in_frames: usize,
    fade_out_frames: usize,
    adaptive: Option<AdaptiveBufferConfig>,
    stable_output_frames: usize,
    underrun_count: u64,
    primed: bool,
    last_push_at: Option<Instant>,
    last_output_sample: i16,
    recent_output_tail: VecDeque<i16>,
    output_tail_capacity: usize,
    output_is_silent: bool,
}

impl TimedPcmBuffer {
    /// 用户停止时丢弃队列和淡出尾音，后续回调直接输出静音。
    pub fn clear(&mut self) {
        self.pending.clear();
        self.primed = false;
        self.last_push_at = None;
        self.last_output_sample = 0;
        self.recent_output_tail.clear();
        self.output_is_silent = true;
        self.stable_output_frames = 0;
    }

    /// 正常结束时等待已接收的译音播放完成，不改变平时的启动缓冲。
    pub fn pending_frames(&self) -> usize {
        self.pending.len()
    }

    /// 会话输出满载时仅写入空闲部分，由调用方等待消费后继续，不覆盖未播放的译音。
    pub fn push_available(&mut self, samples: &[i16], now: Instant) -> usize {
        let count = samples.len().min(self.capacity.saturating_sub(self.pending.len()));
        if count > 0 {
            self.last_push_at = Some(now);
            self.pending.extend(samples[..count].iter().copied());
        }
        count
    }

    #[cfg(test)]
    fn new(capacity: usize, prime_frames: usize, tail_flush: Duration) -> Self {
        Self::with_fade(capacity, prime_frames, tail_flush, 0)
    }

    /// Construct the temporary silent buffer used before the output device
    /// reports its real sample rate and model-specific buffer settings.
    pub fn startup_silence() -> Self {
        Self::with_fade(1, 1, OUTPUT_TAIL_FLUSH, 0)
    }

    pub fn with_fade(
        capacity: usize,
        prime_frames: usize,
        tail_flush: Duration,
        fade_frames: usize,
    ) -> Self {
        Self::with_edge_fades(
            capacity,
            prime_frames,
            tail_flush,
            fade_frames,
            fade_frames,
            None,
        )
    }

    fn with_edge_fades(
        capacity: usize,
        prime_frames: usize,
        tail_flush: Duration,
        fade_in_frames: usize,
        fade_out_frames: usize,
        adaptive: Option<AdaptiveBufferConfig>,
    ) -> Self {
        let prime_frames = prime_frames.max(1);
        Self {
            pending: VecDeque::with_capacity(capacity.min(usize::from(u16::MAX))),
            capacity,
            prime_frames,
            base_prime_frames: prime_frames,
            tail_flush,
            fade_in_frames,
            fade_out_frames,
            adaptive,
            stable_output_frames: 0,
            underrun_count: 0,
            primed: false,
            last_push_at: None,
            last_output_sample: 0,
            recent_output_tail: VecDeque::with_capacity(fade_out_frames.max(1)),
            output_tail_capacity: fade_out_frames.max(1),
            output_is_silent: true,
        }
    }

    pub fn push(&mut self, samples: &[i16], now: Instant) {
        if self.capacity == 0 || samples.is_empty() {
            return;
        }
        self.last_push_at = Some(now);
        for sample in samples {
            if self.pending.len() == self.capacity {
                self.pending.pop_front();
            }
            self.pending.push_back(*sample);
        }
    }

    pub fn pop_for_playback(&mut self, out: &mut [i16], now: Instant) -> usize {
        if out.is_empty() || !self.ensure_primed(now) {
            self.note_underrun_if_active();
            self.fill_silence(out);
            return 0;
        }
        let n = out.len().min(self.pending.len());
        for slot in out.iter_mut().take(n) {
            if let Some(sample) = self.pending.pop_front() {
                *slot = sample;
            }
        }
        self.smooth_audio_start(&mut out[..n]);
        if n > 0 {
            self.record_output_samples(&out[..n]);
            self.note_audio_output(n);
        }
        if n < out.len() {
            self.note_underrun_if_active();
            self.fill_trailing_silence(&mut out[n..]);
        }
        self.mark_empty_if_drained();
        n
    }

    fn ensure_primed(&mut self, now: Instant) -> bool {
        if self.pending.is_empty() {
            self.primed = false;
            self.last_push_at = None;
            return false;
        }
        if self.primed {
            return true;
        }
        if self.pending.len() >= self.prime_frames || self.tail_ready(now) {
            self.primed = true;
        }
        self.primed
    }

    fn note_audio_output(&mut self, frames: usize) {
        let Some(adaptive) = &self.adaptive else {
            return;
        };
        self.stable_output_frames = self.stable_output_frames.saturating_add(frames);
        if self.prime_frames > self.base_prime_frames
            && self.stable_output_frames >= adaptive.stable_decay_frames
        {
            let previous_prime_frames = self.prime_frames;
            self.prime_frames = self
                .prime_frames
                .saturating_sub(adaptive.prime_step_frames)
                .max(self.base_prime_frames);
            self.stable_output_frames = 0;
            debug!(
                previous_prime_frames,
                prime_frames = self.prime_frames,
                "adaptive output buffer reduced prime after stable playback"
            );
        }
    }

    fn note_underrun_if_active(&mut self) {
        if !self.output_is_silent {
            self.note_underrun();
        }
    }

    fn note_underrun(&mut self) {
        self.underrun_count = self.underrun_count.saturating_add(1);
        self.stable_output_frames = 0;
        self.primed = false;
        if let Some(adaptive) = &self.adaptive {
            let previous_prime_frames = self.prime_frames;
            self.prime_frames = self
                .prime_frames
                .saturating_add(adaptive.prime_step_frames)
                .min(adaptive.max_prime_frames);
            debug!(
                underrun_count = self.underrun_count,
                previous_prime_frames,
                prime_frames = self.prime_frames,
                "adaptive output buffer increased prime after underrun"
            );
        }
    }

    fn tail_ready(&self, now: Instant) -> bool {
        self.last_push_at
            .is_some_and(|last| now.duration_since(last) >= self.tail_flush)
    }

    fn mark_empty_if_drained(&mut self) {
        if self.pending.is_empty() {
            self.primed = false;
            self.last_push_at = None;
        }
    }

    fn smooth_audio_start(&mut self, samples: &mut [i16]) {
        if samples.is_empty() {
            return;
        }
        if self.output_is_silent {
            fade_in(samples, self.fade_in_frames);
        }
        self.output_is_silent = false;
    }

    fn record_output_samples(&mut self, samples: &[i16]) {
        let Some(sample) = samples.last() else {
            return;
        };
        self.last_output_sample = *sample;
        self.output_is_silent = false;
        for sample in samples {
            if self.recent_output_tail.len() == self.output_tail_capacity {
                self.recent_output_tail.pop_front();
            }
            self.recent_output_tail.push_back(*sample);
        }
    }

    fn fill_silence(&mut self, out: &mut [i16]) {
        if out.is_empty() {
            return;
        }
        if self.output_is_silent || self.last_output_sample == 0 || self.fade_out_frames == 0 {
            out.fill(0);
        } else {
            fade_recent_tail_to_zero(
                out,
                &self.recent_output_tail,
                self.last_output_sample,
                self.fade_out_frames,
            );
        }
        self.last_output_sample = 0;
        self.recent_output_tail.clear();
        self.output_is_silent = true;
    }

    fn fill_trailing_silence(&mut self, out: &mut [i16]) {
        if out.is_empty() {
            return;
        }
        let from = self.last_output_sample;
        if self.fade_out_frames == 0 || from == 0 {
            out.fill(0);
        } else {
            fade_recent_tail_to_zero(out, &self.recent_output_tail, from, self.fade_out_frames);
        }
        self.last_output_sample = 0;
        self.recent_output_tail.clear();
        self.output_is_silent = true;
    }
}

fn fade_in(samples: &mut [i16], fade_frames: usize) {
    if fade_frames == 0 || samples.is_empty() {
        return;
    }
    let n = fade_frames.min(samples.len());
    for (index, sample) in samples.iter_mut().take(n).enumerate() {
        let gain = (index + 1) as f64 / n as f64;
        *sample = scale_sample(*sample, gain);
    }
}

fn fade_recent_tail_to_zero(
    out: &mut [i16],
    recent_tail: &VecDeque<i16>,
    fallback_sample: i16,
    fade_frames: usize,
) {
    out.fill(0);
    if fade_frames == 0 || out.is_empty() {
        return;
    }
    let n = if recent_tail.is_empty() {
        fade_frames.min(out.len())
    } else {
        fade_frames.min(out.len()).min(recent_tail.len())
    };
    for (index, sample) in out.iter_mut().take(n).enumerate() {
        let gain = (n - index) as f64 / (n + 1) as f64;
        let source = recent_tail
            .iter()
            .rev()
            .nth(index)
            .copied()
            .unwrap_or(fallback_sample);
        *sample = scale_sample(source, gain);
    }
}

fn scale_sample(sample: i16, gain: f64) -> i16 {
    (sample as f64 * gain)
        .round()
        .clamp(i16::MIN as f64, i16::MAX as f64) as i16
}

/// Converts translated PCM chunks to the output device/ring sample rate.
#[derive(Debug)]
pub struct OutputAudioProcessor {
    input_rate: u32,
    output_rate: u32,
    assembler: Pcm16ChunkAssembler,
    resampler: StreamingPcmResampler,
}

impl OutputAudioProcessor {
    /// 整个播放会话结束后重置；运行中的接收方切换应使用 discard_playback。
    pub fn reset(&mut self) {
        self.assembler.reset();
        self.resampler.reset();
    }

    /// 清理旧播放内容，同时保留跨包样本边界，恢复后跳过残缺的半个样本。
    pub fn discard_playback(&mut self) {
        self.assembler.discard_bytes(0);
        self.resampler.reset();
    }

    /// 无人接收的包仍推进字节相位，不创建 PCM 队列或重采样尾音。
    pub fn discard_pcm16le(&mut self, pcm16le: &[u8], input_rate: u32, output_rate: u32)
        -> Result<(), AudioError>
    {
        if self.input_rate != input_rate || self.output_rate != output_rate {
            *self = Self::new(input_rate, output_rate)?;
        }
        self.assembler.discard_bytes(pcm16le.len());
        self.resampler.reset();
        Ok(())
    }

    pub fn finish_segment(&mut self) -> Result<Vec<i16>, AudioError> {
        if self.assembler.pending_byte_len() != 0 {
            return Err(AudioError::Resampler("句尾 PCM16 包含未配对字节".into()));
        }
        Ok(self.resampler.finish_segment())
    }
    pub fn new(input_rate: u32, output_rate: u32) -> Result<Self, AudioError> {
        Ok(Self {
            input_rate,
            output_rate,
            assembler: Pcm16ChunkAssembler::new(),
            resampler: StreamingPcmResampler::new(input_rate, output_rate)?,
        })
    }

    pub fn process(
        &mut self,
        pcm16le: &[u8],
        input_rate: u32,
        output_rate: u32,
    ) -> Result<Vec<i16>, AudioError> {
        if self.input_rate != input_rate || self.output_rate != output_rate {
            *self = Self::new(input_rate, output_rate)?;
        }
        let samples = self.assembler.push_bytes(pcm16le);
        self.resampler.process(&samples)
    }
}

pub fn output_buffer_for_model(model: ModelType, sample_rate: u32) -> TimedPcmBuffer {
    let capacity = (sample_rate as usize).saturating_mul(OUTPUT_BUFFER_SECONDS);
    match model {
        ModelType::Qwen => TimedPcmBuffer::with_edge_fades(
            capacity,
            frames_for_duration(sample_rate, QWEN_OUTPUT_PRIME),
            OUTPUT_TAIL_FLUSH,
            frames_for_duration(sample_rate, QWEN_OUTPUT_START_FADE),
            frames_for_duration(sample_rate, QWEN_OUTPUT_UNDERRUN_FADE),
            Some(AdaptiveBufferConfig {
                max_prime_frames: frames_for_duration(sample_rate, QWEN_OUTPUT_MAX_PRIME),
                prime_step_frames: frames_for_duration(sample_rate, QWEN_OUTPUT_PRIME_STEP),
                stable_decay_frames: frames_for_duration(sample_rate, QWEN_OUTPUT_STABLE_DECAY),
            }),
        ),
        ModelType::Doubao => TimedPcmBuffer::with_fade(
            capacity,
            frames_for_duration(sample_rate, OUTPUT_PRIME),
            OUTPUT_TAIL_FLUSH,
            frames_for_duration(sample_rate, OUTPUT_EDGE_FADE),
        ),
    }
}

fn frames_for_duration(sample_rate: u32, duration: Duration) -> usize {
    ((sample_rate as u128 * duration.as_millis()) / 1000).max(1) as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconnect_preserves_sample_alignment_at_every_packet_boundary() {
        let samples = [1000, 2000, 3000, 4000];
        let bytes = crate::i16_to_pcm16le(&samples);
        for split in 0..=bytes.len() {
            for initially_playing in [false, true] {
                let mut processor = OutputAudioProcessor::new(16000, 16000).unwrap();
                if initially_playing {
                    processor.process(&bytes[..split], 16000, 16000).unwrap();
                } else {
                    // 离线音频被任意拆成单字节包，仍应保留总流的相位。
                    for byte in &bytes[..split] {
                        processor.discard_pcm16le(&[*byte], 16000, 16000).unwrap();
                    }
                }
                processor.discard_playback();
                processor.discard_playback();
                let mut actual = processor.process(&bytes[split..], 16000, 16000).unwrap();
                actual.extend(processor.finish_segment().unwrap());
                assert_eq!(actual, samples[split.div_ceil(2)..], "split={split}");
            }
        }
    }

    #[test]
    fn reconnect_discards_partial_sample_and_resampler_tail_without_losing_new_samples() {
        let mut processor = OutputAudioProcessor::new(24000, 16000).unwrap();
        processor.process(&[1, 0, 2, 0, 255], 24000, 16000).unwrap();
        processor.discard_playback();
        let current = crate::i16_to_pcm16le(&[700, 800, 900, 1000]);
        let mut resumed = vec![127]; // 已丢弃样本剩余的高字节，不能与当前音频拼接。
        resumed.extend_from_slice(&current);
        let mut actual = processor.process(&resumed, 24000, 16000).unwrap();
        actual.extend(processor.finish_segment().unwrap());
        let mut fresh = OutputAudioProcessor::new(24000, 16000).unwrap();
        let mut expected = fresh.process(&current, 24000, 16000).unwrap();
        expected.extend(fresh.finish_segment().unwrap());
        assert_eq!(actual, expected);
    }

    #[test]
    fn interrupt_clears_queued_audio_and_the_saved_fade_tail() {
        let mut buffer = TimedPcmBuffer::with_fade(32, 1, Duration::ZERO, 4);
        buffer.push_available(&[1000; 20], Instant::now());
        buffer.pop_for_playback(&mut [0; 8], Instant::now());
        buffer.clear();
        let mut out = [99; 16];
        assert_eq!(buffer.pop_for_playback(&mut out, Instant::now()), 0);
        assert_eq!(out, [0; 16]);
        assert_eq!(buffer.pending_frames(), 0);
    }

    #[test]
    fn reset_drops_old_partial_pcm_and_resampler_tail_before_current_audio() {
        let mut processor = OutputAudioProcessor::new(24000, 16000).unwrap();
        processor.process(&[1, 0, 2, 0, 255], 24000, 16000).unwrap();
        processor.reset();

        let current = crate::i16_to_pcm16le(&[700, 800, 900, 1000]);
        let mut actual = processor.process(&current, 24000, 16000).unwrap();
        actual.extend(processor.finish_segment().unwrap());
        let mut fresh = OutputAudioProcessor::new(24000, 16000).unwrap();
        let mut expected = fresh.process(&current, 24000, 16000).unwrap();
        expected.extend(fresh.finish_segment().unwrap());
        assert_eq!(actual, expected);
    }

    #[test]
    fn burst_larger_than_playback_capacity_preserves_all_samples_with_backpressure() {
        let mut buffer = TimedPcmBuffer::new(4, 1, Duration::ZERO);
        let samples: Vec<i16> = (1..=17).collect();
        let mut sent = 0;
        let mut played = Vec::new();
        let now = Instant::now();
        while played.len() < samples.len() {
            sent += buffer.push_available(&samples[sent..], now);
            // 队列已满时重试必须保留全部尚未播放的数据。
            if sent < samples.len() {
                assert_eq!(buffer.push_available(&samples[sent..], now), 0);
            }
            let mut out = [0; 3];
            let count = buffer.pop_for_playback(&mut out, now);
            played.extend_from_slice(&out[..count]);
        }
        assert_eq!(played, samples);
        assert_eq!(buffer.pending_frames(), 0);
    }

    #[test]
    fn segment_flush_preserves_duration_and_does_not_interpolate_across_sentences() {
        for (input_rate, output_rate) in [(24_000, 16_000), (24_000, 48_000), (16_000, 48_000)] {
            let mut processor = OutputAudioProcessor::new(input_rate, output_rate).unwrap();
            for amplitude in [8000_i16, -8000] {
                let mut result = Vec::new();
                for count in [1, 17, 222] {
                    let bytes = crate::i16_to_pcm16le(&vec![amplitude; count]);
                    result.extend(processor.process(&bytes, input_rate, output_rate).unwrap());
                }
                result.extend(processor.finish_segment().unwrap());
                assert_eq!(
                    result.len(),
                    240 * output_rate as usize / input_rate as usize
                );
                assert!(result.iter().all(|v| *v == amplitude));
            }
        }
    }

    #[test]
    fn output_buffer_holds_until_prime_threshold() {
        let base = Instant::now();
        let mut buffer = TimedPcmBuffer::new(16, 4, Duration::from_millis(100));
        let mut out = [0_i16; 8];

        buffer.push(&[1, 2, 3], base);
        assert_eq!(
            buffer.pop_for_playback(&mut out, base + Duration::from_millis(50)),
            0
        );

        buffer.push(&[4], base + Duration::from_millis(60));
        let n = buffer.pop_for_playback(&mut out, base + Duration::from_millis(60));
        assert_eq!(n, 4);
        assert_eq!(&out[..n], &[1, 2, 3, 4]);
    }

    #[test]
    fn output_buffer_flushes_short_audio_after_tail_timeout() {
        let base = Instant::now();
        let mut buffer = TimedPcmBuffer::new(16, 4, Duration::from_millis(100));
        let mut out = [0_i16; 8];

        buffer.push(&[7, 8], base);
        assert_eq!(
            buffer.pop_for_playback(&mut out, base + Duration::from_millis(90)),
            0
        );
        let n = buffer.pop_for_playback(&mut out, base + Duration::from_millis(100));
        assert_eq!(n, 2);
        assert_eq!(&out[..n], &[7, 8]);
    }

    #[test]
    fn output_buffer_fades_edges_when_audio_starts_and_underruns() {
        let base = Instant::now();
        let mut buffer = TimedPcmBuffer::with_fade(16, 1, Duration::from_millis(100), 2);
        let mut out = [0_i16; 4];

        buffer.push(&[100, 100], base);
        let n = buffer.pop_for_playback(&mut out, base);

        assert_eq!(n, 2);
        assert_eq!(out, [50, 100, 67, 17]);
    }

    #[test]
    fn output_fadeout_uses_recent_waveform_tail_not_repeated_sample() {
        let base = Instant::now();
        let mut buffer = TimedPcmBuffer::with_fade(16, 3, Duration::from_millis(100), 3);
        let mut out = [0; 3];

        buffer.push(&[300, -300, 150], base);
        assert_eq!(buffer.pop_for_playback(&mut out, base), 3);
        assert_eq!(out, [100, -200, 150]);
        assert_eq!(
            buffer.pop_for_playback(&mut out, base + Duration::from_millis(80)),
            0
        );
        assert_eq!(out, [113, -100, 25]);
        assert_eq!(
            buffer.pop_for_playback(&mut out, base + Duration::from_millis(160)),
            0
        );
        assert_eq!(out, [0; 3]);
    }

    #[test]
    fn qwen_buffer_uses_model_specific_adaptive_settings() {
        let qwen = output_buffer_for_model(ModelType::Qwen, 1_000);
        assert_eq!(qwen.prime_frames, 180);
        assert_eq!(qwen.base_prime_frames, 180);
        assert_eq!(qwen.fade_in_frames, 8);
        assert_eq!(qwen.fade_out_frames, 25);
        let qwen_adaptive = qwen.adaptive.as_ref().expect("qwen buffer is adaptive");
        assert_eq!(qwen_adaptive.max_prime_frames, 480);
        assert_eq!(qwen_adaptive.prime_step_frames, 80);
        assert_eq!(qwen_adaptive.stable_decay_frames, 3_000);

        let doubao = output_buffer_for_model(ModelType::Doubao, 1_000);
        assert_eq!(doubao.prime_frames, 120);
        assert_eq!(doubao.base_prime_frames, 120);
        assert_eq!(doubao.fade_in_frames, 5);
        assert_eq!(doubao.fade_out_frames, 5);
        assert!(doubao.adaptive.is_none());
    }

    #[test]
    fn qwen_playback_fades_and_rebuffers_on_mid_stream_underrun() {
        let base = Instant::now();
        let mut buffer = output_buffer_for_model(ModelType::Qwen, 1_000);
        let mut out = [0; 80];
        buffer.push(&vec![100; 200], base);

        assert_eq!(buffer.pop_for_playback(&mut out, base), 80);
        assert_eq!(
            buffer.pop_for_playback(&mut out, base + Duration::from_millis(80)),
            80
        );

        assert_eq!(
            buffer.pop_for_playback(&mut out, base + Duration::from_millis(160)),
            40
        );
        assert_eq!(&out[..40], &[100; 40]);
        assert_eq!(out[40], 96);
        assert_eq!(out[64], 4);
        assert_eq!(out[65], 0);
        assert_eq!(buffer.prime_frames, 260);
        assert!(!buffer.primed);

        buffer.push(&vec![100; 259], base + Duration::from_millis(170));
        assert_eq!(
            buffer.pop_for_playback(&mut out, base + Duration::from_millis(170)),
            0
        );
        assert_eq!(out, [0; 80]);
        buffer.push(&[100], base + Duration::from_millis(180));
        assert_eq!(
            buffer.pop_for_playback(&mut out, base + Duration::from_millis(180)),
            80
        );
    }

    #[test]
    fn qwen_adaptive_buffer_decays_after_stable_audio() {
        let base = Instant::now();
        let mut buffer = output_buffer_for_model(ModelType::Qwen, 1_000);

        buffer.note_underrun();
        assert_eq!(buffer.prime_frames, 260);

        buffer.push(&vec![100; 3_200], base);
        for offset in 0..30 {
            let mut out = [0_i16; 100];
            assert_eq!(
                buffer.pop_for_playback(&mut out, base + Duration::from_millis(offset)),
                100
            );
        }

        assert_eq!(buffer.prime_frames, 180);
    }
}
