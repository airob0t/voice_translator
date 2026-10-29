#![forbid(unsafe_code)]

//! Qwen (DashScope) realtime translator client.
//!
//! Connects directly to the official DashScope WebSocket endpoint using the
//! user's locally stored API key.

use std::{
    collections::{hash_map::DefaultHasher, BTreeMap, HashMap, HashSet},
    hash::{Hash, Hasher},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use base64::Engine;
use futures::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{header::AUTHORIZATION, HeaderValue, Request};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tracing::{debug, info, trace, warn};
use url::Url;

use xingyi_core::{
    GlossaryTerm, SessionConfig, TranslatorClient, TranslatorError, TranslatorEvent,
    TranslatorResult, VoiceCloneFrequency,
};

pub const DEFAULT_HOST: &str = "wss://dashscope.aliyuncs.com";
pub const DEFAULT_ENDPOINT: &str = "api-ws/v1/realtime";
pub const DEFAULT_MODEL: &str = "qwen3.8-livetranslate-flash-realtime";
pub const VOICE_CLONE_VOICE: &str = "default";
pub const DEFAULT_VOICE_CLONE_FREQUENCY: VoiceCloneFrequency = VoiceCloneFrequency::Once;
pub const SOURCE_RECOGNITION_MODEL: &str = "qwen3-asr-flash-realtime";
const SUBTITLE_PARTIAL_THROTTLE: Duration = Duration::from_millis(75);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QwenSessionConfig {
    pub model: String,
    pub source_language: String,
    pub target_language: String,
    pub voice_clone_frequency: VoiceCloneFrequency,
    pub source_language_recognition: bool,
    pub audio_enabled: bool,
    pub phrases: BTreeMap<String, String>,
}

impl From<SessionConfig> for QwenSessionConfig {
    fn from(value: SessionConfig) -> Self {
        Self {
            model: DEFAULT_MODEL.to_string(),
            source_language: value.source_language,
            target_language: value.target_language,
            voice_clone_frequency: value.voice_clone_frequency.unwrap_or_default(),
            source_language_recognition: value.source_language_recognition,
            audio_enabled: value.audio_enabled,
            phrases: qwen_phrases_from_glossary(&value.glossary),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct QwenServerEvent {
    #[serde(default)]
    pub event_id: String,
    #[serde(default)]
    pub response_id: String,
    #[serde(default)]
    pub item_id: String,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub delta: Option<String>,
    #[serde(default)]
    pub transcript: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub stash: Option<String>,
    #[serde(default)]
    pub response: Option<Value>,
}

pub fn build_qwen_connect_url(host: &str, endpoint: &str, model: &str) -> String {
    let base = host.trim_end_matches('/');
    let ep = endpoint.trim_start_matches('/');
    let base_url = if ep.is_empty() {
        base.to_string()
    } else {
        format!("{base}/{ep}")
    };
    let mut url = Url::parse(&base_url).expect("Qwen endpoint must be a valid WebSocket URL");
    url.query_pairs_mut().append_pair("model", model);
    url.to_string()
}

pub fn redact_sensitive_url(raw_url: &str) -> String {
    let Ok(mut url) = Url::parse(raw_url) else {
        return raw_url.to_string();
    };
    let mut changed = false;
    let pairs: Vec<_> = url
        .query_pairs()
        .map(|(k, v)| {
            if k == "token" {
                changed = true;
                (k.into_owned(), "REDACTED".to_string())
            } else {
                (k.into_owned(), v.into_owned())
            }
        })
        .collect();
    if changed {
        url.query_pairs_mut().clear().extend_pairs(pairs);
    }
    url.to_string()
}

fn build_qwen_connect_request(url: &str, api_key: &str) -> TranslatorResult<Request<()>> {
    let mut request = url
        .into_client_request()
        .map_err(|err| TranslatorError::Connection(err.to_string()))?;
    let authorization = HeaderValue::from_str(&format!("Bearer {api_key}")).map_err(|err| {
        TranslatorError::Connection(format!("invalid Authorization header: {err}"))
    })?;
    request.headers_mut().insert(AUTHORIZATION, authorization);
    Ok(request)
}

pub fn build_qwen_session_update_payload(config: QwenSessionConfig) -> Value {
    let mut translation = json!({
        "language": config.target_language,
    });
    if !config.phrases.is_empty() {
        translation["corpus"] = json!({
            "phrases": config.phrases,
        });
    }

    let mut session = json!({
        "modalities": ["text"],
        "input_audio_format": "pcm",
        "output_audio_format": "pcm",
        "sample_rate": 16000,
        "translation": translation,
    });
    if !config.source_language.trim().is_empty() {
        let mut input_audio_transcription = json!({
            "language": config.source_language,
        });
        if config.source_language_recognition {
            input_audio_transcription["model"] = json!(SOURCE_RECOGNITION_MODEL);
        }
        session["input_audio_transcription"] = input_audio_transcription;
    }

    if config.audio_enabled {
        session["modalities"] = json!(["text", "audio"]);
        session["voice"] = json!(VOICE_CLONE_VOICE);
        session["enable_voice_clone"] = json!(true);
        session["voice_clone_options"] = json!({
            "frequency": config.voice_clone_frequency.as_str(),
        });
    }

    json!({
        "event_id": format!("event_{}", chrono_like_millis()),
        "type": "session.update",
        "session": session,
    })
}

pub fn qwen_phrases_from_glossary(glossary: &[GlossaryTerm]) -> BTreeMap<String, String> {
    glossary
        .iter()
        .filter_map(|term| {
            let source = term.source.trim();
            let target = term.target.as_deref()?.trim();
            if source.is_empty() || target.is_empty() {
                None
            } else {
                Some((source.to_string(), target.to_string()))
            }
        })
        .collect()
}

pub fn build_qwen_stop_payload() -> Value {
    json!({
        "type": "session.finish",
    })
}

fn chrono_like_millis() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    now.as_millis() as i64
}

fn build_qwen_audio_append_payload(pcm16_chunk: &[u8], event_id: String) -> Value {
    json!({
        "event_id": event_id,
        "type": "input_audio_buffer.append",
        "audio": base64::engine::general_purpose::STANDARD.encode(pcm16_chunk),
    })
}

type QwenStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;
type AudioWriter =
    std::sync::Arc<tokio::sync::Mutex<futures::stream::SplitSink<QwenStream, WsMessage>>>;

struct QwenAudioSender {
    writer: AudioWriter,
}

#[async_trait]
impl xingyi_core::AudioSender for QwenAudioSender {
    async fn send_audio(&mut self, pcm16_chunk: &[u8]) -> TranslatorResult<()> {
        let event =
            build_qwen_audio_append_payload(pcm16_chunk, format!("event_{}", uuid::Uuid::new_v4()));
        self.writer
            .lock()
            .await
            .send(WsMessage::Text(event.to_string()))
            .await
            .map_err(map_ws_error)
    }

    async fn finish_input(&mut self) -> TranslatorResult<()> {
        self.writer
            .lock()
            .await
            .send(WsMessage::Text(build_qwen_stop_payload().to_string()))
            .await
            .map_err(map_ws_error)
    }
}

#[derive(Debug)]
pub struct QwenClient {
    reader: Option<futures::stream::SplitStream<QwenStream>>,
    writer: Option<AudioWriter>,
    conn: Option<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
    >,
    pub api_key: String,
    pub model: String,
    pub host: String,
    pub endpoint: String,
    audio_enabled: bool,
    seen_audio_delta_keys: HashSet<(String, u64)>,
    audio_event_delta_hashes: HashMap<String, u64>,
    seen_source_text_keys: HashSet<String>,
    seen_translation_text_keys: HashSet<String>,
    audio_transcript_response_ids: HashSet<String>,
    last_source_text: Option<String>,
    last_translation_text: Option<String>,
    last_source_partial: bool,
    last_translation_partial: bool,
    last_source_partial_emitted_at: Option<Instant>,
    last_translation_partial_emitted_at: Option<Instant>,
}

impl QwenClient {
    pub fn new(
        host: impl Into<String>,
        endpoint: impl Into<String>,
        api_key: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        Self {
            conn: None,
            reader: None,
            writer: None,
            api_key: api_key.into(),
            model: model.into(),
            host: host.into(),
            endpoint: endpoint.into(),
            audio_enabled: false,
            seen_audio_delta_keys: HashSet::new(),
            audio_event_delta_hashes: HashMap::new(),
            seen_source_text_keys: HashSet::new(),
            seen_translation_text_keys: HashSet::new(),
            audio_transcript_response_ids: HashSet::new(),
            last_source_text: None,
            last_translation_text: None,
            last_source_partial: false,
            last_translation_partial: false,
            last_source_partial_emitted_at: None,
            last_translation_partial_emitted_at: None,
        }
    }

    fn ws_url(&self) -> String {
        build_qwen_connect_url(&self.host, &self.endpoint, &self.model)
    }

    fn install_default_crypto_provider() {
        let _ = rustls::crypto::ring::default_provider().install_default();
    }

    async fn send_text(&mut self, text: String) -> TranslatorResult<()> {
        if let Some(writer) = &self.writer {
            return writer
                .lock()
                .await
                .send(WsMessage::Text(text))
                .await
                .map_err(map_ws_error);
        }
        let conn = self
            .conn
            .as_mut()
            .ok_or_else(|| TranslatorError::Connection("attempted send before connect()".into()))?;
        conn.send(WsMessage::Text(text)).await.map_err(map_ws_error)
    }

    async fn read_message(&mut self) -> TranslatorResult<WsMessage> {
        if let Some(reader) = &mut self.reader {
            return reader
                .next()
                .await
                .ok_or(TranslatorError::NormalClose)?
                .map_err(map_ws_error);
        }
        let conn = self
            .conn
            .as_mut()
            .ok_or_else(|| TranslatorError::Connection("attempted recv before connect()".into()))?;
        conn.next()
            .await
            .ok_or(TranslatorError::NormalClose)?
            .map_err(map_ws_error)
    }

    pub async fn handle_message(&mut self, message: &str) -> Option<TranslatorEvent> {
        let Ok(event) = serde_json::from_str::<QwenServerEvent>(message) else {
            return None;
        };
        match event.kind.as_str() {
            "session.finished" => Some(TranslatorEvent::SessionFinished),
            "session.created" | "session.updated" => {
                debug!(event_type = %event.kind, "qwen session lifecycle event");
                None
            }
            "response.audio.delta" => {
                let audio = event.delta.as_deref().unwrap_or_default();
                if audio.is_empty() {
                    return None;
                }
                if !event.event_id.is_empty() {
                    let delta_hash = hash_audio_delta(audio);
                    if !self
                        .seen_audio_delta_keys
                        .insert((event.event_id.clone(), delta_hash))
                    {
                        trace!(event_id = %event.event_id, "ignored duplicate qwen audio delta");
                        return None;
                    }
                    if let Some(previous_hash) = self
                        .audio_event_delta_hashes
                        .insert(event.event_id.clone(), delta_hash)
                    {
                        if previous_hash != delta_hash {
                            warn!(
                                event_id = %event.event_id,
                                "qwen reused audio event_id with different delta; preserving audio"
                            );
                        }
                    }
                }
                match base64::engine::general_purpose::STANDARD.decode(audio) {
                    Ok(pcm16) => Some(TranslatorEvent::OutputAudio { pcm16 }),
                    Err(err) => {
                        warn!(error = %err, "failed to decode qwen audio delta");
                        None
                    }
                }
            }
            "conversation.item.input_audio_transcription.text" => event
                .transcript
                .clone()
                .or_else(|| event.text.clone())
                .or_else(|| event.stash.clone())
                .and_then(|text| self.unique_source_text(&event, text, true)),
            "conversation.item.input_audio_transcription.completed" => event
                .transcript
                .clone()
                .or_else(|| event.text.clone())
                .and_then(|text| self.unique_source_text(&event, text, false)),
            "response.audio_transcript.done" => {
                if !event.response_id.is_empty() {
                    self.audio_transcript_response_ids
                        .insert(event.response_id.clone());
                }
                event
                    .transcript
                    .clone()
                    .or_else(|| event.text.clone())
                    .and_then(|text| self.unique_translation_text(&event, text, false))
            }
            "response.audio_transcript.text" => event
                .transcript
                .clone()
                .or_else(|| event.text.clone())
                .or_else(|| event.stash.clone())
                .and_then(|text| self.unique_translation_text(&event, text, true)),
            "response.text.text" => event
                .text
                .clone()
                .or_else(|| event.transcript.clone())
                .or_else(|| event.stash.clone())
                .and_then(|text| self.unique_translation_text(&event, text, true)),
            "response.text.done" => {
                // In audio mode qwen may emit both response.audio_transcript.done
                // and response.text.done for the same response. Suppress only the
                // known duplicate instead of dropping every text.done fallback.
                if self.audio_enabled
                    && !event.response_id.is_empty()
                    && self
                        .audio_transcript_response_ids
                        .contains(&event.response_id)
                {
                    None
                } else {
                    event
                        .text
                        .clone()
                        .and_then(|text| self.unique_translation_text(&event, text, false))
                }
            }
            "response.audio.done" => {
                self.reset_audio_dedup();
                self.reset_partial_state();
                trace!("qwen response audio done");
                #[cfg(target_os = "macos")]
                {
                    Some(TranslatorEvent::OutputAudioEnd)
                }
                #[cfg(not(target_os = "macos"))]
                {
                    None
                }
            }
            "response.done" => {
                self.reset_audio_dedup();
                self.reset_text_dedup();
                self.reset_partial_state();
                trace!("qwen response done");
                None
            }
            "error" => {
                let extracted = event
                    .response
                    .as_ref()
                    .and_then(|v| v.get("error"))
                    .and_then(|v| v.get("message"))
                    .and_then(Value::as_str)
                    .or_else(|| {
                        event
                            .response
                            .as_ref()
                            .and_then(|v| v.get("message"))
                            .and_then(Value::as_str)
                    });
                let message = match extracted {
                    Some(msg) => msg.to_string(),
                    None => {
                        // Preserve the original payload in logs (sanitized at the
                        // logging layer) instead of discarding it behind a generic
                        // "Unknown error" with no diagnostic trail.
                        warn!(raw = ?event.response, "qwen error event with unrecognized shape");
                        "Unknown error".to_string()
                    }
                };
                Some(TranslatorEvent::Error { message })
            }
            _ => None,
        }
    }

    fn unique_source_text(
        &mut self,
        event: &QwenServerEvent,
        text: String,
        partial: bool,
    ) -> Option<TranslatorEvent> {
        let text = text.trim().to_string();
        if text.is_empty() {
            return None;
        }
        if partial {
            if self.last_source_text.as_deref() == Some(text.as_str()) && self.last_source_partial {
                return None;
            }
            if !should_emit_partial(&mut self.last_source_partial_emitted_at) {
                return None;
            }
        } else {
            if let Some(key) = final_text_key(event, &text) {
                if !self.seen_source_text_keys.insert(key) {
                    return None;
                }
            } else if self.last_source_text.as_deref() == Some(text.as_str())
                && !self.last_source_partial
            {
                return None;
            }
        }
        self.last_source_text = Some(text.clone());
        self.last_source_partial = partial;
        Some(TranslatorEvent::SourceText { text, partial })
    }

    fn unique_translation_text(
        &mut self,
        event: &QwenServerEvent,
        text: String,
        partial: bool,
    ) -> Option<TranslatorEvent> {
        let text = text.trim().to_string();
        if text.is_empty() {
            return None;
        }
        if partial {
            if self.last_translation_text.as_deref() == Some(text.as_str())
                && self.last_translation_partial
            {
                return None;
            }
            if !should_emit_partial(&mut self.last_translation_partial_emitted_at) {
                return None;
            }
        } else {
            if let Some(key) = final_text_key(event, &text) {
                if !self.seen_translation_text_keys.insert(key) {
                    return None;
                }
            } else if self.last_translation_text.as_deref() == Some(text.as_str())
                && !self.last_translation_partial
            {
                return None;
            }
        }
        self.last_translation_text = Some(text.clone());
        self.last_translation_partial = partial;
        Some(TranslatorEvent::TranslationText { text, partial })
    }

    /// Audio-delta dedup keys are scoped to a single response; clear them at
    /// response boundaries so they cannot grow unbounded over a long session.
    fn reset_audio_dedup(&mut self) {
        self.seen_audio_delta_keys.clear();
        self.audio_event_delta_hashes.clear();
    }

    /// Final-text dedup keys are `response_id:item_id:text`, so they likewise
    /// never need to persist past the end of a response.
    fn reset_text_dedup(&mut self) {
        self.seen_source_text_keys.clear();
        self.seen_translation_text_keys.clear();
        self.audio_transcript_response_ids.clear();
    }

    fn reset_partial_state(&mut self) {
        self.last_source_text = None;
        self.last_translation_text = None;
        self.last_source_partial = false;
        self.last_translation_partial = false;
        self.last_source_partial_emitted_at = None;
        self.last_translation_partial_emitted_at = None;
    }
}

fn should_emit_partial(last_emitted_at: &mut Option<Instant>) -> bool {
    let now = Instant::now();
    if last_emitted_at.is_some_and(|last| now.duration_since(last) < SUBTITLE_PARTIAL_THROTTLE) {
        return false;
    }
    *last_emitted_at = Some(now);
    true
}

fn final_text_key(event: &QwenServerEvent, text: &str) -> Option<String> {
    let response_id = event.response_id.trim();
    let item_id = event.item_id.trim();
    if response_id.is_empty() && item_id.is_empty() {
        return None;
    }
    Some(format!("{response_id}:{item_id}:{text}"))
}

fn hash_audio_delta(delta: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    delta.hash(&mut hasher);
    hasher.finish()
}

fn map_ws_error(err: tokio_tungstenite::tungstenite::Error) -> TranslatorError {
    match err {
        tokio_tungstenite::tungstenite::Error::Protocol(
            tokio_tungstenite::tungstenite::error::ProtocolError::ResetWithoutClosingHandshake,
        ) => TranslatorError::Disconnected,
        tokio_tungstenite::tungstenite::Error::Io(io) => TranslatorError::Io(io),
        tokio_tungstenite::tungstenite::Error::ConnectionClosed
        | tokio_tungstenite::tungstenite::Error::AlreadyClosed => TranslatorError::NormalClose,
        other => TranslatorError::Protocol(other.to_string()),
    }
}

#[async_trait]
impl TranslatorClient for QwenClient {
    fn split_audio_sender(&mut self) -> TranslatorResult<Box<dyn xingyi_core::AudioSender>> {
        let conn = self
            .conn
            .take()
            .ok_or_else(|| TranslatorError::Connection("连接尚未建立或已拆分".into()))?;
        let (writer, reader) = conn.split();
        let writer = std::sync::Arc::new(tokio::sync::Mutex::new(writer));
        self.reader = Some(reader);
        self.writer = Some(writer.clone());
        Ok(Box::new(QwenAudioSender { writer }))
    }

    async fn connect(&mut self) -> TranslatorResult<()> {
        Self::install_default_crypto_provider();

        let url = self.ws_url();
        let request = build_qwen_connect_request(&url, &self.api_key)?;
        let (conn, resp) = tokio_tungstenite::connect_async(request)
            .await
            .map_err(map_ws_error)?;
        debug!(status = %resp.status(), "qwen websocket handshake complete");
        self.conn = Some(conn);
        info!(url = %redact_sensitive_url(&url), "qwen websocket connected");
        Ok(())
    }

    async fn start_session(&mut self, config: SessionConfig) -> TranslatorResult<()> {
        self.audio_enabled = config.audio_enabled;
        self.reset_audio_dedup();
        self.reset_text_dedup();
        self.reset_partial_state();
        let payload = build_qwen_session_update_payload(QwenSessionConfig::from(config));
        self.send_text(payload.to_string()).await
    }

    async fn send_audio(&mut self, pcm16_chunk: &[u8]) -> TranslatorResult<()> {
        let event =
            build_qwen_audio_append_payload(pcm16_chunk, format!("event_{}", chrono_like_millis()));
        self.send_text(event.to_string()).await
    }

    async fn recv_event(&mut self) -> TranslatorResult<TranslatorEvent> {
        loop {
            match self.read_message().await? {
                WsMessage::Text(text) => {
                    if let Some(event) = self.handle_message(&text).await {
                        #[cfg(target_os = "macos")]
                        if matches!(event, TranslatorEvent::OutputAudioEnd) {
                            return Ok(event);
                        }
                        if matches!(event, TranslatorEvent::Error { .. }) {
                            return Ok(event);
                        }
                        if matches!(
                            event,
                            TranslatorEvent::TranslationText { .. }
                                | TranslatorEvent::OutputAudio { .. }
                                | TranslatorEvent::SourceText { .. }
                                | TranslatorEvent::Status { .. }
                                | TranslatorEvent::SessionFinished
                        ) {
                            return Ok(event);
                        }
                    }
                }
                WsMessage::Binary(_) => continue,
                WsMessage::Ping(_) | WsMessage::Pong(_) => continue,
                WsMessage::Close(_) => return Err(TranslatorError::NormalClose),
                WsMessage::Frame(_) => continue,
            }
        }
    }

    async fn close(&mut self) -> TranslatorResult<()> {
        let result = tokio::time::timeout(Duration::from_secs(2), async {
            if let Some(writer) = &self.writer {
                writer.lock().await.close().await.map_err(map_ws_error)?;
            } else if let Some(conn) = &mut self.conn {
                conn.close(None).await.map_err(map_ws_error)?;
            }
            Ok(())
        })
        .await;
        self.abort();
        match result {
            Ok(Err(TranslatorError::NormalClose)) => Ok(()),
            Ok(result) => result,
            Err(_) => Err(TranslatorError::Connection("关闭连接超时".into())),
        }
    }

    fn abort(&mut self) {
        self.reader = None;
        self.writer = None;
        self.conn = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn glossary_term(source: &str, target: Option<&str>) -> GlossaryTerm {
        GlossaryTerm {
            source: source.into(),
            target: target.map(Into::into),
            source_language: "en".into(),
            target_language: "zh".into(),
            note: None,
        }
    }

    #[tokio::test]
    async fn split_reader_receives_audio_while_uplink_is_backpressured() {
        use std::time::Duration;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            tokio_tungstenite::accept_async(tcp).await.unwrap()
        });
        let (stream, _) = tokio_tungstenite::connect_async(format!("ws://{address}"))
            .await
            .unwrap();
        let mut server = server.await.unwrap();
        let mut client = QwenClient::new("", "", "", "");
        client.conn = Some(stream);
        let mut sender = client.split_audio_sender().unwrap();
        let samples = vec![0; 8 * 1024 * 1024];
        let send = sender.send_audio(&samples);
        tokio::pin!(send);
        assert!(tokio::time::timeout(Duration::from_millis(50), &mut send)
            .await
            .is_err());
        server
            .send(WsMessage::Text(
                r#"{"type":"response.audio.delta","delta":"AQACAA=="}"#.into(),
            ))
            .await
            .unwrap();
        let event = tokio::time::timeout(Duration::from_secs(2), client.recv_event())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(event, TranslatorEvent::OutputAudio { pcm16 } if pcm16 == [1, 0, 2, 0]));
        #[cfg(target_os = "macos")]
        assert!(matches!(
            client
                .handle_message(r#"{"type":"response.audio.done"}"#)
                .await,
            Some(TranslatorEvent::OutputAudioEnd)
        ));
    }

    #[test]
    fn build_url_appends_official_model_query_without_api_key() {
        let url = build_qwen_connect_url("wss://example.com/", "/api-ws/v1/realtime", "qwen model");
        assert_eq!(
            url,
            "wss://example.com/api-ws/v1/realtime?model=qwen+model"
        );
        assert!(!url.contains("token="));
        assert!(!url.contains("api_key="));
    }

    #[tokio::test]
    async fn finish_input_preserves_final_results_until_session_finished() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let mut ids = HashSet::new();
            for expected in [vec![0; 640], vec![1, 0, 2, 0]] {
                let WsMessage::Text(text) = ws.next().await.unwrap().unwrap() else {
                    panic!("缺少音频包");
                };
                let event: Value = serde_json::from_str(&text).unwrap();
                assert_eq!(event["type"], "input_audio_buffer.append");
                assert!(ids.insert(event["event_id"].as_str().unwrap().to_owned()));
                assert_eq!(
                    base64::engine::general_purpose::STANDARD
                        .decode(event["audio"].as_str().unwrap())
                        .unwrap(),
                    expected
                );
            }
            let WsMessage::Text(text) = ws.next().await.unwrap().unwrap() else {
                panic!("缺少结束会话请求");
            };
            let event: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(event["type"], "session.finish");
            for event in [
                json!({"type": "response.text.done", "text": "最后一句"}),
                json!({"type": "response.audio.delta", "delta": "AQACAA=="}),
                json!({"type": "session.finished"}),
            ] {
                ws.send(WsMessage::Text(event.to_string())).await.unwrap();
            }
        });
        let (stream, _) = tokio_tungstenite::connect_async(format!("ws://{address}"))
            .await
            .unwrap();
        let mut client = QwenClient::new("", "", "", "");
        client.conn = Some(stream);
        let mut sender = client.split_audio_sender().unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            sender.send_audio(&[0; 640]).await.unwrap();
            sender.send_audio(&[1, 0, 2, 0]).await.unwrap();
            sender.finish_input().await.unwrap();
            assert!(matches!(client.recv_event().await.unwrap(), TranslatorEvent::TranslationText { text, .. } if text == "最后一句"));
            assert!(matches!(client.recv_event().await.unwrap(), TranslatorEvent::OutputAudio { pcm16 } if pcm16 == [1, 0, 2, 0]));
            assert!(matches!(
                client.recv_event().await.unwrap(),
                TranslatorEvent::SessionFinished
            ));
        })
        .await
        .unwrap();
        drop(sender);
        client.abort();
        server.await.unwrap();
    }

    #[test]
    fn connect_request_preserves_websocket_handshake_headers() {
        let url = "wss://dashscope.aliyuncs.com/api-ws/v1/realtime?model=qwen3.8-livetranslate-flash-realtime";
        let request = build_qwen_connect_request(url, "test-api-key").unwrap();
        let headers = request.headers();

        assert_eq!(request.uri().to_string(), url);
        assert_eq!(
            headers
                .get(AUTHORIZATION)
                .and_then(|value| value.to_str().ok()),
            Some("Bearer test-api-key")
        );
        assert!(headers.contains_key("host"));
        assert!(headers.contains_key("connection"));
        assert!(headers.contains_key("upgrade"));
        assert!(headers.contains_key("sec-websocket-version"));
        assert!(headers.contains_key("sec-websocket-key"));
    }

    #[tokio::test]
    #[allow(clippy::result_large_err)]
    async fn connect_uses_valid_websocket_handshake_against_local_server() {
        use tokio::net::TcpListener;
        use tokio_tungstenite::tungstenite::handshake::server::{
            Request as ServerRequest, Response,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (header_tx, header_rx) = tokio::sync::oneshot::channel();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut header_tx = Some(header_tx);
            let mut ws = tokio_tungstenite::accept_hdr_async(
                stream,
                move |request: &ServerRequest, response: Response| {
                    if let Some(header_tx) = header_tx.take() {
                        let authorization = request
                            .headers()
                            .get(AUTHORIZATION)
                            .and_then(|value| value.to_str().ok())
                            .map(str::to_string);
                        let has_sec_websocket_key =
                            request.headers().contains_key("sec-websocket-key");
                        let _ = header_tx.send((authorization, has_sec_websocket_key));
                    }
                    Ok(response)
                },
            )
            .await
            .unwrap();
            ws.close(None).await.unwrap();
        });

        let mut client = QwenClient::new(format!("ws://{addr}"), "", "test-token", DEFAULT_MODEL);

        client.connect().await.unwrap();
        let (authorization, has_sec_websocket_key) = header_rx.await.unwrap();

        assert_eq!(authorization.as_deref(), Some("Bearer test-token"));
        assert!(has_sec_websocket_key);

        let _ = client.close().await;
        server.await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires an official DashScope API key in DASHSCOPE_API_KEY"]
    async fn live_dashscope_connect_and_configure_session() {
        let api_key = std::env::var("DASHSCOPE_API_KEY")
            .expect("DASHSCOPE_API_KEY must be set for live Qwen validation");
        assert!(!api_key.trim().is_empty());

        let mut client = QwenClient::new(DEFAULT_HOST, DEFAULT_ENDPOINT, api_key, DEFAULT_MODEL);
        tokio::time::timeout(std::time::Duration::from_secs(20), client.connect())
            .await
            .expect("qwen live connect timed out")
            .expect("qwen live connect failed");

        let config = SessionConfig {
            source_language: "zh".into(),
            target_language: "en".into(),
            input_device: None,
            output_device: None,
            mode: xingyi_core::TranslationMode::Zh2Target,
            voice: None,
            voice_clone_frequency: None,
            source_language_recognition: false,
            audio_enabled: true,
            glossary: Vec::new(),
        };

        tokio::time::timeout(
            std::time::Duration::from_secs(20),
            client.start_session(config),
        )
        .await
        .expect("qwen live session configuration timed out")
        .expect("qwen live session configuration failed");

        client.close().await.unwrap();
    }

    #[test]
    fn payload_matches_go_online_session_update_fields() {
        let payload = build_qwen_session_update_payload(QwenSessionConfig {
            model: DEFAULT_MODEL.to_string(),
            source_language: "en".into(),
            target_language: "zh".into(),
            voice_clone_frequency: DEFAULT_VOICE_CLONE_FREQUENCY,
            source_language_recognition: false,
            audio_enabled: true,
            phrases: BTreeMap::new(),
        });
        assert_eq!(payload["type"], "session.update");
        let session = payload["session"].as_object().unwrap();
        assert_eq!(session["input_audio_format"], "pcm");
        assert_eq!(session["output_audio_format"], "pcm");
        assert_eq!(session["sample_rate"], 16000);
        assert_eq!(session["modalities"], json!(["text", "audio"]));
        assert_eq!(session["voice"], VOICE_CLONE_VOICE);
        assert_eq!(session["enable_voice_clone"], true);
        assert_eq!(
            session["voice_clone_options"]["frequency"],
            DEFAULT_VOICE_CLONE_FREQUENCY.as_str()
        );
        assert_eq!(session["translation"]["language"], "zh");
        assert!(session["translation"].get("source_language").is_none());
        assert_eq!(session["input_audio_transcription"]["language"], "en");
        assert!(session["input_audio_transcription"].get("model").is_none());
    }

    #[test]
    fn text_only_payload_omits_voice_clone_fields() {
        let payload = build_qwen_session_update_payload(QwenSessionConfig {
            model: DEFAULT_MODEL.to_string(),
            source_language: "en".into(),
            target_language: "zh".into(),
            voice_clone_frequency: DEFAULT_VOICE_CLONE_FREQUENCY,
            source_language_recognition: false,
            audio_enabled: false,
            phrases: BTreeMap::new(),
        });
        let session = payload["session"].as_object().unwrap();
        assert_eq!(session["modalities"], json!(["text"]));
        assert!(session.get("voice").is_none());
        assert!(session.get("enable_voice_clone").is_none());
        assert!(session.get("voice_clone_options").is_none());
    }

    #[test]
    fn payload_uses_configured_voice_clone_frequency() {
        let payload = build_qwen_session_update_payload(QwenSessionConfig {
            model: DEFAULT_MODEL.to_string(),
            source_language: "en".into(),
            target_language: "zh".into(),
            voice_clone_frequency: VoiceCloneFrequency::Always,
            source_language_recognition: false,
            audio_enabled: true,
            phrases: BTreeMap::new(),
        });
        let session = payload["session"].as_object().unwrap();
        assert_eq!(session["voice_clone_options"]["frequency"], "always");
    }

    #[test]
    fn payload_enables_source_language_recognition_model_when_requested() {
        let payload = build_qwen_session_update_payload(QwenSessionConfig {
            model: DEFAULT_MODEL.to_string(),
            source_language: "en".into(),
            target_language: "zh".into(),
            voice_clone_frequency: DEFAULT_VOICE_CLONE_FREQUENCY,
            source_language_recognition: true,
            audio_enabled: true,
            phrases: BTreeMap::new(),
        });
        let session = payload["session"].as_object().unwrap();
        assert_eq!(
            session["input_audio_transcription"]["model"],
            SOURCE_RECOGNITION_MODEL
        );
    }

    #[test]
    fn qwen_phrases_use_source_target_mapping() {
        let phrases = qwen_phrases_from_glossary(&[
            glossary_term(" Xingyi ", Some("星译")),
            glossary_term("Volcengine", Some("火山引擎")),
            glossary_term(" ", Some("blank")),
            glossary_term("NoTarget", None),
            glossary_term("BlankTarget", Some(" ")),
        ]);

        assert_eq!(phrases.get("Xingyi").map(String::as_str), Some("星译"));
        assert_eq!(
            phrases.get("Volcengine").map(String::as_str),
            Some("火山引擎")
        );
        assert!(!phrases.contains_key("NoTarget"));
        assert!(!phrases.contains_key("BlankTarget"));
    }

    #[test]
    fn qwen_session_config_stores_phrases_as_key_value_mapping() {
        let config = QwenSessionConfig::from(SessionConfig {
            source_language: "en".into(),
            target_language: "zh".into(),
            input_device: None,
            output_device: None,
            mode: xingyi_core::TranslationMode::Zh2Target,
            voice: None,
            voice_clone_frequency: None,
            source_language_recognition: false,
            audio_enabled: true,
            glossary: vec![glossary_term("Xingyi", Some("星译"))],
        });

        assert_eq!(
            config.phrases.get("Xingyi").map(String::as_str),
            Some("星译")
        );
    }

    #[test]
    fn qwen_payload_emits_translation_corpus_phrases() {
        let payload = build_qwen_session_update_payload(QwenSessionConfig {
            model: DEFAULT_MODEL.to_string(),
            source_language: "en".into(),
            target_language: "zh".into(),
            voice_clone_frequency: DEFAULT_VOICE_CLONE_FREQUENCY,
            source_language_recognition: false,
            audio_enabled: true,
            phrases: BTreeMap::from([("Xingyi".into(), "星译".into())]),
        });
        let session = payload["session"].as_object().unwrap();
        assert_eq!(
            session["translation"]["corpus"]["phrases"]["Xingyi"],
            "星译"
        );
        assert!(session.get("corpus").is_none());
        assert!(session["input_audio_transcription"].get("corpus").is_none());
    }

    #[test]
    fn qwen_payload_omits_empty_translation_corpus() {
        let payload = build_qwen_session_update_payload(QwenSessionConfig {
            model: DEFAULT_MODEL.to_string(),
            source_language: "en".into(),
            target_language: "zh".into(),
            voice_clone_frequency: DEFAULT_VOICE_CLONE_FREQUENCY,
            source_language_recognition: false,
            audio_enabled: true,
            phrases: BTreeMap::new(),
        });
        let session = payload["session"].as_object().unwrap();
        assert!(session["translation"].get("corpus").is_none());
    }

    #[test]
    fn finish_payload_uses_official_session_finish_event() {
        let payload = build_qwen_stop_payload();
        assert_eq!(payload, json!({"type": "session.finish"}));
    }

    #[test]
    fn installs_rustls_provider_before_dialing() {
        QwenClient::install_default_crypto_provider();
    }

    #[tokio::test]
    async fn audio_delta_dispatches_output_audio() {
        let mut client = QwenClient::new(DEFAULT_HOST, DEFAULT_ENDPOINT, "key", DEFAULT_MODEL);
        let event = client
            .handle_message(r#"{"type":"response.audio.delta","delta":"AQIDBA=="}"#)
            .await
            .unwrap();
        match event {
            TranslatorEvent::OutputAudio { pcm16 } => assert_eq!(pcm16, vec![1, 2, 3, 4]),
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[tokio::test]
    async fn transcript_and_text_dispatch_correct_channels() {
        let mut client = QwenClient::new(DEFAULT_HOST, DEFAULT_ENDPOINT, "key", DEFAULT_MODEL);
        let source_transcript = client
            .handle_message(
                r#"{"type":"conversation.item.input_audio_transcription.completed","transcript":"你好"}"#,
            )
            .await
            .unwrap();
        let audio_transcript = client
            .handle_message(r#"{"type":"response.audio_transcript.done","transcript":"你好"}"#)
            .await
            .unwrap();
        let text_done = client
            .handle_message(r#"{"type":"response.text.done","text":"世界"}"#)
            .await
            .unwrap();
        assert!(
            matches!(source_transcript, TranslatorEvent::SourceText { text, partial: false } if text == "你好")
        );
        assert!(
            matches!(audio_transcript, TranslatorEvent::TranslationText { text, partial: false } if text == "你好")
        );
        assert!(matches!(
            text_done,
            TranslatorEvent::TranslationText { text, partial: false } if text == "世界"
        ));
    }

    #[tokio::test]
    async fn error_dispatches_sanitizable_error_event() {
        let mut client = QwenClient::new(DEFAULT_HOST, DEFAULT_ENDPOINT, "key", DEFAULT_MODEL);
        let event = client
            .handle_message(r#"{"type":"error","response":{"message":"quota exhausted"}}"#)
            .await
            .unwrap();
        assert!(
            matches!(event, TranslatorEvent::Error { message } if message == "quota exhausted")
        );
    }

    #[tokio::test]
    async fn invalid_audio_delta_is_ignored() {
        let mut client = QwenClient::new(DEFAULT_HOST, DEFAULT_ENDPOINT, "key", DEFAULT_MODEL);
        assert!(client
            .handle_message(r#"{"type":"response.audio.delta","delta":"not base64"}"#)
            .await
            .is_none());
    }

    #[tokio::test]
    async fn qwen_interim_text_streams_and_duplicate_audio_is_ignored() {
        let mut client = QwenClient::new(DEFAULT_HOST, DEFAULT_ENDPOINT, "key", DEFAULT_MODEL);
        let translation_partial = client
            .handle_message(r#"{"type":"response.text.text","text":"你好"}"#)
            .await;
        let source_partial = client
            .handle_message(
                r#"{"type":"conversation.item.input_audio_transcription.text","text":"hello"}"#,
            )
            .await;
        assert!(matches!(
            translation_partial,
            Some(TranslatorEvent::TranslationText { text, partial: true }) if text == "你好"
        ));
        assert!(matches!(
            source_partial,
            Some(TranslatorEvent::SourceText { text, partial: true }) if text == "hello"
        ));
        assert!(client
            .handle_message(r#"{"type":"response.text.text","text":"你好 again"}"#)
            .await
            .is_none());
        assert!(matches!(
            client
                .handle_message(r#"{"type":"response.text.done","text":"你好 again"}"#)
                .await,
            Some(TranslatorEvent::TranslationText { text, partial: false }) if text == "你好 again"
        ));

        let first = client
            .handle_message(
                r#"{"type":"response.audio.delta","event_id":"evt-1","delta":"AQIDBA=="}"#,
            )
            .await;
        let duplicate = client
            .handle_message(
                r#"{"type":"response.audio.delta","event_id":"evt-1","delta":"AQIDBA=="}"#,
            )
            .await;
        assert!(matches!(first, Some(TranslatorEvent::OutputAudio { .. })));
        assert!(duplicate.is_none());
    }

    #[tokio::test]
    async fn qwen_reused_audio_event_id_with_different_delta_is_preserved() {
        let mut client = QwenClient::new(DEFAULT_HOST, DEFAULT_ENDPOINT, "key", DEFAULT_MODEL);
        let first = client
            .handle_message(
                r#"{"type":"response.audio.delta","event_id":"evt-1","delta":"AQIDBA=="}"#,
            )
            .await;
        let reused_id_with_new_audio = client
            .handle_message(
                r#"{"type":"response.audio.delta","event_id":"evt-1","delta":"BQYHCA=="}"#,
            )
            .await;

        assert!(matches!(
            first,
            Some(TranslatorEvent::OutputAudio { pcm16 }) if pcm16 == vec![1, 2, 3, 4]
        ));
        assert!(matches!(
            reused_id_with_new_audio,
            Some(TranslatorEvent::OutputAudio { pcm16 }) if pcm16 == vec![5, 6, 7, 8]
        ));
    }

    #[tokio::test]
    async fn qwen_audio_mode_prefers_audio_transcript_done_over_text_done() {
        let mut client = QwenClient::new(DEFAULT_HOST, DEFAULT_ENDPOINT, "key", DEFAULT_MODEL);
        client.audio_enabled = true;
        let audio_transcript = client
            .handle_message(
                r#"{"type":"response.audio_transcript.done","response_id":"r1","transcript":"你好"}"#,
            )
            .await;
        let text_done = client
            .handle_message(r#"{"type":"response.text.done","response_id":"r1","text":"你好"}"#)
            .await;
        assert!(matches!(
            audio_transcript,
            Some(TranslatorEvent::TranslationText { text, partial: false }) if text == "你好"
        ));
        assert!(text_done.is_none());
    }

    #[tokio::test]
    async fn qwen_text_done_fallback_is_deduped_when_audio_transcript_arrives_later() {
        let mut client = QwenClient::new(DEFAULT_HOST, DEFAULT_ENDPOINT, "key", DEFAULT_MODEL);
        client.audio_enabled = true;
        let text_done = client
            .handle_message(r#"{"type":"response.text.done","response_id":"r1","text":"你好"}"#)
            .await;
        let audio_transcript = client
            .handle_message(
                r#"{"type":"response.audio_transcript.done","response_id":"r1","transcript":"你好"}"#,
            )
            .await;
        assert!(matches!(
            text_done,
            Some(TranslatorEvent::TranslationText { text, partial: false }) if text == "你好"
        ));
        assert!(audio_transcript.is_none());
    }

    #[tokio::test]
    async fn qwen_fallback_text_allows_same_phrase_after_response_done() {
        let mut client = QwenClient::new(DEFAULT_HOST, DEFAULT_ENDPOINT, "key", DEFAULT_MODEL);
        let first = client
            .handle_message(r#"{"type":"response.text.done","text":"好的"}"#)
            .await;
        let duplicate_same_turn = client
            .handle_message(r#"{"type":"response.audio_transcript.done","transcript":"好的"}"#)
            .await;
        let done = client
            .handle_message(r#"{"type":"response.done","response":{}}"#)
            .await;
        let repeated_next_turn = client
            .handle_message(r#"{"type":"response.text.done","text":"好的"}"#)
            .await;

        assert!(matches!(
            first,
            Some(TranslatorEvent::TranslationText { text, partial: false }) if text == "好的"
        ));
        assert!(duplicate_same_turn.is_none());
        assert!(done.is_none());
        assert!(matches!(
            repeated_next_turn,
            Some(TranslatorEvent::TranslationText { text, partial: false }) if text == "好的"
        ));
    }

    #[tokio::test]
    async fn qwen_source_text_completed_is_deduped_by_item_id() {
        let mut client = QwenClient::new(DEFAULT_HOST, DEFAULT_ENDPOINT, "key", DEFAULT_MODEL);
        let first = client
            .handle_message(
                r#"{"type":"conversation.item.input_audio_transcription.completed","item_id":"i1","transcript":"hello"}"#,
            )
            .await;
        let duplicate = client
            .handle_message(
                r#"{"type":"conversation.item.input_audio_transcription.completed","item_id":"i1","transcript":"hello"}"#,
            )
            .await;
        let repeated_new_item = client
            .handle_message(
                r#"{"type":"conversation.item.input_audio_transcription.completed","item_id":"i2","transcript":"hello"}"#,
            )
            .await;

        assert!(matches!(
            first,
            Some(TranslatorEvent::SourceText { text, partial: false }) if text == "hello"
        ));
        assert!(duplicate.is_none());
        assert!(matches!(
            repeated_new_item,
            Some(TranslatorEvent::SourceText { text, partial: false }) if text == "hello"
        ));
    }

    #[tokio::test]
    async fn audio_delta_dedup_is_bounded_per_response() {
        use base64::Engine;
        let mut client = QwenClient::new("h", "e", "k", "m");
        let pcm = base64::engine::general_purpose::STANDARD.encode([1u8, 2, 3, 4]);
        for i in 0..5 {
            let msg =
                format!(r#"{{"type":"response.audio.delta","event_id":"evt{i}","delta":"{pcm}"}}"#);
            let _ = client.handle_message(&msg).await;
        }
        assert_eq!(client.seen_audio_delta_keys.len(), 5);
        assert_eq!(client.audio_event_delta_hashes.len(), 5);

        let _ = client
            .handle_message(r#"{"type":"response.audio.done"}"#)
            .await;
        assert!(client.seen_audio_delta_keys.is_empty());
        assert!(client.audio_event_delta_hashes.is_empty());
    }

    #[tokio::test]
    async fn response_done_clears_text_dedup_state() {
        let mut client = QwenClient::new("h", "e", "k", "m");
        let _ = client
            .handle_message(
                r#"{"type":"response.audio_transcript.done","response_id":"r1","item_id":"i1","transcript":"hello"}"#,
            )
            .await;
        assert!(!client.seen_translation_text_keys.is_empty());
        assert!(!client.audio_transcript_response_ids.is_empty());

        let _ = client.handle_message(r#"{"type":"response.done"}"#).await;
        assert!(client.seen_translation_text_keys.is_empty());
        assert!(client.audio_transcript_response_ids.is_empty());
    }

    #[tokio::test]
    async fn error_event_extracts_message_or_falls_back() {
        let mut client = QwenClient::new("h", "e", "k", "m");
        let known = client
            .handle_message(r#"{"type":"error","response":{"error":{"message":"boom"}}}"#)
            .await;
        assert!(matches!(known, Some(TranslatorEvent::Error { message }) if message == "boom"));

        let unknown = client
            .handle_message(r#"{"type":"error","response":{"weird":1}}"#)
            .await;
        assert!(
            matches!(unknown, Some(TranslatorEvent::Error { message }) if message == "Unknown error")
        );
    }
}
