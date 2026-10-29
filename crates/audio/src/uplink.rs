//! 上行空窗时钟。真实采样立即转发，只有静音使用定时发送。
use std::time::{Duration, Instant};

pub const SILENCE_FRAMES: usize = 320;
pub const SILENCE_PERIOD: Duration = Duration::from_millis(20);
pub const MAX_SILENCE_FRAMES: usize = SILENCE_FRAMES * 3;
const MIN_IDLE_GAP: Duration = Duration::from_millis(100);

pub struct UplinkClock {
    last_real: Instant,
    next_silence: Option<Instant>,
    media_until: Instant,
}

impl UplinkClock {
    pub fn new(now: Instant) -> Self {
        Self {
            last_real: now,
            next_silence: None,
            media_until: now,
        }
    }

    /// 入队时间仅用于等待统计；是否空窗另由采集端确认。
    pub fn real_audio(&mut self, frames: usize, enqueued_at: Instant) {
        let span = pcm_duration(frames);
        let start = enqueued_at.checked_sub(span).unwrap_or(enqueued_at);
        self.media_until = self.media_until.max(start) + span;
        self.last_real = self.last_real.max(enqueued_at);
        self.next_silence = None;
    }

    pub fn silence_deadline(&self, callback_frames: usize) -> Instant {
        // 包含设备回调批量产生采样的间隔；不把一时空队列判为静音。
        let grace = if callback_frames == 0 {
            // 尚未观察到设备回调时，覆盖允许的最大采集块，防止首块被误判。
            Duration::from_secs(2)
        } else {
            MIN_IDLE_GAP.max(pcm_duration(callback_frames) * 2 + SILENCE_PERIOD)
        };
        (self.last_real + grace)
            .max(self.next_silence.unwrap_or(self.last_real))
            .max(self.media_until)
    }

    pub fn silence_frames(&self, now: Instant) -> usize {
        let late = self.next_silence.map(|due| now.saturating_duration_since(due))
            .unwrap_or_default();
        // 短暂写入等待合为一包，最多 60 毫秒；长时间迟到不突发回放静音。
        let periods = (late.as_millis() / SILENCE_PERIOD.as_millis() + 1).min(3) as usize;
        SILENCE_FRAMES * periods
    }

    pub fn silence_sent(&mut self, started_at: Instant, frames: usize) {
        let next = self.next_silence.unwrap_or(started_at) + pcm_duration(frames);
        self.next_silence = Some(if next <= started_at {
            started_at + SILENCE_PERIOD
        } else {
            next
        });
        // 使用写入开始时刻，不把每次写入耗时再叠加到绝对节拍上。
        self.media_until = self.media_until.max(started_at);
    }

    pub fn idle_for(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.last_real)
    }
}

pub fn pcm_duration(frames: usize) -> Duration {
    Duration::from_secs_f64(frames as f64 / super::TARGET_SAMPLE_RATE as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn irregular_continuous_capture_does_not_insert_silence() {
        let start = Instant::now();
        let mut clock = UplinkClock::new(start);
        let mut at = start;
        for frames in [160, 511, 1, 1024, 319, 128, 640].into_iter().cycle().take(500) {
            at += pcm_duration(frames);
            clock.real_audio(frames, at);
            assert!(clock.silence_deadline(1024) > at + Duration::from_millis(30));
        }
    }

    #[test]
    fn late_timer_does_not_replay_silence_debt() {
        let start = Instant::now();
        let mut clock = UplinkClock::new(start);
        let late = start + Duration::from_secs(1);
        clock.silence_sent(late, SILENCE_FRAMES);
        assert_eq!(clock.silence_deadline(160), late + SILENCE_PERIOD);
        clock.real_audio(160, late + Duration::from_millis(5));
        assert!(clock.silence_deadline(160) >= late + Duration::from_millis(105));
    }

    #[test]
    fn queued_real_audio_is_not_throttled_by_the_clock() {
        let start = Instant::now();
        let mut clock = UplinkClock::new(start);
        // 多个迟到块可以连续送出，时钟只推迟下一次合成静音。
        for _ in 0..5 {
            clock.real_audio(1600, start);
        }
        assert!(clock.silence_deadline(1600) >= start + Duration::from_millis(400));
    }

    #[test]
    fn unknown_callback_and_large_callbacks_have_startup_grace() {
        let start = Instant::now();
        let mut clock = UplinkClock::new(start);
        assert!(clock.silence_deadline(0) >= start + Duration::from_secs(2));
        clock.real_audio(16_384, start);
        assert!(clock.silence_deadline(16_384) > start + Duration::from_secs(2));
    }

    #[test]
    fn thirty_ms_writes_preserve_silence_cadence_without_unbounded_bursts() {
        let start = Instant::now();
        let mut clock = UplinkClock::new(start);
        let mut now = start + Duration::from_secs(2);
        let first = now;
        let mut sent_frames = 0;
        for _ in 0..100 {
            let frames = clock.silence_frames(now);
            assert!(frames <= MAX_SILENCE_FRAMES);
            sent_frames += frames;
            clock.silence_sent(now, frames);
            now += Duration::from_millis(30);
        }
        let wall = now.duration_since(first);
        assert!(wall.abs_diff(pcm_duration(sent_frames)) <= SILENCE_PERIOD);
        let late = now + Duration::from_secs(10);
        assert_eq!(clock.silence_frames(late), MAX_SILENCE_FRAMES);
        clock.silence_sent(late, MAX_SILENCE_FRAMES);
        assert_eq!(clock.silence_deadline(160), late + SILENCE_PERIOD);
    }
}
