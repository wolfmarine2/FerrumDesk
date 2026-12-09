# FerrumDesk

[English](README.md) | **简体中文**

[![CI](https://github.com/wolfmarine2/FerrumDesk/actions/workflows/ci.yml/badge.svg)](https://github.com/wolfmarine2/FerrumDesk/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-100%25%20纯原生-orange.svg)](https://www.rust-lang.org/)
[![Protocol](https://img.shields.io/badge/Protocol-FDP%20v1-0078D6.svg)](docs/PROTOCOL.md)

**FerrumDesk** 是 **[FerrumTerm](https://github.com/wolfmarine2/ferrumterm)** 的配套 **100% 纯 Rust Linux 远程桌面服务端 (`ferrumd`) 与自研桌面协议栈 (FDP — Ferrum Desktop Protocol)**。

将编译出的单个绿色可执行文件 `ferrumd` 通过 SSH 上传到目标 Linux 机器的 `/tmp/ferrumd` 即可直接运行（`/tmp/ferrumd --stdio`）——**零 `libX11` / `libxcb` / `libdbus` / `libwayland-client` / `libpipewire` / `libdrm` 编译期动态库依赖**，内置 SSH 环境图形会话自动发现引擎，全面兼容主流 Linux X11、Wayland、DRM/KMS 以及无头服务器虚拟桌面环境。

---

## 核心特性

### 全面的 Linux 多桌面环境兼容矩阵
- **X11 (Xorg)** *（GNOME-X11、KDE-X11、XFCE、MATE、Cinnamon、LXQt、LXDE、i3、Openbox、Deepin DDE、麒麟 UKUI、Budgie、Unity）*：
  - 基于纯 Rust `x11rb` 协议栈，原生支持 **MIT-SHM** 共享内存高速抓屏、**XDamage** 脏矩形追踪、**XRandR** 多显示器拓扑与动态分辨率自适应、**XFixes** 原生光标图像采集与 **XTest** 键鼠/Unicode 注入。
- **Wayland 主流桌面（GNOME Mutter、KDE Plasma KWin、COSMIC、统信/麒麟 Wayland）**：
  - 基于纯 Rust `zbus` 实现 **`org.freedesktop.portal.RemoteDesktop` + `ScreenCast`**，支持 `restore_token` 持久化缓存（首次授权后重连免弹窗）。
  - 自研纯 Rust **SPA POD** 编解码器 + 运行时 **`dlopen("libpipewire-0.3.so.0")`** 动态加载 PipeWire 视频流接收器，彻底消除编译期动态库依赖。
- **Wayland wlroots 直连** *（Sway、Hyprland、LabWC、Wayfire、River）*：
  - 基于纯 Rust `wayland-client` 线协议直连 `zwlr_screencopy_manager_v1`（`memfd` 共享内存 + 脏区域）与 `zwlr_virtual_pointer_manager_v1` + `zwp_virtual_keyboard_v1`，**全程零授权弹窗**。
- **DRM/KMS + `/dev/uinput` 兜底**：
  - 纯 Rust Linux 内核 `ioctl` 直接抓取 `/dev/dri/card*` 帧缓冲并通过 `/dev/uinput` 注入键鼠，适用于登录界面（GDM/SDDM/LightDM）、控制台或高权限直连场景。
- **无头服务器虚拟桌面 (`--virtual-session`)**：
  - 面对无图形界面的 Linux 云服务器/容器时，自动分配空闲显示号并拉起 `Xvfb` 虚拟会话（可选自动拉起轻量级 WM/DE），支持 XRandR 动态调分辨率，断开连接后自动清理子进程无残留。

### 专为 SSH 零安装运维打磨
- **SSH 图形会话自动发现**：即使在没有任何图形环境变量的 SSH `exec` 通道中运行，也能自动扫描 `/proc/<pid>/environ`、`/run/user/$UID`（`wayland-*`、`bus`、`pipewire-0`、`Xauthority`）与 `/tmp/.X11-unix/X*`，精准找回当前桌面会话并自动选择最优后端。
- **三种传输模式**：
  - `--stdio`：直接复用 `FerrumTerm` 的 SSH `exec` 通道（免开端口、免重复加密，日志严格输出至 stderr）。
  - `--listen <ADDR>`：TCP 守护进程模式，支持 `127.0.0.1:0` 随机端口 + `--json` 就绪事件供 SSH `-L` 隧道对接。
  - `--unix <PATH>`：本机 Unix Domain Socket 模式。
- **进程卫生与自动退出**：启用 Linux `PR_SET_PDEATHSIG(SIGTERM)` 守护，SSH 意外断开即刻安全退出；支持 `--self-cleanup` 在退出时自动删除 `/tmp/ferrumd`。

### 自研 FDP v1 协议与纯 Rust 混合编码
- **零外部 C 编码库混合编码器**：
  - **XXH3-64 脏块跳过**：静止区域 64×64 瓦片发送 0 字节。
  - **`SolidFill` 纯色块**：单色区域压缩至 4 字节。
  - **文本/UI 无损通道（`QOI` / `LZ4` / `Zstd`）**：代码编辑器与终端字体锐利无锯齿。
  - **高熵图片自适应 `JPEG`**：壁纸、图片与视频区域自动切换纯 Rust JPEG 压缩。
- **整帧 H.264 视频 + GPU 硬件编码** *（默认视频模式 `--video h264`）*：
  - 编码器按主机能力自动选择，**GPU 优先，与 RustDesk / CrossDesk 同一思路**：**`h264_nvenc`**（NVIDIA，直接吃 BGR 原始帧，CPU 零色彩转换）→ **`h264_vaapi`**（Intel / AMD）→ **`libx264`** → 内建 **OpenH264**（任何机器都能跑）。`--video tiles` 保留像素级无损的瓦片模式。
  - FFmpeg 与 PipeWire 一样在运行时 `dlopen`（支持 FFmpeg 4.4 → 8.x），二进制**依旧零编译期依赖**：没装 FFmpeg 的机器自动使用 OpenH264。
  - `--video-encoder auto|nvenc|vaapi|libx264|openh264` 可固定某个编码器；`ferrumd --probe` 会**真实打开**每个编码器，直接报告哪些能在 4K60 下工作、不能用的原因是什么。
  - 硬件编码前提：显卡驱动（NVIDIA 专有驱动提供 `libnvidia-encode.so.1`；Intel / AMD 需要 VA-API 驱动和 `/dev/dri/renderD*`），以及发行版的 FFmpeg 运行库（`libavcodec` / `libavutil`）。
- **Windows ↔ Linux 跨平台键位映射**：`fdp-protocol::keysym` 内置完整的 `Win32 VK_*` ↔ `X11 KeySym` ↔ `Linux evdev` 映射表，同时支持 `TextInput`（CJK 输入法直通）与双向剪贴板同步。
- **可选 BLAKE3 挑战-响应认证**：TCP 监听模式下通过 `--auth-token` 启用零明文口令认证。

---

## 目录结构

```text
FerrumDesk/
├── crates/
│   ├── fdp-protocol/     # 100% 纯 Rust 跨平台 FDP v1 线协议、认证、键位映射与混合瓦片编解码
│   ├── ferrumd/          # Linux 单文件服务端（X11 / Wayland / DRM / Headless 虚拟桌面）
│   └── fdp-client/       # 100% 纯 Rust 跨平台异步客户端库（可直接集成进 FerrumTerm）+ fdp-cli 工具
├── docs/
│   ├── ARCHITECTURE.md   # 系统架构、零依赖策略与 Linux 多桌面环境兼容矩阵
│   └── PROTOCOL.md       # FDP v1 线协议规范与 FerrumTerm 集成示例
├── deploy/
│   ├── ferrumd.service           # systemd 用户级常驻服务配置
│   └── ferrumd-ssh-bootstrap.sh  # SSH 一键上传并启动 /tmp/ferrumd --stdio 参考脚本
└── .github/workflows/
    ├── ci.yml            # GitHub Actions CI（检查、单元测试、Xvfb 实测、零依赖校验）
    └── release.yml       # 打 v* 标签自动构建多架构 Release 二进制与 SHA256SUMS
```

详细架构设计与协议规范请参阅 [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) 与 [docs/PROTOCOL.md](docs/PROTOCOL.md)。

---

## 快速开始

### 从源码编译

```bash
git clone https://github.com/wolfmarine2/FerrumDesk.git
cd FerrumDesk

# 编译单文件 Release 二进制 -> target/release/ferrumd 与 target/release/fdp-cli
cargo build --workspace --release

# 运行单元测试与真实 Xvfb 端到端集成测试
cargo test --workspace
```

### 探测目标 Linux 桌面兼容性

```bash
# 查看当前主机的桌面环境、显示服务、Socket 探测与推荐后端降级链
ferrumd --probe

# 输出机器可读 JSON（供 FerrumTerm 预检）
ferrumd --probe --json
```

### 运行服务端 `ferrumd`

```bash
# 1. SSH 通道按需运行（FerrumTerm 推荐方式）
/tmp/ferrumd --stdio --self-cleanup

# 2. TCP 常驻或一次性监听（支持 BLAKE3 Token 鉴权）
ferrumd --listen 127.0.0.1:0 --once --json --auth-token "your-secret-token"

# 3. 在无图形界面的 Linux 服务器上拉起私有虚拟桌面
ferrumd --listen 127.0.0.1:14900 --virtual-session --geometry 1440x900
```

### 使用 `fdp-cli` 验证与压测

```bash
# 通过 --stdio 拉起虚拟桌面并截取首帧 PNG
fdp-cli --stdio "target/release/ferrumd --stdio --virtual-session" screenshot --out desktop.png

# 查询远程会话信息与实时帧率/带宽基准测试
fdp-cli --tcp 127.0.0.1:14900 info
fdp-cli --tcp 127.0.0.1:14900 bench --seconds 5
```

---

## 开源协议

本项目基于 [MIT License](LICENSE) 开源。
