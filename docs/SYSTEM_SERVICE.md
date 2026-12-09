# FerrumDesk 系统服务模式 — 真实桌面直控（零 Portal 弹窗）

**目标**：远程操作与坐在机器前操作物理显示器/键盘/鼠标**完全一致**——同一个登录会话、同一套应用、同一个桌面，不是 Xvfb、不是独立虚拟桌面。

## 原理

| 组件 | 实现 | 效果 |
|---|---|---|
| 画面 | root 直抓**真实 Xorg 会话**的 MIT-SHM 帧缓冲 | 与物理显示器逐像素一致 |
| 输入 | 内核 `/dev/uinput` 虚拟键鼠（真实 Linux）/ XTest（WSL 等无 evdev 环境） | 物理设备语义，**锁屏也能输入** |
| 授权 | X11 无 portal 概念 | **零弹窗**，无人值守可用 |
| 发现 | 自动从 `/proc`、`/run/user/*` 重建活动桌面用户的 `DISPLAY`/`XAUTHORITY` | systemd 裸环境直接可用 |

## 前提：桌面会话必须是 X11（Xorg）

**GNOME Wayland 的 portal 授权弹窗是合成器安全模型，无法绕开**（RustDesk/ToDesk 在 Wayland 上同样受限）。X11 会话没有这个限制，且**不是妥协桌面**——就是同一个 GNOME/Ubuntu 桌面。

切换方法（一次性）：
1. 注销当前会话
2. 登录界面点击用户名后，右下角**齿轮图标** → 选择 **"Ubuntu on Xorg"**（或 "GNOME on Xorg"）
3. 登录。此后系统记住该选择

验证：`echo $XDG_SESSION_TYPE` 应输出 `x11`。

> 若必须保留 Wayland：交互式场景仍走 portal（首次授权后 restore_token 免弹窗）；无人值守/锁屏场景请用 X11 会话。

## 部署（Ubuntu / Debian）

```bash
# 1. 安装二进制
sudo install -m755 ferrumd-linux-x86_64 /usr/local/bin/ferrumd

# 2. 生成认证 token（必须，服务监听 0.0.0.0）
sudo mkdir -p /etc/ferrumd
openssl rand -hex 32 | sudo tee /etc/ferrumd/token >/dev/null
sudo chmod 600 /etc/ferrumd/token

# 3. 安装 systemd 系统单元
sudo install -m644 deploy/ferrumd-system.service /etc/systemd/system/ferrumd.service
sudo systemctl daemon-reload
sudo systemctl enable --now ferrumd

# 4. 查看 token（客户端连接时用）
sudo cat /etc/ferrumd/token
```

FerrumTerm 连接：协议选 **FerrumDesk (FDP)** → TCP 直连 `主机IP:14900` → 填入 token。

## 安全

- 服务默认监听 `0.0.0.0:14900`，**BLAKE3 挑战-响应认证强制启用**（token 文件）
- 建议防火墙/安全组限制来源 IP，或改 `--listen 127.0.0.1:14900` 配合 SSH 隧道
- token 不出现在命令行（`--auth-token-file`），`ps` 看不到

## 已验证

- root ferrumd 抓取真实 Xorg 会话（dummy 驱动模拟物理输出）：`backend=x11-shm`，画面与本地一致
- FDP 键盘注入真实会话：实测输入 `fdproot` 成功写入目标应用
- 真实硬件上 uinput 自动启用（检测 `/dev/input/event*`）；WSL2 无 evdev 时自动回退 XTest

## 与虚拟桌面模式的区别

| | `--system-service`（本文） | `--virtual-session` |
|---|---|---|
| 桌面 | **用户真实登录会话** | 独立 Xvfb 会话 |
| 物理显示器同步 | ✅ 完全一致 | ❌ 无关 |
| 锁屏可控 | ✅（uinput） | 不适用 |
| 适用 | 远程控制真实机器 | 无头服务器跑独立任务 |
