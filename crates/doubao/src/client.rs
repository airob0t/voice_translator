//! Doubao V4 stateful client. One instance per session.

use std::collections::{BTreeMap, VecDeque};

use async_trait::async_trait;
use futures::{SinkExt, StreamExt};
use prost::Message;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tracing::{debug, info, warn};

use xingyi_core::{
    GlossaryTerm, SessionConfig, TranslatorClient, TranslatorError, TranslatorEvent,
    TranslatorResult,
};
use xingyi_protogen::ast::{ReqParams, TranslateRequest, TranslateResponse};
use xingyi_protogen::common::RequestMeta;
use xingyi_protogen::event::Type as EventType;
use xingyi_protogen::understanding::{Audio, Corpus, User};

use crate::dial::{dial, DialParams, DoubaoStream};
use crate::{DoubaoError, DEFAULT_ENDPOINT, DEFAULT_HOST};

/// Upper bound on waiting for the upstream handshake ack so a silent server
/// (e.g. one that only sends pings) cannot leave the session stuck in
/// "configuring" forever.
const HANDSHAKE_ACK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Doubao client config used at construction time. Audio targets are fixed
/// to pcm 16kHz mono int16 — the same format negotiated by the Go client in
/// `business_v4_darwin.go::physicalMicToVirtualMic`.
pub struct DoubaoConfig {
    pub host: String,
    pub endpoint: String,
    pub app_id: String,
    pub app_key: String,
    pub user_uid: String,
    pub user_did: String,
}

impl Default for DoubaoConfig {
    fn default() -> Self {
        Self {
            host: DEFAULT_HOST.into(),
            endpoint: DEFAULT_ENDPOINT.into(),
            app_id: String::new(),
            app_key: String::new(),
            user_uid: "xingyi_client".into(),
            user_did: "xingyi_client".into(),
        }
    }
}

type AudioWriter =
    std::sync::Arc<tokio::sync::Mutex<futures::stream::SplitSink<DoubaoStream, WsMessage>>>;

struct DoubaoAudioSender {
    writer: AudioWriter,
    session_id: String,
}

#[async_trait]
impl xingyi_core::AudioSender for DoubaoAudioSender {
    async fn send_audio(&mut self, pcm16_chunk: &[u8]) -> TranslatorResult<()> {
        let req = audio_request(&self.session_id, pcm16_chunk);
        let mut bytes = Vec::with_capacity(req.encoded_len());
        req.encode(&mut bytes)
            .map_err(|e| TranslatorError::Protocol(e.to_string()))?;
        self.writer
            .lock()
            .await
            .send(WsMessage::Binary(bytes))
            .await
            .map_err(DoubaoError::from)
            .map_err(map_err)
    }

    async fn finish_input(&mut self) -> TranslatorResult<()> {
        let req = TranslateRequest {
            request_meta: Some(RequestMeta {
                session_id: self.session_id.clone(),
                ..Default::default()
            }),
            event: EventType::FinishSession as i32,
            ..Default::default()
        };
        self.writer
            .lock()
            .await
            .send(WsMessage::Binary(req.encode_to_vec()))
            .await
            .map_err(DoubaoError::from)
            .map_err(map_err)
    }
}

fn audio_request(session_id: &str, pcm16_chunk: &[u8]) -> TranslateRequest {
    TranslateRequest {
        request_meta: Some(RequestMeta {
            session_id: session_id.to_owned(),
            ..Default::default()
        }),
        event: EventType::TaskRequest as i32,
        source_audio: Some(Audio {
            binary_data: pcm16_chunk.to_vec(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

pub struct DoubaoClient {
    cfg: DoubaoConfig,
    stream: Option<DoubaoStream>,
    reader: Option<futures::stream::SplitStream<DoubaoStream>>,
    writer: Option<AudioWriter>,
    session_id: String,
    connection_id: String,
    source_subtitle: SubtitleAssembler,
    translation_subtitle: SubtitleAssembler,
    pending_events: VecDeque<TranslatorEvent>,
}

impl DoubaoClient {
    pub fn new(cfg: DoubaoConfig) -> Self {
        Self {
            cfg,
            stream: None,
            reader: None,
            writer: None,
            session_id: uuid::Uuid::new_v4().to_string(),
            connection_id: uuid::Uuid::new_v4().to_string(),
            source_subtitle: SubtitleAssembler::default(),
            translation_subtitle: SubtitleAssembler::default(),
            pending_events: VecDeque::new(),
        }
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn connection_id(&self) -> &str {
        &self.connection_id
    }

    async fn send_frame(&mut self, req: TranslateRequest) -> Result<(), DoubaoError> {
        let mut buf = Vec::with_capacity(req.encoded_len());
        req.encode(&mut buf)?;
        if let Some(writer) = &self.writer {
            writer.lock().await.send(WsMessage::Binary(buf)).await?;
            return Ok(());
        }
        let stream = self
            .stream
            .as_mut()
            .ok_or_else(|| DoubaoError::Dial("attempted send before connect()".into()))?;
        stream.send(WsMessage::Binary(buf)).await?;
        Ok(())
    }

    async fn recv_frame(&mut self) -> Result<TranslateResponse, DoubaoError> {
        loop {
            let next = if let Some(reader) = &mut self.reader {
                reader.next().await
            } else {
                self.stream
                    .as_mut()
                    .ok_or_else(|| DoubaoError::Dial("attempted recv before connect()".into()))?
                    .next()
                    .await
            };
            let msg = next
                .ok_or(DoubaoError::NormalClose)?
                .map_err(DoubaoError::from)?;
            match msg {
                WsMessage::Binary(buf) => {
                    let resp = TranslateResponse::decode(buf.as_ref())?;
                    return Ok(resp);
                }
                WsMessage::Text(t) => {
                    // The server speaks binary only; treat unexpected text frames as protocol errors.
                    warn!(text = %t, "unexpected text frame from doubao");
                    return Err(DoubaoError::UnexpectedFrame);
                }
                WsMessage::Ping(_) | WsMessage::Pong(_) => continue,
                WsMessage::Close(_) => return Err(DoubaoError::NormalClose),
                WsMessage::Frame(_) => continue,
            }
        }
    }

    #[allow(clippy::result_large_err)]
    fn handle_response(
        &mut self,
        resp: &TranslateResponse,
    ) -> Result<Vec<TranslatorEvent>, DoubaoError> {
        let Some(event) = EventType::try_from(resp.event).ok() else {
            return Ok(vec![TranslatorEvent::Status {
                message: format!("unknown event {}", resp.event),
            }]);
        };

        match event {
            EventType::SourceSubtitleStart => Ok(self
                .source_subtitle
                .start()
                .into_iter()
                .map(|text| TranslatorEvent::SourceText {
                    text,
                    partial: false,
                })
                .collect()),
            EventType::SourceSubtitleResponse => Ok(self
                .source_subtitle
                .response(&resp.text)
                .into_iter()
                .map(|subtitle| TranslatorEvent::SourceText {
                    text: subtitle.text,
                    partial: subtitle.partial,
                })
                .collect()),
            EventType::SourceSubtitleEnd => Ok(self
                .source_subtitle
                .end()
                .into_iter()
                .map(|text| TranslatorEvent::SourceText {
                    text,
                    partial: false,
                })
                .collect()),
            EventType::TranslationSubtitleStart => Ok(self
                .translation_subtitle
                .start()
                .into_iter()
                .map(|text| TranslatorEvent::TranslationText {
                    text,
                    partial: false,
                })
                .collect()),
            EventType::TranslationSubtitleResponse => Ok(self
                .translation_subtitle
                .response(&resp.text)
                .into_iter()
                .map(|subtitle| TranslatorEvent::TranslationText {
                    text: subtitle.text,
                    partial: subtitle.partial,
                })
                .collect()),
            EventType::TranslationSubtitleEnd => Ok(self
                .translation_subtitle
                .end()
                .into_iter()
                .map(|text| TranslatorEvent::TranslationText {
                    text,
                    partial: false,
                })
                .collect()),
            _ => Ok(map_response(resp)?.into_iter().collect()),
        }
    }
}

#[async_trait]
impl TranslatorClient for DoubaoClient {
    fn split_audio_sender(&mut self) -> TranslatorResult<Box<dyn xingyi_core::AudioSender>> {
        let stream = self
            .stream
            .take()
            .ok_or_else(|| TranslatorError::Connection("连接尚未建立或已拆分".into()))?;
        let (writer, reader) = stream.split();
        let writer = std::sync::Arc::new(tokio::sync::Mutex::new(writer));
        self.reader = Some(reader);
        self.writer = Some(writer.clone());
        Ok(Box::new(DoubaoAudioSender {
            writer,
            session_id: self.session_id.clone(),
        }))
    }

    async fn connect(&mut self) -> TranslatorResult<()> {
        let params = DialParams {
            host: &self.cfg.host,
            endpoint: &self.cfg.endpoint,
            app_id: &self.cfg.app_id,
            app_key: &self.cfg.app_key,
            connection_id: &self.connection_id,
        };
        let ws = dial(params).await.map_err(map_err)?;
        self.stream = Some(ws);
        debug!("doubao websocket connected");
        Ok(())
    }

    async fn start_session(&mut self, config: SessionConfig) -> TranslatorResult<()> {
        let req = TranslateRequest {
            request_meta: Some(RequestMeta {
                session_id: self.session_id.clone(),
                ..Default::default()
            }),
            event: EventType::StartSession as i32,
            user: Some(User {
                uid: self.cfg.user_uid.clone(),
                did: self.cfg.user_did.clone(),
                ..Default::default()
            }),
            source_audio: Some(Audio {
                format: "pcm".into(),
                rate: 16_000,
                bits: 16,
                channel: 1,
                ..Default::default()
            }),
            target_audio: Some(Audio {
                format: "pcm".into(),
                rate: 16_000,
                bits: 16,
                channel: 1,
                ..Default::default()
            }),
            request: Some(ReqParams {
                mode: if config.audio_enabled { "s2s" } else { "s2t" }.into(),
                source_language: config.source_language.clone(),
                target_language: config.target_language.clone(),
                corpus: doubao_corpus_from_glossary(&config.glossary),
                ..Default::default()
            }),
            denoise: None,
        };

        self.send_frame(req).await.map_err(map_err)?;
        // Drain handshake response (ConnectionStarted or similar ack), bounded so
        // a silent server cannot hang the session in "configuring" forever.
        let ack = match tokio::time::timeout(HANDSHAKE_ACK_TIMEOUT, self.recv_frame()).await {
            Ok(result) => result.map_err(map_err)?,
            Err(_elapsed) => return Err(TranslatorError::Protocol("doubao 握手应答超时".into())),
        };
        validate_start_session_ack(&ack).map_err(map_err)?;
        info!(session = %self.session_id, "doubao session started");
        Ok(())
    }

    async fn send_audio(&mut self, pcm16_chunk: &[u8]) -> TranslatorResult<()> {
        let req = audio_request(&self.session_id, pcm16_chunk);
        self.send_frame(req).await.map_err(map_err)
    }

    async fn recv_event(&mut self) -> TranslatorResult<TranslatorEvent> {
        loop {
            if let Some(ev) = self.pending_events.pop_front() {
                return Ok(ev);
            }

            let resp = self.recv_frame().await.map_err(map_err)?;
            let events = self.handle_response(&resp).map_err(map_err)?;
            self.pending_events.extend(events);
        }
    }

    async fn close(&mut self) -> TranslatorResult<()> {
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            if let Some(writer) = &self.writer {
                writer.lock().await.close().await
                    .map_err(DoubaoError::from).map_err(map_err)?;
            } else if let Some(stream) = &mut self.stream {
                stream.close(None).await.map_err(DoubaoError::from).map_err(map_err)?;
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
        self.stream = None;
    }
}

fn map_err(e: DoubaoError) -> TranslatorError {
    match e {
        DoubaoError::Ws(tokio_tungstenite::tungstenite::Error::Io(io)) => TranslatorError::Io(io),
        DoubaoError::Ws(tokio_tungstenite::tungstenite::Error::Protocol(
            tokio_tungstenite::tungstenite::error::ProtocolError::ResetWithoutClosingHandshake,
        )) => TranslatorError::Disconnected,
        DoubaoError::Ws(tokio_tungstenite::tungstenite::Error::ConnectionClosed
            | tokio_tungstenite::tungstenite::Error::AlreadyClosed) => TranslatorError::NormalClose,
        DoubaoError::NormalClose => TranslatorError::NormalClose,
        DoubaoError::Cancelled => TranslatorError::Cancelled,
        DoubaoError::Io(io) => TranslatorError::Io(io),
        DoubaoError::SessionFailed { code, message } => {
            TranslatorError::Protocol(format!("session failed code={code} message={message}"))
        }
        DoubaoError::Dial(msg) => TranslatorError::Connection(msg),
        other => TranslatorError::Protocol(other.to_string()),
    }
}

fn doubao_corpus_from_glossary(glossary: &[GlossaryTerm]) -> Option<Corpus> {
    let glossary_list: BTreeMap<String, String> = glossary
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
        .collect();

    if glossary_list.is_empty() {
        None
    } else {
        Some(Corpus {
            glossary_list,
            ..Default::default()
        })
    }
}

fn response_failure(resp: &TranslateResponse, event: EventType) -> DoubaoError {
    let (code, message) = resp
        .response_meta
        .as_ref()
        .map(|m| (m.status_code, m.message.clone()))
        .unwrap_or((0, "unknown".into()));
    let message = if event == EventType::SessionFailed {
        message
    } else {
        format!("{}: {message}", event.as_str_name())
    };
    DoubaoError::SessionFailed { code, message }
}

#[derive(Default)]
struct SubtitleAssembler {
    active: bool,
    buffer: String,
}

struct AssembledSubtitle {
    text: String,
    partial: bool,
}

impl SubtitleAssembler {
    fn start(&mut self) -> Option<String> {
        let pending = self.take_buffer();
        self.active = true;
        pending
    }

    fn response(&mut self, text: &str) -> Option<AssembledSubtitle> {
        if !self.active {
            return Some(AssembledSubtitle {
                text: text.to_string(),
                partial: false,
            });
        }

        if text.is_empty() {
            return None;
        }
        merge_subtitle_text(&mut self.buffer, text);

        if self.buffer.is_empty() {
            return None;
        }

        Some(AssembledSubtitle {
            text: self.buffer.clone(),
            partial: true,
        })
    }

    fn end(&mut self) -> Option<String> {
        self.active = false;
        self.take_buffer()
    }

    fn take_buffer(&mut self) -> Option<String> {
        if self.buffer.trim().is_empty() {
            self.buffer.clear();
            return None;
        }

        Some(std::mem::take(&mut self.buffer))
    }
}

fn merge_subtitle_text(buffer: &mut String, incoming: &str) {
    if buffer.is_empty() {
        buffer.push_str(incoming);
        return;
    }

    if incoming.starts_with(buffer.as_str()) {
        buffer.clear();
        buffer.push_str(incoming);
        return;
    }

    if buffer.starts_with(incoming) {
        return;
    }

    if should_insert_subtitle_space(buffer.chars().last(), incoming.chars().next()) {
        buffer.push(' ');
    }
    buffer.push_str(incoming);
}

fn should_insert_subtitle_space(left: Option<char>, right: Option<char>) -> bool {
    let (Some(left), Some(right)) = (left, right) else {
        return false;
    };

    if left.is_whitespace() || right.is_whitespace() {
        return false;
    }

    if matches!(
        right,
        ',' | '.'
            | ';'
            | ':'
            | '!'
            | '?'
            | ')'
            | ']'
            | '}'
            | '，'
            | '。'
            | '、'
            | '；'
            | '：'
            | '！'
            | '？'
            | '）'
            | '】'
            | '》'
    ) {
        return false;
    }

    if matches!(left, '(' | '[' | '{' | '（' | '【' | '《') {
        return false;
    }

    (left.is_ascii_alphanumeric() || matches!(left, ',' | '.' | ';' | ':' | '!' | '?'))
        && right.is_ascii_alphanumeric()
}

#[allow(clippy::result_large_err)]
fn validate_start_session_ack(resp: &TranslateResponse) -> Result<(), DoubaoError> {
    let Some(event) = EventType::try_from(resp.event).ok() else {
        return Err(DoubaoError::UnexpectedStartAck {
            event: resp.event,
            name: "unknown".into(),
        });
    };

    match event {
        EventType::ConnectionStarted | EventType::SessionStarted => Ok(()),
        EventType::ConnectionFailed | EventType::SessionFailed => {
            Err(response_failure(resp, event))
        }
        EventType::ConnectionFinished | EventType::SessionCanceled | EventType::SessionFinished => {
            Err(DoubaoError::NormalClose)
        }
        other => Err(DoubaoError::UnexpectedStartAck {
            event: resp.event,
            name: other.as_str_name().into(),
        }),
    }
}

/// Map a single `TranslateResponse` into an optional outward-facing event.
/// Returns `None` if this is an internal-only frame (e.g. UsageResponse)
/// that should be silently consumed.
#[allow(clippy::result_large_err)]
fn map_response(resp: &TranslateResponse) -> Result<Option<TranslatorEvent>, DoubaoError> {
    let Some(event) = EventType::try_from(resp.event).ok() else {
        return Ok(Some(TranslatorEvent::Status {
            message: format!("unknown event {}", resp.event),
        }));
    };

    match event {
        EventType::ConnectionFailed | EventType::SessionFailed => {
            Err(response_failure(resp, event))
        }
        EventType::SessionFinished => Ok(Some(TranslatorEvent::SessionFinished)),
        EventType::ConnectionFinished | EventType::SessionCanceled => {
            Err(DoubaoError::NormalClose)
        }
        EventType::SourceSubtitleStart | EventType::SourceSubtitleEnd => Ok(None),
        EventType::SourceSubtitleResponse => Ok(Some(TranslatorEvent::SourceText {
            text: resp.text.clone(),
            partial: false,
        })),
        EventType::TranslationSubtitleStart | EventType::TranslationSubtitleEnd => Ok(None),
        EventType::TranslationSubtitleResponse => Ok(Some(TranslatorEvent::TranslationText {
            text: resp.text.clone(),
            partial: false,
        })),
        EventType::TtsResponse => {
            if resp.data.is_empty() {
                Ok(None)
            } else {
                Ok(Some(TranslatorEvent::OutputAudio {
                    pcm16: resp.data.clone(),
                }))
            }
        }
        #[cfg(target_os = "macos")]
        EventType::TtsSentenceEnd | EventType::TtsEnded => {
            Ok(Some(TranslatorEvent::OutputAudioEnd))
        }
        #[cfg(not(target_os = "macos"))]
        EventType::TtsSentenceEnd | EventType::TtsEnded => Ok(None),
        EventType::TtsSentenceStart => Ok(None),
        EventType::UsageResponse => Ok(None),
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xingyi_protogen::common::ResponseMeta;

    fn glossary_term(source: &str, target: Option<&str>) -> GlossaryTerm {
        GlossaryTerm {
            source: source.into(),
            target: target.map(Into::into),
            source_language: "zh".into(),
            target_language: "en".into(),
            note: None,
        }
    }

    fn resp(event: EventType) -> TranslateResponse {
        TranslateResponse {
            response_meta: Some(ResponseMeta::default()),
            event: event as i32,
            ..Default::default()
        }
    }

    fn text_resp(event: EventType, text: &str) -> TranslateResponse {
        let mut r = resp(event);
        r.text = text.into();
        r
    }

    fn assert_source_event(event: &TranslatorEvent, expected_text: &str, expected_partial: bool) {
        match event {
            TranslatorEvent::SourceText { text, partial } => {
                assert_eq!(text, expected_text);
                assert_eq!(*partial, expected_partial);
            }
            other => panic!("unexpected event {other:?}"),
        }
    }

    fn assert_translation_event(
        event: &TranslatorEvent,
        expected_text: &str,
        expected_partial: bool,
    ) {
        match event {
            TranslatorEvent::TranslationText { text, partial } => {
                assert_eq!(text, expected_text);
                assert_eq!(*partial, expected_partial);
            }
            other => panic!("unexpected event {other:?}"),
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn sentence_end_reaches_macos_playback() {
        assert!(matches!(
            map_response(&resp(EventType::TtsSentenceEnd)).unwrap(),
            Some(TranslatorEvent::OutputAudioEnd)
        ));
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
        let mut client = DoubaoClient::new(DoubaoConfig::default());
        client.stream = Some(stream);
        let mut sender = client.split_audio_sender().unwrap();
        let samples = vec![0; 8 * 1024 * 1024];
        let send = sender.send_audio(&samples);
        tokio::pin!(send);
        assert!(tokio::time::timeout(Duration::from_millis(50), &mut send)
            .await
            .is_err());
        let mut response = resp(EventType::TtsResponse);
        response.data = vec![1, 0, 2, 0];
        server
            .send(WsMessage::Binary(response.encode_to_vec()))
            .await
            .unwrap();
        let event = tokio::time::timeout(Duration::from_secs(2), client.recv_event())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(event, TranslatorEvent::OutputAudio { pcm16 } if pcm16 == [1, 0, 2, 0]));
    }

    #[tokio::test]
    async fn finish_input_preserves_final_translation_and_audio() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            for expected in [vec![0; 640], vec![1, 0, 2, 0]] {
                let WsMessage::Binary(bytes) = ws.next().await.unwrap().unwrap() else { panic!("缺少音频包"); };
                let req = TranslateRequest::decode(bytes.as_slice()).unwrap();
                assert_eq!(req.event, EventType::TaskRequest as i32);
                assert_eq!(req.source_audio.unwrap().binary_data, expected);
            }
            let WsMessage::Binary(bytes) = ws.next().await.unwrap().unwrap() else { panic!("缺少结束请求"); };
            let finish = TranslateRequest::decode(bytes.as_slice()).unwrap();
            assert_eq!(finish.event, EventType::FinishSession as i32);
            let mut text = resp(EventType::TranslationSubtitleResponse);
            text.text = "最后一句".into();
            ws.send(WsMessage::Binary(text.encode_to_vec())).await.unwrap();
            let mut audio = resp(EventType::TtsResponse);
            audio.data = vec![1, 0, 2, 0];
            ws.send(WsMessage::Binary(audio.encode_to_vec())).await.unwrap();
            ws.send(WsMessage::Binary(resp(EventType::SessionFinished).encode_to_vec())).await.unwrap();
        });
        let (stream, _) = tokio_tungstenite::connect_async(format!("ws://{address}")).await.unwrap();
        let mut client = DoubaoClient::new(DoubaoConfig::default());
        client.stream = Some(stream);
        let mut sender = client.split_audio_sender().unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            sender.send_audio(&[0; 640]).await.unwrap();
            sender.send_audio(&[1, 0, 2, 0]).await.unwrap();
            sender.finish_input().await.unwrap();
            assert!(matches!(client.recv_event().await.unwrap(), TranslatorEvent::TranslationText { text, .. } if text == "最后一句"));
            assert!(matches!(client.recv_event().await.unwrap(), TranslatorEvent::OutputAudio { pcm16 } if pcm16 == [1, 0, 2, 0]));
            assert!(matches!(client.recv_event().await.unwrap(), TranslatorEvent::SessionFinished));
        }).await.unwrap();
        drop(sender);
        client.abort();
        server.await.unwrap();
    }

    #[test]
    fn translation_response_emits_translation_text() {
        let mut r = resp(EventType::TranslationSubtitleResponse);
        r.text = "你好".into();
        let ev = map_response(&r).unwrap().unwrap();
        match ev {
            TranslatorEvent::TranslationText { text, partial } => {
                assert_eq!(text, "你好");
                assert!(!partial);
            }
            _ => panic!("unexpected event"),
        }
    }

    #[test]
    fn doubao_glossary_builds_request_corpus_mapping() {
        let corpus = doubao_corpus_from_glossary(&[
            glossary_term(" 星译 ", Some(" Xingyi ")),
            glossary_term("火山引擎", Some("Volcengine")),
        ])
        .expect("non-empty glossary should create corpus");

        assert_eq!(
            corpus.glossary_list.get("星译").map(String::as_str),
            Some("Xingyi")
        );
        assert_eq!(
            corpus.glossary_list.get("火山引擎").map(String::as_str),
            Some("Volcengine")
        );
    }

    #[test]
    fn doubao_glossary_skips_empty_source_or_target_and_omits_empty_corpus() {
        assert!(doubao_corpus_from_glossary(&[]).is_none());
        assert!(doubao_corpus_from_glossary(&[
            glossary_term(" ", Some("Blank")),
            glossary_term("星译", Some(" ")),
            glossary_term("火山引擎", None),
        ])
        .is_none());
    }

    #[test]
    fn source_response_emits_source_text() {
        let mut r = resp(EventType::SourceSubtitleResponse);
        r.text = "hello".into();
        let ev = map_response(&r).unwrap().unwrap();
        match ev {
            TranslatorEvent::SourceText { text, partial } => {
                assert_eq!(text, "hello");
                assert!(!partial);
            }
            _ => panic!("unexpected event"),
        }
    }

    #[test]
    fn tts_response_with_audio_emits_output_audio() {
        let mut r = resp(EventType::TtsResponse);
        r.data = vec![1, 2, 3];
        let ev = map_response(&r).unwrap().unwrap();
        match ev {
            TranslatorEvent::OutputAudio { pcm16 } => assert_eq!(pcm16, vec![1, 2, 3]),
            _ => panic!("unexpected event"),
        }
    }

    #[test]
    fn tts_response_empty_is_silently_dropped() {
        let r = resp(EventType::TtsResponse);
        assert!(map_response(&r).unwrap().is_none());
    }

    #[test]
    fn session_finished_signals_results_complete() {
        let r = resp(EventType::SessionFinished);
        assert!(matches!(map_response(&r), Ok(Some(TranslatorEvent::SessionFinished))));
    }

    #[test]
    fn session_failed_signals_protocol_error() {
        let mut r = resp(EventType::SessionFailed);
        r.response_meta.as_mut().unwrap().status_code = 11200;
        r.response_meta.as_mut().unwrap().message = "denied".into();
        match map_response(&r) {
            Err(DoubaoError::SessionFailed { code, message }) => {
                assert_eq!(code, 11200);
                assert_eq!(message, "denied");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn start_session_ack_accepts_connection_or_session_started_only() {
        assert!(validate_start_session_ack(&resp(EventType::ConnectionStarted)).is_ok());
        assert!(validate_start_session_ack(&resp(EventType::SessionStarted)).is_ok());

        let unexpected = validate_start_session_ack(&resp(EventType::TranslationSubtitleResponse));
        assert!(matches!(
            unexpected,
            Err(DoubaoError::UnexpectedStartAck { .. })
        ));
    }

    #[test]
    fn start_session_ack_surfaces_first_frame_failures() {
        let mut session_failed = resp(EventType::SessionFailed);
        session_failed.response_meta.as_mut().unwrap().status_code = 11200;
        session_failed.response_meta.as_mut().unwrap().message = "denied".into();

        match validate_start_session_ack(&session_failed) {
            Err(DoubaoError::SessionFailed { code, message }) => {
                assert_eq!(code, 11200);
                assert_eq!(message, "denied");
            }
            other => panic!("unexpected {other:?}"),
        }

        let mut connection_failed = resp(EventType::ConnectionFailed);
        connection_failed
            .response_meta
            .as_mut()
            .unwrap()
            .status_code = 401;
        connection_failed.response_meta.as_mut().unwrap().message = "unauthorized".into();

        match validate_start_session_ack(&connection_failed) {
            Err(DoubaoError::SessionFailed { code, message }) => {
                assert_eq!(code, 401);
                assert!(message.contains("ConnectionFailed"));
                assert!(message.contains("unauthorized"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn stateless_map_drops_internal_lifecycle_events() {
        for ev in [
            EventType::SourceSubtitleStart,
            EventType::SourceSubtitleEnd,
            EventType::TranslationSubtitleStart,
            EventType::TranslationSubtitleEnd,
            EventType::TtsSentenceStart,
            #[cfg(not(target_os = "macos"))]
            EventType::TtsSentenceEnd,
            #[cfg(not(target_os = "macos"))]
            EventType::TtsEnded,
            EventType::UsageResponse,
        ] {
            let r = resp(ev);
            assert!(map_response(&r).unwrap().is_none(), "event {:?}", ev);
        }
    }

    #[test]
    fn source_subtitle_lifecycle_emits_partial_updates_then_final_line() {
        let mut client = DoubaoClient::new(DoubaoConfig::default());

        assert!(client
            .handle_response(&resp(EventType::SourceSubtitleStart))
            .unwrap()
            .is_empty());

        let events = client
            .handle_response(&text_resp(EventType::SourceSubtitleResponse, "hello"))
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_source_event(&events[0], "hello", true);

        let events = client
            .handle_response(&text_resp(EventType::SourceSubtitleResponse, "world"))
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_source_event(&events[0], "hello world", true);

        let events = client
            .handle_response(&resp(EventType::SourceSubtitleEnd))
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_source_event(&events[0], "hello world", false);
    }

    #[test]
    fn translation_subtitle_lifecycle_handles_cumulative_responses() {
        let mut client = DoubaoClient::new(DoubaoConfig::default());

        assert!(client
            .handle_response(&resp(EventType::TranslationSubtitleStart))
            .unwrap()
            .is_empty());

        let events = client
            .handle_response(&text_resp(EventType::TranslationSubtitleResponse, "hello"))
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_translation_event(&events[0], "hello", true);

        let events = client
            .handle_response(&text_resp(
                EventType::TranslationSubtitleResponse,
                "hello world",
            ))
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_translation_event(&events[0], "hello world", true);

        let events = client
            .handle_response(&resp(EventType::TranslationSubtitleEnd))
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_translation_event(&events[0], "hello world", false);
    }

    #[test]
    fn subtitle_response_without_start_keeps_legacy_final_behavior() {
        let mut client = DoubaoClient::new(DoubaoConfig::default());

        let events = client
            .handle_response(&text_resp(EventType::SourceSubtitleResponse, "orphan"))
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_source_event(&events[0], "orphan", false);

        let events = client
            .handle_response(&text_resp(
                EventType::TranslationSubtitleResponse,
                "孤立字幕",
            ))
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_translation_event(&events[0], "孤立字幕", false);
    }

    #[test]
    fn source_and_translation_lifecycle_state_is_independent() {
        let mut client = DoubaoClient::new(DoubaoConfig::default());

        assert!(client
            .handle_response(&resp(EventType::SourceSubtitleStart))
            .unwrap()
            .is_empty());
        assert!(client
            .handle_response(&resp(EventType::TranslationSubtitleStart))
            .unwrap()
            .is_empty());

        let source = client
            .handle_response(&text_resp(EventType::SourceSubtitleResponse, "你好"))
            .unwrap();
        assert_eq!(source.len(), 1);
        assert_source_event(&source[0], "你好", true);

        let translation = client
            .handle_response(&text_resp(EventType::TranslationSubtitleResponse, "hello"))
            .unwrap();
        assert_eq!(translation.len(), 1);
        assert_translation_event(&translation[0], "hello", true);

        let source = client
            .handle_response(&text_resp(EventType::SourceSubtitleResponse, "世界"))
            .unwrap();
        assert_eq!(source.len(), 1);
        assert_source_event(&source[0], "你好世界", true);

        let translation = client
            .handle_response(&text_resp(EventType::TranslationSubtitleResponse, "world"))
            .unwrap();
        assert_eq!(translation.len(), 1);
        assert_translation_event(&translation[0], "hello world", true);

        let source = client
            .handle_response(&resp(EventType::SourceSubtitleEnd))
            .unwrap();
        assert_eq!(source.len(), 1);
        assert_source_event(&source[0], "你好世界", false);

        let translation = client
            .handle_response(&resp(EventType::TranslationSubtitleEnd))
            .unwrap();
        assert_eq!(translation.len(), 1);
        assert_translation_event(&translation[0], "hello world", false);
    }

    #[test]
    fn next_start_flushes_unfinished_subtitle() {
        let mut client = DoubaoClient::new(DoubaoConfig::default());

        assert!(client
            .handle_response(&resp(EventType::SourceSubtitleStart))
            .unwrap()
            .is_empty());
        let events = client
            .handle_response(&text_resp(EventType::SourceSubtitleResponse, "unfinished"))
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_source_event(&events[0], "unfinished", true);

        let events = client
            .handle_response(&resp(EventType::SourceSubtitleStart))
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_source_event(&events[0], "unfinished", false);
    }

    #[test]
    fn empty_lifecycle_does_not_emit_empty_line() {
        let mut client = DoubaoClient::new(DoubaoConfig::default());

        assert!(client
            .handle_response(&resp(EventType::TranslationSubtitleStart))
            .unwrap()
            .is_empty());
        assert!(client
            .handle_response(&resp(EventType::TranslationSubtitleEnd))
            .unwrap()
            .is_empty());
    }
}
