# Oink on Linux (Wayland and X11)

这是本仓库的 Linux 移植说明。目标桌面是 KDE Plasma Wayland（本机）与
COSMIC Wayland（Pop!_OS 24.04），同时支持 Xorg（X11）会话；打包为 AppImage，
CI 同时产出 x86_64 与 arm64 构建。

## 已实现

| 模块 | Linux 实现 |
| --- | --- |
| 输入采集 | `evdev` 读取 `/dev/input/event*`；键盘/鼠标启动共享时 `EVIOCGRAB` 独占，事件经路由后按需转发 |
| 输入注入 | Wayland：优先 xdg-desktop-portal RemoteDesktop + libei/EIS 的合成器原生绝对指针（跨全部显示器），未授权时回退 `uinput`；X11：直接使用 `uinput` 虚拟键盘/绝对指针（Xorg libinput 映射到整个虚拟屏幕） |
| 显示器 | KDE：`kscreen-doctor -j`；COSMIC：`cosmic-randr list --kdl`；wlroots：`wlr-randr --json`；X11：`xrandr --query`；2 秒轮询变化 |
| 布局写入 | KDE：`kscreen-doctor output.<name>.position.<x>,<y>`；X11：`xrandr --output … --pos`；wlroots：`wlr-randr --output … --pos`；COSMIC：`cosmic-randr position <name> <x> <y>`。仅改位置；镜像组拒绝写入，写后以工具实际报告为准 |
| 剪贴板 | Wayland：`wlr-data-control`（KWin/COSMIC 均提供）；X11：`CLIPBOARD` selection 所有者 + XFixes 所有权事件（无 XFixes 时 200 ms 轮询，另有每秒 TIMESTAMP 探测同所有者再次复制），大负载走 ICCCM INCR；两端都支持文本、HTML、RTF、PNG、`text/uri-list` 文件 |
| 音频 | 采集：`parec` 读默认输出的 monitor（PipeWire/PulseAudio 兼容层），48 kHz 浮点立体声；回放：cpal 的 ALSA host（PipeWire 的 `default` PCM）。转发时临时静音默认 sink，原状态写入恢复目录，`finish`/崩溃后自动还原 |
| 触摸板手势 | 多指接触点按原始 MT 帧转发（`oink.input.contacts/1`），对端用 uinput 触摸板重放：目标合成器自己识别滚动、捏合、旋转与三/四指滑动；单指移动仍走指针路径。接收端为 Windows 或声明了 contacts 容量的 Linux 时走原生 contacts，macOS 接收端保持映射手势 |
| 远控光标 | 远控期间切换到全透明 Xcursor 主题（`plasma-apply-cursortheme`），返回本机时恢复；原主题写入 `~/.cache/oink/cursor-theme`，崩溃后下次启动还原 |
| 文件传送（拖拽替代） | 托盘菜单「文件传送区…」或 `--drop` 打开一个置顶小窗口；把文件拖进去后，Oink 像文件管理器复制一样把 `text/uri-list` 放进剪贴板，现有同步管线随即送到对端，在另一台电脑粘贴即可。Wayland 不允许向其它应用注入拖拽，但允许用户把文件拖进我们自己的窗口 |
| UI | Tauri 2 + WebKitGTK 4.1；单窗口，`api_call` 直接连本地 IPC 后台 |
| 单二进制 | UI 进程用 `--backend` 重新执行自身作为无界面服务，AppImage 不需要第二个可执行文件 |
| 登录自启动 | XDG autostart：写 `~/.config/autostart/oink.desktop`（AppImage 指向镜像文件本身，带 `--background` 静默进托盘）；KDE 的「自动启动」页显示同一项 |
| 组网/布局/路由 | 平台无关代码原样复用，双机已验证 `online_count: 2` |

## 安装

### 1. 系统依赖

AppImage 依赖系统 WebKitGTK 与托盘库（不随 AppImage 打包）：

- Debian/Ubuntu：`sudo apt install libwebkit2gtk-4.1-0 libayatana-appindicator3-1`
- Fedora：`sudo dnf install webkit2gtk4.1 libayatana-appindicator-gtk3 kscreen`
- 音频转发额外需要 `parec`/`pactl`（Fedora 的 `pulseaudio-utils`，Debian/Ubuntu 同名包）与
  ALSA 兼容层（PipeWire 用 `pipewire-alsa`；PulseAudio 自带）。缺少时音频按钮会报采集失败，
  键鼠/剪贴板不受影响。
- KDE 额外需要 `kscreen`（提供 `kscreen-doctor`）；COSMIC 自带 `cosmic-randr`；
  wlroots 合成器（sway/niri 等）需要安装 `wlr-randr`（枚举与布局写入都用它）
- COSMIC 托盘图标显示在面板的 **Status Area** applet 中；如果面板没有该 applet，
  在面板设置里添加（或安装 `cosmic-applet-status-area`，Pop!_OS 默认已带）。

Oink 的托盘菜单有“显示 Oink / 退出 Oink”。关闭主窗口不会退出，会留在托盘里
继续共享；要彻底退出请用托盘菜单或应用内的退出按钮。

### 2. 输入权限（必需，一次性）

Wayland 不允许客户端截获全局输入。Oink 通过读取 `/dev/input` 并注入
`/dev/uinput` 实现共享，需要一条 udev 规则把权限授予当前登录用户：

```bash
sudo packaging/linux/install-input-permissions.sh
```

脚本安装 `/etc/udev/rules.d/71-oink-input.rules`，内容等价于：

```udev
SUBSYSTEM=="input", KERNEL=="event*", TAG+="uaccess"
KERNEL=="uinput", TAG+="uaccess", MODE="0660", GROUP="input"
```

也可以在 UI 的权限提示中点击授权：后台会通过 `pkexec` 弹出一次系统密码框，
安装同一条规则。安装后无需重新登录；重新插拔键盘/鼠标或重启 Oink 即可。

> 该规则会让当前登录用户的进程可以读取本机所有输入设备——这是软件 KVM
> 的固有要求。撤销：删除规则文件并执行 `sudo udevadm control --reload-rules`。

### 3. X11 会话

Oink 按环境自动选择后端：设置了 `WAYLAND_DISPLAY` 或
`XDG_SESSION_TYPE=wayland` 时走 Wayland（即使同时存在 XWayland 的 `DISPLAY`），
否则有 `DISPLAY` 时走 X11。X11 下：

- 不请求 xdg-desktop-portal RemoteDesktop（EIS 是 Wayland 接口）；指针注入直接用
  `uinput` 绝对设备，Xorg 的 libinput 驱动会把它映射到整个虚拟屏幕，因此仍可跨显示器。
- 剪贴板使用自带的 X11 后端：成为 `CLIPBOARD` 所有者并通过 XFixes 观察所有权变化；
  桌面没有 XFixes 时退化为 200 ms 轮询。超过 128 KiB 的复制/粘贴使用 INCR 分块传输。
- 布局写入：Plasma X11 走 `kscreen-doctor`，其它 X11 桌面走 `xrandr --output … --pos`
  （需要 `xrandr`，即 `x11-xserver-utils`）。
- 光标隐藏仍依赖 `plasma-apply-cursortheme`（KDE）；其它 X11 桌面会保持光标可见。

### 4. 远程控制授权（Wayland 多显示器必需）

Oink 启动后台服务时就会申请一次“允许远程控制”对话框（xdg-desktop-portal
RemoteDesktop）。这一步无法推迟到第一次远控：Oink 在运行期间会独占输入设备并
重新注入，本地鼠标本身也要经过这条全局指针通道，否则在 COSMIC 上只能覆盖
一个输出。批准后 Oink 通过 libei/EIS 注入**合成器原生绝对指针**，坐标覆盖
全部输出，可跨显示器移动、拖拽。KWin 与 COSMIC 都实现了该接口；COSMIC 会
直接广告每个输出的全局区域（例如 0,0 1920×1080 与 1920,0 2560×1440）。

在支持“记住选择”的桌面上勾选记住，可避免每次启动重复弹窗；否则每次启动
Oink 都需要允许一次。拒绝或取消授权不会中断共享：指针注入回退到 `uinput`，
但此时只能覆盖**一个输出**（COSMIC 把 uinput 绝对指针映射到内置/主输出），
无法到达第二块屏幕。需要多屏时请重启 Oink 并在对话框中允许。

### 5. 运行

```bash
chmod +x Oink_*.AppImage
./Oink_*.AppImage
```

如果系统没有 FUSE：`./Oink_*.AppImage --appimage-extract-and-run`。

X11 桌面建议安装 `xrandr`（Fedora 包名 `xrandr`，Debian/Ubuntu 为
`x11-xserver-utils`）用于显示器枚举与布局写入；`xdotool` 用于读取初始指针位置，二者缺失时
会回退到经验值，不影响共享。

## 从源码构建（Docker）

```bash
build-support/docker/run-builder.sh          # 首次会构建镜像
docker exec oink-builder bash -c 'cd /src && \
  npm ci --engine-strict=false && \
  npm run -w apps/oink build'
docker exec oink-builder bash -c 'cd /src/apps/oink && \
  /src/node_modules/.bin/tauri build --bundles appimage'
```

产物在 `target/release/bundle/appimage/`（容器内为 `/cargo-target/release/...`）。
CI 另有一个 `ubuntu-24.04-arm` 作业，在原生 arm64 上跑同一套门禁并产出
`Oink_0.3.7_aarch64.AppImage`；离线脚本也会按 `uname -m` 选择
`runtime-x86_64` / `runtime-aarch64`。

`tauri build` 会从 GitHub `release-assets` 下载 linuxdeploy/AppRun。如果该域名不可达，
改用离线组装脚本（官方 type-2 runtime 可经镜像下载）：

```bash
curl -L -o packaging/linux/runtime-x86_64 \
  https://ghfast.top/https://github.com/AppImage/type2-runtime/releases/download/continuous/runtime-x86_64

docker exec oink-builder bash -c 'cd /src && \
  packaging/linux/build-appimage.sh /cargo-target/release/oink \
  /src/dist/Oink_0.3.7_amd64.AppImage'
```

调试直接运行：

```bash
docker exec oink-builder bash -c 'cd /src && cargo build -p oink-ui --features custom-protocol'
# 在图形会话中执行 target/debug/oink
```

## 已知限制（平台决定，非实现遗漏）

- **光标只是不可见，没有被锁定**：远控期间切换到全透明光标主题，本机光标仍然
  响应注入的移动，只是看不到。Wayland 没有可以冻结光标的客户端 API；KWin 的
  hidecursor 效果只在空闲后隐藏，注入的移动会把它重新唤出，所以不用它。
  使用内置光标（未从主题加载）的游戏可能仍显示光标。
- **uinput 回退的覆盖范围取决于合成器**：KWin 把 uinput 绝对指针映射到整个
  workspace 几何（libinput 后端用 `workspace()->geometry()`），因此 KWin 上
  回退路径也能跨全部输出；COSMIC 仍可能把它绑定到单个输出。批准 portal
  对话框即可在所有桌面启用跨屏 EIS 注入。
- **X11 会话**：不支持 portal/EIS（改用 uinput 绝对指针）；没有 XFixes 的 X 服务器只能
  按 selection 所有者变化检测复制，并每秒向所有者查询 TIMESTAMP，同一所有者窗口再次复制也能发现
  （应用不响应 TIMESTAMP 时仍可能漏检）；
  非 KDE 的 X11 桌面没有光标隐藏（布局写入由 xrandr 提供）。
- **触摸板手势依赖对端注入能力**：多指接触点只有在对端声明
  `oink.input.contacts/1` 且本地开启“转发手势”（默认开启）时才占用触摸板；
  否则触摸板保持单指移动/双指滚动的旧路径。Linux 接收端在 uinput 注入器声明
  `oink.input.contacts/1` 容量后同样走原生 contacts（此前只有 Windows 接收端）；
  双节点 QUIC 集成测试覆盖配对、能力协商与注入，真实两机硬件手势仍待走查。
  本机使用时触摸板完全交给合成器（Wayland 与 Xorg 均然），因此本机触摸板移动会让
  Oink 的光标位置估计产生偏差。
- **跨设备拖放**：Wayland 不允许普通客户端监视其他应用的拖拽会话，也不允许在没有本窗口按下序列的情况下向其他应用注入拖拽；XWayland 也没有把 X11 Xdnd 桥接成 Wayland drag 的实现（`xwayland-selection.c` 只处理剪贴板选择，没有 `start_drag`）。因此 macOS/Windows 的“拖到另一台机器”无法在 Wayland 上原样复刻。替代方式有两个：①**文件传送区**（托盘菜单或 `--drop`）——把文件拖进 Oink 自己的置顶窗口，Oink 把它发布成本地剪贴板，之后与普通复制完全一样；②直接复制文件后在对端粘贴。Oink 会先把文件内容传到本地
  `~/.cache/oink/clipboard-files/`，再以指向本地真实路径的 `text/uri-list`
  发布，所以文件管理器/文档编辑器粘贴到的是实际文件而不是源机器路径。
  复制的 PNG 文件还会同时以 `image/png` 提供，可直接粘进 Word/LibreOffice。
  单次选择最多预取 8 GiB；超过上限或传输失败时不会发布残缺的选择，日志里会
  给出 `exceeds the size cap` / `could not be materialized` 警告。布局页右上角
  另有“刷新布局”按钮，可手动重新拉取组内当前排列。
- **托盘/菜单**：托盘提供图标与“显示 / 退出”菜单，没有 macOS/Windows 的完整原生菜单；
  COSMIC 需要在面板添加 Status Area applet 才能看到托盘图标。
- **原生显示器写入**：KDE Plasma（含 Wayland 会话）通过 `kscreen-doctor`、X11 通过 `xrandr`、wlroots（sway/niri 等，需 `wlr-randr`）通过 `wlr-randr`、COSMIC 通过 `cosmic-randr position` 支持**仅位置**的布局写入（COSMIC 路径本轮只有单测，尚未在 COSMIC 实机回归）。镜像（clone）组拒绝写入，写入后以对应工具实际报告为准；COSMIC 的 `cosmic-randr` 会把整体布局平移到非负坐标，因此含负原点的排列会被拒绝。
- **热拔插**：USB/蓝牙键盘或触摸板在按键、手势进行中被拔出时，内核不会再发对应的抬起事件，对端可能保持按下状态直到下一次操作。正常抬起、切换本机/远端、停止共享都会正确释放。
- **自动更新**：更新通道仍只面向 macOS/Windows。

## 技术要点

- 输入后端在 `crates/oink-input/src/linux/`：`evdev` 采集、`uinput` 注入、
  `EVIOCGRAB` 策略（键盘/鼠标始终独占，触摸板仅在远端时独占）。
- 绝对指针优先走 `crates/oink-input/src/linux/eis.rs`：portal 会话在开始共享时
  建立，`ConnectToEIS` 拿到 fd 后与合成器握手；`ei_pointer_absolute` 的坐标就是
  合成器全局逻辑坐标，因此天然跨屏。EIS 就绪前与未授权时使用 uinput 回退。
- uinput 绝对指针用 `ABS_X/ABS_Y` 归一化到逻辑桌面，坐标映射与 QEMU
  `usb-tablet` 相同；但 COSMIC 会把它绑定到单个输出，这是回退路径的限制。
- 剪贴板后端在 `crates/oink-clipboard/src/linux/`，基于
  `wl-clipboard-rs` 的 `watch` + `copy_multi`，一次发布会提供全部可用 MIME。
- 剪贴板协商：Linux 没有 Mac/Windows 原生格式（UTI、CF_*）的重建契约，因此
  一律以 **portable MIME 契约**（`mime:text/plain;charset=utf-8` 等）与对端协商；
  不会声明某个原生平台身份。这样与 macOS、Windows 及另一台 Linux 对端都能互通。
- 显示后端在 `crates/oink-display/src/linux/`：各桌面工具输出统一成
  `DisplayInfo`，变化用轮询。
- X11 剪贴板在 `crates/oink-clipboard/src/linux/x11.rs`：单个 worker 线程持有 X 连接，
  同时处理 XFixes 所有权事件、SelectionRequest 服务与 INCR 双向传输；每次转换使用
  轮转的属性 atom，避免被取消的转换的迟到 SelectionNotify 被误认为下一次转换的结果。
- 会话探测在 `crates/oink-foundation/src/desktop.rs`：`WAYLAND_DISPLAY` 优先于
  XWayland 的 `DISPLAY`。
- Linux UI 外壳在 `apps/oink/src-tauri/src/linux.rs`；macOS/Windows 的
  `app.rs`/`shell.rs` 未改动。
- 登录自启动在 `crates/oink-autostart/src/linux.rs`：Entry 的 `Exec` 用
  `$APPIMAGE`（在 AppImage 内 `current_exe()` 指向的是临时挂载路径），并带
  `--background`；UI 外壳检测到该参数时只驻留托盘、不弹主窗口。桌面「会话和启动」
  设置与本开关读写同一份 desktop 文件，状态以文件为准。
- 手动可达性探测（`LinkLayer::probe_address`）在有 Linux 错误队列时走
  `IP_RECVERR` + `MSG_ERRQUEUE`：目标端口关闭会立刻返回 `Refused`，不必等
  QUIC 的 PTO 重传或 5 秒预算。
- 触摸板手势在 `crates/oink-input/src/linux/mod.rs`：多指接触点按
  `oink_foundation::contacts::Sample` 归一化到 65535 参考面后作为
  `InputEvent::TouchpadSample` 交给路由；路由层（`oink-routing` 的 contacts
  模块）在开启“转发手势”且焦点在远端时转换成 `InputMsg::TouchpadContacts`
  帧。接收端在 `crates/oink-input/src/linux/uinput.rs` 用第二个 uinput 设备
  重放。设备必须同时具备：`ABS_X/ABS_Y`（单触轴）、`ABS_MT_SLOT`/
  `ABS_MT_TRACKING_ID`/`ABS_MT_POSITION_X/Y`、`INPUT_PROP_POINTER`、
  `BTN_TOUCH`，以及 `BTN_TOOL_FINGER`（udev 用它判定触摸板；少了它会被标成
  `ID_INPUT_TOUCHSCREEN`）。没有压力轴时 libinput 还按 `BTN_TOOL_FINGER/
  DOUBLETAP/TRIPLETAP/QUADTAP/QUINTTAP` 数手指，所以注入端随接触点数维护这些
  位。本机用 `libinput list-devices` 与 `libinput debug-events` 验证过：设备
  显示 `Capabilities: pointer gesture`、udev 标 `ID_INPUT_TOUCHPAD=1`，注入一次
  双指捏合能得到 `GESTURE_PINCH_BEGIN/UPDATE/END`（自检见
  `OINK_TOUCHPAD_SELFTEST`/`OINK_TOUCHPAD_GESTURE`）。合成器随后按自己的配置
  消费这些手势。
- Linux 音频在 `crates/oink-audio/src/linux.rs`：采集端 spawn `parec`
  （回退 `pw-record`）按 10 ms 块读 monitor；回放端用 cpal 的 ALSA 输出，
  回调时间戳取 `OutputCallbackInfo` 的 playback/callback 差值。源静音通过
  `pactl set-sink-mute` 实现，原状态与 sink 名写进恢复目录的
  `linux-source-mute.json`。
- 远控光标隐藏（KDE；`crates/oink-input/src/linux/cursor_hide.rs`）：读取当前主题
  的全部光标名，在 `~/.icons/oink-hidden/cursors` 生成同名全透明 Xcursor
  （24×24，热区 0,0），用 `plasma-apply-cursortheme` 切换。`plasma-apply-cursortheme`
  只扫描 `~/.icons`（不是 XDG data 目录），所以主题必须装在这里。
