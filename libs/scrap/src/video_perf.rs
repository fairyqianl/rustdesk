//! Process-wide video diagnostics. Use one display and one viewer when profiling.
use base::message_proto::{video_frame, VideoFrame};
use std::{
    sync::Mutex,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Copy)]
pub enum Stage {
    Capture,
    Acquire,
    Readback,
    Convert,
    Encode,
    FetchWait,
    SendQueue,
    SocketWrite,
    Sleep,
}

const STAGES: [&str; 9] = [
    "capture", "dxgi_acquire", "dxgi_readback", "convert", "hwram_encode",
    "fetch_wait", "send_queue", "socket_write", "sleep",
];

struct Window {
    start: Instant,
    samples: [Vec<u64>; STAGES.len()],
    new_frames: u64,
    would_block: u64,
    capture_errors: u64,
    encoded_frames: u64,
    sent_frames: u64,
}

impl Window {
    fn new(start: Instant) -> Self {
        Self {
            start,
            samples: Default::default(),
            new_frames: 0,
            would_block: 0,
            capture_errors: 0,
            encoded_frames: 0,
            sent_frames: 0,
        }
    }
}

lazy_static::lazy_static! {
    static ref WINDOW: Mutex<Window> = Mutex::new(Window::new(Instant::now()));
}

pub fn enabled() -> bool {
    option_env!("RUSTDESK_BUILD_VIDEO_PERF") == Some("1")
}

pub fn start() -> Option<Instant> {
    enabled().then(Instant::now)
}

pub fn finish(stage: Stage, start: Option<Instant>) {
    if let Some(start) = start {
        sample_us(stage, start.elapsed().as_micros() as u64);
    }
}

pub fn sample_us(stage: Stage, micros: u64) {
    if enabled() {
        WINDOW.lock().unwrap().samples[stage as usize].push(micros);
    }
}

pub enum Capture {
    New,
    WouldBlock,
    Error,
}

pub fn capture(result: Capture) {
    if enabled() {
        let mut window = WINDOW.lock().unwrap();
        match result {
            Capture::New => window.new_frames += 1,
            Capture::WouldBlock => window.would_block += 1,
            Capture::Error => window.capture_errors += 1,
        }
    }
}

pub fn h26x_frames(frame: &VideoFrame) -> u64 {
    let frames = match &frame.union {
        Some(video_frame::Union::H264s(frames) | video_frame::Union::H265s(frames)) => frames,
        _ => return 0,
    };
    let mut seen = Vec::new();
    for frame in frames.frames.iter() {
        if !seen.contains(&frame.pts) {
            seen.push(frame.pts);
        }
    }
    seen.len() as u64
}

pub fn encoded(frame: &VideoFrame) {
    if enabled() {
        WINDOW.lock().unwrap().encoded_frames += h26x_frames(frame);
    }
}

pub fn sent(frames: u64) {
    if enabled() {
        WINDOW.lock().unwrap().sent_frames += frames;
    }
}

pub fn flush(target_fps: u32, viewer_cap: u32) {
    if !enabled() {
        return;
    }
    let (mut window, elapsed) = {
        let mut current = WINDOW.lock().unwrap();
        let now = Instant::now();
        let elapsed = now.duration_since(current.start);
        if elapsed.as_secs() < 1 {
            return;
        }
        (std::mem::replace(&mut *current, Window::new(now)), elapsed)
    };
    // Ignore the empty window left by a disconnected or restarted video service.
    if window.samples[Stage::Capture as usize].is_empty() {
        return;
    }
    let mut stages = String::new();
    for (name, samples) in STAGES.iter().zip(window.samples.iter_mut()) {
        let n = samples.len();
        if n == 0 {
            continue;
        }
        samples.sort_unstable();
        let avg = samples.iter().sum::<u64>() as f64 / n as f64;
        let p95 = samples[(n * 95 + 99) / 100 - 1];
        let _ = std::fmt::Write::write_fmt(
            &mut stages,
            format_args!(" {name}_n={n} {name}_avg_us={avg:.1} {name}_p95_us={p95}"),
        );
    }
    let unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    hbb_common::log::info!(
        "video_perf unix_ms={} window_ms={} target_fps={} viewer_cap={} captured={} would_block={} capture_errors={} encoded={} sent={}{}",
        unix_ms, elapsed.as_millis(), target_fps, viewer_cap, window.new_frames,
        window.would_block, window.capture_errors, window.encoded_frames, window.sent_frames, stages,
    );
}
