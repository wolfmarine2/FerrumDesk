pub mod pipewire;
pub mod portal;
pub mod spa_pod;

use std::time::Duration;

use anyhow::{Context, Result};
use fdp_protocol::{
    Capabilities, DisplayInfo, KeyEvent, PointerButton, PointerMove, PointerScroll,
};

use crate::backend::clipboard_cli::{read_clipboard_via_cli, write_clipboard_via_cli};
use crate::backend::wayland_portal::pipewire::{PipeWireApi, PipeWireReceiver};
use crate::backend::wayland_portal::portal::PortalSession;
use crate::backend::{CapturedFrame, DesktopBackend};
use crate::session::SessionContext;

/// Wayland XDG Desktop Portal + runtime-loaded PipeWire backend.
///
/// Works seamlessly across GNOME (Mutter), KDE Plasma (KWin), COSMIC, Ubuntu Wayland,
/// Fedora Wayland, Debian Wayland, and other freedesktop portal compositors with zero
/// compile-time `libdbus` or `libpipewire` link dependencies.
/// Kernel uinput injection is usable only when both the creator node and the evdev consumer side
/// exist. WSL2 exposes `/dev/uinput` but has no `/dev/input/event*`, so it must not be preferred.
pub(crate) fn uinput_available() -> bool {
    let evdev_present = std::fs::read_dir("/dev/input")
        .map(|entries| {
            entries.flatten().any(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with("event"))
            })
        })
        .unwrap_or(false);
    evdev_present
        && std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/uinput")
            .is_ok()
}

/// Derive dirty rectangles between two full frames by comparing 64-pixel tile blocks.
///
/// PipeWire screencast frames carry no damage metadata, so without this the encoder hashes every
/// tile of the screen on every frame. A block-granular comparison is a single linear memory scan
/// (cheap, no per-tile allocation) and lets the encoder skip unchanged regions entirely.
/// Returns `None` when the whole screen changed, which is the cheapest signal for a full refresh.
fn diff_damage_rects(
    previous: &[u8],
    current: &[u8],
    stride: usize,
    width: u16,
    height: u16,
) -> Option<Vec<fdp_protocol::codec::Rect>> {
    use fdp_protocol::codec::Rect;
    const BLOCK: usize = 64;

    if previous.len() < current.len() || stride < usize::from(width) * 4 {
        return None;
    }

    let blocks_x = usize::from(width).div_ceil(BLOCK);
    let blocks_y = usize::from(height).div_ceil(BLOCK);
    let mut dirty = Vec::new();

    for by in 0..blocks_y {
        let y0 = by * BLOCK;
        let y1 = (y0 + BLOCK).min(usize::from(height));
        for bx in 0..blocks_x {
            let x0 = bx * BLOCK;
            let x1 = (x0 + BLOCK).min(usize::from(width));
            let row_bytes = (x1 - x0) * 4;

            let mut changed = false;
            'rows: for y in y0..y1 {
                let off = y * stride + x0 * 4;
                if off + row_bytes > current.len() || off + row_bytes > previous.len() {
                    changed = true;
                    break;
                }
                let cur = &current[off..off + row_bytes];
                let prev = &previous[off..off + row_bytes];
                if cur != prev {
                    changed = true;
                    break 'rows;
                }
            }

            if changed {
                dirty.push(Rect {
                    x: x0 as u16,
                    y: y0 as u16,
                    width: (x1 - x0) as u16,
                    height: (y1 - y0) as u16,
                });
            }
        }
    }

    // Everything moved: a full-frame signal is smaller and faster than a huge rect list.
    if dirty.len() >= blocks_x * blocks_y {
        return None;
    }
    if dirty.is_empty() {
        // Nothing changed: an empty list makes the encoder skip all work for this frame.
        return Some(Vec::new());
    }
    Some(dirty)
}

pub struct WaylandPortalBackend {
    portal: PortalSession,
    receiver: PipeWireReceiver,
    /// Kernel-level injector used when the portal session is ScreenCast-only (no portal input).
    uinput: Option<crate::backend::drm_kms::uinput::UinputDevice>,
    /// Last frame geometry only (width, height) — never the pixels, to avoid a full-screen copy.
    last_frame_size: Option<(u16, u16)>,
    /// Previous frame pixels, kept solely to derive damage rectangles between PipeWire frames.
    previous_pixels: Option<Vec<u8>>,
    last_clipboard: Option<String>,
}

impl WaylandPortalBackend {
    pub fn connect(_ctx: &SessionContext) -> Result<Self> {
        // Pre-load PipeWire BEFORE triggering the interactive XDG Desktop Portal dialog so
        // static-musl builds or hosts missing `libpipewire-0.3.so.0` fail immediately with
        // a clear actionable message instead of prompting the user first.
        let pw_api = PipeWireApi::load()?;
        let (portal, pw_fd) = PortalSession::open()?;
        let primary = portal
            .streams
            .first()
            .context("Portal session did not expose any monitor stream")?;
        let receiver = PipeWireReceiver::connect_with_api(
            pw_api,
            pw_fd,
            primary.node_id,
            primary.display.id,
            u32::from(crate::config::MAX_FPS),
        )?;

        // ScreenCast-only sessions carry no portal input channel; drive the desktop through
        // kernel uinput instead (physical-device semantics, lock-screen capable).
        let uinput = if portal.has_input {
            None
        } else {
            crate::backend::drm_kms::uinput::UinputDevice::open().ok()
        };

        Ok(Self {
            portal,
            receiver,
            uinput,
            last_frame_size: None,
            previous_pixels: None,
            last_clipboard: None,
        })
    }
}

impl DesktopBackend for WaylandPortalBackend {
    fn name(&self) -> &'static str {
        "wayland-portal-pipewire"
    }

    fn capabilities(&self) -> Capabilities {
        let mut caps = Capabilities::all_standard();
        caps = Capabilities(caps.0 & !Capabilities::DYNAMIC_RESIZE);
        caps
    }

    fn displays(&mut self) -> Result<Vec<DisplayInfo>> {
        let mut displays: Vec<DisplayInfo> = self
            .portal
            .streams
            .iter()
            .map(|s| s.display.clone())
            .collect();
        // Update reported geometry once PipeWire delivers negotiated stream dimensions
        if let Some((width, height)) = self.last_frame_size {
            if let Some(d) = displays.first_mut() {
                d.width = width;
                d.height = height;
            }
        }
        Ok(displays)
    }

    fn capture_frame(&mut self, _display_id: Option<u32>) -> Result<Option<CapturedFrame>> {
        if let Some(mut frame) = self.receiver.take_latest_frame() {
            self.portal
                .update_stream_pixel_size(frame.display_id, frame.width, frame.height);
            // Remember only the geometry: cloning the whole scanout here cost ~6.6 ms and 31 MiB
            // per frame at 4K for two numbers.
            self.last_frame_size = Some((frame.width, frame.height));
            // PipeWire delivers raw frames with no damage information, so the encoder would hash
            // every tile of a 4K screen on every frame (~2040 tiles). Derive damage from the
            // previous frame instead: unchanged regions are then skipped entirely. The previous
            // frame's buffer has done its job here and goes back to PipeWire's pool.
            frame.damage_rects = None;
            if let Some(previous) = self.previous_pixels.take() {
                frame.damage_rects = diff_damage_rects(
                    &previous,
                    &frame.pixels,
                    frame.stride_bytes,
                    frame.width,
                    frame.height,
                );
                self.receiver.recycle_buffer(previous);
            }
            return Ok(Some(frame));
        }
        Ok(None)
    }

    fn recycle_frame(&mut self, frame: CapturedFrame) {
        // The frame just encoded becomes the reference for the next frame's damage diff; the
        // buffer it replaces is free for PipeWire to reuse.
        if let Some(previous) = self.previous_pixels.replace(frame.pixels) {
            self.receiver.recycle_buffer(previous);
        }
    }

    fn wait_for_frame(&mut self, timeout: Duration) -> bool {
        self.receiver.wait_for_frame(timeout)
    }

    fn inject_pointer_move(&mut self, ev: PointerMove) -> Result<()> {
        if let Some(ref mut u) = self.uinput {
            return u.pointer_move(ev);
        }
        self.portal.notify_pointer_move(ev)
    }

    fn inject_pointer_button(&mut self, ev: PointerButton) -> Result<()> {
        if let Some(ref mut u) = self.uinput {
            return u.pointer_button(ev);
        }
        self.portal.notify_pointer_button(ev)
    }

    fn inject_pointer_scroll(&mut self, ev: PointerScroll) -> Result<()> {
        if let Some(ref mut u) = self.uinput {
            return u.pointer_scroll(ev);
        }
        self.portal.notify_pointer_scroll(ev)
    }

    fn inject_key(&mut self, ev: KeyEvent) -> Result<()> {
        if let Some(ref mut u) = self.uinput {
            return u.key_event(ev);
        }
        self.portal.notify_key(ev)
    }

    fn read_clipboard_text(&mut self) -> Result<Option<String>> {
        let text = read_clipboard_via_cli(true)?;
        if let Some(ref t) = text {
            if self.last_clipboard.as_deref() == Some(t.as_str()) {
                return Ok(None);
            }
        }
        Ok(text)
    }

    fn write_clipboard_text(&mut self, text: &str) -> Result<()> {
        self.last_clipboard = Some(text.to_string());
        write_clipboard_via_cli(text, true)
    }
}

#[cfg(test)]
mod tests {
    use super::diff_damage_rects;

    #[test]
    fn identical_frames_report_no_damage() {
        let frame = vec![7u8; 128 * 128 * 4];
        let rects = diff_damage_rects(&frame, &frame, 128 * 4, 128, 128);
        // Empty rect list signals "nothing changed" so the encoder skips all tiles.
        assert_eq!(rects.as_deref().map(|r| r.len()), Some(0));
    }

    #[test]
    fn single_block_change_is_localized() {
        let mut prev = vec![0u8; 256 * 256 * 4];
        let mut cur = prev.clone();
        // Touch one pixel inside the block at (64..128, 64..128).
        let off = (100 * 256 + 100) * 4;
        cur[off] = 255;

        let rects = diff_damage_rects(&prev, &cur, 256 * 4, 256, 256).expect("partial damage");
        assert_eq!(rects.len(), 1);
        let r = rects[0];
        assert_eq!((r.x, r.y), (64, 64));
        assert!(
            rects.len() < 16,
            "must not mark the whole screen: {rects:?}"
        );
        let _ = &mut prev;
    }

    #[test]
    fn full_screen_change_returns_none_for_keyframe_signal() {
        let prev = vec![0u8; 128 * 128 * 4];
        let cur = vec![9u8; 128 * 128 * 4];
        assert!(diff_damage_rects(&prev, &cur, 128 * 4, 128, 128).is_none());
    }

    #[test]
    fn mismatched_buffers_are_refused() {
        let prev = vec![0u8; 16];
        let cur = vec![0u8; 128 * 128 * 4];
        assert!(diff_damage_rects(&prev, &cur, 128 * 4, 128, 128).is_none());
    }
}
