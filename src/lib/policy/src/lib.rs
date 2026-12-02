//! Policy: what the box supports, loaded from TOML files and validated.
//!
//! Policy lives in `/etc/tvos/policy` on the box (read-only root) and in the
//! repository's `policy/` directory in desktop mode (`$TVOS_POLICY_DIR`).
//! A policy file that fails to parse or validate is a hard error: the service
//! that needs it refuses to start rather than guessing.

use serde::Deserialize;
use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use tvos_ipc::Action;

#[derive(Debug)]
pub struct PolicyError {
    pub file: PathBuf,
    pub message: String,
}

impl fmt::Display for PolicyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.file.display(), self.message)
    }
}

impl std::error::Error for PolicyError {}

type Result<T> = std::result::Result<T, PolicyError>;

pub fn policy_dir() -> PathBuf {
    std::env::var_os("TVOS_POLICY_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/etc/tvos/policy"))
}

fn load<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| PolicyError { file: path.into(), message: e.to_string() })?;
    parse(path, &text)
}

fn parse<T: for<'de> Deserialize<'de>>(path: &Path, text: &str) -> Result<T> {
    toml::from_str(text).map_err(|e| PolicyError { file: path.into(), message: e.to_string() })
}

fn invalid(path: &Path, message: impl Into<String>) -> PolicyError {
    PolicyError { file: path.into(), message: message.into() }
}

// --------------------------------------------------------- display modes ---

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModeSpec {
    pub width: u32,
    pub height: u32,
    pub refresh: f64,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlaybackModes {
    pub width: u32,
    pub height: u32,
    pub refresh: Vec<f64>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefreshMatching {
    pub tolerance_hz: f64,
    pub allow_multiples: bool,
    pub linger_secs: u32,
    /// Allow "Seamless only" matching through variable refresh rate (VRR,
    /// set on the CRTC) when the TV and the GPU driver both support it.
    pub vrr: bool,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DisplayPolicy {
    /// Output types to use, in order of preference (kernel connector type
    /// names: HDMI-A, DP, eDP, ...). An output not listed is never used.
    pub outputs: Vec<String>,
    pub keep_firmware_mode: bool,
    pub ui: Vec<ModeSpec>,
    pub playback: Vec<PlaybackModes>,
    pub refresh_matching: RefreshMatching,
    /// What draws the UI (decision 0018).
    pub renderer: Renderer,
}

/// What draws the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Renderer {
    /// The GPU, through OpenGL ES (Slint's FemtoVG renderer on Mesa, EGL
    /// and GBM). Where the GPU can't (no driver for it in the image, a
    /// software OpenGL, EGL failing), the CPU draws instead and the shell
    /// logs why.
    Gpu,
    /// The CPU (Slint's software renderer), always.
    Cpu,
}

/// Kernel connector type names an `outputs` entry may use.
pub const KNOWN_OUTPUTS: [&str; 9] = ["HDMI-A", "HDMI-B", "DP", "eDP", "DVI-D", "DVI-I", "VGA", "DSI", "Virtual"];

impl DisplayPolicy {
    pub fn load() -> Result<Self> {
        Self::load_from(&policy_dir().join("display-modes.toml"))
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        let p: Self = load(path)?;
        p.validate(path)?;
        Ok(p)
    }

    pub fn parse(path: &Path, text: &str) -> Result<Self> {
        let p: Self = parse(path, text)?;
        p.validate(path)?;
        Ok(p)
    }

    /// Preference rank of an output type (0 = most preferred), if allowed.
    pub fn output_rank(&self, connector_type: &str) -> Option<usize> {
        self.outputs.iter().position(|o| o == connector_type)
    }

    fn validate(&self, path: &Path) -> Result<()> {
        if self.outputs.is_empty() {
            return Err(invalid(path, "`outputs` must list at least one output type"));
        }
        for o in &self.outputs {
            if !KNOWN_OUTPUTS.contains(&o.as_str()) {
                return Err(invalid(path, format!("unknown output type `{o}` (known: {})", KNOWN_OUTPUTS.join(", "))));
            }
        }
        if self.ui.is_empty() {
            return Err(invalid(path, "`ui` must list at least one mode"));
        }
        let bad_rate = |r: f64| !(1.0..=240.0).contains(&r);
        if self.ui.iter().any(|m| bad_rate(m.refresh) || m.width == 0 || m.height == 0) {
            return Err(invalid(path, "`ui` contains an invalid mode"));
        }
        for p in &self.playback {
            if p.refresh.is_empty() || p.refresh.iter().any(|&r| bad_rate(r)) {
                return Err(invalid(path, format!("playback {}x{} has invalid refresh rates", p.width, p.height)));
            }
        }
        if !(0.0..1.0).contains(&self.refresh_matching.tolerance_hz) {
            return Err(invalid(path, "tolerance_hz must be in [0, 1)"));
        }
        Ok(())
    }

    /// Is this mode acceptable for the UI? Refresh is compared within
    /// [`UI_REFRESH_TOLERANCE_HZ`]: generated (CVT) timings land at 59.96 Hz
    /// for "60", and for menus that difference doesn't matter. Playback
    /// matching is exact (see `refresh_matching.tolerance_hz`).
    pub fn accepts_ui(&self, width: u32, height: u32, refresh: f64) -> bool {
        self.ui.iter().any(|m| m.width == width && m.height == height && (m.refresh - refresh).abs() < UI_REFRESH_TOLERANCE_HZ)
    }
}

pub const UI_REFRESH_TOLERANCE_HZ: f64 = 0.1;

// --------------------------------------------------------- audio formats ---

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UiSoundsDuringPassthrough {
    Drop,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AudioPolicy {
    pub passthrough: Vec<String>,
    pub pcm_rates: Vec<u32>,
    pub max_pcm_channels: u32,
    pub ui_sounds_during_passthrough: UiSoundsDuringPassthrough,
    /// Volume analog outputs (headphone jack, speakers, line out) are set
    /// to when their card appears, in percent of the hardware range.
    pub analog_volume_percent: u32,
    pub volume: VolumePolicy,
}

/// The volume of outputs that get PCM only: sound is scaled in software
/// before it reaches the device (decision 0015).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VolumePolicy {
    /// One press of a volume key, in percent.
    pub step_percent: u32,
    /// Attenuation at 1 %: the scale is even in decibels from there to
    /// 0 dB at 100 %. 0 % is silence.
    pub range_db: f32,
    /// Where a device starts, in percent, before the user sets it.
    pub initial_percent: InitialVolume,
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InitialVolume {
    pub hdmi: u32,
    pub analog: u32,
    pub usb: u32,
    pub bluetooth: u32,
}

impl VolumePolicy {
    /// A device's volume before the user sets one.
    pub fn initial(&self, kind: tvos_ipc::OutputKind) -> u32 {
        use tvos_ipc::OutputKind::*;
        let i = &self.initial_percent;
        match kind {
            Hdmi => i.hdmi,
            Analog => i.analog,
            Usb => i.usb,
            Bluetooth => i.bluetooth,
        }
    }

    /// A device's volume: the one saved for it, else where its kind starts.
    pub fn percent(&self, saved: Option<u32>, kind: tvos_ipc::OutputKind) -> u32 {
        saved.unwrap_or_else(|| self.initial(kind)).min(100)
    }

    /// The factor samples are multiplied by at `percent`.
    pub fn gain(&self, percent: u32) -> f32 {
        match percent.min(100) {
            0 => 0.0,
            p => 10f32.powf(-self.range_db * (100 - p) as f32 / 99.0 / 20.0),
        }
    }

    /// `percent` moved `steps` steps, kept within 0..=100.
    pub fn step(&self, percent: u32, steps: i32) -> u32 {
        (percent as i64 + steps as i64 * self.step_percent as i64).clamp(0, 100) as u32
    }
}

/// Bitstream formats we know how to pass through.
pub const KNOWN_PASSTHROUGH: [&str; 5] = ["ac3", "eac3", "dts", "truehd", "dtshd-ma"];

impl AudioPolicy {
    pub fn load() -> Result<Self> {
        Self::load_from(&policy_dir().join("audio-formats.toml"))
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        let p: Self = load(path)?;
        p.validate(path)?;
        Ok(p)
    }

    fn validate(&self, path: &Path) -> Result<()> {
        for f in &self.passthrough {
            if !KNOWN_PASSTHROUGH.contains(&f.as_str()) {
                return Err(invalid(path, format!("unknown passthrough format `{f}`")));
            }
        }
        if !self.pcm_rates.contains(&48000) {
            return Err(invalid(path, "pcm_rates must include 48000 (the resampling target)"));
        }
        if !(2..=8).contains(&self.max_pcm_channels) {
            return Err(invalid(path, "max_pcm_channels must be 2..=8"));
        }
        if self.analog_volume_percent > 100 {
            return Err(invalid(path, "analog_volume_percent must be 0..=100"));
        }
        let v = &self.volume;
        if !(1..=50).contains(&v.step_percent) {
            return Err(invalid(path, "volume.step_percent must be 1..=50"));
        }
        if !(10.0..=96.0).contains(&v.range_db) {
            return Err(invalid(path, "volume.range_db must be 10..=96"));
        }
        let i = v.initial_percent;
        if [i.hdmi, i.analog, i.usb, i.bluetooth].iter().any(|&p| p > 100) {
            return Err(invalid(path, "volume.initial_percent values must be 0..=100"));
        }
        Ok(())
    }
}

// ----------------------------------------------------------- text keys ---

/// Characters keys type into a text field: key name -> (plain, shifted).
#[derive(Debug, Clone, PartialEq)]
pub struct TextMap {
    pub keys: HashMap<String, (char, char)>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTextMap {
    keys: HashMap<String, [String; 2]>,
}

impl TextMap {
    pub fn load() -> Result<Self> {
        Self::load_from(&policy_dir().join("keymaps").join("text.toml"))
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        let raw: RawTextMap = load(path)?;
        let mut keys = HashMap::new();
        for (k, [plain, shifted]) in raw.keys {
            let one = |s: &str| {
                let mut c = s.chars();
                match (c.next(), c.next()) {
                    (Some(ch), None) => Ok(ch),
                    _ => Err(invalid(path, format!("`{k}`: \"{s}\" is not one character"))),
                }
            };
            keys.insert(k.to_ascii_lowercase(), (one(&plain)?, one(&shifted)?));
        }
        Ok(Self { keys })
    }

    pub fn lookup(&self, key: &str, shift: bool) -> Option<char> {
        self.keys.get(&key.to_ascii_lowercase()).map(|&(p, s)| if shift { s } else { p })
    }
}

// --------------------------------------------------------------- storage ---

/// A filesystem the box mounts, by its kernel name.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StorageFs {
    /// Kernel filesystem name, as passed to mount(2): vfat, exfat, ntfs3, ext4.
    #[serde(rename = "type")]
    pub fstype: String,
    /// Shown to the user, e.g. "FAT32".
    pub name: String,
    /// Filesystem-specific mount data, e.g. "utf8=1".
    #[serde(default)]
    pub options: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoragePolicy {
    /// Directory (on a tmpfs) under which drives are mounted, one per device.
    pub mount_root: PathBuf,
    /// Mount drives read-only. nosuid, nodev and noexec are always set.
    pub read_only: bool,
    /// Filesystem labels that belong to the system wherever they are found.
    pub system_labels: Vec<String>,
    pub filesystem: Vec<StorageFs>,
}

/// Filesystems devd knows how to mount.
pub const KNOWN_FILESYSTEMS: [&str; 4] = ["vfat", "exfat", "ntfs3", "ext4"];

impl StoragePolicy {
    pub fn load() -> Result<Self> {
        Self::load_from(&policy_dir().join("storage.toml"))
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        let p: Self = load(path)?;
        p.validate(path)?;
        Ok(p)
    }

    fn validate(&self, path: &Path) -> Result<()> {
        if !self.mount_root.is_absolute() {
            return Err(invalid(path, "mount_root must be an absolute path"));
        }
        for f in &self.filesystem {
            if !KNOWN_FILESYSTEMS.contains(&f.fstype.as_str()) {
                return Err(invalid(path, format!("unknown filesystem `{}`", f.fstype)));
            }
        }
        Ok(())
    }

    pub fn fs(&self, fstype: &str) -> Option<&StorageFs> {
        self.filesystem.iter().find(|f| f.fstype == fstype)
    }
}

// --------------------------------------------------------------- keymaps ---

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepeatPolicy {
    pub delay_ms: u32,
    pub rate_hz: u32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawKeymap {
    keys: HashMap<String, String>,
    repeat: Option<RepeatPolicy>,
}

/// A mapping from physical key names to actions.
#[derive(Debug, Clone, PartialEq)]
pub struct Keymap {
    pub keys: HashMap<String, Action>,
    pub repeat: Option<RepeatPolicy>,
}

impl Keymap {
    /// Load `policy/keymaps/<name>.toml`.
    pub fn load(name: &str) -> Result<Self> {
        Self::load_from(&policy_dir().join("keymaps").join(format!("{name}.toml")))
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| PolicyError { file: path.into(), message: e.to_string() })?;
        Self::parse(path, &text)
    }

    pub fn parse(path: &Path, text: &str) -> Result<Self> {
        let raw: RawKeymap = parse(path, text)?;
        let mut keys = HashMap::new();
        for (k, v) in raw.keys {
            let action = Action::from_name(&v)
                .ok_or_else(|| invalid(path, format!("`{k}` maps to unknown action `{v}`")))?;
            keys.insert(k.to_ascii_lowercase(), action);
        }
        if let Some(r) = &raw.repeat {
            if r.rate_hz == 0 || r.rate_hz > 30 {
                return Err(invalid(path, "repeat.rate_hz must be 1..=30"));
            }
        }
        Ok(Self { keys, repeat: raw.repeat })
    }

    pub fn lookup(&self, key: &str) -> Option<Action> {
        self.keys.get(&key.to_ascii_lowercase()).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo_policy() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../policy")
    }

    #[test]
    fn volume_is_even_in_decibels() {
        let v = AudioPolicy::load_from(&repo_policy().join("audio-formats.toml")).unwrap().volume;
        let db = |p| 20.0 * v.gain(p).log10();
        assert_eq!(v.gain(100), 1.0);
        assert_eq!(v.gain(0), 0.0);
        assert!((db(1) + v.range_db).abs() < 0.01);
        // Every step is the same number of dB.
        let step = db(55) - db(50);
        assert!((db(95) - db(90) - step).abs() < 0.01 && (db(10) - db(5) - step).abs() < 0.01);
        assert_eq!(v.step(98, 1), 100);
        assert_eq!(v.step(3, -1), 0);
        assert_eq!(v.initial(tvos_ipc::OutputKind::Hdmi), 100);
    }

    #[test]
    fn shipped_policy_files_are_valid() {
        let dir = repo_policy();
        DisplayPolicy::load_from(&dir.join("display-modes.toml")).unwrap();
        AudioPolicy::load_from(&dir.join("audio-formats.toml")).unwrap();
        let display = DisplayPolicy::load_from(&dir.join("display-modes.toml")).unwrap();
        // An external TV or monitor beats a laptop's own panel.
        assert!(display.output_rank("HDMI-A") < display.output_rank("eDP"));
        assert!(display.output_rank("DP") < display.output_rank("eDP"));
        assert_eq!(display.output_rank("Virtual"), None, "the VM output is only in the QEMU board's policy");
        let storage = StoragePolicy::load_from(&dir.join("storage.toml")).unwrap();
        assert!(storage.read_only && storage.fs("vfat").is_some());
        let evdev = Keymap::load_from(&dir.join("keymaps/evdev.toml")).unwrap();
        assert_eq!(evdev.lookup("KEY_UP"), Some(Action::Up));
        assert!(evdev.repeat.is_some());
        let text = TextMap::load_from(&dir.join("keymaps/text.toml")).unwrap();
        assert_eq!(text.lookup("KEY_A", false), Some('a'));
        assert_eq!(text.lookup("KEY_2", true), Some('@'));
        let cec = Keymap::load_from(&dir.join("keymaps/cec.toml")).unwrap();
        assert_eq!(cec.lookup("0D"), Some(Action::Back));
        let qemu = DisplayPolicy::load_from(
            &dir.join("../external/board/qemu/rootfs-overlay/etc/tvos/policy/display-modes.toml"),
        )
        .unwrap();
        assert_eq!(qemu.ui[0].height, 1080);
        assert_eq!(qemu.output_rank("Virtual"), Some(0));
    }

    #[test]
    fn unknown_action_is_rejected() {
        let err = Keymap::parse(Path::new("x.toml"), "[keys]\nKEY_A = \"teleport\"\n").unwrap_err();
        assert!(err.message.contains("teleport"));
    }

    #[test]
    fn display_policy_rejects_empty_ui() {
        let text = "outputs = [\"HDMI-A\"]\nkeep_firmware_mode = true\nrenderer = \"gpu\"\nui = []\nplayback = []\n[refresh_matching]\ntolerance_hz = 0.01\nallow_multiples = true\nlinger_secs = 1\nvrr = false\n";
        assert!(DisplayPolicy::parse(Path::new("d.toml"), text).is_err());
    }
}
