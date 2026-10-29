#![cfg_attr(not(target_os = "macos"), forbid(unsafe_code))]

//! macOS HAL shared-memory bridge. The Darwin implementation lives in `shm.rs`;
//! non-Darwin targets expose a no-op API so the workspace builds everywhere.

#[cfg(target_os = "macos")]
mod audio_defaults;
#[cfg(target_os = "macos")]
mod shm;

#[cfg(target_os = "macos")]
pub use audio_defaults::*;
#[cfg(target_os = "macos")]
pub use shm::*;

#[cfg(not(target_os = "macos"))]
mod non_macos {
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

    #[derive(Debug, thiserror::Error)]
    pub enum AudioDefaultsError {
        #[error("系统音频翻译目前仅支持 macOS")]
        UnsupportedPlatform,
    }

    #[derive(Debug, thiserror::Error)]
    pub enum ShmError {
        #[error("shared memory not available on this platform")]
        NotAvailable,
    }

    pub const TRANSLATOR_AUDIO_MAGIC: u32 = 0x5441_5544;
    pub const TRANSLATOR_AUDIO_VERSION: u32 = 5;
    pub const RING_BUFFER_FRAMES: u32 = 16_384;
    pub const CHANNELS: u32 = 1;
    pub const SAMPLE_RATE_HZ: u32 = 16_000;
    pub const FRAME_SIZE_BYTES: usize = 2;
    pub const SHM_INPUT_NAME: &str = "/translatoraudio_input_shm";
    pub const SHM_OUTPUT_NAME: &str = "/translatoraudio_output_shm";

    pub struct RingClient;
    impl RingClient {
        pub fn open_input() -> Result<Self, ShmError> {
            Err(ShmError::NotAvailable)
        }
        pub fn open_output() -> Result<Self, ShmError> {
            Err(ShmError::NotAvailable)
        }
        pub fn sample_rate(&self) -> u32 {
            SAMPLE_RATE_HZ
        }
        pub fn write_frames(&mut self, _samples: &[i16]) -> Result<u32, ShmError> {
            Err(ShmError::NotAvailable)
        }
        pub fn read_frames(&mut self, _samples: &mut [i16]) -> Result<u32, ShmError> {
            Err(ShmError::NotAvailable)
        }
    }

    pub fn configure_system_audio_translation(
        _configure_input: bool,
        _configure_output: bool,
    ) -> Result<SystemAudioDefaults, AudioDefaultsError> {
        Err(AudioDefaultsError::UnsupportedPlatform)
    }

    pub fn restore_system_audio_defaults(
        _defaults: &SystemAudioDefaults,
    ) -> Result<(), AudioDefaultsError> {
        Err(AudioDefaultsError::UnsupportedPlatform)
    }
}

#[cfg(not(target_os = "macos"))]
pub use non_macos::*;
