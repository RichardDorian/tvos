#!/usr/bin/env python3
"""Boot the QEMU image headless and drive it like a remote.

Checks, in order:
  1. tvos-init starts and the shell puts its first frame on screen; netd
     gets an address over DHCP (QEMU user networking: 10.0.2.15),
  2. Settings > Display: Resolution and Refresh rate switch the output
     (720p and 640x480 tried and not kept, 50 Hz kept, a change left
     unanswered goes back by itself), Match content frame rate set to Off,
  3. Wi-Fi: the test access point (services.d/wifi-testbed.toml) is joined
     through the UI, the password typed on the keyboard and never logged,
  4. Settings > System and Diagnostics, Quick settings,
  5. any USB keyboard and mouse hot-plugged over QMP is accepted (no
     allowlist): the keyboard drives the shell, the mouse is ignored,
  6. audio: the analog output, a USB audio device with its own setting
     (Stereo) and a name typed for it, Quick settings' audio output list,
     back to analog when
     unplugged,
  7. Bluetooth: the virtual speaker (services.d/bt-testbed.toml) found,
     paired and connected through the UI, and used as the audio output;
     the Bluetooth switch turns the adapter off and on, and the speaker
     comes back; with its Auto connect off it doesn't, until Connect;
     disconnected, choosing it in Quick settings connects it,
  8. a USB stick hot-plugged over QMP has its partitions mounted read-only
     and Files lists them, while the system disks (root, data) are never
     offered; a video on it plays to the end (frames on screen, sound on
     the Bluetooth speaker, the information panel), a broken file is
     refused; unplugging unmounts it,
  9. the notification history is cleared and the power-off button shuts
     the box down cleanly; settings, the audio device's setting and the
     Wi-Fi network are on the data partition, and the next boot starts at
     50 Hz and rejoins the network by itself.
The box boots on a fresh data disk in the output directory (the image's
own data.ext4, which `just run-qemu` uses, is left alone). Screenshots of
each step go to the output directory.

The VM draws its UI with the GPU (virgl) unless GPU=none (the CPU then
draws: the fallback); with virgl, screenshots are read over VNC
(gvnccapture, from gtk-vnc).

usage: [GPU=virgl|none] tools/qemu-smoke.py <images-dir> <out-dir>
"""

import json
import re
import os
import socket
import subprocess
import sys
import time

IMAGES, OUT = sys.argv[1], sys.argv[2]
# VNC display the VM's screen is read from with virgl (port 5900 + VNC).
VNC = os.environ.setdefault("VNC_DISPLAY", "47")
os.makedirs(OUT, exist_ok=True)
QMP = os.path.join(os.environ.get("XDG_RUNTIME_DIR", "/tmp"), "tvos-qmp.sock")
SERIAL = os.path.join(OUT, "serial.log")
failures = []


def check(cond, what):
    print(("PASS " if cond else "FAIL ") + what, flush=True)
    if not cond:
        failures.append(what)


class Qmp:
    def __init__(self, path):
        for _ in range(100):
            try:
                self.s = socket.socket(socket.AF_UNIX)
                self.s.connect(path)
                break
            except OSError:
                self.s.close()
                time.sleep(0.1)
        else:
            raise RuntimeError(f"QEMU's QMP socket {path} never accepted a connection")
        self.f = self.s.makefile("rw")
        json.loads(self.f.readline())  # greeting
        self.cmd("qmp_capabilities")

    def cmd(self, name, **args):
        self.f.write(json.dumps({"execute": name, "arguments": args}) + "\n")
        self.f.flush()
        while True:
            msg = json.loads(self.f.readline())
            if "return" in msg or "error" in msg:
                return msg

    def key(self, *names):
        for n in names:
            self.cmd("send-key", keys=[{"type": "qcode", "data": n}], **{"hold-time": 60})
            time.sleep(0.45)

    def shot(self, name):
        png = os.path.join(OUT, name + ".png")
        if os.environ.get("GPU", "virgl") == "virgl":
            # egl-headless has no surface for screendump: read the screen
            # over VNC instead (run-qemu.sh listens on VNC_DISPLAY).
            subprocess.run(["gvnccapture", "-q", "127.0.0.1:" + VNC, png], check=False)
            return png
        ppm = os.path.join(OUT, name + ".ppm")
        self.cmd("screendump", filename=ppm)
        time.sleep(0.3)
        subprocess.run(["ffmpeg", "-loglevel", "error", "-y", "-i", ppm, png], check=False)
        os.remove(ppm)
        return png


def serial_text():
    with open(SERIAL, errors="replace") as f:
        return f.read()


def mark():
    """The serial log's length now: pass it as `since` to wait only for
    lines logged after this point (a line seen earlier doesn't count)."""
    return len(serial_text())


def wait_for(text, timeout, since=0):
    end = time.time() + timeout
    while time.time() < end:
        if text in serial_text()[since:]:
            return True
        time.sleep(0.2)
    return False


HOST = os.path.join(IMAGES, "..", "host", "sbin")
# Factory settings every run, on a data disk of our own: the image's
# data.ext4 is the one `just run-qemu` uses.
DATA = os.path.join(OUT, "data.ext4")
with open(DATA, "wb") as f:
    f.truncate(64 * 1024 * 1024)
subprocess.run([os.path.join(HOST, "mkfs.ext4"), "-F", "-q", "-L", "data", DATA], check=True)

if os.path.exists(QMP):
    os.remove(QMP)
env = dict(os.environ, QMP_SOCKET=QMP, DATA_DISK=DATA)
start = time.time()
qemu = subprocess.Popen(
    [os.path.join(IMAGES, "run-qemu.sh"), "headless"],
    stdout=open(SERIAL, "w"),
    stderr=subprocess.STDOUT,
    env=env,
)
try:
    q = Qmp(QMP)
    check(wait_for("first frame on screen", 30), "shell drew its first frame")
    boot = time.time() - start
    print(f"     boot to first frame: {boot:.1f} s (wall clock, includes QEMU start)")
    q.shot("01-splash")
    time.sleep(1.5)
    check(wait_for("eth0: 10.0.2.15", 20), "netd configured eth0 over DHCP")
    time.sleep(1)
    q.shot("02-home")

    q.key("right", "right")
    q.shot("03-home-apps-focus")
    q.key("up", "right", "ret")  # the top bar's Settings button
    time.sleep(0.6)
    q.shot("05-settings-display")
    # Resolution, on its own screen: every resolution the simulated TV
    # offers (1080p, 720p, 640x480). Try 720p: new scanout buffers, the
    # menus scaled to 2/3; then "Go back". Then 640x480 (4:3): the menus
    # centred with bars.
    q.key("ret")
    time.sleep(0.4)
    q.shot("05r-choice-resolution")
    at = mark()
    q.key("down", "down", "ret")  # Auto, 1080p, [720p]
    check(wait_for("display: trying 720p 60 Hz", 5, at) and wait_for("display: now 720p 60 Hz", 3, at),
          "output switched to 720p")
    time.sleep(1)
    q.shot("05s-keep-720p")
    at = mark()
    q.key("ret")  # "Go back" has the focus
    check(wait_for("display: back to 1080p 60 Hz (not kept)", 5, at), "720p not kept: back to 1080p")
    time.sleep(0.5)
    at = mark()
    q.key("ret", "down", "down", "down", "ret")  # Auto, 1080p, 720p, [640 x 480]
    check(wait_for("display: now 640 × 480 60 Hz", 5, at), "output switched to 640x480")
    time.sleep(1)
    q.shot("05t-keep-640x480")
    at = mark()
    q.key("ret")
    check(wait_for("display: back to 1080p 60 Hz (not kept)", 5, at), "640x480 not kept: back to 1080p")
    time.sleep(0.5)
    # Change a setting on its own screen: Match content frame rate -> Off.
    # virtio-gpu has no VRR, so "Seamless only" is listed greyed out with
    # the reason, and Down skips it.
    q.key("down", "down", "down", "down", "ret")  # Resolution, Refresh rate, HDR, Tone mapping, [Match]
    time.sleep(0.4)
    q.shot("05a-choice-frame-rate")
    q.key("down", "ret")
    q.shot("05b-setting-changed")
    # Refresh rate, on its own screen: the simulated TV offers 1080p at
    # 23.976 ... 120 Hz.
    q.key("up", "up", "up", "ret")
    time.sleep(0.4)
    q.shot("05c-choice-refresh-rate")
    at = mark()
    q.key(*["down"] * 6, "ret")  # fastest first: Auto, 120, 119.88, 100, 60, 59.94, [50]
    check(wait_for("display: trying 1080p 50 Hz", 5, at) and wait_for("display: now 1080p 50 Hz", 3, at),
          "output switched to 50 Hz")
    time.sleep(0.5)
    q.shot("05d-keep-50hz")
    q.key("up", "ret")  # Keep
    time.sleep(0.5)
    q.shot("05e-refresh-kept")
    # Try 24 Hz and leave the question unanswered: it must come back alone.
    at = mark()
    q.key("ret")
    q.key("down", "down", "down", "down", "ret")  # from 50 Hz down to 24 Hz
    check(wait_for("display: trying 1080p 24 Hz", 5, at), "output switched to 24 Hz")
    check(wait_for("display: back to 1080p 50 Hz (no answer)", 20, at), "unanswered change went back to 50 Hz")
    q.key("left", "up", "ret")
    time.sleep(0.5)
    q.shot("06-settings-network")

    # Wi-Fi: join the test access point (QEMU's second simulated radio)
    # through the UI, typing the password on the (emulated) keyboard.
    check(wait_for("wifi: in range: TVOS-Test", 30), "Wi-Fi scan found the test access point")
    time.sleep(1.0)
    q.key("down", "ret")           # the Wi-Fi switch, then the only network: TVOS-Test
    time.sleep(0.5)
    q.shot("06b-wifi-password")
    q.key(*list("tvostest1234"))   # typed like a real keyboard (evdev text keys)
    q.shot("06c-wifi-typed")
    q.key("ret")                   # Enter submits
    check(wait_for("wifi: connected to TVOS-Test", 20), "iwd joined TVOS-Test (WPA2) with the typed password")
    check(wait_for("wlan0: 192.168.77.10", 20), "netd got an address on wlan0 over DHCP")
    time.sleep(1.5)
    q.shot("06d-wifi-connected")  # Ethernet is connected too: "Ethernet is used first"
    check("tvostest1234" not in serial_text(), "the password never appears in any log")
    # The Wi-Fi switch (the first row): off powers the radio down, on brings
    # it back and iwd rejoins the saved network by itself.
    q.key(*["up"] * 12)          # up to the top (focus stops there)
    at = mark()
    q.key("ret")
    check(wait_for("wifi: wlan0 off", 5, at), "Wi-Fi switched off")
    time.sleep(1.5)
    q.shot("06e-wifi-off")
    at = mark()
    q.key("ret")
    check(wait_for("wifi: wlan0 on", 5, at), "Wi-Fi switched on")
    check(wait_for("wlan0: 192.168.77.10", 30, at), "back on, it rejoined TVOS-Test and got its address")
    time.sleep(1.0)
    q.key("left")
    for _ in range(5):
        q.key("down")
    q.key("ret")
    time.sleep(0.5)
    q.shot("07-settings-system")
    # Diagnostics: the simulated TV's EDID and the HD-Audio line out.
    q.key("left", "down", "right")
    time.sleep(0.5)
    q.shot("07b-diagnostics")
    q.key(*["down"] * 22)
    time.sleep(0.5)
    q.shot("07c-diagnostics-scrolled")
    q.key("esc", "esc")
    q.key("home")
    q.key("compose")
    q.shot("09-quick-settings")

    # Any USB keyboard or mouse: accepted without a list. The keyboard
    # becomes an input device of the shell; the mouse is connected but the
    # shell has no use for it.
    q.key("esc")
    r = q.cmd("device_add", driver="usb-kbd", id="kbd0")
    check("error" not in r, "USB keyboard attached")
    r = q.cmd("device_add", driver="usb-mouse", id="mouse0")
    check(wait_for("connected 0627:0001 (QEMU USB Keyboard", 10), "devd accepted the USB keyboard")
    check(wait_for("USB Keyboard, Keys)", 10), "the shell reads the USB keyboard")
    check(wait_for("connected 0627:0001 (QEMU USB Mouse", 10), "devd accepted the USB mouse")
    time.sleep(0.5)
    q.shot("09b-toast-keyboard-connected")
    q.cmd("device_del", id="kbd0")
    q.cmd("device_del", id="mouse0")

    # Analog output: QEMU's HD-Audio codec (no jack sensing) is found and
    # unmuted at boot.
    check(wait_for("analog playback at 70%", 5) and wait_for("output analog:", 5),
          "audiod found and unmuted the analog output")
    # Sound: a USB audio device (QEMU's usb-audio) gets its own settings.
    # Settings > Sound > the device > Surround sound > Stereo.
    r = q.cmd("device_add", driver="usb-audio", id="audio0", audiodev="snd0")
    check("error" not in r, "USB audio device attached")
    check(wait_for("audiod info: output usb:", 15), "audiod found the USB audio device")
    check(wait_for("QEMU USB Audio, hw:1,0) [active]", 5), "the USB audio device is in use (plugged in last)")
    time.sleep(2.5)  # the shell's next audiod poll
    q.key("home", "up", "right", "ret", "left", "down", "right")  # Settings > Sound
    time.sleep(0.6)
    q.shot("09c-settings-sound")
    q.key("down", "ret")  # the device's page (in use: first in the list)
    time.sleep(0.4)
    q.shot("09d-sound-device")
    # Its name: typed on the keyboard, saved with Enter; shown everywhere.
    q.key("down", "ret")  # Connection, [Name]: the keyboard screen
    time.sleep(0.4)
    q.key(*list("kitchen"), "ret")
    time.sleep(0.4)
    q.shot("09d2-sound-device-renamed")
    q.key("down", "ret", "down", "down", "ret")  # Name, [Surround sound]: Auto, PCM, [Stereo]
    time.sleep(0.4)
    q.shot("09e-sound-device-stereo")
    q.key("compose", "right", "ret")  # Quick settings > Audio output: the device list
    time.sleep(0.5)
    q.shot("09f-quick-audio-output")
    q.key("esc", "esc")
    q.cmd("device_del", id="audio0")
    n = serial_text().count("(Analog, Line out, hw:0,0) [active]")
    end = time.time() + 10
    while time.time() < end and serial_text().count("(Analog, Line out, hw:0,0) [active]") == n:
        time.sleep(0.2)
    check(serial_text().count("(Analog, Line out, hw:0,0) [active]") > n, "USB audio unplugged: sound back on the analog output")
    q.key("home")

    # Bluetooth: two virtual controllers (btvirt); the second one is "TVOS
    # Test Speaker" (services.d/bt-testbed.toml). Settings > Bluetooth &
    # accessories scans while open; OK on the speaker pairs and connects it,
    # and it becomes the active audio output.
    check(wait_for("bt: connected to bluetoothd", 5) and wait_for("bt: adapter /org/bluez/hci0", 10),
          "btd registered its agent and found the box's adapter")
    q.key("up", "right", "ret", "left", "down", "down")  # Settings > Bluetooth & accessories
    check(wait_for("bt: found TVOS Test Speaker", 30), "the scan found the virtual speaker")
    time.sleep(1.5)
    q.shot("09g-bluetooth-found")
    q.key("right", "down", "ret")  # its row, under the Bluetooth switch; OK pairs
    check(wait_for("bt: paired TVOS Test Speaker", 30), "paired with the speaker")
    check(wait_for("bt: connected TVOS Test Speaker", 30), "connected to the speaker")
    check(wait_for("(Bluetooth, TVOS Test Speaker, bluealsa:DEV=", 15) and
          re.search(r"TVOS Test Speaker, bluealsa:DEV=[0-9A-F:]+,PROFILE=a2dp\) \[active\]", serial_text()) is not None,
          "the speaker is an audio output, in use (connected last)")
    time.sleep(1.5)
    q.shot("09h-bluetooth-paired")
    # The Bluetooth switch (the first row): off powers the adapter down and
    # the speaker disconnects; on, btd asks it to come back.
    q.key(*["up"] * 6)             # up to the top (focus stops there)
    at = mark()
    q.key("ret")
    check(wait_for("bt: adapter off", 5, at), "Bluetooth switched off")
    check(wait_for(") not connected", 10, at), "the speaker disconnected")
    time.sleep(1.5)
    q.shot("09i-bluetooth-off")
    at = mark()
    q.key("ret")
    check(wait_for("bt: adapter on", 5, at), "Bluetooth switched on")
    check(wait_for("bt: reconnected TVOS Test Speaker", 30, at), "back on, the speaker reconnected")
    check(wait_for("PROFILE=a2dp) [active]", 15, at), "and it is the audio output again")
    time.sleep(1.0)
    # Auto connect, on the speaker's page: off, it stays connected, but
    # Bluetooth off and on doesn't bring it back; Connect does; on again.
    q.key("down", "ret")           # the speaker's row: its page
    time.sleep(0.5)
    at = mark()
    q.key("down", "ret")           # Status, [Auto connect]
    check(wait_for("bt: TVOS Test Speaker: auto connect off", 5, at), "auto connect off")
    time.sleep(2.0)
    check("disconnected" not in serial_text()[at:], "the speaker stays connected")
    q.shot("09j-bluetooth-device")
    q.key("left", "up")            # back to the list, the Bluetooth switch
    at = mark()
    q.key("ret")
    check(wait_for(") not connected", 10, at), "Bluetooth off: the speaker disconnected")
    q.key("ret")
    check(wait_for("bt: adapter on", 5, at), "Bluetooth on again")
    time.sleep(10)
    check("bt: reconnected TVOS Test Speaker" not in serial_text()[at:], "auto connect off: the speaker isn't brought back")
    q.key("down", "ret")           # the speaker's page
    time.sleep(0.5)
    at = mark()
    q.key("down", "down", "ret")   # Status, Auto connect, [Connect]
    check(wait_for(") connected", 30, at), "Connect brings it back")
    check("connected by itself" not in serial_text()[at:], "and btd lets that connection stand")
    q.key("up", "ret")             # [Auto connect] on again
    check(wait_for("bt: TVOS Test Speaker: auto connect on", 5, at), "auto connect on")
    check(wait_for("PROFILE=a2dp) [active]", 15, at), "the speaker is the audio output again")
    time.sleep(1.0)
    # Disconnected, it is still in Quick settings' audio output list, and
    # choosing it there connects it.
    at = mark()
    q.key("down", "ret")           # Status, Auto connect, [Disconnect]
    check(wait_for(") not connected", 10, at), "the speaker disconnected")
    time.sleep(2.5)                # the shell's next audiod poll
    q.key("home", "compose", "right", "ret")  # Quick settings > Audio output
    time.sleep(0.5)
    q.shot("09k-quick-audio-bluetooth")
    at = mark()
    # Auto, Line out, [TVOS Test Speaker] (focus skips the unplugged USB
    # device, which can't be chosen)
    q.key("down", "down", "ret")
    check(wait_for("bt: connecting TVOS Test Speaker", 5, at), "choosing the speaker asks btd to connect it")
    check(wait_for(") connected", 30, at), "the speaker connected")
    check(wait_for("PROFILE=a2dp) [active]", 15, at), "and sound goes to it")
    q.key("esc", "esc")
    time.sleep(1.0)
    q.key("home")

    # Files: hot-plug a USB stick (FAT32 "MOVIES" + exFAT "TRIP").
    stick = os.path.join(OUT, "stick.img")
    subprocess.run([os.path.join(os.path.dirname(__file__), "make-test-drive.sh"), stick], check=True)
    q.cmd("blockdev-add", **{"driver": "raw", "node-name": "stick",
                             "file": {"driver": "file", "filename": stick, "read-only": True}, "read-only": True})
    r = q.cmd("device_add", driver="usb-storage", id="stick0", drive="stick", removable=True)
    check("error" not in r, "USB stick attached")
    check(wait_for("storage: sda1: FAT32", 15) and wait_for("storage: sda2: exFAT", 5),
          "both partitions of the stick were found")
    log = serial_text()
    check("Mounted" in log, "stick mounted")
    check('system disks ["vda", "vdb"]' in log, "root and data disks are excluded")
    check('Some("TRIP")' in log, "exFAT label read")
    time.sleep(1)
    q.shot("11-toast-drive-connected")
    q.key("home", "left", "left", "ret")  # Files: the first app on Home
    time.sleep(0.8)
    q.shot("12-files-drives")
    q.key("right", "down", "down", "ret")  # TV Shows (folders: Movies, Photos, TV Shows)
    time.sleep(0.8)
    q.shot("13-files-folder")
    q.key("ret", "ret")  # Night Shift, Season 2
    time.sleep(0.8)
    q.shot("14-files-season")
    q.key("left", "down")
    time.sleep(0.8)
    q.shot("15-files-empty-exfat")
    # Play a video from the stick: MOVIES > Movies > Arrival at Dawn.mkv
    # (12 s at 23.976 fps, H.264, two AAC tracks, subtitles): frames under the UI, sound on the
    # analog output. It plays to the end and Files comes back.
    q.key("up", "right", "ret")  # MOVIES, its first folder (Movies)
    time.sleep(0.8)
    at = mark()
    q.key("down", "down", "ret")  # Copper Coast (folder), Arrival at Dawn.fr.srt, [Arrival at Dawn.mkv]
    check(wait_for("player info: opened Arrival at Dawn", 10, at), "the player opened the video file")
    check(wait_for("tracks: 2 audio, 2 subtitles (1 files)", 5, at), "the player found both audio tracks, the subtitles and the subtitle file")
    check(wait_for("shell info: video: showing frames", 10, at), "the shell shows the player's video frames")
    check(wait_for("player info: sound: bluealsa:DEV=", 5, at), "the player plays to the Bluetooth speaker")
    check(re.search(r"player info: sound: bluealsa:DEV=\S+ 48000 Hz, 2 channels, S16,", serial_text()) is not None, "at the rate and sample size of its A2DP stream (48 kHz, 16 bits)")
    time.sleep(1.5)
    q.shot("17-files-video-playing")
    # Audio and subtitles (Menu): English subtitles, drawn into the frames.
    q.key("compose")
    time.sleep(0.8)
    q.shot("17d-player-tracks")
    sub = mark()
    q.key("down", "down", "down", "ret")  # English, French, Off, [English subtitles], French file
    check(wait_for("tracks: Subtitle(Some(", 5, sub), "the subtitles were switched on")
    q.key("esc")
    time.sleep(1.0)
    q.shot("17e-player-subtitles")
    # The information panel: what plays and how, from the player's reports.
    q.key("down")
    time.sleep(1.2)
    q.shot("17b-player-info")
    q.key("down", "down")
    time.sleep(0.4)
    q.shot("17c-player-info-scrolled")
    q.key("esc")  # closes the panel, playback goes on
    check(wait_for("decoded to the end", 15, at), "the file decoded to its end")
    time.sleep(2.0)
    q.shot("18-files-after-video")
    # A file that isn't media: refused, Files stays.
    at = mark()
    q.key("up", "up", "ret", "down", "ret")  # Copper Coast > Copper Coast.mp4 (random bytes)
    check(wait_for("cannot open", 10, at), "a broken file is refused")
    time.sleep(1)
    q.shot("19-files-broken-file")
    q.cmd("device_del", id="stick0")
    check(wait_for("storage: sda1 removed", 10), "unplugged stick was unmounted")
    time.sleep(1)
    q.shot("16-files-removed")
    q.key("home")

    log = serial_text()
    # The simulated TV declares HDMI VRR, but virtio-gpu can't drive it, so
    # "Seamless only" was unavailable and Off keeps video at the user's 50 Hz.
    check("staying at 1080p 50 Hz for 23.976 fps content (setting: Off)" in log,
          "Seamless only unavailable without GPU VRR; Off keeps the chosen refresh rate")
    shown = sum(int(m.group(1)) for m in re.finditer(r"video: (\d+) frames shown", log))
    late = sum(int(m.group(1)) for m in re.finditer(r"frames shown, (\d+) dropped", log))
    check(shown >= 100, f"video frames reached the screen ({shown} shown, {late} dropped late)")
    m = re.search(r"Arrival at Dawn.*?decoded to the end: (\d+) video frames", log, re.S)
    # At least every frame once (switching subtitles decodes a few again).
    check(m is not None and int(m.group(1)) >= 280, f"the whole clip was decoded ({m.group(1) if m else 0} frames, 288 in the clip)")
    check("panicked" not in log and "exited with status" not in log and "killed by signal" not in log,
          "no service crashed")

    # Every toast of this run is in the notification history; Home showed
    # the unread count. Clear it, then power off through the power off
    # button.
    q.key("compose")
    time.sleep(0.5)
    q.shot("10-quick-notifications")
    q.key("down")
    time.sleep(0.3)  # sent at once, OK could land on the tile still focused
    q.key("ret")  # Clear all (focus goes back to the tiles)
    q.key("down")
    q.shot("10b-quick-power-off")
    q.key("ret")
    try:
        qemu.wait(timeout=15)
        check(True, "box powered off cleanly")
    except subprocess.TimeoutExpired:
        check(False, "box powered off cleanly")
finally:
    if qemu.poll() is None:
        qemu.kill()

# The setting must be on the data partition after a clean power off.
r = subprocess.run([os.path.join(HOST, "debugfs"), "-R", "cat /settings.toml", DATA],
                   capture_output=True, text=True)
check('match_frame_rate = "off"' in r.stdout, "setting persisted on the data partition")
check("ui_refresh_hz = 50.0" in r.stdout, "kept refresh rate persisted, the unanswered one not")
check(re.search(r'\[audio_devices\."usb:[0-9a-f]{4}:[0-9a-f]{4}:[^"]*"\]\nname = "[^"]*"\ndisplay_name = "kitchen"\nsurround = "stereo"', r.stdout) is not None,
      "the USB audio device's own setting and name persisted (Stereo, kitchen)")
r = subprocess.run([os.path.join(HOST, "debugfs"), "-R", "ls -l /iwd", DATA], capture_output=True, text=True)
check("TVOS-Test.psk" in r.stdout, "iwd saved the network on the data partition")

# Second boot: the box must start at the kept refresh rate. The first
# boot's log is kept as serial-boot1.log.
os.replace(SERIAL, os.path.join(OUT, "serial-boot1.log"))
qemu = subprocess.Popen([os.path.join(IMAGES, "run-qemu.sh"), "headless"],
                        stdout=open(SERIAL, "a"), stderr=subprocess.STDOUT, env=env)
try:
    check(wait_for("display: Virtual-1 1080p 50 Hz", 30), "next boot starts at 50 Hz")
    check(wait_for("wlan0: 192.168.77.10", 40), "next boot rejoins the saved Wi-Fi network by itself")
finally:
    qemu.kill()
    qemu.wait()

print(f"\n{len(failures)} failure(s); screenshots and serial log in {OUT}")
sys.exit(1 if failures else 0)
