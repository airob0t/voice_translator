use super::*;
use super::input::{AudioChunk, CaptureControl};
use std::sync::atomic::{AtomicBool, Ordering};
use xingyi_audio::uplink::{pcm_duration, UplinkClock, MAX_SILENCE_FRAMES, SILENCE_PERIOD};
use xingyi_core::{AudioSender, TranslatorClient, TranslatorError};

const SEND_TIMEOUT: Duration = Duration::from_secs(3);
const INPUT_FINISH_TIMEOUT: Duration = Duration::from_secs(6);
// 后端千问收尾上限为 10 秒；额外容纳客户端网络读取与调度，停止后的音频不再入队。
const RESULT_FINISH_TIMEOUT: Duration = Duration::from_secs(15);
const IDLE_NOTICE: Duration = Duration::from_secs(5);
const MAX_AUDIO_AGE: Duration = Duration::from_millis(500);

pub(super) enum ReceiveOutcome {
    Complete,
    Incomplete(String),
}

pub(super) async fn pump_events(
    ctx: &SessionContext, label: &str, client: &mut dyn TranslatorClient,
    audio_rx: &mut mpsc::Receiver<AudioChunk>, capture: &CaptureControl,
    output: &mut OutputSink,
) -> Result<ReceiveOutcome, anyhow::Error> {
    let result = pump_events_until_finished(ctx, label, client, audio_rx, capture, output).await;
    // 上传失败或收尾超时可能先于接收任务返回，也必须清理已经收到的待播内容。
    if ctx.stop_requested.is_cancelled() { output.interrupt(); }
    result
}

async fn pump_events_until_finished(
    ctx: &SessionContext, label: &str, client: &mut dyn TranslatorClient,
    audio_rx: &mut mpsc::Receiver<AudioChunk>, capture: &CaptureControl,
    output: &mut OutputSink,
) -> Result<ReceiveOutcome, anyhow::Error> {
    let mut sender = client.split_audio_sender()?;
    let finishing = AtomicBool::new(false);
    let send = send_uplink(ctx, label, sender.as_mut(), audio_rx, capture, &finishing);
    let receive = async {
        let mut received = 0;
        let mut playback_stopped = false;
        loop {
            let event = {
                let receiving = client.recv_event();
                tokio::pin!(receiving);
                loop {
                    tokio::select! {
                        biased;
                        _ = ctx.stop_requested.cancelled(), if !playback_stopped => {
                            output.interrupt();
                            playback_stopped = true;
                        }
                        event = &mut receiving => break event,
                    }
                }
            };
            match event {
                Ok(TranslatorEvent::SessionFinished) => {
                    if !finishing.load(Ordering::Acquire) {
                        anyhow::bail!("上游在输入结束前终止了会话");
                    }
                    return Ok::<_, anyhow::Error>(ReceiveOutcome::Complete);
                }
                Ok(event) => handle_translator_event(ctx, label, event, output,
                    upstream_output_rate(ctx.req().model), &mut received).await?,
                Err(err) if ctx.stop_requested.is_cancelled() && is_connection_closed(&err) => {
                    // 旧后端可能先于最终确认关闭连接；播放已经停止，不取消另一通道的收尾。
                    return Ok(ReceiveOutcome::Incomplete(format!("连接在最终结果确认前关闭，最后一句可能不完整: {err}")));
                }
                Err(err) => anyhow::bail!("翻译服务事件接收失败: {err}"),
            }
        }
    };
    tokio::pin!(send);
    tokio::pin!(receive);
    let finish_input_deadline = async {
        ctx.stop_requested.cancelled().await;
        // 发送可能仍在等待网络，独立通知采集者冻结尾音。
        capture.request_finish();
        tokio::time::sleep(INPUT_FINISH_TIMEOUT).await;
    };
    tokio::pin!(finish_input_deadline);
    let (mut sent, mut received) = (false, false);
    let mut result_deadline = tokio::time::Instant::now();
    // 不在每个 tick 重新创建网络 future；发送完成后接收继续保有进度。
    while !sent || !received {
        tokio::select! {
            result = &mut send, if !sent => {
                if let Err(err) = result {
                    if ctx.stop_requested.is_cancelled() {
                        return Ok(ReceiveOutcome::Incomplete(format!("尾音上传未完成，最后一句可能不完整: {err}")));
                    }
                    return Err(err);
                }
                sent = true;
                result_deadline = tokio::time::Instant::now() + RESULT_FINISH_TIMEOUT;
            }
            result = &mut receive, if !received => {
                match result? {
                    ReceiveOutcome::Complete => received = true,
                    incomplete => return Ok(incomplete),
                }
            }
            _ = &mut finish_input_deadline, if !sent => {
                return Ok(ReceiveOutcome::Incomplete("尾音上传超过 6 秒，最后一句可能不完整".into()));
            }
            _ = tokio::time::sleep_until(result_deadline), if sent && !received => {
                return Ok(ReceiveOutcome::Incomplete("等待最终结果超过 15 秒，最后一句可能不完整".into()));
            }
        }
    }
    Ok(ReceiveOutcome::Complete)
}

fn is_connection_closed(error: &TranslatorError) -> bool {
    match error {
        TranslatorError::NormalClose | TranslatorError::Disconnected => true,
        TranslatorError::Io(error) => matches!(error.kind(),
            std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted | std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::NotConnected),
        _ => false,
    }
}

async fn send_uplink(
    ctx: &SessionContext, label: &str, sender: &mut dyn AudioSender,
    audio_rx: &mut mpsc::Receiver<AudioChunk>, capture: &CaptureControl,
    finishing: &AtomicBool,
) -> Result<(), anyhow::Error> {
    send_uplink_with_clock(ctx, label, sender, audio_rx, capture, finishing,
        UplinkClock::new(Instant::now())).await
}

async fn send_uplink_with_clock(
    ctx: &SessionContext, label: &str, sender: &mut dyn AudioSender,
    audio_rx: &mut mpsc::Receiver<AudioChunk>, capture: &CaptureControl,
    finishing: &AtomicBool, mut clock: UplinkClock,
) -> Result<(), anyhow::Error> {
    let silence = [0_u8; MAX_SILENCE_FRAMES * 2];
    let mut draining = false;
    let mut idle_notified = false;
    let mut last_silence_observation = None;
    let mut stats = UplinkStats::new();
    let mut report = tokio::time::interval(Duration::from_secs(5));
    report.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let now = Instant::now();
        capture.check_progress(now, clock.idle_for(now))?;
        let deadline = clock.silence_deadline(capture.callback_frames());
        // 观测过期时等待采集者刷新；过期的静音期限不能造成忙循环。
        let fresh = capture.silence_observation(now)
            .filter(|at| Some(*at) != last_silence_observation).is_some();
        let due = tokio::time::Instant::from_std(if fresh {
            deadline
        } else {
            deadline.max(now + SILENCE_PERIOD)
        });
        let chunk = tokio::select! {
            biased;
            _ = ctx.stop_requested.cancelled(), if !draining => {
                draining = true;
                capture.request_finish();
                status(ctx, label, "播放已中断，正在结束翻译连接".into()).await;
                continue;
            }
            _ = report.tick() => {
                stats.report(label, capture, clock.idle_for(Instant::now()));
                continue;
            }
            chunk = audio_rx.recv() => chunk,
            _ = capture.source_changed(), if !draining => continue,
            _ = tokio::time::sleep_until(due), if !draining => {
                // 与 tick 同时就绪的真实采样优先；不生成待发送静音队列。
                match audio_rx.try_recv() {
                    Ok(chunk) => Some(chunk),
                    Err(mpsc::error::TryRecvError::Disconnected) => None,
                    Err(mpsc::error::TryRecvError::Empty) => {
                        let Some(observed_at) = capture.silence_observation(Instant::now())
                            .filter(|at| Some(*at) != last_silence_observation) else { continue; };
                        if ctx.stop_requested.is_cancelled()
                            || Instant::now() < clock.silence_deadline(capture.callback_frames()) {
                            continue;
                        }
                        let idle = clock.idle_for(Instant::now());
                        if idle >= IDLE_NOTICE && !idle_notified {
                            status(ctx, label, "等待音源，翻译连接保持开启，当前会话仍按时长计费".into()).await;
                            idle_notified = true;
                        }
                        let started_at = Instant::now();
                        let frames = clock.silence_frames(started_at);
                        send_packet(sender, &silence[..frames * 2]).await?;
                        clock.silence_sent(started_at, frames);
                        last_silence_observation = Some(observed_at);
                        stats.sent(frames, true);
                        continue;
                    }
                }
            }
        };
        match chunk {
            Some(chunk) => {
                if !draining && chunk.enqueued_at.elapsed() > MAX_AUDIO_AGE {
                    anyhow::bail!("真实音频等待发送超过 500 毫秒，已停止以避免延迟持续累积");
                }
                let frames = chunk.pcm.len() / 2;
                clock.real_audio(frames, chunk.enqueued_at);
                send_packet(sender, &chunk.pcm).await?;
                stats.sent(frames, false);
                stats.max_real_wait = stats.max_real_wait.max(chunk.enqueued_at.elapsed());
                if idle_notified {
                    status(ctx, label, "音源已恢复".into()).await;
                    idle_notified = false;
                }
                // chunk 在写入完成后释放预算，覆盖队列及正在发送的真实采样。
            }
            None if draining => {
                finishing.store(true, Ordering::Release);
                tokio::time::timeout(SEND_TIMEOUT, sender.finish_input()).await
                    .map_err(|_| anyhow::anyhow!("发送输入结束请求超时"))??;
                stats.report(label, capture, clock.idle_for(Instant::now()));
                return Ok(());
            }
            None => anyhow::bail!("音频采集通道意外关闭"),
        }
    }
}

async fn send_packet(sender: &mut dyn AudioSender, pcm: &[u8]) -> Result<(), anyhow::Error> {
    tokio::time::timeout(SEND_TIMEOUT, sender.send_audio(pcm)).await
        .map_err(|_| anyhow::anyhow!("上行音频写入超过 3 秒，连接已中止"))?
        .map_err(|err| anyhow::anyhow!("发送上行音频失败: {err}"))
}

struct UplinkStats {
    real_frames: u64,
    silence_frames: u64,
    last_send: Instant,
    max_send_gap: Duration,
    started_at: Instant,
    first_send: Option<Duration>,
    max_real_wait: Duration,
}
impl UplinkStats {
    fn new() -> Self {
        let now = Instant::now();
        Self { real_frames: 0, silence_frames: 0, last_send: now, max_send_gap: Duration::ZERO,
            started_at: now, first_send: None, max_real_wait: Duration::ZERO }
    }
    fn sent(&mut self, frames: usize, silence: bool) {
        let now = Instant::now();
        self.first_send.get_or_insert(now.duration_since(self.started_at));
        self.max_send_gap = self.max_send_gap.max(now.duration_since(self.last_send));
        self.last_send = now;
        if silence { self.silence_frames += frames as u64; } else { self.real_frames += frames as u64; }
    }
    fn report(&self, label: &str, capture: &CaptureControl, idle: Duration) {
        tracing::info!(route = label, real_frames = self.real_frames, silence_frames = self.silence_frames,
            queued_ms = pcm_duration(capture.queued_frames()).as_millis() as u64,
            real_idle_ms = idle.as_millis() as u64, last_send_ms = self.last_send.elapsed().as_millis() as u64,
            first_send_ms = ?self.first_send.map(|span| span.as_millis() as u64),
            max_real_wait_ms = self.max_real_wait.as_millis() as u64,
            max_send_gap_ms = self.max_send_gap.as_millis() as u64, "上行音频统计");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::input::capture_channel;
    use std::sync::Arc;
    use tokio::sync::Semaphore;
    use xingyi_core::{SessionConfig, TranslatorResult};

    #[derive(Clone)]
    struct FakeSender {
        packets: mpsc::UnboundedSender<Vec<u8>>,
        gate: Option<Arc<Semaphore>>,
    }
    #[async_trait::async_trait]
    impl AudioSender for FakeSender {
        async fn send_audio(&mut self, pcm: &[u8]) -> TranslatorResult<()> {
            self.packets.send(pcm.to_vec()).unwrap();
            if let Some(gate) = &self.gate {
                gate.acquire().await.map_err(|_| TranslatorError::Disconnected)?.forget();
            }
            Ok(())
        }
        async fn finish_input(&mut self) -> TranslatorResult<()> {
            self.packets.send(Vec::new()).unwrap();
            Ok(())
        }
    }
    struct FakeClient {
        sender: FakeSender,
        events: mpsc::UnboundedReceiver<TranslatorResult<TranslatorEvent>>,
    }
    #[async_trait::async_trait]
    impl TranslatorClient for FakeClient {
        fn split_audio_sender(&mut self) -> TranslatorResult<Box<dyn AudioSender>> {
            Ok(Box::new(self.sender.clone()))
        }
        async fn connect(&mut self) -> TranslatorResult<()> { Ok(()) }
        async fn start_session(&mut self, _: SessionConfig) -> TranslatorResult<()> { Ok(()) }
        async fn send_audio(&mut self, pcm: &[u8]) -> TranslatorResult<()> { self.sender.send_audio(pcm).await }
        async fn recv_event(&mut self) -> TranslatorResult<TranslatorEvent> {
            self.events.recv().await.unwrap_or(Err(TranslatorError::Disconnected))
        }
        async fn close(&mut self) -> TranslatorResult<()> { Ok(()) }
        fn abort(&mut self) {}
    }

    fn context() -> SessionContext {
        let req = serde_json::from_value(serde_json::json!({
            "source_language": "zh", "target_language": "en", "mode": "speaker",
            "audio_enabled": true, "model": "qwen",
        })).unwrap();
        SessionContext::new(req, CancellationToken::new(),
            tauri::ipc::Channel::new(|_| Ok(())))
    }

    #[tokio::test]
    async fn both_directions_keep_sending_silence_after_long_idle_until_user_stops() {
        for model in [ModelType::Doubao, ModelType::Qwen] {
            let mut ctx = context();
            ctx.req.model = model;
            let (mic_writer, mut mic_audio, _mic_faults) = capture_channel();
            let (speaker_writer, mut speaker_audio, _speaker_faults) = capture_channel();
            let mic_capture = mic_writer.control.clone();
            let speaker_capture = speaker_writer.control.clone();
            for capture in [&mic_capture, &speaker_capture] {
                capture.activate();
                capture.observe_callback(320);
                capture.observe_source(Instant::now(), true);
            }
            let (mic_packets, mut mic_received) = mpsc::unbounded_channel();
            let (speaker_packets, mut speaker_received) = mpsc::unbounded_channel();
            let mut mic_sender = FakeSender { packets: mic_packets, gate: None };
            let mut speaker_sender = FakeSender { packets: speaker_packets, gate: None };
            let mic_finishing = AtomicBool::new(false);
            let speaker_finishing = AtomicBool::new(false);
            // 直接从已经空闲十分钟的时钟开始，避免回归需要真实等待十分钟。
            let started = Instant::now() - Duration::from_secs(600);
            let user = async {
                let mut counts = [0, 0];
                let mut poll = tokio::time::interval(Duration::from_millis(10));
                while counts.iter().any(|count| *count < 3) {
                    tokio::select! {
                        _ = poll.tick() => {
                            mic_capture.observe_source(Instant::now(), true);
                            speaker_capture.observe_source(Instant::now(), true);
                        }
                        packet = mic_received.recv() => {
                            let packet = packet.expect("麦克风上行提前结束");
                            assert!(!packet.is_empty());
                            assert!(packet.iter().all(|sample| *sample == 0));
                            counts[0] += 1;
                        }
                        packet = speaker_received.recv() => {
                            let packet = packet.expect("扬声器上行提前结束");
                            assert!(!packet.is_empty());
                            assert!(packet.iter().all(|sample| *sample == 0));
                            counts[1] += 1;
                        }
                    }
                }
                assert!(!ctx.token.is_cancelled());
                assert!(!mic_finishing.load(Ordering::Acquire));
                assert!(!speaker_finishing.load(Ordering::Acquire));
                ctx.stop_requested.cancel();
                drop(mic_writer);
                drop(speaker_writer);
                for received in [&mut mic_received, &mut speaker_received] {
                    loop {
                        if received.recv().await.expect("应发送输入结束请求").is_empty() { break; }
                    }
                }
            };
            tokio::time::timeout(Duration::from_secs(2), async {
                let (mic, speaker, ()) = tokio::join!(
                    send_uplink_with_clock(&ctx, "双向-麦克风", &mut mic_sender, &mut mic_audio,
                        &mic_capture, &mic_finishing, UplinkClock::new(started)),
                    send_uplink_with_clock(&ctx, "双向-扬声器", &mut speaker_sender, &mut speaker_audio,
                        &speaker_capture, &speaker_finishing, UplinkClock::new(started)),
                    user,
                );
                mic.unwrap();
                speaker.unwrap();
            }).await.unwrap();
            assert!(!ctx.token.is_cancelled());
            assert!(mic_finishing.load(Ordering::Acquire));
            assert!(speaker_finishing.load(Ordering::Acquire));
        }
    }

    #[tokio::test]
    async fn delayed_capture_does_not_insert_silence_into_real_audio() {
        let ctx = context();
        let (writer, mut audio_rx, faults) = capture_channel();
        let capture = writer.control.clone();
        capture.activate();
        capture.observe_callback(512);
        capture.observe_source(Instant::now(), true);
        writer.push(&[1; 160]);
        let (packets, mut received) = mpsc::unbounded_channel();
        let mut sender = FakeSender { packets, gate: None };
        let finishing = AtomicBool::new(false);
        let producer = async {
            assert_eq!(received.recv().await.unwrap(), i16_to_pcm16le(&[1; 160]));
            // 发送者仍运行，但采集者 250 毫秒没有刷新共享内存观测。
            tokio::time::sleep(Duration::from_millis(250)).await;
            writer.push(&[2; 4000]);
            ctx.stop_requested.cancel();
            drop(writer);
            assert_eq!(received.recv().await.unwrap(), i16_to_pcm16le(&[2; 4000]));
            assert!(received.recv().await.unwrap().is_empty());
        };
        tokio::time::timeout(Duration::from_secs(2), async {
            let (result, ()) = tokio::join!(send_uplink(&ctx, "测试", &mut sender,
                &mut audio_rx, &capture, &finishing), producer);
            result.unwrap();
        }).await.unwrap();
        assert!(faults.borrow().is_none());
    }

    #[tokio::test]
    async fn fresh_empty_observations_allow_silence_and_real_audio_resumes_first() {
        let ctx = context();
        let (writer, mut audio_rx, faults) = capture_channel();
        let capture = writer.control.clone();
        capture.activate();
        capture.observe_callback(512);
        let (packets, mut received) = mpsc::unbounded_channel();
        let mut sender = FakeSender { packets, gate: None };
        let finishing = AtomicBool::new(false);
        let producer = async {
            let mut poll = tokio::time::interval(Duration::from_millis(10));
            let silence = loop {
                tokio::select! {
                    packet = received.recv() => break packet.unwrap(),
                    _ = poll.tick() => capture.observe_source(Instant::now(), true),
                }
            };
            assert_eq!(silence, vec![0; xingyi_audio::uplink::SILENCE_FRAMES * 2]);
            capture.observe_source(Instant::now(), false);
            writer.push(&[4; 160]);
            ctx.stop_requested.cancel();
            drop(writer);
            assert_eq!(received.recv().await.unwrap(), i16_to_pcm16le(&[4; 160]));
            assert!(received.recv().await.unwrap().is_empty());
        };
        tokio::time::timeout(Duration::from_secs(2), async {
            let (result, ()) = tokio::join!(send_uplink(&ctx, "测试", &mut sender,
                &mut audio_rx, &capture, &finishing), producer);
            result.unwrap();
        }).await.unwrap();
        assert!(faults.borrow().is_none());
    }

    #[tokio::test]
    async fn stop_while_writing_waits_for_capture_tail_before_finish_input() {
        let ctx = context();
        let (writer, mut audio_rx, faults) = capture_channel();
        let capture = writer.control.clone();
        capture.activate();
        writer.push(&[1; 320]);
        let (packets, mut received) = mpsc::unbounded_channel();
        let gate = Arc::new(Semaphore::new(0));
        let mut sender = FakeSender { packets, gate: Some(gate.clone()) };
        let finishing = AtomicBool::new(false);
        let producer = async {
            assert_eq!(received.recv().await.unwrap(), i16_to_pcm16le(&[1; 320]));
            ctx.stop_requested.cancel();
            capture.request_finish();
            writer.push(&[9; 160]); // 正常的新采样已停止。
            writer.push_tail(&[2; 3776]);
            gate.add_permits(2);
            assert_eq!(received.recv().await.unwrap(), i16_to_pcm16le(&[2; 3776]));
            // 生产者尚未释放时，不得提前发结束请求。
            assert!(received.try_recv().is_err());
            drop(writer);
            assert!(received.recv().await.unwrap().is_empty());
        };
        tokio::time::timeout(Duration::from_secs(2), async {
            let (result, ()) = tokio::join!(send_uplink(&ctx, "测试", &mut sender,
                &mut audio_rx, &capture, &finishing), producer);
            result.unwrap();
        }).await.unwrap();
        assert_eq!(capture.queued_frames(), 0);
        assert!(faults.borrow().is_none());
    }

    #[tokio::test]
    async fn early_close_during_stop_discards_audio_without_cancelling_peer() {
        for completed in [false, true] {
            let ctx = context();
            let (writer, mut audio_rx, _faults) = capture_channel();
            let capture = writer.control.clone();
            capture.activate();
            ctx.stop_requested.cancel();
            drop(writer);
            let (packets, mut received) = mpsc::unbounded_channel();
            let (events, event_rx) = mpsc::unbounded_channel();
            let mut client = FakeClient { sender: FakeSender { packets, gate: None }, events: event_rx };
            let mut output = OutputSink::Memory(Vec::new());
            let upstream = async {
                assert!(received.recv().await.unwrap().is_empty());
                events.send(Ok(TranslatorEvent::OutputAudio { pcm16: vec![1, 0, 2, 0] })).unwrap();
                events.send(if completed { Ok(TranslatorEvent::SessionFinished) }
                    else { Err(TranslatorError::Disconnected) }).unwrap();
            };
            let outcome = tokio::time::timeout(Duration::from_secs(2), async {
                let (outcome, ()) = tokio::join!(pump_events(&ctx, "测试", &mut client,
                    &mut audio_rx, &capture, &mut output), upstream);
                outcome.unwrap()
            }).await.unwrap();
            assert_eq!(matches!(outcome, ReceiveOutcome::Complete), completed);
            assert!(!ctx.token.is_cancelled());
            let OutputSink::Memory(chunks) = output else { unreachable!() };
            assert!(chunks.is_empty());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn final_results_keep_their_budget_after_slow_tail_upload() {
        let ctx = context();
        let (writer, mut audio_rx, _faults) = capture_channel();
        let capture = writer.control.clone();
        capture.activate();
        writer.push(&[1; 320]);
        let gate = Arc::new(Semaphore::new(0));
        let (packets, mut received) = mpsc::unbounded_channel();
        let (events, event_rx) = mpsc::unbounded_channel();
        let mut client = FakeClient {
            sender: FakeSender { packets, gate: Some(gate.clone()) }, events: event_rx,
        };
        let mut output = OutputSink::Memory(Vec::new());
        let upstream = async {
            assert_eq!(received.recv().await.unwrap(), i16_to_pcm16le(&[1; 320]));
            ctx.stop_requested.cancel();
            tokio::time::sleep(Duration::from_secs(2)).await;
            gate.add_permits(1);
            drop(writer);
            assert!(received.recv().await.unwrap().is_empty());
            // 停止后合计已超过旧的 10 秒总期限，但仍在独立结果等待期内。
            tokio::time::sleep(Duration::from_secs(9)).await;
            events.send(Ok(TranslatorEvent::OutputAudio { pcm16: vec![1, 0, 2, 0] })).unwrap();
            events.send(Ok(TranslatorEvent::SessionFinished)).unwrap();
        };
        let (outcome, ()) = tokio::join!(pump_events(&ctx, "测试", &mut client,
            &mut audio_rx, &capture, &mut output), upstream);
        assert!(matches!(outcome.unwrap(), ReceiveOutcome::Complete));
        assert!(!ctx.token.is_cancelled());
        let OutputSink::Memory(chunks) = output else { unreachable!() };
        assert!(chunks.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn finish_timeouts_discard_received_audio_without_cancelling_peer() {
        for block_input in [true, false] {
            let ctx = context();
            let (writer, mut audio_rx, _faults) = capture_channel();
            let capture = writer.control.clone();
            capture.activate();
            ctx.stop_requested.cancel();
            // 持有生产端模拟采集收尾卡住；释放后则模拟上游一直不回最终确认。
            let _held_writer = if block_input { Some(writer) } else { drop(writer); None };
            let (packets, _received) = mpsc::unbounded_channel();
            let (events, event_rx) = mpsc::unbounded_channel();
            events.send(Ok(TranslatorEvent::OutputAudio { pcm16: vec![3, 0] })).unwrap();
            let mut client = FakeClient { sender: FakeSender { packets, gate: None }, events: event_rx };
            let mut output = OutputSink::Memory(Vec::new());
            let outcome = pump_events(&ctx, "测试", &mut client,
                &mut audio_rx, &capture, &mut output).await.unwrap();
            assert!(matches!(outcome, ReceiveOutcome::Incomplete(_)));
            assert!(!ctx.token.is_cancelled());
            let OutputSink::Memory(chunks) = output else { unreachable!() };
            assert!(chunks.is_empty());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn write_failure_during_stop_clears_received_audio() {
        let ctx = context();
        let (writer, mut audio_rx, _faults) = capture_channel();
        let capture = writer.control.clone();
        capture.activate();
        writer.push(&[1; 320]);
        let gate = Arc::new(Semaphore::new(0));
        let (packets, mut received) = mpsc::unbounded_channel();
        let (events, event_rx) = mpsc::unbounded_channel();
        let mut client = FakeClient {
            sender: FakeSender { packets, gate: Some(gate.clone()) }, events: event_rx,
        };
        let mut output = OutputSink::Memory(Vec::new());
        let upstream = async {
            received.recv().await.unwrap();
            events.send(Ok(TranslatorEvent::OutputAudio { pcm16: vec![5, 0] })).unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
            ctx.stop_requested.cancel();
            gate.close();
        };
        let (outcome, ()) = tokio::join!(pump_events(&ctx, "测试", &mut client,
            &mut audio_rx, &capture, &mut output), upstream);
        assert!(matches!(outcome.unwrap(), ReceiveOutcome::Incomplete(_)));
        assert!(!ctx.token.is_cancelled());
        let OutputSink::Memory(chunks) = output else { unreachable!() };
        assert!(chunks.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn stop_interrupts_both_backpressured_outputs_and_ignores_late_audio() {
        use super::super::output::BackpressuredOutput;
        use std::sync::Mutex;

        for model in [ModelType::Doubao, ModelType::Qwen] {
            let mut ctx = context();
            ctx.req.model = model;
            let (mic_writer, mut mic_audio, _mic_faults) = capture_channel();
            let (speaker_writer, mut speaker_audio, _speaker_faults) = capture_channel();
            let mic_capture = mic_writer.control.clone();
            let speaker_capture = speaker_writer.control.clone();
            mic_capture.activate();
            speaker_capture.activate();
            let (mic_packets, mut mic_received) = mpsc::unbounded_channel();
            let (speaker_packets, mut speaker_received) = mpsc::unbounded_channel();
            let (mic_events, mic_event_rx) = mpsc::unbounded_channel();
            let (speaker_events, speaker_event_rx) = mpsc::unbounded_channel();
            let mut mic_client = FakeClient {
                sender: FakeSender { packets: mic_packets, gate: None }, events: mic_event_rx,
            };
            let mut speaker_client = FakeClient {
                sender: FakeSender { packets: speaker_packets, gate: None }, events: speaker_event_rx,
            };
            let rate = upstream_output_rate(model);
            let mic_written = Arc::new(Mutex::new(Vec::new()));
            let speaker_written = Arc::new(Mutex::new(Vec::new()));
            let mut mic_output = OutputSink::Backpressured(BackpressuredOutput::new(
                rate, mic_written.clone(), Arc::new(Semaphore::new(3)),
            ));
            let mut speaker_output = OutputSink::Backpressured(BackpressuredOutput::new(
                rate, speaker_written.clone(), Arc::new(Semaphore::new(3)),
            ));
            for events in [&mic_events, &speaker_events] {
                events.send(Ok(TranslatorEvent::OutputAudio {
                    pcm16: i16_to_pcm16le(&vec![4000; rate as usize * 6]),
                })).unwrap();
                events.send(Ok(TranslatorEvent::TranslationText {
                    text: "最终字幕".into(), partial: false,
                })).unwrap();
            }
            let user = async {
                tokio::time::sleep(Duration::from_millis(20)).await;
                assert_eq!(mic_written.lock().unwrap().len(), 3);
                assert_eq!(speaker_written.lock().unwrap().len(), 3);
                ctx.stop_requested.cancel();
                drop(mic_writer);
                drop(speaker_writer);
                assert!(mic_received.recv().await.unwrap().is_empty());
                assert!(speaker_received.recv().await.unwrap().is_empty());
                for events in [&mic_events, &speaker_events] {
                    events.send(Ok(TranslatorEvent::OutputAudio { pcm16: vec![99, 0] })).unwrap();
                    events.send(Ok(TranslatorEvent::SessionFinished)).unwrap();
                }
            };
            let (mic, speaker, ()) = tokio::time::timeout(Duration::from_millis(200), async {
                tokio::join!(
                    pump_events(&ctx, "双向-麦克风", &mut mic_client, &mut mic_audio,
                        &mic_capture, &mut mic_output),
                    pump_events(&ctx, "双向-扬声器", &mut speaker_client, &mut speaker_audio,
                        &speaker_capture, &mut speaker_output),
                    user,
                )
            }).await.unwrap();
            assert!(matches!(mic.unwrap(), ReceiveOutcome::Complete));
            assert!(matches!(speaker.unwrap(), ReceiveOutcome::Complete));
            assert_eq!(mic_output.drain_timeout(), OUTPUT_DRAIN_TIMEOUT);
            assert_eq!(speaker_output.drain_timeout(), OUTPUT_DRAIN_TIMEOUT);
            assert_eq!(mic_written.lock().unwrap().len(), 3);
            assert_eq!(speaker_written.lock().unwrap().len(), 3);
            assert!(mic_client.events.is_empty());
            assert!(speaker_client.events.is_empty());
            assert!(!ctx.token.is_cancelled());
        }
    }
}
