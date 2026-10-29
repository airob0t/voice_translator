#![forbid(unsafe_code)]

//! IPC command surface for the Tauri backend.

use serde::{Deserialize, Serialize};
use xingyi_audio::{
    list_input_devices as audio_list_input_devices,
    list_output_devices as audio_list_output_devices, AudioDevice,
};
#[cfg(any(target_os = "windows", test))]
use xingyi_audio::{
    WINDOWS_CABLE_A_DRIVER_HARDWARE_ID, WINDOWS_CABLE_A_INPUT_DEVICE,
    WINDOWS_CABLE_A_OUTPUT_DEVICE, WINDOWS_CABLE_B_DRIVER_HARDWARE_ID,
    WINDOWS_CABLE_B_INPUT_DEVICE, WINDOWS_CABLE_B_OUTPUT_DEVICE,
    WINDOWS_REQUIRED_VIRTUAL_CABLE_DRIVER_HARDWARE_IDS,
};
use xingyi_privacy::sanitize;
#[cfg(target_os = "windows")]
use xingyi_windows_native::list_pnp_audio_devices as windows_pnp_audio_devices;
#[cfg(any(target_os = "windows", test))]
use xingyi_windows_native::PnpAudioDevice as WindowsPnpAudioDevice;

#[cfg(target_os = "macos")]
use xingyi_macos_shm::{RingClient, ShmError};

use crate::{
    session::{SessionManager, SessionStartRequest},
    system_audio::{self, SystemAudioDefaultsSnapshot, SystemAudioDefaultsState},
};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DriverStatus {
    pub installed: bool,
    pub message: String,
}

#[tauri::command]
pub async fn list_input_devices() -> Result<Vec<AudioDevice>, String> {
    Ok(audio_list_input_devices())
}

#[tauri::command]
pub async fn list_output_devices() -> Result<Vec<AudioDevice>, String> {
    Ok(audio_list_output_devices())
}

#[tauri::command]
pub async fn start_session(
    app: tauri::AppHandle,
    manager: tauri::State<'_, SessionManager>,
    req: SessionStartRequest,
    on_event: tauri::ipc::Channel<serde_json::Value>,
) -> Result<(), String> {
    manager
        .start(app, req, on_event)
        .await
        .map_err(|e| sanitize(&e.to_string()).into_owned())
}

#[tauri::command]
pub async fn stop_session(manager: tauri::State<'_, SessionManager>) -> Result<(), String> {
    manager.stop().await;
    Ok(())
}

#[tauri::command]
pub async fn driver_status() -> Result<DriverStatus, String> {
    #[cfg(target_os = "macos")]
    {
        match RingClient::open_input() {
            Ok(_) => Ok(DriverStatus {
                installed: true,
                message: "已安装".into(),
            }),
            Err(err) => Ok(DriverStatus {
                installed: false,
                message: match err {
                    ShmError::NotAvailable(_) => "驱动未安装或共享内存未就绪".into(),
                    other => sanitize(&other.to_string()).into_owned(),
                },
            }),
        }
    }
    #[cfg(not(target_os = "macos"))]
    #[cfg(target_os = "windows")]
    {
        match windows_pnp_audio_devices() {
            Ok(devices) => Ok(windows_driver_status_from_pnp_devices(&devices)),
            Err(err) => Ok(DriverStatus {
                installed: false,
                message: sanitize(&format!("驱动状态检测失败：{err}")).into_owned(),
            }),
        }
    }

    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        Ok(DriverStatus {
            installed: false,
            message: "当前平台暂不支持虚拟音频驱动检测".into(),
        })
    }
}

#[tauri::command]
pub async fn configure_system_audio_translation(
    state: tauri::State<'_, SystemAudioDefaultsState>,
    configure_input: bool,
    configure_output: bool,
) -> Result<SystemAudioDefaultsSnapshot, String> {
    if state.is_tracked() {
        return Err("系统音频翻译已开启，请先关闭后再重新配置".into());
    }

    let snapshot =
        system_audio::configure_system_audio_translation(configure_input, configure_output)?;
    if let Err(err) = state.track_new(snapshot.clone()) {
        let _ = system_audio::restore_system_audio_defaults(&snapshot);
        return Err(err);
    }
    Ok(snapshot)
}

#[tauri::command]
pub async fn system_audio_restore_status(
    state: tauri::State<'_, SystemAudioDefaultsState>,
) -> Result<Option<SystemAudioDefaultsSnapshot>, String> {
    Ok(state.tracked_snapshot())
}

#[tauri::command]
pub async fn restore_system_audio_defaults(
    state: tauri::State<'_, SystemAudioDefaultsState>,
) -> Result<(), String> {
    state.restore_tracked()
}

#[cfg(any(target_os = "windows", test))]
fn windows_driver_status_from_pnp_devices(devices: &[WindowsPnpAudioDevice]) -> DriverStatus {
    let missing_driver_hardware_ids: Vec<&'static str> =
        WINDOWS_REQUIRED_VIRTUAL_CABLE_DRIVER_HARDWARE_IDS
            .iter()
            .copied()
            .filter(|required| {
                !devices
                    .iter()
                    .any(|device| windows_pnp_device_has_hardware_id(device, required))
            })
            .collect();

    if !missing_driver_hardware_ids.is_empty() {
        let missing = missing_driver_hardware_ids
            .iter()
            .map(|hardware_id| windows_driver_hardware_id_label(hardware_id))
            .collect::<Vec<_>>()
            .join("、");
        return DriverStatus {
            installed: false,
            message: format!("缺少 Windows 虚拟音频驱动：{missing}"),
        };
    }

    let missing_endpoints = windows_missing_pnp_audio_endpoints(devices);
    if !missing_endpoints.is_empty() {
        return DriverStatus {
            installed: false,
            message: format!(
                "驱动已安装，但音频设备未就绪，请重启 Windows 后再试。缺少：{}",
                missing_endpoints.join("、")
            ),
        };
    }

    DriverStatus {
        installed: true,
        message: "Windows 虚拟音频设备已就绪".into(),
    }
}

#[cfg(any(target_os = "windows", test))]
fn windows_driver_hardware_id_matches(actual: &str, required: &str) -> bool {
    actual.trim().eq_ignore_ascii_case(required.trim())
}

#[cfg(any(target_os = "windows", test))]
fn windows_driver_hardware_id_label(hardware_id: &str) -> &'static str {
    if windows_driver_hardware_id_matches(hardware_id, WINDOWS_CABLE_A_DRIVER_HARDWARE_ID) {
        "A 驱动"
    } else if windows_driver_hardware_id_matches(hardware_id, WINDOWS_CABLE_B_DRIVER_HARDWARE_ID) {
        "B 驱动"
    } else {
        "未知驱动"
    }
}

#[cfg(any(target_os = "windows", test))]
fn windows_missing_pnp_audio_endpoints(devices: &[WindowsPnpAudioDevice]) -> Vec<&'static str> {
    let mut missing = Vec::new();

    if !windows_has_pnp_audio_endpoint(
        devices,
        WINDOWS_CABLE_A_DRIVER_HARDWARE_ID,
        WindowsAudioEndpointDirection::Capture,
    ) {
        missing.push(WINDOWS_CABLE_A_OUTPUT_DEVICE);
    }
    if !windows_has_pnp_audio_endpoint(
        devices,
        WINDOWS_CABLE_B_DRIVER_HARDWARE_ID,
        WindowsAudioEndpointDirection::Capture,
    ) {
        missing.push(WINDOWS_CABLE_B_OUTPUT_DEVICE);
    }
    if !windows_has_pnp_audio_endpoint(
        devices,
        WINDOWS_CABLE_A_DRIVER_HARDWARE_ID,
        WindowsAudioEndpointDirection::Render,
    ) {
        missing.push(WINDOWS_CABLE_A_INPUT_DEVICE);
    }
    if !windows_has_pnp_audio_endpoint(
        devices,
        WINDOWS_CABLE_B_DRIVER_HARDWARE_ID,
        WindowsAudioEndpointDirection::Render,
    ) {
        missing.push(WINDOWS_CABLE_B_INPUT_DEVICE);
    }

    missing
}

#[cfg(any(target_os = "windows", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WindowsAudioEndpointDirection {
    Render,
    Capture,
}

#[cfg(any(target_os = "windows", test))]
fn windows_has_pnp_audio_endpoint(
    devices: &[WindowsPnpAudioDevice],
    parent_hardware_id: &str,
    direction: WindowsAudioEndpointDirection,
) -> bool {
    let Some(parent) = devices
        .iter()
        .find(|device| windows_pnp_device_has_hardware_id(device, parent_hardware_id))
    else {
        return false;
    };

    devices.iter().any(|device| {
        windows_pnp_device_class_is(device, "AudioEndpoint")
            && device
                .parent
                .as_deref()
                .is_some_and(|value| windows_device_id_matches(value, &parent.device_id))
            && windows_audio_endpoint_direction(device) == Some(direction)
    })
}

#[cfg(any(target_os = "windows", test))]
fn windows_pnp_device_has_hardware_id(device: &WindowsPnpAudioDevice, hardware_id: &str) -> bool {
    device
        .hardware_ids
        .iter()
        .any(|actual| windows_driver_hardware_id_matches(actual, hardware_id))
}

#[cfg(any(target_os = "windows", test))]
fn windows_pnp_device_class_is(device: &WindowsPnpAudioDevice, class_name: &str) -> bool {
    device
        .pnp_class
        .as_deref()
        .is_some_and(|actual| actual.eq_ignore_ascii_case(class_name))
}

#[cfg(any(target_os = "windows", test))]
fn windows_device_id_matches(actual: &str, expected: &str) -> bool {
    actual.trim().eq_ignore_ascii_case(expected.trim())
}

#[cfg(any(target_os = "windows", test))]
fn windows_audio_endpoint_direction(
    device: &WindowsPnpAudioDevice,
) -> Option<WindowsAudioEndpointDirection> {
    let device_id = device.device_id.to_ascii_uppercase();
    if device_id.contains(r"\{0.0.0.") {
        Some(WindowsAudioEndpointDirection::Render)
    } else if device_id.contains(r"\{0.0.1.") {
        Some(WindowsAudioEndpointDirection::Capture)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_driver_status_uses_pnp_parent_links_not_device_names() {
        let ready = windows_driver_status_from_pnp_devices(&[
            pnp_media("ROOT\\MEDIA\\0004", ["vbaudiovacawdm"]),
            pnp_media("ROOT\\MEDIA\\0005", ["VBAudioVACBWDM"]),
            pnp_endpoint(
                "SWD\\MMDEVAPI\\{0.0.1.00000000}.{A-CAPTURE}",
                "ROOT\\MEDIA\\0004",
            ),
            pnp_endpoint(
                "SWD\\MMDEVAPI\\{0.0.0.00000000}.{A-RENDER}",
                "ROOT\\MEDIA\\0004",
            ),
            pnp_endpoint(
                "SWD\\MMDEVAPI\\{0.0.1.00000000}.{B-CAPTURE}",
                "ROOT\\MEDIA\\0005",
            ),
            pnp_endpoint(
                "SWD\\MMDEVAPI\\{0.0.0.00000000}.{B-RENDER}",
                "ROOT\\MEDIA\\0005",
            ),
        ]);
        assert!(ready.installed);
        assert_eq!(ready.message, "Windows 虚拟音频设备已就绪");

        let missing_driver = windows_driver_status_from_pnp_devices(&[
            pnp_media("ROOT\\MEDIA\\0005", ["VBAudioVACBWDM"]),
            pnp_endpoint(
                "SWD\\MMDEVAPI\\{0.0.1.00000000}.{B-CAPTURE}",
                "ROOT\\MEDIA\\0005",
            ),
            pnp_endpoint(
                "SWD\\MMDEVAPI\\{0.0.0.00000000}.{B-RENDER}",
                "ROOT\\MEDIA\\0005",
            ),
        ]);
        assert!(!missing_driver.installed);
        assert!(missing_driver.message.contains("A 驱动"));

        let missing_endpoints = windows_driver_status_from_pnp_devices(&[
            pnp_media("ROOT\\MEDIA\\0004", ["VBAudioVACAWDM"]),
            pnp_media("ROOT\\MEDIA\\0005", ["VBAudioVACBWDM"]),
            pnp_endpoint(
                "SWD\\MMDEVAPI\\{0.0.1.00000000}.{A-CAPTURE}",
                "ROOT\\MEDIA\\0004",
            ),
            pnp_endpoint(
                "SWD\\MMDEVAPI\\{0.0.0.00000000}.{A-RENDER}",
                "ROOT\\MEDIA\\0004",
            ),
            pnp_endpoint(
                "SWD\\MMDEVAPI\\{0.0.1.00000000}.{WRONG-PARENT}",
                "ROOT\\MEDIA\\9999",
            ),
        ]);
        assert!(!missing_endpoints.installed);
        assert!(missing_endpoints.message.contains("驱动已安装"));
        assert!(missing_endpoints.message.contains("请重启 Windows"));
        assert!(missing_endpoints.message.contains("CABLE-B Output"));
        assert!(missing_endpoints.message.contains("CABLE-B Input"));
    }

    fn pnp_media<const N: usize>(
        device_id: &str,
        hardware_ids: [&str; N],
    ) -> WindowsPnpAudioDevice {
        WindowsPnpAudioDevice {
            device_id: device_id.into(),
            pnp_class: Some("MEDIA".into()),
            hardware_ids: hardware_ids.into_iter().map(Into::into).collect(),
            parent: Some("HTREE\\ROOT\\0".into()),
        }
    }

    fn pnp_endpoint(device_id: &str, parent: &str) -> WindowsPnpAudioDevice {
        WindowsPnpAudioDevice {
            device_id: device_id.into(),
            pnp_class: Some("AudioEndpoint".into()),
            hardware_ids: vec!["MMDEVAPI\\AudioEndpoints".into()],
            parent: Some(parent.into()),
        }
    }
}
