# 0007: How frames reach the screen

## Decision

The shell picks one of two present paths from the DRM driver name
(`COPYING_DRIVERS` in `lib/display/src/kms.rs`):

- **Flip** (real GPUs, e.g. amdgpu): two dumb buffers, page flip on vblank.
  Never tears; a flip only swaps a pointer.
- **Damage** (virtio-gpu): one buffer, then `DRM_IOCTL_MODE_DIRTYFB` with the
  rectangles Slint redrew. The commit blocks until the frame is shown, so it
  is still vblank-paced.

The QEMU board also runs the UI at 1080p (board policy overlay), not 4K.

## Why

On virtio-gpu, "scanout" is a copy from guest memory to the host, and the
driver ignores damage clips whenever the framebuffer changes. With flips,
every frame uploaded the full buffer: 33 MB at 4K, ~13 ms per present,
worst frames over 50 ms, visibly uneven in virt-manager. With damage presents
at 1080p, rendering averages ~3 ms and frames hold 60 Hz.

Rendering 4K in the VM was also wasted: the host window is about 1080p, so
the viewer scaled every frame down again, which made text shimmer.

## Flip events (added later)

A flip's event is waited for 100 ms at a time, three times at most; then
the flip is taken as done (logged) and its event read before the next
commit, so a driver or TV that never completes a flip can't freeze the UI.
A next flip refused as busy meanwhile skips that frame. Frame pacing
(`next_vblank`) uses the event's kernel timestamp (CLOCK_MONOTONIC, the
clock of `Instant`), not the time the event was read.

## GPU drawing (added later)

With the UI drawn by the GPU (decision 0018) both paths flip to the GPU's
buffer: on virtio-gpu with virgl that buffer is already on the host. The
damage path remains for frames the CPU draws (the fallback, video).
