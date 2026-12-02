# 0018: The UI is drawn by the GPU

**Decision.** The shell draws the UI with the GPU: Slint's FemtoVG
renderer on OpenGL ES, with an EGL context of our own on GBM. Each frame is
drawn into a buffer of a GBM surface, which the display imports (its
DMA-BUF) and flips to as it is. The display stays the shell's (decision
0002): modes, HDR signalling, planes and frame pacing are unchanged. Which
renderer draws is policy (`display-modes.toml` `renderer`): `gpu`, or `cpu`
for Slint's software renderer. With `gpu`, the CPU still draws when the GPU
can't, and the shell logs why.

**Why.** The software renderer's cost grows with the screen and with what
the UI draws: a 4K UI is four times the pixels of the 1080p one, and every
fade, scrim and scroll is redrawn by the CPU, then copied into scanout
memory (decision 0007). The GPU does that work for little power and leaves
the CPU to the player and the services.

**Why FemtoVG.** Of Slint's GPU renderers, it is the one with a public API
for a platform of our own (`slint::platform::femtovg_renderer`: we supply
the OpenGL context), it is pure Rust, and it needs only OpenGL ES 2, which
every Mesa driver we ship has. Its known weakness is text and curve quality
("sometimes sub-optimal", Slint's docs say). Rendered side by side with the
software renderer (`tvos-shell --backend headless --renderer gpu|cpu`), Home,
Quick settings and Settings at 1080p look the same at a glance (not yet
compared closely, nor on a TV). If it isn't
good enough on a TV, Skia can take its place: the GL context, the buffers
and the display side stay as they are; only what draws into them changes.
Skia is the bigger dependency (C++, cross-compiled), so it is not the
first step. Slint's own KMS backend was not an option: it takes the display
over.

**How.**

- *Context.* `platform/gpu.rs` opens libEGL and libgbm at run time
  (`libloading`), not at link time, so a box without Mesa still starts.
  GBM is made on the card's render node, not on the card the display
  holds: framebuffers made there share buffer handles with the display's,
  and the import closes its handle. The surface is ARGB8888 (the readback
  below needs alpha); the framebuffer for the primary plane says XRGB8888,
  the same memory with alpha ignored. A buffer's modifier is passed if it
  has one, and dropped if the driver refuses it.
- *Present.* After FemtoVG draws and swaps, the front buffer is locked,
  made a framebuffer once (buffers are reused by the surface, so they are
  remembered), and page-flipped to (`KmsDisplay::present_gpu`); the buffer
  it replaces goes back to the surface. On virtio-gpu this is a flip too:
  with virgl the buffer lives on the host, so there is no copy to avoid.
  FemtoVG draws the whole frame each time, not only what changed: for the
  GPU that is cheap.
- *Where the CPU needs the pixels.* While video plays, the CPU composes
  the frame and the UI (or converts the UI for the UI plane; decisions
  0003, 0017), and while the TV is in HDR the UI is converted into its
  signal. There the frame is drawn, then read back (`glReadPixels`)
  instead of shown, and only the rows that changed are handed on, so the
  composition and the HDR conversion still only touch what changed. The
  display shows its own buffers again; after a GPU frame its next CPU
  frame is copied whole.
- *Fallback.* `gpu` falls back to the CPU when: libEGL or libgbm is
  missing, the card has no render node, EGL can't make a context or a
  surface, or the OpenGL found runs on the CPU (llvmpipe, softpipe: worse
  than Slint's own software renderer, which redraws only what changed).
  The images ship no software OpenGL.
  Settings > Diagnostics says which one draws ("UI rendering": GPU with
  its OpenGL renderer, or CPU with why the GPU couldn't).
- *Images.* Mesa with EGL, GBM and OpenGL ES (`common.fragment`), and each
  board's driver: iris (Intel), radeonsi without LLVM (AMD), virgl (QEMU).
  The iris build needs a host LLVM (a compiler for the build machine, not
  on the box).
- *QEMU.* `run-qemu.sh` uses `virtio-gpu-gl-pci` with an OpenGL display
  (GTK with `gl=on`, or `egl-headless` for the smoke test); `GPU=none`
  runs without 3D to try the fallback. The libvirt domain turns on
  `accel3d` with SPICE OpenGL.

**Not done.**

- Video composed on the GPU: the UI over video is still read back and
  blended by the CPU. Importing the player's frames as textures (EGL
  DMA-BUF import) would draw both on the GPU, and the HDR conversion of the
  UI would become a shader.
- The UI as its own plane straight from the GPU while video is on a plane
  (it is read back and copied into the UI plane's buffer today).
- Measured on the user's TV: render and present times, and whether
  FemtoVG's text holds up at three metres.
