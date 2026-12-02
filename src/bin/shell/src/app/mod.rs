//! Shell state: owns navigation, settings and service state, applies effects
//! and pushes everything into the Slint window.
//!
//! Split by area: `choice` (the Choice screen and display modes), `rows`
//! (Settings rows), `net` (Wi-Fi and Bluetooth), `player` (playback and its
//! information panel), `files_view` (Files), `keyboard_view` (the on-screen
//! keyboard), `volume` (the volume of outputs that get PCM only),
//! `featured_view` (Home's featured titles).

use crate::data::{self, Builtin};
use crate::files;
use crate::keyboard::{self, Key, Page};
use crate::nav::*;
use crate::services::{Services, Update};
use crate::{AppEntry, AppWindow, ChoiceRow, InfoRow, DialogOption, NotificationRow, KeyCap, NavEntry, QuickTileData, SettingRow, TrackRow};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::rc::Rc;
use std::time::{Duration, Instant};
use tvos_display::Mode;
use tvos_ipc::*;
use tvos_policy::{DisplayPolicy, StoragePolicy};
use tvos_settings::{FrameRateMatching, HdrMode, Store, SurroundMode, ToneMapping};


mod choice;
mod featured_view;
mod files_view;
mod keyboard_view;
mod net;
mod player;
mod rows;
mod tracks;
mod volume;

use choice::*;
use featured_view::*;
use files_view::*;
use keyboard_view::*;
use net::*;
use player::*;
use rows::*;
use volume::*;

/// What the platform backend lets the shell do with the display.
pub trait Host {
    /// Current output, if this backend owns a real display.
    fn display(&self) -> Option<DisplayState>;
    /// Blank (sleep / screen saver) or unblank the output.
    fn set_blank(&self, blank: bool);
    /// Switch to a playback mode, or back to the UI mode with `None`.
    fn switch_mode(&self, mode: Option<Mode>) -> Result<(), String>;
    /// Make `mode` the UI mode (the user's resolution and refresh rate) and
    /// switch to it.
    fn set_ui_mode(&self, mode: Mode) -> Result<(), String>;
    /// Variable refresh rate on or off (seamless frame rate matching).
    fn set_vrr(&self, on: bool) -> Result<(), String>;
    /// Switch the TV to an HDR signal for HDR video, or back to SDR.
    fn set_hdr(&self, _signal: Option<(tvos_display::hdr::Eotf, tvos_display::hdr::Mastering)>) -> Result<(), String> {
        Err("no display owned in this backend".into())
    }
    /// Playback's output: a mode to switch to and an HDR signal to switch
    /// to, together where the display can (the TV resyncs once). How each
    /// went.
    fn switch_output(
        &self,
        mode: Option<Mode>,
        hdr: Option<(tvos_display::hdr::Eotf, tvos_display::hdr::Mastering)>,
    ) -> (Result<(), String>, Result<(), String>) {
        let m = if mode.is_some() { self.switch_mode(mode) } else { Ok(()) };
        let h = if hdr.is_some() { self.set_hdr(hdr) } else { Ok(()) };
        (m, h)
    }
    /// Show the player's video frames (the ring at `path`) under the UI, or
    /// stop (None). Backends without a display of their own ignore it.
    fn video(&self, _path: Option<&str>) {}
    /// How the video's frames reached the screen so far.
    fn video_totals(&self) -> Option<crate::platform::video::FrameTotals> {
        None
    }
}

#[derive(Debug, Clone)]
pub struct DisplayState {
    pub connector: String,
    pub tv_name: Option<String>,
    pub mode: Mode,
    pub ui_mode: Mode,
    /// What the policy picks on its own ("Auto").
    pub auto_mode: Mode,
    pub offered: Vec<Mode>,
    /// The TV's native resolution (the mode its EDID marks preferred).
    pub native: Option<(u32, u32)>,
    pub hdr_pq: bool,
    pub hdr_hlg: bool,
    /// VRR range the TV declares in its EDID, (min, max) Hz.
    pub tv_vrr: Option<(f64, f64)>,
    /// Whether the GPU driver can drive this output with VRR. Seamless
    /// matching needs both.
    pub vrr_capable: bool,
    /// Everything the TV's EDID says, for Settings > Diagnostics.
    pub edid: Option<tvos_display::edid::Edid>,
    /// The GPU's kernel driver.
    pub driver: String,
    /// The connector's `max bpc` value and the most the driver allows.
    pub max_bpc: Option<(u64, u64)>,
    /// The driver can send HDR metadata to the TV.
    pub hdr_metadata: bool,
    /// Video decoded on the GPU can go on a display plane as it is
    /// (decision 0017), and hasn't been refused for this title.
    pub video_planes: bool,
    /// What draws the UI (decision 0018).
    pub ui_renderer: UiRenderer,
}

/// What draws the UI, for Settings > Diagnostics.
#[derive(Debug, Clone, PartialEq)]
pub enum UiRenderer {
    /// The GPU, with this OpenGL renderer ("Mesa Intel(R) Graphics (MTL)").
    Gpu(String),
    /// The CPU; with why, if the policy asked for the GPU and it couldn't.
    Cpu(Option<String>),
}

impl DisplayState {
    /// VRR range usable right now: declared by the TV and supported by the driver.
    pub fn vrr(&self) -> Option<(f64, f64)> {
        self.tv_vrr.filter(|_| self.vrr_capable)
    }
}

/// Backend without a display of its own (desktop window, headless).
pub struct NoHost;
impl Host for NoHost {
    fn display(&self) -> Option<DisplayState> {
        None
    }
    fn set_blank(&self, _: bool) {}
    fn switch_mode(&self, mode: Option<Mode>) -> Result<(), String> {
        if let Some(m) = mode {
            log::info!("display: would switch to {} (no display owned in this backend)", m.label());
        }
        Ok(())
    }
    fn set_ui_mode(&self, _: Mode) -> Result<(), String> {
        Err("no display owned in this backend".into())
    }
    fn set_vrr(&self, _: bool) -> Result<(), String> {
        Err("no display owned in this backend".into())
    }
}

/// How many notifications the history keeps.
const NOTIFICATIONS_KEPT: usize = 50;

/// A toast, kept in the history.
#[derive(Debug, Clone)]
struct Notification {
    text: String,
    /// 0 success, 1 info, 2 warning.
    tone: i32,
    /// Unix time it was shown.
    at: i64,
    read: bool,
}

/// Local time (UTC on a box without tzdata).
fn local_time(t: i64) -> libc::tm {
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&(t as libc::time_t), &mut tm) };
    tm
}

fn unix_now() -> i64 {
    unsafe { libc::time(std::ptr::null_mut()) }
}

/// "14:05" today, "29 Nov 14:05" before.
fn notification_time(at: i64, today: &libc::tm) -> String {
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let t = local_time(at);
    let hm = format!("{:02}:{:02}", t.tm_hour, t.tm_min);
    if (t.tm_year, t.tm_yday) == (today.tm_year, today.tm_yday) {
        hm
    } else {
        format!("{} {} {hm}", t.tm_mday, MONTHS[t.tm_mon as usize % 12])
    }
}

pub struct Shell {
    ui: slint::Weak<AppWindow>,
    pub nav: Nav,
    store: Store,
    services: Services,
    host: Rc<dyn Host>,
    display_policy: Option<DisplayPolicy>,
    /// The display as last read from the host: KmsHost builds it afresh,
    /// EDID included, on every call. Dropped when the shell changes the
    /// mode, and every tick.
    display_cache: std::cell::RefCell<Option<Option<Rc<DisplayState>>>>,

    net: Option<NetStatus>,
    audio: Option<AudioStatus>,
    /// Audio device whose settings page is open (Settings > Sound > device).
    audio_page: Option<String>,
    /// Paired Bluetooth device whose page is open (Settings > Bluetooth &
    /// accessories > device), by address.
    bt_page: Option<String>,
    volume: VolumeView,
    featured: FeaturedView,
    m_featured: Rc<VecModel<crate::FeaturedItem>>,
    init_services: Option<Vec<ServiceStatus>>,
    cec: Option<CecStatus>,

    player: PlayerView,
    revert_mode_at: Option<Instant>,
    mode_switched: bool,
    /// VRR is on for the current video (seamless matching).
    vrr_on: bool,
    /// The TV is in an HDR signal for the video playing.
    hdr_on: bool,
    mode_confirm: Option<ModeConfirm>,
    /// Setting shown on the Choice screen.
    choice: Option<ChoiceKind>,
    /// The keyboard screen's text field.
    keyboard: KeyboardView,
    /// Last Wi-Fi failure already shown (netd's WifiError::seq).
    wifi_error_seq: u32,
    /// btd's view; `None` while btd isn't reachable.
    bt: Option<BtStatus>,
    bt_error_seq: u32,
    /// When the shell last asked btd to scan (while the Bluetooth page is
    /// open; renewed every minute, stopped when it closes).
    bt_scan: Option<Instant>,

    toast: Option<(String, i32, Instant)>,
    /// Everything shown as a toast, newest first (this boot only).
    notifications: std::collections::VecDeque<Notification>,
    /// Bumped on every change to `notifications`; the list in the window is
    /// rebuilt when it, or the minute, changes.
    notifications_version: u64,
    notifications_shown: Option<(u64, i64)>,
    asleep: bool,
    /// The box sent the TV to standby when it went to sleep: waking wakes
    /// the TV again.
    tv_standby: bool,
    /// Writing the settings failed and the user was told; cleared when a
    /// write works again.
    save_error_shown: bool,
    last_input: Instant,
    /// "Linux 7.1.13" (Settings > System), read once.
    kernel: String,

    files: FilesView,
    /// Load folders on the UI thread (headless renders need determinism).
    pub files_sync: bool,
    supported_formats: String,

    rows: Vec<RowId>,
    /// The Settings rows and Choice pages built for the coming `sync`
    /// (see `ViewCache`).
    cache: Option<ViewCache>,
    m_quick: Rc<VecModel<QuickTileData>>,
    m_quick_audio: Rc<VecModel<ChoiceRow>>,
    m_notifications: Rc<VecModel<NotificationRow>>,
    m_rows: Rc<VecModel<SettingRow>>,
    m_drives: Rc<VecModel<NavEntry>>,
    m_files: Rc<VecModel<SettingRow>>,
    m_dialog: Rc<VecModel<DialogOption>>,
    m_choice: Rc<VecModel<ChoiceRow>>,
    m_keys: Rc<VecModel<KeyCap>>,
    m_player_info: Rc<VecModel<InfoRow>>,
    m_player_tracks: Rc<VecModel<TrackRow>>,
}

/// What `counts` and `sync` both need and is slow to build (the Settings
/// rows read every service's state; the audio output page lists every
/// device): built once by `fill_cache` after an action or an update has
/// changed the state, read by the `counts` that clamps focus and by the
/// `sync` right after (nothing changes in between but focus indices,
/// which none of it depends on), and dropped by that `sync`. Anywhere
/// else they are built afresh, as without it.
struct ViewCache {
    /// The open Settings category's (title, rows, ids), on the Settings screen.
    rows: Option<(String, Vec<SettingRow>, Vec<RowId>)>,
    /// The Choice screen's page, on the Choice screen.
    choice: Option<(ChoiceKind, ChoicePage)>,
    /// The audio outputs, while quick settings are open.
    quick_audio: Option<ChoicePage>,
}

fn update_model<T: Clone + PartialEq + 'static>(model: &VecModel<T>, items: Vec<T>) {
    for (i, item) in items.iter().enumerate() {
        if i < model.row_count() {
            if model.row_data(i).as_ref() != Some(item) {
                model.set_row_data(i, item.clone());
            }
        } else {
            model.push(item.clone());
        }
    }
    while model.row_count() > items.len() {
        model.remove(model.row_count() - 1);
    }
}

/// Run `f` on the shell from any thread (on the UI thread, later), then
/// push the result to the window.
fn on_ui(f: impl FnOnce(&mut Shell) + Send + 'static) {
    let _ = slint::invoke_from_event_loop(move || {
        crate::with_shell(|s| {
            f(s);
            s.sync();
        });
    });
}

fn icon(name: &str, ui: &AppWindow) -> SharedString {
    let i = ui.global::<crate::Icons>();
    match name {
        "wifi" => i.get_wifi(),
        "monitor" => i.get_monitor(),
        "remote" => i.get_remote(),
        "accessibility" => i.get_accessibility(),
        "info" => i.get_info(),
        "activity" => i.get_activity(),
        "bluetooth" => i.get_bluetooth(),
        "gamepad" => i.get_gamepad(),
        "headphones" => i.get_headphones(),
        "keyboard" => i.get_keyboard(),
        "ethernet" => i.get_ethernet(),
        "volume" => i.get_volume(),
        "tv" => i.get_tv(),
        "alert" => i.get_alert(),
        "gear" => i.get_gear(),
        "folder" => i.get_folder(),
        "search" => i.get_search(),
        _ => SharedString::new(),
    }
}

/// "Linux 7.1.13".
fn kernel_version() -> String {
    let mut uts: libc::utsname = unsafe { std::mem::zeroed() };
    if unsafe { libc::uname(&mut uts) } == 0 {
        let rel = unsafe { std::ffi::CStr::from_ptr(uts.release.as_ptr()) };
        format!("Linux {}", rel.to_string_lossy())
    } else {
        "Linux".into()
    }
}

fn app_icon(i: data::Icon) -> &'static str {
    match i {
        data::Icon::Folder => "folder",
        data::Icon::Gear => "gear",
    }
}

impl Shell {
    pub fn new(ui: &AppWindow, services: Services, host: Rc<dyn Host>, store: Store) -> Self {
        let display_policy = match DisplayPolicy::load() {
            Ok(p) => Some(p),
            Err(e) => {
                log::error!("{e}");
                None
            }
        };
        let s = Self {
            ui: ui.as_weak(),
            nav: Nav::new(),
            store,
            services,
            host,
            display_policy,
            display_cache: Default::default(),
            net: None,
            audio: None,
            audio_page: None,
            bt_page: None,
            volume: VolumeView {
                policy: match tvos_policy::AudioPolicy::load() {
                    Ok(p) => Some(p.volume),
                    Err(e) => {
                        log::error!("{e}");
                        None
                    }
                },
                ..Default::default()
            },
            featured: FeaturedView::default(),
            m_featured: Rc::new(VecModel::default()),
            init_services: None,
            cec: None,
            player: PlayerView::default(),
            revert_mode_at: None,
            mode_switched: false,
            vrr_on: false,
            hdr_on: false,
            mode_confirm: None,
            choice: None,
            keyboard: KeyboardView::default(),
            wifi_error_seq: 0,
            bt: None,
            bt_error_seq: 0,
            bt_scan: None,
            toast: None,
            notifications: Default::default(),
            notifications_version: 0,
            notifications_shown: None,
            asleep: false,
            tv_standby: false,
            save_error_shown: false,
            last_input: Instant::now(),
            kernel: kernel_version(),
            files: FilesView::default(),
            files_sync: false,
            supported_formats: StoragePolicy::load()
                .map(|p| p.filesystem.iter().map(|f| f.name.clone()).collect::<Vec<_>>().join(", "))
                .unwrap_or_default(),
            rows: Vec::new(),
            cache: None,
            m_quick: Rc::new(VecModel::default()),
            m_quick_audio: Rc::new(VecModel::default()),
            m_notifications: Rc::new(VecModel::default()),
            m_rows: Rc::new(VecModel::default()),
            m_drives: Rc::new(VecModel::default()),
            m_files: Rc::new(VecModel::default()),
            m_dialog: Rc::new(VecModel::default()),
            m_choice: Rc::new(VecModel::default()),
            m_keys: Rc::new(VecModel::default()),
            m_player_info: Rc::new(VecModel::default()),
            m_player_tracks: Rc::new(VecModel::default()),
        };
        ui.set_kb_keys(ModelRc::from(s.m_keys.clone()));
        ui.set_choice_options(ModelRc::from(s.m_choice.clone()));
        ui.set_dialog_options(ModelRc::from(s.m_dialog.clone()));
        // The apps never change: Home and All apps show the same list.
        let apps: Vec<AppEntry> = data::APPS
            .iter()
            .map(|a| AppEntry { name: a.name.into(), color: data::rgb(a.color), icon: icon(app_icon(a.icon), ui), mono: a.mono.into() })
            .collect();
        let apps = ModelRc::new(VecModel::from(apps));
        ui.set_home_apps(apps.clone());
        ui.set_all_apps(apps);
        ui.set_player_info_rows(ModelRc::from(s.m_player_info.clone()));
        ui.set_player_track_rows(ModelRc::from(s.m_player_tracks.clone()));
        ui.set_quick_tiles(ModelRc::from(s.m_quick.clone()));
        ui.set_quick_audio_options(ModelRc::from(s.m_quick_audio.clone()));
        ui.set_notifications(ModelRc::from(s.m_notifications.clone()));
        ui.set_detail_rows(ModelRc::from(s.m_rows.clone()));
        ui.set_files_drives(ModelRc::from(s.m_drives.clone()));
        ui.set_files_rows(ModelRc::from(s.m_files.clone()));
        let cats: Vec<NavEntry> =
            CATEGORIES.iter().map(|(l, i)| NavEntry { label: (*l).into(), icon: icon(i, ui) }).collect();
        ui.set_categories(ModelRc::new(VecModel::from(cats)));
        ui.set_version(format!("TV OS {} · development build", env!("CARGO_PKG_VERSION")).into());
        ui.set_featured(ModelRc::from(s.m_featured.clone()));
        let mut s = s;
        s.load_featured();
        s
    }

    /// Build what `counts` and `sync` share, for the state as it is now
    /// (see `ViewCache`).
    fn fill_cache(&mut self) {
        self.cache = None;
        let rows = (self.nav.screen == Screen::Settings).then(|| self.build_rows(self.nav.settings_cat));
        let choice = match self.choice.clone() {
            Some(k) if self.nav.screen == Screen::Choice => Some((k.clone(), self.choice_page(k))),
            _ => None,
        };
        let quick_audio =
            (self.nav.quick_open || self.nav.quick_audio.is_some()).then(|| self.choice_page(ChoiceKind::AudioOutput));
        self.cache = Some(ViewCache { rows, choice, quick_audio });
    }

    fn counts(&self) -> Counts {
        let cache = self.cache.as_ref();
        let enabled = |p: &ChoicePage| p.options.iter().map(|o| o.unavailable.is_none()).collect::<Vec<_>>();
        Counts {
            home_apps: data::APPS.len() + 1,
            all_apps: data::APPS.len(),
            // Off the Settings screen (a Choice or the keyboard over it, or
            // elsewhere) its rows are the ones last shown.
            setting_rows: if self.nav.screen == Screen::Settings {
                match cache.and_then(|c| c.rows.as_ref()) {
                    Some(r) => r.2.len(),
                    None => self.build_rows(self.nav.settings_cat).2.len(),
                }
            } else {
                self.rows.len()
            },
            files_volumes: self.files.volumes.len(),
            files_rows: self.files.entries.len(),
            files_depth: self.files.path.len(),
            choice_enabled: match self.choice.clone() {
                Some(k) if self.nav.screen == Screen::Choice => match cache.and_then(|c| c.choice.as_ref()).filter(|c| c.0 == k) {
                    Some((_, page)) => enabled(page),
                    None => enabled(&self.choice_page(k)),
                },
                _ => vec![],
            },
            quick_audio: match self.nav.quick_audio {
                Some(_) => match cache.and_then(|c| c.quick_audio.as_ref()) {
                    Some(page) => enabled(page),
                    None => enabled(&self.choice_page(ChoiceKind::AudioOutput)),
                },
                None => vec![],
            },
            notifications: self.notifications.len(),
            player_tracks: if self.nav.player_tracks.is_some() { self.track_lines().len() } else { 0 },
            keyboard: keyboard::rows(self.keyboard.page(), self.keyboard.shift),
        }
    }

    /// Replace the display host (headless renders with a simulated TV).
    pub fn set_host(&mut self, host: Rc<dyn Host>) {
        self.host = host;
        self.display_changed();
    }

    /// The output, if this backend owns one.
    fn display(&self) -> Option<Rc<DisplayState>> {
        self.display_cache.borrow_mut().get_or_insert_with(|| self.host.display().map(Rc::new)).clone()
    }

    fn display_changed(&self) {
        *self.display_cache.borrow_mut() = None;
    }

    fn set_ui_mode(&self, mode: Mode) -> Result<(), String> {
        self.display_changed();
        self.host.set_ui_mode(mode)
    }

    fn switch_mode(&self, mode: Option<Mode>) -> Result<(), String> {
        self.display_changed();
        self.host.switch_mode(mode)
    }

    fn set_vrr(&self, on: bool) -> Result<(), String> {
        self.display_changed();
        self.host.set_vrr(on)
    }

    pub fn splash_done(&mut self) {
        self.nav.splash_done();
        self.sync();
    }

    /// Show a toast; it stays in the notification history.
    pub fn toast(&mut self, text: impl Into<String>, tone: i32) {
        let text = text.into();
        self.notifications.push_front(Notification {
            text: text.clone(),
            tone,
            at: unix_now(),
            read: false,
        });
        self.notifications.truncate(NOTIFICATIONS_KEPT);
        self.notifications_version += 1;
        self.toast = Some((text, tone, Instant::now() + Duration::from_secs(4)));
    }

    fn unread_notifications(&self) -> usize {
        self.notifications.iter().filter(|n| !n.read).count()
    }

    /// One remote action, from any source.
    /// Where the user is, in words, for development logs: "Home", "Player
    /// + Quick settings", "Settings + dialog PowerMenu".
    fn place(&self) -> String {
        let mut p = format!("{:?}", self.nav.screen);
        if self.nav.quick_open {
            p.push_str(" + Quick settings");
        }
        if let Some(d) = self.nav.dialog {
            p.push_str(&format!(" + dialog {:?}", d.kind));
        }
        p
    }

    pub fn action(&mut self, action: Action) {
        // Development builds log what the user does, to follow a session on
        // real hardware afterwards. Never on the keyboard screen: the keys
        // pressed there spell what is typed (a Wi-Fi password).
        let dev = tvos_ipc::logger::development();
        let before = dev.then(|| self.place());
        if dev && self.nav.screen != Screen::Keyboard {
            log::info!("input: {} on {}", action.name(), before.as_deref().unwrap_or_default());
        }
        self.action_inner(action);
        if let Some(before) = before {
            let after = self.place();
            if after != before {
                log::info!("screen: {before} -> {after}");
                if self.nav.screen == Screen::Keyboard {
                    log::info!("input: typing on the keyboard screen (keys not logged)");
                }
            }
        }
    }

    fn action_inner(&mut self, action: Action) {
        self.last_input = Instant::now();
        // Whatever was built for the last sync is out of date by now.
        self.cache = None;
        if self.asleep {
            // The first key only wakes the screen.
            self.wake();
            self.sync();
            return;
        }
        let quick_was_open = self.nav.quick_open;
        let counts = self.counts();
        let effects = self.nav.handle(action, &counts);
        for e in effects {
            self.apply(e);
        }
        // Seen in quick settings: read once the panel closes.
        if quick_was_open && !self.nav.quick_open && self.notifications.iter().any(|n| !n.read) {
            self.notifications.iter_mut().for_each(|n| n.read = true);
            self.notifications_version += 1;
        }
        self.files_reconcile();
        // Home or Power closed "Keep this refresh rate?" without an answer.
        if self.mode_confirm.is_some() && !matches!(self.nav.dialog, Some(d) if d.kind == DialogKind::ConfirmMode) {
            self.mode_revert("Refresh rate not kept");
        }
        self.fill_cache();
        let counts = self.counts();
        self.nav.clamp(&counts);
        self.sync();
    }

    fn apply(&mut self, effect: Effect) {
        // Effects change what the rows and pages show.
        self.cache = None;
        match effect {
            Effect::Moved => {}
            Effect::LaunchApp(i) => match data::APPS[i].builtin {
                Builtin::Settings => self.nav.open_settings(CAT_DISPLAY),
                Builtin::Files => self.nav.open_files(),
            },
            Effect::ClearNotifications => {
                self.notifications.clear();
                self.notifications_version += 1;
            }
            Effect::QuickAudioOpen => {
                // Focus the device in use; a remembered one that isn't
                // connected can't be focused, so then the first that can.
                let page = self.choice_page(ChoiceKind::AudioOutput);
                let available = |i: usize| page.options.get(i).is_some_and(|o| o.unavailable.is_none());
                let focus = if available(page.current) { page.current } else { (0..page.options.len()).find(|&i| available(i)).unwrap_or(0) };
                self.nav.open_quick_audio(focus);
            }
            Effect::QuickAudioChoose(i) => {
                let page = self.choice_page(ChoiceKind::AudioOutput);
                if let Some(ChoiceOption { value: ChoiceValue::AudioOutput(dev), unavailable: None, .. }) = page.options.get(i) {
                    if let Err(e) = self.set_audio_output(*dev) {
                        self.save_failed(e);
                    }
                }
            }
            Effect::ActivateSetting { row } => self.activate_row(row),
            Effect::PlayPause => {
                let cmd = if self.player.state == Some(PlaybackState::Playing) {
                    PlayerCommand::Pause
                } else {
                    PlayerCommand::Play
                };
                self.services.player(cmd);
                self.show_controls();
            }
            Effect::Play => {
                self.services.player(PlayerCommand::Play);
                self.show_controls();
            }
            Effect::Pause => {
                self.services.player(PlayerCommand::Pause);
                self.show_controls();
            }
            Effect::Seek(delta) => {
                // Nothing to seek in until the title has opened.
                if let Some(info) = &self.player.info {
                    let to = (self.player.position_ms as i64).saturating_add(delta).max(0) as u64;
                    // A length of 0 is unknown (a stream): no end to stop at.
                    let to = if info.duration_ms > 0 { to.min(info.duration_ms) } else { to };
                    self.player.position_ms = to;
                    self.services.player(PlayerCommand::Seek { position_ms: to });
                }
                self.show_controls();
            }
            Effect::PlayerControls => self.show_controls(),
            Effect::PlayerTracks => self.open_tracks(),
            Effect::PickTrack(i) => self.pick_track(i),
            Effect::StopPlayback => self.stop_playback(),
            Effect::Sleep => self.sleep(true),
            Effect::Restart => {
                self.flush_settings();
                self.init_request(InitRequest::Reboot)
            }
            Effect::Poweroff => {
                self.flush_settings();
                self.init_request(InitRequest::Poweroff)
            }
            Effect::Volume(d) => self.volume_key(d),
            Effect::Mute => self.mute_key(),
            Effect::FilesOpen(i) => self.files_open(i),
            Effect::Choose(i) => self.choose(i),
            Effect::CloseSubPage => {
                self.audio_page = None;
                self.bt_page = None;
            }
            Effect::KeyPress(r, c) => {
                let rows = keyboard::rows(self.keyboard.page(), self.keyboard.shift);
                if let Some(&(key, _)) = rows.get(r).and_then(|row| row.get(c)) {
                    self.keyboard_edit(key);
                }
            }
            // Leaving the screen drops the text: a password is never kept.
            Effect::KeyboardCancel => self.keyboard = KeyboardView::default(),
            Effect::ConfirmMode(true) => {
                if let Some(c) = self.mode_confirm.take() {
                    let saved = self.store.update(|s| {
                        s.ui_resolution = c.new_size;
                        s.ui_refresh_hz = c.new_hz;
                    });
                    match saved {
                        Ok(()) => self.toast(format!("Now {}", mode_change_label(c.previous, c.new_mode)), 0),
                        Err(e) => self.save_failed(e),
                    }
                }
            }
            Effect::ConfirmMode(false) => self.mode_revert("not kept"),
            Effect::FilesParent => {
                self.files.restore = self.files.path.pop();
                self.files_load();
            }
        }
    }


    fn dialog_content(&self, kind: DialogKind) -> (String, String, Vec<DialogOption>) {
        let opt = |label: String, danger: bool| DialogOption { label: label.into(), danger };
        match kind {
            DialogKind::Power => (
                "Power".into(),
                "Sleep turns the screen off and keeps the box ready. Restart takes about ten seconds.".into(),
                vec![
                    opt("Sleep".into(), false),
                    opt("Restart".into(), false),
                    opt("Power off".into(), true),
                    opt("Cancel".into(), false),
                ],
            ),
            DialogKind::ConfirmMode => {
                let Some(c) = &self.mode_confirm else { return (String::new(), String::new(), vec![]) };
                let left = c.deadline.saturating_duration_since(Instant::now()).as_secs_f32().ceil() as u32;
                (
                    format!("Keep {}?", mode_change_label(c.previous, c.new_mode)),
                    format!("Going back to {} in {left} s.", mode_change_label(c.new_mode, c.previous)),
                    vec![opt("Keep".into(), false), opt("Go back".into(), false)],
                )
            }
        }
    }

    /// Screen off (`cec_standby`: the TV too, Power > Sleep; not for the
    /// screen saver). What plays pauses: nobody is watching.
    fn sleep(&mut self, cec_standby: bool) {
        if self.player.state == Some(PlaybackState::Playing) {
            self.services.player(PlayerCommand::Pause);
        }
        self.flush_settings();
        self.asleep = true;
        self.host.set_blank(true);
        if cec_standby {
            self.cec(CecRequest::Standby, "");
            self.tv_standby = true;
        }
    }

    /// Screen on again, and the TV over HDMI-CEC:
    /// - if sleeping sent the TV to standby, One Touch Play (Image View On
    ///   and Active Source) wakes it and shows our input, as it was when it
    ///   went: always, whatever the setting.
    /// - otherwise (the screen saver leaves the TV alone) the TV is on, and
    ///   perhaps on another input: "Wake switches TV input"
    ///   (`cec_take_over_input`) decides whether we take it.
    fn wake(&mut self) {
        self.asleep = false;
        self.host.set_blank(false);
        let standby = std::mem::take(&mut self.tv_standby);
        if standby || self.store.get().cec_take_over_input {
            // Quiet: a box without CEC (or a desktop) wakes all the same.
            self.request("cecd", CecRequest::ActiveSource, |r: Result<CecResponse, String>| {
                match r {
                    Ok(CecResponse::Error { message }) => log::warn!("cec: can't wake the TV: {message}"),
                    Err(e) => log::info!("cec: can't wake the TV: {e}"),
                    Ok(_) => {}
                }
                None
            });
        }
    }

    /// Settings changed and not written yet go to disk now (before sleep,
    /// restart, power off, and when the shell exits).
    pub fn flush_settings(&mut self) {
        if let Err(e) = self.store.flush() {
            log::error!("settings: can't save: {e}");
        }
    }

    /// Saving a setting failed: in words for the user, in full in the log.
    pub(super) fn save_failed(&mut self, e: impl std::fmt::Display) {
        log::error!("settings: can't save: {e}");
        self.toast("Couldn't save the change. Try again.", 2);
    }

    fn cec(&mut self, req: CecRequest, ok_text: &'static str) {
        self.request("cecd", req, move |r| match r {
            Ok(CecResponse::Ok) if !ok_text.is_empty() => Some((ok_text.to_string(), 0)),
            Ok(CecResponse::Error { message }) => Some((message, 2)),
            Ok(_) => None,
            Err(e) => {
                log::warn!("cec: cecd unreachable: {e}");
                Some(("No HDMI-CEC connection to the TV".to_string(), 2))
            }
        });
    }

    fn init_request(&mut self, req: InitRequest) {
        let what = match req {
            InitRequest::Reboot => "restart",
            InitRequest::Poweroff => "power off",
            _ => "do that",
        };
        self.request("init", req, move |r| match r {
            Ok(InitResponse::Error { message }) => {
                log::error!("init: can't {what}: {message}");
                Some((format!("The box couldn't {what}. Try again."), 2))
            }
            Ok(_) => None,
            Err(e) => {
                log::error!("init: unreachable, can't {what}: {e}");
                Some((format!("The box couldn't {what}. Try again."), 2))
            }
        });
    }

    /// A request to a service, answered on a worker thread; `toast` turns
    /// the answer into a toast, or none. Outcomes that arrive later (a
    /// connection, a pairing) come with the service's status instead.
    fn request<Req, Resp>(
        &self,
        service: &'static str,
        req: Req,
        toast: impl FnOnce(Result<Resp, String>) -> Option<(String, i32)> + Send + 'static,
    ) where
        Req: serde::Serialize + Send + 'static,
        Resp: serde::de::DeserializeOwned + Send + 'static,
    {
        self.services.request::<Req, Resp>(service, req, move |r| {
            if let Some((text, tone)) = toast(r) {
                on_ui(move |s| s.toast(text, tone));
            }
        });
    }

    /// Updates from other processes.
    pub fn update(&mut self, u: Update) {
        // The player's position (4/s) and figures (1/s) only change the
        // player screen: no rebuilding the rest.
        let u = match u {
            Update::Player(ev) => match *ev {
                PlayerEvent::Position { position_ms } => {
                    self.player.position_ms = position_ms;
                    return self.sync_player_light();
                }
                PlayerEvent::Stats { stats } => {
                    self.player.stats = Some(stats);
                    return self.sync_player_light();
                }
                ev => Update::Player(Box::new(ev)),
            },
            u => u,
        };
        // Rows above the focused one may appear or vanish (a network joins,
        // an interface gets an address): keep focus on the same item.
        let focused = self
            .rows
            .get(self.nav.settings_row)
            .cloned()
            .filter(|id| *id != RowId::Info && self.nav.screen == Screen::Settings);
        self.update_inner(u);
        if let Some(id) = focused {
            // `sync` just built them, on the Settings screen.
            let ids = if self.nav.screen == Screen::Settings {
                self.rows.clone()
            } else {
                self.build_rows(self.nav.settings_cat).2
            };
            if let Some(i) = ids.iter().position(|x| *x == id) {
                if i != self.nav.settings_row {
                    self.nav.settings_row = i;
                    self.sync();
                }
            }
        }
    }

    fn update_inner(&mut self, u: Update) {
        self.cache = None;
        match u {
            Update::Net(n) => {
                // A link became usable (address obtained): say which.
                let connected = |s: &Option<NetStatus>, name: &str| {
                    s.as_ref().is_some_and(|n| n.interfaces.iter().any(|i| i.name == name && i.state == LinkState::Connected))
                };
                if let Some(new) = &n {
                    for i in &new.interfaces {
                        if i.state == LinkState::Connected && self.net.is_some() && !connected(&self.net, &i.name) {
                            let what = match (&i.kind, new.wifi.as_ref().map(|w| &w.state)) {
                                (LinkKind::Wifi, Some(WifiState::Connected { ssid })) => ssid.clone(),
                                (LinkKind::Wifi, _) => "Wi-Fi".into(),
                                _ => "Ethernet".into(),
                            };
                            self.toast(format!("Connected to {what}"), 0);
                        }
                    }
                    // A failed attempt netd hasn't shown before.
                    if let Some(e) = new.wifi.as_ref().and_then(|w| w.last_error.as_ref()) {
                        if e.seq > self.wifi_error_seq {
                            self.wifi_error_seq = e.seq;
                            self.toast(format!("{}: {}", e.ssid, e.message), 2);
                        }
                    }
                }
                self.net = n;
            }
            Update::Bt(b) => self.bt_changed(b),
            Update::Audio(a) => self.audio_changed(a),
            Update::Services(s) => self.init_services = s,
            Update::Cec(c) => self.cec = c,
            Update::Dev(ev) => match ev {
                DevEvent::Connected { name, .. } => self.toast(format!("{name} connected"), 0),
                DevEvent::Removed { .. } => {}
                DevEvent::Volumes { volumes } => self.volumes_changed(volumes),
            },
            Update::Shell(ShellMessage::Action { action }) => return self.action(action),
            Update::Shell(ShellMessage::Toast { text }) => self.toast(text, 1),
            Update::PlayerConnected(c) => {
                self.player.connected = c;
                if !c && self.nav.screen == Screen::Player {
                    self.toast("Playback stopped: the player exited", 2);
                    self.player.state = None;
                    self.nav.leave_player();
                }
            }
            Update::Player(ev) => self.player_event(*ev),
        }
        self.fill_cache();
        let c = self.counts();
        self.nav.clamp(&c);
        self.sync();
    }

    /// Called four times a second.
    pub fn tick(&mut self) {
        let now = Instant::now();
        self.display_changed();
        // Changes made many times a second (volume) are written a moment later.
        match self.store.flush_due() {
            Ok(()) if !self.store.pending() => self.save_error_shown = false,
            Ok(()) => {}
            Err(e) if !self.save_error_shown => {
                // Tried again every tick; said once.
                self.save_error_shown = true;
                self.save_failed(e);
            }
            Err(_) => {}
        }
        // Look for devices to pair while the Bluetooth page is on screen
        // (and Bluetooth is on; not on a device's page: scanning slows its
        // connection down).
        let want_scan = self.nav.screen == Screen::Settings
            && self.nav.settings_cat == CAT_REMOTES
            && self.bt_sub_page().is_none()
            && self.store.get().bluetooth_enabled
            && self.bt.as_ref().and_then(|b| b.adapter.as_ref()).is_some_and(|a| a.powered);
        match (want_scan, self.bt_scan) {
            (true, None) => {
                self.bt_scan = Some(now);
                self.bt_request(BtRequest::Scan { on: true });
            }
            (true, Some(t)) if now.duration_since(t) > Duration::from_secs(60) => {
                self.bt_scan = Some(now);
                self.bt_request(BtRequest::Scan { on: true });
            }
            (false, Some(_)) => {
                self.bt_scan = None;
                self.bt_request(BtRequest::Scan { on: false });
            }
            _ => {}
        }
        // Only these change what the window shows as a whole; otherwise
        // the light `sync_tick` is enough.
        let mut changed = false;
        if self.toast.as_ref().is_some_and(|t| now >= t.2) {
            self.toast = None;
            changed = true;
        }
        self.featured_tick(now);
        if self.volume.osd_until.is_some_and(|t| now >= t) {
            self.volume.osd_until = None;
            changed = true;
        }
        if self.mode_confirm.as_ref().is_some_and(|c| now >= c.deadline) {
            self.mode_revert("no answer");
            changed = true;
        }
        if self.revert_mode_at.is_some_and(|t| now >= t) && self.nav.screen != Screen::Player {
            self.revert_mode_at = None;
            self.mode_switched = false;
            if let Err(e) = self.switch_mode(None) {
                log::warn!("display: cannot return to UI mode: {e}");
            }
            changed = true;
        }
        let saver = self.store.get().screen_saver_minutes;
        let playing = self.player.state == Some(PlaybackState::Playing);
        if saver > 0 && !self.asleep && !playing && now.duration_since(self.last_input) > Duration::from_secs(saver as u64 * 60) {
            self.sleep(false);
        }
        if self.asleep {
            // The screen is off: nothing to draw until a key wakes it.
        } else if changed {
            self.sync();
        } else {
            self.sync_tick();
        }
    }

    fn quick_tiles(&self, ui: &AppWindow, audio: &ChoicePage) -> Vec<QuickTileData> {
        let connected = self.net.as_ref().and_then(|n| n.interfaces.iter().find(|i| i.state == LinkState::Connected));
        let has_wifi = self.net.as_ref().is_some_and(|n| n.interfaces.iter().any(|i| i.kind == LinkKind::Wifi));
        let wifi_ssid = match self.wifi().map(|w| &w.state) {
            Some(WifiState::Connected { ssid }) => Some(ssid.clone()),
            _ => None,
        };
        let (net_label, net_value) = match connected {
            Some(i) if i.kind == LinkKind::Wifi => ("Wi-Fi", wifi_ssid.unwrap_or_else(|| "Connected".into())),
            Some(_) => ("Network", "Ethernet".to_string()),
            None if self.net.is_none() => ("Network", "Service not running".to_string()),
            None if has_wifi && !self.store.get().wifi_enabled => ("Wi-Fi", "Off".to_string()),
            None => (if has_wifi { "Wi-Fi" } else { "Network" }, "Not connected".to_string()),
        };
        let audio_value = audio.options.get(audio.current).map(|o| o.label.clone()).unwrap_or_else(|| "None".into());
        let tile = |label: &str, value: String, ic: &str, active: bool| QuickTileData {
            label: label.into(),
            value: value.into(),
            icon: icon(ic, ui),
            active,
        };
        vec![
            tile(net_label, net_value, if connected.is_some_and(|i| i.kind == LinkKind::Ethernet) { "ethernet" } else { "wifi" }, connected.is_some()),
            tile("Audio output", audio_value, "volume", false),
        ]
    }

    /// What changes with time alone, four times a second: the clock, the
    /// player controls hiding, the confirm countdown, "Loading…".
    fn sync_tick(&mut self) {
        let Some(ui) = self.ui.upgrade() else { return };
        self.sync_clock(&ui);
        self.sync_player_controls(&ui);
        if let Some(d) = self.nav.dialog.filter(|d| d.kind == DialogKind::ConfirmMode) {
            let (_, body, _) = self.dialog_content(d.kind);
            ui.set_dialog_body(body.into());
        }
        if self.files.loading.is_some() && self.nav.screen == Screen::Files {
            self.sync_files(&ui);
        }
    }

    /// The clock and date, and the notifications list (its times are
    /// relative to today).
    fn sync_clock(&mut self, ui: &AppWindow) {
        const DAYS: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
        const MONTHS: [&str; 12] =
            ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
        let now = unix_now();
        let tm = local_time(now);
        ui.set_clock(format!("{:02}:{:02}", tm.tm_hour, tm.tm_min).into());
        ui.set_date(format!("{} {} {}", DAYS[tm.tm_wday as usize % 7], tm.tm_mday, MONTHS[tm.tm_mon as usize % 12]).into());

        let unread = self.unread_notifications();
        ui.set_unread_notifications(match unread {
            0 => "".into(),
            1..=9 => unread.to_string().into(),
            _ => "9+".into(),
        });
        let key = (self.notifications_version, now / 60);
        if self.notifications_shown != Some(key) {
            self.notifications_shown = Some(key);
            let rows: Vec<NotificationRow> = self
                .notifications
                .iter()
                .map(|x| NotificationRow {
                    text: x.text.as_str().into(),
                    time: notification_time(x.at, &tm).into(),
                    tone: x.tone,
                    unread: !x.read,
                })
                .collect();
            update_model(&self.m_notifications, rows);
        }
    }

    /// The player controls are up.
    fn player_controls_shown(&self) -> bool {
        let p = &self.player;
        let info_open = self.nav.player_info && self.nav.screen == Screen::Player;
        !info_open && (p.state != Some(PlaybackState::Playing) || p.controls_until.is_some_and(|t| Instant::now() < t))
    }

    fn sync_player_controls(&self, ui: &AppWindow) {
        let shown = self.player_controls_shown();
        ui.set_player_controls(shown);
        self.sync_player_time(ui, shown);
    }

    /// The time and progress bar, only while the controls show them
    /// (hidden, they'd be redrawn for nothing; they're set again when the
    /// controls come up).
    fn sync_player_time(&self, ui: &AppWindow, shown: bool) {
        let p = &self.player;
        let Some(_) = &p.now else { return };
        if !shown || self.nav.screen != Screen::Player {
            return;
        }
        let dur = p.info.as_ref().map(|i| i.duration_ms).unwrap_or(0).max(1);
        ui.set_player_elapsed(data::fmt_duration(p.position_ms).into());
        ui.set_player_remaining(format!("-{}", data::fmt_duration(dur.saturating_sub(p.position_ms))).into());
        ui.set_player_progress((p.position_ms as f32 / dur as f32).clamp(0.0, 1.0));
    }

    /// After the player's position or figures: its controls and its
    /// information panel, nothing else.
    fn sync_player_light(&mut self) {
        if self.asleep {
            return;
        }
        let Some(ui) = self.ui.upgrade() else { return };
        self.sync_player_controls(&ui);
        if self.nav.player_info && self.nav.screen == Screen::Player {
            self.sync_player_info();
        }
    }

    /// The information panel's rows (the model the window already has).
    fn sync_player_info(&self) {
        let mut last = "";
        let rows: Vec<InfoRow> = self
            .player_info_lines()
            .into_iter()
            .map(|l| {
                let header = if l.header != last { l.header } else { "" };
                last = l.header;
                InfoRow { header: header.into(), label: l.label.into(), value: l.value.into(), warn: l.warn }
            })
            .collect();
        update_model(&self.m_player_info, rows);
    }

    /// Push the state into the window: everything that can be on screen
    /// now (lists of screens that aren't shown keep what they had).
    pub fn sync(&mut self) {
        // Built for this sync by `fill_cache`, or nothing: never kept past it.
        let cache = self.cache.take();
        let Some(ui) = self.ui.upgrade() else { return };
        let (cached_rows, cached_choice, cached_quick) = match cache {
            Some(c) => (c.rows, c.choice, c.quick_audio),
            None => (None, None, None),
        };
        let n = &self.nav;
        ui.set_reduce_motion(self.store.get().reduce_motion);
        ui.set_screen(n.screen.index());
        ui.set_quick_open(n.quick_open);
        ui.set_dialog_open(n.dialog.is_some());
        ui.set_dialog_focus(n.dialog.map(|d| d.focus as i32).unwrap_or(0));
        if let Some(d) = n.dialog {
            let (title, body, options) = self.dialog_content(d.kind);
            ui.set_dialog_title(title.into());
            ui.set_dialog_body(body.into());
            update_model(&self.m_dialog, options);
        }
        let net_connected = self.net.as_ref().and_then(|n| n.interfaces.iter().find(|i| i.state == LinkState::Connected));
        ui.set_network_icon(icon(
            match net_connected {
                Some(i) if i.kind == LinkKind::Ethernet => "ethernet",
                Some(_) => "wifi",
                None => "alert",
            },
            &ui,
        ));

        // Home and All apps (their list is filled once, in `new`)
        ui.set_home_zone(n.home_zone.index());
        ui.set_home_top(n.home_top as i32);
        ui.set_home_app(n.home_app as i32);
        ui.set_all_apps_focus(n.all_apps as i32);

        // Quick settings
        // Focus in the notifications: no tile or button has it.
        ui.set_quick_focus(if n.quick_notif.is_some() { -1 } else { n.quick as i32 });
        ui.set_quick_audio_open(n.quick_audio.is_some());
        ui.set_quick_audio_focus(n.quick_audio.map(|i| i as i32).unwrap_or(-1));
        ui.set_quick_notif_focus(n.quick_notif.map(|i| i as i32).unwrap_or(-1));
        if n.quick_open {
            let page = cached_quick.unwrap_or_else(|| self.choice_page(ChoiceKind::AudioOutput));
            update_model(&self.m_quick, self.quick_tiles(&ui, &page));
            update_model(&self.m_quick_audio, choice_rows(&page, false));
        }
        self.sync_volume(&ui);

        // Settings
        let screen = n.screen;
        ui.set_settings_category(n.settings_cat as i32);
        ui.set_settings_in_detail(n.settings_in_detail);
        ui.set_settings_row(n.settings_row as i32);
        if screen == Screen::Settings {
            let (title, rows, ids) = cached_rows.unwrap_or_else(|| self.build_rows(self.nav.settings_cat));
            ui.set_detail_title(title.into());
            update_model(&self.m_rows, rows);
            self.rows = ids;
        }

        match screen {
            Screen::Files => self.sync_files(&ui),
            Screen::Keyboard => self.sync_keyboard(&ui),
            Screen::Choice => self.sync_choice(&ui, cached_choice),
            _ => {}
        }

        // Player
        let p = &self.player;
        if let Some(now) = &p.now {
            ui.set_player_title(now.title.as_str().into());
            let fps = p
                .info
                .as_ref()
                .filter(|i| i.width > 0)
                .map(|i| format!(" · {:.3} fps", i.frame_rate()).replace(".000", ""))
                .unwrap_or_default();
            ui.set_player_subtitle(format!("{}{fps}", now.subtitle).into());
        }
        ui.set_player_video(p.video && screen == Screen::Player);
        ui.set_player_playing(p.state == Some(PlaybackState::Playing));
        self.sync_player_controls(&ui);
        let info_open = self.nav.player_info && screen == Screen::Player;
        ui.set_player_info_open(info_open);
        ui.set_player_info_scroll(self.nav.player_info_scroll as i32);
        if info_open {
            self.sync_player_info();
        }
        let tracks_open = self.nav.player_tracks.is_some() && screen == Screen::Player;
        ui.set_player_tracks_open(tracks_open);
        ui.set_player_tracks_focus(self.nav.player_tracks.map(|i| i as i32).unwrap_or(-1));
        if tracks_open {
            let rows: Vec<TrackRow> = self
                .track_lines()
                .into_iter()
                .map(|l| TrackRow { header: l.header.into(), label: l.label.into(), detail: l.detail.into(), selected: l.selected })
                .collect();
            update_model(&self.m_player_tracks, rows);
        }

        self.sync_clock(&ui);

        // Toast
        match &self.toast {
            Some((text, tone, _)) => {
                ui.set_toast_text(text.as_str().into());
                ui.set_toast_tone(*tone);
                ui.set_toast_visible(true);
            }
            None => ui.set_toast_visible(false),
        }
    }

    /// The Choice screen's title, options and scroll.
    fn sync_choice(&mut self, ui: &AppWindow, cached: Option<(ChoiceKind, ChoicePage)>) {
        let Some(kind) = self.choice.clone() else { return };
        let page = match cached.filter(|c| c.0 == kind) {
            Some((_, page)) => page,
            None => self.choice_page(kind),
        };
        // Keep the focused option in view (fixed row heights, 8px apart).
        let focus = self.nav.choice_focus.min(page.options.len().saturating_sub(1));
        let mut top = 0.0;
        let mut tops = Vec::new();
        for o in &page.options {
            tops.push(top);
            top += choice_row_height(o) + 8.0;
        }
        let content = top + 48.0;
        let bottom = tops.get(focus).copied().unwrap_or(0.0) + page.options.get(focus).map_or(0.0, choice_row_height);
        let scroll = (bottom + 120.0 - CHOICE_VIEWPORT).clamp(0.0, (content - CHOICE_VIEWPORT).max(0.0));
        let parent = match self.sub_page_device() {
            Some(id) => self.store.get().audio_name(&id, ""),
            None => CATEGORIES[self.nav.settings_cat].0.to_string(),
        };
        ui.set_choice_parent(parent.into());
        ui.set_choice_focus(focus as i32);
        ui.set_choice_scroll(scroll);
        update_model(&self.m_choice, choice_rows(&page, true));
        ui.set_choice_title(page.title.into());
        ui.set_choice_intro(page.intro.into());
    }
}
