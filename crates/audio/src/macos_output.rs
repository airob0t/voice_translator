//! macOS 专用的有界音频队列。回调仅访问预分配存储和原子变量。
//! 单生产者持有写位置，单消费者持有读位置；满载时返回实际写入长度。
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use xingyi_core::ModelType;
const END: u32 = 1 << 16;
const TAIL_WAIT: Duration = Duration::from_millis(240);
struct Slot {
    value: AtomicU32,
    generation: AtomicU64,
}
struct Shared {
    slots: Box<[Slot]>,
    read: AtomicUsize,
    write: AtomicUsize,
    consumer_alive: AtomicBool,
}
pub struct PcmProducer {
    shared: Arc<Shared>,
    segment_open: bool,
    generation: u64,
}
pub struct PcmConsumer {
    shared: Arc<Shared>,
    generation: u64,
    prime_frames: usize,
    fade_frames: usize,
    primed: bool,
    fade_position: usize,
    last_gain: f32,
    last_write: usize,
    last_arrival: Instant,
}
pub fn pcm_output_queue(model: ModelType, rate: u32) -> (PcmProducer, PcmConsumer) {
    let prime_ms = match model {
        ModelType::Doubao => 120,
        ModelType::Qwen => 180,
    };
    queue(
        rate as usize * 5,
        rate as usize * prime_ms / 1000,
        rate as usize * 5 / 1000,
    )
}
fn queue(capacity: usize, prime: usize, fade: usize) -> (PcmProducer, PcmConsumer) {
    let shared = Arc::new(Shared {
        slots: (0..capacity.max(1) + 1)
            .map(|_| Slot { value: AtomicU32::new(0), generation: AtomicU64::new(0) })
            .collect(),
        read: AtomicUsize::new(0),
        write: AtomicUsize::new(0),
        consumer_alive: AtomicBool::new(true),
    });
    (
        PcmProducer {
            shared: shared.clone(),
            segment_open: false,
            generation: 0,
        },
        PcmConsumer {
            shared,
            generation: 0,
            prime_frames: prime.max(1),
            fade_frames: fade,
            primed: false,
            fade_position: 0,
            last_gain: 0.0,
            last_write: 0,
            last_arrival: Instant::now(),
        },
    )
}
impl PcmProducer {
    /// 每次接收状态切换后由唯一生产者调用，不把旧片段的句尾带到新一代。
    pub fn set_generation(&mut self, generation: u64) {
        self.generation = generation;
        self.segment_open = false;
    }

    /// 仅用于无新样本写入时观察消费进度；该位置会在环形队列边界回绕。
    pub fn read_position(&self) -> usize {
        self.shared.read.load(Ordering::Acquire)
    }

    pub fn is_drained(&self) -> bool {
        self.shared.read.load(Ordering::Acquire) == self.shared.write.load(Ordering::Acquire)
    }

    pub fn is_closed(&self) -> bool {
        !self.shared.consumer_alive.load(Ordering::Acquire)
    }
    pub fn push(&mut self, samples: &[i16]) -> usize {
        let size = self.shared.slots.len();
        let read = self.shared.read.load(Ordering::Acquire);
        let write = self.shared.write.load(Ordering::Relaxed);
        let free = (read + size - write - 1) % size;
        let count = samples.len().min(free);
        self.segment_open |= count > 0;
        for (offset, sample) in samples.iter().take(count).enumerate() {
            let slot = &self.shared.slots[(write + offset) % size];
            slot.value.store(*sample as u16 as u32, Ordering::Relaxed);
            slot.generation.store(self.generation, Ordering::Relaxed);
        }
        self.shared
            .write
            .store((write + count) % size, Ordering::Release);
        count
    }
    pub fn finish_segment(&mut self) -> bool {
        if !self.segment_open {
            return true;
        }
        let size = self.shared.slots.len();
        let write = self.shared.write.load(Ordering::Relaxed);
        let next = (write + 1) % size;
        if next == self.shared.read.load(Ordering::Acquire) {
            return false;
        }
        self.shared.slots[write].value.store(END, Ordering::Relaxed);
        self.shared.slots[write].generation.store(self.generation, Ordering::Relaxed);
        self.shared.write.store(next, Ordering::Release);
        self.segment_open = false;
        true
    }
}
impl PcmConsumer {
    /// 清理时旧写入可能尚未发布；之后迟到的旧代样本也必须由 render 丢弃。
    pub fn set_generation(&mut self, generation: u64) {
        self.generation = generation;
        self.discard_pending();
    }

    /// 仅由消费者在虚拟麦克风无人接收时清理本地待播内容，不修改驱动读位置。
    pub fn discard_pending(&mut self) {
        let write = self.shared.write.load(Ordering::Acquire);
        self.shared.read.store(write, Ordering::Release);
        self.primed = false;
        self.fade_position = 0;
        self.last_gain = 0.0;
        self.last_write = write;
        self.last_arrival = Instant::now();
    }

    /// 前方音频数量，以及是否见到句尾或已发布数据的末尾。
    fn inspect(&self, read: usize, write: usize, limit: usize) -> (usize, bool, bool) {
        let size = self.shared.slots.len();
        let available = (write + size - read) % size;
        for offset in 0..available.min(limit) {
            let slot = &self.shared.slots[(read + offset) % size];
            if slot.generation.load(Ordering::Relaxed) != self.generation
                || slot.value.load(Ordering::Relaxed) == END {
                return (offset, true, true);
            }
        }
        (available.min(limit), false, available <= limit)
    }
    pub fn render(&mut self, out: &mut [i16], now: Instant) -> usize {
        out.fill(0);
        let size = self.shared.slots.len();
        let mut offset = 0;
        let mut played = 0;
        while offset < out.len() {
            let read = self.shared.read.load(Ordering::Relaxed);
            let write = self.shared.write.load(Ordering::Acquire);
            if write != self.last_write {
                self.last_write = write;
                self.last_arrival = now;
            }
            let limit = (out.len() - offset + self.fade_frames + 1).max(self.prime_frames + 1);
            let (frames, ended, tail) = self.inspect(read, write, limit);
            if frames == 0 {
                self.primed = false;
                self.fade_position = 0;
                self.last_gain = 0.0;
                if ended {
                    self.shared.read.store((read + 1) % size, Ordering::Release);
                    continue;
                }
                break;
            }
            if !self.primed {
                if frames < self.prime_frames
                    && !ended
                    && now.saturating_duration_since(self.last_arrival) < TAIL_WAIT
                {
                    break;
                }
                self.primed = true;
                self.fade_position = 0;
            }
            let count = frames.min(out.len() - offset);
            for index in 0..count {
                let sample =
                    self.shared.slots[(read + index) % size].value.load(Ordering::Relaxed) as u16 as i16;
                let gain = if self.fade_frames == 0 {
                    1.0
                } else {
                    let start = (self.fade_position + 1).min(self.fade_frames) as f32
                        / self.fade_frames as f32;
                    let end = if tail {
                        (frames - index - 1).min(self.fade_frames) as f32 / self.fade_frames as f32
                    } else {
                        1.0
                    };
                    // 数据在淡出中补齐时，不能从部分衰减直接跳回满音量。
                    // 包络跨回调保存，恢复最多每帧一个淡变步长。
                    start
                        .min(end)
                        .min(self.last_gain + 1.0 / self.fade_frames as f32)
                };
                out[offset + index] = (sample as f32 * gain).round() as i16;
                self.last_gain = gain;
                self.fade_position = self.fade_position.saturating_add(1);
            }
            self.shared
                .read
                .store((read + count) % size, Ordering::Release);
            offset += count;
            played += count;
            if count == frames && tail {
                self.primed = false;
                self.fade_position = 0;
                self.last_gain = 0.0;
            }
        }
        played
    }
}
impl Drop for PcmConsumer {
    fn drop(&mut self) {
        self.shared.consumer_alive.store(false, Ordering::Release);
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_old_writer_cannot_replay_audio_after_receiver_reconnects() {
        let (mut tx, mut rx) = queue(32, 1, 0);
        tx.push(&[-1, -2, -3]);
        rx.set_generation(1);
        rx.set_generation(2);
        // 确定性构造旧写入晚于离线、重接和清队列才发布的交错，无需碰运气调度线程。
        tx.push(&[-4, -5, -6]);
        tx.finish_segment();
        tx.set_generation(2);
        tx.push(&[7, 8, 9]);
        tx.finish_segment();
        let mut out = [0; 16];
        assert_eq!(rx.render(&mut out, Instant::now()), 3);
        assert_eq!(&out[..3], &[7, 8, 9]);
        assert!(out[3..].iter().all(|sample| *sample == 0));
        assert!(tx.is_drained());
    }

    #[test]
    fn receiver_reconnect_discards_old_queue_without_replaying_its_end_marker() {
        let (mut tx, mut rx) = queue(16, 1, 0);
        assert_eq!(tx.push(&[1, 2, 3]), 3);
        assert!(tx.finish_segment());
        rx.discard_pending();
        assert!(tx.is_drained());
        assert_eq!(tx.push(&[7, 8, 9]), 3);
        assert!(tx.finish_segment());
        let mut out = [0; 8];
        assert_eq!(rx.render(&mut out, Instant::now()), 3);
        assert_eq!(out, [7, 8, 9, 0, 0, 0, 0, 0]);
        assert!(tx.is_drained());
    }

    #[test]
    fn refill_during_fade_does_not_jump_back_to_full_volume() {
        let (mut tx, mut rx) = queue(64, 1, 5);
        tx.push(&[1000; 20]);
        let mut before = [0; 17];
        rx.render(&mut before, Instant::now());
        assert_eq!(before[16], 600);
        tx.push(&[1000; 20]);
        let mut after = [0; 8];
        rx.render(&mut after, Instant::now());
        // 连续直流样本的变化只能来自包络；每帧最多一个淡变步长。
        let mut previous = before[16];
        for sample in after {
            assert!(
                (sample - previous).abs() <= 200,
                "包络跳变: {previous} -> {sample}"
            );
            previous = sample;
        }
    }

    #[test]
    fn full_queue_preserves_old_audio_and_retries_remainder() {
        let (mut tx, mut rx) = queue(4, 1, 0);
        assert_eq!(tx.push(&[1, 2, 3, 4, 5, 6]), 4);
        assert_eq!(tx.push(&[5, 6]), 0);
        let mut out = [0; 3];
        assert_eq!(rx.render(&mut out, Instant::now()), 3);
        assert_eq!(out, [1, 2, 3]);
        assert_eq!(tx.push(&[5, 6]), 2);
        assert_eq!(rx.render(&mut out, Instant::now()), 3);
        assert_eq!(out, [4, 5, 6]);
    }
    #[test]
    fn completed_short_sentences_do_not_wait_or_raise_prime() {
        let (mut tx, mut rx) = queue(64, 20, 0);
        for _ in 0..10 {
            assert_eq!(tx.push(&[1, 2, 3]), 3);
            assert!(tx.finish_segment());
            let mut out = [0; 8];
            assert_eq!(rx.render(&mut out, Instant::now()), 3);
            assert_eq!(out, [1, 2, 3, 0, 0, 0, 0, 0]);
            assert_eq!(rx.prime_frames, 20);
        }
    }
    #[test]
    fn fades_forward_to_zero_across_callbacks_without_replaying_tail() {
        let (mut tx, mut rx) = queue(32, 1, 3);
        tx.push(&[300, 300, 300, 300, 300, 300]);
        tx.finish_segment();
        let mut a = [0; 4];
        let mut b = [0; 4];
        rx.render(&mut a, Instant::now());
        assert_eq!(rx.render(&mut b, Instant::now()), 2);
        assert_eq!(a, [100, 200, 300, 200]);
        assert_eq!(b, [100, 0, 0, 0]);
        rx.render(&mut b, Instant::now());
        assert_eq!(b, [0; 4]);
    }
    #[test]
    fn concurrent_backpressure_keeps_every_sample_in_order() {
        let (mut tx, mut rx) = queue(127, 1, 0);
        let writer = std::thread::spawn(move || {
            for i in 0..50_000 {
                while tx.push(&[i as i16]) == 0 {
                    std::thread::yield_now();
                }
            }
        });
        let mut expected = 0;
        let mut chunk = [0; 73];
        while expected < 50_000 {
            let n = rx.render(&mut chunk, Instant::now());
            for sample in chunk.iter().take(n) {
                assert_eq!(*sample, expected as i16);
                expected += 1;
            }
            if n == 0 {
                std::thread::yield_now();
            }
        }
        writer.join().unwrap();
    }
}
