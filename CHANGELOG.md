# Changelog

All notable changes to **FerrumDesk** will be documented in this file.

## [0.1.12] - 2026-12-09

### Added
- **GPU Hardware H.264 Encoding (NVENC / VA-API), Picked Automatically**:
  - `--video h264` now selects the encoder the way RustDesk and CrossDesk do, GPU first: **`h264_nvenc`** (NVIDIA) → **`h264_vaapi`** (Intel / AMD) → **`libx264`** → the built-in **OpenH264**. On NVENC/VA-API a 4K frame costs single-digit milliseconds, where every software encoder spends 20–40 ms — more than the whole 16.6 ms budget of 60 FPS.
  - NVENC is fed the captured BGR frames directly (no colour conversion on the CPU); VA-API gets I420 converted on all cores and uploaded to the GPU.
  - FFmpeg (`libavcodec` / `libavutil`) is `dlopen`ed at runtime exactly like PipeWire, so the binary **still has zero link-time dependencies** and supports FFmpeg 4.4 → 8.x (Ubuntu 22.04 through 25.04+). A host without FFmpeg simply uses OpenH264 with the same binary.
  - No FFmpeg struct layout is assumed blindly: settings go through AVOptions, the few fields without an option come from per-version tables verified against the release headers, and the table is checked at runtime against the loaded library. An unknown ABI refuses the hardware path instead of guessing.
  - `--video-encoder auto|nvenc|vaapi|libx264|openh264` (or `FERRUMD_VIDEO_ENCODER`) pins one encoder. `ferrumd --probe` opens every encoder for real — 4K60, then 1080p60 — and prints which work and why the others do not.
  - The session notice and `ServerStats.encoder_name` report the encoder in use; FerrumTerm's status bar shows it (e.g. "NVENC 硬件编码").
  - `H264Decoder::decode_into` decodes straight into a buffer the caller owns, so a client can hand decoded frames to its GPU upload without copying them.

### Measured end-to-end (8 vCPU host without a GPU — software encoders only)
Animated desktop on Xvfb, X11 backend, `fdp-cli bench --fps 60`, 10 s per run. `libx264` uses all cores and wins at every size, which is why it stays ahead of OpenH264 in the fallback order; the remaining gap to 60 FPS at 4K is the encoder plus the 16 ms software X11 capture of a 31 MiB frame, both of which hardware encoding and a compositor capture path (PipeWire / DMA-BUF) remove.

| Resolution | OpenH264 | libx264 |
| :--- | :--- | :--- |
| 1920×1080 | 52.6 FPS (encode 13.7 ms) | **58.0 FPS** (encode 9.4 ms) |
| 2560×1440 | 29.0 FPS (encode 23.5 ms) | **41.8 FPS** (encode 11.3 ms) |
| 3840×2160 | 11.6 FPS (encode 65.0 ms) | **25.2 FPS** (encode 18.8 ms) |

### Fixed
- **Decoded Video Was Displaced (Client Decoder Ignored Row Strides)**: OpenH264's decoder pads every picture — its stride is width + 64 at every resolution — but the I420→RGBA conversion read the planes as tightly packed rows. Each output row drifted into its neighbours and luma no longer lined up with chroma, so every H.264 picture was scrambled while still reporting the right dimensions (which is all the old test checked). The conversion now uses the strides the decoder reports, verified by a pixel-accuracy regression test at four resolutions.
- **H.264 Encoder Kept the Old Size After a Resolution Change**: an encoder is fixed to one geometry; it is now reopened (with a keyframe) whenever the captured size changes, instead of encoding a buffer it no longer matched.
- **`ferrumd` Ignored SIGTERM While a Session Was Running**: the shutdown signal was only listened for while waiting for a connection, so `kill` and `systemctl stop` had no effect for as long as a client was connected (and since the signal was consumed, for good). The handlers are now registered once for the process lifetime; a regression test signals a streaming server and waits for it to exit.

### Improved
- **A Failing Encoder Demotes Once, Not Every Frame**: a hardware or x264 encoder that fails mid-stream hands the session over to OpenH264, then to tiles — it is no longer re-probed on every frame.
- **Capture No Longer Copies Each 4K Frame Twice**: PipeWire frames are copied into recycled buffers and the frame handed to the encoder is returned to the pool afterwards, removing two 31 MiB allocations + copies per frame.

> Pair with **FerrumTerm v0.1.14** for the decoder fix and the encoder badge. On an NVIDIA host, install the proprietary driver (it provides `libnvidia-encode.so.1`) and the distro's FFmpeg runtime libraries, then run `./ferrumd --probe` to confirm NVENC opens at 4K60.

## [0.1.11] - 2026-12-09

### Changed
- **H.264 Is Now the Default, Backed by OpenH264 Instead of a Pure-Rust Encoder**:
  - The pure-Rust `rusty_h264` encoder was measured at **199.7 ms/frame on 4K desktop content (~5 FPS)** — unusable for real-time. It is replaced by Cisco **OpenH264** (BSD-2), the real-time-tuned encoder family RustDesk-class remote desktops rely on: **17.6 ms/frame on the same content (11.3×)**, with a ~7× smaller bitstream.
  - `--video h264` is now the **default**; `--video tiles` keeps the pixel-perfect tile path (crisp text, lowest bandwidth) for users who prefer it.
  - BGRA→I420 conversion is delegated to OpenH264's built-in converter (**6.4 ms** at 4K) instead of a hand-written loop (**41 ms**).
  - Encoder uses `CameraVideoRealTime` rather than `ScreenContentRealTime`: measured at 1080p, OpenH264's screen mode runs **single-threaded at 57 ms/frame** while the camera real-time mode scales across threads at **16 ms** (3.4×).
- **Wider In-Flight Window for Video Mode**: the frame-ack backpressure window was capped at 3 frames at 60 FPS, which serialized the capture→encode→decode→ack pipeline. Video mode now allows 6–12 frames in flight: **1080p 29.4 → 52.3 FPS**, **1440p 17.5 → 32.9 FPS** measured end-to-end.

### Measured end-to-end (virtual desktop, animated content)
| Resolution | Before | After |
| :--- | :--- | :--- |
| 1280×800 | 53.8 FPS | **58.4 FPS** |
| 1920×1080 | 29.4 FPS | **52.3 FPS** |
| 2560×1440 | 17.5 FPS | **32.9 FPS** |
| 3840×2160 | 8.4 FPS | **16.0 FPS** |

4K remains CPU-bound in the software encoder (~43 ms); hardware encoding is the next step.

## [0.1.10] - 2026-12-09

### Fixed
- **4K Wayland Stutter (PipeWire Frames Had No Damage Information)**:
  - PipeWire screencast frames carry no damage metadata, so every frame forced the encoder to extract and hash **every** tile of the screen — ~2040 tiles at 4K. The portal backend now derives damage rectangles by comparing 64 px blocks against the previous frame and passes them to the encoder, so unchanged regions are skipped entirely. Measured at 4K with a small moving region: **4.73 ms → 0.17 ms per frame (28×)**, and the emitted tile count drops from the full screen to just the changed blocks. When everything changed the full-frame signal is used; when nothing changed an empty list makes the encoder do no work.
  - Removed a full-scanout `clone()` performed on every captured frame (≈6.6 ms and 31 MiB at 4K) that existed only to cache the frame's width/height. Only the geometry is retained now.
- **Missing Damage Rectangles Made Static Regions Cost Full Frames**: the new block diff also means an idle desktop transmits nothing at all instead of re-hashing 2040 tiles per frame.

> Note: the client-side decode cost was the larger half of the 4K problem (≈106 ms/frame serial for ~1400 JPEG tiles). Fixed in FerrumTerm v0.1.12 with parallel tile decoding (measured 106 ms → 34 ms). Upgrade both ends.

## [0.1.9] - 2026-12-09

### Fixed
- **Zero-Frame Session When a Compositor Holds DRM Master (regression from v0.1.8)**:
  - v0.1.8 preferred DRM/KMS whenever an active CRTC could be *enumerated*. But `DRM_IOCTL_MODE_GETFB` additionally requires CAP_SYS_ADMIN or DRM master, which a running GNOME/KDE compositor holds: the node opens, one CRTC enumerates, and **every capture then fails** — the session streamed no frames at all and users had to pin `--backend wayland-portal` manually.
  - `has_active_scanout()` now performs the real `GETFB` (and releases the handle) instead of trusting enumeration, so the zero-prompt DRM path is only preferred when a framebuffer is genuinely obtainable. On a normal desktop the chain now leads with the portal again — **no manual backend pin needed**.
- **Runtime Capture Fallback (no more infinite retry of a broken backend)**:
  - A backend that initializes but repeatedly fails `capture_frame` is now abandoned after 20 consecutive errors and replaced by the next viable candidate, with a non-fatal `ErrorNotice` sent to the client and a refreshed display topology. Previously the server logged a warning and retried the same failing backend every 5 ms for the entire session. An explicit `--backend` pin is still honoured (no silent switching).

## [0.1.8] - 2026-12-09

### Changed
- **Zero-Prompt Wayland Capture: DRM Scanout First** (technique validated against RustDesk & CrossDesk sources):
  - On Wayland, `ferrumd` now tries **DRM/KMS scanout capture before the portal** whenever a CRTC is actually lit. Reading the scanout requires no user authorization and also works on the **lock screen** — this is how RustDesk (`libdrmtap`) and CrossDesk (`drmModeGetFB` + mmap) avoid the portal dialog. The portal remains the fallback for unprivileged sessions or when nothing is scanning out.
  - New `drm_kms::has_active_scanout()` probe distinguishes "DRM node exists" from "something is actually lit", so the zero-prompt path is only preferred when it can produce frames.
- **Portal ScreenCast-Only + Persistent Authorization**:
  - When kernel uinput injection is available, `ferrumd` now prefers a **ScreenCast-only** portal session, which supports `restore_token` + `persist_mode`: the user approves **once** and every later connection is prompt-free. Input is delivered through uinput (physical-device semantics, lock-screen capable) instead of the portal's input channel. The combined `RemoteDesktop` session — which cannot persist authorization — is now only a fallback. This mirrors RustDesk's root-service strategy and removes the repeated Wayland authorization prompts.

### Fixed
- **Lost First Input Events After Connecting**: a freshly created `/dev/uinput` device is not yet bound by udev/the compositor, so events written immediately were silently dropped. The device now settles for 400 ms before use (the same delay RustDesk measured on real panels).
- **Idle-Disabled Outputs Could Not Be Captured**: when a compositor powers down its outputs there is no scanout to read. `ferrumd` now nudges it awake with one net-zero relative pointer step (+1/−1) and re-enumerates CRTCs, throttled to once per 20 s so a genuinely monitor-less host is not nudged repeatedly.

## [0.1.7] - 2026-12-09

### Added
- **System-Service Mode: Real Desktop Direct Control (Zero Portal Prompts)**:
  - New `deploy/ferrumd-system.service` root systemd unit + `docs/SYSTEM_SERVICE.md`: attaches to the **real logged-in Xorg session** (pixel-identical to the physical monitor), no Xvfb, no separate virtual desktop, no Wayland portal dialog. Requires an X11 (Xorg) login session — the same GNOME/Ubuntu desktop, selected via the login-screen gear ("Ubuntu on Xorg").
  - X11 backend now prefers kernel `/dev/uinput` injection when evdev consumers exist (`/dev/input/event*`): physical-device semantics and **lock-screen input capability**, like RustDesk/ToDesk. Automatically falls back to XTest where evdev is absent (e.g. WSL2).
  - New `--auth-token-file <PATH>`: reads the BLAKE3 secret from a root-only file so it never appears in `ps` output (used by the system unit).
  - Verified end-to-end: root ferrumd captured a real Xorg session (`x11-shm`) and FDP keyboard injection typed into a live application (`REAL_SESSION_KEYBOARD_OK`).

## [0.1.6] - 2026-12-09

### Fixed
- **Stuttery Streaming After v0.1.5 (H.264 Now Opt-In)**:
  - v0.1.5 enabled the pure-Rust H.264 software encoder by default whenever the client advertised the capability; at desktop resolutions its per-frame full-screen encode cost exceeded the frame budget, producing visible stutter. H.264 is now **opt-in via `--video h264`**; the default `--video auto` keeps the rayon-parallel tile path (crisp text, low CPU). `ServerHello` no longer advertises `VIDEO_STREAM_H264` unless video mode is actually active, so clients can trust the negotiated capability set. Hardware (NVENC) backends on GPU servers can flip the default later without protocol changes.

## [0.1.5] - 2026-12-09

### Added
- **Pure-Rust H.264 Video Stream (FDP 1.1)**:
  - New `VideoFrame` wire message (`0x23`) carrying complete H.264 Annex-B access units, negotiated via the new `VIDEO_STREAM_H264` capability plus `CodecId::H264` (previously a reserved slot). `FDP_VERSION_MINOR` raised to `1`.
  - New `fdp-protocol::codec::h264` module built on the pure-Rust `rusty_h264` codec (BSD-2-Clause): BGRA/BGRX/RGBA → I420 conversion, zero-lookahead Constrained Baseline encoder (no B-frames, single reference, Fast preset) and matching decoder with I420 → RGBA output. Explicit IDR on first frame, keyframe requests and quality changes.
  - `ferrumd` streams H.264 whole frames when both ends negotiate the capability, and **automatically falls back to the hybrid tile encoder** on any encoder init/encode failure (odd resolutions, codec errors) with a forced tile keyframe — old clients keep working unchanged.
  - `fdp-client`: new `ClientEvent::Video` and `FdpClient::decode_video_and_ack` for H.264 decode + paced `FrameAck`.
- **Rayon Parallel Tile Encoding**:
  - `HybridTileEncoder::encode_frame` now extracts, hashes and encodes dirty tiles on a rayon worker pool (single extraction per tile, ordered commit of `prev_hashes` on the calling thread). Measured on 8 cores: 1080p full-frame ~120 FPS (was ~39), 1440p ~64 FPS (was ~22), 4K full-frame ~31 FPS (was ~8); partial-damage paths ~1.9–2.7× faster.

### Fixed
- **Post-Login Periodic Stalls (`clipboard`)**:
  - Clipboard polling moved off the capture/input thread into a bounded detached worker (at most one in flight); `wl-paste`/`xclip`/`xsel` helpers are now killed after a 250 ms budget instead of blocking frame delivery indefinitely when a desktop clipboard manager hangs.
- **Pointer Latency Under Load**: queued pointer-motion events are coalesced to the latest position (buttons/keys/scroll never dropped), capture-error retry reduced from 50 ms to 5 ms, and `Bgrx8888` tile extraction switched to bulk row `memcpy`.

## [0.1.4] - 2026-12-08

### Added & Improved
- **High-Refresh FDP Streaming up to 165 FPS**:
  - Raised the server-side FDP frame rate ceiling (`MAX_FPS`) from `120` to `165` FPS (covering 144 / 160 / 165 Hz displays) and updated `ferrumd --fps` default cap and `deploy/ferrumd.service` to `165` FPS (clients still negotiate down to their requested `preferred_fps`).
  - Negotiated `SPA_FORMAT_VIDEO_MAX_FRAMERATE` (`0x20005`) alongside `SPA_FORMAT_VIDEO_FRAMERATE` up to `165` FPS in `wayland-portal` PipeWire streams, allowing GNOME Mutter / KDE KWin to deliver high-refresh frames above their default 60 FPS cap.
  - Added `Condvar`-backed `wait_for_frame` wakeups for PipeWire, drift-free `next_frame_at` frame scheduling, and an adaptive in-flight `FrameAck` window (`3..=8` frames, scaling with target FPS) to eliminate phase aliasing and RTT starvation at 120–165 FPS.

## [0.1.3] - 2026-12-08

### Fixed
- **Wayland GNOME HiDPI / Fractional Scaling Pointer Reach (`wayland-portal`)**:
  - Tracked live negotiated PipeWire video pixel dimensions (`pixel_size`) alongside Portal `props["size"]` (`logical_size`) and targeted PipeWire stream pixel coordinates in `NotifyPointerMotionAbsolute`, fixing the right-side and bottom-edge unreachable cursor boundary caused by GNOME Mutter dividing incoming stream coordinates by the display scale factor (`scale-monitor-framebuffer` at 125% / 150% / 175% / 200%).
  - Added automatic drift-free, flicker-free `NotifyPointerMotion` relative-delta extension whenever `xdg-desktop-portal`'s `check_position` rejects absolute coordinates beyond `logical_size` (`Invalid position`), ensuring 100% edge-to-edge cursor reach across all scaling factors.

## [0.1.2] - 2026-12-08

### Fixed
- **Active Physical Desktop Protection (No Silent `virtual-xvfb` Hijack)**:
  - Prevented `ordered_backend_candidates` from silently falling back to a separate `virtual-xvfb` virtual desktop when an active physical Wayland or X11 desktop session is detected (automatic `virtual-xvfb` fallback now applies only to `Headless` servers, or when `--virtual-session` / `--backend virtual` is explicitly requested).
  - Sent fatal `ErrorNotice` frames over FDP (and flushed the stream) before closing when all live desktop backends fail, plus non-fatal `ErrorNotice` fallback notes after handshake so TCP clients such as FerrumTerm display the exact backend diagnostic reason directly in the UI.
- **Wayland GNOME 46–50 / KDE PipeWire & XDG Desktop Portal (`wayland-portal`)**:
  - Fixed `SPA_CHOICE_Flags` binary POD encoding in `spa_pod.rs` to emit the PipeWire-required two-element `(default, flags)` payload, resolving `SPA_PARAM_Buffers` (`MemFd` / `MemPtr`) negotiation failures on GNOME Mutter.
  - Pre-loaded `libpipewire-0.3.so.0` before triggering the interactive Portal authorization dialog so static `-musl` binaries or hosts missing `libpipewire-0.3-0` fail immediately with an actionable message.
  - Pre-activated `org.freedesktop.portal.Desktop` via `org.freedesktop.DBus.Peer.Ping` before subscribing to `Request::Response`, disabled property caching on transient Request proxies, added stale `restore_token` cleanup + retry on `SelectDevices`, queried `AvailableCursorModes`, added pure `ScreenCast` view-only fallback, added explicit `Session.Close()` on drop, and mapped `NotifyPointerMotionAbsolute` into Portal logical coordinates for GNOME HiDPI / fractional scaling.
- **Daemon Session Refresh**:
  - Refreshed `discover_session` per incoming TCP / Unix connection so long-running `ferrumd --listen` daemons automatically pick up newly logged-in, unlocked, or restarted graphical sessions, and exported `XDG_CURRENT_DESKTOP` / `XDG_SESSION_TYPE` into process env.

## [0.1.1] - 2026-12-08

### Fixed
- **Wayland GNOME / KDE Portal (`wayland-portal`)**:
  - Removed invalid `persist_mode` and `restore_token` arguments from `ScreenCast.SelectSources` inside combined `RemoteDesktop + ScreenCast` sessions (per XDG Desktop Portal spec, persistence belongs exclusively to `RemoteDesktop.SelectDevices`), fixing `SelectSources` rejection on Ubuntu 24.04 / 26.04 LTS GNOME Wayland.
  - Added `SPA_PARAM_Buffers` negotiation (`SPA_DATA_MemPtr | SPA_DATA_MemFd` with unconstrained hardware-aligned stride), DMA-BUF `DMA_BUF_IOCTL_SYNC` read synchronization, 0-byte/corrupted PipeWire chunk skipping, stale `restore_token` cleanup, and bounded D-Bus Portal timeouts.
  - Added `zvariant` unit test coverage for `a(ua{sv})` Portal stream parsing and `ObjectPath` `session_handle` decoding.
- **X11 XRandR & Xwayland Black-Screen Prevention (`x11`)**:
  - Fixed `X11Capturer::resize_display` reusing stale `config_timestamp` after disabling CRTC (`INVALID_CONFIG_TIME` blank screen), added same-size short-circuit, automatic CRTC rollback on rejected modes, and restricted handshake `initial_width/height` resize to `VIRTUAL_DISPLAY` backends only.
  - Added automatic **Xwayland** detection (`XWAYLAND` extension & RandR output names) so `ferrumd` never silently streams an all-black Xwayland root window on Wayland desktops.
  - Added periodic full-frame XXH3-64 hash sweeps so composited X11 desktops and late-starting virtual WMs never freeze on an empty `XDamage` black frame.
- **Root SSH Session Discovery & Headless Virtual Sessions (`discover`, `virtual-xvfb`)**:
  - Allowed `root` (`uid == 0`) SSH sessions to discover active UID ≥ 1000 graphical environments and `XAUTHORITY`, prioritizing zero-prompt `DRM/KMS` capture on Wayland.
  - Reordered virtual session auto-launch to prefer full desktop environments (`startxfce4`, `mate-session`, `cinnamon-session`, `startlxqt`, `startlxde`, `icewm-session`) with `dbus-run-session` and sanitized X11 env, painted a clean slate-blue Xvfb root backdrop (`0x1B263B`), and auto-launched a starter terminal when only a bare WM or bare Xvfb is installed.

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
