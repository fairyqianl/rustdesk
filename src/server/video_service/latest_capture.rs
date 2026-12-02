use scrap::{video_perf, Capturer, Display, Frame, PixelBuffer, TraitCapturer, TraitPixelBuffer};
use std::{
    io,
    sync::{Arc, Condvar, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

struct PendingFrame {
    bgra: Vec<u8>,
    captured_at: Instant,
}

#[derive(Default)]
struct State {
    pending: Option<PendingFrame>,
    recycle: Vec<u8>,
    stop: bool,
    failed: bool,
}

type Shared = Arc<(Mutex<State>, Condvar)>;

pub(super) struct LatestCapture {
    fallback: Option<Capturer>,
    shared: Shared,
    worker: Option<JoinHandle<()>>,
    front: Vec<u8>,
    last_admitted: Option<Instant>,
    index: usize,
    origin: (i32, i32),
    width: usize,
    height: usize,
}

impl LatestCapture {
    pub(super) fn wrap(
        fallback: Box<dyn TraitCapturer>,
        index: usize,
        origin: (i32, i32),
        width: usize,
        height: usize,
    ) -> Box<dyn TraitCapturer> {
        // A process may hold only one desktop duplication for this output.
        drop(fallback);
        let shared: Shared = Default::default();
        let worker_shared = shared.clone();
        let worker = thread::Builder::new()
            .name("rustdesk-dxgi-capture".into())
            .spawn(move || {
                if let Err(err) = produce(&worker_shared, index, origin, width, height) {
                    hbb_common::log::warn!("DXGI worker failed, using serial capture: {err}");
                }
                worker_shared.0.lock().unwrap().failed = true;
                worker_shared.1.notify_one();
            });
        let worker = match worker {
            Ok(worker) => Some(worker),
            Err(err) => {
                hbb_common::log::warn!("Could not start DXGI worker: {err}");
                None
            }
        };
        Box::new(Self {
            fallback: None,
            shared,
            worker,
            front: Vec::new(),
            last_admitted: None,
            index,
            origin,
            width,
            height,
        })
    }

    fn stop_worker(&mut self) {
        if let Some(worker) = self.worker.take() {
            self.shared.0.lock().unwrap().stop = true;
            self.shared.1.notify_one();
            let _ = worker.join();
        }
    }

    fn serial(&mut self) -> io::Result<&mut Capturer> {
        self.stop_worker();
        if self.fallback.is_none() {
            let display = find_display(self.index, self.origin, self.width, self.height)?;
            self.fallback = Some(Capturer::new(display)?);
        }
        Ok(self.fallback.as_mut().unwrap())
    }
}

impl Drop for LatestCapture {
    fn drop(&mut self) {
        self.stop_worker();
    }
}

impl TraitCapturer for LatestCapture {
    fn frame<'a>(&'a mut self, period: Duration) -> io::Result<Frame<'a>> {
        if self.worker.is_none() {
            return self.serial()?.frame(period);
        }
        let remaining = self
            .last_admitted
            .map(|last| period.saturating_sub(last.elapsed()))
            .unwrap_or_default();
        if !remaining.is_zero() {
            video_perf::sample_us(video_perf::Stage::SleepRequested, remaining.as_micros() as u64);
            let start = video_perf::start();
            thread::sleep(remaining);
            video_perf::finish(video_perf::Stage::Sleep, start);
        }
        let (lock, ready) = &*self.shared;
        let (mut state, _) = ready
            .wait_timeout_while(lock.lock().unwrap(), period, |s| {
                s.pending.is_none() && !s.failed
            })
            .unwrap();
        if state.failed {
            drop(state);
            return self.serial()?.frame(period);
        }
        let frame = state
            .pending
            .take()
            .ok_or_else(|| io::Error::from(io::ErrorKind::WouldBlock))?;
        state.recycle = std::mem::replace(&mut self.front, frame.bgra);
        drop(state);
        self.last_admitted = Some(Instant::now());
        video_perf::sample_us(
            video_perf::Stage::PendingAge,
            frame.captured_at.elapsed().as_micros() as u64,
        );
        Ok(Frame::PixelBuffer(PixelBuffer::with_BGRA(
            &self.front, self.width, self.height,
        )))
    }

    fn is_gdi(&self) -> bool {
        self.fallback.as_ref().is_some_and(|capture| capture.is_gdi())
    }

    fn set_gdi(&mut self) -> bool {
        self.serial().map(|capture| capture.set_gdi()).unwrap_or(false)
    }

    fn paces_capture(&self) -> bool {
        self.worker.is_some()
    }

    #[cfg(feature = "vram")]
    fn device(&self) -> scrap::AdapterDevice {
        self.fallback.as_ref().map(|capture| capture.device()).unwrap_or_default()
    }

    #[cfg(feature = "vram")]
    fn set_output_texture(&mut self, texture: bool) {
        if texture || self.fallback.is_some() {
            if let Ok(capture) = self.serial() {
                capture.set_output_texture(texture);
            }
        }
    }
}

fn produce(
    shared: &Shared,
    index: usize,
    origin: (i32, i32),
    width: usize,
    height: usize,
) -> io::Result<()> {
    use crate::platform::windows::{desktop_changed, try_change_desktop};
    if desktop_changed() && !try_change_desktop() {
        return Err(io::Error::from(io::ErrorKind::PermissionDenied));
    }
    let display = find_display(index, origin, width, height)?;
    let mut capturer = Capturer::new(display)?;
    if capturer.is_gdi() {
        return Err(io::Error::from(io::ErrorKind::Unsupported));
    }
    hbb_common::log::info!("DXGI latest-frame worker owns desktop duplication");
    let mut bytes = Vec::new();
    loop {
        if shared.0.lock().unwrap().stop {
            return Ok(());
        }
        if desktop_changed() {
            return Err(io::Error::from(io::ErrorKind::ConnectionReset));
        }
        let frame = match capturer.frame(Duration::from_millis(16)) {
            Ok(Frame::PixelBuffer(frame)) => frame,
            Ok(_) => return Err(io::Error::from(io::ErrorKind::InvalidData)),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
            Err(err) => return Err(err),
        };
        if (frame.width(), frame.height()) != (width, height) {
            return Err(io::Error::from(io::ErrorKind::InvalidData));
        }
        let captured_at = Instant::now();
        bytes.clear();
        bytes.extend_from_slice(frame.data());
        let mut state = shared.0.lock().unwrap();
        if let Some(replaced) = state.pending.replace(PendingFrame {
            bgra: bytes,
            captured_at,
        }) {
            bytes = replaced.bgra;
            video_perf::sample_us(video_perf::Stage::PendingOverwrite, 0);
        } else {
            bytes = std::mem::take(&mut state.recycle);
        }
        shared.1.notify_one();
    }
}

fn find_display(index: usize, origin: (i32, i32), width: usize, height: usize) -> io::Result<Display> {
    Display::all()?
        .into_iter()
        .nth(index)
        .filter(|d| (d.origin(), d.width(), d.height()) == (origin, width, height))
        .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
}
