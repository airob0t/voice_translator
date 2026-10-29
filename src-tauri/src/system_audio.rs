#![forbid(unsafe_code)]

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::{fs, path::PathBuf};

const SYSTEM_AUDIO_DEFAULTS_FILE: &str = "system-audio-defaults.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemAudioDeviceSnapshot {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemAudioRoleDefaultsSnapshot {
    #[serde(default)]
    pub console: Option<SystemAudioDeviceSnapshot>,
    #[serde(default)]
    pub multimedia: Option<SystemAudioDeviceSnapshot>,
    #[serde(default)]
    pub communications: Option<SystemAudioDeviceSnapshot>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemAudioDefaultsSnapshot {
    #[serde(default)]
    pub input: Option<SystemAudioDeviceSnapshot>,
    #[serde(default)]
    pub output: Option<SystemAudioDeviceSnapshot>,
    #[serde(default)]
    pub system_output: Option<SystemAudioDeviceSnapshot>,
    #[serde(default)]
    pub input_roles: Option<SystemAudioRoleDefaultsSnapshot>,
    #[serde(default)]
    pub output_roles: Option<SystemAudioRoleDefaultsSnapshot>,
}

pub struct SystemAudioDefaultsState {
    tracked: Mutex<Option<SystemAudioDefaultsSnapshot>>,
}

impl Default for SystemAudioDefaultsState {
    fn default() -> Self {
        let tracked = match load_persisted_snapshot() {
            Ok(snapshot) => snapshot,
            Err(err) => {
                tracing::warn!(error = %err, "failed to load persisted system audio defaults");
                None
            }
        };
        Self {
            tracked: Mutex::new(tracked),
        }
    }
}

impl SystemAudioDefaultsState {
    pub fn is_tracked(&self) -> bool {
        self.tracked.lock().is_some()
    }

    pub fn tracked_snapshot(&self) -> Option<SystemAudioDefaultsSnapshot> {
        self.tracked.lock().clone()
    }

    pub fn track_new(&self, snapshot: SystemAudioDefaultsSnapshot) -> Result<(), String> {
        let mut tracked = self.tracked.lock();
        if tracked.is_some() {
            return Err("系统音频翻译已开启，请先关闭后再重新配置".into());
        }
        persist_snapshot(&snapshot)?;
        *tracked = Some(snapshot);
        Ok(())
    }

    pub fn clear_if_tracked(&self, snapshot: &SystemAudioDefaultsSnapshot) -> Result<(), String> {
        let mut tracked = self.tracked.lock();
        if tracked.as_ref() == Some(snapshot) {
            clear_persisted_snapshot()?;
            *tracked = None;
        }
        Ok(())
    }

    pub fn restore_tracked(&self) -> Result<(), String> {
        let Some(snapshot) = self.tracked.lock().take() else {
            return Ok(());
        };

        match restore_system_audio_defaults(&snapshot) {
            Ok(()) => match clear_persisted_snapshot() {
                Ok(()) => Ok(()),
                Err(err) => {
                    *self.tracked.lock() = Some(snapshot);
                    Err(err)
                }
            },
            Err(err) => {
                *self.tracked.lock() = Some(snapshot);
                Err(err)
            }
        }
    }
}

fn persist_snapshot(snapshot: &SystemAudioDefaultsSnapshot) -> Result<(), String> {
    let path = persistence_file()?;
    let Some(parent) = path.parent() else {
        return Err("无法确定系统音频恢复记录目录".into());
    };
    fs::create_dir_all(parent).map_err(sanitize_err)?;
    let data = serde_json::to_vec_pretty(snapshot).map_err(sanitize_err)?;
    fs::write(path, data).map_err(sanitize_err)
}

fn load_persisted_snapshot() -> Result<Option<SystemAudioDefaultsSnapshot>, String> {
    let path = persistence_file()?;
    let data = match fs::read(path) {
        Ok(data) => data,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(sanitize_err(err)),
    };
    serde_json::from_slice(&data)
        .map(Some)
        .map_err(sanitize_err)
}

fn clear_persisted_snapshot() -> Result<(), String> {
    match fs::remove_file(persistence_file()?) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(sanitize_err(err)),
    }
}

fn persistence_file() -> Result<PathBuf, String> {
    Ok(config_dir_path()?.join(SYSTEM_AUDIO_DEFAULTS_FILE))
}

#[cfg(not(test))]
fn config_dir_path() -> Result<PathBuf, String> {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .ok_or_else(|| "获取用户目录失败".to_string())?;
    Ok(PathBuf::from(home).join(".xingyi"))
}

#[cfg(test)]
fn config_dir_path() -> Result<PathBuf, String> {
    let thread_id = format!("{:?}", std::thread::current().id())
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
        .collect::<String>();
    Ok(std::env::temp_dir()
        .join("xingyi-system-audio-test-home")
        .join(format!("{}-{thread_id}", std::process::id())))
}

pub fn configure_system_audio_translation(
    configure_input: bool,
    configure_output: bool,
) -> Result<SystemAudioDefaultsSnapshot, String> {
    #[cfg(target_os = "macos")]
    {
        xingyi_macos_shm::configure_system_audio_translation(configure_input, configure_output)
            .map(SystemAudioDefaultsSnapshot::from)
            .map_err(sanitize_err)
    }

    #[cfg(target_os = "windows")]
    {
        xingyi_windows_native::configure_system_audio_translation(configure_input, configure_output)
            .map(SystemAudioDefaultsSnapshot::from)
            .map_err(sanitize_err)
    }

    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        let _ = (configure_input, configure_output);
        Err("系统音频翻译目前仅支持 macOS 和 Windows".into())
    }
}

pub fn restore_system_audio_defaults(defaults: &SystemAudioDefaultsSnapshot) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        xingyi_macos_shm::restore_system_audio_defaults(&to_macos_audio_defaults(defaults)?)
            .map_err(sanitize_err)
    }

    #[cfg(target_os = "windows")]
    {
        xingyi_windows_native::restore_system_audio_defaults(&to_windows_audio_defaults(defaults))
            .map_err(sanitize_err)
    }

    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        let _ = defaults;
        Err("系统音频翻译目前仅支持 macOS 和 Windows".into())
    }
}

#[cfg(target_os = "macos")]
impl From<xingyi_macos_shm::SystemAudioDevice> for SystemAudioDeviceSnapshot {
    fn from(value: xingyi_macos_shm::SystemAudioDevice) -> Self {
        Self {
            id: value.id.to_string(),
            name: value.name,
        }
    }
}

#[cfg(target_os = "macos")]
impl From<xingyi_macos_shm::SystemAudioDefaults> for SystemAudioDefaultsSnapshot {
    fn from(value: xingyi_macos_shm::SystemAudioDefaults) -> Self {
        Self {
            input: value.input.map(SystemAudioDeviceSnapshot::from),
            output: value.output.map(SystemAudioDeviceSnapshot::from),
            system_output: value.system_output.map(SystemAudioDeviceSnapshot::from),
            input_roles: None,
            output_roles: None,
        }
    }
}

#[cfg(target_os = "macos")]
fn to_macos_audio_defaults(
    value: &SystemAudioDefaultsSnapshot,
) -> Result<xingyi_macos_shm::SystemAudioDefaults, String> {
    Ok(xingyi_macos_shm::SystemAudioDefaults {
        input: value
            .input
            .as_ref()
            .map(to_macos_audio_device)
            .transpose()?,
        output: value
            .output
            .as_ref()
            .map(to_macos_audio_device)
            .transpose()?,
        system_output: value
            .system_output
            .as_ref()
            .map(to_macos_audio_device)
            .transpose()?,
    })
}

#[cfg(target_os = "macos")]
fn to_macos_audio_device(
    value: &SystemAudioDeviceSnapshot,
) -> Result<xingyi_macos_shm::SystemAudioDevice, String> {
    let id = value
        .id
        .parse::<u32>()
        .map_err(|_| format!("无效的 macOS 音频设备 ID：{}", value.id))?;
    Ok(xingyi_macos_shm::SystemAudioDevice {
        id,
        name: value.name.clone(),
    })
}

#[cfg(target_os = "windows")]
impl From<xingyi_windows_native::SystemAudioDevice> for SystemAudioDeviceSnapshot {
    fn from(value: xingyi_windows_native::SystemAudioDevice) -> Self {
        Self {
            id: value.id,
            name: value.name,
        }
    }
}

#[cfg(target_os = "windows")]
impl From<xingyi_windows_native::SystemAudioRoleDefaults> for SystemAudioRoleDefaultsSnapshot {
    fn from(value: xingyi_windows_native::SystemAudioRoleDefaults) -> Self {
        Self {
            console: value.console.map(SystemAudioDeviceSnapshot::from),
            multimedia: value.multimedia.map(SystemAudioDeviceSnapshot::from),
            communications: value.communications.map(SystemAudioDeviceSnapshot::from),
        }
    }
}

#[cfg(target_os = "windows")]
impl From<xingyi_windows_native::SystemAudioDefaults> for SystemAudioDefaultsSnapshot {
    fn from(value: xingyi_windows_native::SystemAudioDefaults) -> Self {
        Self {
            input: value
                .input
                .as_ref()
                .and_then(|roles| roles.multimedia.clone())
                .map(SystemAudioDeviceSnapshot::from),
            output: value
                .output
                .as_ref()
                .and_then(|roles| roles.multimedia.clone())
                .map(SystemAudioDeviceSnapshot::from),
            system_output: None,
            input_roles: value.input.map(SystemAudioRoleDefaultsSnapshot::from),
            output_roles: value.output.map(SystemAudioRoleDefaultsSnapshot::from),
        }
    }
}

#[cfg(target_os = "windows")]
fn to_windows_audio_defaults(
    value: &SystemAudioDefaultsSnapshot,
) -> xingyi_windows_native::SystemAudioDefaults {
    xingyi_windows_native::SystemAudioDefaults {
        input: value
            .input_roles
            .clone()
            .map(to_windows_audio_role_defaults)
            .or_else(|| {
                value
                    .input
                    .clone()
                    .map(to_windows_audio_defaults_for_all_roles)
            }),
        output: value
            .output_roles
            .clone()
            .map(to_windows_audio_role_defaults)
            .or_else(|| {
                value
                    .output
                    .clone()
                    .map(to_windows_audio_defaults_for_all_roles)
            }),
    }
}

#[cfg(target_os = "windows")]
fn to_windows_audio_role_defaults(
    value: SystemAudioRoleDefaultsSnapshot,
) -> xingyi_windows_native::SystemAudioRoleDefaults {
    xingyi_windows_native::SystemAudioRoleDefaults {
        console: value.console.map(to_windows_audio_device),
        multimedia: value.multimedia.map(to_windows_audio_device),
        communications: value.communications.map(to_windows_audio_device),
    }
}

#[cfg(target_os = "windows")]
fn to_windows_audio_defaults_for_all_roles(
    value: SystemAudioDeviceSnapshot,
) -> xingyi_windows_native::SystemAudioRoleDefaults {
    let device = to_windows_audio_device(value);
    xingyi_windows_native::SystemAudioRoleDefaults {
        console: Some(device.clone()),
        multimedia: Some(device.clone()),
        communications: Some(device),
    }
}

#[cfg(target_os = "windows")]
fn to_windows_audio_device(
    value: SystemAudioDeviceSnapshot,
) -> xingyi_windows_native::SystemAudioDevice {
    xingyi_windows_native::SystemAudioDevice {
        id: value.id,
        name: value.name,
    }
}

fn sanitize_err(err: impl ToString) -> String {
    xingyi_privacy::sanitize(&err.to_string()).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_snapshot() -> SystemAudioDefaultsSnapshot {
        SystemAudioDefaultsSnapshot {
            input: Some(SystemAudioDeviceSnapshot {
                id: "input-1".into(),
                name: "Original Input".into(),
            }),
            output: Some(SystemAudioDeviceSnapshot {
                id: "output-1".into(),
                name: "Original Output".into(),
            }),
            system_output: None,
            input_roles: None,
            output_roles: None,
        }
    }

    fn clean_test_config_dir() {
        let _ = fs::remove_dir_all(config_dir_path().expect("test config dir"));
    }

    #[test]
    fn tracked_snapshot_is_persisted_and_loaded_by_new_state() {
        clean_test_config_dir();
        let snapshot = test_snapshot();
        let state = SystemAudioDefaultsState::default();

        state.track_new(snapshot.clone()).unwrap();
        assert_eq!(state.tracked_snapshot(), Some(snapshot.clone()));

        let reloaded = SystemAudioDefaultsState::default();
        assert_eq!(reloaded.tracked_snapshot(), Some(snapshot));

        clean_test_config_dir();
    }

    #[test]
    fn clearing_tracked_snapshot_removes_persisted_record() {
        clean_test_config_dir();
        let snapshot = test_snapshot();
        let state = SystemAudioDefaultsState::default();

        state.track_new(snapshot.clone()).unwrap();
        state.clear_if_tracked(&snapshot).unwrap();
        assert_eq!(state.tracked_snapshot(), None);
        assert_eq!(load_persisted_snapshot().unwrap(), None);

        clean_test_config_dir();
    }
}
