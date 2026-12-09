# FerrumDesk

**English** | [简体中文](README_ZH.md)

[![CI](https://github.com/wolfmarine2/FerrumDesk/actions/workflows/ci.yml/badge.svg)](https://github.com/wolfmarine2/FerrumDesk/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-100%25%20Pure%20Native-orange.svg)](https://www.rust-lang.org/)
[![Protocol](https://img.shields.io/badge/Protocol-FDP%20v1-0078D6.svg)](docs/PROTOCOL.md)

**FerrumDesk** is the pure-Rust Linux remote desktop server (`ferrumd`) and wire protocol stack (**FDP — Ferrum Desktop Protocol**), designed as the high-performance, zero-install companion backend for **[FerrumTerm](https://github.com/wolfmarine2/ferrumterm)**.

Upload the single self-contained `ferrumd` binary over SSH to `/tmp/ferrumd` and launch `/tmp/ferrumd --stdio` — **no `libX11`, `libxcb`, `libdbus`, `libwayland-client`, `libpipewire`, or `libdrm` compile-time shared library dependencies**, automatic SSH graphical session discovery, and broad compatibility across X11, Wayland, DRM/KMS, and headless Linux servers.

---

## Key Features

### Broad Linux Desktop Environment Compatibility
- **X11 (Xorg)** *(GNOME-X11, KDE-X11, XFCE, MATE, Cinnamon, LXQt, LXDE, i3, Openbox, Deepin DDE, UKUI Kylin, Budgie, Unity)*:
  - 100% pure-Rust `x11rb` wire client with **MIT-SHM** zero-copy capture, **XDamage** dirty-rectangle tracking, **XRandR** multi-monitor topology & dynamic resolution resizing, **XFixes** hardware cursor capture, and **XTest** mouse/keyboard/Unicode injection.
- **Wayland (GNOME Mutter, KDE Plasma KWin, COSMIC, Deepin/UKUI Wayland)**:
  - Pure-Rust `zbus` client for **`org.freedesktop.portal.RemoteDesktop` + `ScreenCast`** with persistent `restore_token` caching (approve once, reconnect seamlessly).
  - Pure-Rust SPA POD builder/parser + runtime **`dlopen("libpipewire-0.3.so.0")`** PipeWire stream receiver (zero link-time PipeWire dependency).
- **Wayland wlroots Direct** *(Sway, Hyprland, LabWC, Wayfire, River)*:
  - Pure-Rust `wayland-client` wire implementation of `zwlr_screencopy_manager_v1` (with `memfd` shared memory & damage tracking), `zwlr_virtual_pointer_manager_v1`, and `zwp_virtual_keyboard_v1` — **zero permission popups**.
- **DRM/KMS + `/dev/uinput` Fallback**:
  - Pure-Rust Linux kernel `ioctl` framebuffer capture (`/dev/dri/card*`) and virtual keyboard/pointer injection (`/dev/uinput`) for login screens, consoles, or privileged sessions.
- **Headless / Server Virtual Desktop (`--virtual-session`)**:
  - Automatically launches a private `Xvfb` virtual desktop (and optional lightweight WM/DE) with full MIT-SHM + XDamage + XRandR dynamic resize and automatic child teardown on disconnect.

### Zero-Install SSH Experience
- **Automatic SSH Session Discovery**: Reconstructs `DISPLAY`, `XAUTHORITY`, `WAYLAND_DISPLAY`, `XDG_RUNTIME_DIR`, `DBUS_SESSION_BUS_ADDRESS`, and `XDG_CURRENT_DESKTOP` from `/proc`, `/run/user/$UID`, and `/tmp/.X11-unix` when spawned inside a bare SSH `exec` channel.
- **Triple Transport Support**: `--stdio` (direct SSH channel multiplexing), `--listen <ADDR>` (TCP daemon or ephemeral `127.0.0.1:0` with JSON ready banner for SSH `-L`), and `--unix <PATH>`.
- **Zero-Orphan Hygiene**: Linux `PR_SET_PDEATHSIG(SIGTERM)` guard kills `ferrumd` immediately if the parent SSH connection drops; `--self-cleanup` removes `/tmp/ferrumd` on exit.

### Ferrum Desktop Protocol (FDP v1) & Hybrid Tile Codec
- **Content-Adaptive Hybrid Encoding** *(100% pure Rust, zero external C codecs)*:
  - **XXH3-64 dirty-tile skip** (0 bytes sent for unchanged 64×64 tiles).
  - **`SolidFill`** (4 bytes for uniform background/terminal tiles).
  - **Lossless UI/Text (`QOI` / `LZ4` / `Zstd`)** for razor-sharp fonts in terminals and editors.
  - **Adaptive `JPEG`** for high-entropy photos, wallpapers, and video regions.
- **Whole-Frame H.264 Video with GPU Encoding** *(default video mode, `--video h264`)*:
  - The encoder is picked per host, GPU first, the same way RustDesk / CrossDesk do it: **`h264_nvenc`** (NVIDIA — takes BGR frames directly, so no colour conversion on the CPU), **`h264_vaapi`** (Intel / AMD), **`libx264`**, and finally the built-in **OpenH264**, which works anywhere. `--video tiles` keeps the pixel-perfect tile path.
  - FFmpeg is `dlopen`ed at runtime just like PipeWire (FFmpeg 4.4 → 8.x), so the binary keeps **zero link-time dependencies**: on a host without FFmpeg it simply uses OpenH264.
  - `--video-encoder auto|nvenc|vaapi|libx264|openh264` pins one encoder, and `ferrumd --probe` actually opens every encoder and reports which ones work at 4K60 — with the reason for the ones that do not.
  - Requirements for GPU encoding: the vendor driver (NVIDIA: `libnvidia-encode.so.1` from the proprietary driver; Intel / AMD: a VA-API driver plus `/dev/dri/renderD*`) and the distro's FFmpeg runtime libraries (`libavcodec` / `libavutil`).
- **Windows ↔ Linux Key Fidelity**: Built-in `Win32 VK_*` ↔ `X11 KeySym` ↔ `Linux evdev` translation table in `fdp-protocol::keysym`, plus UTF-8 `TextInput` for CJK IME input and bidirectional clipboard sync.
- **Optional BLAKE3 Challenge-Response Auth**: `--auth-token` protects TCP daemon deployments.

---

## Workspace Layout

```text
FerrumDesk/
├── crates/
│   ├── fdp-protocol/     # Pure-Rust cross-platform FDP v1 wire framing, auth, keymap & hybrid codecs
│   ├── ferrumd/          # Single-binary Linux remote desktop daemon (X11 / Wayland / DRM / Virtual)
│   └── fdp-client/       # Pure-Rust cross-platform async client library (for FerrumTerm) + fdp-cli
├── docs/
│   ├── ARCHITECTURE.md   # Architecture, zero-dep strategy & full Linux DE compatibility matrix
│   └── PROTOCOL.md       # FDP v1 wire protocol specification & FerrumTerm integration guide
├── deploy/
│   ├── ferrumd.service           # systemd user unit for persistent daemon mode
│   └── ferrumd-ssh-bootstrap.sh  # Reference SSH upload + --stdio launch script
└── .github/workflows/
    ├── ci.yml            # CI checks, unit tests, Xvfb E2E & zero-dep verification
    └── release.yml       # Automated multi-arch binary release on v* tags
```

---

## Quick Start

### Build from Source

```bash
git clone https://github.com/wolfmarine2/FerrumDesk.git
cd FerrumDesk

# Build release binaries: target/release/ferrumd and target/release/fdp-cli
cargo build --workspace --release

# Run all unit & live Xvfb end-to-end integration tests
cargo test --workspace
```

### Probe Host Linux Desktop Compatibility

```bash
ferrumd --probe
ferrumd --probe --json
```

### Run `ferrumd`

```bash
# 1. On-demand over SSH stdio (recommended for FerrumTerm)
/tmp/ferrumd --stdio --self-cleanup

# 2. Local TCP mode with ephemeral port + BLAKE3 token auth
ferrumd --listen 127.0.0.1:0 --once --json --auth-token "my-secret"

# 3. Headless Linux server private virtual desktop
ferrumd --listen 127.0.0.1:14900 --virtual-session --geometry 1440x900
```

### Test with `fdp-cli`

```bash
# Capture a screenshot over a spawned virtual stdio session
fdp-cli --stdio "target/release/ferrumd --stdio --virtual-session" screenshot --out desktop.png

# Inspect remote host capabilities & benchmark FPS/bandwidth
fdp-cli --tcp 127.0.0.1:14900 info
fdp-cli --tcp 127.0.0.1:14900 bench --seconds 5
```

---

## License

Licensed under the [MIT License](LICENSE).
