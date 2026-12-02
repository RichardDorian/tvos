//! Settings > Diagnostics: what the connected display and audio devices
//! report about themselves (EDID, ELD, USB and codec descriptors), and what
//! the box does with it. Values only, as the devices state them.

use crate::app::{DisplayState, UiRenderer};
use tvos_display::edid::{Edid, VrrSource};
use tvos_display::Mode;
use tvos_ipc::{AudioOutput, AudioStatus};

/// One line of the page. `header` starts a section.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Line {
    pub header: String,
    pub label: String,
    pub value: String,
    pub description: String,
    /// 0 normal, 2 warning (matches the settings rows' tones).
    pub tone: i32,
}

fn line(label: &str, value: impl Into<String>) -> Line {
    Line { label: label.into(), value: value.into(), ..Default::default() }
}

fn yes_no(b: bool) -> &'static str {
    if b {
        "Yes"
    } else {
        "No"
    }
}

/// "32, 44.1, 48 kHz".
pub fn rates_label(rates: &[u32]) -> String {
    if rates.is_empty() {
        return String::new();
    }
    let k: Vec<String> = rates.iter().map(|&r| format!("{}", r as f64 / 1000.0)).collect();
    format!("{} kHz", k.join(", "))
}

/// "16, 20, 24-bit".
fn bits_label(bits: &[u32]) -> String {
    if bits.is_empty() {
        return String::new();
    }
    let b: Vec<String> = bits.iter().map(u32::to_string).collect();
    format!("{}-bit", b.join(", "))
}

fn join(parts: &[String]) -> String {
    parts.iter().filter(|p| !p.is_empty()).cloned().collect::<Vec<_>>().join(" · ")
}

/// Every resolution the TV offers with its refresh rates, largest first.
pub fn modes_by_size(offered: &[Mode]) -> Vec<((u32, u32), Vec<Mode>)> {
    let mut out: Vec<((u32, u32), Vec<Mode>)> = Vec::new();
    for m in offered {
        match out.iter_mut().find(|(s, _)| *s == m.size()) {
            Some((_, v)) => v.push(*m),
            None => out.push((m.size(), vec![*m])),
        }
    }
    out.sort_by(|a, b| (b.0 .0 * b.0 .1).cmp(&(a.0 .0 * a.0 .1)).then(b.0 .0.cmp(&a.0 .0)));
    for (_, v) in &mut out {
        v.sort_by(|a, b| b.refresh.total_cmp(&a.refresh));
        v.dedup_by(|a, b| (a.refresh - b.refresh).abs() < 0.001);
    }
    out
}

pub fn display_lines(d: Option<&DisplayState>) -> Vec<Line> {
    let Some(d) = d else {
        let mut l = line("Display", "None");
        l.header = "DISPLAY".into();
        l.description = "TV OS doesn't own a display in this mode.".into();
        return vec![l];
    };
    let e = d.edid.as_ref();
    let mut out = Vec::new();
    let name = d.tv_name.clone().unwrap_or_else(|| d.connector.clone());
    let mut l = line("Connection", join(&[d.connector.clone(), e.and_then(|e| e.interface).unwrap_or("").to_string()]));
    l.header = format!("DISPLAY · {name}");
    l.description = if d.driver.is_empty() { String::new() } else { format!("GPU driver: {}", d.driver) };
    out.push(l);
    if let Some(e) = e {
        out.extend(identity_lines(e));
    } else {
        out.push(line("EDID", "None"));
    }

    // What runs now.
    out.push(line("Native resolution", d.native.map(|(w, h)| format!("{w} × {h}")).unwrap_or_else(|| "Unknown".into())));
    out.push(line("Current mode", format!("{} × {} · {}", d.mode.width, d.mode.height, d.mode.rate_label())));
    if d.ui_mode != d.mode {
        out.push(line("Menus", format!("{} × {} · {}", d.ui_mode.width, d.ui_mode.height, d.ui_mode.rate_label())));
    }
    out.push(renderer_line(&d.ui_renderer));
    let mut l = line("Output signal", "8-bit RGB · SDR");
    l.description = match d.max_bpc {
        Some((_, max)) => format!("The driver allows up to {max} bits per colour on this output."),
        None => "The driver has no bit depth setting for this output.".into(),
    };
    out.push(l);

    if let Some(e) = e {
        out.extend(signal_lines(e, d));
    }

    // Every mode, one line per resolution.
    for (i, ((w, h), modes)) in modes_by_size(&d.offered).into_iter().enumerate() {
        let rates: Vec<String> = modes.iter().map(|m| m.rate_label().trim_end_matches(" Hz").to_string()).collect();
        let mut l = line(&format!("{w} × {h}"), format!("{} rates", modes.len()));
        if modes.len() == 1 {
            l.value = "1 rate".into();
        }
        l.description = format!("{} Hz", rates.join(", "));
        if d.native == Some((w, h)) {
            l.label.push_str(" (native)");
        }
        if i == 0 {
            l.header = format!("RESOLUTIONS · {} MODES", d.offered.len());
        }
        out.push(l);
    }

    if let Some(cta) = e.and_then(|e| e.cta.as_ref()) {
        if !cta.audio.is_empty() || !cta.speakers.is_empty() {
            for (i, a) in cta.audio.iter().enumerate() {
                let mut l = line(a.format, format!("{} ch", a.channels));
                if a.atmos {
                    l.value = format!("{} ch · Atmos", a.channels);
                }
                let kbps = a.max_kbps.map(|k| format!("up to {k} kbit/s")).unwrap_or_default();
                let bits: Vec<u32> = a.bits.iter().map(|&b| b as u32).collect();
                l.description = join(&[rates_label(&a.rates), bits_label(&bits), kbps]);
                if i == 0 {
                    l.header = "TV SOUND (EDID)".into();
                }
                out.push(l);
            }
            if !cta.speakers.is_empty() {
                let mut l = line("Speakers", cta.speakers.join(" "));
                if cta.audio.is_empty() {
                    l.header = "TV SOUND (EDID)".into();
                }
                out.push(l);
            }
        }
    }
    out
}

/// Whether Slint draws the UI with the GPU or the CPU.
fn renderer_line(r: &UiRenderer) -> Line {
    match r {
        UiRenderer::Gpu(gl) => {
            let mut l = line("UI rendering", "GPU");
            l.description = format!("Slint's FemtoVG renderer, OpenGL ES on {gl}.");
            l
        }
        UiRenderer::Cpu(why) => {
            let mut l = line("UI rendering", "CPU");
            l.description = match why {
                Some(why) => format!("Slint's software renderer: the GPU can't ({why})."),
                None => "Slint's software renderer, as display-modes.toml says.".into(),
            };
            l
        }
    }
}

/// Who the TV is.
fn identity_lines(e: &Edid) -> Vec<Line> {
    let mut out = Vec::new();
    out.push(line("Manufacturer", format!("{} · product {:04X}", e.manufacturer, e.product_code)));
    if let Some(s) = &e.serial {
        out.push(line("Serial number", s.clone()));
    }
    let made = match (e.year, e.week, e.model_year) {
        (Some(y), _, true) => format!("Model year {y}"),
        (Some(y), Some(w), _) => format!("Week {w} of {y}"),
        (Some(y), None, _) => y.to_string(),
        _ => String::new(),
    };
    if !made.is_empty() {
        out.push(line("Manufactured", made));
    }
    if let Some((w, h)) = e.size_cm {
        let inches = ((w as f64).hypot(h as f64) / 2.54).round();
        out.push(line("Screen size", format!("{w} × {h} cm · {inches}″")));
    }
    let cta = e.cta.as_ref().map(|c| format!("CTA-861 rev {}", c.revision)).unwrap_or_default();
    out.push(line("EDID", join(&[format!("{}.{}", e.version.0, e.version.1), cta])));
    out
}

/// What signals the TV takes, and what the box can send.
fn signal_lines(e: &Edid, d: &DisplayState) -> Vec<Line> {
    let mut out = Vec::new();
    let h = &e.hdr;
    let mut formats = Vec::new();
    if h.pq {
        formats.push("HDR10".to_string());
    }
    if h.hdr10_plus {
        formats.push("HDR10+".into());
    }
    if h.dolby_vision {
        formats.push("Dolby Vision".into());
    }
    if h.hlg {
        formats.push("HLG".into());
    }
    let mut l = line("HDR", if formats.is_empty() { "None".into() } else { formats.join(" · ") });
    l.header = "SIGNAL".into();
    let lum = |v: Option<f32>, what: &str| v.map(|v| format!("{what} {} cd/m²", if v < 10.0 { format!("{v:.2}") } else { format!("{v:.0}") }));
    let lums: Vec<String> =
        [lum(h.max_luminance, "max"), lum(h.max_frame_avg, "frame average"), lum(h.min_luminance, "min")].into_iter().flatten().collect();
    let mut desc = Vec::new();
    if !lums.is_empty() {
        desc.push(format!("Luminance: {}.", lums.join(", ")));
    }
    desc.push(
        if d.hdr_metadata {
            "The driver can send HDR metadata: HDR video switches the TV to HDR (HDR set to Auto)."
        } else {
            "The driver can't send HDR metadata on this output."
        }
        .into(),
    );
    l.description = desc.join(" ");
    out.push(l);

    // Bit depths: 8 always, plus deep colour; EDID 1.4 states the panel's.
    let mut depths = vec![8u32];
    let cta = e.cta.as_ref();
    if let Some(hdmi) = cta.and_then(|c| c.hdmi.as_ref()) {
        depths.extend(hdmi.deep_color.iter().map(|&b| b as u32 / 3));
    }
    if let Some(b) = e.bits_per_color {
        depths.push(b as u32);
    }
    depths.sort_unstable();
    depths.dedup();
    let mut l = line("Bit depth", bits_label(&depths));
    let mut notes = Vec::new();
    if let Some(hdmi) = cta.and_then(|c| c.hdmi.as_ref()) {
        if !hdmi.deep_color.is_empty() {
            notes.push(if hdmi.deep_color_444 { "Deep colour in RGB and YCbCr 4:4:4." } else { "Deep colour in RGB." }.to_string());
        }
    }
    if let Some(hf) = cta.and_then(|c| c.hdmi_forum.as_ref()) {
        if !hf.deep_color_420.is_empty() {
            let b: Vec<u32> = hf.deep_color_420.iter().map(|&b| b as u32 / 3).collect();
            notes.push(format!("YCbCr 4:2:0: {}.", bits_label(&b)));
        }
    }
    l.description = notes.join(" ");
    out.push(l);

    if let Some(c) = cta {
        let mut f = vec!["RGB"];
        if c.ycbcr444 {
            f.push("YCbCr 4:4:4");
        }
        if c.ycbcr422 {
            f.push("YCbCr 4:2:2");
        }
        if c.ycbcr420 {
            f.push("YCbCr 4:2:0");
        }
        out.push(line("Colour formats", f.join(" · ")));
        let gamut = if c.colorimetry.is_empty() { "BT.709".to_string() } else { format!("BT.709 · {}", c.colorimetry.join(" · ")) };
        out.push(line("Colorimetry", gamut));
    }

    // Variable refresh rate: the TV's range, and whether the GPU can use it.
    let mut l = line(
        "VRR",
        match e.vrr {
            Some(v) => {
                let src = match v.source {
                    VrrSource::HdmiForum => "HDMI 2.1",
                    VrrSource::FreeSync => "FreeSync",
                };
                match v.max_hz {
                    Some(max) => format!("{}–{max} Hz · {src}", v.min_hz),
                    // HDMI VRRmax 0: up to the refresh rate of the mode in use.
                    None => format!("From {} Hz · {src}", v.min_hz),
                }
            }
            None => "None".into(),
        },
    );
    if e.vrr.is_some() {
        l.description =
            if d.vrr_capable { "The GPU driver can drive VRR on this output." } else { "The GPU driver can't drive VRR on this output." }
                .into();
        if !d.vrr_capable {
            l.tone = 2;
        }
    }
    out.push(l);
    if let Some((min, max)) = e.range_limits {
        out.push(line("Refresh range", format!("{min}–{max} Hz")));
    }

    if let Some(c) = cta {
        if c.hdmi.is_some() || c.hdmi_forum.is_some() {
            let version = if c.hdmi_forum.is_some() { "HDMI 2.x" } else { "HDMI 1.x" };
            let tmds = c
                .hdmi_forum
                .as_ref()
                .and_then(|h| h.max_tmds_mhz)
                .or(c.hdmi.as_ref().and_then(|h| h.max_tmds_mhz))
                .map(|m| format!("TMDS {m} MHz"))
                .unwrap_or_default();
            let frl = c
                .hdmi_forum
                .as_ref()
                .and_then(|h| h.max_frl)
                .map(|(lanes, gbps)| format!("FRL {lanes} × {gbps} Gbit/s"))
                .unwrap_or_default();
            out.push(line("HDMI", join(&[version.into(), tmds, frl])));
            if let Some(hf) = &c.hdmi_forum {
                out.push(line("Auto low-latency mode", yes_no(hf.allm)));
            }
            if let Some(h) = &c.hdmi {
                let a = h.physical_address;
                out.push(line("CEC physical address", format!("{}.{}.{}.{}", a[0], a[1], a[2], a[3])));
            }
        }
        out.push(line("Underscans by default", yes_no(c.underscan)));
    }
    out
}

pub fn audio_lines(status: Option<&AudioStatus>) -> Vec<Line> {
    let Some(st) = status else {
        let mut l = line("Audio", "Service not running");
        l.header = "AUDIO".into();
        l.tone = 2;
        return vec![l];
    };
    if st.outputs.is_empty() {
        let mut l = line("Audio devices", "None");
        l.header = "AUDIO".into();
        return vec![l];
    }
    let mut out = Vec::new();
    for o in &st.outputs {
        out.extend(device_lines(o, st.active.as_deref() == Some(o.id.as_str())));
    }
    out
}

fn device_lines(o: &AudioOutput, active: bool) -> Vec<Line> {
    let d = &o.details;
    let mut out = Vec::new();
    let connection = if d.connection.is_empty() { crate::labels::output_kind(o.kind).to_string() } else { d.connection.clone() };
    let mut l = line("Connection", join(&[connection, o.pcm.clone().unwrap_or_default()]));
    l.header = format!("AUDIO · {}", o.name);
    l.description = join(&[d.card.clone(), d.chip.clone().unwrap_or_default()]);
    out.push(l);
    out.push(line(
        "State",
        match (active, o.connected) {
            (true, _) => "In use",
            (false, true) => "Connected",
            (false, false) => "Not connected",
        },
    ));
    for f in &d.formats {
        let mut l = line(&f.name, format!("{} ch", f.channels));
        l.description = join(&[rates_label(&f.rates), bits_label(&f.bits), f.max_kbps.map(|k| format!("up to {k} kbit/s")).unwrap_or_default()]);
        out.push(l);
    }
    if !d.sample_formats.is_empty() {
        out.push(line("Sample formats", d.sample_formats.join(", ")));
    }
    if !d.speakers.is_empty() {
        out.push(line("Speakers", d.speakers.join(" ")));
    }
    if let Some(ms) = d.latency_ms {
        out.push(line("Reported latency", format!("{ms} ms")));
    }
    let supported: Vec<&str> = o.supported_passthrough.iter().map(|f| crate::labels::passthrough_short(f)).collect();
    let mut l = line("Passthrough", if supported.is_empty() { "None".into() } else { supported.join(" · ") });
    if !supported.is_empty() {
        let on: Vec<&str> = o.passthrough.iter().map(|f| crate::labels::passthrough_short(f)).collect();
        l.description = if on.is_empty() { "Off with this device's settings.".into() } else { format!("On with this device's settings: {}.", on.join(", ")) };
    }
    out.push(l);
    out.push(line("PCM channels", format!("{} (device) · {} with its settings", o.device_max_channels, o.max_pcm_channels)));
    out.push(line("Lip-sync delay", if o.delay_ms == 0 { "0 ms".into() } else { format!("{:+} ms", o.delay_ms) }));
    out
}

pub fn bt_lines(status: Option<&tvos_ipc::BtStatus>) -> Vec<Line> {
    let first = |mut l: Line| {
        l.header = "BLUETOOTH".into();
        l
    };
    let Some(st) = status else {
        let mut l = first(line("Bluetooth", "Service not running"));
        l.tone = 2;
        return vec![l];
    };
    let Some(a) = &st.adapter else { return vec![first(line("Adapter", "None"))] };
    let mut out = vec![first(line("Adapter", join(&[a.name.clone(), a.address.clone()])))];
    out.push(line("Powered", yes_no(a.powered)));
    for d in &st.devices {
        let state = match (d.paired, d.connected) {
            (_, true) => "Connected",
            (true, false) => "Paired",
            (false, false) => "Found",
        };
        let mut l = line(&d.name, state);
        l.description = join(&[
            d.address.clone(),
            format!("{:?}", d.kind),
            if d.audio { "A2DP sink".into() } else { String::new() },
            d.battery.map(|b| format!("battery {b}%")).unwrap_or_default(),
            d.rssi.map(|r| format!("{r} dBm")).unwrap_or_default(),
        ]);
        out.push(l);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes_grouped_by_resolution_largest_first() {
        let m = |w, h, r| Mode::new(w, h, r);
        let g = modes_by_size(&[m(1280, 720, 60.0), m(1920, 1080, 50.0), m(1920, 1080, 120.0), m(1920, 1080, 60.0), m(640, 480, 60.0)]);
        let sizes: Vec<_> = g.iter().map(|(s, v)| (*s, v.len())).collect();
        assert_eq!(sizes, vec![((1920, 1080), 3), ((1280, 720), 1), ((640, 480), 1)]);
        assert_eq!(g[0].1[0].refresh, 120.0, "fastest first");
    }

    #[test]
    fn rates_and_bits() {
        assert_eq!(rates_label(&[32000, 44100, 48000]), "32, 44.1, 48 kHz");
        assert_eq!(bits_label(&[16, 20, 24]), "16, 20, 24-bit");
    }

    #[test]
    fn simulated_tv_page() {
        let e = tvos_display::edid::parse(include_bytes!("../../../../external/board/qemu/firmware/edid/tvos-tv.bin")).unwrap();
        let d = DisplayState {
            connector: "Virtual-1".into(),
            tv_name: e.name.clone(),
            mode: Mode::new(1920, 1080, 60.0),
            ui_mode: Mode::new(1920, 1080, 60.0),
            auto_mode: Mode::new(1920, 1080, 60.0),
            offered: vec![Mode::new(1920, 1080, 60.0), Mode::new(1920, 1080, 50.0)],
            native: Some((1920, 1080)),
            hdr_pq: true,
            hdr_hlg: true,
            tv_vrr: Some((48.0, 60.0)),
            vrr_capable: false,
            video_planes: false,
            edid: Some(e),
            driver: "virtio_gpu".into(),
            max_bpc: None,
            hdr_metadata: false,
            ui_renderer: UiRenderer::Cpu(Some("no render node".into())),
        };
        let lines = display_lines(Some(&d));
        let get = |label: &str| lines.iter().find(|l| l.label == label).map(|l| l.value.clone()).unwrap_or_default();
        assert_eq!(get("HDR"), "HDR10 · HDR10+ · HLG");
        assert_eq!(get("Bit depth"), "8, 10, 12-bit");
        assert_eq!(get("Colour formats"), "RGB · YCbCr 4:4:4 · YCbCr 4:2:2");
        assert_eq!(get("VRR"), "From 48 Hz · HDMI 2.1");
        assert_eq!(get("HDMI"), "HDMI 2.x · TMDS 600 MHz");
        assert_eq!(get("E-AC-3"), "8 ch · Atmos");
        assert_eq!(get("1920 × 1080 (native)"), "2 rates");
        assert_eq!(lines[0].header, "DISPLAY · TVOS Test TV");
        let r = lines.iter().find(|l| l.label == "UI rendering").unwrap();
        assert_eq!((r.value.as_str(), r.description.as_str()), ("CPU", "Slint's software renderer: the GPU can't (no render node)."));
        assert_eq!(renderer_line(&UiRenderer::Gpu("virgl".into())).value, "GPU");
    }
}
