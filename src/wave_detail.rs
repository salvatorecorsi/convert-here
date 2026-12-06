//! A single visible-window request. The full overview remains available
//! while the wheel is moving, during decoding and on failure.
use eframe::egui;
use std::{
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
use the_converter::{media_preview, tools::ToolPaths};

#[derive(Default)]
pub(super) struct WaveDetail {
    request: Option<Request>,
}

struct Request {
    input: PathBuf,
    stamp: media_preview::SourceStamp,
    window: Range<f64>,
    state: State,
}

enum State {
    Waiting(Instant),
    Running(Worker),
    Ready(egui::TextureHandle),
    Failed,
}

struct Worker {
    cancel: Arc<AtomicBool>,
    result: mpsc::Receiver<Option<image::RgbaImage>>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl WaveDetail {
    pub(super) fn get(&self, window: &Range<f64>) -> Option<&egui::TextureHandle> {
        let request = self.request.as_ref()?;
        match &request.state {
            State::Ready(texture) if request.window == *window => Some(texture),
            _ => None,
        }
    }

    pub(super) fn update(
        &mut self,
        ctx: &egui::Context,
        input: &Path,
        tools: &ToolPaths,
        stamp: &media_preview::SourceStamp,
        window: Option<Range<f64>>,
    ) {
        let Some(window) = window else {
            self.request = None;
            return;
        };
        let now = Instant::now();
        let Some(request) = self
            .request
            .as_mut()
            .filter(|r| r.window == window && r.input == input && r.stamp == *stamp)
        else {
            let delay = Duration::from_millis(150);
            self.request = Some(Request {
                input: input.to_owned(),
                stamp: stamp.clone(),
                window,
                state: State::Waiting(now + delay),
            });
            ctx.request_repaint_after(delay);
            return;
        };
        match &request.state {
            State::Waiting(deadline) if now < *deadline => {
                ctx.request_repaint_after(*deadline - now)
            }
            State::Waiting(_) => {
                let (send, result) = mpsc::channel();
                let cancel = Arc::new(AtomicBool::new(false));
                let flag = cancel.clone();
                let (input, tools, stamp, ctx) =
                    (input.to_owned(), tools.clone(), stamp.clone(), ctx.clone());
                let job = std::thread::Builder::new()
                    .name("waveform-detail".into())
                    .spawn(move || {
                        let pixels =
                            media_preview::waveform_window(&input, &tools, &stamp, window, &flag)
                                .ok();
                        if send.send(pixels).is_ok() {
                            ctx.request_repaint();
                        }
                    });
                request.state = if job.is_ok() {
                    State::Running(Worker { cancel, result })
                } else {
                    State::Failed
                };
            }
            State::Running(worker) => match worker.result.try_recv() {
                Ok(Some(pixels)) => {
                    request.state = State::Ready(super::texture(ctx, "waveform-detail", &pixels));
                    ctx.request_repaint();
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Ok(None) | Err(mpsc::TryRecvError::Disconnected) => request.state = State::Failed,
            },
            State::Ready(_) | State::Failed => {}
        }
    }
}
