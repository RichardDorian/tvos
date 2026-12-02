# Architecture

TV OS is a normal Linux base, configured deliberately, with a small core of
our own code where display, video timing, input and audio decisions happen.
Rule: use software that does work when told and exposes its decisions as
settings we control; own the code wherever policy lives.

## Layers

| Layer | What | Who decides |
|---|---|---|
| Firmware / boot | UEFI boots the kernel's EFI stub directly (no menu); QEMU boots `-kernel` | board config |
| Kernel | tinyconfig + shared and per-board fragments, no modules; firmware built in | `external/board/{common,*}/linux.fragment`, `firmware.list` |
| PID 1 | `tvos-init`: mounts, ordered start, supervision, shutdown | `/etc/tvos/services.toml` |
| Policy | display modes, audio formats, storage, keymaps | `policy/*.toml` |
| Services | `shell`, `player`, `netd`, `btd`, `devd`, `audiod`, `cecd` | our code |
| Third-party daemons | `dbus-daemon`, `iwd` (Wi-Fi), `bluetoothd` (BlueZ), `bluealsa` (A2DP) | started and supervised by init; driven by netd, btd and audiod |
| UI | Slint, used only as a renderer; we own KMS and evdev | `src/ui/*.slint` |

## Processes

```
                          tvos-init (PID 1)
   ┌─────────┬─────────┬─────────┼─────────┬─────────┬─────────┐
 shell     player    netd      btd       devd     audiod     cecd
 KMS+evdev FFmpeg,   DHCPv4,   pairing,  netlink, outputs,  /dev/cec*
 Slint UI  clock,    Wi-Fi     agent     USB,     ELD,      remote
 present   ALSA      (iwd)     (BlueZ)   drives   bluealsa  keys
   ▲  ▲       │         │         │         │        │         │
   │  └───────┴─────────┴─────────┴─────────┴────────┴─────────┘
   │        JSON lines over Unix sockets in /run/tvos
   ├── evdev (/dev/input) for remotes, keyboards and controllers
   └── video frames from the player (memory-mapped frame ring)

 netd, btd and audiod talk D-Bus to iwd, bluetoothd and bluealsa.
```

* Every process owns one socket, `/run/tvos/<name>.sock`. Messages are the
  enums in `src/lib/ipc/src/proto.rs`, one JSON document per line.
* The shell owns the display (decision 0002). The player decodes into a
  shared frame ring and sends position and stream info; the shell shows
  each frame when it is due and decides display mode changes (decisions
  0003, 0004, 0007).
* A service that exits is restarted by init with backoff (100 ms doubling
  to 10 s). The shell is started first so the splash is on screen within a
  second of the kernel handing over.

## Boot, as the user sees it

1. Firmware logo (UEFI, or nothing in QEMU).
2. Kernel draws nothing: no VT, no fbcon, no logo; console on serial.
3. `tvos-init` starts the shell before anything else.
4. The shell keeps the firmware's display mode if `display-modes.toml`
   accepts it (no blanking), draws the splash as its first frame, then fades
   into Home after 1.2 s.
5. Panics are drawn by the kernel's DRM panic handler instead of a frozen
   frame.

## The UI

`src/ui/` holds the design system as Slint: `theme.slint` (tokens from the
"TV OS — Launcher & Design System" canvas), `components.slint` (buttons,
tiles, rows, switches, nav items, quick tiles, hints, toasts, dialog
buttons) and one file per screen. Everything is drawn at 1920x1080 and
scaled by the window scale factor for 2160p.

All focus and navigation logic is a pure state machine in
`src/bin/shell/src/nav.rs`; the `.slint` files only render it. That keeps
D-pad behaviour unit-tested and the views dumb.

Backends (`src/bin/shell/src/platform/`):

* `kms`: the device. Opens `/dev/dri/card*`, picks the mode, presents
  frames (page flips on real GPUs, damage copies on virtual ones; decision
  0007), reads `/dev/input/event*` directly with key repeat at the design
  system's 8 steps/s. `video.rs` puts the player's frames under the UI.
  The UI is drawn by the GPU (`gpu.rs`: FemtoVG on EGL/GBM, buffers
  flipped to as they are) or by the CPU into dumb buffers, as
  `display-modes.toml` says (decision 0018).
* desktop (in `main.rs`): a Slint window on a development PC; keyboard =
  remote.
* `headless`: renders PNGs from a scripted key sequence with simulated
  time; used for screenshots and UI regression checks. `--renderer gpu`
  draws them with the GPU (a render node of this PC) instead of the CPU.

## What this build does not do yet

Stated plainly so nothing pretends otherwise:

* **Video planes and HDR.** Frames are converted and copied by the CPU
  under the UI; no KMS overlay plane, no HDR output or tone mapping
  (decision 0003).
* **Audio passthrough** to receivers: sound is always decoded to PCM.
* **A media library, search, profiles, a photo viewer.** The only apps
  are Files and Settings.
* **UI sounds.**
* **Updates** (A/B with RAUC or SWUpdate).
* **Raspberry Pi 5 target.** Only the board notes exist.
