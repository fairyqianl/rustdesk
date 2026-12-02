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
    PendingAge,
    PendingOverwrite,
    SleepRequested,
    Sleep,
}

const STAGES: [&str; 12] = [
    "capture", "dxgi_acquire", "dxgi_readback", "convert", "hwram_encode",
    "fetch_wait", "send_queue", "socket_write", "pending_age", "pending_overwrite",
    "sleep_requested", "sleep",
];

struct Window {
    start: Instant,
    samples: [Vec<u64>; STAGES.len()],
    new_frames: u64,
    would_block: u64,
    capture_errors: u64,
    encoded_frames: u64,
    sent_frames: u64,
    dxgi: DxgiWindow,
}

#[derive(Default)]
struct DxgiWindow {
    timeout_ms: u32,
    acquired: u64,
    timed_out: u64,
    failed: u64,
    no_present: u64,
    accumulated: u64,
    coalesced: u64,
    first_present_qpc: i64,
    last_present_qpc: i64,
    present_during_encode: u64,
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
            dxgi: DxgiWindow::default(),
        }
    }
}

lazy_static::lazy_static! {
    static ref WINDOW: Mutex<Window> = Mutex::new(Window::new(Instant::now()));
}

#[cfg(windows)]
thread_local! {
    static LAST_ENCODE_QPC: std::cell::Cell<(i64, i64)> = std::cell::Cell::new((0, 0));
}

#[cfg(windows)]
fn qpc() -> i64 {
    unsafe {
        let mut value = std::mem::zeroed();
        winapi::um::profileapi::QueryPerformanceCounter(&mut value);
        *value.QuadPart()
    }
}

#[cfg(windows)]
pub fn encode_qpc_start() -> i64 {
    if enabled() { qpc() } else { 0 }
}

#[cfg(windows)]
pub fn encode_qpc_end(start: i64) {
    if start != 0 {
        LAST_ENCODE_QPC.with(|last| last.set((start, qpc())));
    }
}

#[cfg(windows)]
pub fn dxgi_acquire(timeout_ms: u32, result: i32, frame: Option<(u32, i64)>) {
    use winapi::shared::winerror::DXGI_ERROR_WAIT_TIMEOUT;
    if !enabled() {
        return;
    }
    let mut window = WINDOW.lock().unwrap();
    let stats = &mut window.dxgi;
    stats.timeout_ms = timeout_ms;
    match frame {
        Some((accumulated, present)) => {
            stats.acquired += 1;
            if present == 0 {
                stats.no_present += 1;
                return;
            }
            stats.accumulated += u64::from(accumulated);
            stats.coalesced += u64::from(accumulated.saturating_sub(1));
            if stats.first_present_qpc == 0 {
                stats.first_present_qpc = present;
            }
            stats.last_present_qpc = present;
            LAST_ENCODE_QPC.with(|last| {
                let (start, end) = last.get();
                if start != 0 && (start..=end).contains(&present) {
                    stats.present_during_encode += 1;
                }
            });
        }
        None if result == DXGI_ERROR_WAIT_TIMEOUT => stats.timed_out += 1,
        None => stats.failed += 1,
    }
}

pub fn enabled() -> bool {
    option_env!("RUSTDESK_BUILD_VIDEO_PERF") == Some("1")
}

#[cfg(windows)]
pub fn capture_optimization_enabled() -> bool {
    option_env!("RUSTDESK_BUILD_CAPTURE_OPTIMIZATION") == Some("1")
        && hbb_common::config::Config::get_option("enable-dxgi-hwram-optimization") != "N"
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
    #[cfg(windows)]
    if window.dxgi.acquired + window.dxgi.timed_out + window.dxgi.failed > 0 {
        let frequency = unsafe {
            let mut value = std::mem::zeroed();
            winapi::um::profileapi::QueryPerformanceFrequency(&mut value);
            *value.QuadPart()
        };
        let d = &window.dxgi;
        let _ = std::fmt::Write::write_fmt(
            &mut stages,
            format_args!(
                " dxgi_timeout_ms={} dxgi_ok={} dxgi_timeouts={} dxgi_failed={} dxgi_no_present={} dxgi_accumulated={} dxgi_coalesced={} dxgi_first_present_qpc={} dxgi_last_present_qpc={} dxgi_qpc_hz={} dxgi_present_during_encode={}",
                d.timeout_ms, d.acquired, d.timed_out, d.failed, d.no_present,
                d.accumulated, d.coalesced, d.first_present_qpc, d.last_present_qpc,
                frequency, d.present_during_encode,
            ),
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
