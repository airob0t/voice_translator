#![forbid(unsafe_code)]

use std::time::Instant;
use std::{thread, time::Duration};

use anyhow::Context as _;
#[cfg(not(target_os = "macos"))]
use parking_lot::Mutex as ParkingMutex;
use tokio::sync::{mpsc, oneshot};
#[cfg(target_os = "macos")]
use tokio::task::JoinHandle;
#[cfg(any(target_os = "macos", test))]
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use xingyi_audio::{
    i16_to_pcm16le, QWEN_OUTPUT_SAMPLE_RATE, TARGET_SAMPLE_RATE,
};
#[cfg(not(target_os = "macos"))]
use xingyi_audio::{
    build_output_stream, default_output_format, output_buffer_for_model, AudioStreamFormat,
    OutputAudioProcessor, TimedPcmBuffer,
};
#[cfg(target_os = "windows")]
use xingyi_audio::{WINDOWS_VIRTUAL_MIC_OUTPUT_DEVICE, WINDOWS_VIRTUAL_SPEAKER_INPUT_DEVICE};
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos::{PlaybackSink, VirtualMicSink};
#[cfg(any(target_os = "macos", test))]
use xingyi_audio::StreamingPcmResampler;
use xingyi_core::{ModelType, TranslatorEvent};
#[cfg(target_os = "macos")]
use xingyi_macos_shm::RingClient;

use super::{make_client, session_config_for, SessionContext};

mod input;
mod output;
mod uplink;
use input::{capture_channel, RunningInput};
#[cfg(not(target_os = "macos"))]
use output::{wait_for_output, OutputProgress, PendingPcm};

const PREPARE_TIMEOUT: Duration = Duration::from_secs(5);
const CONFIGURE_TIMEOUT: Duration = Duration::from_secs(15);
// 播放队列最多 5 秒，另为设备回调、重采样尾部和调度留出余量；
// 已收到但尚未入队的 PCM 按剩余媒体时长追加预算。
const OUTPUT_DRAIN_TIMEOUT: Duration = Duration::from_secs(8);
const OUTPUT_STALL_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(any(target_os = "macos", test))]
const SHM_TICK: Duration = Duration::from_millis(10);
#[cfg(any(target_os = "macos", test))]
const SHM_STATS_INTERVAL_TICKS: u64 = 500;
const STATUS_EVERY_AUDIO_CHUNKS: u64 = 100;

#[derive(Debug, Clone, Copy)]
pub(super) enum InputKind {
    PhysicalMicrophone,
    VirtualSpeaker,
}

#[derive(Debug, Clone, Copy)]
pub(super) enum OutputKind {
    PhysicalSpeaker,
    VirtualMicrophone,
}

#[derive(Debug, Clone)]
pub(super) struct LanguagePair {
    source: String,
    target: String,
}

impl LanguagePair {
    pub(super) fn new(source: impl Into<String>, target: impl Into<String>) -> Self {
        Self {
            source: source.into(),
            target: target.into(),
        }
    }
}

pub(super) async fn run_pipeline(
    ctx: SessionContext,
    label: &'static str,
    input_kind: InputKind,
    output_kind: OutputKind,
    pair: LanguagePair,
) -> Result<(), anyhow::Error> {
    // 输出直接响应用户停止；输入和网络仍完成有界协议收尾。
    let input_token = ctx.token.child_token();
    let output_token = ctx.stop_requested.child_token();
    let _input_guard = input_token.clone().drop_guard();
    let _output_guard = output_token.clone().drop_guard();
    status(&ctx, label, format!("准备音频链路：{} → {}", pair.source, pair.target)).await;

    let prepare_output = OutputSink::new(&ctx, label, output_kind, output_token.clone());
    let mut output = tokio::select! {
        biased;
        _ = ctx.token.cancelled() => return Ok(()),
        _ = ctx.stop_requested.cancelled() => return Ok(()),
        result = tokio::time::timeout(PREPARE_TIMEOUT, prepare_output) => match result {
            Ok(Ok(output)) => output,
            result => {
                let message = match result {
                    Ok(Err(err)) => format!("初始化输出失败: {err}"),
                    Err(_) => "初始化输出超过 5 秒，已取消".into(),
                    _ => unreachable!(),
                };
                ctx.fail(prefixed(label, &message)).await;
                return Err(anyhow::anyhow!(message));
            }
        }
    };

    let (writer, mut audio_rx, mut faults) = capture_channel();
    let capture = writer.control.clone();
    let prepare_input = RunningInput::start(&ctx, input_kind, writer, input_token.clone());
    let input_result = tokio::select! {
        biased;
        _ = ctx.token.cancelled() => Ok(None),
        _ = ctx.stop_requested.cancelled() => Ok(None),
        result = tokio::time::timeout(PREPARE_TIMEOUT, prepare_input) => {
            result.unwrap_or_else(|_| Err(anyhow::anyhow!("初始化输入超过 5 秒，已取消"))).map(Some)
        }
    };
    let input = match input_result {
        Ok(Some(input)) => input,
        other => {
            input_token.cancel();
            output_token.cancel();
            output.shutdown().await;
            return match other {
                Ok(None) => Ok(()),
                Err(err) => {
                    ctx.fail(prefixed(label, format!("启动音频输入失败: {err}"))).await;
                    Err(err)
                }
                Ok(Some(_)) => unreachable!(),
            };
        }
    };

    let mut client = make_client(&ctx);
    let config = session_config_for(ctx.req(), &pair.source, &pair.target);
    let operation = async {
        status(&ctx, label, format!("正在连接{}", ctx.protocol_label())).await;
        let configure = async {
            client.connect().await?;
            client.start_session(config).await
        };
        tokio::select! {
            biased;
            _ = ctx.stop_requested.cancelled() => return Ok(()),
            result = tokio::time::timeout(CONFIGURE_TIMEOUT, configure) => {
                result.map_err(|_| anyhow::anyhow!("连接或配置翻译服务超过 15 秒"))??;
            }
        }
        // 准备期间只验证设备并丢弃会话前采样；会话就绪后才接受上行数据。
        capture.activate();
        status(&ctx, label, "翻译链路已启动，等待音频/译文事件".to_string()).await;
        let outcome = uplink::pump_events(&ctx, label, client.as_mut(), &mut audio_rx, &capture,
            &mut output).await?;
        // 接收结束后关闭采集；用户停止后的译音已被丢弃，不再等待播放。
        capture.stop();
        input_token.cancel();
        audio_rx.close();
        if let uplink::ReceiveOutcome::Incomplete(message) = &outcome {
            client.abort();
            status(&ctx, label, format!("收尾提示：{message}")).await;
        } else if let Err(err) = client.close().await {
            // 结果收齐后释放网络会话；用户停止时播放已经中断。
            tracing::warn!(route = label, error = %xingyi_privacy::sanitize(&err.to_string()), "结果收齐后关闭连接失败");
        }
        let drain_timeout = output.drain_timeout();
        let drained = tokio::select! {
            biased;
            _ = ctx.stop_requested.cancelled() => None,
            result = tokio::time::timeout(drain_timeout, output.drain()) => Some(result),
        };
        if ctx.stop_requested.is_cancelled() {
            output.interrupt();
        } else if let Some(result) = drained {
            result.map_err(|_| anyhow::anyhow!("已收到的译音未在播放期限内排空，请检查输出设备"))??;
        }
        Ok::<(), anyhow::Error>(())
    };
    let result = tokio::select! {
        biased;
        _ = ctx.token.cancelled() => Ok(()),
        error = async {
            loop {
                if let Some(message) = faults.borrow().clone() { break message; }
                if faults.changed().await.is_err() { break "音频采集状态通道已关闭".into(); }
            }
        } => Err(anyhow::anyhow!(error)),
        result = operation => result,
    };

    // 超时会丢弃整个操作及发送端；释放剩余连接两半，绝不续写超时的帧。
    capture.stop();
    input_token.cancel();
    output.interrupt();
    client.abort();
    if let Err(err) = &result { ctx.fail(prefixed(label, format!("{err:#}"))).await; }
    input.stop().await;
    output.shutdown().await;
    if result.is_ok() && !ctx.token.is_cancelled() {
        status(&ctx, label, "通道收尾完成".to_string()).await;
    }
    result
}

async fn handle_translator_event(
    ctx: &SessionContext,
    label: &str,
    event: TranslatorEvent,
    output: &mut OutputSink,
    output_rate: u32,
    received_audio_chunks: &mut u64,
) -> Result<(), anyhow::Error> {
    match event {
        #[cfg(target_os = "macos")]
        TranslatorEvent::OutputAudioEnd => {
            let result = tokio::select! {
                biased;
                _ = ctx.stop_requested.cancelled() => None,
                result = output.finish_segment() => Some(result),
            };
            if ctx.stop_requested.is_cancelled() {
                output.interrupt();
            } else if let Some(result) = result {
                result?;
            }
        }
        TranslatorEvent::OutputAudio { pcm16 } => {
            let result = tokio::select! {
                biased;
                _ = ctx.stop_requested.cancelled() => None,
                result = output.push_pcm16le(&pcm16, output_rate) => Some(result),
            };
            if ctx.stop_requested.is_cancelled() {
                output.interrupt();
                return Ok(());
            }
            if let Some(result) = result {
                result.with_context(|| "写入翻译音频输出失败")?;
            }
            *received_audio_chunks += 1;
            if *received_audio_chunks == 1
                || *received_audio_chunks % STATUS_EVERY_AUDIO_CHUNKS == 0
            {
                status(
                    ctx,
                    label,
                    format!("已收到翻译音频块 x{}", *received_audio_chunks),
                )
                .await;
            }
        }
        TranslatorEvent::SessionFinished => {},
        TranslatorEvent::Error { message } => return Err(anyhow::anyhow!(message)),
        TranslatorEvent::Status { message } => {
            status(ctx, label, message).await;
        }
        TranslatorEvent::SourceText { text, partial } => {
            ctx.emit(TranslatorEvent::SourceText {
                text: channel_text(label, text),
                partial,
            })
            .await;
        }
        TranslatorEvent::TranslationText { text, partial } => {
            ctx.emit(TranslatorEvent::TranslationText {
                text: channel_text(label, text),
                partial,
            })
            .await;
        }
    }
    Ok(())
}

fn upstream_output_rate(model: ModelType) -> u32 {
    match model {
        ModelType::Doubao => TARGET_SAMPLE_RATE,
        ModelType::Qwen => QWEN_OUTPUT_SAMPLE_RATE,
    }
}

async fn status(ctx: &SessionContext, label: &str, message: String) {
    ctx.status(prefixed(label, message)).await;
}

fn prefixed(label: &str, message: impl Into<String>) -> String {
    format!("[{label}] {}", message.into())
}

fn channel_text(label: &str, text: String) -> String {
    if label.starts_with("双向-") {
        prefixed(label, text)
    } else {
        text
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VirtualSpeakerRoute {
    #[cfg(target_os = "macos")]
    SharedMemory,
    #[cfg(target_os = "windows")]
    AudioInputDevice(&'static str),
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg(not(target_os = "macos"))]
enum VirtualMicrophoneRoute {
    #[cfg(target_os = "windows")]
    AudioOutputDevice(&'static str),
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    Unsupported,
}

fn virtual_speaker_route() -> VirtualSpeakerRoute {
    #[cfg(target_os = "macos")]
    {
        VirtualSpeakerRoute::SharedMemory
    }

    #[cfg(target_os = "windows")]
    {
        VirtualSpeakerRoute::AudioInputDevice(WINDOWS_VIRTUAL_SPEAKER_INPUT_DEVICE)
    }

    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        VirtualSpeakerRoute::Unsupported
    }
}

#[cfg(not(target_os = "macos"))]
fn virtual_microphone_route() -> VirtualMicrophoneRoute {
    #[cfg(target_os = "windows")]
    {
        VirtualMicrophoneRoute::AudioOutputDevice(WINDOWS_VIRTUAL_MIC_OUTPUT_DEVICE)
    }

    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        VirtualMicrophoneRoute::Unsupported
    }
}

enum OutputSink {
    PhysicalSpeaker(PlaybackSink),
    VirtualMicrophone(VirtualMicSink),
    #[cfg(test)]
    Memory(Vec<Vec<u8>>),
    #[cfg(test)]
    Backpressured(output::BackpressuredOutput),
}

impl OutputSink {
    fn interrupt(&mut self) {
        match self {
            Self::PhysicalSpeaker(sink) => sink.interrupt(),
            Self::VirtualMicrophone(sink) => sink.interrupt(),
            #[cfg(test)]
            Self::Memory(chunks) => chunks.clear(),
            #[cfg(test)]
            Self::Backpressured(sink) => sink.interrupt(),
        }
    }

    async fn new(
        ctx: &SessionContext,
        label: &'static str,
        kind: OutputKind,
        token: CancellationToken,
    ) -> Result<Self, anyhow::Error> {
        match kind {
            OutputKind::PhysicalSpeaker => {
                let sink = PlaybackSink::new(
                    ctx.req().model,
                    ctx.req().output_device.as_deref(),
                    token,
                )
                .await?;
                status(
                    ctx,
                    label,
                    format!(
                        "物理扬声器输出已启动：{} Hz / {} ch",
                        sink.format.sample_rate, sink.format.channels
                    ),
                )
                .await;
                Ok(Self::PhysicalSpeaker(sink))
            }
            OutputKind::VirtualMicrophone => {
                let sink = VirtualMicSink::new(ctx.clone(), label, token).await?;
                status(ctx, label, "虚拟麦克风输出已启动".to_string()).await;
                Ok(Self::VirtualMicrophone(sink))
            }
        }
    }

    async fn push_pcm16le(&mut self, pcm16: &[u8], input_rate: u32) -> Result<(), anyhow::Error> {
        match self {
            Self::PhysicalSpeaker(sink) => sink.push_pcm16le(pcm16, input_rate).await,
            Self::VirtualMicrophone(sink) => sink.push_pcm16le(pcm16, input_rate).await,
            #[cfg(test)]
            Self::Memory(chunks) => { chunks.push(pcm16.to_vec()); Ok(()) },
            #[cfg(test)]
            Self::Backpressured(sink) => sink.push_pcm16le(pcm16, input_rate).await,
        }
    }

    #[cfg(target_os = "macos")]
    async fn finish_segment(&mut self) -> Result<(), anyhow::Error> {
        match self {
            Self::PhysicalSpeaker(sink) => sink.finish_segment().await,
            Self::VirtualMicrophone(sink) => sink.finish_segment().await,
            #[cfg(test)]
            Self::Memory(_) => Ok(()),
            #[cfg(test)]
            Self::Backpressured(sink) => sink.drain().await,
        }
    }

    fn drain_timeout(&self) -> Duration {
        let pending = match self {
            Self::PhysicalSpeaker(sink) => sink.pending_duration(),
            Self::VirtualMicrophone(sink) => sink.pending_duration(),
            #[cfg(test)]
            Self::Memory(_) => Duration::ZERO,
            #[cfg(test)]
            Self::Backpressured(sink) => sink.pending_duration(),
        };
        OUTPUT_DRAIN_TIMEOUT.saturating_add(pending)
    }

    async fn drain(&mut self) -> Result<(), anyhow::Error> {
        match self {
            Self::PhysicalSpeaker(sink) => sink.drain().await,
            Self::VirtualMicrophone(sink) => sink.drain().await,
            #[cfg(test)]
            Self::Memory(_) => Ok(()),
            #[cfg(test)]
            Self::Backpressured(sink) => sink.drain().await,
        }
    }

    async fn shutdown(self) {
        match self {
            Self::PhysicalSpeaker(sink) => sink.shutdown().await,
            Self::VirtualMicrophone(sink) => sink.shutdown().await,
            #[cfg(test)]
            Self::Memory(_) => {},
            #[cfg(test)]
            Self::Backpressured(_) => {},
        }
    }
}

#[cfg(not(target_os = "macos"))]
struct ThreadedOutput {
    handle: thread::JoinHandle<()>,
    callback_frames: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

#[cfg(not(target_os = "macos"))]
impl ThreadedOutput {
    async fn start(
        device_name: Option<&str>,
        buffer: std::sync::Arc<ParkingMutex<TimedPcmBuffer>>,
        token: CancellationToken,
    ) -> Result<(Self, AudioStreamFormat), anyhow::Error> {
        let device_name = device_name.map(str::to_owned);
        let (ready_tx, ready_rx) = oneshot::channel::<Result<AudioStreamFormat, String>>();
        let callback_frames = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed_frames = callback_frames.clone();
        let handle = thread::Builder::new()
            .name("xingyi-cpal-output".into())
            .spawn(move || {
                let format = match default_output_format(device_name.as_deref()) {
                    Ok(format) => format,
                    Err(err) => {
                        let _ = ready_tx.send(Err(err.to_string()));
                        return;
                    }
                };
                let buffer_for_stream = buffer;
                let callback_token = token.clone();
                let mut stream = match build_output_stream(device_name.as_deref(), move |out| {
                    observed_frames.fetch_max(out.len(), std::sync::atomic::Ordering::Release);
                    let mut buffer = buffer_for_stream.lock();
                    if !callback_token.is_cancelled() {
                        buffer.pop_for_playback(out, Instant::now());
                    }
                    if callback_token.is_cancelled() {
                        buffer.clear();
                        out.fill(0);
                    }
                }) {
                    Ok(stream) => stream,
                    Err(err) => {
                        let _ = ready_tx.send(Err(err.to_string()));
                        return;
                    }
                };
                if token.is_cancelled() || ready_tx.is_closed() { return; }
                if let Err(err) = stream.play() {
                    let _ = ready_tx.send(Err(err.to_string()));
                    return;
                }
                if ready_tx.send(Ok(format)).is_err() { return; }
                while !token.is_cancelled() {
                    thread::sleep(Duration::from_millis(50));
                }
                drop(stream);
            })
            .with_context(|| "启动物理扬声器线程失败")?;

        match ready_rx
            .await
            .map_err(|_| anyhow::anyhow!("物理扬声器线程在就绪前退出"))?
        {
            Ok(format) => Ok((Self { handle, callback_frames }, format)),
            Err(err) => {
                join_thread(handle).await;
                Err(anyhow::anyhow!(err))
            }
        }
    }

    async fn shutdown(self) {
        join_thread(self.handle).await;
    }
}

async fn join_thread(handle: thread::JoinHandle<()>) {
    // 原生设备调用不可强杀；停止不无限等待，迟到的线程会自行释放设备。
    let deadline = Instant::now() + Duration::from_secs(1);
    while !handle.is_finished() {
        if Instant::now() >= deadline {
            tracing::warn!("音频线程未在 1 秒内退出，等待原生设备调用返回后释放");
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let _ = handle.join();
}

#[cfg(not(target_os = "macos"))]
struct PlaybackSink {
    buffer: std::sync::Arc<ParkingMutex<TimedPcmBuffer>>,
    processor: OutputAudioProcessor,
    pending: PendingPcm,
    wait_progress: OutputProgress,
    token: CancellationToken,
    format: AudioStreamFormat,
    stream_thread: ThreadedOutput,
}

#[cfg(not(target_os = "macos"))]
impl PlaybackSink {
    fn interrupt(&mut self) {
        self.token.cancel();
        self.pending = PendingPcm::default();
        self.wait_progress = OutputProgress::default();
        self.processor.reset();
        self.buffer.lock().clear();
    }

    async fn new(
        model: ModelType,
        device_name: Option<&str>,
        token: CancellationToken,
    ) -> Result<Self, anyhow::Error> {
        let initial_buffer = TimedPcmBuffer::startup_silence();
        let buffer = std::sync::Arc::new(ParkingMutex::new(initial_buffer));
        let (stream_thread, format) = ThreadedOutput::start(device_name, buffer.clone(), token.clone())
            .await
            .with_context(|| "启动物理扬声器输出流失败")?;
        {
            let mut guard = buffer.lock();
            *guard = output_buffer_for_model(model, format.sample_rate);
        }
        let processor = OutputAudioProcessor::new(TARGET_SAMPLE_RATE, format.sample_rate)?;
        Ok(Self {
            buffer,
            processor,
            pending: PendingPcm::default(),
            wait_progress: OutputProgress::default(),
            token,
            format,
            stream_thread,
        })
    }

    async fn flush_pending(&mut self) -> Result<(), anyhow::Error> {
        let buffer = &self.buffer;
        self.pending.flush(&self.token, |samples| {
            Ok(buffer.lock().push_available(samples, Instant::now()))
        }).await
    }

    fn pending_duration(&self) -> Duration {
        self.pending.duration(self.format.sample_rate)
    }

    async fn push_pcm16le(&mut self, pcm16: &[u8], input_rate: u32) -> Result<(), anyhow::Error> {
        let output = self
            .processor
            .process(pcm16, input_rate, self.format.sample_rate)
            .with_context(|| "转换到物理扬声器采样率失败")?;
        self.pending.append(output);
        self.flush_pending().await
    }

    async fn drain(&mut self) -> Result<(), anyhow::Error> {
        self.flush_pending().await?;
        let tail = self.processor.finish_segment()?;
        self.pending.append(tail);
        self.flush_pending().await?;
        let buffer = &self.buffer;
        wait_for_output(&mut self.wait_progress, &self.token, || {
            let frames = buffer.lock().pending_frames();
            Ok((frames == 0, frames))
        }).await?;
        let frames = self.stream_thread.callback_frames.load(std::sync::atomic::Ordering::Acquire);
        tokio::time::sleep(Duration::from_secs_f64(frames as f64 / self.format.sample_rate as f64)).await;
        Ok(())
    }

    async fn shutdown(self) {
        self.stream_thread.shutdown().await;
    }
}

#[cfg(not(target_os = "macos"))]
struct VirtualMicSink {
    inner: VirtualMicSinkInner,
}

#[cfg(not(target_os = "macos"))]
enum VirtualMicSinkInner {
    #[cfg(target_os = "windows")]
    AudioOutput(PlaybackSink),
}

#[cfg(not(target_os = "macos"))]
impl VirtualMicSink {
    fn interrupt(&mut self) {
        match &mut self.inner {
            #[cfg(target_os = "windows")]
            VirtualMicSinkInner::AudioOutput(sink) => sink.interrupt(),
        }
    }

    async fn new(ctx: SessionContext, label: &'static str, token: CancellationToken) -> Result<Self, anyhow::Error> {
        match virtual_microphone_route() {
            #[cfg(target_os = "windows")]
            VirtualMicrophoneRoute::AudioOutputDevice(device_name) => {
                let sink = PlaybackSink::new(ctx.req().model, Some(device_name), token)
                    .await
                    .with_context(|| format!("启动 {device_name} 输出失败"))?;
                status(&ctx, label, format!("虚拟麦克风输出设备：{device_name}")).await;
                Ok(Self {
                    inner: VirtualMicSinkInner::AudioOutput(sink),
                })
            }
            #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
            VirtualMicrophoneRoute::Unsupported => {
                anyhow::bail!("当前平台暂不支持虚拟麦克风输出")
            }
        }
    }

    async fn push_pcm16le(&mut self, pcm16: &[u8], input_rate: u32) -> Result<(), anyhow::Error> {
        match &mut self.inner {
            #[cfg(target_os = "windows")]
            VirtualMicSinkInner::AudioOutput(sink) => sink.push_pcm16le(pcm16, input_rate).await,
        }
    }

    async fn drain(&mut self) -> Result<(), anyhow::Error> {
        match &mut self.inner {
            #[cfg(target_os = "windows")]
            VirtualMicSinkInner::AudioOutput(sink) => sink.drain().await,
        }
    }

    fn pending_duration(&self) -> Duration {
        match &self.inner {
            #[cfg(target_os = "windows")]
            VirtualMicSinkInner::AudioOutput(sink) => sink.pending_duration(),
        }
    }

    async fn shutdown(self) {
        match self.inner {
            #[cfg(target_os = "windows")]
            VirtualMicSinkInner::AudioOutput(sink) => sink.shutdown().await,
        }
    }
}

#[cfg(any(target_os = "macos", test))]
fn speaker_read_frames(queued_frames: usize, frames_per_tick: usize) -> usize {
    let catch_up = queued_frames
        .saturating_sub(frames_per_tick.saturating_mul(2))
        .min(frames_per_tick);
    frames_per_tick.saturating_add(catch_up)
}

#[cfg(any(target_os = "macos", test))]
fn frames_for_duration(sample_rate: u32, duration: Duration) -> usize {
    ((sample_rate as u128 * duration.as_millis()) / 1000).max(1) as usize
}

#[cfg(any(target_os = "macos", test))]
fn frames_per_tick(sample_rate: u32, tick: Duration) -> usize {
    frames_for_duration(sample_rate, tick)
}

/// Validate a sample rate reported by the external audio driver via shared
/// memory before using it to size buffers / build resamplers. A zero value
/// (uninitialized driver state) would otherwise create a zero-capacity buffer
/// that silently drops all audio; an absurd value would force a huge allocation.
#[cfg(any(target_os = "macos", test))]
fn checked_sample_rate(rate: u32) -> Result<u32, anyhow::Error> {
    if rate == TARGET_SAMPLE_RATE {
        Ok(rate)
    } else {
        anyhow::bail!("虚拟音频设备采样率为 {rate} Hz，驱动必须固定为 {TARGET_SAMPLE_RATE} Hz；请重新安装并重启音频驱动")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upstream_rates_match_provider_contracts() {
        assert_eq!(upstream_output_rate(ModelType::Doubao), TARGET_SAMPLE_RATE);
        assert_eq!(
            upstream_output_rate(ModelType::Qwen),
            QWEN_OUTPUT_SAMPLE_RATE
        );
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn tick_size_matches_driver_rate() {
        assert_eq!(frames_per_tick(16_000, SHM_TICK), 160);
        assert_eq!(frames_per_tick(1, Duration::from_millis(1)), 1);
    }

    #[test]
    fn accepts_only_fixed_driver_sample_rate() {
        assert!(checked_sample_rate(0).is_err());
        assert!(checked_sample_rate(1_000_000).is_err());
        assert_eq!(checked_sample_rate(16_000).unwrap(), 16_000);
        assert!(checked_sample_rate(48_000).is_err());
    }

    #[test]
    fn speaker_reader_catches_up_at_a_bounded_rate() {
        assert_eq!(speaker_read_frames(0, 160), 160);
        assert_eq!(speaker_read_frames(320, 160), 160);
        assert_eq!(speaker_read_frames(400, 160), 240);
        assert_eq!(speaker_read_frames(1_000, 160), 320);
    }

    #[test]
    fn bidirectional_text_is_labeled() {
        assert_eq!(
            channel_text("双向-麦克风", "hello".into()),
            "[双向-麦克风] hello"
        );
        assert_eq!(channel_text("单麦克风", "hello".into()), "hello");
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn windows_virtual_routes_use_vb_cable_endpoints() {
        assert_eq!(
            virtual_speaker_route(),
            VirtualSpeakerRoute::AudioInputDevice(WINDOWS_VIRTUAL_SPEAKER_INPUT_DEVICE)
        );
        assert_eq!(
            virtual_microphone_route(),
            VirtualMicrophoneRoute::AudioOutputDevice(WINDOWS_VIRTUAL_MIC_OUTPUT_DEVICE)
        );
    }
}
