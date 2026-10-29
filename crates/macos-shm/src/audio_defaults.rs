#![allow(unsafe_code)]

use std::{mem, ptr::null};

use coreaudio::{
    audio_unit::{macos_helpers, Scope},
    sys::{
        kAudioHardwareNoError, kAudioHardwarePropertyDefaultInputDevice,
        kAudioHardwarePropertyDefaultOutputDevice, kAudioObjectPropertyElementMaster,
        kAudioObjectPropertyScopeGlobal, kAudioObjectSystemObject, AudioDeviceID,
        AudioObjectGetPropertyData, AudioObjectPropertyAddress, AudioObjectSetPropertyData,
    },
};
use thiserror::Error;

const TRANSLATOR_AUDIO_DEVICE_PATTERNS: &[&str] = &["Translator Audio Device", "星译音频"];
const K_AUDIO_HARDWARE_PROPERTY_DEFAULT_SYSTEM_OUTPUT_DEVICE: u32 = four_char_code(*b"sOut");

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemAudioDevice {
    pub id: u32,
    pub name: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SystemAudioDefaults {
    pub input: Option<SystemAudioDevice>,
    pub output: Option<SystemAudioDevice>,
    pub system_output: Option<SystemAudioDevice>,
}

#[derive(Debug, Error)]
pub enum AudioDefaultsError {
    #[error("当前模式不需要系统音频翻译")]
    EmptyTarget,
    #[error("未找到可用的星译音频设备：{0}")]
    TranslatorDeviceNotFound(&'static str),
    #[error("读取 macOS 默认{slot}失败：OSStatus {status}")]
    ReadDefault { slot: &'static str, status: i32 },
    #[error("设置 macOS 默认{slot}失败：OSStatus {status}")]
    SetDefault { slot: &'static str, status: i32 },
    #[error(
        "原默认{slot}设备“{name}”已不存在，恢复系统默认音频设备失败。请手动修改要使用的设备。"
    )]
    OriginalDeviceMissing { slot: &'static str, name: String },
    #[error("读取 macOS 音频设备失败：{0}")]
    DeviceConfig(String),
}

pub fn configure_system_audio_translation(
    configure_input: bool,
    configure_output: bool,
) -> Result<SystemAudioDefaults, AudioDefaultsError> {
    if !configure_input && !configure_output {
        return Err(AudioDefaultsError::EmptyTarget);
    }

    let original = SystemAudioDefaults {
        input: if configure_input {
            default_device(kAudioHardwarePropertyDefaultInputDevice, "麦克风")?
        } else {
            None
        },
        output: if configure_output {
            default_device(kAudioHardwarePropertyDefaultOutputDevice, "扬声器")?
        } else {
            None
        },
        system_output: if configure_output {
            default_device(
                K_AUDIO_HARDWARE_PROPERTY_DEFAULT_SYSTEM_OUTPUT_DEVICE,
                "系统提示音输出",
            )?
        } else {
            None
        },
    };

    if let Err(err) = apply_system_audio_translation(configure_input, configure_output) {
        let _ = restore_system_audio_defaults(&original);
        return Err(err);
    }

    Ok(original)
}

pub fn restore_system_audio_defaults(
    defaults: &SystemAudioDefaults,
) -> Result<(), AudioDefaultsError> {
    if let Some(device) = &defaults.input {
        ensure_original_device_exists(device, "麦克风")?;
    }
    if let Some(device) = &defaults.output {
        ensure_original_device_exists(device, "扬声器")?;
    }
    if let Some(device) = &defaults.system_output {
        ensure_original_device_exists(device, "系统提示音输出")?;
    }

    if let Some(device) = &defaults.input {
        set_default_device(
            kAudioHardwarePropertyDefaultInputDevice,
            "麦克风",
            device.id,
        )?;
    }
    if let Some(device) = &defaults.output {
        set_default_device(
            kAudioHardwarePropertyDefaultOutputDevice,
            "扬声器",
            device.id,
        )?;
    }
    if let Some(device) = &defaults.system_output {
        set_default_device(
            K_AUDIO_HARDWARE_PROPERTY_DEFAULT_SYSTEM_OUTPUT_DEVICE,
            "系统提示音输出",
            device.id,
        )?;
    }
    Ok(())
}

fn ensure_original_device_exists(
    device: &SystemAudioDevice,
    slot: &'static str,
) -> Result<(), AudioDefaultsError> {
    let ids = macos_helpers::get_audio_device_ids()
        .map_err(|err| AudioDefaultsError::DeviceConfig(err.to_string()))?;
    if ids.contains(&device.id) {
        Ok(())
    } else {
        Err(AudioDefaultsError::OriginalDeviceMissing {
            slot,
            name: device.name.clone(),
        })
    }
}

fn apply_system_audio_translation(
    configure_input: bool,
    configure_output: bool,
) -> Result<(), AudioDefaultsError> {
    if configure_input {
        let device = translator_audio_device(Scope::Input, "麦克风")?;
        set_default_device(
            kAudioHardwarePropertyDefaultInputDevice,
            "麦克风",
            device.id,
        )?;
    }

    if configure_output {
        let device = translator_audio_device(Scope::Output, "扬声器")?;
        set_default_device(
            kAudioHardwarePropertyDefaultOutputDevice,
            "扬声器",
            device.id,
        )?;
        if let Err(err) = set_default_device(
            K_AUDIO_HARDWARE_PROPERTY_DEFAULT_SYSTEM_OUTPUT_DEVICE,
            "系统提示音输出",
            device.id,
        ) {
            tracing::warn!(error = %err, "failed to set macOS system output device");
        }
    }

    Ok(())
}

fn translator_audio_device(
    scope: Scope,
    slot: &'static str,
) -> Result<SystemAudioDevice, AudioDefaultsError> {
    for id in macos_helpers::get_audio_device_ids()
        .map_err(|err| AudioDefaultsError::DeviceConfig(err.to_string()))?
    {
        let Ok(name) = macos_helpers::get_device_name(id) else {
            continue;
        };
        if !is_translator_audio_device_name(&name) {
            continue;
        }
        let supports_scope =
            macos_helpers::get_audio_device_supports_scope(id, scope).unwrap_or(false);
        if supports_scope {
            return Ok(SystemAudioDevice { id, name });
        }
    }

    Err(AudioDefaultsError::TranslatorDeviceNotFound(slot))
}

fn default_device(
    selector: u32,
    slot: &'static str,
) -> Result<Option<SystemAudioDevice>, AudioDefaultsError> {
    let mut device_id: AudioDeviceID = 0;
    let mut data_size = mem::size_of::<AudioDeviceID>() as u32;
    let property_address = AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMaster,
    };
    let status = unsafe {
        AudioObjectGetPropertyData(
            kAudioObjectSystemObject,
            &property_address as *const _,
            0,
            null(),
            &mut data_size as *mut _,
            &mut device_id as *mut _ as *mut _,
        )
    };
    if status != kAudioHardwareNoError as i32 {
        return Err(AudioDefaultsError::ReadDefault { slot, status });
    }
    if device_id == 0 {
        return Ok(None);
    }

    match macos_helpers::get_device_name(device_id) {
        Ok(name) => Ok(Some(SystemAudioDevice {
            id: device_id,
            name,
        })),
        Err(err) => {
            tracing::warn!(device_id, error = %err, "failed to read macOS audio device name");
            Ok(Some(SystemAudioDevice {
                id: device_id,
                name: format!("设备 {device_id}"),
            }))
        }
    }
}

fn set_default_device(
    selector: u32,
    slot: &'static str,
    device_id: u32,
) -> Result<(), AudioDefaultsError> {
    let property_address = AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMaster,
    };
    let data_size = mem::size_of::<AudioDeviceID>() as u32;
    let status = unsafe {
        AudioObjectSetPropertyData(
            kAudioObjectSystemObject,
            &property_address as *const _,
            0,
            null(),
            data_size,
            &device_id as *const _ as *mut _,
        )
    };
    if status != kAudioHardwareNoError as i32 {
        return Err(AudioDefaultsError::SetDefault { slot, status });
    }

    Ok(())
}

fn is_translator_audio_device_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    TRANSLATOR_AUDIO_DEVICE_PATTERNS
        .iter()
        .any(|pattern| lower.contains(&pattern.to_ascii_lowercase()))
}

const fn four_char_code(code: [u8; 4]) -> u32 {
    ((code[0] as u32) << 24) | ((code[1] as u32) << 16) | ((code[2] as u32) << 8) | code[3] as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_output_selector_matches_coreaudio_fourcc() {
        assert_eq!(
            K_AUDIO_HARDWARE_PROPERTY_DEFAULT_SYSTEM_OUTPUT_DEVICE,
            0x734f_7574
        );
    }

    #[test]
    fn translator_device_name_matches_driver_and_localized_names() {
        assert!(is_translator_audio_device_name("Translator Audio Device"));
        assert!(is_translator_audio_device_name("星译音频"));
        assert!(!is_translator_audio_device_name("Built-in Output"));
    }
}
