#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::Arc;
use tauri::ipc::Channel;
use tokio::{sync::Mutex, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use xingyi_core::{
    GlossaryTerm, ModelType, SessionConfig, TranslationMode, TranslatorClient, TranslatorEvent,
    VoiceCloneFrequency,
};
use xingyi_doubao::{client::DoubaoConfig, DoubaoClient};
use xingyi_privacy::sanitize;
use xingyi_qwen::{QwenClient, DEFAULT_MODEL};

mod bidirectional;
mod microphone;
mod runtime;
mod source2zh;
mod speaker;
mod zh2target;

const MAX_GLOSSARY_TERMS: usize = 200;
const MAX_GLOSSARY_TERM_CHARS: usize = 128;
const MAX_GLOSSARY_NOTE_CHARS: usize = 512;
const SESSION_STOP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GlossaryTermInput {
    pub source: String,
    pub target: Option<String>,
    pub source_language: Option<String>,
    pub target_language: Option<String>,
    pub note: Option<String>,
    pub enabled: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionStartRequest {
    pub source_language: String,
    pub target_language: String,
    pub input_device: Option<String>,
    pub output_device: Option<String>,
    pub mode: TranslationMode,
    pub voice_clone_frequency: Option<VoiceCloneFrequency>,
    #[serde(default)]
    pub source_language_recognition: bool,
    pub audio_enabled: bool,
    pub model: ModelType,
    #[serde(default)]
    pub qwen_api_key: String,
    #[serde(default)]
    pub qwen_model: String,
    #[serde(default)]
    pub app_id: String,
    #[serde(default)]
    pub doubao_app_key: String,
    #[serde(default)]
    pub glossary: Vec<GlossaryTermInput>,
}

#[derive(Clone)]
pub(crate) struct SessionContext {
    req: SessionStartRequest,
    token: CancellationToken,
    stop_requested: CancellationToken,
    failure: Arc<parking_lot::Mutex<Option<String>>>,
    events: Channel<serde_json::Value>,
}

impl SessionContext {
    fn new(
        req: SessionStartRequest,
        token: CancellationToken,
        events: Channel<serde_json::Value>,
    ) -> Self {
        Self {
            req,
            token: CancellationToken::new(),
            stop_requested: token,
            failure: Arc::new(parking_lot::Mutex::new(None)),
            events,
        }
    }

    pub(crate) fn req(&self) -> &SessionStartRequest {
        &self.req
    }

    pub(crate) async fn status(&self, message: impl Into<String>) {
        self.emit(TranslatorEvent::Status {
            message: message.into(),
        })
        .await;
    }

    pub(crate) async fn emit(&self, event: TranslatorEvent) {
        let event = sanitize_event(event);
        let Ok(payload) = serde_json::to_value(event) else {
            return;
        };
        let _ = self.events.send(payload);
    }

    /// 故障原因先保存，再通知两条通道中止；用户停止使用独立令牌。
    pub(crate) async fn fail(&self, message: String) {
        let first = {
            let mut failure = self.failure.lock();
            if failure.is_none() {
                *failure = Some(message.clone());
                true
            } else {
                false
            }
        };
        self.token.cancel();
        if first {
            self.emit(TranslatorEvent::Error { message }).await;
        } else {
            tracing::warn!(error = %sanitize(&message), "会话中止时的附加错误");
        }
    }

    pub(crate) fn protocol_label(&self) -> &'static str {
        self.req.model.public_alias()
    }
}

pub(crate) fn effective_language_pair(req: &SessionStartRequest) -> (String, String) {
    let mother_language = language_or(&req.source_language, "zh");
    let foreign_language = language_or(&req.target_language, "en");
    match req.mode {
        TranslationMode::Speaker | TranslationMode::Source2Zh => {
            (foreign_language, mother_language)
        }
        TranslationMode::Microphone
        | TranslationMode::Bidirectional
        | TranslationMode::Zh2Target => (mother_language, foreign_language),
    }
}

pub(crate) fn qwen_speaker_language_pair(req: &SessionStartRequest) -> (String, String) {
    let (source, target) = effective_language_pair(req);
    if req.mode == TranslationMode::Bidirectional {
        (target, source)
    } else {
        (source, target)
    }
}

fn language_or(value: &str, default: &str) -> String {
    if value.trim().is_empty() {
        default.to_string()
    } else {
        value.to_string()
    }
}

fn sanitize_event(event: TranslatorEvent) -> TranslatorEvent {
    match event {
        TranslatorEvent::Status { message } => TranslatorEvent::Status {
            message: sanitize(&message).into_owned(),
        },
        TranslatorEvent::Error { message } => TranslatorEvent::Error {
            message: sanitize(&message).into_owned(),
        },
        other => other,
    }
}

fn session_config_for(req: &SessionStartRequest, source: &str, target: &str) -> SessionConfig {
    SessionConfig {
        source_language: source.to_string(),
        target_language: target.to_string(),
        input_device: req.input_device.clone(),
        output_device: req.output_device.clone(),
        mode: req.mode,
        voice: None,
        voice_clone_frequency: if req.model == ModelType::Qwen {
            req.voice_clone_frequency
        } else {
            None
        },
        source_language_recognition: req.model == ModelType::Qwen
            && req.source_language_recognition,
        // All five GUI modes are speech-to-speech routes. The UI currently has
        // no text-only toggle, so force upstream audio output for both providers.
        audio_enabled: true,
        glossary: effective_glossary_for(req, source, target),
    }
}

fn effective_glossary_for(
    req: &SessionStartRequest,
    source: &str,
    target: &str,
) -> Vec<GlossaryTerm> {
    let default_source = language_or(&req.source_language, "zh");
    let default_target = language_or(&req.target_language, "en");
    let mut seen = HashSet::new();
    let mut terms = Vec::new();

    for input in req.glossary.iter().rev() {
        if input.enabled == Some(false) {
            continue;
        }

        let Some(source_text) = trim_limited_required(&input.source, MAX_GLOSSARY_TERM_CHARS)
        else {
            continue;
        };

        let source_language =
            normalized_glossary_language(input.source_language.as_deref(), &default_source);
        let target_language =
            normalized_glossary_language(input.target_language.as_deref(), &default_target);

        let key = match req.model {
            ModelType::Doubao => {
                if source_language != source || target_language != target {
                    continue;
                }
                GlossaryDedupeKey::Doubao {
                    source_language: source_language.clone(),
                    target_language: target_language.clone(),
                    source: source_text.clone(),
                }
            }
            ModelType::Qwen => {
                if source_language != source || target_language != target {
                    continue;
                }
                GlossaryDedupeKey::Qwen {
                    source_language: source_language.clone(),
                    target_language: target_language.clone(),
                    source: source_text.clone(),
                }
            }
        };

        if !seen.insert(key) {
            continue;
        }

        terms.push(GlossaryTerm {
            source: source_text,
            target: input
                .target
                .as_deref()
                .and_then(|value| trim_limited_optional(value, MAX_GLOSSARY_TERM_CHARS)),
            source_language,
            target_language,
            note: input
                .note
                .as_deref()
                .and_then(|value| trim_limited_optional(value, MAX_GLOSSARY_NOTE_CHARS)),
        });

        if terms.len() >= MAX_GLOSSARY_TERMS {
            break;
        }
    }

    terms.reverse();
    terms
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum GlossaryDedupeKey {
    Doubao {
        source_language: String,
        target_language: String,
        source: String,
    },
    Qwen {
        source_language: String,
        target_language: String,
        source: String,
    },
}

fn normalized_glossary_language(value: Option<&str>, default: &str) -> String {
    value
        .map(|value| language_or(value, default))
        .unwrap_or_else(|| default.to_string())
}

fn trim_limited_required(value: &str, max_chars: usize) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.chars().count() > max_chars {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn trim_limited_optional(value: &str, max_chars: usize) -> Option<String> {
    trim_limited_required(value, max_chars)
}

fn make_client(ctx: &SessionContext) -> Box<dyn TranslatorClient> {
    match ctx.req.model {
        ModelType::Doubao => Box::new(DoubaoClient::new(DoubaoConfig {
            app_id: ctx.req.app_id.clone(),
            app_key: ctx.req.doubao_app_key.clone(),
            ..DoubaoConfig::default()
        })),
        ModelType::Qwen => Box::new(QwenClient::new(
            xingyi_qwen::DEFAULT_HOST,
            xingyi_qwen::DEFAULT_ENDPOINT,
            ctx.req.qwen_api_key.clone(),
            if ctx.req.qwen_model.trim().is_empty() {
                DEFAULT_MODEL
            } else {
                ctx.req.qwen_model.trim()
            },
        )),
    }
}

struct ActiveSession {
    token: CancellationToken,
    task: JoinHandle<()>,
}

impl ActiveSession {
    async fn cancel_and_wait(self) {
        self.token.cancel();
        let mut task = self.task;
        if tokio::time::timeout(SESSION_STOP_TIMEOUT, &mut task)
            .await
            .is_err()
        {
            tracing::warn!("翻译会话后台收尾超过 3 秒，已强制释放旧连接");
            task.abort();
            let _ = task.await;
        }
    }
}

#[derive(Default)]
pub struct SessionManager {
    inner: Arc<Mutex<Option<ActiveSession>>>,
}

impl SessionManager {
    pub async fn start(
        &self,
        _app: tauri::AppHandle,
        req: SessionStartRequest,
        on_event: Channel<serde_json::Value>,
    ) -> Result<(), anyhow::Error> {
        validate_devices(&req)?;
        validate_languages(&req)?;
        validate_provider_config(&req)?;

        self.replace_active_with(move |token| {
            let ctx = SessionContext::new(req, token, on_event);
            tokio::spawn(async move {
                let result = route(ctx.clone()).await;
                if let Err(err) = result {
                    tracing::warn!(error = %sanitize(&format!("{err:#}")), "session ended with error");
                } else if !ctx.token.is_cancelled() {
                    // 界面据此恢复系统音频路由，必须等双向的两条通道都完成收尾。
                    ctx.status("已停止").await;
                }
            })
        })
        .await;

        Ok(())
    }

    async fn replace_active_with(
        &self,
        make_task: impl FnOnce(CancellationToken) -> JoinHandle<()>,
    ) {
        let mut active = self.inner.lock().await;
        if let Some(active) = active.take() {
            active.cancel_and_wait().await;
        }

        let token = CancellationToken::new();
        let task = make_task(token.clone());
        *active = Some(ActiveSession { token, task });
    }

    pub async fn stop(&self) {
        let mut current = self.inner.lock().await;
        if let Some(active) = current.take() {
            active.cancel_and_wait().await;
        }
    }
}

fn validate_devices(req: &SessionStartRequest) -> Result<(), anyhow::Error> {
    if requires_input(req.mode) && req.input_device.as_deref().unwrap_or_default().is_empty() {
        anyhow::bail!("请选择麦克风设备");
    }
    if requires_output(req.mode) && req.output_device.as_deref().unwrap_or_default().is_empty() {
        anyhow::bail!("请选择扬声器设备");
    }
    Ok(())
}

fn validate_languages(req: &SessionStartRequest) -> Result<(), anyhow::Error> {
    if req.model != ModelType::Doubao {
        return Ok(());
    }

    let mother_language = language_or(&req.source_language, "zh");
    let foreign_language = language_or(&req.target_language, "en");
    if !is_doubao_language(&mother_language) || !is_doubao_language(&foreign_language) {
        anyhow::bail!("模型二仅支持中文和英语");
    }

    Ok(())
}

fn validate_provider_config(req: &SessionStartRequest) -> Result<(), anyhow::Error> {
    match req.model {
        ModelType::Qwen if req.qwen_api_key.trim().is_empty() => {
            anyhow::bail!("请先配置并保存 Qwen API Key")
        }
        ModelType::Doubao if req.app_id.trim().is_empty() => {
            anyhow::bail!("请先配置并保存 App ID")
        }
        ModelType::Doubao if req.doubao_app_key.trim().is_empty() => {
            anyhow::bail!("请先配置并保存豆包 App Key")
        }
        _ => Ok(()),
    }
}

fn is_doubao_language(language: &str) -> bool {
    matches!(language, "zh" | "en")
}

fn requires_input(mode: TranslationMode) -> bool {
    matches!(
        mode,
        TranslationMode::Microphone
            | TranslationMode::Bidirectional
            | TranslationMode::Zh2Target
            | TranslationMode::Source2Zh
    )
}

fn requires_output(mode: TranslationMode) -> bool {
    matches!(
        mode,
        TranslationMode::Speaker
            | TranslationMode::Bidirectional
            | TranslationMode::Zh2Target
            | TranslationMode::Source2Zh
    )
}

async fn route(ctx: SessionContext) -> Result<(), anyhow::Error> {
    ctx.status(format!(
        "启动翻译会话：{}，模式 {:?}，官方服务直连",
        ctx.req.model.public_alias(),
        ctx.req.mode,
    ))
    .await;
    match ctx.req.mode {
        TranslationMode::Microphone => microphone::run(ctx).await,
        TranslationMode::Speaker => speaker::run(ctx).await,
        TranslationMode::Bidirectional => bidirectional::run(ctx).await,
        TranslationMode::Zh2Target => zh2target::run(ctx).await,
        TranslationMode::Source2Zh => source2zh::run(ctx).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(mode: TranslationMode) -> SessionStartRequest {
        SessionStartRequest {
            source_language: "zh".into(),
            target_language: "en".into(),
            input_device: Some("mic".into()),
            output_device: Some("speaker".into()),
            mode,
            voice_clone_frequency: None,
            source_language_recognition: false,
            audio_enabled: true,
            model: ModelType::Qwen,
            qwen_api_key: "test-qwen-key".into(),
            qwen_model: DEFAULT_MODEL.into(),
            app_id: "test-app-id".into(),
            doubao_app_key: "test-doubao-app-key".into(),
            glossary: Vec::new(),
        }
    }

    fn term(
        source: &str,
        target: Option<&str>,
        source_language: Option<&str>,
        target_language: Option<&str>,
    ) -> GlossaryTermInput {
        GlossaryTermInput {
            source: source.into(),
            target: target.map(Into::into),
            source_language: source_language.map(Into::into),
            target_language: target_language.map(Into::into),
            note: None,
            enabled: None,
        }
    }

    #[test]
    fn device_requirements_match_legacy_modes() {
        assert!(requires_input(TranslationMode::Microphone));
        assert!(!requires_output(TranslationMode::Microphone));
        assert!(!requires_input(TranslationMode::Speaker));
        assert!(requires_output(TranslationMode::Speaker));
        assert!(requires_input(TranslationMode::Bidirectional));
        assert!(requires_output(TranslationMode::Bidirectional));
    }

    #[test]
    fn local_modes_require_both_devices() {
        let mut r = req(TranslationMode::Zh2Target);
        r.output_device = None;
        assert!(validate_devices(&r).is_err());
        let mut r = req(TranslationMode::Source2Zh);
        r.input_device = None;
        assert!(validate_devices(&r).is_err());
    }

    #[test]
    fn serde_accepts_snake_case_modes() {
        let value = serde_json::json!({
            "source_language": "zh",
            "target_language": "en",
            "input_device": "mic",
            "output_device": "speaker",
            "mode": "zh2_target",
            "voice_clone_frequency": "always",
            "source_language_recognition": true,
            "audio_enabled": true,
            "model": "qwen"
        });
        let parsed: SessionStartRequest = serde_json::from_value(value).unwrap();
        assert_eq!(parsed.mode, TranslationMode::Zh2Target);
        assert_eq!(
            parsed.voice_clone_frequency,
            Some(VoiceCloneFrequency::Always)
        );
        assert!(parsed.source_language_recognition);
        assert!(parsed.glossary.is_empty());
    }

    #[test]
    fn runtime_session_config_forces_speech_to_speech_audio() {
        let mut r = req(TranslationMode::Zh2Target);
        r.audio_enabled = false;
        r.voice_clone_frequency = Some(VoiceCloneFrequency::Always);
        r.source_language_recognition = true;
        let config = session_config_for(&r, "en", "zh");
        assert_eq!(config.source_language, "en");
        assert_eq!(config.target_language, "zh");
        assert_eq!(
            config.voice_clone_frequency,
            Some(VoiceCloneFrequency::Always)
        );
        assert!(config.source_language_recognition);
        assert!(config.audio_enabled);
        assert!(config.glossary.is_empty());
    }

    #[test]
    fn session_config_filters_disabled_and_empty_glossary_terms() {
        let mut r = req(TranslationMode::Microphone);
        r.model = ModelType::Qwen;
        let mut disabled = term("火山引擎", Some("Volcengine"), None, None);
        disabled.enabled = Some(false);
        r.glossary = vec![
            disabled,
            term("   ", Some("Blank"), None, None),
            term(" 星译 ", Some(" Xingyi "), None, None),
        ];

        let config = session_config_for(&r, "zh", "en");
        assert_eq!(config.glossary.len(), 1);
        assert_eq!(config.glossary[0].source, "星译");
        assert_eq!(config.glossary[0].target.as_deref(), Some("Xingyi"));
        assert_eq!(config.glossary[0].source_language, "zh");
        assert_eq!(config.glossary[0].target_language, "en");
    }

    #[test]
    fn missing_glossary_direction_defaults_to_user_language_pair_only() {
        let mut r = req(TranslationMode::Source2Zh);
        r.model = ModelType::Doubao;
        r.glossary = vec![term("星译", Some("Xingyi"), None, None)];

        let reverse_config = session_config_for(&r, "en", "zh");
        assert!(
            reverse_config.glossary.is_empty(),
            "default zh -> en terms must not be implicitly reversed"
        );

        let forward_config = session_config_for(&r, "zh", "en");
        assert_eq!(forward_config.glossary.len(), 1);
        assert_eq!(forward_config.glossary[0].source_language, "zh");
        assert_eq!(forward_config.glossary[0].target_language, "en");
    }

    #[test]
    fn qwen_glossary_filters_by_current_direction() {
        let mut r = req(TranslationMode::Speaker);
        r.model = ModelType::Qwen;
        r.glossary = vec![
            term("星译", Some("Xingyi"), Some("zh"), Some("en")),
            term("Xingyi", Some("星译"), Some("en"), Some("zh")),
            term("Xingyi JP", Some("星译"), Some("en"), Some("ja")),
        ];

        let config = session_config_for(&r, "en", "zh");
        assert_eq!(
            config
                .glossary
                .iter()
                .map(|term| term.source.as_str())
                .collect::<Vec<_>>(),
            vec!["Xingyi"]
        );
        assert!(config
            .glossary
            .iter()
            .all(|term| term.source_language == "en" && term.target_language == "zh"));
    }

    #[test]
    fn qwen_glossary_dedupes_by_direction_and_source_last_wins() {
        let mut r = req(TranslationMode::Speaker);
        r.model = ModelType::Qwen;
        r.glossary = vec![
            term("Xingyi", Some("old target"), Some("en"), Some("zh")),
            term("Xingyi", Some("new target"), Some("en"), Some("zh")),
            term("Xingyi", Some("ja target"), Some("en"), Some("ja")),
        ];

        let config = session_config_for(&r, "en", "zh");
        assert_eq!(config.glossary.len(), 1);
        assert_eq!(config.glossary[0].source, "Xingyi");
        assert_eq!(config.glossary[0].target.as_deref(), Some("new target"));
        assert_eq!(config.glossary[0].target_language, "zh");
    }

    #[test]
    fn glossary_dedupe_is_directional_and_last_wins() {
        let mut r = req(TranslationMode::Microphone);
        r.model = ModelType::Doubao;
        r.glossary = vec![
            term("星译", Some("Old"), Some("zh"), Some("en")),
            term("星译", Some("Xingyi"), Some("zh"), Some("en")),
            term("星译", Some("星译"), Some("en"), Some("zh")),
        ];

        let forward = session_config_for(&r, "zh", "en");
        assert_eq!(forward.glossary.len(), 1);
        assert_eq!(forward.glossary[0].target.as_deref(), Some("Xingyi"));

        let reverse = session_config_for(&r, "en", "zh");
        assert_eq!(reverse.glossary.len(), 1);
        assert_eq!(reverse.glossary[0].target.as_deref(), Some("星译"));
    }

    #[test]
    fn voice_clone_frequency_is_qwen_only() {
        let mut r = req(TranslationMode::Zh2Target);
        r.model = ModelType::Doubao;
        r.voice_clone_frequency = Some(VoiceCloneFrequency::Always);
        r.source_language_recognition = true;
        let config = session_config_for(&r, "en", "zh");
        assert_eq!(config.voice_clone_frequency, None);
        assert!(!config.source_language_recognition);
    }

    #[test]
    fn doubao_rejects_non_chinese_english_languages() {
        let mut r = req(TranslationMode::Microphone);
        r.model = ModelType::Doubao;
        assert!(validate_languages(&r).is_ok());

        r.source_language = "ja".into();
        assert!(validate_languages(&r).is_err());

        r.source_language = "zh".into();
        r.target_language = "ko".into();
        assert!(validate_languages(&r).is_err());
    }

    #[test]
    fn doubao_requires_app_id_and_app_key() {
        let mut r = req(TranslationMode::Microphone);
        r.model = ModelType::Doubao;
        assert!(validate_provider_config(&r).is_ok());

        r.app_id.clear();
        assert!(validate_provider_config(&r)
            .unwrap_err()
            .to_string()
            .contains("App ID"));

        r.app_id = "test-app-id".into();
        r.doubao_app_key.clear();
        assert!(validate_provider_config(&r)
            .unwrap_err()
            .to_string()
            .contains("App Key"));
    }

    #[test]
    fn qwen_allows_multilingual_languages() {
        let mut r = req(TranslationMode::Microphone);
        r.source_language = "ja".into();
        r.target_language = "ko".into();
        assert!(validate_languages(&r).is_ok());
    }

    #[test]
    fn effective_language_pair_interprets_source_as_mother_and_target_as_foreign() {
        let r = req(TranslationMode::Microphone);
        assert_eq!(effective_language_pair(&r), ("zh".into(), "en".into()));

        let r = req(TranslationMode::Speaker);
        assert_eq!(effective_language_pair(&r), ("en".into(), "zh".into()));

        let r = req(TranslationMode::Zh2Target);
        assert_eq!(effective_language_pair(&r), ("zh".into(), "en".into()));

        let r = req(TranslationMode::Source2Zh);
        assert_eq!(effective_language_pair(&r), ("en".into(), "zh".into()));

        let mut r = req(TranslationMode::Microphone);
        r.source_language = "ja".into();
        r.target_language = "ko".into();
        assert_eq!(effective_language_pair(&r), ("ja".into(), "ko".into()));

        let mut r = req(TranslationMode::Speaker);
        r.source_language = "ja".into();
        r.target_language = "ko".into();
        assert_eq!(effective_language_pair(&r), ("ko".into(), "ja".into()));

        let mut r = req(TranslationMode::Zh2Target);
        r.source_language = "ja".into();
        r.target_language = "ko".into();
        assert_eq!(effective_language_pair(&r), ("ja".into(), "ko".into()));

        let mut r = req(TranslationMode::Source2Zh);
        r.source_language = "ja".into();
        r.target_language = "ko".into();
        assert_eq!(effective_language_pair(&r), ("ko".into(), "ja".into()));
    }

    #[test]
    fn qwen_speaker_pair_reverses_bidirectional() {
        let r = req(TranslationMode::Bidirectional);
        assert_eq!(qwen_speaker_language_pair(&r), ("en".into(), "zh".into()));
    }

    #[tokio::test(start_paused = true)]
    async fn unresponsive_session_is_aborted_after_three_second_stop_budget() {
        let active = ActiveSession {
            token: CancellationToken::new(),
            task: tokio::spawn(std::future::pending()),
        };
        let started = tokio::time::Instant::now();

        tokio::time::timeout(std::time::Duration::from_secs(4), active.cancel_and_wait())
            .await
            .expect("session stop must remain bounded");
        assert_eq!(started.elapsed(), SESSION_STOP_TIMEOUT);
    }

    #[tokio::test]
    async fn concurrent_replacements_cancel_all_but_latest_session() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        use std::time::{Duration, Instant};

        let manager = Arc::new(SessionManager::default());
        let active = Arc::new(AtomicUsize::new(0));
        let cancelled = Arc::new(AtomicUsize::new(0));

        let first = {
            let manager = manager.clone();
            let active = active.clone();
            let cancelled = cancelled.clone();
            tokio::spawn(async move {
                manager
                    .replace_active_with(move |token| {
                        tokio::spawn(async move {
                            active.fetch_add(1, Ordering::SeqCst);
                            token.cancelled().await;
                            active.fetch_sub(1, Ordering::SeqCst);
                            cancelled.fetch_add(1, Ordering::SeqCst);
                        })
                    })
                    .await;
            })
        };
        let second = {
            let manager = manager.clone();
            let active = active.clone();
            let cancelled = cancelled.clone();
            tokio::spawn(async move {
                manager
                    .replace_active_with(move |token| {
                        tokio::spawn(async move {
                            active.fetch_add(1, Ordering::SeqCst);
                            token.cancelled().await;
                            active.fetch_sub(1, Ordering::SeqCst);
                            cancelled.fetch_add(1, Ordering::SeqCst);
                        })
                    })
                    .await;
            })
        };

        first.await.unwrap();
        second.await.unwrap();
        wait_for_atomic(&active, 1, Duration::from_secs(1)).await;
        wait_for_atomic(&cancelled, 1, Duration::from_secs(1)).await;

        manager.stop().await;
        wait_for_atomic(&active, 0, Duration::from_secs(1)).await;
        wait_for_atomic(&cancelled, 2, Duration::from_secs(1)).await;

        async fn wait_for_atomic(value: &AtomicUsize, expected: usize, timeout: Duration) {
            let deadline = Instant::now() + timeout;
            while Instant::now() < deadline {
                if value.load(Ordering::SeqCst) == expected {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(value.load(Ordering::SeqCst), expected);
        }
    }
}
