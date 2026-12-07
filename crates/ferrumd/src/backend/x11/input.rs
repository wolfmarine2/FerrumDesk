use std::collections::HashMap;

use anyhow::Result;
use fdp_protocol::{DisplayInfo, KeyEvent, MouseButton, PointerButton, PointerMove, PointerScroll};
use tracing::debug;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{self, ConnectionExt as XprotoExt};
use x11rb::protocol::xtest::ConnectionExt as XtestExt;
use x11rb::rust_connection::RustConnection;

/// Pure-Rust XTest mouse and keyboard input injector with automatic X11 keymap resolution
/// and dynamic scratch-keycode binding for arbitrary Unicode keysyms.
pub struct X11InputInjector {
    root: u32,
    has_xtest: bool,
    min_keycode: u8,
    max_keycode: u8,
    keysyms_per_keycode: usize,
    /// Map from X11 keysym -> (keycode, shift_level)
    keysym_map: HashMap<u32, (u8, usize)>,
    /// Unused keycode reserved for temporarily binding unmapped Unicode keysyms (e.g. CJK).
    scratch_keycode: Option<u8>,
    scroll_accum_x: i32,
    scroll_accum_y: i32,
}

impl X11InputInjector {
    pub fn init(conn: &RustConnection, root: u32) -> Result<Self> {
        let has_xtest = conn
            .xtest_get_version(2, 2)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some();

        let setup = conn.setup();
        let min_keycode = setup.min_keycode;
        let max_keycode = setup.max_keycode;

        let mut injector = Self {
            root,
            has_xtest,
            min_keycode,
            max_keycode,
            keysyms_per_keycode: 0,
            keysym_map: HashMap::new(),
            scratch_keycode: None,
            scroll_accum_x: 0,
            scroll_accum_y: 0,
        };
        injector.refresh_keymap(conn)?;
        debug!(
            "X11 XTest injector initialized: has_xtest={} mapped_keysyms={} scratch_kc={:?}",
            injector.has_xtest,
            injector.keysym_map.len(),
            injector.scratch_keycode
        );
        Ok(injector)
    }

    pub fn refresh_keymap(&mut self, conn: &RustConnection) -> Result<()> {
        let count = self.max_keycode.saturating_sub(self.min_keycode) + 1;
        let reply = conn
            .get_keyboard_mapping(self.min_keycode, count)?
            .reply()?;
        let per = usize::from(reply.keysyms_per_keycode);
        self.keysyms_per_keycode = per;
        self.keysym_map.clear();
        self.scratch_keycode = None;

        if per == 0 {
            return Ok(());
        }

        for idx in 0..usize::from(count) {
            let keycode = self.min_keycode + idx as u8;
            let row = &reply.keysyms[idx * per..(idx + 1) * per];
            let all_empty = row.iter().all(|&ks| ks == 0);
            if all_empty && keycode > 100 && self.scratch_keycode.is_none() {
                self.scratch_keycode = Some(keycode);
                continue;
            }
            for (level, &ks) in row.iter().enumerate() {
                if ks != 0 {
                    // Keep the lowest shift level for each keysym
                    self.keysym_map
                        .entry(ks)
                        .and_modify(|existing| {
                            if level < existing.1 {
                                *existing = (keycode, level);
                            }
                        })
                        .or_insert((keycode, level));
                }
            }
        }
        Ok(())
    }

    pub fn pointer_move(
        &mut self,
        conn: &RustConnection,
        ev: PointerMove,
        displays: &[DisplayInfo],
    ) -> Result<()> {
        if !self.has_xtest {
            return Ok(());
        }
        let (abs_x, abs_y) = if let Some(disp) = displays
            .iter()
            .find(|d| d.id == ev.display_id)
            .or_else(|| displays.first())
        {
            let gx = disp.x + i32::from(ev.x);
            let gy = disp.y + i32::from(ev.y);
            (
                gx.clamp(0, i32::from(i16::MAX)) as i16,
                gy.clamp(0, i32::from(i16::MAX)) as i16,
            )
        } else {
            (ev.x, ev.y)
        };

        conn.xtest_fake_input(
            xproto::MOTION_NOTIFY_EVENT,
            0,
            x11rb::CURRENT_TIME,
            self.root,
            abs_x,
            abs_y,
            0,
        )?;
        conn.flush()?;
        Ok(())
    }

    pub fn pointer_button(&mut self, conn: &RustConnection, ev: PointerButton) -> Result<()> {
        if !self.has_xtest {
            return Ok(());
        }
        let detail = match ev.button {
            MouseButton::Left => 1,
            MouseButton::Middle => 2,
            MouseButton::Right => 3,
            MouseButton::Back => 8,
            MouseButton::Forward => 9,
        };
        let event_type = if ev.pressed {
            xproto::BUTTON_PRESS_EVENT
        } else {
            xproto::BUTTON_RELEASE_EVENT
        };
        conn.xtest_fake_input(event_type, detail, x11rb::CURRENT_TIME, self.root, 0, 0, 0)?;
        conn.flush()?;
        Ok(())
    }

    pub fn pointer_scroll(&mut self, conn: &RustConnection, ev: PointerScroll) -> Result<()> {
        if !self.has_xtest {
            return Ok(());
        }
        self.scroll_accum_y += i32::from(ev.dy);
        self.scroll_accum_x += i32::from(ev.dx);

        // Emit one X11 button click per 120 units (standard WHEEL_DELTA),
        // or immediate click for non-smooth discrete steps.
        let step_y = if ev.smooth {
            let steps = self.scroll_accum_y / 120;
            self.scroll_accum_y -= steps * 120;
            steps
        } else {
            let steps = (self.scroll_accum_y / 120).clamp(-10, 10);
            self.scroll_accum_y = 0;
            if steps == 0 && ev.dy != 0 {
                ev.dy.signum() as i32
            } else {
                steps
            }
        };

        let step_x = if ev.smooth {
            let steps = self.scroll_accum_x / 120;
            self.scroll_accum_x -= steps * 120;
            steps
        } else {
            let steps = (self.scroll_accum_x / 120).clamp(-10, 10);
            self.scroll_accum_x = 0;
            if steps == 0 && ev.dx != 0 {
                ev.dx.signum() as i32
            } else {
                steps
            }
        };

        for _ in 0..step_y.abs() {
            let btn = if step_y > 0 { 4 } else { 5 };
            self.click_button(conn, btn)?;
        }
        for _ in 0..step_x.abs() {
            let btn = if step_x < 0 { 6 } else { 7 };
            self.click_button(conn, btn)?;
        }
        conn.flush()?;
        Ok(())
    }

    fn click_button(&self, conn: &RustConnection, detail: u8) -> Result<()> {
        conn.xtest_fake_input(
            xproto::BUTTON_PRESS_EVENT,
            detail,
            x11rb::CURRENT_TIME,
            self.root,
            0,
            0,
            0,
        )?;
        conn.xtest_fake_input(
            xproto::BUTTON_RELEASE_EVENT,
            detail,
            x11rb::CURRENT_TIME,
            self.root,
            0,
            0,
            0,
        )?;
        Ok(())
    }

    pub fn key_event(&mut self, conn: &RustConnection, ev: KeyEvent) -> Result<()> {
        if !self.has_xtest {
            return Ok(());
        }

        // Resolve X11 keycode:
        // 1. Prefer exact X11 keysym lookup in current keyboard mapping
        // 2. Fallback to standard Linux Xorg evdev offset (evdev_keycode + 8)
        // 3. Fallback to dynamic scratch keycode binding for arbitrary Unicode keysyms
        let resolved_keycode = if ev.keysym != 0 {
            if let Some(&(kc, _level)) = self.keysym_map.get(&ev.keysym) {
                Some(kc)
            } else if ev.evdev_keycode > 0 && ev.evdev_keycode + 8 <= u32::from(self.max_keycode) {
                Some((ev.evdev_keycode + 8) as u8)
            } else {
                self.bind_scratch_keysym(conn, ev.keysym)?
            }
        } else if ev.evdev_keycode > 0 && ev.evdev_keycode + 8 <= u32::from(self.max_keycode) {
            Some((ev.evdev_keycode + 8) as u8)
        } else {
            None
        };

        let Some(keycode) = resolved_keycode else {
            return Ok(());
        };

        let event_type = if ev.pressed {
            xproto::KEY_PRESS_EVENT
        } else {
            xproto::KEY_RELEASE_EVENT
        };
        conn.xtest_fake_input(event_type, keycode, x11rb::CURRENT_TIME, self.root, 0, 0, 0)?;
        conn.flush()?;
        Ok(())
    }

    fn bind_scratch_keysym(&self, conn: &RustConnection, keysym: u32) -> Result<Option<u8>> {
        let Some(kc) = self.scratch_keycode else {
            return Ok(None);
        };
        let per = self.keysyms_per_keycode.max(1);
        let mut syms = vec![0u32; per];
        syms[0] = keysym;
        if per > 1 {
            syms[1] = keysym;
        }
        conn.change_keyboard_mapping(1, kc, per as u8, &syms)?;
        conn.flush()?;
        Ok(Some(kc))
    }
}
