//! The UI drawn by the GPU (decision 0018).
//!
//! Slint's FemtoVG renderer draws with OpenGL ES. We give it a context of
//! our own: EGL on GBM, on the render node of the card the display uses.
//! Each frame is drawn into a buffer of a GBM surface, which the display
//! imports (its DMA-BUF) and flips to as it is ([`Gl::present`]): the CPU
//! touches no pixel. The display stays ours (modes, HDR, planes, pacing).
//!
//! Where the frame must reach the CPU (the UI over video, which the CPU
//! composes; an HDR signal, which the UI is converted into), the frame is
//! drawn, then read back ([`Gl::read_frame`]) instead of shown; only the
//! rows that changed are handed on.
//!
//! libEGL and libgbm are opened at run time, not linked: a box without
//! Mesa still starts, with the CPU drawing ([`Gl::open`] says why).

use slint::platform::femtovg_renderer::{FemtoVGRenderer, OpenGLInterface};
use slint::platform::software_renderer::PremultipliedRgbaColor;
use slint::platform::{Renderer, WindowAdapter};
use slint::{PhysicalSize, PlatformError, Window};
use std::cell::{Cell, RefCell};
use std::ffi::{c_char, c_int, c_void, CStr};
use std::io;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;
use std::rc::{Rc, Weak};
use tvos_display::kms::{Dmabuf, KmsDisplay, VideoFb};

type Error = Box<dyn std::error::Error + Send + Sync>;

// --------------------------------------------------------------- EGL, GBM ---

type EglDisplay = *mut c_void;
type EglConfig = *mut c_void;
type EglContext = *mut c_void;
type EglSurface = *mut c_void;
type EglInt = i32;

const EGL_NONE: EglInt = 0x3038;
const EGL_ALPHA_SIZE: EglInt = 0x3021;
const EGL_BLUE_SIZE: EglInt = 0x3022;
const EGL_GREEN_SIZE: EglInt = 0x3023;
const EGL_RED_SIZE: EglInt = 0x3024;
const EGL_SURFACE_TYPE: EglInt = 0x3033;
const EGL_WINDOW_BIT: EglInt = 0x0004;
const EGL_RENDERABLE_TYPE: EglInt = 0x3040;
const EGL_OPENGL_ES2_BIT: EglInt = 0x0004;
const EGL_NATIVE_VISUAL_ID: EglInt = 0x302E;
const EGL_CONTEXT_CLIENT_VERSION: EglInt = 0x3098;
const EGL_OPENGL_ES_API: u32 = 0x30A0;
const EGL_PLATFORM_GBM_KHR: u32 = 0x31D7;

const GL_VENDOR: u32 = 0x1F00;
const GL_RENDERER: u32 = 0x1F01;
const GL_VERSION: u32 = 0x1F02;
const GL_RGBA: u32 = 0x1908;
const GL_UNSIGNED_BYTE: u32 = 0x1401;
const GL_PACK_ALIGNMENT: u32 = 0x0D05;

const GBM_FORMAT_ARGB8888: u32 = u32::from_le_bytes(*b"AR24");
/// The same memory as the primary plane sees it: alpha ignored.
const DRM_FORMAT_XRGB8888: u32 = u32::from_le_bytes(*b"XR24");
const GBM_BO_USE_SCANOUT: u32 = 1;
const GBM_BO_USE_RENDERING: u32 = 4;
/// DRM_FORMAT_MOD_INVALID: the buffer's layout is implicit.
const MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

/// OpenGL implementations that run on the CPU: never better than Slint's
/// own software renderer, which redraws only what changed.
const SOFTWARE_GL: [&str; 4] = ["llvmpipe", "softpipe", "Software Rasterizer", "swrast"];

macro_rules! functions {
    ($name:ident, $soname:literal, { $(fn $f:ident($($a:ty),*) $(-> $r:ty)?;)* }) => {
        #[allow(non_snake_case)]
        struct $name {
            $($f: unsafe extern "C" fn($($a),*) $(-> $r)?,)*
            _lib: libloading::Library,
        }
        impl $name {
            fn open() -> Result<Self, String> {
                let lib = unsafe { libloading::Library::new($soname) }.map_err(|e| format!("{}: {e}", $soname))?;
                Ok(Self {
                    $($f: unsafe {
                        *lib.get::<unsafe extern "C" fn($($a),*) $(-> $r)?>(concat!(stringify!($f), "\0").as_bytes())
                            .map_err(|e| format!("{}: {e}", $soname))?
                    },)*
                    _lib: lib,
                })
            }
        }
    };
}

functions!(Egl, "libEGL.so.1", {
    fn eglGetProcAddress(*const c_char) -> *const c_void;
    fn eglGetDisplay(*mut c_void) -> EglDisplay;
    fn eglInitialize(EglDisplay, *mut EglInt, *mut EglInt) -> u32;
    fn eglTerminate(EglDisplay) -> u32;
    fn eglBindAPI(u32) -> u32;
    fn eglChooseConfig(EglDisplay, *const EglInt, *mut EglConfig, EglInt, *mut EglInt) -> u32;
    fn eglGetConfigAttrib(EglDisplay, EglConfig, EglInt, *mut EglInt) -> u32;
    fn eglCreateContext(EglDisplay, EglConfig, EglContext, *const EglInt) -> EglContext;
    fn eglDestroyContext(EglDisplay, EglContext) -> u32;
    fn eglCreateWindowSurface(EglDisplay, EglConfig, *mut c_void, *const EglInt) -> EglSurface;
    fn eglDestroySurface(EglDisplay, EglSurface) -> u32;
    fn eglMakeCurrent(EglDisplay, EglSurface, EglSurface, EglContext) -> u32;
    fn eglGetCurrentContext() -> EglContext;
    fn eglGetCurrentSurface(EglInt) -> EglSurface;
    fn eglSwapBuffers(EglDisplay, EglSurface) -> u32;
    fn eglGetError() -> EglInt;
});

functions!(Gbm, "libgbm.so.1", {
    fn gbm_create_device(c_int) -> *mut c_void;
    fn gbm_device_destroy(*mut c_void);
    fn gbm_surface_create(*mut c_void, u32, u32, u32, u32) -> *mut c_void;
    fn gbm_surface_destroy(*mut c_void);
    fn gbm_surface_lock_front_buffer(*mut c_void) -> *mut c_void;
    fn gbm_surface_release_buffer(*mut c_void, *mut c_void);
    fn gbm_bo_get_fd(*mut c_void) -> c_int;
    fn gbm_bo_get_width(*mut c_void) -> u32;
    fn gbm_bo_get_height(*mut c_void) -> u32;
    fn gbm_bo_get_modifier(*mut c_void) -> u64;
    fn gbm_bo_get_plane_count(*mut c_void) -> c_int;
    fn gbm_bo_get_stride_for_plane(*mut c_void, c_int) -> u32;
    fn gbm_bo_get_offset(*mut c_void, c_int) -> u32;
});

type GlGetString = unsafe extern "C" fn(u32) -> *const u8;
type GlReadPixels = unsafe extern "C" fn(i32, i32, i32, i32, u32, u32, *mut c_void);
type GlPixelStorei = unsafe extern "C" fn(u32, i32);

const EGL_DRAW: EglInt = 0x3059;

// ------------------------------------------------------------------ Gl -----

/// A GBM surface at the screen's size, its EGL surface, and the buffers
/// of it the display made framebuffers.
struct Surface {
    gbm: *mut c_void,
    egl: EglSurface,
    size: (u32, u32),
    /// Buffer objects (by address: a GBM surface reuses the same few) and
    /// their framebuffers.
    fbs: Vec<(usize, VideoFb)>,
    /// The buffer on screen, locked until another one replaces it.
    shown: Option<*mut c_void>,
}

/// The OpenGL ES context the FemtoVG renderer draws with.
pub struct Gl {
    egl: Egl,
    gbm: Gbm,
    /// The render node; GBM's device is made on it.
    _node: OwnedFd,
    device: *mut c_void,
    display: EglDisplay,
    config: EglConfig,
    context: EglContext,
    surface: RefCell<Option<Surface>>,
    /// Set by [`Self::read_frame`]: the frame drawn is read into it
    /// (RGBA, bottom row first) instead of being shown.
    readback: Cell<bool>,
    pixels: RefCell<Vec<u8>>,
    read_pixels: GlReadPixels,
    pixel_store: GlPixelStorei,
    /// "Mesa Intel(R) Graphics (MTL)", "virgl (...)": for the logs and Settings.
    pub renderer: String,
}

impl Gl {
    /// EGL on GBM on `node` (a render node), an OpenGL ES 2 context, and a
    /// surface of `size`. Fails (with why) if any of it is missing, or if
    /// the OpenGL found runs on the CPU.
    pub fn open(node: &Path, size: (u32, u32)) -> Result<Rc<Self>, String> {
        let egl = Egl::open()?;
        let gbm = Gbm::open()?;
        let file = std::fs::OpenOptions::new().read(true).write(true).open(node).map_err(|e| format!("{}: {e}", node.display()))?;
        let node_fd: OwnedFd = file.into();
        unsafe {
            let device = (gbm.gbm_create_device)(node_fd.as_raw_fd());
            if device.is_null() {
                return Err(format!("gbm_create_device failed on {}", node.display()));
            }
            // From here on, `Gl`'s Drop cleans up whatever was made.
            let mut gl = Gl {
                egl,
                gbm,
                _node: node_fd,
                device,
                display: std::ptr::null_mut(),
                config: std::ptr::null_mut(),
                context: std::ptr::null_mut(),
                surface: RefCell::new(None),
                readback: Cell::new(false),
                pixels: RefCell::new(Vec::new()),
                read_pixels: noop_read_pixels,
                pixel_store: noop_pixel_store,
                renderer: String::new(),
            };
            gl.init(size)?;
            Ok(Rc::new(gl))
        }
    }

    unsafe fn init(&mut self, size: (u32, u32)) -> Result<(), String> {
        let e = &self.egl;
        let platform_display: Option<unsafe extern "C" fn(u32, *mut c_void, *const isize) -> EglDisplay> = {
            let p = (e.eglGetProcAddress)(c"eglGetPlatformDisplayEXT".as_ptr());
            (!p.is_null()).then(|| std::mem::transmute::<*const c_void, _>(p))
        };
        self.display = match platform_display {
            Some(f) => f(EGL_PLATFORM_GBM_KHR, self.device, std::ptr::null()),
            None => (e.eglGetDisplay)(self.device),
        };
        if self.display.is_null() {
            return Err("no EGL display for GBM".into());
        }
        let (mut major, mut minor) = (0, 0);
        if (e.eglInitialize)(self.display, &mut major, &mut minor) == 0 {
            self.display = std::ptr::null_mut();
            return Err(format!("eglInitialize failed ({:#x})", (e.eglGetError)()));
        }
        if (e.eglBindAPI)(EGL_OPENGL_ES_API) == 0 {
            return Err("EGL has no OpenGL ES".into());
        }
        let attrs = [
            EGL_SURFACE_TYPE, EGL_WINDOW_BIT,
            EGL_RENDERABLE_TYPE, EGL_OPENGL_ES2_BIT,
            EGL_RED_SIZE, 8, EGL_GREEN_SIZE, 8, EGL_BLUE_SIZE, 8, EGL_ALPHA_SIZE, 8,
            EGL_NONE,
        ];
        let mut configs = [std::ptr::null_mut(); 64];
        let mut n = 0;
        if (e.eglChooseConfig)(self.display, attrs.as_ptr(), configs.as_mut_ptr(), configs.len() as EglInt, &mut n) == 0 || n == 0 {
            return Err("no EGL config with 8-bit RGBA".into());
        }
        // The one whose pixels are the GBM surface's format.
        self.config = configs[..n as usize]
            .iter()
            .copied()
            .find(|&c| {
                let mut v = 0;
                (e.eglGetConfigAttrib)(self.display, c, EGL_NATIVE_VISUAL_ID, &mut v) != 0 && v as u32 == GBM_FORMAT_ARGB8888
            })
            .ok_or("no EGL config for ARGB8888 GBM surfaces")?;
        let ctx_attrs = [EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE];
        self.context = (e.eglCreateContext)(self.display, self.config, std::ptr::null_mut(), ctx_attrs.as_ptr());
        if self.context.is_null() {
            return Err(format!("eglCreateContext failed ({:#x})", (e.eglGetError)()));
        }
        self.make_surface(size)?;
        self.make_current().map_err(|e| e.to_string())?;

        let get = |name: &CStr| (e.eglGetProcAddress)(name.as_ptr());
        let get_string = get(c"glGetString");
        let read_pixels = get(c"glReadPixels");
        let pixel_store = get(c"glPixelStorei");
        if get_string.is_null() || read_pixels.is_null() || pixel_store.is_null() {
            return Err("OpenGL ES functions missing".into());
        }
        let get_string: GlGetString = std::mem::transmute(get_string);
        self.read_pixels = std::mem::transmute::<*const c_void, GlReadPixels>(read_pixels);
        self.pixel_store = std::mem::transmute::<*const c_void, GlPixelStorei>(pixel_store);
        let string = |name| {
            let p = get_string(name);
            if p.is_null() { String::new() } else { CStr::from_ptr(p as *const c_char).to_string_lossy().into_owned() }
        };
        self.renderer = string(GL_RENDERER);
        log::info!("gpu: EGL {major}.{minor}, {} ({}, {})", self.renderer, string(GL_VENDOR), string(GL_VERSION));
        if let Some(sw) = SOFTWARE_GL.iter().find(|s| self.renderer.contains(*s)) {
            return Err(format!("the OpenGL found runs on the CPU ({sw})"));
        }
        Ok(())
    }

    unsafe fn make_surface(&self, (w, h): (u32, u32)) -> Result<(), String> {
        let gbm = (self.gbm.gbm_surface_create)(self.device, w, h, GBM_FORMAT_ARGB8888, GBM_BO_USE_SCANOUT | GBM_BO_USE_RENDERING);
        if gbm.is_null() {
            return Err(format!("gbm_surface_create {w}x{h} failed"));
        }
        let egl = (self.egl.eglCreateWindowSurface)(self.display, self.config, gbm, std::ptr::null());
        if egl.is_null() {
            (self.gbm.gbm_surface_destroy)(gbm);
            return Err(format!("eglCreateWindowSurface failed ({:#x})", (self.egl.eglGetError)()));
        }
        *self.surface.borrow_mut() = Some(Surface { gbm, egl, size: (w, h), fbs: Vec::new(), shown: None });
        Ok(())
    }

    fn egl_surface(&self) -> EglSurface {
        self.surface.borrow().as_ref().map_or(std::ptr::null_mut(), |s| s.egl)
    }

    fn make_current(&self) -> Result<(), Error> {
        let surface = self.egl_surface();
        unsafe {
            if (self.egl.eglGetCurrentContext)() == self.context && (self.egl.eglGetCurrentSurface)(EGL_DRAW) == surface {
                return Ok(());
            }
            if (self.egl.eglMakeCurrent)(self.display, surface, surface, self.context) == 0 {
                return Err(format!("eglMakeCurrent failed ({:#x})", (self.egl.eglGetError)()).into());
            }
        }
        Ok(())
    }

    /// The surface's size.
    pub fn size(&self) -> (u32, u32) {
        self.surface.borrow().as_ref().map_or((0, 0), |s| s.size)
    }

    /// A new surface of `size` (the screen changed resolution). The display
    /// must not show the old one's buffers any more (a mode change puts
    /// its own black buffers up first).
    pub fn resize(&self, size: (u32, u32), display: Option<&KmsDisplay>) -> Result<(), String> {
        if size == self.size() {
            return Ok(());
        }
        self.drop_surface(display);
        unsafe { self.make_surface(size)? };
        self.make_current().map_err(|e| e.to_string())
    }

    fn drop_surface(&self, display: Option<&KmsDisplay>) {
        let Some(s) = self.surface.borrow_mut().take() else { return };
        unsafe {
            (self.egl.eglMakeCurrent)(self.display, std::ptr::null_mut(), std::ptr::null_mut(), self.context);
            // Without the display (the shell is exiting), its framebuffers
            // go with its file.
            if let Some(d) = display {
                for (_, fb) in s.fbs {
                    d.release_gpu(fb);
                }
            }
            if let Some(bo) = s.shown {
                (self.gbm.gbm_surface_release_buffer)(s.gbm, bo);
            }
            (self.egl.eglDestroySurface)(self.display, s.egl);
            (self.gbm.gbm_surface_destroy)(s.gbm);
        }
    }

    /// After [`FemtoVGRenderer::render`] drew a frame (and swapped): show
    /// it. The buffer it replaces on screen goes back to the surface.
    pub fn present(&self, display: &mut KmsDisplay) -> io::Result<()> {
        let mut guard = self.surface.borrow_mut();
        let s = guard.as_mut().ok_or_else(|| io::Error::other("no GPU surface"))?;
        let bo = unsafe { (self.gbm.gbm_surface_lock_front_buffer)(s.gbm) };
        if bo.is_null() {
            return Err(io::Error::other("gbm_surface_lock_front_buffer failed"));
        }
        let fb = match s.fbs.iter().find(|(b, _)| *b == bo as usize) {
            Some((_, fb)) => fb.handle(),
            None => match self.import(display, bo) {
                Ok(fb) => {
                    let h = fb.handle();
                    s.fbs.push((bo as usize, fb));
                    h
                }
                Err(e) => {
                    unsafe { (self.gbm.gbm_surface_release_buffer)(s.gbm, bo) };
                    return Err(e);
                }
            },
        };
        let shown = display.present_gpu(fb);
        let release = match shown {
            Ok(true) => s.shown.replace(bo),
            // Skipped, or failed: the screen shows what it showed.
            _ => Some(bo),
        };
        if let Some(old) = release {
            unsafe { (self.gbm.gbm_surface_release_buffer)(s.gbm, old) };
        }
        shown.map(|_| ())
    }

    /// The display shows a buffer of its own now: the one of ours it
    /// showed goes back to the surface.
    pub fn screen_left(&self) {
        if let Some(s) = self.surface.borrow_mut().as_mut() {
            if let Some(bo) = s.shown.take() {
                unsafe { (self.gbm.gbm_surface_release_buffer)(s.gbm, bo) };
            }
        }
    }

    /// The buffer object as a framebuffer: its DMA-BUF imported by the
    /// display, with its modifier if it has one (then without, for drivers
    /// that take no modifiers).
    fn import(&self, display: &KmsDisplay, bo: *mut c_void) -> io::Result<VideoFb> {
        let g = &self.gbm;
        unsafe {
            let fd = (g.gbm_bo_get_fd)(bo);
            if fd < 0 {
                return Err(io::Error::other("gbm_bo_get_fd failed"));
            }
            let fd = OwnedFd::from_raw_fd(fd);
            let planes = ((g.gbm_bo_get_plane_count)(bo).clamp(1, 4)) as u32;
            let mut d = Dmabuf {
                width: (g.gbm_bo_get_width)(bo),
                height: (g.gbm_bo_get_height)(bo),
                fourcc: DRM_FORMAT_XRGB8888,
                modifier: (g.gbm_bo_get_modifier)(bo),
                planes,
                offsets: [0; 4],
                pitches: [0; 4],
            };
            for i in 0..planes as usize {
                d.offsets[i] = (g.gbm_bo_get_offset)(bo, i as c_int);
                d.pitches[i] = (g.gbm_bo_get_stride_for_plane)(bo, i as c_int);
            }
            let fd = fd.as_fd();
            match display.import_gpu(fd, &d) {
                Ok(fb) => Ok(fb),
                Err(e) if d.modifier != MOD_INVALID => {
                    log::debug!("gpu: framebuffer with modifier {:#x} refused ({e}); without", d.modifier);
                    d.modifier = MOD_INVALID;
                    display.import_gpu(fd, &d)
                }
                Err(e) => Err(e),
            }
        }
    }

    /// Draw a frame with `render`, read it back instead of showing it,
    /// and hand it to `take`: RGBA (premultiplied), bottom row first.
    pub fn read_frame<R>(&self, render: impl FnOnce() -> Result<(), PlatformError>, take: impl FnOnce(&[u8]) -> R) -> Result<R, String> {
        let (w, h) = self.size();
        self.pixels.borrow_mut().resize((w * h * 4) as usize, 0);
        self.readback.set(true);
        let r = render();
        self.readback.set(false);
        r.map_err(|e| e.to_string())?;
        Ok(take(&self.pixels.borrow()))
    }
}

unsafe extern "C" fn noop_read_pixels(_: i32, _: i32, _: i32, _: i32, _: u32, _: u32, _: *mut c_void) {}
unsafe extern "C" fn noop_pixel_store(_: u32, _: i32) {}

impl Drop for Gl {
    fn drop(&mut self) {
        self.drop_surface(None);
        unsafe {
            if !self.display.is_null() {
                (self.egl.eglMakeCurrent)(self.display, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut());
                if !self.context.is_null() {
                    (self.egl.eglDestroyContext)(self.display, self.context);
                }
                (self.egl.eglTerminate)(self.display);
            }
            (self.gbm.gbm_device_destroy)(self.device);
        }
    }
}

/// What FemtoVG holds: the context, made current before it draws.
struct Context(Rc<Gl>);

unsafe impl OpenGLInterface for Context {
    fn ensure_current(&self) -> Result<(), Error> {
        self.0.make_current()
    }

    /// The frame is drawn: read it back if asked to, else swap (the buffer
    /// becomes the surface's front buffer, for [`Gl::present`]).
    fn swap_buffers(&self) -> Result<(), Error> {
        let gl = &self.0;
        if gl.readback.get() {
            let (w, h) = gl.size();
            let mut buf = gl.pixels.borrow_mut();
            unsafe {
                (gl.pixel_store)(GL_PACK_ALIGNMENT, 4);
                (gl.read_pixels)(0, 0, w as i32, h as i32, GL_RGBA, GL_UNSIGNED_BYTE, buf.as_mut_ptr() as *mut c_void);
            }
            return Ok(());
        }
        if unsafe { (gl.egl.eglSwapBuffers)(gl.display, gl.egl_surface()) } == 0 {
            return Err(format!("eglSwapBuffers failed ({:#x})", unsafe { (gl.egl.eglGetError)() }).into());
        }
        Ok(())
    }

    fn resize(&self, _: std::num::NonZeroU32, _: std::num::NonZeroU32) -> Result<(), Error> {
        // The surface follows the screen (`Gl::resize`), not the window.
        Ok(())
    }

    fn get_proc_address(&self, name: &CStr) -> *const c_void {
        unsafe { (self.0.egl.eglGetProcAddress)(name.as_ptr()) }
    }
}

// -------------------------------------------------------------- window -----

/// A Slint window drawn by FemtoVG into [`Gl`]'s surface: the GPU twin of
/// `MinimalSoftwareWindow`.
pub struct GpuWindow {
    window: Window,
    renderer: FemtoVGRenderer,
    needs_redraw: Cell<bool>,
    size: Cell<PhysicalSize>,
    pub gl: Rc<Gl>,
}

impl GpuWindow {
    pub fn new(gl: Rc<Gl>) -> Result<Rc<Self>, PlatformError> {
        let renderer = FemtoVGRenderer::new(Context(gl.clone()))?;
        Ok(Rc::new_cyclic(|w: &Weak<Self>| Self {
            window: Window::new(w.clone()),
            renderer,
            needs_redraw: Cell::new(false),
            size: Cell::new(PhysicalSize::default()),
            gl,
        }))
    }

    /// If something changed since the last frame, call `draw` with the
    /// renderer. True if it was called.
    pub fn draw_if_needed(&self, draw: impl FnOnce(&FemtoVGRenderer)) -> bool {
        if self.needs_redraw.replace(false) {
            draw(&self.renderer);
            true
        } else {
            false
        }
    }
}

impl WindowAdapter for GpuWindow {
    fn window(&self) -> &Window {
        &self.window
    }

    fn renderer(&self) -> &dyn Renderer {
        &self.renderer
    }

    fn size(&self) -> PhysicalSize {
        self.size.get()
    }

    fn set_size(&self, size: slint::WindowSize) {
        let sf = self.window.scale_factor();
        self.size.set(size.to_physical(sf));
        self.window.dispatch_event(slint::platform::WindowEvent::Resized { size: size.to_logical(sf) });
    }

    fn request_redraw(&self) {
        self.needs_redraw.set(true);
    }
}

impl std::ops::Deref for GpuWindow {
    type Target = Window;
    fn deref(&self) -> &Window {
        &self.window
    }
}

// ------------------------------------------------------------ readback -----

/// The rows of a read-back frame (RGBA, bottom row first, `w` pixels
/// wide) that differ from `dst` (top row first, 4 bytes a pixel), copied
/// into it with `px` converting each pixel; returned as rectangles
/// (x, y, w, h) of whole rows.
pub fn copy_changed_rows(
    rgba: &[u8],
    (w, h): (usize, usize),
    dst: &mut [[u8; 4]],
    dst_stride: usize,
    px: impl Fn([u8; 4]) -> [u8; 4],
) -> Vec<(i32, i32, u32, u32)> {
    let mut rects: Vec<(i32, i32, u32, u32)> = Vec::new();
    let mut row = vec![px([0; 4]); w];
    for y in 0..h {
        let src = &rgba[(h - 1 - y) * w * 4..(h - y) * w * 4];
        for (o, p) in row.iter_mut().zip(src.chunks_exact(4)) {
            *o = px([p[0], p[1], p[2], p[3]]);
        }
        let d = &mut dst[y * dst_stride..y * dst_stride + w];
        if d != row.as_slice() {
            d.copy_from_slice(&row);
            match rects.last_mut() {
                Some(r) if r.1 + r.3 as i32 == y as i32 => r.3 += 1,
                _ => rects.push((0, y as i32, w as u32, 1)),
            }
        }
    }
    rects
}

/// A read-back pixel as the overlay stores it: premultiplied RGBA, as is.
pub fn premultiplied(p: [u8; 4]) -> [u8; 4] {
    p
}

/// A read-back pixel as XRGB8888 stores it (little endian: B, G, R, X).
pub fn xrgb([r, g, b, _]: [u8; 4]) -> [u8; 4] {
    [b, g, r, 0]
}

/// The overlay's pixels as bytes (`PremultipliedRgbaColor` is four bytes,
/// red to alpha, `repr(C)`).
pub fn overlay_bytes(o: &mut [PremultipliedRgbaColor]) -> &mut [[u8; 4]] {
    unsafe { std::slice::from_raw_parts_mut(o.as_mut_ptr() as *mut [u8; 4], o.len()) }
}

/// XRGB pixels as bytes.
pub fn xrgb_bytes(o: &mut [crate::platform::Xrgb]) -> &mut [[u8; 4]] {
    unsafe { std::slice::from_raw_parts_mut(o.as_mut_ptr() as *mut [u8; 4], o.len()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readback_rows_are_flipped_and_only_changes_reported() {
        // 2x3, bottom row first: rows (bottom to top) are 1, 2, 3.
        let rgba: Vec<u8> = [1u8, 1, 2, 2, 3, 3].iter().flat_map(|&v| [v, 0, 0, 255]).collect();
        let mut px = vec![crate::platform::Xrgb(0); 6];
        let dst = xrgb_bytes(&mut px);
        let rects = copy_changed_rows(&rgba, (2, 3), dst, 2, xrgb);
        assert_eq!(px.iter().map(|p| p.0 >> 16).collect::<Vec<_>>(), [3, 3, 2, 2, 1, 1]);
        let dst = xrgb_bytes(&mut px);
        assert_eq!(rects, [(0, 0, 2, 3)]);
        // Only the middle row changes: one rectangle, one row.
        let mut rgba2 = rgba.clone();
        rgba2[8] = 9; // bottom-first row 1 = top-first row 1
        let rects = copy_changed_rows(&rgba2, (2, 3), dst, 2, xrgb);
        assert_eq!(rects, [(0, 1, 2, 1)]);
        assert!(copy_changed_rows(&rgba2, (2, 3), dst, 2, xrgb).is_empty());
    }
}
