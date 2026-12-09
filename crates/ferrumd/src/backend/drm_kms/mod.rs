pub mod uinput;

use std::fs::{self, File, OpenOptions};
use std::mem::size_of;
use std::os::fd::AsRawFd;
use std::ptr;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use fdp_protocol::{
    Capabilities, DisplayInfo, KeyEvent, PixelFormat, PointerButton, PointerMove, PointerScroll,
};
use tracing::{debug, info, warn};

use crate::backend::drm_kms::uinput::UinputDevice;
use crate::backend::{CapturedFrame, DesktopBackend};

const IOC_NRBITS: u32 = 8;
const IOC_TYPEBITS: u32 = 8;
const IOC_SIZEBITS: u32 = 14;
const IOC_NRSHIFT: u32 = 0;
const IOC_TYPESHIFT: u32 = IOC_NRSHIFT + IOC_NRBITS;
const IOC_SIZESHIFT: u32 = IOC_TYPESHIFT + IOC_TYPEBITS;
const IOC_DIRSHIFT: u32 = IOC_SIZESHIFT + IOC_SIZEBITS;
const IOC_WRITE: u32 = 1;
const IOC_READ: u32 = 2;

const fn iow<T>(ty: u8, nr: u8) -> libc::c_ulong {
    ((IOC_WRITE << IOC_DIRSHIFT)
        | ((ty as u32) << IOC_TYPESHIFT)
        | ((nr as u32) << IOC_NRSHIFT)
        | ((size_of::<T>() as u32) << IOC_SIZESHIFT)) as libc::c_ulong
}

const fn iowr<T>(ty: u8, nr: u8) -> libc::c_ulong {
    (((IOC_READ | IOC_WRITE) << IOC_DIRSHIFT)
        | ((ty as u32) << IOC_TYPESHIFT)
        | ((nr as u32) << IOC_NRSHIFT)
        | ((size_of::<T>() as u32) << IOC_SIZESHIFT)) as libc::c_ulong
}

#[repr(C)]
#[derive(Default)]
struct DrmModeCardRes {
    fb_id_ptr: u64,
    crtc_id_ptr: u64,
    connector_id_ptr: u64,
    encoder_id_ptr: u64,
    count_fbs: u32,
    count_crtcs: u32,
    count_connectors: u32,
    count_encoders: u32,
    min_width: u32,
    max_width: u32,
    min_height: u32,
    max_height: u32,
}

#[repr(C)]
#[derive(Default)]
struct DrmModeModeInfo {
    clock: u32,
    hdisplay: u16,
    hsync_start: u16,
    hsync_end: u16,
    htotal: u16,
    hskew: u16,
    vdisplay: u16,
    vsync_start: u16,
    vsync_end: u16,
    vtotal: u16,
    vscan: u16,
    vrefresh: u32,
    flags: u32,
    type_: u32,
    name: [u8; 32],
}

#[repr(C)]
#[derive(Default)]
struct DrmModeCrtc {
    set_connectors_ptr: u64,
    count_connectors: u32,
    crtc_id: u32,
    fb_id: u32,
    x: u32,
    y: u32,
    gamma_size: u32,
    mode_valid: u32,
    mode: DrmModeModeInfo,
}

#[repr(C)]
#[derive(Default)]
struct DrmModeFbCmd {
    fb_id: u32,
    width: u32,
    height: u32,
    pitch: u32,
    bpp: u32,
    depth: u32,
    handle: u32,
}

#[repr(C)]
#[derive(Default)]
struct DrmPrimeHandle {
    handle: u32,
    flags: u32,
    fd: i32,
}

#[repr(C)]
#[derive(Default)]
struct DrmGemClose {
    handle: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Default)]
struct DmaBufSync {
    flags: u64,
}

const DRM_IOCTL_GEM_CLOSE: libc::c_ulong = iow::<DrmGemClose>(b'd', 0x09);
const DRM_IOCTL_PRIME_HANDLE_TO_FD: libc::c_ulong = iowr::<DrmPrimeHandle>(b'd', 0x2D);
const DRM_IOCTL_MODE_GETRESOURCES: libc::c_ulong = iowr::<DrmModeCardRes>(b'd', 0xA0);
const DRM_IOCTL_MODE_GETCRTC: libc::c_ulong = iowr::<DrmModeCrtc>(b'd', 0xA1);
const DRM_IOCTL_MODE_GETFB: libc::c_ulong = iowr::<DrmModeFbCmd>(b'd', 0xAD);
const DMA_BUF_IOCTL_SYNC: libc::c_ulong = iow::<DmaBufSync>(b'b', 0x00);
const DMA_BUF_SYNC_READ: u64 = 1 << 0;
const DMA_BUF_SYNC_START: u64 = 0 << 2;
const DMA_BUF_SYNC_END: u64 = 1 << 2;

#[derive(Debug, Clone)]
struct ActiveCrtc {
    crtc_id: u32,
    display: DisplayInfo,
}

/// Direct Linux DRM/KMS framebuffer capture + `/dev/uinput` input injection backend.
///
/// Works completely independently of X11 or Wayland compositor protocols (including login
/// managers like GDM/SDDM/LightDM, Wayland compositors without portal approval, and console
/// sessions) when running with `CAP_SYS_ADMIN` / `video` + `input` permissions.
pub struct DrmKmsBackend {
    card_file: File,
    crtcs: Vec<ActiveCrtc>,
    uinput: Option<UinputDevice>,
}

impl DrmKmsBackend {
    pub fn open() -> Result<Self> {
        let mut cards = Vec::new();
        if let Ok(entries) = fs::read_dir("/dev/dri") {
            for e in entries.flatten() {
                if let Some(name) = e.file_name().to_str() {
                    if name.starts_with("card") {
                        cards.push(e.path());
                    }
                }
            }
        }
        cards.sort();
        if cards.is_empty() {
            bail!("no /dev/dri/card* DRM devices found");
        }

        let mut last_err = None;
        for card_path in &cards {
            match OpenOptions::new()
                .read(true)
                .write(true)
                .open(card_path)
                .or_else(|_| OpenOptions::new().read(true).open(card_path))
            {
                Ok(file) => match enumerate_active_crtcs(file.as_raw_fd()) {
                    Ok(crtcs) if !crtcs.is_empty() => {
                        let uinput = match UinputDevice::open() {
                            Ok(dev) => Some(dev),
                            Err(e) => {
                                warn!("DRM/KMS opened without uinput input injection: {e:#}");
                                None
                            }
                        };
                        debug!(
                            "DRM/KMS backend opened {} with {} active CRTC(s)",
                            card_path.display(),
                            crtcs.len()
                        );
                        return Ok(Self {
                            card_file: file,
                            crtcs,
                            uinput,
                        });
                    }
                    Ok(_) => {
                        last_err = Some(anyhow::anyhow!(
                            "{} has no active scanout CRTC",
                            card_path.display()
                        ));
                    }
                    Err(e) => last_err = Some(e),
                },
                Err(e) => last_err = Some(e.into()),
            }
        }

        // Nothing was scanning out. A compositor may have idle-disabled its outputs; ask it to
        // wake up with one net-zero pointer nudge, then re-enumerate once. Throttled so a truly
        // monitor-less host does not get nudged on every connection attempt.
        if try_wake_displays() {
            for card_path in cards {
                let Ok(file) = OpenOptions::new().read(true).open(&card_path) else {
                    continue;
                };
                if let Ok(crtcs) = enumerate_active_crtcs(file.as_raw_fd()) {
                    if !crtcs.is_empty() {
                        let uinput = UinputDevice::open().ok();
                        debug!(
                            "DRM/KMS backend opened {} after display wake with {} active CRTC(s)",
                            card_path.display(),
                            crtcs.len()
                        );
                        return Ok(Self {
                            card_file: file,
                            crtcs,
                            uinput,
                        });
                    }
                }
            }
        }

        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("no usable DRM/KMS device found")))
    }
}

/// Minimum gap between display-wake attempts; a host with no monitor must not be nudged repeatedly.
const WAKE_MIN_GAP: Duration = Duration::from_secs(20);

fn try_wake_displays() -> bool {
    use std::sync::Mutex;
    use std::time::Instant;
    static LAST_WAKE: Mutex<Option<Instant>> = Mutex::new(None);

    {
        let Ok(mut last) = LAST_WAKE.lock() else {
            return false;
        };
        if last.is_some_and(|t| t.elapsed() < WAKE_MIN_GAP) {
            return false;
        }
        *last = Some(Instant::now());
    }

    let Ok(mut dev) = UinputDevice::open() else {
        debug!("DRM display wake unavailable: cannot open /dev/uinput");
        return false;
    };
    match dev.wake_display() {
        Ok(()) => {
            info!("DRM: no output was scanning out; nudged the compositor to wake its displays");
            // Give the compositor time to re-enable outputs and program a CRTC.
            std::thread::sleep(Duration::from_millis(600));
            true
        }
        Err(e) => {
            debug!("DRM display wake failed: {e:#}");
            false
        }
    }
}

/// Cheap probe: can we actually READ a scanout framebuffer right now?
///
/// Enumerating an active CRTC is NOT enough: `DRM_IOCTL_MODE_GETFB` additionally requires
/// CAP_SYS_ADMIN or DRM master. A running GNOME/KDE compositor holds master, so an unprivileged
/// (or even logind-ACL-readable) node enumerates CRTCs fine yet every capture fails — the session
/// would stream zero frames. This probe therefore performs the real `GETFB` on the first active
/// CRTC and only reports true when the framebuffer handle is genuinely obtainable.
pub fn has_active_scanout() -> bool {
    let Ok(entries) = fs::read_dir("/dev/dri") else {
        return false;
    };
    let mut cards: Vec<_> = entries
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| n.starts_with("card") && !n.contains('-'))
        })
        .map(|e| e.path())
        .collect();
    cards.sort();
    for path in cards {
        let Ok(file) = OpenOptions::new().read(true).open(&path) else {
            continue;
        };
        let fd = file.as_raw_fd();
        let Ok(crtcs) = enumerate_active_crtcs(fd) else {
            continue;
        };
        let Some(first) = crtcs.first() else {
            continue;
        };
        let mut crtc = DrmModeCrtc {
            crtc_id: first.crtc_id,
            ..Default::default()
        };
        if unsafe { libc::ioctl(fd, DRM_IOCTL_MODE_GETCRTC as _, &mut crtc) } < 0
            || crtc.fb_id == 0
        {
            continue;
        }
        let mut fb = DrmModeFbCmd {
            fb_id: crtc.fb_id,
            ..Default::default()
        };
        if unsafe { libc::ioctl(fd, DRM_IOCTL_MODE_GETFB as _, &mut fb) } < 0 {
            debug!(
                "DRM probe: {} has an active CRTC but GETFB is denied ({}); a compositor holds DRM master",
                path.display(),
                std::io::Error::last_os_error()
            );
            continue;
        }
        if fb.handle != 0 {
            let close_cmd = DrmGemClose {
                handle: fb.handle,
                pad: 0,
            };
            unsafe {
                let _ = libc::ioctl(fd, DRM_IOCTL_GEM_CLOSE as _, &close_cmd);
            }
            return true;
        }
    }
    false
}

fn enumerate_active_crtcs(fd: libc::c_int) -> Result<Vec<ActiveCrtc>> {
    let mut res = DrmModeCardRes::default();
    if unsafe { libc::ioctl(fd, DRM_IOCTL_MODE_GETRESOURCES as _, &mut res) } < 0 {
        bail!(
            "DRM_IOCTL_MODE_GETRESOURCES failed: {}",
            std::io::Error::last_os_error()
        );
    }

    let mut crtc_ids = vec![0u32; res.count_crtcs as usize];
    let mut fb_ids = vec![0u32; res.count_fbs as usize];
    let mut conn_ids = vec![0u32; res.count_connectors as usize];
    let mut enc_ids = vec![0u32; res.count_encoders as usize];
    res.crtc_id_ptr = crtc_ids.as_mut_ptr() as u64;
    res.fb_id_ptr = fb_ids.as_mut_ptr() as u64;
    res.connector_id_ptr = conn_ids.as_mut_ptr() as u64;
    res.encoder_id_ptr = enc_ids.as_mut_ptr() as u64;

    if unsafe { libc::ioctl(fd, DRM_IOCTL_MODE_GETRESOURCES as _, &mut res) } < 0 {
        bail!("DRM_IOCTL_MODE_GETRESOURCES (pass 2) failed");
    }

    let mut active = Vec::new();
    for (idx, &crtc_id) in crtc_ids.iter().enumerate() {
        let mut crtc = DrmModeCrtc {
            crtc_id,
            ..Default::default()
        };
        if unsafe { libc::ioctl(fd, DRM_IOCTL_MODE_GETCRTC as _, &mut crtc) } < 0 {
            continue;
        }
        if crtc.fb_id == 0 || crtc.mode_valid == 0 || crtc.mode.hdisplay == 0 {
            continue;
        }
        active.push(ActiveCrtc {
            crtc_id,
            display: DisplayInfo {
                id: idx as u32,
                name: format!("DRM-CRTC-{crtc_id}"),
                x: crtc.x as i32,
                y: crtc.y as i32,
                width: crtc.mode.hdisplay,
                height: crtc.mode.vdisplay,
                scale_millifactor: 1000,
                refresh_mhz: crtc.mode.vrefresh.max(60) * 1000,
                is_primary: active.is_empty(),
            },
        });
    }
    Ok(active)
}

impl DesktopBackend for DrmKmsBackend {
    fn name(&self) -> &'static str {
        "drm-kms"
    }

    fn capabilities(&self) -> Capabilities {
        let mut caps = Capabilities::all_standard();
        caps = Capabilities(
            caps.0
                & !(Capabilities::DYNAMIC_RESIZE
                    | Capabilities::CURSOR_SHAPE
                    | Capabilities::CLIPBOARD_TEXT),
        );
        caps
    }

    fn displays(&mut self) -> Result<Vec<DisplayInfo>> {
        Ok(self.crtcs.iter().map(|c| c.display.clone()).collect())
    }

    fn capture_frame(&mut self, display_id: Option<u32>) -> Result<Option<CapturedFrame>> {
        let target = display_id
            .and_then(|id| self.crtcs.iter().find(|c| c.display.id == id))
            .or_else(|| self.crtcs.first())
            .context("no active DRM CRTC")?;

        let fd = self.card_file.as_raw_fd();
        let mut crtc = DrmModeCrtc {
            crtc_id: target.crtc_id,
            ..Default::default()
        };
        if unsafe { libc::ioctl(fd, DRM_IOCTL_MODE_GETCRTC as _, &mut crtc) } < 0 {
            bail!("DRM_IOCTL_MODE_GETCRTC failed");
        }
        if crtc.fb_id == 0 {
            return Ok(None);
        }

        let mut fb = DrmModeFbCmd {
            fb_id: crtc.fb_id,
            ..Default::default()
        };
        if unsafe { libc::ioctl(fd, DRM_IOCTL_MODE_GETFB as _, &mut fb) } < 0 {
            bail!(
                "DRM_IOCTL_MODE_GETFB failed (requires CAP_SYS_ADMIN / DRM master): {}",
                std::io::Error::last_os_error()
            );
        }
        if fb.handle == 0 || fb.width == 0 || fb.height == 0 {
            return Ok(None);
        }

        let mut prime = DrmPrimeHandle {
            handle: fb.handle,
            flags: libc::O_CLOEXEC as u32,
            fd: -1,
        };
        let prime_rc = unsafe { libc::ioctl(fd, DRM_IOCTL_PRIME_HANDLE_TO_FD as _, &mut prime) };

        let close_cmd = DrmGemClose {
            handle: fb.handle,
            pad: 0,
        };
        unsafe {
            let _ = libc::ioctl(fd, DRM_IOCTL_GEM_CLOSE as _, &close_cmd);
        }

        if prime_rc < 0 || prime.fd < 0 {
            bail!(
                "DRM_IOCTL_PRIME_HANDLE_TO_FD failed: {}",
                std::io::Error::last_os_error()
            );
        }

        let map_size = (fb.pitch as usize) * (fb.height as usize);
        let mapped = unsafe {
            libc::mmap(
                ptr::null_mut(),
                map_size,
                libc::PROT_READ,
                libc::MAP_SHARED,
                prime.fd,
                0,
            )
        };
        if mapped == libc::MAP_FAILED {
            unsafe {
                libc::close(prime.fd);
            }
            bail!("mmap(DMA-BUF) failed: {}", std::io::Error::last_os_error());
        }

        let sync_start = DmaBufSync {
            flags: DMA_BUF_SYNC_START | DMA_BUF_SYNC_READ,
        };
        let sync_end = DmaBufSync {
            flags: DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ,
        };
        let pixels = unsafe {
            let _ = libc::ioctl(prime.fd, DMA_BUF_IOCTL_SYNC as _, &sync_start);
            let slice = std::slice::from_raw_parts(mapped as *const u8, map_size);
            let copied = slice.to_vec();
            let _ = libc::ioctl(prime.fd, DMA_BUF_IOCTL_SYNC as _, &sync_end);
            libc::munmap(mapped, map_size);
            libc::close(prime.fd);
            copied
        };

        Ok(Some(CapturedFrame {
            display_id: target.display.id,
            width: fb.width as u16,
            height: fb.height as u16,
            stride_bytes: fb.pitch as usize,
            format: PixelFormat::Bgrx8888,
            pixels,
            damage_rects: None,
        }))
    }

    fn inject_pointer_move(&mut self, ev: PointerMove) -> Result<()> {
        if let Some(ref mut dev) = self.uinput {
            dev.pointer_move(ev)?;
        }
        Ok(())
    }

    fn inject_pointer_button(&mut self, ev: PointerButton) -> Result<()> {
        if let Some(ref mut dev) = self.uinput {
            dev.pointer_button(ev)?;
        }
        Ok(())
    }

    fn inject_pointer_scroll(&mut self, ev: PointerScroll) -> Result<()> {
        if let Some(ref mut dev) = self.uinput {
            dev.pointer_scroll(ev)?;
        }
        Ok(())
    }

    fn inject_key(&mut self, ev: KeyEvent) -> Result<()> {
        if let Some(ref mut dev) = self.uinput {
            dev.key_event(ev)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drm_ioctl_struct_abi_sizes_match_linux_kernel() {
        assert_eq!(size_of::<DrmModeCardRes>(), 64);
        assert_eq!(size_of::<DrmModeModeInfo>(), 68);
        assert_eq!(size_of::<DrmModeCrtc>(), 104);
        assert_eq!(size_of::<DrmModeFbCmd>(), 28);
        assert_eq!(size_of::<DrmPrimeHandle>(), 12);
        assert_eq!(size_of::<DrmGemClose>(), 8);
    }
}
