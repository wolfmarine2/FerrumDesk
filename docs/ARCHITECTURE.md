# FerrumDesk Architecture & Linux Multi-DE Compatibility

## 1. Overview

**FerrumDesk** is a modular pure-Rust Cargo workspace built as the Linux remote desktop companion for **[FerrumTerm](https://github.com/wolfmarine2/ferrumterm)**:

```mermaid
flowchart LR
    FT["FerrumTerm (Windows)\nor fdp-cli"] -- "SSH exec: /tmp/ferrumd --stdio\n(or TCP / Unix socket)" --> SRV["ferrumd FDP v1 Server\n(Async Transport + Pacing)"]
    SRV --> ENC["HybridTileEncoder\n(XXH3 Skip + SolidFill + QOI/LZ4/Zstd + JPEG)"]
    SRV --> DISC["SSH Session Auto-Discovery\n(/proc, /run/user, loginctl, X11 sockets)"]
    DISC --> SEL["DesktopBackend Selector\n(Graceful Multi-DE Fallback Chain)"]
    SEL --> X11["X11 Backend (x11rb)\nMIT-SHM + XDamage + XRandR + XFixes + XTest"]
    SEL --> WLR["Wayland wlroots Backend\nzwlr_screencopy + virtual-pointer/keyboard"]
    SEL --> PORTAL["Wayland XDG Portal Backend\nzbus Portal + dlopen(libpipewire-0.3.so.0)"]
    SEL --> DRM["DRM/KMS + /dev/uinput\nPure-Rust Linux ioctl Fallback"]
    SEL --> VIRT["Headless Virtual Session\nXvfb + Auto DE/WM"]
```

---

## 2. Single-Binary Portability (Zero C Library Link Dependencies)

A core requirement of `ferrumd` is that **FerrumTerm can upload a single compiled binary to `/tmp/ferrumd` on virtually any Linux host** (Ubuntu, Debian, Fedora, Arch, RHEL/Rocky/Alma, openSUSE, Deepin/UOS, Kylin, Alpine) and execute it immediately without `libX11.so`, `libxcb.so`, `libdbus-1.so`, `libwayland-client.so`, `libpipewire-0.3.so`, or `libdrm.so` missing-library crashes.

| Subsystem | Implementation Strategy | Compile-Time C `.so` Dep? |
| :--- | :--- | :--- |
| **X11** | `x11rb` pure-Rust wire protocol over Unix socket + SysV `shmget`/`shmat` | **None** |
| **Wayland (wlroots)** | `wayland-client` pure-Rust `client_rs` wire backend + `memfd_create` | **None** |
| **XDG Desktop Portal** | `zbus` pure-Rust D-Bus wire implementation | **None** |
| **PipeWire ScreenCast** | Pure-Rust SPA POD builder/parser + runtime `dlopen("libpipewire-0.3.so.0")` via `libloading` | **None** |
| **DRM/KMS & Input** | Direct Linux kernel `ioctl` wrappers via `libc` | **None** |
| **Video/Tile Codecs** | Pure-Rust `QOI`, `lz4_flex`, static `zstd`, `jpeg-encoder`, `zune-jpeg` | **None** |

---

## 3. Linux Desktop Environment Compatibility Matrix

| Desktop Environment / Compositor | Display Server | Primary Backend | Input Injection | Dynamic Resize | Popup Free? |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **GNOME (Ubuntu / Fedora / Debian)** | Wayland (Mutter) | `wayland-portal-pipewire` | Portal `RemoteDesktop` | No (compositor-managed) | After 1st approval (`restore_token`) |
| **GNOME** | X11 (Xorg) | `x11-shm` | `XTest` | Yes (`XRandR`) | Yes |
| **KDE Plasma 5 / 6** | Wayland (KWin) | `wayland-portal-pipewire` | Portal `RemoteDesktop` | No | After 1st approval (`restore_token`) |
| **KDE Plasma** | X11 (Xorg) | `x11-shm` | `XTest` | Yes (`XRandR`) | Yes |
| **Sway / Hyprland / LabWC / Wayfire / River** | Wayland (wlroots) | `wayland-wlr` | `zwlr_virtual_pointer` + `zwp_virtual_keyboard` | No | **Yes (zero popup!)** |
| **COSMIC** | Wayland | `wayland-portal-pipewire` | Portal `RemoteDesktop` | No | After 1st approval |
| **XFCE / MATE / Cinnamon / LXQt / LXDE** | X11 (Xorg) | `x11-shm` | `XTest` | Yes (`XRandR`) | Yes |
| **i3 / Openbox / Awesome / Fluxbox / Budgie / Unity** | X11 (Xorg) | `x11-shm` | `XTest` | Yes (`XRandR`) | Yes |
| **Deepin (DDE) / Kylin (UKUI)** | X11 / Wayland | `x11-shm` / `wayland-portal-pipewire` | `XTest` / Portal | Yes (X11) | Yes / Token |
| **Login Screen (GDM/SDDM/LightDM) / Console** | DRM/KMS | `drm-kms` | `/dev/uinput` | No | Yes (requires `video`+`input` or root) |
| **Headless Linux Server / Cloud VM / Docker** | None | `virtual-xvfb` | `XTest` | Yes (`XRandR`) | **Yes (auto-spawned)** |

---

## 4. SSH Graphical Session Auto-Discovery

When `FerrumTerm` runs `/tmp/ferrumd --stdio` inside a fresh SSH `exec` channel, standard session variables (`DISPLAY`, `WAYLAND_DISPLAY`, `XAUTHORITY`, `DBUS_SESSION_BUS_ADDRESS`, `XDG_CURRENT_DESKTOP`) are usually empty.

`ferrumd::session::discover` automatically reconstructs the active desktop context through a multi-stage pipeline:

1. Honors explicit CLI overrides (`--display`, `--wayland-display`, `--xauthority`, `--dbus-address`).
2. Infers `XDG_RUNTIME_DIR=/run/user/<uid>` if missing.
3. Scans `/proc/<pid>/environ` for processes owned by the same UID matching known Linux compositors & desktop managers (`gnome-shell`, `plasmashell`, `kwin_wayland`, `xfce4-session`, `sway`, `Hyprland`, `cinnamon`, `mate-session`, `dde-desktop`, `ukui-session`, `Xorg`, etc.).
4. Probes `/run/user/<uid>` for live connectable sockets (`wayland-*`, `bus`, `pipewire-0`) and GDM/Mutter/KDE `Xauthority` files.
5. Falls back to scanning `/tmp/.X11-unix/X*` and `~/.Xauthority`.
6. Classifies the `DesktopEnvironment` and `DisplayServerKind`, then executes the tailored backend priority chain (with optional fallback to a private headless `Xvfb` virtual desktop when no graphical session exists).

Run `ferrumd --probe` (or `ferrumd --probe --json`) on any target Linux host to inspect the exact discovery results and recommended backend chain.

---

## 5. Lifecycle & Process Hygiene

- **`PR_SET_PDEATHSIG(SIGTERM)`**: When launched over an SSH `exec` channel, the Linux kernel immediately delivers `SIGTERM` to `ferrumd` if `sshd` terminates or the network connection drops abruptly.
- **Kernel-guaranteed SHM cleanup**: X11 MIT-SHM segments are marked `IPC_RMID` immediately after `XShmAttach`, guaranteeing zero leaked SysV shared memory segments even on `SIGKILL`.
- **Virtual session cleanup**: `VirtualSessionBackend::drop` terminates both the spawned WM and `Xvfb` child processes cleanly.
- **Optional `--self-cleanup`**: When running from `/tmp/ferrumd`, automatically unlinks the temporary binary on exit.
