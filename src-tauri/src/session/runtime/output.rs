//! 保存尚未进入设备队列的译音；异步写入被取消后仍可从原位置继续。
use std::time::Duration;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::OUTPUT_STALL_TIMEOUT;

#[derive(Default)]
pub(super) struct OutputProgress {
    observed: Option<(usize, Instant)>,
}

impl OutputProgress {
    fn check(&mut self, position: usize) -> Result<(), anyhow::Error> {
        match self.observed {
            Some((previous, since)) if previous == position => {
                if since.elapsed() >= OUTPUT_STALL_TIMEOUT {
                    anyhow::bail!("输出设备连续 5 秒没有消费译音，请检查设备");
                }
            }
            _ => self.observed = Some((position, Instant::now())),
        }
        Ok(())
    }
}

async fn wait_tick(token: &CancellationToken) -> Result<(), anyhow::Error> {
    tokio::select! {
        biased;
        _ = token.cancelled() => anyhow::bail!("音频输出已取消"),
        _ = tokio::time::sleep(Duration::from_millis(2)) => Ok(()),
    }
}

#[derive(Default)]
pub(super) struct PendingPcm {
    samples: Vec<i16>,
    offset: usize,
    progress: OutputProgress,
}

impl PendingPcm {
    // 接收和转换后的样本必须在首次 await 前转交给输出对象。
    pub(super) fn append(&mut self, samples: Vec<i16>) {
        if self.offset == self.samples.len() {
            self.samples = samples;
            self.offset = 0;
            self.progress = OutputProgress::default();
        } else {
            self.samples.extend(samples);
        }
    }

    pub(super) fn duration(&self, rate: u32) -> Duration {
        Duration::from_secs_f64((self.samples.len() - self.offset) as f64 / rate as f64)
    }

    pub(super) async fn flush(
        &mut self,
        token: &CancellationToken,
        mut write: impl FnMut(&[i16]) -> Result<usize, anyhow::Error>,
    ) -> Result<(), anyhow::Error> {
        while self.offset < self.samples.len() {
            if token.is_cancelled() {
                anyhow::bail!("音频输出已取消");
            }
            let count = write(&self.samples[self.offset..])?;
            // 写入和记录偏移之间不让出执行权，取消后既不重播也不漏播。
            self.offset += count;
            if self.offset < self.samples.len() {
                self.progress.check(self.offset)?;
                wait_tick(token).await?;
            }
        }
        self.samples.clear();
        self.offset = 0;
        self.progress = OutputProgress::default();
        Ok(())
    }
}

/// 用消费位置检测句尾标记和排空等待；持续推进的长句不受总时长 5 秒限制。
pub(super) async fn wait_for_output(
    progress: &mut OutputProgress,
    token: &CancellationToken,
    mut poll: impl FnMut() -> Result<(bool, usize), anyhow::Error>,
) -> Result<(), anyhow::Error> {
    loop {
        if token.is_cancelled() {
            anyhow::bail!("音频输出已取消");
        }
        let (done, position) = poll()?;
        if done {
            *progress = OutputProgress::default();
            return Ok(());
        }
        progress.check(position)?;
        wait_tick(token).await?;
    }
}

#[cfg(test)]
pub(super) struct BackpressuredOutput {
    pending: PendingPcm,
    processor: xingyi_audio::OutputAudioProcessor,
    rate: u32,
    token: CancellationToken,
    written: std::sync::Arc<std::sync::Mutex<Vec<i16>>>,
    space: std::sync::Arc<tokio::sync::Semaphore>,
}

#[cfg(test)]
impl BackpressuredOutput {
    pub(super) fn interrupt(&mut self) {
        self.token.cancel();
        self.pending = PendingPcm::default();
        self.processor.reset();
    }

    pub(super) fn new(
        rate: u32,
        written: std::sync::Arc<std::sync::Mutex<Vec<i16>>>,
        space: std::sync::Arc<tokio::sync::Semaphore>,
    ) -> Self {
        Self {
            pending: PendingPcm::default(),
            processor: xingyi_audio::OutputAudioProcessor::new(rate, rate).unwrap(),
            rate,
            token: CancellationToken::new(),
            written,
            space,
        }
    }

    pub(super) async fn push_pcm16le(&mut self, pcm: &[u8], rate: u32) -> Result<(), anyhow::Error> {
        self.pending.append(self.processor.process(pcm, rate, self.rate)?);
        self.flush().await
    }

    async fn flush(&mut self) -> Result<(), anyhow::Error> {
        let written = &self.written;
        let space = &self.space;
        self.pending.flush(&self.token, |samples| {
            let count = samples.len().min(space.available_permits());
            if count > 0 {
                space.try_acquire_many(count as u32)?.forget();
                written.lock().unwrap().extend_from_slice(&samples[..count]);
            }
            Ok(count)
        }).await
    }

    pub(super) fn pending_duration(&self) -> Duration {
        self.pending.duration(self.rate)
    }

    pub(super) async fn drain(&mut self) -> Result<(), anyhow::Error> {
        self.flush().await?;
        self.pending.append(self.processor.finish_segment()?);
        self.flush().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::sync::Semaphore;
    use xingyi_audio::i16_to_pcm16le;

    #[tokio::test(start_paused = true)]
    async fn cancelled_write_resumes_at_the_first_unwritten_sample() {
        let written = Arc::new(Mutex::new(Vec::new()));
        let space = Arc::new(Semaphore::new(3));
        let mut output = BackpressuredOutput::new(16000, written.clone(), space.clone());
        let samples = vec![1, 2, 3, 4, 5, 6, 7];
        let pcm = i16_to_pcm16le(&samples);
        assert!(tokio::time::timeout(Duration::from_millis(20), output.push_pcm16le(&pcm, 16000))
            .await.is_err());
        assert_eq!(*written.lock().unwrap(), samples[..3]);
        assert_eq!(output.pending_duration(), Duration::from_micros(250));
        // 第二次恢复又被取消，已经写入的偏移同样不能退回。
        space.add_permits(2);
        assert!(tokio::time::timeout(Duration::from_millis(20), output.drain()).await.is_err());
        space.add_permits(2);
        output.drain().await.unwrap();
        assert_eq!(*written.lock().unwrap(), samples);
        assert_eq!(output.pending_duration(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_does_not_reset_a_stalled_write_deadline() {
        let mut pending = PendingPcm::default();
        let token = CancellationToken::new();
        pending.append(vec![1]);
        let started = Instant::now();
        assert!(tokio::time::timeout(Duration::from_secs(4), pending.flush(&token, |_| Ok(0)))
            .await.is_err());
        let error = pending.flush(&token, |_| Ok(0)).await.unwrap_err();
        assert!(error.to_string().contains("连续 5 秒"));
        assert!(started.elapsed() < Duration::from_secs(6));
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_resampler_tail_is_kept_until_it_can_be_written() {
        let written = Arc::new(Mutex::new(Vec::new()));
        let space = Arc::new(Semaphore::new(3));
        let mut output = BackpressuredOutput::new(24000, written.clone(), space.clone());
        let pcm = i16_to_pcm16le(&[1, 2, 3, 4, 5, 6, 7]);
        let mut processor = xingyi_audio::OutputAudioProcessor::new(16000, 24000).unwrap();
        let mut expected = processor.process(&pcm, 16000, 24000).unwrap();
        let converted = expected.len();
        let tail = processor.finish_segment().unwrap();
        assert!(!tail.is_empty());
        expected.extend_from_slice(&tail);
        assert!(tokio::time::timeout(Duration::from_millis(20), output.push_pcm16le(&pcm, 16000))
            .await.is_err());
        space.add_permits(converted - 3);
        assert!(tokio::time::timeout(Duration::from_millis(20), output.drain()).await.is_err());
        assert_eq!(written.lock().unwrap().len(), converted);
        space.add_permits(tail.len());
        output.drain().await.unwrap();
        assert_eq!(*written.lock().unwrap(), expected);
    }

    #[tokio::test(start_paused = true)]
    async fn drain_allows_long_audio_while_consumption_advances() {
        let token = CancellationToken::new();
        let started = Instant::now();
        let mut progress = OutputProgress::default();
        wait_for_output(&mut progress, &token, || {
            let seconds = started.elapsed().as_secs() as usize;
            Ok((seconds >= 12, seconds / 2))
        }).await.unwrap();
        assert!(started.elapsed() >= Duration::from_secs(12));
    }
}
