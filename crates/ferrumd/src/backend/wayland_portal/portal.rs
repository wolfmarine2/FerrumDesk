//! Pure-Rust `zbus` client for `org.freedesktop.portal.RemoteDesktop` + `ScreenCast`
//! covering GNOME (Mutter), KDE Plasma (KWin), COSMIC, and other portal-enabled Wayland DEs.
//!
//! Persists the Portal `restore_token` under `$XDG_STATE_HOME/ferrumd/portal-restore.json`
//! so subsequent reconnects from FerrumTerm skip redundant user approval dialogs!

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use fdp_protocol::{DisplayInfo, KeyEvent, MouseButton, PointerButton, PointerMove, PointerScroll};
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{OwnedFd as ZOwnedFd, OwnedObjectPath, OwnedValue, Value};

const PORTAL_DEST: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const IFACE_REMOTE_DESKTOP: &str = "org.freedesktop.portal.RemoteDesktop";
const IFACE_SCREEN_CAST: &str = "org.freedesktop.portal.ScreenCast";
const IFACE_REQUEST: &str = "org.freedesktop.portal.Request";

static TOKEN_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PortalRestoreState {
    restore_token: String,
}

#[derive(Debug, Clone)]
pub struct PortalStreamInfo {
    pub node_id: u32,
    pub display: DisplayInfo,
}

/// Active XDG Desktop Portal RemoteDesktop + ScreenCast session.
pub struct PortalSession {
    _conn: Connection,
    rd_proxy: Proxy<'static>,
    session_handle: OwnedObjectPath,
    pub streams: Vec<PortalStreamInfo>,
    pub has_input: bool,
}

impl PortalSession {
    /// Negotiate a RemoteDesktop + ScreenCast session and obtain the PipeWire remote FD.
    pub fn open() -> Result<(Self, OwnedFd)> {
        let conn = Connection::session()
            .context("failed to connect to D-Bus session bus (required for XDG Desktop Portal)")?;

        let rd_proxy = Proxy::new(&conn, PORTAL_DEST, PORTAL_PATH, IFACE_REMOTE_DESKTOP)?;
        let sc_proxy = Proxy::new(&conn, PORTAL_DEST, PORTAL_PATH, IFACE_SCREEN_CAST)?;

        let pid = std::process::id();
        let saved_token = load_restore_token();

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

        // 2. SelectDevices (keyboard = 1, pointer = 2, persist_mode = 2)
        let mut dev_opts: HashMap<&str, Value<'_>> = HashMap::new();
        dev_opts.insert("types", Value::from(1u32 | 2u32));
        dev_opts.insert("persist_mode", Value::from(2u32));
        if let Some(ref tok) = saved_token {
            dev_opts.insert("restore_token", Value::from(tok.as_str()));
        }
        let has_input = match call_portal_request(
            &conn,
            &rd_proxy,
            "SelectDevices",
            Some(&session_handle),
            dev_opts,
        ) {
            Ok(_) => true,
            Err(e) => {
                warn!("Portal RemoteDesktop.SelectDevices failed (input disabled): {e:#}");
                false
            }
        };

        // 3. SelectSources on ScreenCast (types = 1 MONITOR, cursor_mode = 2 embedded)
        // NOTE: Per the XDG Desktop Portal specification, in a combined RemoteDesktop + ScreenCast
        // session, `persist_mode` and `restore_token` MUST ONLY be passed to
        // `RemoteDesktop.SelectDevices`, NOT `ScreenCast.SelectSources` (passing them here causes
        // `xdg-desktop-portal-gnome` on Ubuntu/Fedora to reject SelectSources!).
        let mut src_opts: HashMap<&str, Value<'_>> = HashMap::new();
        src_opts.insert("types", Value::from(1u32));
        src_opts.insert("multiple", Value::from(true));
        src_opts.insert("cursor_mode", Value::from(2u32));
        call_portal_request(
            &conn,
            &sc_proxy,
            "SelectSources",
            Some(&session_handle),
            src_opts,
        )
        .context("Portal ScreenCast.SelectSources failed")?;

        // 4. Start session (prompts user once if no valid restore_token)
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
            bail!("Portal RemoteDesktop.Start returned zero screencast streams");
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
            },
            owned_fd,
        ))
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
        let opts: HashMap<&str, Value<'_>> = HashMap::new();
        let _: () = self.rd_proxy.call(
            "NotifyPointerMotionAbsolute",
            &(
                self.session_handle.as_ref(),
                opts,
                stream.node_id,
                f64::from(ev.x.max(0)),
                f64::from(ev.y.max(0)),
            ),
        )?;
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
    let req_proxy = Proxy::new(conn, PORTAL_DEST, req_path.as_str(), IFACE_REQUEST)?;
    let signals = req_proxy.receive_signal("Response")?;

    let _returned_path: OwnedObjectPath = match session_handle {
        Some(sh) => proxy.call(method, &(sh.as_ref(), options))?,
        None => proxy.call(method, &(options,))?,
    };

    wait_portal_response(signals, method, Duration::from_secs(15))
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
    let req_proxy = Proxy::new(conn, PORTAL_DEST, req_path.as_str(), IFACE_REQUEST)?;
    let signals = req_proxy.receive_signal("Response")?;

    let parent_window = "";
    let _returned_path: OwnedObjectPath =
        proxy.call("Start", &(session_handle.as_ref(), parent_window, options))?;

    wait_portal_response(signals, "Start", Duration::from_secs(60))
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

fn parse_portal_streams(results: &HashMap<String, OwnedValue>) -> Vec<PortalStreamInfo> {
    let Some(streams_val) = results.get("streams") else {
        return Vec::new();
    };
    let Ok(raw_streams) = Vec::<(u32, HashMap<String, OwnedValue>)>::try_from(streams_val.clone())
    else {
        return Vec::new();
    };

    raw_streams
        .into_iter()
        .enumerate()
        .map(|(idx, (node_id, props))| {
            let (width, height) = props
                .get("size")
                .and_then(|v| <(i32, i32)>::try_from(v.clone()).ok())
                .map(|(w, h)| (w.max(1) as u16, h.max(1) as u16))
                .unwrap_or((1920, 1080));
            let (x, y) = props
                .get("position")
                .and_then(|v| <(i32, i32)>::try_from(v.clone()).ok())
                .unwrap_or((0, 0));

            PortalStreamInfo {
                node_id,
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
        assert_eq!(parsed[0].display.width, 2560);
        assert_eq!(parsed[0].display.height, 1440);
    }
}
