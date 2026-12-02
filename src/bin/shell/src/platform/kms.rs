//! Device backend: the shell owns the display through KMS and reads input
//! straight from evdev. Slint is used only as a renderer: it draws into our
//! scanout buffers and we decide when to flip them.
//!
//! The renderer is the GPU's or the CPU's (display-modes.toml `renderer`,
//! decision 0018). With the GPU, frames are drawn into GBM buffers and
//! flipped to as they are; where the CPU needs the pixels (the UI over
//! video, an HDR signal), the GPU's frame is read back and goes the CPU's
//! way from there.

use crate::app::{DisplayState, Host};
use crate::platform::gpu::{self, GpuWindow};
use crate::platform::video::{PlaneOutcome, VideoLayer};
use crate::platform::{UiWindow, Xrgb};
use crate::{services, with_shell, AppWindow};
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{EventLoopProxy, Platform, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, PhysicalSize};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};
use tvos_display::kms::KmsDisplay;
use tvos_display::Mode;
use tvos_input::{EvdevReader, InputEvent};
use tvos_policy::{DisplayPolicy, Keymap, Renderer};

enum Event {
    Input(InputEvent),
    Invoke(Box<dyn FnOnce() + Send>),
    Quit,
}

struct Proxy(Sender<Event>);

/// How often the loop looks at a paused video's ring for a new frame.
const PAUSED_POLL: Duration = Duration::from_millis(40);

impl EventLoopProxy for Proxy {
    fn quit_event_loop(&self) -> Result<(), slint::EventLoopError> {
        self.0.send(Event::Quit).map_err(|_| slint::EventLoopError::EventLoopTerminated)
    }
    fn invoke_from_event_loop(&self, f: Box<dyn FnOnce() + Send>) -> Result<(), slint::EventLoopError> {
        self.0.send(Event::Invoke(f)).map_err(|_| slint::EventLoopError::EventLoopTerminated)
    }
}

/// Frame times, logged every 120 frames.
#[derive(Default)]
struct Stats {
    frames: u32,
    render: Duration,
    present: Duration,
    worst: Duration,
    first_done: bool,
}

impl Stats {
    fn add(&mut self, rendered: Duration, total: Duration, start: Instant) {
        self.frames += 1;
        self.render += rendered;
        self.present += total.saturating_sub(rendered);
        self.worst = self.worst.max(total);
        if self.frames == 120 {
            log::info!(
                "frames: render avg {:?}, present avg {:?}, worst {:?}",
                self.render / self.frames,
                self.present / self.frames,
                self.worst
            );
            *self = Stats { first_done: true, ..Default::default() };
        }
        if !self.first_done {
            log::info!("first frame on screen after {:?} (rendered in {total:?})", start.elapsed());
            self.first_done = true;
        }
    }
}

struct Kms {
    window: UiWindow,
    display: Rc<RefCell<KmsDisplay>>,
    /// The frame, in ordinary (cached) memory: Slint renders here, then the
    /// changed rectangles are copied to the scanout buffer. See
    /// `KmsDisplay::present_shadow` for why.
    shadow: RefCell<Vec<Xrgb>>,
    /// Size of `shadow` (the display's, until a resolution change).
    size: Cell<(u32, u32)>,
    blanked: Rc<Cell<bool>>,
    /// Video playing under the UI, see `platform::video`.
    video: Rc<RefCell<Option<VideoLayer>>>,
    /// The UI must be drawn whole into the shadow (video just stopped).
    redraw_all: Rc<Cell<bool>>,
    /// The display refused the video plane for this title.
    planes_refused: Rc<Cell<bool>>,
    start: Instant,
    tx: Sender<Event>,
    rx: RefCell<Option<Receiver<Event>>>,
}

impl Platform for Kms {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.window.adapter())
    }

    fn duration_since_start(&self) -> Duration {
        self.start.elapsed()
    }

    fn new_event_loop_proxy(&self) -> Option<Box<dyn EventLoopProxy>> {
        Some(Box::new(Proxy(self.tx.clone())))
    }

    fn run_event_loop(&self) -> Result<(), slint::PlatformError> {
        let rx = self.rx.borrow_mut().take().ok_or("event loop already ran")?;
        let mut stats = Stats::default();
        loop {
            slint::platform::update_timers_and_animations();

            // A new resolution (Settings > Resolution): new frame size and scale.
            let size = self.display.borrow().size();
            let resized = size != self.size.get();
            if resized {
                self.size.set(size);
                *self.shadow.borrow_mut() = vec![Xrgb(0); (size.0 * size.1) as usize];
                if let UiWindow::Gpu(w) = &self.window {
                    // The display shows its own (black) buffers since the
                    // mode change: the old surface's can go.
                    if let Err(e) = w.gl.resize(size, Some(&self.display.borrow())) {
                        log::error!("gpu: {e}");
                    }
                }
                fit_window(self.window.window(), size);
            }

            let playing_video = self.video.borrow().is_some();
            if playing_video && !self.blanked.get() {
                self.draw_video(resized);
            } else if !self.blanked.get() {
                let redraw_all = self.redraw_all.replace(false);
                match &self.window {
                    UiWindow::Cpu(w) => self.draw_cpu(w, resized || redraw_all, &mut stats),
                    UiWindow::Gpu(w) => self.draw_gpu(w, resized || redraw_all, &mut stats),
                }
            }

            let timeout = if self.window.window().has_active_animations() && !self.blanked.get() {
                Duration::ZERO
            } else if playing_video && self.video.borrow().as_ref().is_some_and(|v| v.running()) {
                // Frames are due every few milliseconds; presenting waits
                // for the refresh.
                Duration::from_millis(3)
            } else if playing_video {
                // Paused (or not started): no frame falls due with time.
                // Still look now and then for one the player publishes
                // without a word (a seek while paused); its messages wake
                // the loop anyway.
                slint::platform::duration_until_next_timer_update()
                    .unwrap_or(PAUSED_POLL)
                    .min(PAUSED_POLL)
            } else {
                slint::platform::duration_until_next_timer_update()
                    .unwrap_or(Duration::from_secs(1))
                    .min(Duration::from_secs(1))
            };
            let first = match rx.recv_timeout(timeout) {
                Ok(ev) => Some(ev),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            };
            for ev in first.into_iter().chain(rx.try_iter()) {
                match ev {
                    Event::Input(i) => {
                        with_shell(|s| s.input(i));
                    }
                    Event::Invoke(f) => f(),
                    Event::Quit => return Ok(()),
                }
            }
        }
    }
}

impl Kms {
    /// The UI alone, drawn by the CPU into the shadow, the changed
    /// rectangles copied to the screen. `all`: nothing of the old frame is
    /// reusable (new buffers).
    fn draw_cpu(&self, window: &MinimalSoftwareWindow, all: bool, stats: &mut Stats) {
        let width = self.size.get().0 as usize;
        let mut disp = self.display.borrow_mut();
        window.draw_if_needed(|renderer| {
            if all {
                renderer.set_repaint_buffer_type(RepaintBufferType::NewBuffer);
                renderer.set_repaint_buffer_type(RepaintBufferType::ReusedBuffer);
            }
            let t = Instant::now();
            let mut shadow = self.shadow.borrow_mut();
            let region = renderer.render(&mut shadow, width);
            let rendered = t.elapsed();
            let damage: Vec<(i32, i32, u32, u32)> = region.iter().map(|(p, s)| (p.x, p.y, s.width, s.height)).collect();
            let px: &[u32] = unsafe { std::slice::from_raw_parts(shadow.as_ptr() as *const u32, shadow.len()) };
            if let Err(e) = disp.present_shadow(px, width, &damage) {
                log::error!("present failed: {e}");
            }
            if t.elapsed() > Duration::from_millis(17) {
                let area: u64 = damage.iter().map(|d| d.2 as u64 * d.3 as u64).sum();
                log::debug!(
                    "slow frame: render {rendered:?}, present {:?}, {} rects, {} kpx",
                    t.elapsed() - rendered,
                    damage.len(),
                    area / 1000
                );
            }
            stats.add(rendered, t.elapsed(), self.start);
        });
    }

    /// The UI alone, drawn by the GPU. In SDR the frame is shown as it is;
    /// in HDR it is read back and converted by the display like the CPU's.
    fn draw_gpu(&self, window: &GpuWindow, all: bool, stats: &mut Stats) {
        let (w, h) = self.size.get();
        let mut disp = self.display.borrow_mut();
        if all {
            window.request_redraw();
        }
        let gl = &window.gl;
        window.draw_if_needed(|renderer| {
            let t = Instant::now();
            if disp.hdr().is_none() {
                if let Err(e) = renderer.render() {
                    log::error!("gpu: {e}");
                    return;
                }
                let rendered = t.elapsed();
                if let Err(e) = gl.present(&mut disp) {
                    log::error!("present failed: {e}");
                }
                if t.elapsed() > Duration::from_millis(17) {
                    log::debug!("slow frame: render {rendered:?}, present {:?}", t.elapsed() - rendered);
                }
                stats.add(rendered, t.elapsed(), self.start);
                return;
            }
            let mut shadow = self.shadow.borrow_mut();
            let read = gl.read_frame(
                || renderer.render(),
                |rgba| gpu::copy_changed_rows(rgba, (w as usize, h as usize), gpu::xrgb_bytes(&mut shadow), w as usize, gpu::xrgb),
            );
            let damage = match read {
                Ok(_) if all => vec![(0, 0, w, h)],
                Ok(d) => d,
                Err(e) => return log::error!("gpu: {e}"),
            };
            let rendered = t.elapsed();
            if damage.is_empty() {
                return;
            }
            let px: &[u32] = unsafe { std::slice::from_raw_parts(shadow.as_ptr() as *const u32, shadow.len()) };
            if let Err(e) = disp.present_shadow(px, w as usize, &damage) {
                log::error!("present failed: {e}");
            }
            gl.screen_left();
            stats.add(rendered, t.elapsed(), self.start);
        });
    }

    /// Video playing under the UI: the UI is drawn into the overlay (by
    /// the CPU, or by the GPU and read back), the frame due is composed
    /// with it, or put on the video plane.
    fn draw_video(&self, resized: bool) {
        let (width, height) = self.size.get();
        let mut v = self.video.borrow_mut();
        let v = v.as_mut().unwrap();
        let ui = match &self.window {
            UiWindow::Cpu(window) => window.draw_if_needed(|renderer| {
                if resized || v.fresh {
                    renderer.set_repaint_buffer_type(RepaintBufferType::NewBuffer);
                    renderer.set_repaint_buffer_type(RepaintBufferType::ReusedBuffer);
                    v.fresh = false;
                }
                let region = renderer.render(&mut v.overlay, width as usize);
                let rects: Vec<(i32, i32, u32, u32)> = region.iter().map(|(p, s)| (p.x, p.y, s.width, s.height)).collect();
                v.ui_rendered(&rects);
            }),
            UiWindow::Gpu(window) => {
                if resized || v.fresh {
                    window.request_redraw();
                }
                let mut changed = false;
                window.draw_if_needed(|renderer| {
                    let read = window.gl.read_frame(
                        || renderer.render(),
                        |rgba| {
                            let overlay = gpu::overlay_bytes(&mut v.overlay);
                            gpu::copy_changed_rows(rgba, (width as usize, height as usize), overlay, width as usize, gpu::premultiplied)
                        },
                    );
                    let rects = match read {
                        Ok(_) if v.fresh || resized => vec![(0, 0, width, height)],
                        Ok(r) => r,
                        Err(e) => return log::error!("gpu: {e}"),
                    };
                    v.fresh = false;
                    changed = !rects.is_empty();
                    v.ui_rendered(&rects);
                });
                changed
            }
        };
        // The frame due when the next refresh starts (from the last
        // page flip); without flips, half a refresh from now.
        let lead = {
            let d = self.display.borrow();
            d.next_vblank()
                .map(|t| t.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|| Duration::from_secs_f64(0.5 / d.info.mode.refresh.max(1.0)))
        };
        let new = v.tick(lead);
        if v.planes() && (new || (ui && v.on_plane())) {
            // The frame on the video plane as it is, the UI above.
            let mut disp = self.display.borrow_mut();
            if let PlaneOutcome::Refused(why) = v.present_planes(&mut disp, ui) {
                self.planes_refused.set(true);
                v.close(&mut disp);
                // Black and the UI until the player sends pixels.
                if let Err(e) = disp.present_frame(|px, stride| v.compose(px, stride)) {
                    log::error!("present failed: {e}");
                }
                let _ = slint::invoke_from_event_loop(move || {
                    with_shell(|s| s.video_planes_refused(why));
                });
            }
        } else if new || ui {
            // Straight into the scanout buffer, one pass.
            if let Err(e) = self.display.borrow_mut().present_frame(|px, stride| v.compose(px, stride)) {
                log::error!("present failed: {e}");
            }
        } else {
            return;
        }
        if let UiWindow::Gpu(window) = &self.window {
            window.gl.screen_left();
        }
    }
}

struct KmsHost {
    display: Rc<RefCell<KmsDisplay>>,
    video: Rc<RefCell<Option<VideoLayer>>>,
    redraw_all: Rc<Cell<bool>>,
    planes_refused: Rc<Cell<bool>>,
    blanked: Rc<Cell<bool>>,
    window: UiWindow,
    ui_renderer: crate::app::UiRenderer,
    /// The last title's video buffers, for the next one.
    spare: RefCell<Option<crate::platform::video::Spare>>,
}

impl Host for KmsHost {
    fn display(&self) -> Option<DisplayState> {
        let d = self.display.borrow();
        let edid = d.info.edid.as_ref();
        Some(DisplayState {
            connector: d.info.connector.clone(),
            tv_name: edid.and_then(|e| e.name.clone()),
            mode: d.info.mode,
            ui_mode: d.ui_mode,
            auto_mode: d.auto_mode,
            offered: d.info.offered.clone(),
            native: d.info.native,
            hdr_pq: edid.is_some_and(|e| e.hdr.pq),
            hdr_hlg: edid.is_some_and(|e| e.hdr.hlg),
            // HDMI VRRmax 0 means "up to the mode's refresh".
            tv_vrr: edid.and_then(|e| e.vrr).map(|v| (v.min_hz, v.max_hz.unwrap_or(d.ui_mode.refresh))),
            vrr_capable: d.info.vrr_capable,
            edid: d.info.edid.clone(),
            driver: d.info.driver.clone(),
            max_bpc: d.info.max_bpc,
            hdr_metadata: d.info.hdr_metadata,
            video_planes: d.info.video_planes && !self.planes_refused.get(),
            ui_renderer: self.ui_renderer.clone(),
        })
    }

    fn set_blank(&self, blank: bool) {
        let mut d = self.display.borrow_mut();
        let r = if blank { d.blank() } else { d.unblank() };
        if let Err(e) = r {
            log::warn!("display: blank={blank} failed: {e}");
        }
        if let Some(v) = self.video.borrow_mut().as_mut() {
            v.display_reset();
        }
        self.blanked.set(blank);
        if !blank {
            self.window.window().request_redraw();
        }
    }

    fn switch_mode(&self, mode: Option<Mode>) -> Result<(), String> {
        let mut d = self.display.borrow_mut();
        let target = mode.unwrap_or(d.ui_mode);
        if target == d.info.mode {
            return Ok(());
        }
        let r = d.set_mode(target).map_err(|e| e.to_string());
        if let Some(v) = self.video.borrow_mut().as_mut() {
            v.display_reset();
        }
        r
    }

    fn set_vrr(&self, on: bool) -> Result<(), String> {
        self.display.borrow_mut().set_vrr(on).map_err(|e| e.to_string())
    }

    fn set_hdr(&self, signal: Option<(tvos_display::hdr::Eotf, tvos_display::hdr::Mastering)>) -> Result<(), String> {
        let r = self.display.borrow_mut().set_hdr(signal).map_err(|e| e.to_string());
        // New buffers, black: everything is drawn again.
        self.redraw_all.set(true);
        if let Some(v) = self.video.borrow_mut().as_mut() {
            v.display_reset();
        }
        self.window.window().request_redraw();
        r
    }

    fn switch_output(
        &self,
        mode: Option<Mode>,
        hdr: Option<(tvos_display::hdr::Eotf, tvos_display::hdr::Mastering)>,
    ) -> (Result<(), String>, Result<(), String>) {
        let (m, h) = self.display.borrow_mut().switch_output(mode, hdr);
        // New buffers, black: everything is drawn again.
        self.redraw_all.set(true);
        if let Some(v) = self.video.borrow_mut().as_mut() {
            v.display_reset();
        }
        self.window.window().request_redraw();
        (m.map_err(|e| e.to_string()), h.map_err(|e| e.to_string()))
    }

    fn video_totals(&self) -> Option<crate::platform::video::FrameTotals> {
        self.video.borrow().as_ref().map(|v| v.totals)
    }

    fn video(&self, path: Option<&str>) {
        let (size, hdr) = {
            let d = self.display.borrow();
            (d.size(), d.hdr())
        };
        // The old frames' plane and framebuffers go first; its buffers are
        // kept for the next title.
        let old = self.video.borrow_mut().take();
        let had = old.is_some();
        if let Some(mut old) = old {
            old.close(&mut self.display.borrow_mut());
            *self.spare.borrow_mut() = Some(old.into_spare());
        }
        let layer = path.and_then(|p| match VideoLayer::open(std::path::Path::new(p), size, hdr, &mut self.spare.borrow_mut()) {
            Ok(v) => Some(v),
            Err(e) => {
                log::error!("video: can't show {p}: {e}");
                None
            }
        });
        let stopped = layer.is_none() && had;
        *self.video.borrow_mut() = layer;
        if stopped {
            self.redraw_all.set(true);
        }
        if path.is_none() {
            // The next title may well take the plane.
            self.planes_refused.set(false);
        }
        self.window.window().request_redraw();
    }

    fn set_ui_mode(&self, mode: Mode) -> Result<(), String> {
        let r = self.display.borrow_mut().set_ui_mode(mode).map_err(|e| e.to_string());
        self.window.window().request_redraw();
        r
    }
}

/// The UI is designed for 1920x1080: other sizes draw the same layout
/// scaled to fit (2160p at 2x, 720p at 2/3). On a screen that isn't 16:9
/// it sits centred, with black bars (see app.slint).
fn fit_window(window: &slint::Window, (w, h): (u32, u32)) {
    let scale = (w as f32 / 1920.0).min(h as f32 / 1080.0);
    window.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: scale });
    window.set_size(PhysicalSize::new(w, h));
    window.request_redraw();
}

/// The window the policy's renderer draws: the GPU's if it can, else the
/// CPU's, which always can; and why the GPU couldn't.
fn ui_window(policy: &DisplayPolicy, display: &KmsDisplay) -> (UiWindow, Option<String>) {
    if policy.renderer == Renderer::Gpu {
        let gpu = display
            .render_node()
            .ok_or_else(|| "the card has no render node".to_string())
            .and_then(|node| gpu::Gl::open(&node, display.size()))
            .and_then(|gl| GpuWindow::new(gl).map_err(|e| e.to_string()));
        let why = match gpu {
            Ok(w) => return (UiWindow::Gpu(w), None),
            Err(e) => e,
        };
        log::warn!("display: the GPU can't draw the UI ({why}); the CPU draws it");
        return (cpu_window(), Some(why));
    }
    (cpu_window(), None)
}

/// Slint always draws into the same RAM frame (the shadow), which keeps
/// last frame's pixels: only what changed is redrawn.
fn cpu_window() -> UiWindow {
    UiWindow::Cpu(MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer))
}

pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    let policy = DisplayPolicy::load()?;
    let card = tvos_display::kms::find_card(&policy)
        .ok_or("no DRM device with a connected output that display-modes.toml allows")?;
    // The user's resolution and refresh rate, saved only once they confirmed
    // the TV shows them.
    let settings = tvos_settings::Store::open().get().clone();
    let display = KmsDisplay::open(&card, &policy, settings.ui_resolution, settings.ui_refresh_hz)?;
    let (w, h) = display.size();
    let display = Rc::new(RefCell::new(display));

    let (window, why_cpu) = ui_window(&policy, &display.borrow());
    let ui_renderer = window.renderer(why_cpu);
    log::info!("display: the UI is drawn by the {}", window.describe());
    let (tx, rx) = mpsc::channel();
    let blanked = Rc::new(Cell::new(false));
    let video: Rc<RefCell<Option<VideoLayer>>> = Rc::new(RefCell::new(None));
    let redraw_all = Rc::new(Cell::new(false));
    let planes_refused = Rc::new(Cell::new(false));
    slint::platform::set_platform(Box::new(Kms {
        window: window.clone(),
        display: display.clone(),
        shadow: RefCell::new(vec![Xrgb(0); (w * h) as usize]),
        size: Cell::new((w, h)),
        blanked: blanked.clone(),
        video: video.clone(),
        redraw_all: redraw_all.clone(),
        planes_refused: planes_refused.clone(),
        start: Instant::now(),
        tx: tx.clone(),
        rx: RefCell::new(Some(rx)),
    }))
    .map_err(|e| format!("{e:?}"))?;

    fit_window(window.window(), (w, h));

    // Input thread: evdev -> actions.
    let keymap = Keymap::load("evdev")?;
    let input_tx = tx.clone();
    std::thread::Builder::new().name("input".into()).spawn(move || {
        let mut reader = EvdevReader::new("/dev/input", keymap);
        match tvos_policy::TextMap::load() {
            Ok(t) => reader = reader.with_text(t),
            Err(e) => log::warn!("{e}; keyboards won't type into text fields"),
        }
        loop {
            for ev in reader.next_events() {
                if input_tx.send(Event::Input(ev)).is_err() {
                    return;
                }
            }
        }
    })?;

    let ui = AppWindow::new()?;
    ui.show()?;
    let host = Rc::new(KmsHost { display, video, redraw_all, planes_refused, blanked, window, ui_renderer, spare: RefCell::new(None) });
    crate::start(&ui, services::Services::start(crate::service_sink()), host, Some(Duration::from_millis(1200)));
    let r = ui.run();
    crate::with_shell(|s| s.flush_settings());
    r?;
    Ok(())
}
