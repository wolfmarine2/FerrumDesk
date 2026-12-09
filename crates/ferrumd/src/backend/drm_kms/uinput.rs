//! Pure-Rust Linux `/dev/uinput` virtual absolute pointer + keyboard injector.
//!
//! Works across X11, Wayland (all compositors!), and Linux virtual consoles whenever the
//! user has write permission to `/dev/uinput` (e.g. `input`/`uinput` group or root).

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::mem::size_of;
use std::os::fd::AsRawFd;

use anyhow::{bail, Context, Result};
use fdp_protocol::{KeyEvent, MouseButton, PointerButton, PointerMove, PointerScroll};
use tracing::debug;

const IOC_NRBITS: u32 = 8;
const IOC_TYPEBITS: u32 = 8;
const IOC_SIZEBITS: u32 = 14;

const IOC_NRSHIFT: u32 = 0;
const IOC_TYPESHIFT: u32 = IOC_NRSHIFT + IOC_NRBITS;
const IOC_SIZESHIFT: u32 = IOC_TYPESHIFT + IOC_TYPEBITS;
const IOC_DIRSHIFT: u32 = IOC_SIZESHIFT + IOC_SIZEBITS;

const IOC_NONE: u32 = 0;
const IOC_WRITE: u32 = 1;

const fn ioc(dir: u32, ty: u8, nr: u8, size: usize) -> libc::c_ulong {
    ((dir << IOC_DIRSHIFT)
        | ((ty as u32) << IOC_TYPESHIFT)
        | ((nr as u32) << IOC_NRSHIFT)
        | ((size as u32) << IOC_SIZESHIFT)) as libc::c_ulong
}

const fn io(ty: u8, nr: u8) -> libc::c_ulong {
    ioc(IOC_NONE, ty, nr, 0)
}

const fn iow<T>(ty: u8, nr: u8) -> libc::c_ulong {
    ioc(IOC_WRITE, ty, nr, size_of::<T>())
}

const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_REL: u16 = 0x02;
const EV_ABS: u16 = 0x03;

const SYN_REPORT: u16 = 0;
const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;
const REL_HWHEEL: u16 = 0x06;
const REL_X: u16 = 0x00;
const REL_WHEEL: u16 = 0x08;
const INPUT_PROP_DIRECT: libc::c_int = 0x01;

const BTN_LEFT: u16 = 0x110;
const BTN_RIGHT: u16 = 0x111;
const BTN_MIDDLE: u16 = 0x112;
const BTN_SIDE: u16 = 0x113;
const BTN_EXTRA: u16 = 0x114;

#[repr(C)]
struct InputId {
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
}

#[repr(C)]
struct UinputSetup {
    id: InputId,
    name: [u8; 80],
    ff_effects_max: u32,
}

#[repr(C)]
struct InputAbsinfo {
    value: i32,
    minimum: i32,
    maximum: i32,
    fuzz: i32,
    flat: i32,
    resolution: i32,
}

#[repr(C)]
struct UinputAbsSetup {
    code: u16,
    _pad: u16,
    absinfo: InputAbsinfo,
}

#[repr(C)]
struct InputEvent {
    tv_sec: libc::time_t,
    tv_usec: libc::suseconds_t,
    type_: u16,
    code: u16,
    value: i32,
}

const UI_DEV_CREATE: libc::c_ulong = io(b'U', 1);
const UI_DEV_DESTROY: libc::c_ulong = io(b'U', 2);
const UI_DEV_SETUP: libc::c_ulong = iow::<UinputSetup>(b'U', 3);
const UI_ABS_SETUP: libc::c_ulong = iow::<UinputAbsSetup>(b'U', 4);
const UI_SET_EVBIT: libc::c_ulong = iow::<libc::c_int>(b'U', 100);
const UI_SET_KEYBIT: libc::c_ulong = iow::<libc::c_int>(b'U', 101);
const UI_SET_RELBIT: libc::c_ulong = iow::<libc::c_int>(b'U', 102);
const UI_SET_ABSBIT: libc::c_ulong = iow::<libc::c_int>(b'U', 103);
const UI_SET_PROPBIT: libc::c_ulong = iow::<libc::c_int>(b'U', 110);

/// Virtual Linux `/dev/uinput` keyboard + absolute pointer device.
pub struct UinputDevice {
    file: File,
}

impl UinputDevice {
    pub fn open() -> Result<Self> {
        let file = OpenOptions::new()
            .write(true)
            .open("/dev/uinput")
            .context("failed to open /dev/uinput (requires root or uinput/input group)")?;
        let fd = file.as_raw_fd();

        unsafe {
            ioctl_int(fd, UI_SET_EVBIT, EV_KEY as libc::c_int)?;
            ioctl_int(fd, UI_SET_EVBIT, EV_SYN as libc::c_int)?;
            ioctl_int(fd, UI_SET_EVBIT, EV_ABS as libc::c_int)?;
            ioctl_int(fd, UI_SET_EVBIT, EV_REL as libc::c_int)?;
            ioctl_int(fd, UI_SET_PROPBIT, INPUT_PROP_DIRECT)?;

            // Enable standard keyboard keys (1..=248) and mouse buttons
            for code in 1..=248 {
                let _ = libc::ioctl(fd, UI_SET_KEYBIT as _, code as libc::c_int);
            }
            for btn in [BTN_LEFT, BTN_RIGHT, BTN_MIDDLE, BTN_SIDE, BTN_EXTRA] {
                ioctl_int(fd, UI_SET_KEYBIT, btn as libc::c_int)?;
            }

            ioctl_int(fd, UI_SET_ABSBIT, ABS_X as libc::c_int)?;
            ioctl_int(fd, UI_SET_ABSBIT, ABS_Y as libc::c_int)?;
            ioctl_int(fd, UI_SET_RELBIT, REL_WHEEL as libc::c_int)?;
            ioctl_int(fd, UI_SET_RELBIT, REL_HWHEEL as libc::c_int)?;
            ioctl_int(fd, UI_SET_RELBIT, REL_X as libc::c_int)?;

            for axis in [ABS_X, ABS_Y] {
                let abs = UinputAbsSetup {
                    code: axis,
                    _pad: 0,
                    absinfo: InputAbsinfo {
                        value: 0,
                        minimum: 0,
                        maximum: 65535,
                        fuzz: 0,
                        flat: 0,
                        resolution: 1,
                    },
                };
                if libc::ioctl(fd, UI_ABS_SETUP as _, &abs) < 0 {
                    bail!("UI_ABS_SETUP failed: {}", std::io::Error::last_os_error());
                }
            }

            let mut name = [0u8; 80];
            let label = b"FerrumDesk Virtual Input";
            name[..label.len()].copy_from_slice(label);
            let setup = UinputSetup {
                id: InputId {
                    bustype: 0x06, // BUS_VIRTUAL
                    vendor: 0x4644,
                    product: 0x0001,
                    version: 1,
                },
                name,
                ff_effects_max: 0,
            };
            if libc::ioctl(fd, UI_DEV_SETUP as _, &setup) < 0 {
                bail!("UI_DEV_SETUP failed: {}", std::io::Error::last_os_error());
            }
            if libc::ioctl(fd, UI_DEV_CREATE as _) < 0 {
                bail!("UI_DEV_CREATE failed: {}", std::io::Error::last_os_error());
            }
        }

        // A freshly created uinput device is not yet bound by udev/the compositor: events written
        // before binding are silently dropped, so the first clicks/keystrokes of a session vanish.
        // Settle before handing the device out (same fix RustDesk measured on real panels).
        std::thread::sleep(std::time::Duration::from_millis(400));

        debug!("created /dev/uinput virtual keyboard + absolute pointer device");
        Ok(Self { file })
    }

    fn emit(&mut self, type_: u16, code: u16, value: i32) -> Result<()> {
        let ev = InputEvent {
            tv_sec: 0,
            tv_usec: 0,
            type_,
            code,
            value,
        };
        let bytes = unsafe {
            std::slice::from_raw_parts(
                (&ev as *const InputEvent) as *const u8,
                size_of::<InputEvent>(),
            )
        };
        self.file.write_all(bytes)?;
        Ok(())
    }

    fn sync(&mut self) -> Result<()> {
        self.emit(EV_SYN, SYN_REPORT, 0)
    }

    pub fn pointer_move(&mut self, ev: PointerMove) -> Result<()> {
        self.emit(EV_ABS, ABS_X, i32::from(ev.normalized_x))?;
        self.emit(EV_ABS, ABS_Y, i32::from(ev.normalized_y))?;
        self.sync()
    }

    pub fn pointer_button(&mut self, ev: PointerButton) -> Result<()> {
        let code = match ev.button {
            MouseButton::Left => BTN_LEFT,
            MouseButton::Right => BTN_RIGHT,
            MouseButton::Middle => BTN_MIDDLE,
            MouseButton::Back => BTN_SIDE,
            MouseButton::Forward => BTN_EXTRA,
        };
        self.emit(EV_KEY, code, i32::from(ev.pressed))?;
        self.sync()
    }

    pub fn pointer_scroll(&mut self, ev: PointerScroll) -> Result<()> {
        if ev.dy != 0 {
            let steps = (i32::from(ev.dy) / 120).clamp(-10, 10);
            let steps = if steps == 0 {
                ev.dy.signum() as i32
            } else {
                steps
            };
            self.emit(EV_REL, REL_WHEEL, steps)?;
        }
        if ev.dx != 0 {
            let steps = (i32::from(ev.dx) / 120).clamp(-10, 10);
            let steps = if steps == 0 {
                ev.dx.signum() as i32
            } else {
                steps
            };
            self.emit(EV_REL, REL_HWHEEL, steps)?;
        }
        self.sync()
    }

    /// Nudge the compositor awake: a +1/-1 relative pointer step is real input activity with zero
    /// net displacement, so a compositor that idle-disabled its outputs re-enables them and DRM
    /// scanout capture becomes possible again. Same technique RustDesk uses for its DRM path.
    pub fn wake_display(&mut self) -> Result<()> {
        self.emit(EV_REL, REL_X, 1)?;
        self.sync()?;
        std::thread::sleep(std::time::Duration::from_millis(120));
        self.emit(EV_REL, REL_X, -1)?;
        self.sync()
    }

    pub fn key_event(&mut self, ev: KeyEvent) -> Result<()> {
        let code = if ev.evdev_keycode > 0 {
            ev.evdev_keycode
        } else {
            fdp_protocol::keysym::keysym_to_evdev(ev.keysym).unwrap_or(0)
        };
        if code > 0 && code <= u32::from(u16::MAX) {
            self.emit(EV_KEY, code as u16, i32::from(ev.pressed))?;
            self.sync()?;
        }
        Ok(())
    }
}

impl Drop for UinputDevice {
    fn drop(&mut self) {
        unsafe {
            let _ = libc::ioctl(self.file.as_raw_fd(), UI_DEV_DESTROY as _);
        }
    }
}

unsafe fn ioctl_int(fd: libc::c_int, req: libc::c_ulong, val: libc::c_int) -> Result<()> {
    if libc::ioctl(fd, req as _, val) < 0 {
        bail!("uinput ioctl failed: {}", std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uinput_struct_abi_sizes_match_linux_kernel() {
        assert_eq!(size_of::<InputId>(), 8);
        assert_eq!(size_of::<UinputSetup>(), 92);
        assert_eq!(size_of::<InputAbsinfo>(), 24);
        assert_eq!(size_of::<UinputAbsSetup>(), 28);
    }
}
