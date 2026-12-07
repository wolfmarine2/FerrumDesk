# Ferrum Desktop Protocol (FDP v1) Specification

**Protocol Magic**: `FDP1` (`0x46 0x44 0x50 0x31`)  
**Version**: `1.0`  
**Byte Order**: Little-Endian  
**Reference Implementation**: [`crates/fdp-protocol`](../crates/fdp-protocol)

---

## 1. Design Goals

FDP is a lightweight, binary-framed remote desktop protocol purpose-built as the Linux companion protocol for **[FerrumTerm](https://github.com/wolfmarine2/ferrumterm)**:

1. **Zero-install SSH tunneling (`--stdio`)**: Works directly over an authenticated SSH `exec` channel (`/tmp/ferrumd --stdio`) with zero extra firewall ports and zero duplicate encryption overhead.
2. **Low-latency desktop clarity**: 64×64 content-adaptive hybrid tiles preserve pixel-perfect lossless fonts in terminals and IDEs (`SolidFill` / `QOI` / `LZ4` / `Zstd`), while smoothly applying adaptive `JPEG` to photographic/video regions.
3. **Cross-platform key fidelity**: Every `KeyEvent` carries both X11 `KeySym` and Linux `evdev` keycodes (plus a built-in Win32 `VK_*` mapper in `fdp-protocol::keysym`), so Windows `FerrumTerm` works reliably across X11, Wayland Portal, wlroots virtual keyboards, and `/dev/uinput`.
4. **Forward extensibility**: Control messages use JSON payloads inside binary envelopes, while codec IDs `16..=31` are reserved for future hardware/software video streams (`H264`, `Vp8`, `Av1`, `Hevc`) without bumping the wire framing format.

---

## 2. Wire Frame Envelope

Every message on the wire is prefixed by a fixed **12-byte header**:

```text
 0                   1                   2                   3
 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                      Magic ("FDP1")                           |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|   MsgType     |     Flags     |        Channel (u16 LE)       |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                     PayloadLength (u32 LE)                    |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                     Payload (PayloadLength bytes) ...         |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
```

- **Maximum `PayloadLength`**: `32 MiB` (`33,554,432` bytes).
- **Flags**:
  - `0x01`: `KEYFRAME` (full display refresh)
  - `0x02`: `URGENT` (interactive mouse/keyboard input)
- **Logical Channels**:
  - `0`: Control
  - `1`: Video / Display (`FrameUpdate`, `FrameAck`)
  - `2`: Input (`PointerMove`, `PointerButton`, `PointerScroll`, `KeyEvent`, `TextInput`)
  - `3`: Clipboard
  - `4`: Cursor
  - `5`: Audio *(reserved)*
  - `6`: File Transfer *(reserved)*

---

## 3. Message Types

| ID | Name | Direction | Encoding | Purpose |
| :--- | :--- | :--- | :--- | :--- |
| `0x01` | `ClientHello` | C → S | JSON | Protocol version, supported codecs, capabilities, preferred FPS/quality, optional virtual geometry |
| `0x02` | `ServerHello` | S → C | JSON | Negotiated codecs/caps, backend name, detected DE/display server, monitor topology, `auth_required` |
| `0x03` | `AuthChallenge` | S → C | JSON | 32-byte random nonce + realm (only when `--auth-token` is enabled) |
| `0x04` | `AuthResponse` | C → S | JSON | 32-byte BLAKE3 keyed MAC over `"fdp1-nonce:" || nonce` |
| `0x05` | `AuthResult` | S → C | JSON | `{ accepted: bool, reason: String }` |
| `0x10` | `DisplayTopology` | S → C | JSON | Updated monitor layout after hotplug or dynamic XRandR resize |
| `0x11` | `SelectDisplay` | C → S | JSON | Switch active display ID (`null` = primary) |
| `0x12` | `ResizeRequest` | C → S | JSON | Request dynamic display resize (`width`, `height`, `scale_millifactor`) |
| `0x13` | `QualityHint` | C → S | JSON | Live adjustment of FPS, quality, lossless-text preference, or keyframe request |
| `0x20` | `FrameUpdate` | S → C | Binary | Incremental or keyframe list of dirty [`EncodedTile`]s |
| `0x21` | `FrameAck` | C → S | Binary | Client frame acknowledgment (`frame_id: u64`, `decode_time_us: u32`) for backpressure pacing |
| `0x22` | `CursorUpdate` | S → C | Binary | Cursor visibility, hash, `(x, y)`, hotspot, and optional straight RGBA8888 sprite |
| `0x30` | `PointerMove` | C → S | Binary | `display_id`, pixel `(x, y)`, and `[0..65535]` normalized `(nx, ny)` |
| `0x31` | `PointerButton` | C → S | Binary | `button: u8` (`1=Left, 2=Middle, 3=Right, 4=Back, 5=Forward`), `pressed: u8` |
| `0x32` | `PointerScroll` | C → S | Binary | `dx: i16`, `dy: i16` (`120` = 1 notch), `smooth: u8` |
| `0x33` | `KeyEvent` | C → S | Binary | `keysym: u32`, `evdev_keycode: u32`, `pressed: u8`, `modifiers: u16` |
| `0x34` | `TextInput` | C → S | JSON | Direct UTF-8 text injection (IME / CJK) |
| `0x40` | `ClipboardUpdate` | C ↔ S | Binary | MIME type + sequence + raw UTF-8/image payload |
| `0x50` | `Ping` | C ↔ S | Binary | `nonce: u64`, `timestamp_us: u64` |
| `0x51` | `Pong` | C ↔ S | Binary | Echo of `Ping` |
| `0x52` | `ServerStats` | S → C | JSON | Periodic telemetry (`fps_x10`, `capture_us`, `encode_us`, `kbps`, `dirty_tile_ratio_pct`) |
| `0x7E` | `ErrorNotice` | S → C | JSON | Fatal or non-fatal diagnostic error |
| `0x7F` | `Disconnect` | C ↔ S | JSON | Graceful session termination with reason |

---

## 4. Codec Registry (`CodecId`)

| ID | Codec | Category | Description |
| :--- | :--- | :--- | :--- |
| `0` | `Raw` | Lossless | Raw BGRA8888 pixels (`width * height * 4` bytes) |
| `1` | `SolidFill` | Lossless | 4-byte BGRA solid color fill (0.02% size on blank tiles) |
| `2` | `Qoi` | Lossless | Pure-Rust QOI opcodes directly on BGRA pixels (crisp UI & fonts) |
| `3` | `Lz4` | Lossless | `lz4_flex` size-prepended compressed BGRA pixels (ultra-low latency) |
| `4` | `Zstd` | Lossless | Zstd level-1 compressed BGRA pixels (high WAN ratio) |
| `5` | `Jpeg` | Lossy | Pure-Rust adaptive-quality JPEG (high-entropy photo/video tiles) |
| `16` | `H264` | *Reserved* | Future H.264 Annex-B NAL stream |
| `17` | `Vp8` | *Reserved* | Future VP8 video stream |
| `18` | `Av1` | *Reserved* | Future AV1 OBU video stream |
| `19` | `Hevc` | *Reserved* | Future H.265/HEVC NAL stream |

---

## 5. Integrating into FerrumTerm (Windows Rust Client)

`fdp-protocol` and `fdp-client` have **zero Linux-specific dependencies** and compile natively on Windows. In `FerrumTerm`'s `proto-ssh`, once `/tmp/ferrumd` is uploaded via SFTP and launched over a `russh` exec channel:

```rust
use fdp_client::{ClientConfig, ClientEvent, ClientFramebuffer, FdpClient};

// 1. Open an SSH exec channel running `/tmp/ferrumd --stdio` (or with `--virtual-session`)
let ssh_stream = channel.into_stream();

// 2. Connect FDP directly over the SSH channel — zero extra ports, zero duplicate TLS!
let mut client = FdpClient::connect_stream(
    ssh_stream,
    ClientConfig {
        client_name: "FerrumTerm/0.1.4".into(),
        preferred_fps: 60,
        preferred_quality: 85,
        ..Default::default()
    },
)
.await?;

// 3. Receive incremental tiles and upload dirty regions to egui/OpenGL texture
let mut fb = ClientFramebuffer::new();
while let Ok(event) = client.next_event().await {
    if let ClientEvent::Frame(frame) = event {
        let dirty_rects = client.decode_and_ack(&frame, &mut fb).await?;
        // Upload `fb.rgba` (or `dirty_rects` subregions) to egui::TextureHandle!
    }
}
```
