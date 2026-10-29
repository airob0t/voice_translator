//! macOS 输出由消费者时钟驱动，保持 PCM 样本顺序与时长。
use super::{
    checked_sample_rate, join_thread, SessionContext, SHM_STATS_INTERVAL_TICKS,
    SHM_TICK,
};
use super::output::{wait_for_output, OutputProgress, PendingPcm};
use anyhow::Context as _;
use std::{
    sync::{Arc, atomic::{AtomicUsize, Ordering}},
    thread,
    time::{Duration, Instant},
};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant as TokioInstant, MissedTickBehavior};
use tokio_util::sync::CancellationToken;
use xingyi_audio::{
    build_macos_output_stream, default_output_format, pcm_output_queue, AudioStreamFormat,
    OutputAudioProcessor, PcmConsumer, PcmProducer, TARGET_SAMPLE_RATE,
};
use xingyi_core::ModelType;
use xingyi_macos_shm::{RingClient, RingStatus};

struct QueuedOutput {
    producer: PcmProducer,
    processor: OutputAudioProcessor,
    pending: PendingPcm,
    wait_progress: OutputProgress,
    rate: u32,
    token: CancellationToken,
}
impl QueuedOutput {
    fn discard_pending(&mut self) {
        self.pending = PendingPcm::default();
        self.wait_progress = OutputProgress::default();
        self.processor.discard_playback();
    }

    fn interrupt(&mut self) {
        self.token.cancel();
        self.discard_pending();
        self.processor.reset();
    }

    fn prepare_pcm16le(&mut self, pcm: &[u8], rate: u32) -> Result<(), anyhow::Error> {
        let samples = self.processor.process(pcm, rate, self.rate)?;
        self.pending.append(samples);
        Ok(())
    }

    async fn flush_pending(&mut self) -> Result<(), anyhow::Error> {
        let producer = &mut self.producer;
        self.pending.flush(&self.token, |samples| {
            if producer.is_closed() {
                anyhow::bail!("音频输出已关闭");
            }
            Ok(producer.push(samples))
        }).await
    }
    async fn push_pcm16le(&mut self, pcm: &[u8], rate: u32) -> Result<(), anyhow::Error> {
        self.prepare_pcm16le(pcm, rate)?;
        self.flush_pending().await
    }
    async fn finish_segment(&mut self) -> Result<(), anyhow::Error> {
        self.flush_pending().await?;
        let tail = self.processor.finish_segment()?;
        self.pending.append(tail);
        self.flush_pending().await?;
        let producer = &mut self.producer;
        wait_for_output(&mut self.wait_progress, &self.token, || {
            if producer.is_closed() {
                anyhow::bail!("音频输出已关闭");
            }
            Ok((producer.finish_segment(), producer.read_position()))
        }).await
    }
    async fn drain(&mut self) -> Result<(), anyhow::Error> {
        self.finish_segment().await?;
        let producer = &self.producer;
        wait_for_output(&mut self.wait_progress, &self.token, || {
            if producer.is_closed() {
                anyhow::bail!("音频输出已关闭");
            }
            Ok((producer.is_drained(), producer.read_position()))
        }).await
    }
}

fn render_playback(consumer: &mut PcmConsumer, out: &mut [i16], token: &CancellationToken) {
    if !token.is_cancelled() {
        consumer.render(out, Instant::now());
    }
    // 也检查渲染期间到来的停止；不等待持有设备的线程退出才静音。
    if token.is_cancelled() {
        consumer.discard_pending();
        out.fill(0);
    }
}

pub(super) struct PlaybackSink {
    pub(super) format: AudioStreamFormat,
    output: QueuedOutput,
    thread: thread::JoinHandle<()>,
    callback_frames: Arc<AtomicUsize>,
}
impl PlaybackSink {
    pub(super) async fn new(
        model: ModelType,
        device: Option<&str>,
        token: CancellationToken,
    ) -> Result<Self, anyhow::Error> {
        let device = device.map(str::to_owned);
        let thread_token = token.clone();
        let (ready_tx, ready_rx) = oneshot::channel();
        let thread = thread::Builder::new()
            .name("xingyi-coreaudio-output".into())
            .spawn(move || {
                let setup = || -> Result<_, anyhow::Error> {
                    let format = default_output_format(device.as_deref())?;
                    let (producer, mut consumer) = pcm_output_queue(model, format.sample_rate);
                    let callback_token = thread_token.clone();
                    let mut stream =
                        build_macos_output_stream(device.as_deref(), format.clone(), move |out| {
                            render_playback(&mut consumer, out, &callback_token);
                        })?;
                    if thread_token.is_cancelled() || ready_tx.is_closed() {
                        anyhow::bail!("音频输出初始化已取消");
                    }
                    stream.play()?;
                    Ok((stream, producer, format))
                };
                match setup() {
                    Ok((stream, producer, format)) => {
                        let callback_frames = stream.callback_frames();
                        if ready_tx.send(Ok((producer, format, callback_frames))).is_ok() {
                            while !thread_token.is_cancelled() {
                                thread::sleep(Duration::from_millis(20));
                            }
                        }
                        drop(stream);
                    }
                    Err(err) => {
                        let _ = ready_tx.send(Err(err.to_string()));
                    }
                }
            })?;
        match ready_rx.await.context("音频线程在就绪前退出")? {
            Ok((producer, format, callback_frames)) => {
                let output = QueuedOutput {
                    producer,
                    processor: OutputAudioProcessor::new(TARGET_SAMPLE_RATE, format.sample_rate)?,
                    pending: PendingPcm::default(),
                    wait_progress: OutputProgress::default(),
                    rate: format.sample_rate,
                    token,
                };
                Ok(Self {
                    format,
                    output,
                    thread,
                    callback_frames,
                })
            }
            Err(err) => {
                join_thread(thread).await;
                anyhow::bail!(err)
            }
        }
    }
    pub(super) async fn push_pcm16le(
        &mut self,
        pcm: &[u8],
        rate: u32,
    ) -> Result<(), anyhow::Error> {
        self.output.push_pcm16le(pcm, rate).await
    }
    pub(super) async fn finish_segment(&mut self) -> Result<(), anyhow::Error> {
        self.output.finish_segment().await
    }
    pub(super) fn pending_duration(&self) -> Duration {
        self.output.pending.duration(self.output.rate)
    }
    pub(super) fn interrupt(&mut self) {
        self.output.interrupt();
    }
    pub(super) async fn shutdown(self) {
        join_thread(self.thread).await;
    }
    pub(super) async fn drain(&mut self) -> Result<(), anyhow::Error> {
        self.output.drain().await?;
        tokio::time::sleep(Duration::from_secs_f64(
            self.callback_frames.load(Ordering::Acquire) as f64 / self.format.sample_rate as f64,
        )).await;
        Ok(())
    }
}

pub(super) struct VirtualMicSink {
    output: QueuedOutput,
    task: JoinHandle<()>,
    ring_delay_frames: Arc<AtomicUsize>,
    receiver: watch::Receiver<VirtualMicReceiver>,
    generation: u64,
}
impl VirtualMicSink {
    pub(super) async fn new(
        ctx: SessionContext,
        label: &'static str,
        token: CancellationToken,
    ) -> Result<Self, anyhow::Error> {
        let ring = RingClient::open_input().context("打开虚拟麦克风失败，请安装匹配的驱动")?;
        let rate = checked_sample_rate(ring.sample_rate())?;
        Self::with_ring(ctx, label, ring, rate, token)
    }

    fn with_ring(
        ctx: SessionContext,
        label: &'static str,
        ring: impl VirtualMicRing + 'static,
        rate: u32,
        token: CancellationToken,
    ) -> Result<Self, anyhow::Error> {
        let activity = VirtualMicActivity::new(&ring.status()?);
        let (receiver_tx, receiver) = watch::channel(VirtualMicReceiver::default());
        let (producer, consumer) = pcm_output_queue(ctx.req().model, rate);
        let output = QueuedOutput {
            producer,
            processor: OutputAudioProcessor::new(TARGET_SAMPLE_RATE, rate)?,
            pending: PendingPcm::default(),
            wait_progress: OutputProgress::default(),
            rate,
            token: token.clone(),
        };
        let ring_delay_frames = Arc::new(AtomicUsize::new(rate as usize / 25));
        let monitor = VirtualMicMonitor {
            activity,
            receiver: receiver_tx,
            delay_frames: ring_delay_frames.clone(),
        };
        let task = tokio::spawn(write_virtual_mic(ctx, label, ring, consumer, rate, token,
            monitor));
        Ok(Self { output, task, ring_delay_frames, receiver, generation: 0 })
    }

    fn receiver_ready(&mut self) -> Result<bool, anyhow::Error> {
        self.receiver.has_changed().context("虚拟麦克风输出任务已退出")?;
        let state = *self.receiver.borrow_and_update();
        // 即使离线和恢复发生在两个音频包之间，也不能继续拼接离线前的尾音。
        if self.generation != state.generation {
            self.output.discard_pending();
            self.output.producer.set_generation(state.generation);
            self.generation = state.generation;
        }
        Ok(state.accepting)
    }

    pub(super) async fn push_pcm16le(
        &mut self,
        pcm: &[u8],
        rate: u32,
    ) -> Result<(), anyhow::Error> {
        if !self.receiver_ready()? {
            self.output.processor.discard_pcm16le(pcm, rate, self.output.rate)?;
            return Ok(());
        }
        // 在可取消的等待之前推进字节相位，通知先就绪时也不会漏掉整个包的相位。
        self.output.prepare_pcm16le(pcm, rate)?;
        let result = tokio::select! {
            biased;
            changed = self.receiver.changed() => {
                changed.context("虚拟麦克风输出任务已退出")?;
                None
            }
            result = self.output.flush_pending() => Some(result),
        };
        if let Some(result) = result { return result; }
        // 接收方退出时解除音频背压，使后续字幕及服务事件仍能持续接收。
        self.receiver_ready()?;
        Ok(())
    }
    pub(super) async fn finish_segment(&mut self) -> Result<(), anyhow::Error> {
        if !self.receiver_ready()? {
            self.output.processor.finish_segment()?;
            return Ok(());
        }
        let result = tokio::select! {
            biased;
            changed = self.receiver.changed() => {
                changed.context("虚拟麦克风输出任务已退出")?;
                None
            }
            result = self.output.finish_segment() => Some(result),
        };
        if let Some(result) = result { return result; }
        self.receiver_ready()?;
        Ok(())
    }
    pub(super) fn pending_duration(&self) -> Duration {
        if self.receiver.borrow().accepting {
            self.output.pending.duration(self.output.rate)
        } else {
            Duration::ZERO
        }
    }
    pub(super) async fn shutdown(self) {
        let _ = self.task.await;
    }
    pub(super) fn interrupt(&mut self) {
        self.output.interrupt();
    }
    pub(super) async fn drain(&mut self) -> Result<(), anyhow::Error> {
        if !self.receiver_ready()? { return Ok(()); }
        let result = tokio::select! {
            biased;
            changed = self.receiver.changed() => {
                changed.context("虚拟麦克风输出任务已退出")?;
                None
            }
            result = async {
                self.output.drain().await?;
                // 有接收方时仍等待已经交给驱动的尾音；无人接收时停止不等待设备。
                tokio::time::sleep(Duration::from_secs_f64(
                    self.ring_delay_frames.load(Ordering::Acquire) as f64 / self.output.rate as f64,
                ) + SHM_TICK).await;
                Ok::<(), anyhow::Error>(())
            } => Some(result),
        };
        if let Some(result) = result { return result; }
        self.receiver_ready()?;
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct VirtualMicReceiver {
    accepting: bool,
    generation: u64,
}

impl Default for VirtualMicReceiver {
    fn default() -> Self { Self { accepting: true, generation: 0 } }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VirtualMicPresence { Starting, Active, Waiting }

struct VirtualMicActivity {
    read_position: u64,
    receiver_state: u64,
    seen_receiver: bool,
    last_read: TokioInstant,
    presence: VirtualMicPresence,
}

impl VirtualMicActivity {
    fn new(state: &RingStatus) -> Self {
        Self {
            read_position: state.read_position,
            receiver_state: state.receiver_state,
            seen_receiver: state.receiver_state & 1 != 0,
            last_read: TokioInstant::now(),
            presence: VirtualMicPresence::Starting,
        }
    }

    /// 驱动代次可以识别两个轮询之间的快速退出、重接，无需等待读取超时。
    fn update_receiver(&mut self, state: &RingStatus) -> bool {
        if state.receiver_state == self.receiver_state { return false; }
        let running = state.receiver_state & 1 != 0;
        let first_connection = !self.seen_receiver && running
            && self.presence == VirtualMicPresence::Starting
            && state.receiver_state == self.receiver_state.wrapping_add(1);
        self.receiver_state = state.receiver_state;
        self.seen_receiver |= running;
        self.read_position = state.read_position;
        self.last_read = TokioInstant::now();
        self.presence = if running { VirtualMicPresence::Starting } else { VirtualMicPresence::Waiting };
        // 首次接入仍保留宽限期内收到的首句；真正的重接才切换本地代次。
        !first_connection
    }

    fn observe(&mut self, state: &RingStatus, rate: u32) -> VirtualMicPresence {
        let now = TokioInstant::now();
        if self.seen_receiver && state.receiver_state & 1 == 0 {
            self.presence = VirtualMicPresence::Waiting;
            return self.presence;
        }
        if state.read_position != self.read_position {
            self.presence = if state.read_position > self.read_position && state.receiver_state & 1 != 0 {
                VirtualMicPresence::Active
            } else { VirtualMicPresence::Waiting };
            self.read_position = state.read_position;
            self.last_read = now;
        } else {
            // 容纳两次完整 HAL 回调及调度余量；短暂抖动不判为接收方离线。
            // 首次回调尚未知时按最大合法回调留余量，保留已经收到的首句。
            let callback_frames = if self.presence == VirtualMicPresence::Starting {
                state.capacity_frames
            } else { state.io_buffer_frames };
            let grace = Duration::from_millis(500).max(
                Duration::from_secs_f64(callback_frames as f64 * 2.0 / rate as f64)
                    + Duration::from_millis(100),
            );
            if now.duration_since(self.last_read) >= grace {
                self.presence = VirtualMicPresence::Waiting;
            }
        }
        self.presence
    }
}

struct VirtualMicMonitor {
    activity: VirtualMicActivity,
    receiver: watch::Sender<VirtualMicReceiver>,
    delay_frames: Arc<AtomicUsize>,
}

trait VirtualMicRing: Send {
    fn status(&self) -> Result<RingStatus, anyhow::Error>;
    fn acknowledge_receiver(&mut self, state: u64) -> Result<bool, anyhow::Error>;
    fn write_frames(&mut self, samples: &[i16], state: u64) -> Result<Option<usize>, anyhow::Error>;
}

impl VirtualMicRing for RingClient {
    fn status(&self) -> Result<RingStatus, anyhow::Error> { Ok(RingClient::status(self)?) }
    fn acknowledge_receiver(&mut self, state: u64) -> Result<bool, anyhow::Error> {
        Ok(RingClient::acknowledge_receiver(self, state)?)
    }
    fn write_frames(&mut self, samples: &[i16], state: u64) -> Result<Option<usize>, anyhow::Error> {
        Ok(RingClient::write_microphone_frames(self, samples, state)?.map(|n| n as usize))
    }
}

/// 只补充设备已消费的空间。任务晚到时补齐队列，不压缩音频，也不突发排空待播数据。
fn refill_frames(queued: usize, callback_frames: usize, rate: u32, capacity: usize) -> usize {
    // 至少覆盖一次完整的 HAL 回调，并额外留出两个定时周期。
    let target =
        (rate as usize * 40 / 1000).max(callback_frames.saturating_add(rate as usize * 20 / 1000));
    target.min(capacity).saturating_sub(queued)
}
async fn write_virtual_mic(
    ctx: SessionContext,
    label: &'static str,
    mut ring: impl VirtualMicRing,
    mut consumer: PcmConsumer,
    rate: u32,
    token: CancellationToken,
    monitor: VirtualMicMonitor,
) {
    let VirtualMicMonitor { mut activity, receiver, delay_frames: ring_delay_frames } = monitor;
    let mut scratch = vec![0; xingyi_macos_shm::RING_BUFFER_FRAMES as usize];
    let mut ticker = tokio::time::interval(SHM_TICK);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut ticks = 0_u64;
    let mut published = VirtualMicReceiver::default();
    let mut acknowledged_state = None;
    loop {
        tokio::select! {
            biased;
            _ = token.cancelled() => {
                consumer.discard_pending();
                return;
            }
            _ = ticker.tick() => {
                let result = (|| -> Result<Option<VirtualMicPresence>, anyhow::Error> {
                    let state = ring.status()?;
                    let previous = activity.presence;
                    let reconnect = activity.update_receiver(&state);
                    let presence = activity.observe(&state, rate);
                    let accepting = presence != VirtualMicPresence::Waiting;
                    if reconnect || accepting != published.accepting {
                        published = VirtualMicReceiver {
                            accepting,
                            generation: published.generation.wrapping_add(1),
                        };
                        // 先切换消费代次，再通知生产者；清理后迟到发布的旧 PCM 也不会播放。
                        consumer.set_generation(published.generation);
                        receiver.send_replace(published);
                    }
                    if !accepting { consumer.discard_pending(); }
                    if acknowledged_state != Some(state.receiver_state) {
                        if !ring.acknowledge_receiver(state.receiver_state)? { return Ok(None); }
                        acknowledged_state = Some(state.receiver_state);
                    }
                    let count = refill_frames(state.queued_frames as usize, state.io_buffer_frames as usize, rate, state.capacity_frames as usize);
                    // 先发布尾音等待上限，再消费播放队列，避免收尾端读到旧的排空时间。
                    ring_delay_frames.store(
                        state.queued_frames as usize + count + state.io_buffer_frames as usize,
                        Ordering::Release,
                    );
                    if count > 0 {
                        if presence == VirtualMicPresence::Active {
                            consumer.render(&mut scratch[..count], Instant::now());
                        } else {
                            // 静音探针使新接收方开始读取后能被发现，不积存无人接收的译音。
                            scratch[..count].fill(0);
                        }
                        if token.is_cancelled() {
                            consumer.discard_pending();
                            return Ok(None);
                        }
                        if let Some(written) = ring.write_frames(&scratch[..count], state.receiver_state)? {
                            if written != count { anyhow::bail!("虚拟麦克风写入空间发生冲突"); }
                        }
                    }
                    ticks += 1;
                    if ticks % SHM_STATS_INTERVAL_TICKS == 0 {
                        tracing::info!(route = "virtual-microphone-output", sample_rate = rate,
                            queued_frames = state.queued_frames, read_position = state.read_position,
                            receiving = presence == VirtualMicPresence::Active,
                            "macOS virtual audio ring status");
                    }
                    Ok((presence != previous).then_some(presence))
                })();
                match result {
                    Ok(Some(presence)) => {
                        let message = if presence == VirtualMicPresence::Active {
                            "虚拟麦克风接收已就绪，正在输出当前译音"
                        } else { "虚拟麦克风等待接收，翻译继续" };
                        ctx.status(format!("[{label}] {message}")).await;
                    }
                    Ok(None) => {}
                    Err(err) => {
                        ctx.fail(format!("[{label}] 虚拟麦克风输出失败: {err:#}")).await;
                        return;
                    }
                }
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use xingyi_core::TranslatorEvent;

    #[test]
    fn stopped_playback_callback_is_silent_even_if_an_old_write_arrives_late() {
        let (mut producer, mut consumer) = pcm_output_queue(ModelType::Doubao, 16000);
        producer.push(&[4000; 3200]);
        let token = CancellationToken::new();
        let mut out = [0; 160];
        render_playback(&mut consumer, &mut out, &token);
        assert!(out.iter().any(|sample| *sample != 0));
        token.cancel();
        for _ in 0..2 {
            producer.push(&[5000; 320]);
            render_playback(&mut consumer, &mut out, &token);
            assert_eq!(out, [0; 160]);
            assert!(producer.is_drained());
        }
    }

    #[derive(Default)]
    struct FakeRingState {
        samples: VecDeque<i16>,
        read_position: u64,
        receiver_state: u64,
        producer_state: u64,
        producer_start: u64,
    }

    #[derive(Clone, Default)]
    struct FakeRing(Arc<Mutex<FakeRingState>>);

    impl FakeRing {
        fn start_receiver(&self) {
            let mut state = self.0.lock().unwrap();
            if state.receiver_state & 1 == 0 { state.receiver_state += 1; }
        }

        fn stop_receiver(&self) {
            let mut state = self.0.lock().unwrap();
            if state.receiver_state & 1 != 0 { state.receiver_state += 1; }
        }

        fn consume(&self, frames: usize) -> Vec<i16> {
            let mut state = self.0.lock().unwrap();
            if state.receiver_state & 1 == 0 { return Vec::new(); }
            if state.producer_state != state.receiver_state {
                state.read_position += state.samples.len() as u64;
                state.samples.clear();
                return vec![0; frames];
            }
            let stale = state.producer_start.saturating_sub(state.read_position) as usize;
            let stale = stale.min(state.samples.len());
            state.samples.drain(..stale);
            state.read_position += stale as u64;
            let count = frames.min(state.samples.len());
            let mut samples: Vec<i16> = state.samples.drain(..count).collect();
            state.read_position += count as u64;
            samples.resize(frames, 0);
            samples
        }
    }

    impl VirtualMicRing for FakeRing {
        fn status(&self) -> Result<RingStatus, anyhow::Error> {
            let state = self.0.lock().unwrap();
            Ok(RingStatus {
                capacity_frames: 16384,
                queued_frames: state.samples.len() as u32,
                read_position: state.read_position,
                dropped_frames: 0,
                io_buffer_frames: 512,
                receiver_state: state.receiver_state,
            })
        }
        fn acknowledge_receiver(&mut self, receiver: u64) -> Result<bool, anyhow::Error> {
            let mut state = self.0.lock().unwrap();
            if state.receiver_state != receiver { return Ok(false); }
            state.producer_start = state.read_position + state.samples.len() as u64;
            state.producer_state = receiver;
            Ok(true)
        }
        fn write_frames(&mut self, samples: &[i16], receiver: u64) -> Result<Option<usize>, anyhow::Error> {
            let mut state = self.0.lock().unwrap();
            if state.receiver_state != receiver || state.producer_state != receiver { return Ok(None); }
            let count = samples.len().min(16384 - state.samples.len());
            state.samples.extend(samples[..count].iter().copied());
            Ok(Some(count))
        }
    }

    fn virtual_context(model: ModelType) -> SessionContext {
        let req = serde_json::from_value(serde_json::json!({
            "source_language": "zh", "target_language": "en", "mode": "bidirectional",
            "audio_enabled": true, "model": model,
        })).unwrap();
        SessionContext::new(req, CancellationToken::new(),
            tauri::ipc::Channel::new(|_| Ok(())))
    }

    async fn attach_receiver(sink: &mut VirtualMicSink, ring: &FakeRing) -> Vec<i16> {
        ring.start_receiver();
        let mut played = Vec::new();
        // 读取探针并等待写入任务发布接收状态，模拟接收软件打开虚拟麦克风。
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let acknowledged = {
                    let state = ring.0.lock().unwrap();
                    state.producer_state == state.receiver_state
                };
                played.extend(ring.consume(512));
                if acknowledged {
                    tokio::time::sleep(SHM_TICK * 2).await;
                    if sink.receiver_ready().unwrap() { break; }
                }
                tokio::time::sleep(SHM_TICK).await;
            }
        }).await.unwrap();
        played
    }

    #[tokio::test(start_paused = true)]
    async fn reconnect_mid_sample_keeps_current_audio_aligned_for_both_models() {
        for model in [ModelType::Doubao, ModelType::Qwen] {
            let ctx = virtual_context(model);
            let ring = FakeRing::default();
            let token = CancellationToken::new();
            let mut sink = VirtualMicSink::with_ring(ctx, "双向-麦克风", ring.clone(),
                16000, token.clone()).unwrap();
            let rate = super::super::upstream_output_rate(model);
            tokio::time::sleep(Duration::from_secs(3)).await;
            sink.push_pcm16le(&[0xe8], rate).await.unwrap();
            attach_receiver(&mut sink, &ring).await;
            let mut resumed = vec![0x03];
            resumed.extend(xingyi_audio::i16_to_pcm16le(&vec![8000; rate as usize / 5]));
            sink.push_pcm16le(&resumed, rate).await.unwrap();
            sink.finish_segment().await.unwrap();
            let mut played = Vec::new();
            for _ in 0..40 {
                tokio::time::sleep(SHM_TICK).await;
                played.extend(ring.consume(160));
            }
            assert!(played.contains(&8000));
            assert!(played.iter().all(|sample| (0..=8000).contains(sample)));
            token.cancel();
            sink.shutdown().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn no_receiver_keeps_audio_and_following_text_events_flowing() {
        for model in [ModelType::Doubao, ModelType::Qwen] {
            let ctx = virtual_context(model);
            let ring = FakeRing::default();
            let token = CancellationToken::new();
            let sink = VirtualMicSink::with_ring(ctx.clone(), "双向-麦克风", ring.clone(),
                16000, token.clone()).unwrap();
            let mut output = super::super::OutputSink::VirtualMicrophone(sink);
            let rate = super::super::upstream_output_rate(model);
            let mut chunks = 0;
            let old_audio = xingyi_audio::i16_to_pcm16le(&vec![1000; rate as usize * 6]);
            // 启动宽限结束后确认无人读取；之后接收不依赖设备队列空间。
            tokio::time::sleep(Duration::from_secs(3)).await;
            // 总译音远超过本地容量；无人接收不允许音频阻塞后面的字幕。
            for _ in 0..20 {
                for event in [
                    TranslatorEvent::OutputAudio { pcm16: old_audio.clone() },
                    TranslatorEvent::TranslationText { text: "字幕继续".into(), partial: false },
                    TranslatorEvent::OutputAudioEnd,
                ] {
                    tokio::time::timeout(Duration::from_millis(100),
                        super::super::handle_translator_event(&ctx, "双向-麦克风", event,
                            &mut output, rate, &mut chunks)).await.unwrap().unwrap();
                }
            }
            assert_eq!(chunks, 20);
            assert!(!ctx.token.is_cancelled());
            assert_eq!(output.drain_timeout(), super::super::OUTPUT_DRAIN_TIMEOUT);
            tokio::time::timeout(Duration::from_millis(100), output.drain()).await.unwrap().unwrap();
            assert!(ring.0.lock().unwrap().samples.iter().all(|sample| *sample == 0));
            token.cancel();
            output.shutdown().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn first_audio_survives_a_receiver_whose_initial_callback_is_delayed() {
        let ctx = virtual_context(ModelType::Doubao);
        let ring = FakeRing::default();
        let token = CancellationToken::new();
        let mut sink = VirtualMicSink::with_ring(ctx, "双向-麦克风", ring.clone(),
            16000, token.clone()).unwrap();
        let pcm = xingyi_audio::i16_to_pcm16le(&vec![6000; 3200]);
        sink.push_pcm16le(&pcm, 16000).await.unwrap();
        sink.finish_segment().await.unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!sink.output.producer.is_drained());
        attach_receiver(&mut sink, &ring).await;
        let mut played = ring.consume(16384);
        for _ in 0..30 {
            tokio::time::sleep(SHM_TICK).await;
            played.extend(ring.consume(160));
        }
        assert!(played.iter().any(|sample| *sample == 6000), "慢首次回调丢失了首句");
        token.cancel();
        sink.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn receiver_disconnect_releases_backpressure_and_reconnect_uses_current_audio() {
        for model in [ModelType::Doubao, ModelType::Qwen] {
            let ctx = virtual_context(model);
            let ring = FakeRing::default();
            let token = CancellationToken::new();
            let mut sink = VirtualMicSink::with_ring(ctx.clone(), "双向-麦克风", ring.clone(),
                16000, token.clone()).unwrap();
            attach_receiver(&mut sink, &ring).await;
            let rate = super::super::upstream_output_rate(model);
            let old = xingyi_audio::i16_to_pcm16le(&vec![-8000; rate as usize * 6]);
            // HAL 尚未报告停止但回调已停顿，仍须按读取超时解除背压，不能触发五秒失败。
            tokio::time::timeout(Duration::from_secs(3), sink.push_pcm16le(&old, rate))
                .await.unwrap().unwrap();
            assert!(!sink.receiver_ready().unwrap());
            assert_eq!(sink.pending_duration(), Duration::ZERO);
            assert!(sink.output.producer.is_drained());
            assert!(!ctx.token.is_cancelled());

            let offline = xingyi_audio::i16_to_pcm16le(&vec![-12000; rate as usize * 8]);
            sink.push_pcm16le(&offline, rate).await.unwrap();
            sink.finish_segment().await.unwrap();
            ring.stop_receiver();
            let resumed = attach_receiver(&mut sink, &ring).await;
            assert!(resumed.iter().all(|sample| *sample == 0), "重接首个回调泄露旧帧");
            let current = xingyi_audio::i16_to_pcm16le(&vec![8000; rate as usize / 5]);
            sink.push_pcm16le(&current, rate).await.unwrap();
            sink.finish_segment().await.unwrap();
            let mut played = Vec::new();
            for _ in 0..30 {
                tokio::time::sleep(SHM_TICK).await;
                played.extend(ring.consume(160));
            }
            assert!(played.iter().any(|sample| *sample > 0));
            assert!(played.iter().all(|sample| *sample >= 0), "重播了离线前或离线期间的译音");
            assert!(!ctx.token.is_cancelled());
            token.cancel();
            sink.shutdown().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn reconnect_between_ticks_discards_shared_and_local_old_audio() {
        for model in [ModelType::Doubao, ModelType::Qwen] {
            let ring = FakeRing::default();
            let token = CancellationToken::new();
            let mut sink = VirtualMicSink::with_ring(virtual_context(model), "双向-麦克风",
                ring.clone(), 16000, token.clone()).unwrap();
            attach_receiver(&mut sink, &ring).await;
            let rate = super::super::upstream_output_rate(model);
            sink.push_pcm16le(&xingyi_audio::i16_to_pcm16le(&vec![-8000; rate as usize]), rate)
                .await.unwrap();
            sink.finish_segment().await.unwrap();
            for _ in 0..4 {
                ring.consume(160);
                tokio::time::sleep(SHM_TICK).await;
            }
            assert!(ring.0.lock().unwrap().samples.iter().any(|sample| *sample < 0));
            // 无读取超时，也不给客户端观察中间离线状态的机会。
            ring.stop_receiver();
            ring.start_receiver();
            assert!(ring.consume(160).iter().all(|sample| *sample == 0));
            let mut resumed = attach_receiver(&mut sink, &ring).await;
            sink.push_pcm16le(&xingyi_audio::i16_to_pcm16le(&vec![8000; rate as usize / 5]), rate)
                .await.unwrap();
            sink.finish_segment().await.unwrap();
            for _ in 0..40 {
                tokio::time::sleep(SHM_TICK).await;
                resumed.extend(ring.consume(160));
            }
            assert!(resumed.iter().all(|sample| *sample >= 0), "重接后补播了旧共享帧或本地队列");
            assert!(resumed.contains(&8000), "新代音频应正常播放");
            token.cancel();
            sink.shutdown().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn large_hal_callbacks_and_short_pauses_keep_receiver_active() {
        let mut state = RingStatus {
            capacity_frames: 16384, queued_frames: 0, read_position: 0,
            dropped_frames: 0, io_buffer_frames: 16384,
            receiver_state: 1,
        };
        let mut activity = VirtualMicActivity::new(&state);
        state.read_position = 16384;
        assert_eq!(activity.observe(&state, 16000), VirtualMicPresence::Active);
        tokio::time::sleep(Duration::from_millis(1100)).await;
        assert_eq!(activity.observe(&state, 16000), VirtualMicPresence::Active);
        state.read_position += 16384;
        assert_eq!(activity.observe(&state, 16000), VirtualMicPresence::Active);
        tokio::time::sleep(Duration::from_millis(1100)).await;
        assert_eq!(activity.observe(&state, 16000), VirtualMicPresence::Active);
        tokio::time::sleep(Duration::from_millis(1100)).await;
        assert_eq!(activity.observe(&state, 16000), VirtualMicPresence::Waiting);
    }


    fn queued_output(model: ModelType) -> (QueuedOutput, PcmConsumer) {
        let (producer, consumer) = pcm_output_queue(model, 16000);
        (QueuedOutput {
            producer,
            processor: OutputAudioProcessor::new(16000, 16000).unwrap(),
            pending: PendingPcm::default(),
            wait_progress: OutputProgress::default(),
            rate: 16000,
            token: CancellationToken::new(),
        }, consumer)
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_live_consumer_cannot_block_end_marker_or_drain_forever() {
        for full in [true, false] {
            let (mut output, _consumer) = queued_output(ModelType::Qwen);
            let samples = vec![12; if full { 16000 * 5 } else { 160 }];
            assert_eq!(output.producer.push(&samples), samples.len());
            let started = tokio::time::Instant::now();
            if full {
                assert!(tokio::time::timeout(Duration::from_secs(4), output.finish_segment())
                    .await.is_err());
            }
            let error = tokio::time::timeout(Duration::from_secs(6), async {
                if full { output.finish_segment().await } else { output.drain().await }
            }).await.unwrap().unwrap_err();
            assert!(error.to_string().contains("连续 5 秒"));
            assert!(started.elapsed() >= Duration::from_secs(5));
            assert!(started.elapsed() < Duration::from_secs(6));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_end_marker_wait_can_resume_after_consumer_recovers() {
        let (mut output, mut consumer) = queued_output(ModelType::Qwen);
        let frames = 16000 * 5;
        assert_eq!(output.producer.push(&vec![12; frames]), frames);
        assert!(tokio::time::timeout(Duration::from_millis(20), output.finish_segment())
            .await.is_err());
        let consume = async {
            tokio::time::sleep(Duration::from_secs(4)).await;
            consumer.render(&mut [0; 160], Instant::now())
        };
        let (result, consumed) = tokio::join!(output.finish_segment(), consume);
        result.unwrap();
        assert_eq!(consumed, 160);
        // 恢复后只发布一次句尾；所有 PCM 都能继续由原消费者取得。
        let remaining = consumer.render(&mut vec![0; frames + 1], Instant::now());
        assert_eq!(consumed + remaining, frames);
        assert!(output.producer.is_drained());
    }

    #[tokio::test(start_paused = true)]
    async fn drain_restores_received_pcm_that_exceeded_the_device_queue() {
        for model in [ModelType::Doubao, ModelType::Qwen] {
            let (mut output, mut consumer) = queued_output(model);
            let frames = 16000 * 6;
            let pcm = xingyi_audio::i16_to_pcm16le(&vec![12; frames]);
            assert!(tokio::time::timeout(Duration::from_millis(20), output.push_pcm16le(&pcm, 16000))
                .await.is_err());
            assert_eq!(output.pending.duration(16000), Duration::from_secs(1));
            let consume = async {
                let mut total = 0;
                let mut scratch = [0; 512];
                while total < frames {
                    total += consumer.render(&mut scratch, Instant::now());
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                // 句尾可能恰好在最后一个完整块之后，再给它一次消费机会。
                consumer.render(&mut scratch, Instant::now());
                total
            };
            let (result, consumed) = tokio::time::timeout(Duration::from_secs(2), async {
                tokio::join!(output.drain(), consume)
            }).await.unwrap();
            result.unwrap();
            assert_eq!(consumed, frames);
            assert!(output.producer.is_drained());
            assert_eq!(output.pending.duration(16000), Duration::ZERO);
        }
    }

    #[test]
    fn refill_covers_large_device_callbacks_without_changing_sample_count() {
        // 用样本游标模拟设备批量读取；生产者补足空间，不做压缩或跳帧。
        for callback in [128, 512, 1024, 4096, 16384] {
            let mut queued = 0;
            let mut written = 0;
            let mut consumed = 0;
            for _ in 0..100 {
                let n = refill_frames(queued, callback, 16000, 16384);
                queued += n;
                written += n;
                assert!(queued >= callback);
                queued -= callback;
                consumed += callback;
                assert_eq!(written - consumed, queued);
                assert_eq!(refill_frames(16384, callback, 16000, 16384), 0);
            }
        }
    }

    #[tokio::test]
    async fn cancellation_interrupts_a_full_output_queue() {
        for model in [ModelType::Doubao, ModelType::Qwen] {
            let (producer, _consumer) = pcm_output_queue(model, 16000);
            let token = CancellationToken::new();
            let mut output = QueuedOutput {
                producer,
                processor: OutputAudioProcessor::new(16000, 16000).unwrap(),
                pending: PendingPcm::default(),
                wait_progress: OutputProgress::default(),
                rate: 16000,
                token: token.clone(),
            };
            output.pending.append(vec![12; 16000 * 6]);
            let write = output.flush_pending();
            tokio::pin!(write);
            assert!(tokio::time::timeout(Duration::from_millis(20), &mut write)
                .await
                .is_err());
            token.cancel();
            assert!(tokio::time::timeout(Duration::from_secs(1), &mut write)
                .await
                .unwrap()
                .is_err());
        }
    }
}
