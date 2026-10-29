#![forbid(unsafe_code)]

//! Translator core abstractions: traits, configs, events.
//!
//! Mirrors the Go `translator_interface.go` + `types.go` contracts but
//! replaces callbacks with channel-style event streams.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// VB-CABLE virtual audio endpoint names and driver hardware IDs. These are
/// fixed by the external VB-CABLE driver and are shared by the audio and
/// windows-native crates, so they live here (a dependency-free crate) as the
/// single source of truth.
pub const WINDOWS_CABLE_A_INPUT_DEVICE: &str = "CABLE-A Input";
pub const WINDOWS_CABLE_A_OUTPUT_DEVICE: &str = "CABLE-A Output";
pub const WINDOWS_CABLE_B_INPUT_DEVICE: &str = "CABLE-B Input";
pub const WINDOWS_CABLE_B_OUTPUT_DEVICE: &str = "CABLE-B Output";
pub const WINDOWS_CABLE_A_DRIVER_HARDWARE_ID: &str = "VBAudioVACAWDM";
pub const WINDOWS_CABLE_B_DRIVER_HARDWARE_ID: &str = "VBAudioVACBWDM";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelType {
    Doubao,
    Qwen,
}

impl ModelType {
    pub fn public_alias(self) -> &'static str {
        match self {
            ModelType::Qwen => "模型一",
            ModelType::Doubao => "模型二",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TranslationMode {
    Microphone,
    Speaker,
    Bidirectional,
    #[serde(alias = "zh2target", alias = "ZH2Target")]
    Zh2Target,
    #[serde(alias = "source2zh", alias = "Source2ZH")]
    Source2Zh,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum VoiceCloneFrequency {
    #[default]
    Once,
    Always,
}

impl VoiceCloneFrequency {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Once => "once",
            Self::Always => "always",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GlossaryTerm {
    pub source: String,
    pub target: Option<String>,
    pub source_language: String,
    pub target_language: String,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionConfig {
    pub source_language: String,
    pub target_language: String,
    pub input_device: Option<String>,
    pub output_device: Option<String>,
    pub mode: TranslationMode,
    pub voice: Option<String>,
    pub voice_clone_frequency: Option<VoiceCloneFrequency>,
    pub source_language_recognition: bool,
    pub audio_enabled: bool,
    #[serde(default)]
    pub glossary: Vec<GlossaryTerm>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TranslatorEvent {
    SourceText {
        text: String,
        partial: bool,
    },
    TranslationText {
        text: String,
        partial: bool,
    },
    OutputAudio {
        pcm16: Vec<u8>,
    },
    /// macOS 播放层使用句尾边界；不发送给界面。
    #[cfg(target_os = "macos")]
    OutputAudioEnd,
    /// 上游确认会话结果已发送完毕，仅用于收尾，不发送给界面。
    SessionFinished,
    Status {
        message: String,
    },
    Error {
        message: String,
    },
}

#[derive(Debug, Error)]
pub enum TranslatorError {
    #[error("connection error: {0}")]
    Connection(String),
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("upstream closed normally")]
    NormalClose,
    #[error("连接未完成 WebSocket 关闭握手就已断开")]
    Disconnected,
    #[error("cancelled")]
    Cancelled,
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

pub type TranslatorResult<T> = Result<T, TranslatorError>;

/// 独立上行发送端，不能与下行读取共用阻塞锁。
#[async_trait]
pub trait AudioSender: Send {
    async fn send_audio(&mut self, pcm16_chunk: &[u8]) -> TranslatorResult<()>;
    /// 结束输入但保留连接，接收端继续读取最终结果。
    async fn finish_input(&mut self) -> TranslatorResult<()>;
}

/// Abstract translator client. Mirrors Go `TranslatorClient` interface.
#[async_trait]
pub trait TranslatorClient: Send + Sync {
    fn split_audio_sender(&mut self) -> TranslatorResult<Box<dyn AudioSender>>;
    async fn connect(&mut self) -> TranslatorResult<()>;
    async fn start_session(&mut self, config: SessionConfig) -> TranslatorResult<()>;
    async fn send_audio(&mut self, pcm16_chunk: &[u8]) -> TranslatorResult<()>;
    async fn recv_event(&mut self) -> TranslatorResult<TranslatorEvent>;
    /// 仅关闭 WebSocket。调用方须先完成输入及结果收尾。
    async fn close(&mut self) -> TranslatorResult<()>;
    /// 写入超时后释放连接，不再尝试写入结束消息。
    fn abort(&mut self);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_aliases_match_requested_model_order() {
        assert_eq!(ModelType::Qwen.public_alias(), "模型一");
        assert_eq!(ModelType::Doubao.public_alias(), "模型二");
    }

    #[test]
    fn voice_clone_frequency_serializes_provider_values() {
        assert_eq!(VoiceCloneFrequency::Once.as_str(), "once");
        assert_eq!(VoiceCloneFrequency::Always.as_str(), "always");
    }
}
