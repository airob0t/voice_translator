#![allow(unsafe_code)]

use std::{
    ffi::CString,
    mem::size_of,
    ptr::NonNull,
    sync::atomic::{AtomicU32, AtomicU64, Ordering},
};

use libc::{c_int, c_void, off_t, size_t};
use thiserror::Error;

pub const TRANSLATOR_AUDIO_MAGIC: u32 = 0x5441_5544;
pub const TRANSLATOR_AUDIO_VERSION: u32 = 5;
pub const RING_BUFFER_FRAMES: u32 = 16_384;
pub const CHANNELS: u32 = 1;
pub const SAMPLE_RATE_HZ: u32 = 16_000;
pub const FRAME_SIZE_BYTES: usize = 2;
// 对外固定名称，不随协议版本变化。
pub const SHM_INPUT_NAME: &str = "/translatoraudio_input_shm";
pub const SHM_OUTPUT_NAME: &str = "/translatoraudio_output_shm";

#[repr(C)]
pub struct LockFreeRingBuffer {
    pub magic: u32,
    pub version: u32,
    pub write_pos: AtomicU64,
    pub read_pos: AtomicU64,
    pub buffer_size: u32,
    pub sample_rate: AtomicU32,
    pub channels: u32,
    pub bits_per_sample: u32,
    pub dropped_frames: AtomicU64,
    pub io_buffer_frames: AtomicU32,
    pub reserved: [u8; 4],
    /// 驱动发布：奇数表示有接收方，偶数表示无接收方；每次边界递增。
    pub receiver_state: AtomicU64,
    /// 唯一写者确认的接收代次，以及该代次开始前的写位置。
    pub producer_state: AtomicU64,
    pub producer_start: AtomicU64,
}

#[derive(Debug, Error)]
pub enum ShmError {
    #[error("shared memory not available: {0}")]
    NotAvailable(String),
    #[error("invalid contract: magic={magic:#010x} version={version}")]
    InvalidContract { magic: u32, version: u32 },
    #[error("unsupported audio format: sample_rate={sample_rate} channels={channels} bits_per_sample={bits_per_sample}")]
    UnsupportedFormat {
        sample_rate: u32,
        channels: u32,
        bits_per_sample: u32,
    },
    #[error("共享内存读写位置不符合队列约束，请停止其他音频实例")]
    InvalidPositions,
    #[error("invalid buffer size: {0}")]
    InvalidBufferSize(u32),
    #[error("mmap failed: {0}")]
    Map(String),
    #[error("shm_open failed: {0}")]
    Open(String),
}

pub struct RingClient {
    fd: c_int,
    ptr: NonNull<LockFreeRingBuffer>,
    len: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RingStatus {
    pub capacity_frames: u32,
    pub queued_frames: u32,
    pub read_position: u64,
    pub dropped_frames: u64,
    pub io_buffer_frames: u32,
    pub receiver_state: u64,
}

fn ring_status(rb: &LockFreeRingBuffer) -> Result<RingStatus, ShmError> {
    let capacity = validate_ring(rb)? as u64;
    let write_pos = rb.write_pos.load(Ordering::Acquire);
    let read_pos = rb.read_pos.load(Ordering::Acquire);
    let distance = write_pos
        .checked_sub(read_pos)
        .filter(|d| *d <= capacity)
        .ok_or(ShmError::InvalidPositions)?;
    Ok(RingStatus {
        capacity_frames: capacity as u32,
        queued_frames: distance.min(capacity) as u32,
        read_position: read_pos,
        dropped_frames: rb.dropped_frames.load(Ordering::Acquire),
        io_buffer_frames: rb
            .io_buffer_frames
            .load(Ordering::Acquire)
            .min(capacity as u32),
        receiver_state: rb.receiver_state.load(Ordering::Acquire),
    })
}

// The mapping is owned by one RingClient value and all shared positions are
// atomic. Moving that owner between tokio worker threads is safe; concurrent
// access still requires `&mut self`, so RingClient is intentionally not Sync.
unsafe impl Send for RingClient {}

impl RingClient {
    pub fn open_input() -> Result<Self, ShmError> {
        open_ring(SHM_INPUT_NAME)
    }

    pub fn open_output() -> Result<Self, ShmError> {
        let mut ring = open_ring(SHM_OUTPUT_NAME)?;
        ring.begin_capture()?;
        Ok(ring)
    }

    /// 仅由虚拟扬声器的唯一消费者在开始采集时调用。
    /// 丢弃启动前已发布的旧声音；正在写入但未发布的新帧仍可正常读取。
    fn begin_capture(&mut self) -> Result<(), ShmError> {
        validate_ring(self.rb())?;
        let write = self.rb().write_pos.load(Ordering::Acquire);
        self.rb().read_pos.store(write, Ordering::Release);
        Ok(())
    }

    fn rb(&self) -> &LockFreeRingBuffer {
        unsafe { self.ptr.as_ref() }
    }

    pub fn sample_rate(&self) -> u32 {
        self.rb().sample_rate.load(Ordering::Acquire)
    }

    /// v4 满载不覆盖；dropped_frames 统计驱动来不及入队的采集帧。
    pub fn status(&self) -> Result<RingStatus, ShmError> {
        ring_status(self.rb())
    }

    /// 调用方先清理旧代本地 PCM，再由唯一写者发布边界；绝不改驱动读位置。
    pub fn acknowledge_receiver(&mut self, state: u64) -> Result<bool, ShmError> {
        validate_ring(self.rb())?;
        if self.rb().receiver_state.load(Ordering::Acquire) != state {
            return Ok(false);
        }
        let write = self.rb().write_pos.load(Ordering::Relaxed);
        self.rb().producer_start.store(write, Ordering::Relaxed);
        self.rb().producer_state.store(state, Ordering::Release);
        Ok(true)
    }

    /// None 表示渲染期间发生重接；这一块属于旧代，不再提交。
    /// 检查之后才发生的重接由驱动按 producer_state/start 丢弃在途旧写入。
    pub fn write_microphone_frames(
        &mut self,
        samples: &[i16],
        state: u64,
    ) -> Result<Option<u32>, ShmError> {
        if self.rb().receiver_state.load(Ordering::Acquire) != state
            || self.rb().producer_state.load(Ordering::Acquire) != state
        {
            return Ok(None);
        }
        self.write_frames(samples).map(Some)
    }

    fn audio_ptr(&self) -> *mut i16 {
        unsafe {
            (self.ptr.as_ptr() as *mut u8)
                .add(size_of::<LockFreeRingBuffer>())
                .cast()
        }
    }

    pub fn write_frames(&mut self, samples: &[i16]) -> Result<u32, ShmError> {
        let capacity = validate_ring(self.rb())?;
        let write = self.rb().write_pos.load(Ordering::Relaxed);
        let read = self.rb().read_pos.load(Ordering::Acquire);
        let used = write
            .checked_sub(read)
            .filter(|n| *n <= capacity as u64)
            .ok_or(ShmError::InvalidPositions)? as usize;
        let count = samples.len().min(capacity - used);
        let start = (write % capacity as u64) as usize;
        let first = count.min(capacity - start);
        // 仅写尚未发布的空闲区间；不构造覆盖整个并发缓冲的 Rust 引用。
        unsafe {
            std::ptr::copy_nonoverlapping(samples.as_ptr(), self.audio_ptr().add(start), first);
            std::ptr::copy_nonoverlapping(
                samples.as_ptr().add(first),
                self.audio_ptr(),
                count - first,
            );
        }
        self.rb()
            .write_pos
            .store(write + count as u64, Ordering::Release);
        Ok(count as u32)
    }

    pub fn read_frames(&mut self, samples: &mut [i16]) -> Result<u32, ShmError> {
        let capacity = validate_ring(self.rb())?;
        let read = self.rb().read_pos.load(Ordering::Relaxed);
        let write = self.rb().write_pos.load(Ordering::Acquire);
        let available = write
            .checked_sub(read)
            .filter(|n| *n <= capacity as u64)
            .ok_or(ShmError::InvalidPositions)? as usize;
        let count = samples.len().min(available);
        let start = (read % capacity as u64) as usize;
        let first = count.min(capacity - start);
        // 读位置发布前，v4 生产者不能再次写入这些槽位。
        unsafe {
            std::ptr::copy_nonoverlapping(self.audio_ptr().add(start), samples.as_mut_ptr(), first);
            std::ptr::copy_nonoverlapping(
                self.audio_ptr(),
                samples.as_mut_ptr().add(first),
                count - first,
            );
        }
        self.rb()
            .read_pos
            .store(read + count as u64, Ordering::Release);
        Ok(count as u32)
    }
}

impl Drop for RingClient {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.ptr.as_ptr() as *mut c_void, self.len);
            libc::close(self.fd);
        }
    }
}

fn open_ring(name: &str) -> Result<RingClient, ShmError> {
    let c_name = CString::new(name).map_err(|e| ShmError::Open(e.to_string()))?;
    let fd = unsafe { libc::shm_open(c_name.as_ptr(), libc::O_RDWR, 0o666) };
    if fd < 0 {
        return Err(ShmError::NotAvailable(
            std::io::Error::last_os_error().to_string(),
        ));
    }
    let len = size_of::<LockFreeRingBuffer>() + RING_BUFFER_FRAMES as usize * FRAME_SIZE_BYTES;
    let mut metadata = std::mem::MaybeUninit::<libc::stat>::uninit();
    if unsafe { libc::fstat(fd, metadata.as_mut_ptr()) } != 0
        || unsafe { metadata.assume_init().st_size } < len as i64
    {
        unsafe {
            libc::close(fd);
        }
        return Err(ShmError::Map("共享内存长度不足".into()));
    }
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len as size_t,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd,
            0 as off_t,
        )
    };
    if ptr == libc::MAP_FAILED {
        unsafe {
            libc::close(fd);
        }
        return Err(ShmError::Map(std::io::Error::last_os_error().to_string()));
    }
    let ptr = NonNull::new(ptr as *mut LockFreeRingBuffer)
        .ok_or_else(|| ShmError::Map("null mmap ptr".into()))?;
    let client = RingClient { fd, ptr, len };
    validate_ring(client.rb())?;
    Ok(client)
}

fn validate_ring(rb: &LockFreeRingBuffer) -> Result<usize, ShmError> {
    if rb.magic != TRANSLATOR_AUDIO_MAGIC || rb.version != TRANSLATOR_AUDIO_VERSION {
        return Err(ShmError::InvalidContract {
            magic: rb.magic,
            version: rb.version,
        });
    }
    if rb.buffer_size == 0 || rb.buffer_size > RING_BUFFER_FRAMES {
        return Err(ShmError::InvalidBufferSize(rb.buffer_size));
    }
    let sample_rate = rb.sample_rate.load(Ordering::Acquire);
    if rb.channels != CHANNELS || rb.bits_per_sample != 16 || sample_rate != SAMPLE_RATE_HZ {
        return Err(ShmError::UnsupportedFormat {
            sample_rate,
            channels: rb.channels,
            bits_per_sample: rb.bits_per_sample,
        });
    }
    Ok(rb.buffer_size as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mapped_test_client(capacity: u32, write_pos: u64, read_pos: u64) -> RingClient {
        let len = size_of::<LockFreeRingBuffer>() + capacity as usize * FRAME_SIZE_BYTES;
        let mapping = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        assert_ne!(mapping, libc::MAP_FAILED);
        let rb = mapping as *mut LockFreeRingBuffer;
        unsafe {
            rb.write(LockFreeRingBuffer {
                magic: TRANSLATOR_AUDIO_MAGIC,
                version: TRANSLATOR_AUDIO_VERSION,
                write_pos: AtomicU64::new(write_pos),
                read_pos: AtomicU64::new(read_pos),
                buffer_size: capacity,
                sample_rate: AtomicU32::new(SAMPLE_RATE_HZ),
                channels: CHANNELS,
                bits_per_sample: 16,
                dropped_frames: AtomicU64::new(0),
                io_buffer_frames: AtomicU32::new(512),
                reserved: [0; 4],
                receiver_state: AtomicU64::new(0),
                producer_state: AtomicU64::new(0),
                producer_start: AtomicU64::new(0),
            });
        }
        RingClient {
            fd: -1,
            ptr: NonNull::new(rb).unwrap(),
            len,
        }
    }

    #[test]
    fn constants_match_driver_contract() {
        assert_eq!(TRANSLATOR_AUDIO_MAGIC, 0x5441_5544);
        assert_eq!(TRANSLATOR_AUDIO_VERSION, 5);
        assert_eq!(size_of::<LockFreeRingBuffer>(), 80);
        assert_eq!(std::mem::offset_of!(LockFreeRingBuffer, receiver_state), 56);
        assert_eq!(std::mem::offset_of!(LockFreeRingBuffer, producer_state), 64);
        assert_eq!(std::mem::offset_of!(LockFreeRingBuffer, producer_start), 72);
        assert_eq!(RING_BUFFER_FRAMES, 16_384);
        assert_eq!(CHANNELS, 1);
        assert_eq!(SAMPLE_RATE_HZ, 16_000);
        assert_eq!(FRAME_SIZE_BYTES, 2);
    }

    #[test]
    fn receiver_acknowledgement_preserves_consumer_ownership_and_fences_old_writes() {
        let mut ring = mapped_test_client(8, 0, 0);
        ring.rb().receiver_state.store(1, Ordering::Release);
        assert!(ring.acknowledge_receiver(1).unwrap());
        assert_eq!(ring.write_microphone_frames(&[-1; 4], 1).unwrap(), Some(4));
        ring.rb().receiver_state.store(3, Ordering::Release);
        assert!(!ring.acknowledge_receiver(1).unwrap());
        assert_eq!(ring.write_microphone_frames(&[-2; 4], 1).unwrap(), None);
        assert!(ring.acknowledge_receiver(3).unwrap());
        assert_eq!(
            ring.rb().read_pos.load(Ordering::Acquire),
            0,
            "写者不能代替驱动清队列"
        );
        assert_eq!(ring.rb().producer_start.load(Ordering::Acquire), 4);
        assert_eq!(ring.rb().producer_state.load(Ordering::Acquire), 3);
        assert_eq!(ring.write_microphone_frames(&[2; 4], 3).unwrap(), Some(4));
        assert_eq!(
            ring.rb().producer_start.load(Ordering::Acquire),
            4,
            "正常写入不重设边界"
        );
    }

    #[test]
    fn full_ring_keeps_unread_audio_and_returns_partial_write() {
        let mut ring = mapped_test_client(8, 0, 0);
        assert_eq!(ring.write_frames(&[1, 2, 3, 4, 5, 6]).unwrap(), 6);
        assert_eq!(ring.write_frames(&[7, 8, 9, 10]).unwrap(), 2);
        assert_eq!(ring.write_frames(&[9, 10]).unwrap(), 0);
        let mut out = [0; 6];
        assert_eq!(ring.read_frames(&mut out).unwrap(), 6);
        assert_eq!(out, [1, 2, 3, 4, 5, 6]);
        assert_eq!(ring.write_frames(&[9, 10]).unwrap(), 2);
        assert_eq!(ring.read_frames(&mut out[..4]).unwrap(), 4);
        assert_eq!(&out[..4], &[7, 8, 9, 10]);
        assert_eq!(ring.status().unwrap().queued_frames, 0);
    }

    #[test]
    fn capture_restart_must_not_replay_the_old_full_ring() {
        let mut ring = mapped_test_client(8, 0, 0);
        ring.write_frames(&[1; 8]).unwrap();
        assert_eq!(ring.write_frames(&[2; 8]).unwrap(), 0);
        ring.begin_capture().unwrap();
        let mut out = [0; 8];
        let n = ring.read_frames(&mut out).unwrap();
        assert_eq!(n, 0, "新采集会话不应读取上次会话遗留的音频");
        assert_eq!(ring.write_frames(&[3; 8]).unwrap(), 8);
        assert_eq!(ring.read_frames(&mut out).unwrap(), 8);
        assert_eq!(out, [3; 8]);
    }

    #[test]
    fn invalid_positions_are_rejected_without_resuming_old_overwrite_protocol() {
        let mut ring = mapped_test_client(8, 12, 0);
        assert!(matches!(ring.status(), Err(ShmError::InvalidPositions)));
        assert!(matches!(
            ring.read_frames(&mut [0; 4]),
            Err(ShmError::InvalidPositions)
        ));
        assert!(matches!(
            ring.write_frames(&[1]),
            Err(ShmError::InvalidPositions)
        ));
    }

    #[test]
    fn driver_drop_counter_survives_reads() {
        let mut ring = mapped_test_client(8, 0, 0);
        ring.rb().dropped_frames.store(27, Ordering::Release);
        ring.write_frames(&[1, 2]).unwrap();
        ring.read_frames(&mut [0; 2]).unwrap();
        assert_eq!(ring.status().unwrap().dropped_frames, 27);
    }

    #[test]
    fn old_contract_is_rejected() {
        let ring = mapped_test_client(8, 0, 0);
        unsafe {
            (*ring.ptr.as_ptr()).version = 4;
        }
        assert!(matches!(
            ring.status(),
            Err(ShmError::InvalidContract { .. })
        ));
    }

    #[test]
    fn rejects_non_fixed_driver_sample_rate_from_ring_contract() {
        let rb = LockFreeRingBuffer {
            magic: TRANSLATOR_AUDIO_MAGIC,
            version: TRANSLATOR_AUDIO_VERSION,
            write_pos: AtomicU64::new(0),
            read_pos: AtomicU64::new(0),
            buffer_size: RING_BUFFER_FRAMES,
            sample_rate: AtomicU32::new(48_000),
            channels: CHANNELS,
            bits_per_sample: 16,
            dropped_frames: AtomicU64::new(0),
            io_buffer_frames: AtomicU32::new(512),
            reserved: [0; 4],
            receiver_state: AtomicU64::new(0),
            producer_state: AtomicU64::new(0),
            producer_start: AtomicU64::new(0),
        };
        assert!(matches!(
            validate_ring(&rb),
            Err(ShmError::UnsupportedFormat {
                sample_rate: 48_000,
                ..
            })
        ));
    }

    #[test]
    fn rejects_unsupported_driver_format() {
        let rb = LockFreeRingBuffer {
            magic: TRANSLATOR_AUDIO_MAGIC,
            version: TRANSLATOR_AUDIO_VERSION,
            write_pos: AtomicU64::new(0),
            read_pos: AtomicU64::new(0),
            buffer_size: RING_BUFFER_FRAMES,
            sample_rate: AtomicU32::new(0),
            channels: CHANNELS,
            bits_per_sample: 16,
            dropped_frames: AtomicU64::new(0),
            io_buffer_frames: AtomicU32::new(512),
            reserved: [0; 4],
            receiver_state: AtomicU64::new(0),
            producer_state: AtomicU64::new(0),
            producer_start: AtomicU64::new(0),
        };
        assert!(matches!(
            validate_ring(&rb),
            Err(ShmError::UnsupportedFormat { .. })
        ));
    }
}
