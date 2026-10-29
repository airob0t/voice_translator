#![forbid(unsafe_code)]

//! Native audio capture / playback / device enumeration + resampling.
//! Replaces the Go-side subprocess pipelines with cpal-compatible device
//! discovery and rubato-backed PCM conversion primitives.

use std::collections::VecDeque;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use rubato::{FastFixedIn, PolynomialDegree, Resampler};
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[cfg(target_os = "macos")]
mod macos_coreaudio;
#[cfg(target_os = "macos")]
mod macos_output;
mod output;
pub mod uplink;
#[cfg(target_os = "macos")]
pub use macos_output::{pcm_output_queue, PcmConsumer, PcmProducer};

pub use output::{output_buffer_for_model, OutputAudioProcessor, TimedPcmBuffer};

pub const TARGET_SAMPLE_RATE: u32 = 16_000;
pub const TARGET_CHANNELS: u16 = 1;
// Qwen LiveTranslate session.update uses sample_rate=16k for upstream input,
// while response.audio.delta is still 24kHz PCM. Keep the downstream rate
// separate so translated audio is not played/resampled too slowly.
pub const QWEN_OUTPUT_SAMPLE_RATE: u32 = 24_000;

pub use xingyi_core::{
    WINDOWS_CABLE_A_DRIVER_HARDWARE_ID, WINDOWS_CABLE_A_INPUT_DEVICE,
    WINDOWS_CABLE_A_OUTPUT_DEVICE, WINDOWS_CABLE_B_DRIVER_HARDWARE_ID,
    WINDOWS_CABLE_B_INPUT_DEVICE, WINDOWS_CABLE_B_OUTPUT_DEVICE,
};
pub const WINDOWS_VIRTUAL_MIC_OUTPUT_DEVICE: &str = WINDOWS_CABLE_A_INPUT_DEVICE;
pub const WINDOWS_VIRTUAL_SPEAKER_INPUT_DEVICE: &str = WINDOWS_CABLE_B_OUTPUT_DEVICE;

pub const WINDOWS_REQUIRED_VIRTUAL_CABLE_DRIVER_HARDWARE_IDS: &[&str] = &[
    WINDOWS_CABLE_A_DRIVER_HARDWARE_ID,
    WINDOWS_CABLE_B_DRIVER_HARDWARE_ID,
];

const WINDOWS_CABLE_A_INPUT_ENDPOINT_ALIASES: &[&str] = &[
    WINDOWS_CABLE_A_INPUT_DEVICE,
    "CABLE-A Input (VB-Audio Cable A)",
    "CABLE-A Input (VB-Audio CABLE-A)",
    "CABLE-A Input (VB-CABLE A)",
    "Speakers (VB-Audio Cable A)",
    "Speaker (VB-Audio Cable A)",
    "扬声器 (VB-Audio Cable A)",
    "Speakers (VB-Audio CABLE-A)",
    "扬声器 (VB-Audio CABLE-A)",
    "Speakers (VB-CABLE A)",
    "扬声器 (VB-CABLE A)",
];
const WINDOWS_CABLE_A_OUTPUT_ENDPOINT_ALIASES: &[&str] = &[
    WINDOWS_CABLE_A_OUTPUT_DEVICE,
    "CABLE-A Output (VB-Audio Cable A)",
    "CABLE-A Output (VB-Audio CABLE-A)",
    "CABLE-A Output (VB-CABLE A)",
];
const WINDOWS_CABLE_B_INPUT_ENDPOINT_ALIASES: &[&str] = &[
    WINDOWS_CABLE_B_INPUT_DEVICE,
    "CABLE-B Input (VB-Audio Cable B)",
    "CABLE-B Input (VB-Audio CABLE-B)",
    "CABLE-B Input (VB-CABLE B)",
    "Speakers (VB-Audio Cable B)",
    "Speaker (VB-Audio Cable B)",
    "扬声器 (VB-Audio Cable B)",
    "Speakers (VB-Audio CABLE-B)",
    "扬声器 (VB-Audio CABLE-B)",
    "Speakers (VB-CABLE B)",
    "扬声器 (VB-CABLE B)",
];
const WINDOWS_CABLE_B_OUTPUT_ENDPOINT_ALIASES: &[&str] = &[
    WINDOWS_CABLE_B_OUTPUT_DEVICE,
    "CABLE-B Output (VB-Audio Cable B)",
    "CABLE-B Output (VB-Audio CABLE-B)",
    "CABLE-B Output (VB-CABLE B)",
];
const WINDOWS_CABLE_A_RENDER_PARENT_DEVICE_FRAGMENTS: &[&str] =
    &["(VB-Audio Cable A)", "(VB-Audio CABLE-A)", "(VB-CABLE A)"];
const WINDOWS_CABLE_B_RENDER_PARENT_DEVICE_FRAGMENTS: &[&str] =
    &["(VB-Audio Cable B)", "(VB-Audio CABLE-B)", "(VB-CABLE B)"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WindowsVirtualCableEndpointRole {
    AInput,
    AOutput,
    BInput,
    BOutput,
}

impl WindowsVirtualCableEndpointRole {
    fn aliases(self) -> &'static [&'static str] {
        match self {
            Self::AInput => WINDOWS_CABLE_A_INPUT_ENDPOINT_ALIASES,
            Self::AOutput => WINDOWS_CABLE_A_OUTPUT_ENDPOINT_ALIASES,
            Self::BInput => WINDOWS_CABLE_B_INPUT_ENDPOINT_ALIASES,
            Self::BOutput => WINDOWS_CABLE_B_OUTPUT_ENDPOINT_ALIASES,
        }
    }
}

#[derive(Debug, Error)]
pub enum AudioError {
    #[error("audio device not found: {0}")]
    DeviceNotFound(String),
    #[error("audio device config unavailable: {0}")]
    DeviceConfig(String),
    #[error("resampler failed: {0}")]
    Resampler(String),
    #[error("unsupported sample format: {0}")]
    UnsupportedSampleFormat(String),
    #[error("audio stream build failed: {0}")]
    StreamBuild(String),
    #[error("audio stream play failed: {0}")]
    StreamPlay(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioDevice {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioStreamFormat {
    pub sample_rate: u32,
    pub channels: u16,
}

/// Virtual / non-physical device name patterns to exclude from UI device lists.
/// Mirrors `audio_devices.go::isVirtualAudioDevice`.
pub const VIRTUAL_DEVICE_PATTERNS: &[&str] = &[
    "Translator Audio Device",
    "BlackHole",
    "Virtual",
    "Loopback",
    "VB-Audio",
    "VB-CABLE",
    WINDOWS_CABLE_A_INPUT_DEVICE,
    WINDOWS_CABLE_A_OUTPUT_DEVICE,
    WINDOWS_CABLE_B_INPUT_DEVICE,
    WINDOWS_CABLE_B_OUTPUT_DEVICE,
    "DeviceName",
    "星译音频",
];

pub fn is_virtual_device_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    VIRTUAL_DEVICE_PATTERNS
        .iter()
        .any(|p| lower.contains(&p.to_ascii_lowercase()))
}

pub fn list_input_devices() -> Vec<AudioDevice> {
    list_devices(true)
}

pub fn list_output_devices() -> Vec<AudioDevice> {
    #[cfg(target_os = "macos")]
    {
        macos_coreaudio::list_output_devices()
    }

    #[cfg(not(target_os = "macos"))]
    {
        list_devices(false)
    }
}

pub fn default_output_format(device_name: Option<&str>) -> Result<AudioStreamFormat, AudioError> {
    #[cfg(target_os = "macos")]
    {
        macos_coreaudio::default_output_format(device_name)
    }

    #[cfg(not(target_os = "macos"))]
    {
        let device = find_device(false, device_name)?;
        let config = device
            .default_output_config()
            .map_err(|e| AudioError::DeviceConfig(e.to_string()))?;
        Ok(AudioStreamFormat {
            sample_rate: config.sample_rate().0,
            channels: config.channels(),
        })
    }
}

/// Owned cpal input stream. Call `play()` after construction to start
/// delivering mono 16kHz pcm16 chunks to the callback.
pub struct InputStream {
    stream: cpal::Stream,
}

impl InputStream {
    pub fn play(&self) -> Result<(), AudioError> {
        self.stream
            .play()
            .map_err(|e| AudioError::StreamPlay(e.to_string()))
    }
}

/// Owned cpal output stream. The callback supplies mono i16 frames in the
/// device's native sample rate; samples are duplicated across output channels.
pub struct OutputStream {
    inner: OutputStreamInner,
}

enum OutputStreamInner {
    #[cfg(not(target_os = "macos"))]
    Cpal(cpal::Stream),
    #[cfg(target_os = "macos")]
    CoreAudio(macos_coreaudio::CoreAudioOutputStream),
}

impl OutputStream {
    #[cfg(target_os = "macos")]
    pub fn callback_frames(&self) -> std::sync::Arc<std::sync::atomic::AtomicUsize> {
        match &self.inner {
            OutputStreamInner::CoreAudio(stream) => stream.callback_frames(),
        }
    }

    pub fn play(&mut self) -> Result<(), AudioError> {
        match &mut self.inner {
            #[cfg(not(target_os = "macos"))]
            OutputStreamInner::Cpal(stream) => stream
                .play()
                .map_err(|e| AudioError::StreamPlay(e.to_string())),
            #[cfg(target_os = "macos")]
            OutputStreamInner::CoreAudio(stream) => stream.play(),
        }
    }
}

/// 兼容仅消费采样的调用方。
pub fn build_input_stream<F>(
    device_name: Option<&str>,
    on_samples: F,
) -> Result<InputStream, AudioError>
where
    F: FnMut(&[i16]) + Send + 'static,
{
    build_input_stream_with_errors(device_name, on_samples, |message| {
        tracing::warn!(error = %message, "音频采集失败");
    })
}

pub fn build_input_stream_with_errors<F, E>(
    device_name: Option<&str>,
    mut on_samples: F,
    on_error: E,
) -> Result<InputStream, AudioError>
where
    F: FnMut(&[i16]) + Send + 'static,
    E: FnMut(String) + Send + 'static,
{
    let on_error = std::sync::Arc::new(parking_lot::Mutex::new(on_error));
    let device = find_device(true, device_name)?;
    let supported = device
        .default_input_config()
        .map_err(|e| AudioError::DeviceConfig(e.to_string()))?;
    let input_rate = supported.sample_rate().0;
    let channels = supported.channels() as usize;
    let config: cpal::StreamConfig = supported.clone().into();

    let stream = match supported.sample_format() {
        cpal::SampleFormat::F32 => {
            let mut resampler = StreamingPcmResampler::new(input_rate, TARGET_SAMPLE_RATE)?;
            let sample_error = on_error.clone();
            device.build_input_stream(
                &config,
                move |data: &[f32], _| {
                    let mono = interleaved_f32_to_mono_i16(data, channels);
                    match resampler.process(&mono) {
                        Ok(samples) if !samples.is_empty() => on_samples(&samples),
                        Ok(_) => {},
                        Err(err) => (sample_error.lock())(format!("输入重采样失败: {err}")),
                    }
                },
                move |err| (on_error.lock())(format!("采集设备错误: {err}")),
                None,
            )
        }
        cpal::SampleFormat::I16 => {
            let mut resampler = StreamingPcmResampler::new(input_rate, TARGET_SAMPLE_RATE)?;
            let sample_error = on_error.clone();
            device.build_input_stream(
                &config,
                move |data: &[i16], _| {
                    let mono = interleaved_i16_to_mono_i16(data, channels);
                    match resampler.process(&mono) {
                        Ok(samples) if !samples.is_empty() => on_samples(&samples),
                        Ok(_) => {},
                        Err(err) => (sample_error.lock())(format!("输入重采样失败: {err}")),
                    }
                },
                move |err| (on_error.lock())(format!("采集设备错误: {err}")),
                None,
            )
        }
        cpal::SampleFormat::U16 => {
            let mut resampler = StreamingPcmResampler::new(input_rate, TARGET_SAMPLE_RATE)?;
            let sample_error = on_error.clone();
            device.build_input_stream(
                &config,
                move |data: &[u16], _| {
                    let mono = interleaved_u16_to_mono_i16(data, channels);
                    match resampler.process(&mono) {
                        Ok(samples) if !samples.is_empty() => on_samples(&samples),
                        Ok(_) => {},
                        Err(err) => (sample_error.lock())(format!("输入重采样失败: {err}")),
                    }
                },
                move |err| (on_error.lock())(format!("采集设备错误: {err}")),
                None,
            )
        }
        other => return Err(AudioError::UnsupportedSampleFormat(format!("{other:?}"))),
    }
    .map_err(|e| AudioError::StreamBuild(e.to_string()))?;

    Ok(InputStream { stream })
}

#[cfg(target_os = "macos")]
pub fn build_macos_output_stream<F>(
    device_name: Option<&str>,
    format: AudioStreamFormat,
    next_samples: F,
) -> Result<OutputStream, AudioError>
where
    F: FnMut(&mut [i16]) + Send + 'static,
{
    Ok(OutputStream {
        inner: OutputStreamInner::CoreAudio(macos_coreaudio::build_output_stream_with_format(
            device_name,
            format,
            next_samples,
        )?),
    })
}

pub fn build_output_stream<F>(
    device_name: Option<&str>,
    next_samples: F,
) -> Result<OutputStream, AudioError>
where
    F: FnMut(&mut [i16]) + Send + 'static,
{
    #[cfg(target_os = "macos")]
    {
        macos_coreaudio::build_output_stream(device_name, next_samples).map(|stream| OutputStream {
            inner: OutputStreamInner::CoreAudio(stream),
        })
    }

    #[cfg(not(target_os = "macos"))]
    {
        let mut next_samples = next_samples;
        let device = find_device(false, device_name)?;
        let supported = device
            .default_output_config()
            .map_err(|e| AudioError::DeviceConfig(e.to_string()))?;
        let channels = supported.channels() as usize;
        let config: cpal::StreamConfig = supported.clone().into();

        let stream = match supported.sample_format() {
            cpal::SampleFormat::F32 => device.build_output_stream(
                &config,
                move |data: &mut [f32], _| fill_output_f32(data, channels, &mut next_samples),
                log_stream_error,
                None,
            ),
            cpal::SampleFormat::I16 => device.build_output_stream(
                &config,
                move |data: &mut [i16], _| fill_output_i16(data, channels, &mut next_samples),
                log_stream_error,
                None,
            ),
            cpal::SampleFormat::U16 => device.build_output_stream(
                &config,
                move |data: &mut [u16], _| fill_output_u16(data, channels, &mut next_samples),
                log_stream_error,
                None,
            ),
            other => return Err(AudioError::UnsupportedSampleFormat(format!("{other:?}"))),
        }
        .map_err(|e| AudioError::StreamBuild(e.to_string()))?;

        Ok(OutputStream {
            inner: OutputStreamInner::Cpal(stream),
        })
    }
}

pub fn pcm16le_to_i16(input: &[u8]) -> Vec<i16> {
    input
        .chunks_exact(2)
        .map(|chunk| i16::from_le_bytes([chunk[0], chunk[1]]))
        .collect()
}

pub fn i16_to_pcm16le(input: &[i16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len() * 2);
    for sample in input {
        out.extend_from_slice(&sample.to_le_bytes());
    }
    out
}

#[derive(Debug, Default, Clone)]
pub struct Pcm16ChunkAssembler {
    pending_byte: Option<u8>,
    discard_high_byte: bool,
}

impl Pcm16ChunkAssembler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_bytes(&mut self, input: &[u8]) -> Vec<i16> {
        if input.is_empty() {
            return Vec::new();
        }

        let mut out =
            Vec::with_capacity((input.len() + usize::from(self.pending_byte.is_some())) / 2);
        let mut offset = 0;
        if self.discard_high_byte {
            // 低字节已经随离线音频丢弃；高字节也必须跳过，不能当作新样本的低字节。
            offset = 1;
            self.discard_high_byte = false;
        }
        if let Some(lo) = self.pending_byte.take() {
            out.push(if let Some(hi) = input.first() {
                offset = 1;
                i16::from_le_bytes([lo, *hi])
            } else {
                self.pending_byte = Some(lo);
                return out;
            });
        }

        let chunks = input[offset..].chunks_exact(2);
        let remainder = chunks.remainder();
        for chunk in chunks {
            out.push(i16::from_le_bytes([chunk[0], chunk[1]]));
        }
        if let Some(byte) = remainder.first() {
            self.pending_byte = Some(*byte);
        }
        out
    }

    pub fn pending_byte_len(&self) -> usize {
        usize::from(self.pending_byte.is_some() || self.discard_high_byte)
    }

    /// 丢弃内容但保留 PCM16 字节相位；可连续调用，也可用于没有音频包的状态切换。
    pub fn discard_bytes(&mut self, byte_count: usize) {
        self.discard_high_byte = (self.pending_byte_len() + byte_count % 2) % 2 != 0;
        self.pending_byte = None;
    }

    pub fn reset(&mut self) {
        self.pending_byte = None;
        self.discard_high_byte = false;
    }
}

#[derive(Debug, Clone)]
pub struct StreamingPcmResampler {
    input_rate: u32,
    output_rate: u32,
    step: f64,
    source_pos: f64,
    held_sample: Option<i16>,
}

impl StreamingPcmResampler {
    pub fn finish_segment(&mut self) -> Vec<i16> {
        let mut tail = Vec::new();
        if let Some(last) = self.held_sample {
            while self.source_pos < 1.0 {
                tail.push(last);
                self.source_pos += self.step;
            }
        }
        self.reset();
        tail
    }
    pub fn new(input_rate: u32, output_rate: u32) -> Result<Self, AudioError> {
        if input_rate == 0 || output_rate == 0 {
            return Err(AudioError::Resampler("sample rate must be non-zero".into()));
        }
        Ok(Self {
            input_rate,
            output_rate,
            step: input_rate as f64 / output_rate as f64,
            source_pos: 0.0,
            held_sample: None,
        })
    }

    pub fn input_rate(&self) -> u32 {
        self.input_rate
    }

    pub fn output_rate(&self) -> u32 {
        self.output_rate
    }

    pub fn process(&mut self, input: &[i16]) -> Result<Vec<i16>, AudioError> {
        if input.is_empty() {
            return Ok(Vec::new());
        }
        if self.input_rate == self.output_rate {
            return Ok(input.to_vec());
        }

        let mut samples = Vec::with_capacity(input.len() + usize::from(self.held_sample.is_some()));
        if let Some(sample) = self.held_sample {
            samples.push(sample);
        }
        samples.extend_from_slice(input);
        if samples.len() < 2 {
            self.held_sample = samples.last().copied();
            return Ok(Vec::new());
        }

        let mut out = Vec::with_capacity(
            ((samples.len() as f64 / self.step).ceil() as usize).saturating_add(1),
        );
        while (self.source_pos.floor() as usize).saturating_add(1) < samples.len() {
            let index = self.source_pos.floor() as usize;
            let frac = self.source_pos - index as f64;
            let a = samples[index] as f64;
            let b = samples[index + 1] as f64;
            out.push(f64_to_i16(a + (b - a) * frac));
            self.source_pos += self.step;
        }

        self.held_sample = samples.last().copied();
        self.source_pos -= (samples.len() - 1) as f64;
        // Invariant: after consuming (samples.len() - 1) whole steps the phase
        // accumulator should remain non-negative. Assert it in debug to surface
        // any regression in the carry math; keep the clamp as a release safety net.
        debug_assert!(
            self.source_pos >= 0.0,
            "resampler source_pos underflow: {}",
            self.source_pos
        );
        if self.source_pos < 0.0 {
            self.source_pos = 0.0;
        }
        Ok(out)
    }

    pub fn reset(&mut self) {
        self.source_pos = 0.0;
        self.held_sample = None;
    }
}

fn f64_to_i16(sample: f64) -> i16 {
    sample.round().clamp(i16::MIN as f64, i16::MAX as f64) as i16
}

pub fn resample_mono_i16(
    input: &[i16],
    input_rate: u32,
    output_rate: u32,
) -> Result<Vec<i16>, AudioError> {
    if input.is_empty() || input_rate == 0 || output_rate == 0 {
        return Ok(Vec::new());
    }
    if input_rate == output_rate {
        return Ok(input.to_vec());
    }

    let ratio = output_rate as f64 / input_rate as f64;
    let mut resampler = FastFixedIn::<f32>::new(
        ratio,
        1.0,
        PolynomialDegree::Cubic,
        input.len(),
        TARGET_CHANNELS as usize,
    )
    .map_err(|e| AudioError::Resampler(e.to_string()))?;
    let mono: Vec<f32> = input
        .iter()
        .map(|s| (*s as f32 / i16::MAX as f32).clamp(-1.0, 1.0))
        .collect();
    let waves = resampler
        .process(&[mono], None)
        .map_err(|e| AudioError::Resampler(e.to_string()))?;
    let Some(channel) = waves.first() else {
        return Ok(Vec::new());
    };
    Ok(channel
        .iter()
        .map(|s| (s.clamp(-1.0, 1.0) * i16::MAX as f32).round() as i16)
        .collect())
}

/// Small bounded playback/capture queue used by session orchestration. On
/// overflow it drops the oldest samples, matching the low-latency behavior of
/// the Go audio pipes under backpressure.
#[derive(Debug, Clone)]
pub struct PcmRing {
    buf: VecDeque<i16>,
    capacity: usize,
}

impl PcmRing {
    pub fn new(capacity: usize) -> Self {
        Self {
            buf: VecDeque::with_capacity(capacity),
            capacity,
        }
    }

    pub fn len(&self) -> usize {
        self.buf.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    pub fn push(&mut self, samples: &[i16]) {
        if self.capacity == 0 {
            return;
        }
        for sample in samples {
            if self.buf.len() == self.capacity {
                self.buf.pop_front();
            }
            self.buf.push_back(*sample);
        }
    }

    pub fn pop_into(&mut self, out: &mut [i16]) -> usize {
        let mut n = 0;
        for slot in out.iter_mut() {
            let Some(sample) = self.buf.pop_front() else {
                break;
            };
            *slot = sample;
            n += 1;
        }
        n
    }
}

fn log_stream_error(err: cpal::StreamError) {
    tracing::warn!(error = %err, "cpal stream error");
}

fn interleaved_f32_to_mono_i16(data: &[f32], channels: usize) -> Vec<i16> {
    if channels == 0 {
        return Vec::new();
    }
    data.chunks(channels)
        .map(|frame| {
            let avg = frame.iter().copied().sum::<f32>() / frame.len() as f32;
            (avg.clamp(-1.0, 1.0) * i16::MAX as f32).round() as i16
        })
        .collect()
}

fn interleaved_i16_to_mono_i16(data: &[i16], channels: usize) -> Vec<i16> {
    if channels == 0 {
        return Vec::new();
    }
    data.chunks(channels)
        .map(|frame| {
            let sum: i32 = frame.iter().map(|sample| *sample as i32).sum();
            (sum / frame.len() as i32).clamp(i16::MIN as i32, i16::MAX as i32) as i16
        })
        .collect()
}

fn interleaved_u16_to_mono_i16(data: &[u16], channels: usize) -> Vec<i16> {
    if channels == 0 {
        return Vec::new();
    }
    data.chunks(channels)
        .map(|frame| {
            let sum: i32 = frame.iter().map(|sample| *sample as i32 - 32_768).sum();
            (sum / frame.len() as i32).clamp(i16::MIN as i32, i16::MAX as i32) as i16
        })
        .collect()
}

#[cfg(any(not(target_os = "macos"), test))]
fn fill_output_f32<F>(data: &mut [f32], channels: usize, next_samples: &mut F)
where
    F: FnMut(&mut [i16]),
{
    let mut mono = vec![0_i16; frames_for_output(data, channels)];
    next_samples(&mut mono);
    for (frame, sample) in data.chunks_mut(channels).zip(mono) {
        let value = sample as f32 / i16::MAX as f32;
        frame.fill(value);
    }
}

#[cfg(any(not(target_os = "macos"), test))]
fn fill_output_i16<F>(data: &mut [i16], channels: usize, next_samples: &mut F)
where
    F: FnMut(&mut [i16]),
{
    let mut mono = vec![0_i16; frames_for_output(data, channels)];
    next_samples(&mut mono);
    for (frame, sample) in data.chunks_mut(channels).zip(mono) {
        frame.fill(sample);
    }
}

#[cfg(any(not(target_os = "macos"), test))]
fn fill_output_u16<F>(data: &mut [u16], channels: usize, next_samples: &mut F)
where
    F: FnMut(&mut [i16]),
{
    let mut mono = vec![0_i16; frames_for_output(data, channels)];
    next_samples(&mut mono);
    for (frame, sample) in data.chunks_mut(channels).zip(mono) {
        let value = (sample as i32 + 32_768).clamp(0, u16::MAX as i32) as u16;
        frame.fill(value);
    }
}

#[cfg(any(not(target_os = "macos"), test))]
fn frames_for_output<T>(data: &[T], channels: usize) -> usize {
    data.len().checked_div(channels).unwrap_or(0)
}

fn list_devices(is_input: bool) -> Vec<AudioDevice> {
    list_device_names(is_input)
        .into_iter()
        .filter(|name| !is_virtual_device_name(name))
        .map(|name| AudioDevice {
            id: name.clone(),
            name,
        })
        .collect()
}

fn list_device_names(is_input: bool) -> Vec<String> {
    let host = cpal::default_host();
    let iter = if is_input {
        host.input_devices()
    } else {
        host.output_devices()
    };
    let Ok(devices) = iter else { return vec![] };
    devices.filter_map(|device| device.name().ok()).collect()
}

fn requested_device_matches_actual(requested: &str, actual: &str) -> bool {
    if actual == requested {
        return true;
    }

    if let (Some(requested_role), Some(actual_role)) = (
        classify_windows_virtual_cable_endpoint(requested),
        classify_windows_virtual_cable_endpoint(actual),
    ) {
        return requested_role == actual_role;
    }

    false
}

fn classify_windows_virtual_cable_endpoint(name: &str) -> Option<WindowsVirtualCableEndpointRole> {
    [
        WindowsVirtualCableEndpointRole::AInput,
        WindowsVirtualCableEndpointRole::AOutput,
        WindowsVirtualCableEndpointRole::BInput,
        WindowsVirtualCableEndpointRole::BOutput,
    ]
    .into_iter()
    .find(|role| windows_virtual_cable_endpoint_name_matches(name, *role))
}

fn windows_virtual_cable_endpoint_name_matches(
    actual: &str,
    role: WindowsVirtualCableEndpointRole,
) -> bool {
    let actual = normalize_audio_device_name(actual);
    role.aliases().iter().any(|alias| {
        let alias = normalize_audio_device_name(alias);
        actual == alias || actual.contains(&alias)
    }) || windows_virtual_cable_localized_render_endpoint_name_matches(&actual, role)
}

fn windows_virtual_cable_localized_render_endpoint_name_matches(
    normalized_actual: &str,
    role: WindowsVirtualCableEndpointRole,
) -> bool {
    let (parent_fragments, capture_endpoint) = match role {
        WindowsVirtualCableEndpointRole::AInput => (
            WINDOWS_CABLE_A_RENDER_PARENT_DEVICE_FRAGMENTS,
            WINDOWS_CABLE_A_OUTPUT_DEVICE,
        ),
        WindowsVirtualCableEndpointRole::BInput => (
            WINDOWS_CABLE_B_RENDER_PARENT_DEVICE_FRAGMENTS,
            WINDOWS_CABLE_B_OUTPUT_DEVICE,
        ),
        WindowsVirtualCableEndpointRole::AOutput | WindowsVirtualCableEndpointRole::BOutput => {
            return false;
        }
    };

    parent_fragments
        .iter()
        .any(|fragment| normalized_actual.contains(&normalize_audio_device_name(fragment)))
        && !normalized_actual.contains(&normalize_audio_device_name(capture_endpoint))
}

fn normalize_audio_device_name(name: &str) -> String {
    name.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

fn find_device(is_input: bool, device_name: Option<&str>) -> Result<cpal::Device, AudioError> {
    let host = cpal::default_host();
    if let Some(name) = device_name.filter(|name| !name.trim().is_empty()) {
        let iter = if is_input {
            host.input_devices()
        } else {
            host.output_devices()
        }
        .map_err(|e| AudioError::DeviceConfig(e.to_string()))?;
        for device in iter {
            if device
                .name()
                .ok()
                .is_some_and(|actual| requested_device_matches_actual(name, &actual))
            {
                return Ok(device);
            }
        }
        return Err(AudioError::DeviceNotFound(name.to_string()));
    }

    let device = if is_input {
        host.default_input_device()
    } else {
        host.default_output_device()
    };
    device.ok_or_else(|| AudioError::DeviceNotFound("default".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_device_filter_matches_known_names() {
        assert!(is_virtual_device_name("BlackHole 2ch"));
        assert!(is_virtual_device_name("Translator Audio Device"));
        assert!(is_virtual_device_name("星译音频"));
        assert!(is_virtual_device_name("CABLE-A Input"));
        assert!(is_virtual_device_name("CABLE-A Output"));
        assert!(is_virtual_device_name("CABLE-B Input"));
        assert!(is_virtual_device_name("CABLE-B Output"));
        assert!(is_virtual_device_name("CABLE-B Output (VB-Audio Cable B)"));
        assert!(is_virtual_device_name("CABLE-A Input (VB-CABLE A)"));
        assert!(!is_virtual_device_name("MacBook Pro Microphone"));
        assert!(!is_virtual_device_name("Built-in Output"));
    }

    #[test]
    fn list_devices_returns_vector() {
        let _ = list_input_devices();
        let _ = list_output_devices();
    }

    #[test]
    fn windows_virtual_cable_contract_names() {
        assert_eq!(WINDOWS_VIRTUAL_MIC_OUTPUT_DEVICE, "CABLE-A Input");
        assert_eq!(WINDOWS_VIRTUAL_SPEAKER_INPUT_DEVICE, "CABLE-B Output");
        assert_eq!(
            WINDOWS_REQUIRED_VIRTUAL_CABLE_DRIVER_HARDWARE_IDS,
            ["VBAudioVACAWDM", "VBAudioVACBWDM"]
        );
    }

    #[test]
    fn requested_device_matching_allows_suffixes_only_for_windows_virtual_cables() {
        assert!(requested_device_matches_actual(
            WINDOWS_CABLE_A_INPUT_DEVICE,
            "CABLE-A Input (VB-Audio Cable A)"
        ));
        assert!(requested_device_matches_actual(
            WINDOWS_CABLE_B_OUTPUT_DEVICE,
            "CABLE-B Output (VB-Audio Cable B)"
        ));
        assert!(requested_device_matches_actual(
            "CABLE-A Input (VB-Audio Cable A)",
            WINDOWS_CABLE_A_INPUT_DEVICE
        ));
        assert!(requested_device_matches_actual(
            "CABLE-B Output (VB-CABLE B)",
            WINDOWS_CABLE_B_OUTPUT_DEVICE
        ));
        assert!(!requested_device_matches_actual(
            "Speakers",
            "Speakers (Realtek Audio)"
        ));
        assert!(!requested_device_matches_actual(
            WINDOWS_CABLE_A_INPUT_DEVICE,
            WINDOWS_CABLE_A_OUTPUT_DEVICE
        ));
    }

    #[test]
    fn pcm16_roundtrip_preserves_samples() {
        let samples = [-32768, -42, 0, 42, 32767];
        assert_eq!(pcm16le_to_i16(&i16_to_pcm16le(&samples)), samples);
    }

    #[test]
    fn pcm16_assembler_preserves_split_byte_boundaries() {
        let bytes = i16_to_pcm16le(&[-300, 0, 300, 1024]);
        let mut assembler = Pcm16ChunkAssembler::new();
        let mut out = Vec::new();
        out.extend(assembler.push_bytes(&bytes[..1]));
        assert_eq!(assembler.pending_byte_len(), 1);
        out.extend(assembler.push_bytes(&bytes[1..5]));
        assert_eq!(assembler.pending_byte_len(), 1);
        out.extend(assembler.push_bytes(&bytes[5..]));
        assert_eq!(assembler.pending_byte_len(), 0);
        assert_eq!(out, vec![-300, 0, 300, 1024]);
    }

    #[test]
    fn interleaved_input_converts_to_mono() {
        assert_eq!(
            interleaved_i16_to_mono_i16(&[10, 30, -10, -30], 2),
            vec![20, -20]
        );
        assert_eq!(interleaved_u16_to_mono_i16(&[32_768, 32_770], 2), vec![1]);
    }

    #[test]
    fn output_fill_duplicates_mono_to_channels() {
        let mut out = [0_i16; 6];
        fill_output_i16(&mut out, 2, &mut |mono| mono.copy_from_slice(&[7, 8, 9]));
        assert_eq!(out, [7, 7, 8, 8, 9, 9]);

        let mut out = [0.0_f32; 4];
        fill_output_f32(&mut out, 2, &mut |mono| {
            mono.copy_from_slice(&[i16::MAX, i16::MIN])
        });
        assert_eq!(out[0], 1.0);
        assert_eq!(out[1], 1.0);
        assert!(out[2] <= -1.0);
        assert!(out[3] <= -1.0);

        let mut out = [0_u16; 4];
        fill_output_u16(&mut out, 2, &mut |mono| mono.copy_from_slice(&[0, -1]));
        assert_eq!(out, [32_768, 32_768, 32_767, 32_767]);
    }

    #[test]
    fn resample_24khz_qwen_output_to_16khz_has_expected_ratio() {
        let input: Vec<i16> = (0..240).map(|i| ((i % 32) * 128) as i16).collect();
        let out = resample_mono_i16(&input, QWEN_OUTPUT_SAMPLE_RATE, TARGET_SAMPLE_RATE).unwrap();
        let expected = input.len() * TARGET_SAMPLE_RATE as usize / QWEN_OUTPUT_SAMPLE_RATE as usize;
        assert!(
            out.len().abs_diff(expected) <= 5,
            "unexpected len {}, expected about {expected}",
            out.len()
        );
    }

    #[test]
    fn streaming_resampler_is_stable_across_chunk_boundaries() {
        let input: Vec<i16> = (0..960)
            .map(|i| {
                let t = i as f64 / QWEN_OUTPUT_SAMPLE_RATE as f64;
                (10_000.0 * (2.0 * std::f64::consts::PI * 440.0 * t).sin()).round() as i16
            })
            .collect();

        let mut whole =
            StreamingPcmResampler::new(QWEN_OUTPUT_SAMPLE_RATE, TARGET_SAMPLE_RATE).unwrap();
        let expected = whole.process(&input).unwrap();

        let mut chunked =
            StreamingPcmResampler::new(QWEN_OUTPUT_SAMPLE_RATE, TARGET_SAMPLE_RATE).unwrap();
        let mut actual = Vec::new();
        let mut start = 0;
        for size in [1_usize, 17, 3, 64, 2, 111, 5, 211, 13, 97, 31] {
            if start >= input.len() {
                break;
            }
            let end = (start + size).min(input.len());
            actual.extend(chunked.process(&input[start..end]).unwrap());
            start = end;
        }
        if start < input.len() {
            actual.extend(chunked.process(&input[start..]).unwrap());
        }

        assert_eq!(actual, expected);
    }

    #[test]
    fn streaming_resampler_passes_through_matching_rates() {
        let input = vec![-12, 0, 12, 24];
        let mut resampler =
            StreamingPcmResampler::new(TARGET_SAMPLE_RATE, TARGET_SAMPLE_RATE).unwrap();
        assert_eq!(resampler.process(&input).unwrap(), input);
    }

    #[test]
    fn streaming_resampler_phase_stays_non_negative_over_many_small_chunks() {
        // Hammer the held_sample carry path with tiny chunks both up- and
        // down-sampling; the debug_assert in process() would panic if the phase
        // accumulator ever underflowed.
        for (from, to) in [(16_000, 24_000), (24_000, 16_000), (44_100, 16_000)] {
            let mut resampler = StreamingPcmResampler::new(from, to).unwrap();
            for _ in 0..2_000 {
                let _ = resampler.process(&[100, -100, 50]).unwrap();
                let _ = resampler.process(&[0]).unwrap();
            }
        }
    }

    #[test]
    fn pcm_ring_drops_oldest_on_overflow() {
        let mut ring = PcmRing::new(4);
        ring.push(&[1, 2, 3]);
        ring.push(&[4, 5, 6]);
        assert_eq!(ring.len(), 4);
        let mut out = [0; 4];
        let n = ring.pop_into(&mut out);
        assert_eq!(n, 4);
        assert_eq!(out, [3, 4, 5, 6]);
    }
}
