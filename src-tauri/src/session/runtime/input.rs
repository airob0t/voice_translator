//! 采集队列按媒体时长限额，错误通过独立通道传播。
use super::*;
use std::sync::{
    atomic::{AtomicU8, AtomicUsize, Ordering},
    Arc,
};
use tokio::sync::{watch, Notify};
use xingyi_audio::build_input_stream_with_errors;

pub(super) const MAX_QUEUED_FRAMES: usize = TARGET_SAMPLE_RATE as usize / 2;
const PREPARING: u8 = 0;
const ACTIVE: u8 = 1;
const FINISHING: u8 = 2;
const STOPPED: u8 = 3;
const SOURCE_OBSERVATION_TTL: Duration = Duration::from_millis(20);

#[derive(Clone, Copy)]
struct SourceObservation {
    at: Instant,
    empty: bool,
}

pub(super) struct AudioChunk {
    pub pcm: Vec<u8>,
    pub enqueued_at: Instant,
    reserved: Arc<AtomicUsize>,
}
impl Drop for AudioChunk {
    fn drop(&mut self) {
        self.reserved.fetch_sub(self.pcm.len() / 2, Ordering::AcqRel);
    }
}

#[derive(Clone)]
pub(super) struct CaptureControl {
    state: Arc<AtomicU8>,
    queued: Arc<AtomicUsize>,
    callback_frames: Arc<AtomicUsize>,
    fault: watch::Sender<Option<String>>,
    source: Arc<parking_lot::Mutex<Option<SourceObservation>>>,
    changed: Arc<Notify>,
    finish_requested: CancellationToken,
}
impl CaptureControl {
    pub fn activate(&self) {
        let _ = self.state.compare_exchange(PREPARING, ACTIVE, Ordering::AcqRel, Ordering::Acquire);
    }
    pub fn stop(&self) { self.state.store(STOPPED, Ordering::Release); }
    pub fn request_finish(&self) {
        let _ = self.state.fetch_update(Ordering::AcqRel, Ordering::Acquire, |state| match state {
            PREPARING => Some(STOPPED),
            ACTIVE => Some(FINISHING),
            _ => None,
        });
        self.finish_requested.cancel();
    }
    fn is_active(&self) -> bool { self.state.load(Ordering::Acquire) == ACTIVE }
    fn is_finishing(&self) -> bool { self.state.load(Ordering::Acquire) == FINISHING }
    pub fn queued_frames(&self) -> usize { self.queued.load(Ordering::Acquire) }
    pub fn callback_frames(&self) -> usize { self.callback_frames.load(Ordering::Acquire) }
    fn queue_limit(&self) -> usize {
        // 允许设备一次发布大于 500 毫秒的合法块，仍限制后续积压。
        MAX_QUEUED_FRAMES.max(self.callback_frames().saturating_add(640))
    }
    pub(super) fn observe_callback(&self, frames: usize) {
        self.callback_frames.fetch_max(frames, Ordering::Relaxed);
    }
    // 仅共享内存读取者发布观测；普通设备依靠真实采集回调提供静音 PCM。
    pub(super) fn observe_source(&self, at: Instant, empty: bool) {
        *self.source.lock() = Some(SourceObservation { at, empty });
        self.changed.notify_one();
    }
    pub async fn source_changed(&self) { self.changed.notified().await; }
    pub fn silence_observation(&self, now: Instant) -> Option<Instant> {
        if !self.is_active() || self.queued_frames() != 0 { return None; }
        (*self.source.lock())
            .filter(|source| source.empty && now.saturating_duration_since(source.at) < SOURCE_OBSERVATION_TTL)
            .map(|source| source.at)
    }
    pub fn check_progress(&self, now: Instant, idle: Duration) -> Result<(), anyhow::Error> {
        let stalled = match *self.source.lock() {
            Some(source) => now.saturating_duration_since(source.at),
            None => idle,
        };
        if self.is_active() && stalled >= Duration::from_secs(5) {
            anyhow::bail!("音频采集连续 5 秒未提供采样或状态，请检查设备");
        }
        Ok(())
    }
    fn fail(&self, message: String) {
        // 正常收尾已停止采集后，忽略迟到的设备关闭回调；仍保留第一个真实故障。
        if self.state.swap(STOPPED, Ordering::AcqRel) == STOPPED { return; }
        self.fault.send_if_modified(|current| {
            if current.is_some() { return false; }
            *current = Some(message);
            true
        });
    }
}

pub(super) struct CaptureWriter {
    tx: mpsc::Sender<AudioChunk>,
    pub control: CaptureControl,
}
pub(super) fn capture_channel() -> (CaptureWriter, mpsc::Receiver<AudioChunk>, watch::Receiver<Option<String>>) {
    let (tx, rx) = mpsc::channel(128);
    let (fault, faults) = watch::channel(None);
    let control = CaptureControl {
        state: Arc::new(AtomicU8::new(PREPARING)),
        queued: Arc::new(AtomicUsize::new(0)),
        callback_frames: Arc::new(AtomicUsize::new(0)),
        fault,
        source: Arc::new(parking_lot::Mutex::new(None)),
        changed: Arc::new(Notify::new()),
        finish_requested: CancellationToken::new(),
    };
    (CaptureWriter { tx, control }, rx, faults)
}
impl CaptureWriter {
    pub(super) fn push(&self, samples: &[i16]) {
        self.control.observe_callback(samples.len());
        if samples.is_empty() || !self.control.is_active() { return; }
        self.enqueue(samples);
    }
    pub(super) fn push_tail(&self, samples: &[i16]) {
        if samples.is_empty() || !self.control.is_finishing() { return; }
        self.enqueue(samples);
    }
    fn push_read(&self, samples: &[i16]) {
        // 读取开始时已经处于采集状态；ACTIVE → FINISHING 的交错不能丢掉这一块。
        if samples.is_empty() || !matches!(self.control.state.load(Ordering::Acquire), ACTIVE | FINISHING) {
            return;
        }
        self.control.observe_callback(samples.len());
        self.enqueue(samples);
    }
    fn enqueue(&self, samples: &[i16]) {
        let enqueued_at = Instant::now();
        let reserved = &self.control.queued;
        if samples.len() > TARGET_SAMPLE_RATE as usize * 2 {
            self.control.fail("单次采集块超过 2 秒，请检查设备配置".into());
            return;
        }
        if reserved.fetch_update(Ordering::AcqRel, Ordering::Acquire, |frames| {
            frames.checked_add(samples.len()).filter(|n| *n <= self.control.queue_limit())
        }).is_err() {
            self.control.fail("上行真实音频积压超过设备缓冲上限，请检查网络或设备".into());
            return;
        }
        let chunk = AudioChunk { pcm: i16_to_pcm16le(samples), enqueued_at, reserved: reserved.clone() };
        if self.tx.try_send(chunk).is_err() && (self.control.is_active() || self.control.is_finishing()) {
            self.control.fail("上行采集队列已满或接收端意外退出".into());
        }
    }
}

pub(super) enum RunningInput {
    Thread(thread::JoinHandle<()>),
    #[cfg(target_os = "macos")]
    SharedMemory(JoinHandle<()>),
}
impl RunningInput {
    pub async fn start(
        ctx: &SessionContext, kind: InputKind, writer: CaptureWriter, token: CancellationToken,
    ) -> Result<Self, anyhow::Error> {
        match kind {
            InputKind::PhysicalMicrophone => Self::threaded(ctx.req().input_device.as_deref(), writer, token).await,
            InputKind::VirtualSpeaker => match virtual_speaker_route() {
                #[cfg(target_os = "macos")]
                VirtualSpeakerRoute::SharedMemory => {
                    let ring = RingClient::open_output().context("打开虚拟扬声器共享内存失败，请检查驱动")?;
                    let sample_rate = checked_sample_rate(ring.sample_rate())?;
                    Ok(Self::SharedMemory(spawn_speaker_reader(ring, sample_rate, writer, token)?))
                }
                #[cfg(target_os = "windows")]
                VirtualSpeakerRoute::AudioInputDevice(name) => Self::threaded(Some(name), writer, token).await,
                #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
                VirtualSpeakerRoute::Unsupported => anyhow::bail!("当前平台暂不支持虚拟扬声器输入"),
            },
        }
    }

    async fn threaded(name: Option<&str>, writer: CaptureWriter, token: CancellationToken) -> Result<Self, anyhow::Error> {
        let name = name.map(str::to_owned);
        let (ready_tx, ready_rx) = oneshot::channel();
        let finish_requested = writer.control.finish_requested.clone();
        let handle = thread::Builder::new().name("xingyi-cpal-input".into()).spawn(move || {
            let errors = writer.control.clone();
            let error_token = token.clone();
            let error_finish = finish_requested.clone();
            let setup = || -> Result<_, anyhow::Error> {
                let stream = build_input_stream_with_errors(name.as_deref(), move |samples| writer.push(samples),
                    move |err| { if !error_token.is_cancelled() && !error_finish.is_cancelled() { errors.fail(err); } })?;
                // 初始化等待已超时或用户已停止时，不允许迟到的设备重新开始播放。
                if token.is_cancelled() || ready_tx.is_closed() { anyhow::bail!("采集初始化已取消"); }
                stream.play()?;
                Ok(stream)
            };
            match setup() {
                Ok(stream) => {
                    if ready_tx.send(Ok(())).is_ok() {
                        while !token.is_cancelled() && !finish_requested.is_cancelled() {
                            thread::sleep(Duration::from_millis(20));
                        }
                    }
                    drop(stream);
                }
                Err(err) => { let _ = ready_tx.send(Err(err.to_string())); }
            }
        }).context("启动音频采集线程失败")?;
        // 外层统一处理初始化总期限和取消；接收端被丢弃后线程不会迟到启动。
        match ready_rx.await.context("采集线程在就绪前退出")? {
            Ok(()) => Ok(Self::Thread(handle)),
            Err(err) => { join_thread(handle).await; anyhow::bail!(err) }
        }
    }

    pub async fn stop(self) {
        match self {
            Self::Thread(handle) => join_thread(handle).await,
            #[cfg(target_os = "macos")]
            Self::SharedMemory(mut task) => {
                if tokio::time::timeout(Duration::from_secs(1), &mut task).await.is_err() {
                    task.abort();
                }
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn spawn_speaker_reader(ring: RingClient, sample_rate: u32, writer: CaptureWriter, token: CancellationToken)
    -> Result<JoinHandle<()>, anyhow::Error>
{
    let resampler = StreamingPcmResampler::new(sample_rate, TARGET_SAMPLE_RATE)?;
    Ok(tokio::spawn(read_speaker_source(ring, sample_rate, writer, token, resampler)))
}

#[cfg(any(target_os = "macos", test))]
struct SpeakerState {
    queued_frames: u32,
    dropped_frames: u64,
    io_buffer_frames: u32,
    capacity_frames: u32,
}

#[cfg(any(target_os = "macos", test))]
trait SpeakerSource: Send {
    fn status(&self) -> Result<SpeakerState, anyhow::Error>;
    fn read_frames(&mut self, samples: &mut [i16]) -> Result<usize, anyhow::Error>;
}

#[cfg(target_os = "macos")]
impl SpeakerSource for RingClient {
    fn status(&self) -> Result<SpeakerState, anyhow::Error> {
        let state = RingClient::status(self)?;
        Ok(SpeakerState { queued_frames: state.queued_frames, dropped_frames: state.dropped_frames,
            io_buffer_frames: state.io_buffer_frames, capacity_frames: state.capacity_frames })
    }
    fn read_frames(&mut self, samples: &mut [i16]) -> Result<usize, anyhow::Error> {
        Ok(RingClient::read_frames(self, samples)? as usize)
    }
}

#[cfg(any(target_os = "macos", test))]
async fn read_speaker_source(
    mut ring: impl SpeakerSource, sample_rate: u32, writer: CaptureWriter,
    token: CancellationToken, mut resampler: StreamingPcmResampler,
) {
    let frames_per_tick = frames_per_tick(sample_rate, SHM_TICK);
    let mut buf = vec![0_i16; xingyi_macos_shm::RING_BUFFER_FRAMES as usize];
    let mut ticker = tokio::time::interval(SHM_TICK);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut dropped = None;
    let mut ticks = 0_u64;
    let mut underrun_frames = 0_u64;
    loop {
        tokio::select! {
            biased;
            _ = token.cancelled() => return,
            _ = writer.control.finish_requested.cancelled() => {
                if writer.control.is_finishing() {
                    // 唯一读取者冻结已发布帧数；之后新增的驱动数据不进入本次收尾。
                    let result = (|| -> Result<(), anyhow::Error> {
                        let state = ring.status()?;
                        writer.control.observe_callback(state.io_buffer_frames as usize);
                        if dropped.is_some_and(|last| state.dropped_frames > last) {
                            anyhow::bail!("虚拟扬声器收尾时检测到采集丢帧");
                        }
                        let remaining = state.queued_frames as usize;
                        if remaining + writer.control.queued_frames() > writer.control.queue_limit() {
                            anyhow::bail!("虚拟扬声器尾音超过设备缓冲上限");
                        }
                        let count = ring.read_frames(&mut buf[..remaining])? as usize;
                        if count != remaining { anyhow::bail!("虚拟扬声器收尾读取不完整"); }
                        writer.push_tail(&resampler.process(&buf[..count])?);
                        writer.push_tail(&resampler.finish_segment());
                        Ok(())
                    })();
                    if let Err(err) = result {
                        writer.control.fail(format!("虚拟扬声器收尾失败: {err}"));
                    }
                }
                return;
            }
            _ = ticker.tick() => {
                let result = (|| -> Result<(), anyhow::Error> {
                    // 在读取开始时固定本轮状态，激活不能把准备期间的批量丢弃变成上行。
                    let active = writer.control.is_active();
                    if writer.control.is_finishing() { return Ok(()); }
                    let observed_at = Instant::now();
                    writer.control.observe_source(observed_at, false);
                    let state = ring.status()?;
                    ticks += 1;
                    writer.control.observe_callback(state.io_buffer_frames as usize);
                    if active {
                        if dropped.is_some_and(|last| state.dropped_frames > last) {
                            anyhow::bail!("虚拟扬声器采集发生丢帧，请检查音频设备或系统负载");
                        }
                        if state.queued_frames as usize + writer.control.queued_frames() > writer.control.queue_limit() {
                            anyhow::bail!("虚拟扬声器真实音频积压超过设备缓冲上限");
                        }
                    }
                    dropped = Some(state.dropped_frames);
                    let requested = if active {
                        speaker_read_frames(state.queued_frames as usize, frames_per_tick)
                    } else {
                        state.queued_frames as usize
                    };
                    let count = ring.read_frames(&mut buf[..requested])? as usize;
                    underrun_frames += frames_per_tick.saturating_sub(count) as u64;
                    if count > 0 && active {
                        let samples = resampler.process(&buf[..count])?;
                        // 用户停止可能恰好发生在读取期间，已取出的这一块属于尾音。
                        writer.push_read(&samples);
                    }
                    // 时间戳取读取开始时刻；读取后线程迟到不能把旧空读刷新成新证据。
                    writer.control.observe_source(observed_at, active && count == 0);
                    if ticks % SHM_STATS_INTERVAL_TICKS == 0 {
                        tracing::info!(route = "virtual-speaker-input", sample_rate,
                            queued_frames = state.queued_frames, capacity_frames = state.capacity_frames,
                            dropped_frames = state.dropped_frames, underrun_frames,
                            "macOS virtual audio ring status");
                    }
                    Ok(())
                })();
                if let Err(err) = result {
                    writer.control.fail(format!("虚拟扬声器采集失败: {err}"));
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeSource {
        samples: Arc<parking_lot::Mutex<std::collections::VecDeque<i16>>>,
        append_after_read: Vec<i16>,
        activate_during_read: Option<CaptureControl>,
    }
    impl SpeakerSource for FakeSource {
        fn status(&self) -> Result<SpeakerState, anyhow::Error> {
            Ok(SpeakerState { queued_frames: self.samples.lock().len() as u32,
                dropped_frames: 0, io_buffer_frames: 4096, capacity_frames: 16384 })
        }
        fn read_frames(&mut self, out: &mut [i16]) -> Result<usize, anyhow::Error> {
            let mut samples = self.samples.lock();
            let count = out.len().min(samples.len());
            for slot in &mut out[..count] { *slot = samples.pop_front().unwrap(); }
            samples.extend(std::mem::take(&mut self.append_after_read));
            if let Some(control) = self.activate_during_read.take() {
                control.activate();
                control.request_finish();
            }
            Ok(count)
        }
    }

    #[tokio::test]
    async fn stop_reads_published_tail_and_leaves_new_driver_samples_behind() {
        let (writer, mut rx, faults) = capture_channel();
        writer.control.activate();
        writer.push(&vec![1; 320]);
        writer.control.request_finish();
        let samples = Arc::new(parking_lot::Mutex::new(vec![2; 3776].into_iter().collect()));
        let source = FakeSource { samples: samples.clone(), append_after_read: vec![3; 160],
            activate_during_read: None };
        read_speaker_source(source, TARGET_SAMPLE_RATE, writer, CancellationToken::new(),
            StreamingPcmResampler::new(TARGET_SAMPLE_RATE, TARGET_SAMPLE_RATE).unwrap()).await;
        let mut actual = Vec::new();
        while let Some(chunk) = rx.recv().await { actual.extend_from_slice(&chunk.pcm); }
        let mut expected = vec![1; 320];
        expected.extend(vec![2; 3776]);
        assert_eq!(actual, i16_to_pcm16le(&expected));
        assert_eq!(*samples.lock(), vec![3; 160].into_iter().collect::<std::collections::VecDeque<_>>());
        assert!(faults.borrow().is_none());
    }

    #[tokio::test]
    async fn activation_during_preroll_read_does_not_publish_old_audio() {
        let (writer, mut rx, faults) = capture_channel();
        let source = FakeSource {
            samples: Arc::new(parking_lot::Mutex::new(vec![7; 4096].into_iter().collect())),
            append_after_read: Vec::new(), activate_during_read: Some(writer.control.clone()),
        };
        tokio::time::timeout(Duration::from_secs(1), read_speaker_source(
            source, TARGET_SAMPLE_RATE, writer, CancellationToken::new(),
            StreamingPcmResampler::new(TARGET_SAMPLE_RATE, TARGET_SAMPLE_RATE).unwrap(),
        )).await.unwrap();
        assert!(rx.recv().await.is_none());
        assert!(faults.borrow().is_none());
    }

    #[test]
    fn stale_source_observations_and_continuous_devices_cannot_authorize_silence() {
        let (writer, _rx, _faults) = capture_channel();
        let control = &writer.control;
        control.activate();
        let now = Instant::now();
        assert!(control.silence_observation(now).is_none());
        control.observe_source(now, true);
        assert!(control.silence_observation(now).is_some());
        assert!(control.silence_observation(now + Duration::from_millis(250)).is_none());
        control.observe_source(now, false);
        assert!(control.silence_observation(now).is_none());
        control.stop();
        control.activate();
        control.observe_source(now, true);
        assert!(control.silence_observation(now).is_none());
        let (preparing, _rx, _faults) = capture_channel();
        preparing.control.request_finish();
        preparing.control.activate();
        preparing.control.observe_source(now, true);
        assert!(preparing.control.silence_observation(now).is_none());
    }

    #[test]
    fn inflight_real_audio_counts_toward_budget_and_errors_bypass_queue() {
        let (writer, mut rx, faults) = capture_channel();
        writer.control.activate();
        writer.push(&vec![1; 4000]);
        let inflight = rx.try_recv().unwrap();
        writer.push(&vec![2; 4000]);
        writer.push(&[3]);
        assert!(faults.borrow().is_some());
        assert_eq!(writer.control.queued_frames(), 8000);
        drop(inflight);
        assert_eq!(writer.control.queued_frames(), 4000);
        drop(rx);
        assert_eq!(writer.control.queued_frames(), 0);
    }

    #[test]
    fn preroll_and_stopped_capture_are_not_enqueued_but_real_zeros_are() {
        let (writer, mut rx, faults) = capture_channel();
        writer.push(&[1, 2]);
        assert!(rx.try_recv().is_err());
        writer.control.activate();
        writer.push(&[0, 0, 0]);
        assert_eq!(rx.try_recv().unwrap().pcm, vec![0; 6]);
        writer.control.stop();
        writer.push(&[3, 4]);
        assert!(rx.try_recv().is_err());
        assert!(faults.borrow().is_none());
    }

    #[test]
    fn one_large_device_callback_is_accepted_without_unbounded_backlog() {
        let (writer, mut rx, faults) = capture_channel();
        writer.control.activate();
        writer.push(&vec![7; 16_384]);
        assert!(faults.borrow().is_none());
        assert_eq!(rx.try_recv().unwrap().pcm.len(), 32_768);
        writer.push(&vec![8; 16_384]);
        writer.push(&vec![9; 16_384]);
        assert!(faults.borrow().is_some());
    }

    #[test]
    fn late_device_errors_after_stop_do_not_abort_playback_but_first_failure_is_retained() {
        let (writer, _rx, faults) = capture_channel();
        writer.control.activate();
        writer.control.stop();
        writer.control.fail("设备关闭回调".into());
        assert!(faults.borrow().is_none());

        let (writer, _rx, faults) = capture_channel();
        writer.control.activate();
        writer.control.fail("实际输入故障".into());
        writer.control.fail("随后设备关闭".into());
        assert_eq!(faults.borrow().as_deref(), Some("实际输入故障"));
    }
}
