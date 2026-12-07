# Changelog

All notable changes to **FerrumDesk** will be documented in this file.

## [0.1.0] - 2026-12-07

### Added
- **FDP v1 Protocol (`fdp-protocol`)**:
  - 12-byte little-endian binary wire framing with logical channels (`Control`, `Video`, `Input`, `Clipboard`, `Cursor`, plus reserved `Audio` and `FileTransfer`).
  - Content-adaptive hybrid tile encoder/decoder: XXH3-64 dirty-tile skip, 4-byte `SolidFill`, pure-Rust `QOI`, `LZ4`, `Zstd`, adaptive pure-Rust `JPEG`, plus reserved codec slots for `H264`, `Vp8`, `Av1`, and `Hevc`.
  - Cross-platform key mapping (`Win32 VK_*` ↔ `X11 KeySym` ↔ `Linux evdev`) and BLAKE3 challenge-response authentication.
- **Linux Remote Desktop Daemon (`ferrumd`)**:
  - Zero-link-dependency single binary (no compile-time `libX11`, `libxcb`, `libdbus`, `libwayland-client`, `libpipewire`, or `libdrm`).
  - Automatic SSH-context graphical session discovery (`/proc`, `/run/user/$UID`, `/tmp/.X11-unix`, `Xauthority`) and `--probe [--json]` diagnostics.
  - Multi-DE backend matrix with graceful fallback:
    - Pure-Rust X11 (`x11rb` + MIT-SHM + XDamage + XRandR + XFixes + XTest)
    - Pure-Rust Wayland wlroots direct (`zwlr_screencopy` + `zwlr_virtual_pointer` + `zwp_virtual_keyboard`)
    - Pure-Rust Wayland XDG Desktop Portal (`zbus` + persistent `restore_token` + runtime `dlopen` PipeWire receiver)
    - Pure-Rust Linux DRM/KMS + `/dev/uinput` fallback
    - Headless virtual desktop session (`Xvfb` + auto WM/DE + clean teardown)
  - `--stdio`, `--listen`, and `--unix` transports with `PR_SET_PDEATHSIG` parent-death guard and optional `/tmp` `--self-cleanup`.
- **Cross-Platform Client (`fdp-client` + `fdp-cli`)**:
  - Async `FdpClient::connect_stream` ready for direct integration into `FerrumTerm`'s `russh` channels.
  - Incremental RGBA8888 `ClientFramebuffer` with dirty-rect reporting, cursor tracking, and PNG export.
  - `fdp-cli` (`info`, `screenshot`, `bench`) diagnostic CLI.
