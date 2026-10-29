use coreaudio::audio_unit::{
    audio_format::LinearPcmFlags,
    macos_helpers,
    render_callback::{self, data},
    AudioUnit, SampleFormat, Scope, StreamFormat,
};
use coreaudio::sys::AudioDeviceID;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

use super::{is_virtual_device_name, AudioDevice, AudioError, AudioStreamFormat};

/// macOS output backend implemented directly against CoreAudio.
///
/// CPAL 0.15 filters `HostTrait::output_devices()` through
/// `supported_output_configs()`. On recent macOS/CoreAudio combinations that
/// probe can return `Invalid property value` for real output-only devices
/// (Bluetooth devices such as "酷炫黑", built-in speakers, HDMI displays),
/// causing them to disappear from the UI. This module enumerates CoreAudio
/// devices directly and binds a HAL output AudioUnit to the chosen device,
/// matching the old mpv/CoreAudio device behavior without shelling out.
pub struct CoreAudioOutputStream {
    audio_unit: AudioUnit,
    playing: bool,
    callback_frames: Arc<AtomicUsize>,
}

impl CoreAudioOutputStream {
    /// 已观察到的完整 HAL 回调最大帧数，供关闭设备前等待尾音。
    pub fn callback_frames(&self) -> Arc<AtomicUsize> {
        self.callback_frames.clone()
    }

    pub fn play(&mut self) -> Result<(), AudioError> {
        if self.playing {
            return Ok(());
        }
        self.audio_unit
            .start()
            .map_err(|e| AudioError::StreamPlay(e.to_string()))?;
        self.playing = true;
        Ok(())
    }
}

impl Drop for CoreAudioOutputStream {
    fn drop(&mut self) {
        if self.playing {
            let _ = self.audio_unit.stop();
        }
    }
}

pub fn list_output_devices() -> Vec<AudioDevice> {
    let Ok(devices) = physical_output_devices() else {
        return Vec::new();
    };
    devices
        .into_iter()
        .map(|device| AudioDevice {
            id: device.id.to_string(),
            name: device.name,
        })
        .collect()
}

pub fn default_output_format(device_name: Option<&str>) -> Result<AudioStreamFormat, AudioError> {
    let device = resolve_output_device(device_name)?;
    output_format_for_device(device.id)
}

pub fn build_output_stream<F>(
    device_name: Option<&str>,
    next_samples: F,
) -> Result<CoreAudioOutputStream, AudioError>
where
    F: FnMut(&mut [i16]) + Send + 'static,
{
    let format = default_output_format(device_name)?;
    build_output_stream_with_format(device_name, format, next_samples)
}

pub fn build_output_stream_with_format<F>(
    device_name: Option<&str>,
    format: AudioStreamFormat,
    mut next_samples: F,
) -> Result<CoreAudioOutputStream, AudioError>
where
    F: FnMut(&mut [i16]) + Send + 'static,
{
    let device = resolve_output_device(device_name)?;
    let mut audio_unit = macos_helpers::audio_unit_from_device_id(device.id, false)
        .map_err(|e| AudioError::StreamBuild(e.to_string()))?;

    let stream_format = StreamFormat {
        sample_rate: format.sample_rate as f64,
        sample_format: SampleFormat::F32,
        flags: LinearPcmFlags::IS_FLOAT | LinearPcmFlags::IS_PACKED,
        channels: format.channels as u32,
    };
    audio_unit
        .set_stream_format(stream_format, Scope::Input)
        .map_err(|e| AudioError::StreamBuild(e.to_string()))?;

    // 在启动前分配；大回调按片处理，不在实时线程 resize 或分配。
    let mut scratch = vec![0_i16; 4096];
    let callback_frames = Arc::new(AtomicUsize::new(0));
    let observed_frames = callback_frames.clone();
    type Args = render_callback::Args<data::Interleaved<f32>>;
    audio_unit
        .set_render_callback(move |args: Args| {
            let data = args.data;
            render_output(data.buffer, data.channels, &mut scratch, &observed_frames, &mut next_samples);
            Ok(())
        })
        .map_err(|e| AudioError::StreamBuild(e.to_string()))?;

    Ok(CoreAudioOutputStream {
        audio_unit,
        playing: false,
        callback_frames,
    })
}

fn render_output<F>(
    buffer: &mut [f32],
    channels: usize,
    scratch: &mut [i16],
    callback_frames: &AtomicUsize,
    next_samples: &mut F,
) where
    F: FnMut(&mut [i16]),
{
    if channels == 0 {
        buffer.fill(0.0);
        return;
    }
    // 必须在消费队列之前发布完整回调长度；4096 帧仅是内部暂存块大小。
    callback_frames.fetch_max(buffer.len() / channels, Ordering::Release);
    for block in buffer.chunks_mut(scratch.len() * channels) {
        let frames = block.len() / channels;
        next_samples(&mut scratch[..frames]);
        for (frame, sample) in block.chunks_mut(channels).zip(scratch[..frames].iter().copied()) {
            let value = (sample as f32 / i16::MAX as f32).clamp(-1.0, 1.0);
            frame.fill(value);
        }
    }
}

#[derive(Debug, Clone)]
struct CoreAudioDevice {
    id: AudioDeviceID,
    name: String,
}

fn physical_output_devices() -> Result<Vec<CoreAudioDevice>, AudioError> {
    let ids = macos_helpers::get_audio_device_ids()
        .map_err(|e| AudioError::DeviceConfig(e.to_string()))?;
    let mut devices = Vec::new();

    for id in ids {
        let supports_output =
            macos_helpers::get_audio_device_supports_scope(id, Scope::Output).unwrap_or(false);
        if !supports_output {
            continue;
        }
        let Ok(name) = macos_helpers::get_device_name(id) else {
            continue;
        };
        if is_virtual_device_name(&name) {
            continue;
        }
        devices.push(CoreAudioDevice { id, name });
    }

    Ok(devices)
}

fn resolve_output_device(device_name: Option<&str>) -> Result<CoreAudioDevice, AudioError> {
    if let Some(name) = device_name.filter(|name| !name.trim().is_empty()) {
        let devices = physical_output_devices()?;
        if let Some(device) = devices.into_iter().find(|device| device.name == name) {
            return Ok(device);
        }
        return Err(AudioError::DeviceNotFound(name.to_string()));
    }

    let id = macos_helpers::get_default_device_id(false)
        .ok_or_else(|| AudioError::DeviceNotFound("default".into()))?;
    let name =
        macos_helpers::get_device_name(id).map_err(|e| AudioError::DeviceConfig(e.to_string()))?;
    Ok(CoreAudioDevice { id, name })
}

fn output_format_for_device(device_id: AudioDeviceID) -> Result<AudioStreamFormat, AudioError> {
    let audio_unit = macos_helpers::audio_unit_from_device_id(device_id, false)
        .map_err(|e| AudioError::DeviceConfig(e.to_string()))?;
    let stream_format = audio_unit
        .output_stream_format()
        .map_err(|e| AudioError::DeviceConfig(e.to_string()))?;

    if stream_format.sample_rate <= 0.0 || stream_format.channels == 0 {
        return Err(AudioError::DeviceConfig(
            "CoreAudio output stream format is empty".into(),
        ));
    }

    Ok(AudioStreamFormat {
        sample_rate: stream_format.sample_rate.round() as u32,
        channels: stream_format
            .channels
            .try_into()
            .map_err(|_| AudioError::DeviceConfig("CoreAudio channel count overflow".into()))?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_callbacks_publish_the_full_period_before_consuming_audio() {
        for frames in [8192, 16384] {
            for channels in [1, 2] {
                let mut buffer = vec![0.0; frames * channels];
                let mut scratch = vec![0; 4096];
                let callback_frames = AtomicUsize::new(0);
                let mut supplied = 0;
                render_output(&mut buffer, channels, &mut scratch, &callback_frames, &mut |out| {
                    assert_eq!(callback_frames.load(Ordering::Acquire), frames);
                    assert!(out.len() <= 4096);
                    for sample in out {
                        *sample = supplied as i16;
                        supplied += 1;
                    }
                });
                assert_eq!(supplied, frames);
                for (index, frame) in buffer.chunks(channels).enumerate() {
                    let expected = index as f32 / i16::MAX as f32;
                    assert!(frame.iter().all(|sample| *sample == expected));
                }
            }
        }
    }
}
