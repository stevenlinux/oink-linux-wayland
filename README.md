<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/assets/banner-dark.png">
    <img alt="Oink — Oink Is Not only a KVM" src=".github/assets/banner-light.png" width="860">
  </picture>
</p>

# Oink for Linux (Wayland and X11, unofficial port)

> **Modification notice:** This repository is an **unofficial, modified Linux (Wayland and X11) port** of [Oink](https://github.com/oinkvm/oink). It is **not** the original Oink, and it is **not affiliated with or endorsed by** the original project. The original copyright, attribution and license notices are retained. See [LICENSE](LICENSE) and [LICENSE-ADDITIONAL-TERMS.md](LICENSE-ADDITIONAL-TERMS.md).
>
> **Development disclosure:** This port was built with **ZCode** (AI coding agent) using the **DeepSeek V4.1-Flash** model, with hands-on verification on the systems listed below. It is an AI-assisted modification; review the code before relying on it in production.

**English** | [简体中文](#简体中文)

---

## English

### What this is

Oink is a peer-to-peer software KVM: one set of keyboard, mouse, clipboard and (on the original platforms) audio can be shared between computers. The upstream project targets macOS and Windows. This repository is a **Linux port (Wayland and X11)** that keeps the peer-to-peer protocol, pairing, layout and routing model, and adds native Linux backends.

### Supported features on Linux

| Area | Linux implementation | Status |
| --- | --- | --- |
| Input capture | `evdev` on `/dev/input/event*`, `EVIOCGRAB`, hotplug rescans, keyboard/media keys, relative mice, basic touchpad | ✅ Tested |
| Input injection | `uinput` virtual keyboard and absolute pointer (X11 uses this directly; Xorg maps it across the whole virtual screen). Wayland additionally uses the compositor-native **libei/EIS** absolute pointer via `xdg-desktop-portal` RemoteDesktop | ✅ Tested |
| Multi-monitor pointer | EIS `ei_pointer_absolute` in compositor **global logical coordinates**; COSMIC advertises per-output regions (e.g. `0,0 1920×1080` + `1920,0 2560×1440`) | ✅ Tested on KDE and COSMIC |
| Display enumeration | KDE `kscreen-doctor -j`, COSMIC `cosmic-randr list --kdl`, wlroots `wlr-randr --json`, X11 `xrandr --query`; 2 s polling; manual **Refresh layout** button | ✅ Tested |
| Layout write | KDE `kscreen-doctor output.<name>.position.<x>,<y>`, X11 `xrandr --output … --pos`, wlroots `wlr-randr --output … --pos`, COSMIC `cosmic-randr position <name> <x> <y>` (negative origins refused because cosmic-randr renormalizes them); positions only, clone groups refused, reads back the tool's report | ✅ KScreen on KDE; xrandr under Xvfb; wlr-randr under headless sway; COSMIC unit-tested only |
| Clipboard | Wayland `wlr-data-control` via `wl-clipboard-rs`; X11 `CLIPBOARD` owner/server with XFixes ownership events, a 200 ms owner poll fallback plus a 1 s TIMESTAMP probe for same-owner re-copies, and ICCCM INCR for large transfers. Both offer text, HTML, RTF, PNG and `text/uri-list` | ✅ Wayland tested on KDE/COSMIC; X11 roundtrip, INCR and file lists verified under Xvfb |
| Audio | Capture: `parec` on the default output's monitor, or in `global` scope one monitor per sink mixed in-process at 48 kHz f32 stereo (no virtual sink, no rerouting); playback: cpal ALSA output; source mute with a crash-recovery journal (sinks whose monitor follows the sink volume, e.g. PulseAudio or pulse-created virtual sinks, stay audible so forwarding is never silenced) | ✅ Host smoke test (loopback playback open at 128 frames); global scope verified with a temporary second sink — a tone on the non-default sink peaked at −6 dBFS, while default scope heard digital silence; muted hardware-sink capture still peaked at −6 dBFS and the mute state was restored |
| Touchpad gestures | Multi-finger contacts forwarded as raw MT frames (`oink.input.contacts/1`); the receiver replays them on a real uinput touchpad (MT slots, `BTN_TOOL_*` finger-count bits, 100×70 mm) so its compositor runs scroll, pinch, rotate and three/four-finger swipes itself. Single-finger movement stays on the pointer path. Windows and capable Linux receivers use native contacts; macOS receivers keep mapped gestures | ✅ Replay verified at the libinput level (pinch recognized); a two-node QUIC integration test covers pairing, capability negotiation and injection; physical two-machine gestures still need a hardware pass |
| Cursor hiding | X11: `XFixesHideCursor` on the root window (any X11 desktop) plus a one-shot park at the handoff point; Wayland: fully transparent Xcursor theme via `plasma-apply-cursortheme` (KDE), pointer parked through the existing EIS/uinput injector; the original theme survives a crash via `~/.cache/oink/cursor-theme` | ✅ X11 XFixes path verified under Xvfb; KDE theme path tested on KDE |
| File transfer drop zone | Tray **File transfer…** or `--drop` opens a small always-on-top window; dropping files publishes them as `text/uri-list` on the local clipboard, and the ordinary clipboard sync carries them to the peer for pasting. Wayland forbids injecting drags into other apps, but allows dropping into our own window | ✅ Implemented |
| File clipboard | Remote files are downloaded to `~/.cache/oink/clipboard-files/` and published as **local** `text/uri-list` paths; copied PNG files are also offered as `image/png`; selections up to 8 GiB (verified with a 556 MiB archive) | ✅ Tested both directions |
| Pairing | Six-digit code flow, stale-revision refresh/retry after cancel or reconnect, live pairing events | ✅ Implemented |
| System tray | StatusNotifierItem via libayatana-appindicator; menu **Show Oink / Quit Oink**; closing the window keeps sharing in the tray | ✅ Tested KDE and COSMIC |
| Group / layout / routing | Upstream peer-to-peer group logic reused; live layout and device-card events fixed for the Linux shell | ✅ Tested |
| Packaging | Single-binary AppImage (UI + `--backend` service); x86_64 and arm64 builds | ✅ x86_64 tested; arm64 built and smoked in CI |

**Not available on Linux yet**

- Native cross-device **drag and drop**: Wayland does not let a normal client observe another app's drag session or inject one into another app, and XWayland has no Xdnd-to-Wayland drag bridge (`xwayland-selection.c` only handles clipboard selection, it never calls `wl_data_device.start_drag`). Use **Ctrl+C / Ctrl+V** instead; files and images are transferred by the clipboard.
- Native application menus, update channel, and continuous cursor freezing on Wayland: the pointer is made invisible (KDE theme) and parked once at the handoff point through EIS/uinput, but a normal Wayland client cannot keep rewriting the compositor pointer. Games that render their own cursor keep drawing it. X11 sessions hide the pointer through XFixes and park it the same way.

### Tested systems

| System | Desktop | Display layout | What was tested |
| --- | --- | --- | --- |
| Debian GNU/Linux 13 (trixie), x86_64 | KDE Plasma 6, Wayland | 2160×1440 single output | UI, backend, KDE display backend, clipboard, EIS pointer, tray, AppImage |
| Pop!_OS 24.04 LTS, x86_64 | COSMIC Epoch 1, Wayland | `HDMI-A-3` 1920×1080 + `HDMI-A-4` 2560×1440 | UI, backend, COSMIC display backend, clipboard, **multi-monitor EIS pointer**, tray, AppImage, file/PNG transfer |

Two nodes were paired on the same LAN. The following paths were exercised end to end: keyboard/mouse sharing, multi-monitor pointer movement (COSMIC), layout propagation, device-card updates, text clipboard, file clipboard (`text/uri-list` localized on the receiver), and PNG image clipboard.

Not tested: GNOME, a real Xorg desktop (the X11 backend is exercised under Xvfb), mixed-DPI multi-monitor, ARM64 hardware (CI builds and smokes the arm64 AppImage), cross-machine audio (host smoke only), physical two-machine touchpad gestures (the protocol path has a two-node integration test), native drag and drop.

### Install (AppImage)

Download the latest AppImage from [Releases](https://github.com/helloydh007/oink-linux-wayland/releases).

System dependencies (not bundled):

```bash
# Debian / Ubuntu
sudo apt install libwebkit2gtk-4.1-0 libayatana-appindicator3-1
# KDE Plasma also needs kscreen (kscreen-doctor); COSMIC ships cosmic-randr;
# wlroots compositors (sway/niri) need wlr-randr for enumeration and layout writes
```

Input permissions (one-time): Oink reads `/dev/input` and injects through `/dev/uinput`.

```bash
sudo packaging/linux/install-input-permissions.sh
```

This installs `/etc/udev/rules.d/71-oink-input.rules` (systemd-logind `uaccess`). The UI can also install it through a `pkexec` prompt.

Remote-control consent: when the backend starts, approve the **Remote Desktop / remote control** portal dialog. Approval enables libei/EIS multi-monitor pointer control. Denial keeps the `uinput` fallback, which COSMIC maps to a single output. On desktops that offer “remember”, check it to avoid a prompt on every launch.

Run:

```bash
chmod +x oink-linux-wayland-*.AppImage
./oink-linux-wayland-*.AppImage
# Without FUSE:
./oink-linux-wayland-*.AppImage --appimage-extract-and-run
```

### Build

The build is reproducible in Docker (see [LINUX.md](LINUX.md) for details):

```bash
build-support/docker/run-builder.sh
docker exec oink-builder bash -c 'cd /src && npm ci --engine-strict=false && npm run -w apps/oink build'
docker exec oink-builder bash -c 'cd /src && cargo build --release -p oink-ui --features custom-protocol'
docker exec oink-builder bash -c 'cd /src && packaging/linux/build-appimage.sh /cargo-target/release/oink /src/dist/Oink_0.3.7_amd64.AppImage'
```

### Development tools

- **ZCode** — the AI coding agent used to explore, modify, build, deploy and test this port.
- **DeepSeek V4.1-Flash** — the model used by ZCode for code generation and analysis.
- Upstream Oink — the original application and architecture: <https://github.com/oinkvm/oink>.

### License and attribution

This modified work is distributed under **GPL-3.0-only** with the upstream [additional terms](LICENSE-ADDITIONAL-TERMS.md). The original project name **Oink** is retained in the legal notices; this repository is prominently marked as a changed, unofficial version and is not presented as the original Oink. No endorsement by the original author is implied.

---

## 简体中文

### 这是什么

Oink 是一个点对点软件 KVM：一套键盘、鼠标、剪贴板（在原始平台上还有音频）可以在多台电脑之间共享。上游项目只支持 macOS 和 Windows；本仓库是对它的 **Linux（Wayland 与 X11）移植**，保留点对点协议、配对、布局与路由模型，并补齐 Linux 原生后端。

### Linux 上已支持的特性

| 模块 | Linux 实现 | 状态 |
| --- | --- | --- |
| 输入采集 | `evdev` 读取 `/dev/input/event*`，`EVIOCGRAB`，热插拔重扫，键盘/媒体键、相对鼠标、基础触摸板 | ✅ 已验证 |
| 输入注入 | `uinput` 虚拟键盘与绝对指针（X11 直接使用，Xorg 把它映射到整个虚拟屏幕）；Wayland 额外通过 `xdg-desktop-portal` RemoteDesktop 获取 **libei/EIS** 合成器原生绝对指针 | ✅ 已验证 |
| 多显示器指针 | EIS `ei_pointer_absolute` 使用合成器**全局逻辑坐标**；COSMIC 会广告每个输出的区域（如 `0,0 1920×1080` + `1920,0 2560×1440`） | ✅ KDE/COSMIC 已验证 |
| 显示器枚举 | KDE `kscreen-doctor -j`、COSMIC `cosmic-randr list --kdl`、wlroots `wlr-randr --json`、X11 `xrandr --query`；2 秒轮询；排列页有**刷新布局**按钮 | ✅ 已验证 |
| 布局写入 | KDE `kscreen-doctor output.<name>.position.<x>,<y>`；X11 `xrandr --output … --pos`；wlroots `wlr-randr --output … --pos`；COSMIC `cosmic-randr position <name> <x> <y>`（负原点会被 cosmic-randr 平移，故拒绝）；仅改位置，镜像组拒绝，写后以工具实际报告为准 | ✅ KDE、Xvfb 与 headless sway 已验证；COSMIC 仅单测 |
| 剪贴板 | Wayland `wlr-data-control`（`wl-clipboard-rs`）；X11 `CLIPBOARD` 所有者/服务端 + XFixes 所有权事件（无扩展时 200 ms 轮询，并每秒探测 TIMESTAMP 以发现同所有者再次复制），大数据走 ICCCM INCR。两端都支持文本、HTML、RTF、PNG、`text/uri-list` | ✅ Wayland 已在 KDE/COSMIC 验证；X11 往返、INCR 与文件列表已在 Xvfb 验证 |
| 音频 | 采集：`parec` 读默认输出的 monitor；选“全局”时给每个 sink 各开一个 monitor，在本进程内按 10 ms 块混音（不创建虚拟 sink、不重路由用户音频），48 kHz 浮点立体声；回放：cpal 的 ALSA 输出；转发时临时静音被采集的 sink，原状态写入带崩溃恢复的 journal（monitor 跟随音量的 sink 保持本机可听，避免把转发流一起静音） | ✅ 本机冒烟验证（128 帧回放通路）；全局范围用临时第二 sink 验证：非默认 sink 上的测试音采集峰值 −6 dBFS，默认范围听到数字静音；硬件 sink 静音期间采集仍有 −6 dBFS，结束后静音状态已还原 |
| 触摸板手势 | 多指接触点按原始 MT 帧转发（`oink.input.contacts/1`），接收端用真实形态的 uinput 触摸板重放（MT 槽、`BTN_TOOL_*` 计数位、100×70 mm），目标合成器自己识别滚动、捏合、旋转与三/四指滑动；单指移动仍走指针路径。Windows 与声明容量的 Linux 接收端走原生 contacts，macOS 接收端保持映射手势 | ✅ libinput 层已验证重放（能识别捏合）；双节点 QUIC 集成测试覆盖配对、能力协商与注入；真实两机硬件手势仍待走查 |
| 远控光标 | X11：在根窗口上调用 XFixes 隐藏光标（覆盖任何 X11 桌面），移交时把指针停到 park；Wayland：切换到全透明 Xcursor 主题（`plasma-apply-cursortheme`，KDE），指针通过 EIS/uinput 注入器停到 park。X11 的隐藏随连接关闭自动恢复；主题原值写入 `~/.cache/oink/cursor-theme`，崩溃后下次启动还原 | ✅ X11 XFixes 路径在 Xvfb 下验证；KDE 主题路径已在 KDE 上验证 |
| 文件传送区 | 托盘「文件传送区…」或 `--drop` 打开置顶小窗口；把文件拖进去后发布成本地剪贴板 `text/uri-list`，现有同步管线送到对端，在另一台电脑粘贴即可。Wayland 禁止向其它应用注入拖拽，但允许拖进我们自己的窗口 | ✅ 已实现 |
| 文件剪贴板 | 远端文件会下载到 `~/.cache/oink/clipboard-files/`，再以**本地真实路径**的 `text/uri-list` 发布；复制的 PNG 还会额外提供 `image/png`；单次选择最大 8 GiB（已用 556 MiB 压缩包验证） | ✅ 双向已验证 |
| 配对 | 六位码流程；取消配对/重连后遇到 `StateChanged`/`StaleRevision` 自动刷新并用最新 revision 重试；配对事件实时推送 | ✅ 已实现 |
| 系统托盘 | 通过 libayatana-appindicator 注册 StatusNotifierItem；菜单“显示 Oink / 退出 Oink”；关闭主窗口留在托盘继续共享 | ✅ KDE/COSMIC 已验证 |
| 组网/布局/路由 | 复用上游点对点组逻辑；修复 Linux 外壳的实时布局与设备卡事件推送 | ✅ 已验证 |
| 打包 | 单二进制 AppImage（UI + `--backend` 服务进程）；x86_64 与 arm64 | ✅ x86_64 已验证；arm64 由 CI 构建并冒烟 |

**Linux 上暂不可用**

- **原生跨设备拖放**：Wayland 不允许普通客户端监视其他应用的拖拽会话，也不允许向其他应用注入拖拽；XWayland 也没有把 X11 Xdnd 桥接成 Wayland drag 的实现（`xwayland-selection.c` 只处理剪贴板选择，从不调用 `wl_data_device.start_drag`）。请用 **Ctrl+C / Ctrl+V**；文件与图片会通过剪贴板传输。
- 原生应用菜单、更新通道，以及 Wayland 下持续**冻结**光标：光标可以隐藏（KDE 主题）并在移交时通过 EIS/uinput 停到 park 一次，但普通 Wayland 客户端无法持续改写合成器指针。使用内置光标（自行绘制）的游戏仍会显示光标。X11 会话用 XFixes 隐藏，同样只停靠一次。

### 测试过的系统

| 系统 | 桌面 | 显示器布局 | 测试内容 |
| --- | --- | --- | --- |
| Debian GNU/Linux 13 (trixie)，x86_64 | KDE Plasma 6，Wayland | 单屏 2160×1440 | UI、后台、KDE 显示后端、剪贴板、EIS 指针、托盘、AppImage |
| Pop!_OS 24.04 LTS，x86_64 | COSMIC Epoch 1，Wayland | `HDMI-A-3` 1920×1080 + `HDMI-A-4` 2560×1440 | UI、后台、COSMIC 显示后端、剪贴板、**多屏 EIS 指针**、托盘、AppImage、文件/PNG 传输 |

两台机器在同一局域网完成配对。端到端验证过的路径：键鼠共享、多显示器指针移动（COSMIC）、布局同步、设备卡实时刷新、文本剪贴板、文件剪贴板（接收端本地化 `text/uri-list`）、PNG 图片剪贴板。

未测试：GNOME、真实 Xorg 桌面（X11 后端在 Xvfb 下验证）、混合 DPI 多屏、ARM64 实机（CI 构建并冒烟 arm64 AppImage）、跨机音频（仅本机冒烟）、真实两机硬件上的触摸板手势（协议路径有双节点集成测试）、原生拖放。

### 安装（AppImage）

从 [Releases](https://github.com/helloydh007/oink-linux-wayland/releases) 下载最新 AppImage。

系统依赖（不随 AppImage 打包）：

```bash
# Debian / Ubuntu
sudo apt install libwebkit2gtk-4.1-0 libayatana-appindicator3-1
# KDE Plasma 需要 kscreen（提供 kscreen-doctor）；COSMIC 自带 cosmic-randr；
# wlroots 合成器（sway/niri）需要 wlr-randr（枚举与布局写入都用它）
```

输入权限（一次性）：Oink 需要读取 `/dev/input` 并通过 `/dev/uinput` 注入。

```bash
sudo packaging/linux/install-input-permissions.sh
```

脚本安装 `/etc/udev/rules.d/71-oink-input.rules`（使用 systemd-logind 的 `uaccess`）。UI 里也可以通过 `pkexec` 弹窗安装。

远程控制授权：后台启动时会弹出 **Remote Desktop / 允许远程控制** 的 portal 对话框。批准后启用 libei/EIS 多屏指针；拒绝则回退 `uinput`，COSMIC 会把它绑定到单个输出。桌面提供“记住选择”时请勾选，避免每次启动重复弹窗。

运行：

```bash
chmod +x oink-linux-wayland-*.AppImage
./oink-linux-wayland-*.AppImage
# 没有 FUSE：
./oink-linux-wayland-*.AppImage --appimage-extract-and-run
```

### 从源码构建

Docker 构建步骤（细节见 [LINUX.md](LINUX.md)）：

```bash
build-support/docker/run-builder.sh
docker exec oink-builder bash -c 'cd /src && npm ci --engine-strict=false && npm run -w apps/oink build'
docker exec oink-builder bash -c 'cd /src && cargo build --release -p oink-ui --features custom-protocol'
docker exec oink-builder bash -c 'cd /src && packaging/linux/build-appimage.sh /cargo-target/release/oink /src/dist/Oink_0.3.7_amd64.AppImage'
```

### 开发工具

- **ZCode** —— 用于探索代码、修改、构建、部署与测试本次移植的 AI 编程代理。
- **DeepSeek V4.1-Flash** —— ZCode 使用的模型，参与代码生成与分析。
- 上游 Oink —— 原始应用与架构：<https://github.com/oinkvm/oink>。

### 许可与署名

本修改版本按 **GPL-3.0-only** 及上游[附加条款](LICENSE-ADDITIONAL-TERMS.md)发布。法律声明中保留原始项目名 **Oink**；本仓库已显著标注为“修改过、非官方版本”，不会冒充原始 Oink，也不暗示原作者背书。

---

### Upstream / 上游

- Original project / 原始项目: <https://github.com/oinkvm/oink>
- Original READMEs / 上游 README: [original English README](https://github.com/oinkvm/oink/blob/main/README.md), [简体中文](README.zh-CN.md), [日本語](README.ja.md), [한국어](README.ko.md)
- Linux port notes / Linux 移植说明: [LINUX.md](LINUX.md)
