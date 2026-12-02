//! Headless backend: render frames to PNG from a scripted key sequence.
//! Time is simulated, so animations settle deterministically.

use crate::platform::gpu::{self, GpuWindow};
use crate::platform::{UiWindow, Xrgb};
use crate::{app, services, with_shell, AppWindow};
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, WindowAdapter};
use slint::{ComponentHandle, PhysicalSize};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

static NOW_MS: AtomicU64 = AtomicU64::new(0);
type Job = Box<dyn FnOnce() + Send>;
static QUEUE: Mutex<Vec<Job>> = Mutex::new(Vec::new());

struct Proxy;
impl slint::platform::EventLoopProxy for Proxy {
    fn quit_event_loop(&self) -> Result<(), slint::EventLoopError> {
        Ok(())
    }
    fn invoke_from_event_loop(&self, f: Job) -> Result<(), slint::EventLoopError> {
        QUEUE.lock().unwrap().push(f);
        Ok(())
    }
}

struct Headless {
    window: UiWindow,
}

impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.window.adapter())
    }
    fn duration_since_start(&self) -> Duration {
        Duration::from_millis(NOW_MS.load(Ordering::Relaxed))
    }
    fn new_event_loop_proxy(&self) -> Option<Box<dyn slint::platform::EventLoopProxy>> {
        Some(Box::new(Proxy))
    }
}

const W: u32 = 1920;
const H: u32 = 1080;

fn advance(ms: u64) {
    // Step in frames so timers and animations see intermediate times.
    let mut left = ms;
    while left > 0 {
        let step = left.min(16);
        NOW_MS.fetch_add(step, Ordering::Relaxed);
        let jobs: Vec<Job> = std::mem::take(&mut *QUEUE.lock().unwrap());
        for job in jobs {
            job();
        }
        slint::platform::update_timers_and_animations();
        left -= step;
        if live() {
            // Real services answer in real time.
            std::thread::sleep(Duration::from_millis(step));
        }
    }
}

fn shoot(window: &UiWindow, buf: &mut [Xrgb], path: &str) {
    window.window().request_redraw();
    match window {
        UiWindow::Cpu(w) => {
            w.draw_if_needed(|r| {
                r.render(buf, W as usize);
            });
        }
        UiWindow::Gpu(w) => {
            w.draw_if_needed(|r| {
                let t = std::time::Instant::now();
                let read = w.gl.read_frame(|| r.render(), |rgba| {
                    gpu::copy_changed_rows(rgba, (W as usize, H as usize), gpu::xrgb_bytes(buf), W as usize, gpu::xrgb);
                });
                match read {
                    Ok(()) => log::info!("gpu: frame drawn and read back in {:?}", t.elapsed()),
                    Err(e) => log::error!("gpu: {e}"),
                }
            });
        }
    }
    let file = std::fs::File::create(path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), W, H);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    let mut w = enc.write_header().expect("png header");
    let mut rgb = Vec::with_capacity((W * H * 3) as usize);
    for p in buf.iter() {
        rgb.extend_from_slice(&[(p.0 >> 16) as u8, (p.0 >> 8) as u8, p.0 as u8]);
    }
    w.write_image_data(&rgb).expect("png data");
    log::info!("wrote {path}");
}

/// A simulated TV running the UI at 1080p, for rendering display settings
/// without a GPU.
struct FakeTv {
    mode: std::cell::Cell<tvos_display::Mode>,
    ui_mode: std::cell::Cell<tvos_display::Mode>,
    /// The simulated GPU can drive the TV's VRR range.
    gpu_vrr: bool,
    tv_vrr: Option<(f64, f64)>,
    hdr: bool,
    offered: Vec<tvos_display::Mode>,
    ui_renderer: app::UiRenderer,
}

impl FakeTv {
    /// `tv`: 4K HDR TV, VRR 48-120 Hz, every broadcast and film rate up to
    /// 120 Hz at 1080p and 60 at 2160p, a few PC resolutions, GPU with VRR.
    /// `tv-novrr`: the same TV, GPU without VRR.
    /// `tv-basic`: 1080p SDR, 50 and 60 Hz only, no VRR.
    fn new(kind: &str, ui_renderer: app::UiRenderer) -> Self {
        use tvos_display::Mode;
        let m = Mode::new(1920, 1080, 60.0);
        let film = [23.976, 24.0, 25.0, 29.97, 30.0, 50.0, 59.94, 60.0];
        let mut tv: Vec<Mode> = film.iter().map(|&r| Mode::new(3840, 2160, r)).collect();
        tv.extend(film.iter().chain(&[100.0, 119.88, 120.0]).map(|&r| Mode::new(1920, 1080, r)));
        tv.extend([Mode::new(2560, 1440, 60.0), Mode::new(2560, 1440, 120.0), Mode::new(1280, 720, 60.0)]);
        tv.extend([Mode::new(1280, 720, 50.0), Mode::new(1024, 768, 60.0), Mode::new(640, 480, 60.0)]);
        let (gpu_vrr, tv_vrr, hdr, offered) = match kind {
            "tv" => (true, Some((48.0, 120.0)), true, tv),
            "tv-novrr" => (false, Some((48.0, 120.0)), true, tv),
            _ => (false, None, false, vec![Mode::new(1920, 1080, 50.0), m]),
        };
        Self { mode: m.into(), ui_mode: m.into(), gpu_vrr, tv_vrr, hdr, offered, ui_renderer }
    }
}

impl app::Host for FakeTv {
    fn display(&self) -> Option<app::DisplayState> {
        Some(app::DisplayState {
            connector: "HDMI-A-1".into(),
            tv_name: Some("Simulated TV".into()),
            mode: self.mode.get(),
            ui_mode: self.ui_mode.get(),
            auto_mode: tvos_display::Mode::new(1920, 1080, 60.0),
            offered: self.offered.clone(),
            native: Some(self.offered[0].size()),
            hdr_pq: self.hdr,
            hdr_hlg: self.hdr,
            tv_vrr: self.tv_vrr,
            vrr_capable: self.gpu_vrr,
            video_planes: false,
            // The QEMU board's simulated TV, for the full TVs.
            edid: self.hdr.then(|| {
                let bin = include_bytes!("../../../../../external/board/qemu/firmware/edid/tvos-tv.bin");
                tvos_display::edid::parse(bin).ok()
            }).flatten(),
            driver: if self.gpu_vrr { "amdgpu" } else { "i915" }.into(),
            max_bpc: Some((8, 12)),
            hdr_metadata: self.hdr,
            ui_renderer: self.ui_renderer.clone(),
        })
    }
    fn set_blank(&self, _: bool) {}
    fn switch_mode(&self, mode: Option<tvos_display::Mode>) -> Result<(), String> {
        self.mode.set(mode.unwrap_or(self.ui_mode.get()));
        Ok(())
    }
    fn set_vrr(&self, on: bool) -> Result<(), String> {
        log::info!("display: (simulated) VRR {}", if on { "on" } else { "off" });
        Ok(())
    }
    fn set_hdr(&self, signal: Option<(tvos_display::hdr::Eotf, tvos_display::hdr::Mastering)>) -> Result<(), String> {
        match signal {
            Some((eotf, m)) => log::info!("display: (simulated) HDR signal {eotf:?}, mastering peak {} nits", m.max_nits),
            None => log::info!("display: (simulated) SDR signal"),
        }
        Ok(())
    }
    fn set_ui_mode(&self, mode: tvos_display::Mode) -> Result<(), String> {
        self.mode.set(mode);
        self.ui_mode.set(mode);
        log::info!("display: (simulated) now {}", mode.label());
        Ok(())
    }
}

/// `bench:/dev/dri/cardN`: time full 1080p frames rendered into ordinary
/// memory, straight into a GPU dumb buffer (write-combined on i915/amdgpu),
/// and into memory then copied to the dumb buffer (what the KMS backend
/// does). Creating and mapping a dumb buffer needs no display control.
fn bench(window: &MinimalSoftwareWindow, heap: &mut [Xrgb], card: &str) {
    use drm::control::Device as _;
    struct Card(std::fs::File);
    impl std::os::fd::AsFd for Card {
        fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
            self.0.as_fd()
        }
    }
    impl drm::Device for Card {}
    impl drm::control::Device for Card {}
    const N: u32 = 10;
    let time = |f: &mut dyn FnMut()| {
        let t = std::time::Instant::now();
        for _ in 0..N {
            window.request_redraw();
            f();
        }
        t.elapsed() / N
    };
    let ram = time(&mut || {
        window.draw_if_needed(|r| {
            r.set_repaint_buffer_type(RepaintBufferType::NewBuffer);
            r.render(heap, W as usize);
        });
    });
    let card = match std::fs::OpenOptions::new().read(true).write(true).open(card) {
        Ok(f) => Card(f),
        Err(e) => return log::error!("bench: {card}: {e}"),
    };
    let mut db = card.create_dumb_buffer((W, H), drm::buffer::DrmFourcc::Xrgb8888, 32).expect("dumb buffer");
    let pitch = {
        use drm::buffer::Buffer;
        db.pitch() as usize / 4
    };
    let mut map = card.map_dumb_buffer(&mut db).expect("map");
    let px: &mut [Xrgb] = unsafe { std::slice::from_raw_parts_mut(map.as_mut().as_mut_ptr() as *mut Xrgb, map.as_mut().len() / 4) };
    let direct = time(&mut || {
        window.draw_if_needed(|r| {
            r.set_repaint_buffer_type(RepaintBufferType::NewBuffer);
            r.render(px, pitch);
        });
    });
    let copied = time(&mut || {
        window.draw_if_needed(|r| {
            r.set_repaint_buffer_type(RepaintBufferType::NewBuffer);
            r.render(heap, W as usize);
        });
        for row in 0..H as usize {
            px[row * pitch..row * pitch + W as usize].copy_from_slice(&heap[row * W as usize..(row + 1) * W as usize]);
        }
    });
    log::info!("bench (full 1080p frame, avg of {N}): RAM {ram:?} | straight into the dumb buffer {direct:?} | RAM + copy {copied:?}");
    window.draw_if_needed(|r| r.set_repaint_buffer_type(RepaintBufferType::ReusedBuffer));
}

static LIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
fn live() -> bool {
    LIVE.load(Ordering::Relaxed)
}

/// The first render node, for drawing with the GPU without a display.
fn render_node() -> Option<std::path::PathBuf> {
    let mut nodes: Vec<_> = std::fs::read_dir("/dev/dri")
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("renderD")))
        .collect();
    nodes.sort();
    nodes.into_iter().next()
}

/// `connect`: talk to the real services (integration tests) instead of none.
/// `gpu`: draw with the GPU (a render node) instead of the CPU.
pub fn run(script: &str, connect: bool, gpu: bool) {
    LIVE.store(connect, Ordering::Relaxed);
    let window = if gpu {
        let node = render_node().unwrap_or_else(|| {
            log::error!("gpu: no render node in /dev/dri");
            std::process::exit(1);
        });
        let gl = gpu::Gl::open(&node, (W, H)).unwrap_or_else(|e| {
            log::error!("gpu: {e}");
            std::process::exit(1);
        });
        UiWindow::Gpu(GpuWindow::new(gl).expect("FemtoVG renderer"))
    } else {
        UiWindow::Cpu(MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer))
    };
    log::info!("drawing with the {}", window.describe());
    slint::platform::set_platform(Box::new(Headless { window: window.clone() })).expect("platform");
    window.window().set_size(PhysicalSize::new(W, H));

    let ui = AppWindow::new().expect("create window");
    ui.show().expect("show");
    let svc = if connect { services::Services::start(crate::service_sink()) } else { services::Services::disconnected() };
    crate::start(&ui, svc, Rc::new(app::NoHost), None);
    with_shell(|s| s.files_sync = true);
    // Home's pictures, before the first frame.
    if let Some(t) = with_shell(|s| s.featured_loading()).flatten() {
        let _ = t.join();
    }
    let mut volumes: Vec<tvos_ipc::Volume> = Vec::new();
    let mut buf = vec![Xrgb(0); (W * H) as usize];
    advance(50);

    for step in script.split_whitespace() {
        if let Some(text) = step.strip_prefix("type:") {
            // Underscores stand for spaces (steps are split on whitespace).
            with_shell(|s| s.type_text(&text.replace('_', " ")));
            advance(300);
        } else if step == "featured-next" {
            with_shell(|s| s.featured_next());
            advance(1000);
        } else if step == "info-demo" {
            demo_player_info();
        } else if step == "tracks" {
            // The remote's Subtitle key.
            with_shell(|s| s.action(tvos_ipc::Action::Tracks));
            advance(400);
        } else if step == "audio-demo" {
            // An AV receiver on HDMI and a USB headset, the headset in use.
            use tvos_ipc::*;
            let fmts = |v: &[&str]| v.iter().map(|f| f.to_string()).collect::<Vec<_>>();
            let out = |id: &str, name: &str, kind, pass: &[&str], ch, pcm: &str| AudioOutput {
                id: id.into(),
                name: name.into(),
                kind,
                connected: true,
                supported_passthrough: fmts(pass),
                passthrough: fmts(pass),
                max_pcm_channels: ch,
                device_max_channels: ch,
                delay_ms: 0,
                pcm: Some(pcm.into()),
                pcm_rates: vec![44100, 48000],
                pcm_bits: vec![16],
                pcm_channels: vec![2],
                pcm_rate: None,
                pcm_sample_bits: None,
                volume_percent: pass.is_empty().then_some(50),
                details: AudioDetails::default(),
            };
            let f = |name: &str, channels, rates: &[u32], bits: &[u32], max_kbps| AudioFormatCaps {
                name: name.into(),
                channels,
                rates: rates.to_vec(),
                bits: bits.to_vec(),
                max_kbps,
            };
            let avr = AudioDetails {
                connection: "HDMI".into(),
                card: "HDA Intel PCH".into(),
                chip: Some("Intel Kabylake HDMI".into()),
                formats: vec![
                    f("LPCM", 8, &[32000, 44100, 48000, 88200, 96000, 176400, 192000], &[16, 20, 24], None),
                    f("AC-3", 8, &[32000, 44100, 48000], &[], Some(640)),
                    f("E-AC-3", 8, &[44100, 48000], &[], None),
                    f("Dolby TrueHD", 8, &[48000, 96000, 192000], &[], None),
                    f("DTS-HD", 8, &[48000, 96000, 192000], &[], None),
                ],
                speakers: ["FL/FR", "LFE", "FC", "RL/RR", "RLC/RRC"].map(String::from).to_vec(),
                latency_ms: Some(20),
                sample_formats: vec![],
            };
            let headset = AudioDetails {
                connection: "USB".into(),
                card: "Logitech USB Headset".into(),
                chip: Some("USB 046d:0a44".into()),
                formats: vec![f("LPCM", 2, &[44100, 48000], &[16], None)],
                speakers: vec![],
                latency_ms: None,
                sample_formats: vec!["S16_LE".into()],
            };
            let status = AudioStatus {
                outputs: vec![
                    AudioOutput {
                        details: avr,
                        pcm_rates: vec![44100, 48000, 88200, 96000],
                        pcm_bits: vec![16, 24],
                        pcm_channels: vec![2, 6, 8],
                        ..out("hdmi:110c2f00:AVR-X2800H", "AVR-X2800H", OutputKind::Hdmi, &["ac3", "eac3", "truehd", "dtshd-ma"], 8, "hw:0,3")
                    },
                    AudioOutput {
                        details: headset,
                        ..out("usb:046d:0a44:Logitech USB Headset", "Logitech USB Headset", OutputKind::Usb, &[], 2, "hw:1,0")
                    },
                ],
                active: Some("usb:046d:0a44:Logitech USB Headset".into()),
                volume_method: Some(VolumeMethod::Software),
            };
            with_shell(|s| s.update(services::Update::Audio(Some(status))));
        } else if step == "bt-demo" {
            // A paired Xbox controller (connected) and headphones (off),
            // and what a scan found, a keyboard waiting for its code.
            use tvos_ipc::*;
            let dev = |address: &str, name: &str, kind, paired, connected, rssi, battery, audio| BtDevice {
                address: address.into(),
                name: name.into(),
                kind,
                paired,
                connected,
                busy: false,
                rssi,
                battery,
                audio,
            };
            let status = BtStatus {
                adapter: Some(BtAdapter { name: "TV OS".into(), address: "8C:F8:C5:12:34:56".into(), powered: true, discovering: true }),
                devices: vec![
                    dev("98:7A:14:00:00:01", "Xbox Wireless Controller", BtDeviceKind::Controller, true, true, None, Some(80), false),
                    dev("AC:80:0A:00:00:02", "WH-1000XM4", BtDeviceKind::Headphones, true, false, None, None, true),
                    dev("A0:5A:5E:00:00:03", "DualSense Wireless Controller", BtDeviceKind::Controller, false, false, Some(-52), None, false),
                    dev("F4:73:35:00:00:04", "Keyboard K380", BtDeviceKind::Keyboard, false, false, Some(-60), None, false),
                    dev("10:94:97:00:00:05", "JBL Flip 6", BtDeviceKind::Speaker, false, false, Some(-78), None, true),
                ],
                prompt: Some(BtPrompt { address: "F4:73:35:00:00:04".into(), name: "Keyboard K380".into(), code: "482915".into() }),
                last_error: None,
            };
            with_shell(|s| s.update(services::Update::Bt(Some(status))));
            advance(300);
        } else if step == "net-demo" {
            // Ethernet and Wi-Fi both connected.
            use tvos_ipc::*;
            let iface = |name: &str, kind, mac: &str, address: &str| Interface {
                name: name.into(),
                kind,
                mac: mac.into(),
                state: LinkState::Connected,
                ipv4: Some(Ipv4Config {
                    address: address.into(),
                    prefix_len: 24,
                    gateway: Some("192.168.1.1".into()),
                    dns: vec!["192.168.1.1".into()],
                    lease_secs: 86_400,
                }),
            };
            let status = NetStatus {
                interfaces: vec![
                    iface("eth0", LinkKind::Ethernet, "52:54:00:12:34:56", "192.168.1.20"),
                    iface("wlan0", LinkKind::Wifi, "02:00:00:00:00:00", "192.168.1.21"),
                ],
                wifi: Some(WifiStatus {
                    device: "wlan0".into(),
                    enabled: true,
                    state: WifiState::Connected { ssid: "Living Room".into() },
                    scanning: false,
                    networks: vec![
                        WifiNetwork { ssid: "Living Room".into(), security: WifiSecurity::Psk, signal_dbm: -48, known: true, connected: true },
                        WifiNetwork { ssid: "Neighbour 5G".into(), security: WifiSecurity::Psk, signal_dbm: -83, known: false, connected: false },
                    ],
                    last_error: None,
                }),
            };
            with_shell(|s| s.update(services::Update::Net(Some(status))));
            advance(300);
        } else if step == "wifi-demo" {
            use tvos_ipc::*;
            let net = |ssid: &str, security, signal_dbm, known, connected| WifiNetwork {
                ssid: ssid.into(),
                security,
                signal_dbm,
                known,
                connected,
            };
            let status = NetStatus {
                interfaces: vec![],
                wifi: Some(WifiStatus {
                    device: "wlan0".into(),
                    enabled: true,
                    state: WifiState::Disconnected,
                    scanning: false,
                    networks: vec![
                        net("Living Room", WifiSecurity::Psk, -48, true, false),
                        net("TVOS-Test", WifiSecurity::Psk, -60, false, false),
                        net("Cafe Guest", WifiSecurity::Open, -70, false, false),
                        net("Office", WifiSecurity::Enterprise, -74, false, false),
                        net("Neighbour 5G", WifiSecurity::Psk, -83, false, false),
                    ],
                    last_error: None,
                }),
            };
            with_shell(|s| s.update(services::Update::Net(Some(status))));
            advance(300);
        } else if let Some(card) = step.strip_prefix("bench:") {
            match &window {
                UiWindow::Cpu(w) => bench(w, &mut buf, card),
                UiWindow::Gpu(_) => log::error!("bench: only with the CPU renderer"),
            }
        } else if matches!(step, "tv" | "tv-novrr" | "tv-basic") {
            with_shell(|s| {
                s.set_host(Rc::new(FakeTv::new(step, window.renderer(None))));
                s.sync();
            });
        } else if step == "boot" {
            with_shell(|s| s.splash_done());
            advance(600);
        } else if let Some(ms) = step.strip_prefix("wait:") {
            advance(ms.parse().unwrap_or(500));
        } else if let Some(path) = step.strip_prefix("shot:") {
            shoot(&window, &mut buf, path);
        } else if let Some(text) = step.strip_prefix("toast:") {
            with_shell(|s| {
                s.toast(text.replace('_', " "), 1);
                s.sync();
            });
            advance(400);
        } else if let Some(spec) = step.strip_prefix("volume:") {
            // volume:LABEL=/dir (a mounted FAT32 drive) or volume:LABEL=!fstype
            // (an unsupported format). Underscores in LABEL become spaces.
            let (label, src) = spec.split_once('=').unwrap_or((spec, ""));
            let state = match src.strip_prefix('!') {
                Some(_) => tvos_ipc::VolumeState::Unsupported,
                None => tvos_ipc::VolumeState::Mounted { path: src.into(), read_only: true, free_bytes: 9_300_000_000 },
            };
            volumes.push(tvos_ipc::Volume {
                id: format!("sd{}1", (b'a' + volumes.len() as u8) as char),
                label: Some(label.replace('_', " ")),
                fstype: src.strip_prefix('!').unwrap_or("vfat").into(),
                format: src.strip_prefix('!').unwrap_or("FAT32").into(),
                size_bytes: 16_000_000_000,
                state,
            });
            let v = volumes.clone();
            with_shell(|s| s.update(services::Update::Dev(tvos_ipc::DevEvent::Volumes { volumes: v })));
            advance(400);
        } else if let Some(action) = crate::keys::script_action(step) {
            with_shell(|s| s.action(action));
            advance(400);
        } else {
            log::error!("unknown script step `{step}`");
            std::process::exit(2);
        }
    }
    with_shell(|s| s.flush_settings());
    drop(ui);
}

/// The player screen with its information panel, as for a 4K HDR10 film
/// with DTS-HD on a receiver, decoded on the GPU.
fn demo_player_info() {
    use tvos_ipc::*;
    #[allow(clippy::too_many_arguments)]
    fn track(index: usize, codec: &str, lang: Option<&str>, ch: Option<u32>, title: &str, forced: bool, sdh: bool, file: bool) -> Track {
        Track {
            index,
            codec: codec.into(),
            language: lang.map(str::to_string),
            channels: ch,
            title: Some(title.into()),
            default: false,
            forced,
            hearing_impaired: sdh,
            bitmap: codec.ends_with("pgs_subtitle"),
            external: file,
        }
    }
    let info = MediaInfo {
        uri: "file:///run/media/sda1/batman.mkv".into(),
        title: "Batman".into(),
        duration_ms: 10_560_000,
        width: 3840,
        height: 2160,
        frame_rate_num: 24000,
        frame_rate_den: 1001,
        dynamic_range: DynamicRange::Hdr10,
        mastering: None,
        // Batman's: two DTS-HD tracks, French forced and full subtitles,
        // English SDH, and a subtitle file next to it.
        audio_tracks: vec![
            track(1, "dts", Some("fre"), Some(6), "DTS-HDMA / 2262 Kbps / 5.1 / Français", false, false, false),
            track(2, "dts", Some("eng"), Some(6), "DTS-HDMA / 3814 Kbps / 5.1 / English", false, false, false),
        ],
        subtitle_tracks: vec![
            track(3, "hdmv_pgs_subtitle", Some("fre"), None, "Sous-titres Français forcés PGS", true, false, false),
            track(4, "hdmv_pgs_subtitle", Some("fre"), None, "Sous-titres Français complets PGS", false, false, false),
            track(5, "hdmv_pgs_subtitle", Some("eng"), None, "English Subtitles SDH PGS", false, true, false),
            track(10000, "subrip", Some("es"), None, "Batman.es.srt", false, false, true),
        ],
        decoder: "hevc (GPU)".into(),
    };
    let stats = PlaybackStats {
        container: "Matroska / WebM".into(),
        bitrate_kbps: Some(58_200),
        video: Some(VideoStats {
            codec: "hevc".into(),
            profile: "Main 10".into(),
            width: 3840,
            height: 2160,
            frame_rate: 23.976,
            pixel_format: "yuv420p10le".into(),
            bit_depth: 10,
            primaries: "bt2020".into(),
            transfer: "smpte2084".into(),
            range: "limited".into(),
            bitrate_kbps: None,
            gpu: true,
            gpu_driver: "Intel iHD driver for Intel(R) Gen Graphics - 26.3.5 ()".into(),
            kernel_driver: "i915".into(),
            threads: 15,
            frame_format: "p010le".into(),
            output_width: 1920,
            output_height: 1080,
            frames_decoded: 18_080,
            frames_queued: 9,
            frames_skipped: 0,
            tone_mapping: "Natural · PQ peak 1000 nits".into(),
            plane: false,
            plane_note: String::new(),
        }),
        audio: Some(AudioStats {
            codec: "dts".into(),
            profile: "DTS-HD MA".into(),
            channels: 6,
            layout: "5.1(side)".into(),
            sample_rate: 48000,
            bitrate_kbps: Some(3_018),
            output_channels: 6,
            output_rate: 48000,
            output_format: "S16".into(),
            device: Some("hw:0,3".into()),
            device_delay_ms: 182,
            lipsync_ms: 40,
            queued_ms: 1_960,
        }),
        audio_tracks: 2,
        subtitle_tracks: 3,
        clock: "sound".into(),
        position_ms: 754_000,
    };
    with_shell(|s| {
        s.show_player_panel("Batman", "MOVIES", info, stats, "Switched to 23.976 Hz");
        // English sound, French forced subtitles.
        s.update(services::Update::Player(Box::new(PlayerEvent::Tracks { audio: Some(2), subtitle: Some(3) })));
    });
}
