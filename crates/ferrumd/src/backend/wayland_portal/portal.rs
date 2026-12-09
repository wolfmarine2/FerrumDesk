//! Pure-Rust `zbus` client for `org.freedesktop.portal.RemoteDesktop` + `ScreenCast`
//! covering GNOME (Mutter), KDE Plasma (KWin), COSMIC, and other portal-enabled Wayland DEs.
//!
//! Persists the Portal `restore_token` under `$XDG_STATE_HOME/ferrumd/portal-restore.json`
//! so subsequent reconnects from FerrumTerm skip redundant user approval dialogs!

use std::cell::Cell;
use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use fdp_protocol::{DisplayInfo, KeyEvent, MouseButton, PointerButton, PointerMove, PointerScroll};
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};
use zbus::blocking::proxy::Builder as ProxyBuilder;
use zbus::blocking::{Connection, Proxy};
use zbus::proxy::CacheProperties;
use zbus::zvariant::{OwnedFd as ZOwnedFd, OwnedObjectPath, OwnedValue, Value};

const PORTAL_DEST: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const IFACE_REMOTE_DESKTOP: &str = "org.freedesktop.portal.RemoteDesktop";
const IFACE_SCREEN_CAST: &str = "org.freedesktop.portal.ScreenCast";
const IFACE_REQUEST: &str = "org.freedesktop.portal.Request";
const IFACE_SESSION: &str = "org.freedesktop.portal.Session";
const IFACE_DBUS_PEER: &str = "org.freedesktop.DBus.Peer";

static TOKEN_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PortalRestoreState {
    restore_token: String,
}

#[derive(Debug, Clone)]
pub struct PortalStreamInfo {
    pub node_id: u32,
    pub display: DisplayInfo,
    /// Logical coordinate size reported by the Portal (`props["size"]`).
    pub logical_size: Option<(u32, u32)>,
    /// Actual PipeWire negotiated video stream pixel dimensions (`frame.width x frame.height`).
    /// Under GNOME Mutter fractional/HiDPI scaling (`scale-monitor-framebuffer`), Mutter's
    /// `meta_screen_cast_monitor_stream_transform_position` divides incoming stream coordinates
    /// by `scale = pixel_size / logical_size`, so absolute stream coordinates must target
    /// `pixel_size` (with automatic anchor+relative fallback if `xdg-desktop-portal` rejects
    /// coordinates outside `logical_size`).
    pub pixel_size: Option<(u32, u32)>,
}

/// Active XDG Desktop Portal RemoteDesktop + ScreenCast session.
pub struct PortalSession {
    _conn: Connection,
    rd_proxy: Proxy<'static>,
    session_handle: OwnedObjectPath,
    pub streams: Vec<PortalStreamInfo>,
    pub has_input: bool,
    /// Set automatically if `xdg-desktop-portal` rejects `NotifyPointerMotionAbsolute` beyond
    /// `logical_size` (`Invalid position`) while `pixel_size > logical_size`.
    portal_clamps_abs_to_logical: Cell<bool>,
    /// Last known cursor position in logical compositor coordinates for flicker-free relative
    /// delta extension beyond `logical_size`.
    last_logical_pos: Cell<Option<(f64, f64)>>,
}

impl PortalSession {
    /// Negotiate a RemoteDesktop + ScreenCast session and obtain the PipeWire remote FD.
    pub fn open() -> Result<(Self, OwnedFd)> {
        let conn = Connection::session()
            .context("failed to connect to D-Bus session bus (required for XDG Desktop Portal)")?;

        // Ensure `org.freedesktop.portal.Desktop` is D-Bus-activated and has a live unique owner
        // BEFORE subscribing to `org.freedesktop.portal.Request::Response` signals (avoids a
        // zbus NameOwnerChanged vs Response race on freshly started sessions).
        if let Ok(peer_proxy) =
            build_uncached_proxy(&conn, PORTAL_DEST, PORTAL_PATH, IFACE_DBUS_PEER)
        {
            let _: std::result::Result<(), _> = peer_proxy.call("Ping", &());
        }

        let rd_proxy = build_uncached_proxy(&conn, PORTAL_DEST, PORTAL_PATH, IFACE_REMOTE_DESKTOP)?;
        let sc_proxy = build_uncached_proxy(&conn, PORTAL_DEST, PORTAL_PATH, IFACE_SCREEN_CAST)?;

        // When kernel uinput injection is available (root service / `input` group), prefer a
        // ScreenCast-only session: it supports `restore_token` + `persist_mode`, so the user
        // approves ONCE and every later connection is prompt-free. The combined RemoteDesktop
        // session cannot persist that way, which is why it kept re-prompting. Input then comes
        // from uinput (physical-device semantics, works on the lock screen) instead of the portal.
        // This mirrors RustDesk's root-service strategy.
        if crate::backend::wayland_portal::uinput_available() {
            match Self::open_screencast_only(conn.clone(), rd_proxy.clone(), sc_proxy.clone()) {
                Ok(session) => {
                    info!(
                        "Portal ScreenCast-only session active (restore_token persistence); \
                         input via kernel uinput"
                    );
                    return Ok(session);
                }
                Err(sc_err) => {
                    warn!(
                        "Portal ScreenCast-only session failed ({sc_err:#}); \
                         falling back to combined RemoteDesktop session"
                    );
                }
            }
        }

        match Self::open_combined_remote_desktop(conn.clone(), rd_proxy.clone(), sc_proxy.clone()) {
            Ok(session) => Ok(session),
            Err(rd_err) => {
                // If the desktop's portal lacks `RemoteDesktop` entirely (UnknownInterface /
                // UnknownMethod), fall back cleanly to view-only `ScreenCast` so live capture
                // still succeeds instead of failing completely.
                let err_text = format!("{rd_err:#}");
                let missing_rd_iface = err_text.contains("UnknownInterface")
                    || err_text.contains("UnknownMethod")
                    || err_text.contains("No such interface");
                if missing_rd_iface {
                    warn!(
                        "Portal RemoteDesktop interface unavailable ({err_text}); \
                         falling back to view-only ScreenCast portal"
                    );
                    Self::open_screencast_only(conn, rd_proxy, sc_proxy)
                } else {
                    Err(rd_err)
                }
            }
        }
    }

    fn open_combined_remote_desktop(
        conn: Connection,
        rd_proxy: Proxy<'static>,
        sc_proxy: Proxy<'static>,
    ) -> Result<(Self, OwnedFd)> {
        let pid = std::process::id();
        let mut saved_token = load_restore_token();

        // 1. CreateSession
        let session_token = format!("ferrumd_sess_{pid}_{}", next_id());
        let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
        opts.insert("session_handle_token", Value::from(session_token.as_str()));
        let results = call_portal_request(&conn, &rd_proxy, "CreateSession", None, opts)
            .context("Portal RemoteDesktop.CreateSession failed")?;

        let session_handle_str = extract_string(&results, "session_handle")
            .context("Portal CreateSession response missing session_handle")?;
        let session_handle = OwnedObjectPath::try_from(session_handle_str)?;
        debug!(
            "Portal RemoteDesktop session created: {}",
            session_handle.as_str()
        );

        // 2. SelectDevices (keyboard = 1, pointer = 2, persist_mode = 2).
        //    If a previously saved restore_token is rejected as stale, clear it and retry
        //    immediately so we don't disable input or fail needlessly!
        let try_select_devices = |with_persist: bool, tok: Option<&str>| {
            let mut dev_opts: HashMap<&str, Value<'_>> = HashMap::new();
            dev_opts.insert("types", Value::from(1u32 | 2u32));
            if with_persist {
                dev_opts.insert("persist_mode", Value::from(2u32));
                if let Some(t) = tok {
                    dev_opts.insert("restore_token", Value::from(t));
                }
            }
            call_portal_request(
                &conn,
                &rd_proxy,
                "SelectDevices",
                Some(&session_handle),
                dev_opts,
            )
        };

        let has_input = match try_select_devices(true, saved_token.as_deref()) {
            Ok(_) => true,
            Err(first_err) => {
                if saved_token.is_some() {
                    warn!(
                        "Portal SelectDevices failed with saved restore_token ({first_err:#}); \
                         clearing stale token and retrying"
                    );
                    clear_restore_token();
                    saved_token = None;
                    match try_select_devices(true, None) {
                        Ok(_) => true,
                        Err(second_err) => {
                            warn!(
                                "Portal SelectDevices failed with persist_mode ({second_err:#}); \
                                 retrying without persist_mode"
                            );
                            try_select_devices(false, None).is_ok()
                        }
                    }
                } else {
                    warn!(
                        "Portal SelectDevices failed with persist_mode ({first_err:#}); \
                         retrying without persist_mode"
                    );
                    match try_select_devices(false, None) {
                        Ok(_) => true,
                        Err(e) => {
                            warn!(
                                "Portal RemoteDesktop.SelectDevices failed (input disabled): {e:#}"
                            );
                            false
                        }
                    }
                }
            }
        };

        // 3. SelectSources on ScreenCast (types = 1 MONITOR)
        // NOTE: Per the XDG Desktop Portal specification, in a combined RemoteDesktop + ScreenCast
        // session, `persist_mode` and `restore_token` MUST ONLY be passed to
        // `RemoteDesktop.SelectDevices`, NOT `ScreenCast.SelectSources` (passing them here causes
        // `xdg-desktop-portal-gnome` on Ubuntu/Fedora to reject SelectSources!).
        let mut src_opts: HashMap<&str, Value<'_>> = HashMap::new();
        src_opts.insert("types", Value::from(1u32));
        src_opts.insert("multiple", Value::from(false));
        if let Some(cm) = choose_cursor_mode(&sc_proxy) {
            src_opts.insert("cursor_mode", Value::from(cm));
        }
        call_portal_request(
            &conn,
            &sc_proxy,
            "SelectSources",
            Some(&session_handle),
            src_opts,
        )
        .context("Portal ScreenCast.SelectSources failed")?;

        // 4. Start session (prompts user once on the remote Wayland desktop if no valid restore_token)
        if saved_token.is_none() {
            info!(
                "Requesting Wayland XDG Desktop Portal authorization (up to 120s): \
                 click 'Share' / 'Allow' on the remote desktop screen; once approved, \
                 restore_token will be saved for unattended reconnects"
            );
        } else {
            debug!("Restoring Wayland XDG Desktop Portal session using cached restore_token");
        }
        let start_opts: HashMap<&str, Value<'_>> = HashMap::new();
        let start_results = match call_portal_start(&conn, &rd_proxy, &session_handle, start_opts) {
            Ok(r) => r,
            Err(e) => {
                if saved_token.is_some() {
                    clear_restore_token();
                }
                return Err(e)
                    .context("Portal RemoteDesktop.Start failed or was cancelled by user");
            }
        };

        if let Some(new_token) = extract_string(&start_results, "restore_token") {
            if !new_token.is_empty() {
                save_restore_token(&new_token);
            }
        }

        let streams = parse_portal_streams(&start_results);
        if streams.is_empty() {
            let keys: Vec<&str> = start_results.keys().map(String::as_str).collect();
            bail!("Portal RemoteDesktop.Start returned zero screencast streams (keys={keys:?})");
        }
        info!(
            "XDG Desktop Portal session active: {} stream(s), input={}",
            streams.len(),
            has_input
        );

        // 5. OpenPipeWireRemote -> OwnedFd
        let empty_opts: HashMap<&str, Value<'_>> = HashMap::new();
        let zfd: ZOwnedFd = sc_proxy
            .call("OpenPipeWireRemote", &(session_handle.as_ref(), empty_opts))
            .context("Portal ScreenCast.OpenPipeWireRemote failed")?;
        let owned_fd: OwnedFd = zfd.into();

        Ok((
            Self {
                _conn: conn,
                rd_proxy,
                session_handle,
                streams,
                has_input,
                portal_clamps_abs_to_logical: Cell::new(false),
                last_logical_pos: Cell::new(None),
            },
            owned_fd,
        ))
    }

    fn open_screencast_only(
        conn: Connection,
        rd_proxy: Proxy<'static>,
        sc_proxy: Proxy<'static>,
    ) -> Result<(Self, OwnedFd)> {
        let pid = std::process::id();
        let session_token = format!("ferrumd_sc_{pid}_{}", next_id());
        let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
        opts.insert("session_handle_token", Value::from(session_token.as_str()));
        let results = call_portal_request(&conn, &sc_proxy, "CreateSession", None, opts)
            .context("Portal ScreenCast.CreateSession failed")?;
        let session_handle_str = extract_string(&results, "session_handle")
            .context("Portal ScreenCast.CreateSession response missing session_handle")?;
        let session_handle = OwnedObjectPath::try_from(session_handle_str)?;

        let mut src_opts: HashMap<&str, Value<'_>> = HashMap::new();
        src_opts.insert("types", Value::from(1u32));
        src_opts.insert("multiple", Value::from(false));
        src_opts.insert("persist_mode", Value::from(2u32));
        if let Some(cm) = choose_cursor_mode(&sc_proxy) {
            src_opts.insert("cursor_mode", Value::from(cm));
        }
        call_portal_request(
            &conn,
            &sc_proxy,
            "SelectSources",
            Some(&session_handle),
            src_opts,
        )
        .context("Portal ScreenCast.SelectSources failed")?;

        let start_results = call_portal_start(&conn, &sc_proxy, &session_handle, HashMap::new())
            .context("Portal ScreenCast.Start failed or was cancelled by user")?;
        let streams = parse_portal_streams(&start_results);
        if streams.is_empty() {
            bail!("Portal ScreenCast.Start returned zero screencast streams");
        }
        let empty_opts: HashMap<&str, Value<'_>> = HashMap::new();
        let zfd: ZOwnedFd = sc_proxy
            .call("OpenPipeWireRemote", &(session_handle.as_ref(), empty_opts))
            .context("Portal ScreenCast.OpenPipeWireRemote failed")?;
        let owned_fd: OwnedFd = zfd.into();

        Ok((
            Self {
                _conn: conn,
                rd_proxy,
                session_handle,
                streams,
                has_input: false,
                portal_clamps_abs_to_logical: Cell::new(false),
                last_logical_pos: Cell::new(None),
            },
            owned_fd,
        ))
    }

    /// Update the live PipeWire pixel dimensions negotiated for a Portal stream.
    pub fn update_stream_pixel_size(&mut self, display_id: u32, width: u16, height: u16) {
        if width == 0 || height == 0 {
            return;
        }
        let target = Some((u32::from(width), u32::from(height)));
        let idx = self
            .streams
            .iter()
            .position(|s| s.display.id == display_id)
            .unwrap_or(0);
        if let Some(stream) = self.streams.get_mut(idx) {
            if stream.pixel_size != target {
                info!(
                    "Portal stream {} geometry updated: logical={:?}, pipewire_pixels={}x{}",
                    stream.node_id, stream.logical_size, width, height
                );
                stream.pixel_size = target;
                self.last_logical_pos.set(None);
            }
        }
    }

    pub fn notify_pointer_move(&self, ev: PointerMove) -> Result<()> {
        if !self.has_input {
            return Ok(());
        }
        let Some(stream) = self
            .streams
            .iter()
            .find(|s| s.display.id == ev.display_id)
            .or_else(|| self.streams.first())
        else {
            return Ok(());
        };

        let mapped = map_portal_pointer_coords(stream, ev);
        let opts: HashMap<&str, Value<'_>> = HashMap::new();

        // Check if this point exceeds the portal's reported logical bounds (happens on GNOME
        // Mutter with fractional/HiDPI scaling > 100%, where `pixel_size > logical_size` and
        // Mutter divides incoming stream coordinates by `scale = pixel_size / logical_size`).
        let exceeds_logical = mapped.logical_bounds.is_some_and(|(lw, lh)| {
            mapped.stream_x > f64::from(lw.saturating_sub(1))
                || mapped.stream_y > f64::from(lh.saturating_sub(1))
        });

        if !exceeds_logical || !self.portal_clamps_abs_to_logical.get() {
            match self.rd_proxy.call::<_, _, ()>(
                "NotifyPointerMotionAbsolute",
                &(
                    self.session_handle.as_ref(),
                    opts.clone(),
                    stream.node_id,
                    mapped.stream_x,
                    mapped.stream_y,
                ),
            ) {
                Ok(()) => {
                    self.last_logical_pos
                        .set(Some((mapped.logical_x, mapped.logical_y)));
                    return Ok(());
                }
                Err(err) if exceeds_logical => {
                    info!(
                        "Portal NotifyPointerMotionAbsolute rejected stream coords ({:.1}, {:.1}) \
                         beyond logical_size {:?} ({err}); switching to drift-free relative extension \
                         (scale={:.2}x{:.2})",
                        mapped.stream_x,
                        mapped.stream_y,
                        mapped.logical_bounds,
                        mapped.scale_x,
                        mapped.scale_y
                    );
                    self.portal_clamps_abs_to_logical.set(true);
                }
                Err(err) => return Err(err.into()),
            }
        }

        // Fallback when `xdg-desktop-portal`'s `check_position` clamps absolute calls to
        // `logical_size`: move smoothly in logical space via `NotifyPointerMotion(dx, dy)`
        // from the last known logical position (or anchor once at the clamped edge first so
        // there is zero drift and zero cursor flicker in the right/bottom strips).
        if let Some((prev_lx, prev_ly)) = self.last_logical_pos.get() {
            let dx = mapped.logical_x - prev_lx;
            let dy = mapped.logical_y - prev_ly;
            if dx.abs() > 0.01 || dy.abs() > 0.01 {
                let _: () = self.rd_proxy.call(
                    "NotifyPointerMotion",
                    &(self.session_handle.as_ref(), opts, dx, dy),
                )?;
            }
        } else if let Some((lw, lh)) = mapped.logical_bounds {
            let max_abs_x = f64::from(lw.saturating_sub(1));
            let max_abs_y = f64::from(lh.saturating_sub(1));
            let anchor_x = mapped.stream_x.min(max_abs_x);
            let anchor_y = mapped.stream_y.min(max_abs_y);
            let _: () = self.rd_proxy.call(
                "NotifyPointerMotionAbsolute",
                &(
                    self.session_handle.as_ref(),
                    opts.clone(),
                    stream.node_id,
                    anchor_x,
                    anchor_y,
                ),
            )?;
            let dx = (mapped.stream_x - anchor_x) / mapped.scale_x;
            let dy = (mapped.stream_y - anchor_y) / mapped.scale_y;
            if dx.abs() > 0.01 || dy.abs() > 0.01 {
                let _: () = self.rd_proxy.call(
                    "NotifyPointerMotion",
                    &(self.session_handle.as_ref(), opts, dx, dy),
                )?;
            }
        }
        self.last_logical_pos
            .set(Some((mapped.logical_x, mapped.logical_y)));
        Ok(())
    }

    pub fn notify_pointer_button(&self, ev: PointerButton) -> Result<()> {
        if !self.has_input {
            return Ok(());
        }
        let code: i32 = match ev.button {
            MouseButton::Left => 0x110,
            MouseButton::Right => 0x111,
            MouseButton::Middle => 0x112,
            MouseButton::Back => 0x113,
            MouseButton::Forward => 0x114,
        };
        let state: u32 = if ev.pressed { 1 } else { 0 };
        let opts: HashMap<&str, Value<'_>> = HashMap::new();
        let _: () = self.rd_proxy.call(
            "NotifyPointerButton",
            &(self.session_handle.as_ref(), opts, code, state),
        )?;
        Ok(())
    }

    pub fn notify_pointer_scroll(&self, ev: PointerScroll) -> Result<()> {
        if !self.has_input {
            return Ok(());
        }
        let opts: HashMap<&str, Value<'_>> = HashMap::new();
        if ev.dy != 0 {
            let steps = (-i32::from(ev.dy) / 120).clamp(-10, 10);
            let steps = if steps == 0 {
                -(ev.dy.signum() as i32)
            } else {
                steps
            };
            // axis 0 = vertical
            let _: () = self.rd_proxy.call(
                "NotifyPointerAxisDiscrete",
                &(self.session_handle.as_ref(), opts.clone(), 0u32, steps),
            )?;
        }
        if ev.dx != 0 {
            let steps = (i32::from(ev.dx) / 120).clamp(-10, 10);
            let steps = if steps == 0 {
                ev.dx.signum() as i32
            } else {
                steps
            };
            // axis 1 = horizontal
            let _: () = self.rd_proxy.call(
                "NotifyPointerAxisDiscrete",
                &(self.session_handle.as_ref(), opts, 1u32, steps),
            )?;
        }
        Ok(())
    }

    pub fn notify_key(&self, ev: KeyEvent) -> Result<()> {
        if !self.has_input {
            return Ok(());
        }
        let state: u32 = if ev.pressed { 1 } else { 0 };
        let opts: HashMap<&str, Value<'_>> = HashMap::new();
        if ev.evdev_keycode > 0 {
            let _: () = self.rd_proxy.call(
                "NotifyKeyboardKeycode",
                &(
                    self.session_handle.as_ref(),
                    opts,
                    ev.evdev_keycode as i32,
                    state,
                ),
            )?;
        } else if ev.keysym > 0 {
            let _: () = self.rd_proxy.call(
                "NotifyKeyboardKeysym",
                &(self.session_handle.as_ref(), opts, ev.keysym as i32, state),
            )?;
        }
        Ok(())
    }
}

impl Drop for PortalSession {
    fn drop(&mut self) {
        if let Ok(sess_proxy) = build_uncached_proxy(
            &self._conn,
            PORTAL_DEST,
            self.session_handle.as_str(),
            IFACE_SESSION,
        ) {
            let _: std::result::Result<(), _> = sess_proxy.call("Close", &());
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct MappedPortalPointer {
    /// Target coordinate in PipeWire stream pixel space (what GNOME Mutter's
    /// `meta_screen_cast_monitor_stream_transform_position` divides by `scale`).
    stream_x: f64,
    stream_y: f64,
    /// Equivalent coordinate in logical compositor space (`stream / scale`).
    logical_x: f64,
    logical_y: f64,
    scale_x: f64,
    scale_y: f64,
    logical_bounds: Option<(u32, u32)>,
}

fn map_portal_pointer_coords(stream: &PortalStreamInfo, ev: PointerMove) -> MappedPortalPointer {
    let target_space = stream.pixel_size.or(stream.logical_size);
    let has_norm = ev.normalized_x > 0 || ev.normalized_y > 0 || (ev.x == 0 && ev.y == 0);

    let (stream_x, stream_y) = if let Some((sw, sh)) = target_space {
        if sw > 1 && sh > 1 && has_norm {
            let x = (f64::from(ev.normalized_x) / 65535.0) * f64::from(sw.saturating_sub(1));
            let y = (f64::from(ev.normalized_y) / 65535.0) * f64::from(sh.saturating_sub(1));
            (x, y)
        } else {
            (
                f64::from(ev.x.max(0)).min(f64::from(sw.saturating_sub(1))),
                f64::from(ev.y.max(0)).min(f64::from(sh.saturating_sub(1))),
            )
        }
    } else {
        (f64::from(ev.x.max(0)), f64::from(ev.y.max(0)))
    };

    let (scale_x, scale_y) = match (stream.pixel_size, stream.logical_size) {
        (Some((pw, ph)), Some((lw, lh))) if lw > 0 && lh > 0 => (
            (f64::from(pw) / f64::from(lw)).max(0.25),
            (f64::from(ph) / f64::from(lh)).max(0.25),
        ),
        _ => (1.0, 1.0),
    };

    MappedPortalPointer {
        stream_x,
        stream_y,
        logical_x: stream_x / scale_x,
        logical_y: stream_y / scale_y,
        scale_x,
        scale_y,
        logical_bounds: stream.logical_size,
    }
}

fn next_id() -> u64 {
    TOKEN_COUNTER.fetch_add(1, Ordering::Relaxed)
}

fn predicted_request_path(conn: &Connection, handle_token: &str) -> Result<String> {
    let unique = conn
        .unique_name()
        .context("D-Bus connection has no unique name")?
        .as_str()
        .trim_start_matches(':')
        .replace('.', "_");
    Ok(format!(
        "/org/freedesktop/portal/desktop/request/{unique}/{handle_token}"
    ))
}

fn build_uncached_proxy(
    conn: &Connection,
    dest: &'static str,
    path: &str,
    iface: &'static str,
) -> Result<Proxy<'static>> {
    let owned_path = OwnedObjectPath::try_from(path.to_string())?;
    let proxy: Proxy<'static> = ProxyBuilder::<Proxy<'static>>::new(conn)
        .destination(dest)?
        .path(owned_path)?
        .interface(iface)?
        .cache_properties(CacheProperties::No)
        .build()?;
    Ok(proxy)
}

fn choose_cursor_mode(sc_proxy: &Proxy<'_>) -> Option<u32> {
    match sc_proxy.get_property::<u32>("AvailableCursorModes") {
        Ok(avail) => {
            if (avail & 2) != 0 {
                Some(2) // Embedded cursor inside video frames
            } else if (avail & 4) != 0 {
                Some(4) // Metadata cursor
            } else if (avail & 1) != 0 {
                Some(1) // Hidden
            } else {
                None
            }
        }
        Err(_) => Some(2), // Fallback default: Embedded
    }
}

fn call_portal_request(
    conn: &Connection,
    proxy: &Proxy<'_>,
    method: &str,
    session_handle: Option<&OwnedObjectPath>,
    mut options: HashMap<&str, Value<'_>>,
) -> Result<HashMap<String, OwnedValue>> {
    let token = format!("ferrumd_req_{}_{}", std::process::id(), next_id());
    options.insert("handle_token", Value::from(token.clone()));

    let req_path = predicted_request_path(conn, &token)?;
    let req_proxy = build_uncached_proxy(conn, PORTAL_DEST, &req_path, IFACE_REQUEST)?;
    let signals = req_proxy.receive_signal("Response")?;

    let returned_path: OwnedObjectPath = match session_handle {
        Some(sh) => proxy.call(method, &(sh.as_ref(), options))?,
        None => proxy.call(method, &(options,))?,
    };
    if returned_path.as_str() != req_path {
        warn!(
            "Portal {method} returned unexpected request path {} (expected {req_path})",
            returned_path.as_str()
        );
    }

    wait_portal_response(signals, method, Duration::from_secs(20))
}

fn call_portal_start(
    conn: &Connection,
    proxy: &Proxy<'_>,
    session_handle: &OwnedObjectPath,
    mut options: HashMap<&str, Value<'_>>,
) -> Result<HashMap<String, OwnedValue>> {
    let token = format!("ferrumd_start_{}_{}", std::process::id(), next_id());
    options.insert("handle_token", Value::from(token.clone()));

    let req_path = predicted_request_path(conn, &token)?;
    let req_proxy = build_uncached_proxy(conn, PORTAL_DEST, &req_path, IFACE_REQUEST)?;
    let signals = req_proxy.receive_signal("Response")?;

    let parent_window = "";
    let returned_path: OwnedObjectPath =
        proxy.call("Start", &(session_handle.as_ref(), parent_window, options))?;
    if returned_path.as_str() != req_path {
        warn!(
            "Portal Start returned unexpected request path {} (expected {req_path})",
            returned_path.as_str()
        );
    }

    wait_portal_response(signals, "Start", Duration::from_secs(120))
}

fn wait_portal_response(
    signals: zbus::blocking::proxy::SignalIterator<'static>,
    method: &str,
    timeout: Duration,
) -> Result<HashMap<String, OwnedValue>> {
    let method_owned = method.to_string();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut iter = signals;
        let res = match iter.next() {
            Some(msg) => msg
                .body()
                .deserialize::<(u32, HashMap<String, OwnedValue>)>()
                .map_err(anyhow::Error::from),
            None => Err(anyhow::anyhow!(
                "D-Bus signal stream closed waiting for Portal {method_owned}"
            )),
        };
        let _ = tx.send(res);
    });

    let (response_code, results) = rx.recv_timeout(timeout).map_err(|_| {
        anyhow::anyhow!(
            "timed out waiting {}s for Portal {method} response (the remote Wayland desktop may be locked or waiting for interactive approval)",
            timeout.as_secs()
        )
    })??;
    if response_code != 0 {
        bail!("Portal {method} rejected with response code {response_code}");
    }
    Ok(results)
}

fn extract_string(map: &HashMap<String, OwnedValue>, key: &str) -> Option<String> {
    let val = map.get(key)?;
    val.downcast_ref::<String>()
        .ok()
        .or_else(|| {
            val.downcast_ref::<zbus::zvariant::Str<'_>>()
                .ok()
                .map(|s| s.to_string())
        })
        .or_else(|| {
            val.downcast_ref::<zbus::zvariant::ObjectPath<'_>>()
                .ok()
                .map(|p| p.as_str().to_string())
        })
}

fn extract_i32_pair(val: &OwnedValue) -> Option<(i32, i32)> {
    <(i32, i32)>::try_from(val.clone()).ok().or_else(|| {
        <(u32, u32)>::try_from(val.clone())
            .ok()
            .map(|(a, b)| (a as i32, b as i32))
    })
}

fn parse_portal_streams(results: &HashMap<String, OwnedValue>) -> Vec<PortalStreamInfo> {
    let Some(streams_val) = results.get("streams") else {
        return Vec::new();
    };
    let raw_streams = match Vec::<(u32, HashMap<String, OwnedValue>)>::try_from(streams_val.clone())
    {
        Ok(s) => s,
        Err(e) => {
            warn!("failed to decode Portal streams variant ({e}): {streams_val:?}");
            return Vec::new();
        }
    };

    raw_streams
        .into_iter()
        .enumerate()
        .map(|(idx, (node_id, props))| {
            let logical_size = props
                .get("size")
                .and_then(extract_i32_pair)
                .filter(|&(w, h)| w > 0 && h > 0)
                .map(|(w, h)| (w as u32, h as u32));
            let (width, height) = logical_size
                .map(|(w, h)| {
                    (
                        w.clamp(1, u32::from(u16::MAX)) as u16,
                        h.clamp(1, u32::from(u16::MAX)) as u16,
                    )
                })
                .unwrap_or((1920, 1080));
            let (x, y) = props
                .get("position")
                .and_then(extract_i32_pair)
                .unwrap_or((0, 0));

            PortalStreamInfo {
                node_id,
                logical_size,
                pixel_size: None,
                display: DisplayInfo {
                    id: idx as u32,
                    name: format!("Portal-PipeWire-{node_id}"),
                    x,
                    y,
                    width,
                    height,
                    scale_millifactor: 1000,
                    refresh_mhz: 60000,
                    is_primary: idx == 0,
                },
            }
        })
        .collect()
}

fn restore_token_path() -> Option<PathBuf> {
    dirs::state_dir()
        .or_else(dirs::cache_dir)
        .map(|base| base.join("ferrumd").join("portal-restore.json"))
}

fn load_restore_token() -> Option<String> {
    let path = restore_token_path()?;
    let content = std::fs::read_to_string(path).ok()?;
    let state: PortalRestoreState = serde_json::from_str(&content).ok()?;
    if state.restore_token.is_empty() {
        None
    } else {
        Some(state.restore_token)
    }
}

fn save_restore_token(token: &str) {
    let Some(path) = restore_token_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let payload = PortalRestoreState {
        restore_token: token.to_string(),
    };
    if let Ok(json) = serde_json::to_string_pretty(&payload) {
        let _ = std::fs::write(path, json);
    }
}

fn clear_restore_token() {
    if let Some(path) = restore_token_path() {
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_portal_streams_dbus_variant_a_ua_sv() {
        let mut props: HashMap<String, Value<'_>> = HashMap::new();
        props.insert("size".into(), Value::from((2560i32, 1440i32)));
        props.insert("position".into(), Value::from((0i32, 0i32)));
        let streams_val: OwnedValue = Value::from(vec![(42u32, props)]).try_into().unwrap();

        let mut results: HashMap<String, OwnedValue> = HashMap::new();
        results.insert("streams".into(), streams_val);

        let parsed = parse_portal_streams(&results);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].node_id, 42);
        assert_eq!(parsed[0].logical_size, Some((2560, 1440)));
        assert_eq!(parsed[0].display.width, 2560);
        assert_eq!(parsed[0].display.height, 1440);
    }

    #[test]
    fn parses_portal_streams_from_real_dbus_wire_bytes() {
        use zbus::zvariant::{serialized::Context, to_bytes, LE};

        let mut stream_props: HashMap<&str, Value<'_>> = HashMap::new();
        stream_props.insert("size", Value::from((1920i32, 1080i32)));
        stream_props.insert("position", Value::from((100i32, 50i32)));
        stream_props.insert("source_type", Value::from(1u32));

        let streams: Vec<(u32, HashMap<&str, Value<'_>>)> = vec![(77u32, stream_props)];
        let mut body_map: HashMap<&str, Value<'_>> = HashMap::new();
        body_map.insert("streams", Value::from(streams));
        body_map.insert("restore_token", Value::from("tok-abc-123"));

        let ctxt = Context::new_dbus(LE, 0);
        let encoded = to_bytes(ctxt, &(0u32, body_map)).expect("encode D-Bus Response");
        let (code, decoded): (u32, HashMap<String, OwnedValue>) =
            encoded.deserialize().expect("decode D-Bus Response").0;
        assert_eq!(code, 0);
        assert_eq!(
            extract_string(&decoded, "restore_token").as_deref(),
            Some("tok-abc-123")
        );

        let parsed = parse_portal_streams(&decoded);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].node_id, 77);
        assert_eq!(parsed[0].logical_size, Some((1920, 1080)));
        assert_eq!(parsed[0].display.x, 100);
        assert_eq!(parsed[0].display.y, 50);
    }

    #[test]
    fn maps_hidpi_fractional_scale_pointer_across_full_right_and_bottom_edges() {
        // Simulate Ubuntu 26.04 GNOME 50 on a 2560x1440 monitor at 125% fractional scaling:
        // Portal reports logical_size = 2048x1152, PipeWire delivers 2560x1440 pixels.
        let stream = PortalStreamInfo {
            node_id: 99,
            logical_size: Some((2048, 1152)),
            pixel_size: Some((2560, 1440)),
            display: DisplayInfo {
                id: 0,
                name: "Portal-PipeWire-99".into(),
                x: 0,
                y: 0,
                width: 2560,
                height: 1440,
                scale_millifactor: 1250,
                refresh_mhz: 60000,
                is_primary: true,
            },
        };
        let bottom_right = PointerMove {
            display_id: 0,
            x: 2559,
            y: 1439,
            normalized_x: 65535,
            normalized_y: 65535,
        };
        let mapped = map_portal_pointer_coords(&stream, bottom_right);
        assert!((mapped.stream_x - 2559.0).abs() < 0.01);
        assert!((mapped.stream_y - 1439.0).abs() < 0.01);
        assert!((mapped.scale_x - 1.25).abs() < 1e-6);
        assert!((mapped.scale_y - 1.25).abs() < 1e-6);
        // After Mutter divides stream coords by scale (1.25), logical coords reach the full
        // 2048x1152 bottom-right corner instead of stopping at 80%!
        assert!((mapped.logical_x - 2047.2).abs() < 0.1);
        assert!((mapped.logical_y - 1151.2).abs() < 0.1);
    }
}
