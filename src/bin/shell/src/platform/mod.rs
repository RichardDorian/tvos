pub mod gpu;
pub mod headless;
pub mod kms;
pub mod video;

use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor, TargetPixel};
use slint::platform::WindowAdapter;
use std::rc::Rc;

/// XRGB8888 as the scanout buffer stores it (little endian u32).
#[repr(transparent)]
#[derive(Clone, Copy, Default)]
pub struct Xrgb(pub u32);

/// The window the UI is drawn in, by the CPU or by the GPU (decision 0018).
#[derive(Clone)]
pub enum UiWindow {
    Cpu(Rc<MinimalSoftwareWindow>),
    Gpu(Rc<gpu::GpuWindow>),
}

impl UiWindow {
    pub fn adapter(&self) -> Rc<dyn WindowAdapter> {
        match self {
            Self::Cpu(w) => w.clone(),
            Self::Gpu(w) => w.clone(),
        }
    }

    pub fn window(&self) -> &slint::Window {
        match self {
            Self::Cpu(w) => w.window(),
            Self::Gpu(w) => w.window(),
        }
    }

    /// For Settings > Diagnostics; `why_cpu`: why the GPU isn't drawing.
    pub fn renderer(&self, why_cpu: Option<String>) -> crate::app::UiRenderer {
        match self {
            Self::Cpu(_) => crate::app::UiRenderer::Cpu(why_cpu),
            Self::Gpu(w) => crate::app::UiRenderer::Gpu(w.gl.renderer.clone()),
        }
    }

    /// "CPU", or "GPU (<OpenGL renderer>)", for the logs.
    pub fn describe(&self) -> String {
        match self {
            Self::Cpu(_) => "CPU".into(),
            Self::Gpu(w) => format!("GPU ({})", w.gl.renderer),
        }
    }
}

/// A premultiplied colour ready to go over many pixels: red and blue in
/// one word (`0x00RR00BB`), green alone, and what is left of the pixel
/// under it (255 - alpha).
#[derive(Clone, Copy)]
struct Over {
    rb: u32,
    g: u32,
    keep: u32,
}

impl Over {
    #[inline]
    fn new(c: PremultipliedRgbaColor) -> Self {
        Self { rb: (c.red as u32) << 16 | c.blue as u32, g: c.green as u32, keep: 255 - c.alpha as u32 }
    }

    /// `px * keep / 255 + colour` per channel (rounded, saturated): red and
    /// blue are computed together in their 16-bit lanes.
    #[inline]
    fn apply(self, px: u32) -> u32 {
        // round(v / 255) for v <= 255 * 255: (v + 128 + ((v + 128) >> 8)) >> 8.
        let rb = (px & 0x00ff_00ff) * self.keep + 0x0080_0080;
        let rb = ((rb + ((rb >> 8) & 0x00ff_00ff)) >> 8) & 0x00ff_00ff;
        let g = ((px >> 8) & 0xff) * self.keep + 0x80;
        let g = (g + (g >> 8)) >> 8;
        // Each lane is at most 510: a carry into bit 8 saturates it to 255.
        let rb = rb + self.rb;
        let rb = (rb | ((rb & 0x0100_0100) - ((rb & 0x0100_0100) >> 8))) & 0x00ff_00ff;
        let g = (g + self.g).min(255);
        rb | g << 8
    }
}

impl TargetPixel for Xrgb {
    #[inline]
    fn blend(&mut self, c: PremultipliedRgbaColor) {
        match c.alpha {
            0 if c.red | c.green | c.blue == 0 => {}
            255 => *self = Self::from_rgb(c.red, c.green, c.blue),
            _ => self.0 = Over::new(c).apply(self.0),
        }
    }

    /// The colour's terms once for the whole run of pixels.
    fn blend_slice(slice: &mut [Self], c: PremultipliedRgbaColor) {
        match c.alpha {
            0 if c.red | c.green | c.blue == 0 => {}
            255 => slice.fill(Self::from_rgb(c.red, c.green, c.blue)),
            _ => {
                let over = Over::new(c);
                for p in slice {
                    p.0 = over.apply(p.0);
                }
            }
        }
    }

    #[inline]
    fn from_rgb(r: u8, g: u8, b: u8) -> Self {
        Xrgb(((r as u32) << 16) | ((g as u32) << 8) | b as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The blend as written per channel: `under * (255 - alpha) / 255 + colour`.
    fn exact(px: u32, c: PremultipliedRgbaColor) -> u32 {
        let a = 255 - c.alpha as u32;
        let ch = |shift: u32, add: u8| -> u32 { (((px >> shift) & 0xff) * a / 255 + add as u32).min(255) };
        (ch(16, c.red) << 16) | (ch(8, c.green) << 8) | ch(0, c.blue)
    }

    fn close(a: u32, b: u32) -> bool {
        (0..3).all(|i| (((a >> (i * 8)) & 0xff) as i32 - ((b >> (i * 8)) & 0xff) as i32).abs() <= 1)
    }

    #[test]
    fn fast_blend_matches_the_per_channel_formula() {
        // Every alpha, a spread of premultiplied colours and of pixels under them.
        let mut seed = 0x1234_5678u32;
        let mut rand = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        for alpha in 0..=255u32 {
            for _ in 0..400 {
                let r = rand();
                let pre = |v: u32| ((v & 0xff) * alpha / 255) as u8;
                let c = PremultipliedRgbaColor { red: pre(r), green: pre(r >> 8), blue: pre(r >> 16), alpha: alpha as u8 };
                let px = rand() & 0x00ff_ffff;
                let mut one = Xrgb(px);
                one.blend(c);
                assert!(close(one.0, exact(px, c)), "blend {px:06x} under {c:?}: {:06x} vs {:06x}", one.0, exact(px, c));
                let mut run = [Xrgb(px), Xrgb(px ^ 0x00ff_ffff), Xrgb(0), Xrgb(0x00ff_ffff)];
                Xrgb::blend_slice(&mut run, c);
                for (p, under) in run.iter().zip([px, px ^ 0x00ff_ffff, 0, 0x00ff_ffff]) {
                    assert!(close(p.0, exact(under, c)), "slice {under:06x} under {c:?}");
                }
            }
        }
        // Extremes: clear changes nothing, opaque replaces, white over white stays white.
        let mut p = Xrgb(0x00ab_cdef);
        p.blend(PremultipliedRgbaColor { red: 0, green: 0, blue: 0, alpha: 0 });
        assert_eq!(p.0, 0x00ab_cdef);
        p.blend(PremultipliedRgbaColor { red: 1, green: 2, blue: 3, alpha: 255 });
        assert_eq!(p.0, 0x0001_0203);
        let mut w = Xrgb(0x00ff_ffff);
        w.blend(PremultipliedRgbaColor { red: 200, green: 200, blue: 200, alpha: 200 });
        assert_eq!(w.0, 0x00ff_ffff);
        // A colour brighter than its alpha (additive) saturates per channel.
        let mut s = Xrgb(0x00ff_80ff);
        s.blend(PremultipliedRgbaColor { red: 255, green: 255, blue: 0, alpha: 10 });
        assert_eq!(s.0, 0x00ff_fff5);
    }
}
