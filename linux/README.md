# uulan for Linux

Linux 桌面版，代码放在独立的 `linux/` 目录里；复用 `crates/core`、`crates/host-core`、
`crates/web` 和共享主窗口 `crates/ui`。上游只做了少量平台适配：`crates/core/src/config.rs`
把 Linux 加入 `COMPOSES_REGIONS`（现在 Linux 查看端也做局部更新合成），以及 `crates/ui`
在 Linux 无托盘时关闭主窗口直接退出、不自动下载 Windows 更新包，以及 `crates/ui/src/update.rs`
提供通用的 `UULAN_UPDATE_REPO` 环境变量覆盖（默认仍为上游，Linux 在 `linux/src/gpui_app.rs` 里设为 `wxyttty/uulan`）。

- **主窗口**：直接使用共享 **GPUI** UI（`crates/ui` → `gpui-kit 0.12` → `gpui-pre-linux` Wayland 后端），
  与原版 macOS/Windows 的主窗口布局、侧栏、主题、设备/本机/设置/关于、会话列表、发现和更新检查一致。
- **会话窗口**：原生 **GTK4** 窗口，由 GPUI 主窗口通过 `Platform::run_session` 启动为独立子进程
  （`--session-window`），保留原版 `session_ui` 的标题栏/工具条/菜单/悬浮按钮/统计/快捷键/文字。
- **键位**：Linux 默认按物理键位发送（Ctrl 是 Control，Win 是 Command：Ctrl+C 能直接中断远程终端，Win+Tab 是 Command+Tab，Win+C 是复制）；在共享设置的「按键映射」里显式改过映射后按你的映射发送。
- **更新检查**：Linux 默认查本仓库 `wxyttty/uulan`（无发布/无新版本时不提示），可用环境变量 `UULAN_UPDATE_REPO=owner/repo` 覆盖；Linux 不提供应用内安装，只打开发布页。
- 一个程序既能控制别人，也能被别人控制。

## 环境要求

- Wayland 合成器，提供 `wlr-screencopy-unstable-v1`：**niri**（本机验证）、sway、Hyprland。
- 被控端编码：FFmpeg + VAAPI（Intel/AMD 核显，`/dev/dri/renderD128`）。
- 查看端解码：优先 VAAPI 硬件解码（遍历 `/dev/dri/renderD*` 选可用节点）→ DRM PRIME NV12 零拷贝进 `GdkDmabufTexture`（需要 GTK 4.14+）；终端或格式不支持时自动退回 FFmpeg 软件 H.264/HEVC 解码 + libswscale。
- 快捷键捕捉：查看端会话窗口使用 Wayland `zwp_keyboard_shortcuts_inhibit_v1`（GTK `inhibit_system_shortcuts`），聚焦窗口时 Super、Alt+Tab 等系统组合键也能转发；需要合成器支持该协议（niri/sway/Hyprland 支持）。niri 默认配置保留 `Mod+Escape allow-inhibiting=false` 作为应急出口。
- 声音：PipeWire-Pulse 或 PulseAudio（`libpulse-simple`）。
- 剪贴板：`wl-clipboard`（`wl-copy` / `wl-paste`）。
- 桌面主窗口：共享 GPUI（`crates/ui`，`gpui-kit 0.12` → `gpui-pre-linux`，Wayland/Vulkan 后端）；构建需要
  `libwayland`、`libxkbcommon`、EGL/Vulkan、fontconfig、libvulkan 等系统库，以及可用的 GPU 驱动。
- 会话窗口：GTK4 4.14+（开发包，构建需要 `pkg-config gtk4`；dmabuf 零拷贝显示使用 4.14 的 `GdkDmabufTextureBuilder`）。
- 隐私屏盖层：`gtk4-layer-shell`（`pkg-config gtk4-layer-shell-0`，构建需要系统库；niri 配置需加一条 `layer-rule`，见下）。
- 被控端光标形状：合成器提供 `ext-image-copy-capture-v1`（niri 26.04 提供；不支持时查看端回退本地箭头，仍可用「光标画进视频」）。
- 游戏模式指针锁定：合成器提供 `zwp_pointer_constraints_v1` + `zwp_relative_pointer_manager_v1`
  （niri 提供；没有时退回普通相对位移，光标不锁定）。
- 构建依赖：Rust stable、gcc/g++、pkg-config、`gtk4` (>=4.14)、`wayland`/`wayland-client`、FFmpeg
  (`libavcodec/libavutil/libswscale`)、`libva`、`pulseaudio`/`pipewire-pulse`。
  协议 C 代码已生成并放在 `native/proto/`，构建时不需要 `wayland-scanner`。
- `--web` 网页端：构建时需要 `wasm32-unknown-unknown` 目标和 wasm-bindgen 工具链。
- 被控端输入注入：优先 Wayland 虚拟键盘/指针（`zwp_virtual_keyboard_v1` +
  `zwlr_virtual_pointer_v1`，niri/sway/Hyprland 自带，不需要 root 或内核模块）；
  不支持时回退 `/dev/uinput`。
- 不支持 X11 会话。

## 安装

```bash
cd linux
./install.sh                                          # 构建 release、装二进制/桌面项/图标
./install.sh --password '<密码>' --autostart --web    # 另外装 systemd 用户服务（无窗口被控端）
./install.sh --niri-privacy-rule                      # 额外给 niri 配置加隐私屏 layer-rule（本机已加）
./install.sh --uninstall                              # 卸载
```

安装后：应用菜单出现 **uulan**（`~/.local/share/applications/uulan.desktop`），
或者终端运行 `uulan-linux`（不带参数）直接进入桌面应用。

命令行也保留：

```bash
uulan-linux                                         # 桌面应用（= --gui）
uulan-linux --gui --connect HOST --password PW [--port N] [--display-id N]
uulan-linux --host --password PW [--port N] [--web] [--max-fps N] [--max-kbps N]
uulan-linux --host-probe                            # 检查显示器/编码器/输入/查看端解码
uulan-linux --connect HOST [--password PW] [--seconds N] [--hevc] [--auto-hevc] [--regions] [--regions-444] [--dump FILE]
                                                    # 无窗口测试查看器
uulan-linux --session-window ...                     # 内部：GPUI 主窗口启动的原生会话窗口
```

## 主窗口（共享 GPUI）

主窗口是 `crates/ui` 的同一份 GPUI 实现，直接复用原版 Windows/macOS 的四页侧栏布局
（**设备 / 本机 / 设置 / 关于**）、原始 184px 侧栏宽度、uulan Dark/Light 主题、组件和文案：

- **设备**：局域网发现、最近连接、地址/端口/密码/显示器/帧率/画质/编码表单、连接按钮。
- **本机**：允许被控开关、连接信息（设备名/地址/端口/密码/网页地址）、网页控制开关；
  开关通过 Linux `HostBackend` 拉起 `uulan-linux --host` 子进程（带 `PR_SET_PDEATHSIG`），
  支持运行时重启以应用新密码/网页开关。
- **设置**：外观、远程会话（声音/剪贴板/4:4:4/光标/分辨率/统计/全屏/隐私屏图片）、按键映射、
  下载位置、关闭窗口行为。Linux 无托盘，关闭主窗口直接退出（共享设置里的 `关闭窗口时留在托盘`
  在 Linux 不生效，启动时会被置为关闭）。
- **关于**：版本、快捷键表、配置/日志目录；更新检查沿用共享逻辑，但 Linux 没有发布安装包，
  点击更新会打开 GitHub 发布页（`can_auto_install` 在 Linux 返回 false）。

会话窗口由主窗口的 `run_session` 启动独立的 native GTK4 进程（`--session-window`），
因此主窗口可以同时控制多台电脑，每台一个会话窗口；会话子进程通过 stdout 的
`@@UULAN@@{json}` 事件把连接状态/主机信息回传给主窗口。

局部更新（UHR2/UHR3）在 Linux 查看端**默认开启**（新配置 `settings.regions=true`），并遵循已保存的设置：
会话内「画质 ▸ 局部更新（4K 高帧率）」可随时开关，关闭后按整帧 HEVC 4:4:4 + VAAPI/dmabuf 零拷贝显示
（与 Android 的整帧路径一致，适合高帧率/原画场景；Wi‑Fi 带宽可能明显高于局部更新）。旧版 GTK 主窗口保存的
`regions=false` 不再被强制改写：需要局部更新时在会话内「画质 ▸ 局部更新（4K 高帧率）」手动打开（共享主窗口设置页没有单独的局部更新开关）。会话内修改设置（包括画质、切屏、游戏模式和全屏重连）
通过 `settings_saved` IPC 把 before/after 回传 GPUI 主窗口，双方都用 `Settings::apply_changes` 按单会话差异合并，
多会话并发时不会互相覆盖设置；重连路径保留 `regions` 选择。

## 会话窗口

标题栏左侧是对方名字、每块显示屏一个切屏标签（`显示屏 N (名字)`）、统计文字
（`宽×高 编码 · N fps · 延迟 N ms · N Mbit/s`，窗口窄时先让位）；右侧工具条：
**画质 / 安全（对方支持隐私屏时才有）/ 外设 / 工具 / 声音 / 全屏 / 控制中心**，
最右是窗口按钮。点切屏标签原地重连到那块屏。

### 控制中心与菜单

菜单来自 `session_ui::menu`，桌面式级联子菜单（父菜单保持打开，子菜单在右侧展开并可自动翻边），支持方向键/Enter/Left/Right/Esc 键盘导航，去掉根菜单标题行；图标、勾选、快捷键、禁用原因与原版一致：

- **显示屏**：切换显示屏、超级屏（对方支持时）、传输分辨率上限；单屏时没有「切换下一个屏幕」。
- **画质**：流畅/高清/超清/原画（标约 N Mbit/s）/自定义；144/120/90/60/30 帧；
  编码 ▸ 自动/H.264/HEVC、4:4:4 清晰文字、局部更新（Linux 查看端已实现，控制 Mac 时默认请求区域更新）、刷新画面。
- **声音**：开关（要重连）。
- **安全**（对方报告支持隐私屏/熄屏/图片时）：隐私屏、熄屏、超级屏、隐私屏图片；状态由
  `uulan_core::session::Privacy` 处理（对方按键关闭、旧版回退、重新打开等提示）。
- **外设**：不再提供“发送组合键”选择器（桌面逻辑：聚焦会话窗口时所有按键由快捷键抑制直接捕获并转发，见下）；两端系统不同时显示 Ctrl/Alt/Win 按键映射；游戏模式（锁定鼠标）、光标画进视频。
- **工具**：发送文件…、发送文件夹…、从对方下载…、取消所有传输、剪贴板同步、
  接收对方复制的文件。
- **更多**：连接信息（名字/分辨率/帧率/编码/码率/解码器）、显示统计、全屏时显示悬浮按钮。
- **全屏 / 退出全屏、最小化、断开连接**。

需要重连的设置在保存后立即重连；提示「正在应用新设置…」，连不上自动退回上一次能用的设置
（提示「新设置无法生效，已恢复原设置」）。

### 全屏与悬浮按钮

`Ctrl+Alt+Shift+F` 或菜单进入全屏：隐藏标题栏，只留顶部边上的白色 36 px 悬浮按钮
（点开控制中心）和右下角统计浮层（16 px/64 px 边距，点击穿透）。

- 刚进全屏显示 4 秒；鼠标离开 0.9 秒后收起成 11 px 白色小边（中间灰色横杠），鼠标移到屏幕边
  或按钮附近滑出；菜单打开/拖动时不收。
- 可以拖到任意位置，松手吸附到最近一边，位置保存到 `edge_side` / `edge_pos`。
- 菜单朝屏幕内展开；游戏模式或关闭「全屏时显示悬浮按钮」时不显示。

### 快捷键与按键捕获

会话窗口聚焦时会向合成器申请 `zwp_keyboard_shortcuts_inhibit_v1`，让 Super、Alt+Tab、Super+E 等原本被 niri 截走的系统快捷键也作为普通键盘事件进入查看端并转发到被控端；菜单打开、窗口失焦时释放抑制，本地桌面快捷键恢复正常。niri 的 `Mod+Escape allow-inhibiting=false` 可随时临时解除（默认配置里有这条逃生快捷键）。普通按键（包括编辑器里的组合键）也一并转发；下面的本地热键在查看端截下，不发给对方：

| 快捷键 | 动作 |
|---|---|
| Ctrl+Alt+Shift+F | 全屏 / 退出全屏 |
| Ctrl+Alt+Shift+G | 游戏模式（锁定鼠标、发送相对位移、对方把光标画进视频） |
| Ctrl+Alt+Shift+O | 打开控制中心 |
| Ctrl+Alt+Shift+D | 切换下一个屏幕 |
| Ctrl+Alt+Shift+T | 显示 / 隐藏全屏悬浮按钮 |
| Ctrl+Alt+Shift+S | 显示统计 |
| Ctrl+Alt+Shift+M | 最小化 |
| Ctrl+Alt+Shift+Q | 断开连接 |

### 游戏模式

打开时若对方还没把光标画进视频，会先原地重连让被控端把光标画进视频；之后：
在本机用 Wayland `zwp_pointer_constraints_v1` 锁定指针到会话窗口，通过
`zwp_relative_pointer_v1` 读取相对位移并发 `U_MOUSE_REL`；隐藏本机光标；
鼠标按键发「在当前位置按」。合成器尚未真正激活锁定时仍用 GTK 相对位移兜底，不会丢鼠标输入；
窗口失去焦点时解锁并释放所有按键/鼠标，回来再锁。退出游戏模式时，若设置里“光标画进视频”是关的，
会再重连一次，让被控端停止画光标、本地光标恢复可见。

### 文件互传

- **发给对方**：把文件/文件夹拖到会话窗口上，或「工具 › 发送文件… / 发送文件夹…」。
- **从对方下载…**：打开文件浏览窗口（标题「从「对方名字」下载」）：上一级 / 刷新 /
  路径框（回车前往）、名称/修改日期/大小列表（点列头排序，文件夹在前，最上层保持被控端顺序）、
  多选（Ctrl / Shift，Ctrl+A 全选）、底部状态「N 项，已选 M 项（大小）」、「关闭」「下载到本机」。
  双击文件夹进入、双击文件下载；回车进入选中文件夹或下载选中项；Backspace 上一级；F5 刷新；Esc 关闭。
  下载关闭窗口后走底部传输条，进保存位置，重名自动改名，收完打开所在文件夹（全屏时不打开）。
- **传输条**：底部居中深色面板，每个方向一行：标题（`↑ 发送「照片」（37 个文件）`）、
  「取消」按钮、进度条、`1.2 GB / 3.4 GB · 12.3 MB/s · 剩余 1 分 20 秒 · 另有 2 批排队`；
  「工具 › 取消所有传输」两个方向都停。
- 完成/取消/失败都有提示（顶部居中，几秒消失）。

### 剪贴板

开着「剪贴板同步」时文本、图片、文件都双向同步：

- **文本**：本机复制 → 对方剪贴板；对方复制 → 本机剪贴板。
- **图片**：同样的 PNG 剪贴板同步（本机 → 对方、对方 → 本机）。
- **文件**：双向虚拟文件剪贴板（对方支持 `F_FILE_CLIP_BIDIR` 时）。Wayland 剪贴板没有延迟
  承诺/虚拟文件 provider，所以采用**立即拉取**：对方复制的文件先通过文件连接拉到临时目录，
  再把 URI 列表挂到本机剪贴板（`text/uri-list` + `x-special/gnome-copied-files`），
  文件管理器里可直接 Ctrl+V；同一份 clip 再挂载命中缓存；单次超过 1 GB 不直接挂载，提示用
  「接收对方复制的文件」或「从对方下载…」。本机复制的文件/图片通过 `Shelf` 通告给对方，
  对方粘贴时按需拉取。对方是旧版（无 `F_FILE_CLIP_BIDIR`）时，在会话窗口按粘贴键
  （Ctrl+V / ⌘V）先发送再自动粘贴，同一份复制重复粘贴复用。
- 会话结束/重连/被顶替时撤回挂载的文件并清理临时文件。

## 功能对照原版

已实现并尽量按原版布局/文案/行为：

| 功能 | Linux 实现 |
|---|---|
| 主窗口四页、外观、状态栏、发现/记住主机、连接表单、多会话 | 共享 GPUI（`crates/ui`，`gpui-kit 0.12` / Wayland 后端）；会话窗口为独立 GTK4 原生进程 |
| 会话标题栏、切屏标签、工具条、控制中心/级联菜单、快捷键、按键映射、系统快捷键捕获 | `session_ui` 同一份定义；桌面式级联菜单 + 键盘导航；快捷键抑制转发 Super/Alt+Tab |
| 画质/帧率/编码/4:4:4/分辨率上限/声音/剪贴板/光标画进视频/统计/悬浮按钮/全屏/最小化 | 全部接通，需重连的立即重连并失败回退 |
| 多显示器切屏、切换下一个屏幕 | 原地重连到目标屏 |
| 全屏悬浮按钮（4s 显示、0.9s 收起、边缘滑出、拖动吸附、持久化） | 按 UI_SPEC 实现（收起为 11px 白色小边 + 灰横杠） |
| 统计浮层（8 行：时长/画面/编码/帧率/码率/延迟/网络/丢包） | `overlay::StatsView` |
| 游戏模式（指针锁定 + 相对位移 + 隐藏光标 + 对方画光标） | Wayland pointer-constraints + relative-pointer C shim |
| 宿主文件浏览/下载、发送文件/文件夹、拖放发送、传输条/取消、收件目录/重名 | 复用 `crates/core::files` |
| 剪贴板文本/图片/文件双向、旧版粘贴回退 | 见上（文件采用立即拉取） |
| 隐私屏/熄屏/超级屏/隐私屏图片 | 查看端协议与状态机完整实现；被控端实现隐私屏盖层（layer-shell + niri `block-out-from "screen-capture" kind="hide"` 规则）、熄屏（`niri msg action power-off-monitors`）和盖层图片；超级屏/虚拟显示器仍未实现 |
| 被控端：采集/VAAPI H.264/HEVC/自动回退/4:4:4 协商/输入/声音/剪贴板/文件/网页端/虚拟输入 | 实现并验证 |
| 查看端硬件解码 | VAAPI 解码；整帧模式以 DRM PRIME NV12 零拷贝 `GdkDmabufTexture` 显示，失败/不支持时自动软件解码；局部更新模式普通画面经 libswscale 转为 BGRA 合成，连续整帧自动改走 VAAPI/dmabuf 零拷贝 |
| 查看端局部更新（UHR2/UHR3） | `linux/src/regions.rs`：CPU BGRA 画布合成 moves/atlas/masked/inline（libswscale C shim，支持 4:2:0 与 packed 4:4:4；大帧 4 路并行转换，Arc 共享画布 + 最多 3 个暖缓冲避免每帧分配/缺页），按图集尺寸维护最近 8 个/活跃 3 个解码器；连续 6 个整帧自动切换 VAAPI/dmabuf 零拷贝，回到区域包时请求整帧关键帧重建画布；`COMPOSES_REGIONS` 包含 Linux，`settings.regions` 按用户设置生效 |
| 延迟优化 | 被控端捕获与编码分线程：screencopy 连续请求并始终只保留最新帧，编码器按目标帧率取不超过 2 ms 的新帧，不再为 vblank 相位/编码超时多等一个刷新周期；编码 VBV 缩短到 2 帧；同尺寸缩放用 SWS_POINT；查看端 VAAPI+DRM PRIME 零拷贝解码；统计延迟为“采集→已提交本地显示队列” |

在 CachyOS + niri (Wayland) 上**无法按原版实现或被有意省略**的，及原因：

| 原版功能 | 处理与原因 |
|---|---|
| **被控端隐私屏（盖层/图片）** | **已实现**：子进程以 layer-shell Overlay 在每块屏上铺一层本地可见的盖层，niri `layer-rule`（namespace `uulan-privacy-cover`，`block-out-from "screen-capture" kind="hide"`）把盖层从采集结果中移除，因此本机看到黑/图片盖层，查看端仍看到桌面；查看端下发图片时重启盖层进程。首次需要 `./install.sh --niri-privacy-rule`（本机已加并 reload）；本地按 Esc 或点击盖层关闭（查看端收到 `PRIVACY_OFF_AT_HOST`）。 |
| **被控端熄屏 / 超级屏 / 虚拟显示器** | **熄屏已实现**：`niri msg action power-off-monitors` / `power-on-monitors`，会话结束/重连时由 host-core 恢复（`keep_off` 检查省略）。**超级屏/虚拟显示器仍未实现**：niri 没有运行时创建虚拟输出的 IPC/协议（无 `wlr-output-management` 虚拟输出）；超级屏没有对应 compositor 能力。被控端只报告 `CAP_PRIVACY_DISPLAYS_OFF`，不报告 `CAP_SUPER_SCREEN`/`CAP_VIRTUAL_DISPLAY`，查看端自动隐藏对应项。 |
| **被控端发送光标形状** | **已实现**：`ext-image-copy-capture` + `ext_image_copy_capture_cursor_session_v1`（niri 26.04 实测）抓取光标小图与热点，按 host-core 的 `cursor_scale` 缩放到流分辨率后以 `T_CURSOR_SHAPE` 发给查看端（新的形状即成为当前光标）；协议不可用时线程记日志并回退本地箭头/「光标画进视频」。 |
| **硬件解码** | **已实现**：查看端优先 VAAPI 硬解（自动遍历 renderD* 选 Intel/AMD 节点），解码帧以 DRM PRIME NV12 直接交给 GDK 零拷贝纹理显示；不支持的格式/合成器自动退回 FFmpeg 软件解码。构建需 GTK 4.14+；系统需可用 VAAPI 驱动。 |
| **文件剪贴板延迟承诺** | **平台差异**：Wayland/GTK 剪贴板没有延迟承诺或虚拟文件 provider，改为挂载前立即拉取到临时目录（见上）；单次 >1 GB 不直接挂载。 |
| **文件浏览窗口的列宽/字体等细节** | GTK 原生 ListView 实现；交互（双击/回车/Backspace/F5/Ctrl+A/Esc/多选/排序）与规格一致；最上层不排序保持宿主顺序。 |
| **主窗口样式/侧边栏** | 直接使用共享 GPUI `crates/ui`，与原版 Windows/macOS 是同一套布局、184px 侧栏、主题色板和控件，不再由 GTK 复刻。 |
| **托盘 / 关闭窗口驻留** | Linux 构建不安装托盘（共享 UI 的 tray 仅 cfg windows/macOS）；关闭主窗口直接退出应用（`crates/ui/src/view.rs` 在 Linux 无视 `close_to_tray`），会同时停止被控子进程；已打开的会话是独立子进程窗口，会随主进程退出由 `PR_SET_PDEATHSIG` 结束。 |
| **开机启动开关（应用内）** | 由 `./install.sh --password ... --autostart` 安装 systemd 用户服务；链接桌面会话的前台启动由 niri 会话/用户自行配置。 |
| **应用内更新检查** | 检查更新沿用共享 GPUI 逻辑，但 Linux 默认查询本仓库 `wxyttty/uulan` 的 releases（`UULAN_UPDATE_REPO` 可覆盖）；Linux 没有发布资产，`can_auto_install` 返回 false，点击更新会打开对应 GitHub 发布页，源码更新仍用 `git pull` + `./install.sh`。 |
| **被控端本地快捷键关隐私屏（Ctrl+Alt+P）** | niri 下改为盖层窗口获得键盘焦点时按 Esc 或点击任意位置关闭；查看端收到 `PRIVACY_OFF_AT_HOST`，不占用全局 Ctrl+Alt+P。 |
| **锁屏 / UAC / 系统服务** | Windows 专属：Windows 的锁屏、UAC、以 SYSTEM 运行的被控服务和虚拟显示器驱动在 Linux/Wayland 没有对应机制，未实现；niri 的锁屏界面本身也不在普通被控进程的控制范围内。 |
| **OS 标签与按键映射** | 被控端仍报告 `OS_WINDOWS` 以兼容现有查看端的按键映射和界面文案，其他客户端/网页可能显示为 Windows；这是协议兼容结果。查看端对 Mac 被控端：Ctrl→Command、Alt→Option、Win/Super→Command（默认映射下 Win 绕过交换直接发 Command，所以 Win+Tab / Win+Space 能触发 ⌘Tab/⌘Space，同时 Ctrl+C 仍是 ⌘C）；可在设置的按键映射里改成 Ctrl/Command 不互换。 |
| **Super / Alt+Tab 等系统快捷键转发** | 查看端：聚焦会话窗口时通过 `zwp_keyboard_shortcuts_inhibit_v1`（GTK `inhibit_system_shortcuts`）让 niri 把 Super/Alt+Tab 等交给应用，正常转发；失焦/菜单打开时恢复，niri `Mod+Escape allow-inhibiting=false` 可应急退出。被控端若是 niri：niri 会把虚拟键盘注入的 Super 组合键当真实按键执行自带的 binds（如切工作区），这些快捷键会先触发被控端 niri 而不是被控端应用。 |

## 文件位置

| 内容 | 路径 |
|---|---|
| 二进制 | `~/.local/bin/uulan-linux` |
| 启动器菜单项 / 图标 | `~/.local/share/applications/uulan.desktop`，`~/.local/share/icons/hicolor/scalable/apps/uulan.svg` |
| 配置（设置、主密码、记住的主机、按键映射等） | `${XDG_CONFIG_HOME:-~/.config}/uulan/config.json` |
| 宿主日志 | `${XDG_STATE_HOME:-~/.local/state}/uulan/host.log` |
| systemd 服务 / 环境文件 | `~/.config/systemd/user/uulan-host.service`，`~/.config/uulan/host.env` |
| 隐私屏图片缓存 | `~/.config/uulan/privacy-image` |
| 收到的文件默认目录 | `~/Downloads`（设置里可改） |
| 文件剪贴板临时目录 | `/tmp/uulan-files`（会话结束清理） |

## 代码结构

```
linux/
├── Cargo.toml, build.rs, install.sh, README.md, icons/uulan.svg
├── native/
│   ├── vaenc.c          # 宿主 VAAPI 编码 + BGRA→NV12
│   ├── avdec.c          # 查看端 VAAPI 硬解（DRM PRIME dmabuf / 原始 NV12）+ 软件回退
│   ├── wlpointer.c      # 游戏模式 Wayland 指针锁定 + 相对位移
│   └── proto/           # 生成的 pointer-constraints / relative-pointer 客户端协议
├── protocols/           # 虚拟键盘/指针、指针锁定协议 XML（来源记录）
└── src/
    ├── main.rs          # 默认启动 GPUI 桌面；--session-window / --host / --connect / --host-probe
    ├── gpui_app.rs      # 共享 GPUI Platform 桥：HostBackend + 会话子进程 IPC + 诊断
    ├── session_app.rs   # 单个 GTK4 会话窗口子进程，GUI 事件回传主窗口
    ├── style.rs         # 会话窗口/文件浏览器的 GTK CSS
    ├── gui_session.rs   # 会话窗口：标题栏/工具条/菜单/FAB/统计/输入/文件/剪贴板
    ├── regions.rs       # 局部更新 UHR2/UHR3 合成器（BGRA 画布 + NV12 采样 + 4:4:4 packed）
    ├── gui_menu.rs      # 由 session_ui::Entry 画的级联菜单（键盘导航）
    ├── gui_browse.rs    # 「从对方下载」文件浏览窗口
    ├── gui_clipboard.rs # 文本/图片/文件剪贴板同步
    ├── gui_files.rs     # 文件连接工作线程
    ├── gui_decode.rs    # 整帧 / 区域流解码与事件工作线程
    ├── gui_audio.rs     # PulseAudio 播放
    ├── gui_pointer_lock.rs # wlpointer.c 封装
    ├── gui_input.rs     # 键码/坐标/滚动映射（单元测试）
    ├── privacy_cover.rs # 隐私屏 layer-shell 盖层子进程
    ├── cursor_shapes.rs # 被控端光标形状 ext-image-copy-capture 抓取
    ├── wayland_capture.rs, virtual_input.rs, host.rs, video.rs, input.rs,
    │   audio.rs, clipboard.rs, files.rs, vaenc.rs, avdec.rs, ...
```

## 验证记录（本机 niri + Intel 核显）

- `cargo fmt --check`、`cargo test`（Linux 22 项全部通过）：含键码/滚动/坐标/帧边界、`mac_super_is_raw_command_under_default_map`，以及 `regions` 的 10 项测试（BT.709 转换、BGRA 移动、4:2:0/packed 4:4:4 采样、inline 包贴图、真实 H.264 全帧+atlas 解码、packed 4:4:4 atlas 解码、整帧解码失败后清空画布基 id、暖缓冲复用时已显示快照不被改写、整帧直通 dmabuf/CPU 回退的画布状态）；`avdec` 测试覆盖 packed 转换的截断平面/非法步长/越界参数拒绝，以及大帧多片并行转换的行对齐。
  - 编码器在 Rust 与 C 两侧都校验源宽高/stride/缓冲长度；短帧、stride 过小、尺寸溢出、显示器模式缩小后交给旧编码器的帧
    都被拒绝，不再进入 `sws_scale` 越界读；`Encoder` 返回当前源尺寸，`Capture::next_frame` 的 SHM 尺寸也做溢出/stride 校验。
  - 被控端捕获尺寸变化时按实际捕获尺寸重建编码器；VAAPI 可用时测试还会真实打开编码器验证短帧/缩帧被拒绝。
- GPUI 主窗口：`uulan-linux` 在 niri Wayland 下渲染共享 `uulan-ui` 主窗口（原版布局/主题/184px 侧栏）；隔离 `HOME` 下测得开启被控后在 `本机` 页自动拉起 `--host --web` 子进程，监听 TCP 47990/HTTPS 47993 且网页返回 200，退出主窗口后子进程结束。
- 会话：GPUI `Launch.connect` / 主窗口连接会启动 `--session-window` GTK4 子进程窗口；连接真实 Mac 主机时主窗口显示「正在控制」，子窗口标题/画质控制与画面正常；会话子进程通过 `@@UULAN@@` 事件回传主机名/OS/显示器。
- 原始 GTK 会话功能（标题栏、两个切屏标签、工具条、控制中心/分类菜单、
  全屏（`Ctrl+Alt+Shift+F`）、悬浮按钮 4s 自动收起为白色小边、鼠标移到顶部滑出、点击打开
  控制中心；统计浮层 8 行）在迁移前已验证，迁移后仍由同一 `gui_session.rs` 提供。
- 设置变更重连：全屏控制中心点「声音」→ 新会话 `audio=false` 重连、保持全屏；`Ctrl+Alt+Shift+G`
  游戏模式 → 重连 `cursor_in_video=true`，Wayland 指针锁定生效并驱动被控端光标；
  `Ctrl+Alt+Shift+D` 切换到另一块屏（eDP-1）重连成功。
- 文件：浏览器窗口打开、列表/路径/状态正常、进入「下载」目录并下载文件到本机（宿主日志
  `已发送「文本文件.txt」（61.2 KB）`，本机收到 62684 字节）。
- 剪贴板：文本双向同步通过；文件剪贴板通告 → 立即拉取 → 挂载 `text/uri-list` 到本机剪贴板
  （`wl-paste` 读到 `/tmp/uulan-files/.../uulan-browse-test.txt`）；同机回环加了临时目录过滤，
  不再回声循环。
- 音频：`libpulse-simple` 播放流建立，宿主日志约 100 包/秒；重连关闭声音后宿主 `audio=false`。
- 快捷键/菜单：控制中心改为级联子菜单，方向键移动焦点、Right 打开「画质」子菜单、Left/Esc 返回，
  全屏菜单使用深色样式且没有标题行/“发送组合键”选择器；会话窗口聚焦时申请 Wayland
  `zwp_keyboard_shortcuts_inhibit_v1`（GTK `inhibit_system_shortcuts`），失焦/菜单打开时释放。
- 光标：`光标画进视频=off` 时不再出现“没有鼠标”——`update_cursor` 在每帧 tick 里应用显式本地箭头
  光标（并修复 `CursorShape` 到达即成为当前光标、退出游戏模式重新连回本地光标）。
- 捕获/编码解耦（release 构建，eDP-1 1274×796@120 回环）：`capture 115 fps | encode 115 fps avg 6.9 max 11.7 ms | capture→send 8.2 ms`，无丢帧/重传；捕获线程持续请求 screencopy，编码线程只取 2 ms 内的新帧。
- 硬件解码/延迟（release 构建，本机回环 1280×720@120）：查看端 `decode: H.264 using VAAPI hardware decoding`，
  解码帧通过 DRM PRIME NV12 → `GdkDmabufTexture` 零拷贝显示（失败自动退回 CPU）；宿主
  `capture→send 5.4 ms`、查看端解码 p95 `2.5 ms`、端到端 p95 `12.6 ms`（旧软件解码约 18–20 ms）；
  全屏 2560×1440 同样走 VAAPI+NV12 dmabuf，宿主编码 VBV 改为 2 帧、同尺寸缩放用 SWS_POINT。
  注意统计里的“延迟”量到帧提交给 GTK 显示队列为止，屏幕真正呈现还要加最多一个刷新周期的合成延迟。
- 隐私屏与光标形状：layer-shell 盖层在 eDP-1/DP-3 各生成一个 Overlay surface；niri 规则 reload 后经 `wlr-screencopy` 抓帧，有盖层与无盖层画面一致（盖层被 `kind="hide"` 隐藏），本机可见黑盖层；`ext_image_copy_capture_cursor_session_v1` 抓取 eDP-1 光标 36×36、热点 4,1，按流缩放后发出 `cursor shape 16x16 (source 36x36) hotspot 2,0`，无协议错误。
- 键位回归（隔离 `HOME`）：默认物理键位下注入 Ctrl+C，出站 T_KEY 为 `0x001d`/`0x002e`（Control+C），不是 `0xE05B`/Command+C；Win+Tab 仍走 `0xE05B`+Tab（Command+Tab）。旧的 Ctrl↔Command 映射可通过显式按键映射设置启用。
- 统计面板回归：session 子进程以 `.settings` JSON（`show_stats=true, fullscreen=true`）启动并确认面板可见，全屏运行 16 s 两次抓屏宽度一致、未越出窗口（修复了 GTK `measure()` 把 16px margin 回灌进 `set_size_request()` 导致的每秒增宽）。
- 局部更新（真实 Mac 主机，HEVC，隔离 `HOME`，release 构建）：会话日志进入 `decode: HEVC using region compositor (4:2:0)`，并实际收到并合成 `atlas`、`inline`、`masked` 区域包；GTK 会话状态栏显示 `1280×720 HEVC · 45 fps · 延迟 12 ms · 9.2 Mbit/s`，画面正确显示 Mac 桌面（对比旧全帧整帧流为 63 Mbit/s）；主窗口同时显示共享 GPUI 的「正在控制」状态和断开按钮。moves 包与 packed 4:4:4 由单元测试覆盖。
- 区域更新性能优化（真实 Mac 主机 5120×2880 显示、全屏会话输出 2560×1440，HEVC 4:4:4 区域合成器，release 构建，隔离 `HOME`）：
  - 根因：区域包是增量更新，旧解码循环在落后时丢弃非关键帧并请求完整关键帧，造成关键帧风暴、高延迟与高带宽；合成器逐像素做 YUV→BGRA；每帧整幅克隆/零填 14.7 MB 画布；单线程 swscale；首次连接固定按 1280×720 开流，整屏后首帧模糊。
  - 修复：`decode_loop_regions` 不再丢弃区域增量包，仅保留真正的解码错误后等关键帧恢复；C 侧 `uulan_nv12_to_bgra`（libswscale，BT.709 limited→BGRA full，进程内复用的 `SwsContext` 上下文池，支持 NV12 4:2:0 与 packed 4:4:4），大帧拆 4 片并行转换；atlas/masked/inline 改为 BGRA 行 memcpy；`BgraFrame` Arc 共享画布，整帧用无零填写入并复用上一帧缓冲；全屏首帧用 GDK 报告的显示器物理尺寸上报 viewport（多屏不同尺寸时窗口映射后按实际窗口大小更新）。
  - 实测（锁屏动态壁纸动画，12–13 s）：`2560×1440 HEVC 4:4:4`，`decode: region decoder VAAPI hardware`，约 `40–45 fps`，`26–31 Mbit/s`，平均解码 `5.2–5.7 ms`、排队约 `1 ms`、采集→提交显示平均 `21–22 ms`、网络 `3–3.5 ms`、`0%` 丢包、`0` 丢帧/关键帧请求；偶发 Wi‑Fi 丢包突发由 NACK 恢复。统计浮层稳定在右下角且不超出窗口，画面正确显示 Mac 锁屏。
- 帧率/延迟接近 Android（真实 Mac 主机，release 构建，隔离 `HOME`；DP‑3 临时切到 120 Hz：`niri msg output DP-3 mode "2560x1440@119.998"`，eDP‑1 原生 240 Hz）：
  - 先确认上限：DP‑3 在原配置里是 `2560×1440@59.951`，60 Hz 输出下查看端最多呈现 60 fps；要看到 75 fps 以上，输出必须 ≥ 75 Hz（建议 120 Hz），并在设置里把请求帧率设为 90/120（用户配置为 60 时主机最高只发 60 fps）。
  - 新的查看端改动：整帧 HEVC 硬解不再用 `oldest_age > 2×间隔 || batch > 6` 主动丢 P 帧/请求关键帧，而是像 Android `VideoDecoder` 一样顺序送入硬件解码器，交由队列/解码遥测让主机自适应；迟到的同尺寸 `T_STREAM_SIZE` 通知不再重建解码器（修复首秒丢 41 帧/2 次关键帧请求/43 ms 延迟）；`regions` 模式画布增加 3 个暖缓冲复用；连续 6 个整帧切 VAAPI/dmabuf 零拷贝，回区域包时请求整帧关键帧重建画布。
  - 区域更新 + 原生 Wayland 高频率指针移动（`settings.fps=120, regions=true, chroma_444=true`，12 s）：`fps=77–113`（多数秒 84–110，`frames` 与 `fps` 基本相等，渲染没有积压），解码 `1.0–1.4 ms`，排队 `0–0.1 ms`，采集→提交 `8–10 ms`，RTT `2.5–3.3 ms`，`drop=0 kfreq=0`，偶发 Wi‑Fi 丢包 `0.4–2.3%` 由 NACK 恢复；首秒启动突发有 `queue=9.7 ms decode=3.5 ms latency=23 ms`。
  - 整帧 4:4:4（`settings.fps=120, quality=Ultra, chroma_444=true, regions=false`）+ 指针移动（12 s）：首秒 `113/113`（修复前为 `frames=62 drop=41 kfreq=2 latency=43.5 ms`），后续秒 `99/120/73`，解码 `2.3–2.7 ms`（达到 Android 2–4 ms），排队 `0–0.8 ms`，端到端 `17–21 ms`（其中 `net=14–17 ms` 是主机采集/编码+网络，查看端已只占约 2–3 ms），`drop=0 kfreq=0`；指针停止后主机回到静态 2 fps 保活帧。对照 Android：4:4:4 预设 `crisp_444` 是 **90 fps · Original · HEVC 4:4:4 · 整帧**（Android 没有区域合成器）；Linux 对应路径即关闭「局部更新」；在 2560×1440 上 `Ultra/120` 比 `Original/90` 更容易保持高帧率（后者在 Mac 静态锁屏期间首秒只到约 30 fps，原因未完全定位，可能是 1440p 4:4:4 原画档编码更慢），且 `Original` 目标码率上限 400 Mbit/s 可能压满 Wi‑Fi，建议先用 `Ultra + 90/120 + 4:4:4` 或保留局部更新。
  - 限制/未完成：Mac 锁屏在长时间无人操作后停止动态壁纸并进入静态/息屏状态（两种模式都只收到 2 fps、842 B/s 或 ~45 KB/帧的保活帧；指针移动仅产生 1–2 KB/帧的光标/区域小更新），因此本轮无法在**真实动态壁纸全屏动画**下重测区域模式旧基线 `40–45 fps / 5.2–5.7 ms decode / 21–22 ms e2e` 的改善幅度；需要在 Mac 解锁/唤醒有动态内容时再跑一次（区域模式应因暖缓冲+整帧 dmabuf 直通明显降低解码和排队）。此外端到端大头的 `net=14–17 ms` 在主机侧，查看端无法再降；当前显示器 DP‑3 的 120 Hz 是运行时临时设置，重启 niri 后恢复 60 Hz，需要写进 `~/.config/niri/config.kdl` 才能持久。
- 顾问复核：分别对 CachyOS/niri 能力与快捷键/硬解/延迟、以及 GTK UI 与原版布局/主题/光标做了独立审核；
  本版据此修正了快捷键捕获、VAAPI dmabuf 解码、菜单键盘导航、主题色板/侧栏/字号/主按钮/状态栏、
  光标事件与游戏模式退出，并在此基础上把主窗口迁移到共享 GPUI、补齐了区域更新合成器。
