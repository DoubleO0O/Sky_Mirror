# Sky Mirror Nested 上手指南

`sky_mirror_nested` 是基于 Nested Wayland 模式的手机卡片叠式工作区：窗口以卡片形式堆叠在同一画布上，可沿 Z 轴循环翻页。

## 快速开箱

在 Linux Wayland 桌面或 WSL2 + WSLg 的终端中进入仓库根目录。首次编译需要 Rust、Cargo 和项目的 Linux 开发库。默认终端是 `foot`，请先安装它。

1. 运行 `./scripts/run_sky_mirror.sh`。脚本优先复用 release 可执行文件，首次缺少时会先编译，再打开 Sky Mirror 窗口。
2. 点击 Sky Mirror 画布，按 **Alt+Enter** 打开终端，再按 **Alt+Shift+Enter** 在当前槽位叠加第二个终端。用 **Alt+J** 和 **Alt+K** 在两张卡片之间翻页。
3. 如需修改默认值，运行 `./scripts/run_sky_mirror.sh --init-config`。此命令只初始化配置并退出，保留已有文件。

更新源码后可用 `--build` 重新构建。调试版使用 `--debug`，也可以与 `--build` 组合。脚本依次检查已有的 `XDG_RUNTIME_DIR`、`/mnt/wslg/runtime-dir` 和 `/run/user/$(id -u)`，使用宿主的 `WAYLAND_DISPLAY`（默认 `wayland-0`）。

若从另一终端接入，请使用相同的 `XDG_RUNTIME_DIR`，并把启动日志中 `SKY_MIRROR_WAYLAND_DISPLAY=` 后的名称传给客户端，例如日志显示 `wayland-1` 时运行 `WAYLAND_DISPLAY=wayland-1 foot`。

## 试用原生 Wayland 输入法

默认不启动输入法。需要一项可信的前台服务，支持 `input-method-v2`，应用侧使用 `text-input-v3`。将 `SKY_MIRROR_INPUT_METHOD` 设为前台程序的绝对路径。此项只接受单个路径，不解析命令行。需要参数时使用自己信任的启动器，直接执行前台服务并保留合成器传入的 `WAYLAND_SOCKET`。不要把它交给其他应用，也不要让启动器在后台派生服务后自行退出。

例如，已安装并配置好中文引擎与私有会话总线时，可在启动 Sky Mirror 的终端中设置下列变量。将示例路径换成自己的前台启动器。

```sh
SKY_MIRROR_INPUT_METHOD=/absolute/path/to/trusted-ime-launcher \
SKY_MIRROR_IME_START=preedit ./scripts/run_sky_mirror.sh --build
```

| `SKY_MIRROR_IME_START` | 首次激活编辑器时的行为 |
| --- | --- |
| 不设或其他值 | 按现有抓取立即路由。服务尚未就绪时，普通字符可能直接到达应用。 |
| `grab` | 需要有效键盘抓取，允许持续使用同一抓取。受控测试使用 Fcitx5 前台模式 `fcitx5 -D`。 |
| `preedit` | 还需该编辑器这一轮的预编辑响应。受控测试使用已运行 IBus 总线与 `ibus-ui-gtk3 --enable-wayland-im`。 |

后两种模式会暂存无修饰的普通文本按键，最多 64 个按放事件。协商期限从激活起算 250 毫秒，收到响应即可交付。超时或超过容量时按当时有效的抓取和键盘焦点结算。点击输入框也会提前结束已有按键的暂存。慢服务仍可能出现首字母直达应用、以英文提交或等待输入的情况。该期限不保证屏幕回显时间。

如果输入法还未接手，按下并松开普通字符后立即点击另一格，已完成的按键会先交给原编辑器。这时可能直接输入原字符。仍按住的键不会转给刚点选的窗口。宿主失焦、席位暂停和切到敏感字段时仍会撤销旧输入权限。

也可在按下并松开普通字符后立即用 `Alt+1` 换格、`Alt+J` 翻卡，或在第三格用 `Alt+S` 或顶栏切到分屏。确认原字符只出现一次，新窗口不会收到原按键的松开。再从第二格切分屏，焦点未变时输入法应继续正常接手。

切换焦点、停用席位或改为密码等敏感字段会撤销旧上下文的输入权限。候选窗作为输入法弹窗绘制，不创建卡片。兼容性取决于应用、输入法的原生协议支持及其配置。普通客户端不能通过公开的 Wayland 连接注册为输入法。恢复原行为时，取消这两个变量并重启 Sky Mirror 即可。

## 快捷键速查

| 快捷键 | 操作 |
| --- | --- |
| `Alt+Enter` | 用配置的终端命令打开新窗口 |
| `Alt+Shift+Enter` | 在当前槽位叠加新终端 |
| `Alt+Q` | 向聚焦窗口发送关闭请求，客户端可以推迟或取消 |
| `Alt+1` 至 `Alt+4` | 聚焦指定槽位 |
| `Alt+Shift+1` 至 `Alt+Shift+4` | 将聚焦窗口移到指定槽位 |
| `Alt+J` / `Alt+K` | 在当前槽位的叠层中翻到下一张 / 上一张 |
| `Alt+垂直滚轮` | 滚动翻页，普通滚轮事件转发给客户端 |
| `Alt+Space` 或 `Alt+L` | 循环切换布局 |
| `Alt+F` / `Alt+S` / `Alt+G` | 直接切换到全屏 / 分屏 / 网格布局 |
| `Alt+[` 或 `Alt+-` | 左侧分屏比例减少 5 个百分点，最低 25% |
| `Alt+]` 或 `Alt+=` | 左侧分屏比例增加 5 个百分点，最高 75% |
| `Alt+V` | 循环切换翻页特效 |
| `Alt+T` | 循环切换主题预设 |
| `Alt+/` | 显示或隐藏快捷键帮助 |

若宿主桌面截获组合键，请先点击 nested 窗口，并检查宿主的全局快捷键设置。

## 当前桌面能力与限制

在受控 nested 会话内，两个原生 Wayland 客户端可同时接入、使用会话内剪贴板、接收普通滚轮事件。合成器支持服务端装饰。调整宿主窗口大小或拖动分屏分割线时，合成器会更新布局并通知客户端按新尺寸绘制。礼貌关窗由客户端响应 `Alt+Q` 的关闭请求。

原生 Wayland 应用的 XDG 菜单可以显示在父窗口之外。合成器按菜单的输入区域命中，点击菜单不会选中背后的槽位。点另一个窗口或按 `Alt+数字` 切走时，原菜单应关闭，后续按键交给高亮窗口。弹窗不占用独立槽位。

可用下列步骤做受控回归。确保两个程序都连接到本次 Nested 的 socket，测试文本仅在该会话内传递。

1. 打开带菜单的 GTK 3 应用和 foot，按 `Alt+S`。点击菜单项，确认对应动作发生。仅有打开菜单的回调不足以确认画面。
2. 在 GTK 文本框中复制一段唯一文本，打开菜单后点击右侧终端，按 `Ctrl+Shift+V`。确认原菜单关闭、终端边框高亮且粘贴文本一致。
3. 从终端复制另一段文本，切回 GTK 文本框并粘贴。按 `Alt+Q` 正常关闭 GTK 窗口，再确认终端可以继续收键。
4. 打开有客户端阴影的 GTK 3 窗口，依次切换全屏、分屏和四格。窗口主体应对齐槽位，四个角都可见。在右下角点一个有明确反馈的控件，再点菜单项并核对实际动作。窗口没有按建议尺寸绘制时，还需核对拖动目标与子菜单位置。
5. 让四个终端各记录自己的输入。从第 3 格和第 4 格分别按 `Alt+S`，各输入一个不同标记，只有高亮的可见终端可以收到。再从第 2 格切到分屏、关闭第 2 格、清空可见窗口后回到四格，逐次核对高亮、接收者及静止指针下的点击。

这条路径只覆盖受测的 XDG 弹窗和同会话数据传输。没有验证跨宿主剪贴板、任意缩放或所有工具包的菜单。此入口依赖已有 Wayland 宿主。翻页时当前槽位需要有多张卡片。

无参数启动一直使用 Nested。只在可回滚的测试机上按 [Arch 会话说明](packaging/arch/README.md) 选择独立登录。Nested 不申请 DRM 或本地输入设备，其布局文件与独立登录分开。

## 翻页特效与缓动曲线

卡片动画引擎提供九种翻页特效，`CardFlipStyle::next()` 会按下面的顺序循环切换：

| 特效 | 视觉表现 | 默认曲线 |
| --- | --- | --- |
| `DepthStack` | 景深卡片叠，旧卡侧滑缩小，新卡浮现 | `CubicOut` |
| `VerticalSwipe` | 上下滑页 | `Spring` |
| `CarouselSlide` | 横向无缝轮播 | `EaseInOut` |
| `CardDeck` | 旧卡下沉，新卡抽牌覆盖 | `CubicOut` |
| `ZoomPop` | 缩放弹出 | `Overshoot` |
| `CrossFade` | 微缩放淡入淡出 | `EaseInOut` |
| `TiltFly` | 旧卡大幅横向飞出并缩小，新卡从对侧回正 | `CubicOut` |
| `WaveSlide` | 新旧卡沿垂直方向反向错位 | `Spring` |
| `BookFlip` | 旧卡横向挤压收缩，新卡从缩小状态展开 | `Overshoot` |

缓动曲线包括 `CubicOut`、`Spring`、`Overshoot` 和 `EaseInOut`。调用方可以通过
`CardAnimationEngine::trigger_card_flip_with_style_and_curve` 覆盖风格的默认曲线，
并传入毫秒时长。时长会被限制在 `60..=800ms`，旧的
`trigger_card_flip` 与 `trigger_card_flip_with_style` 入口继续使用默认风格和 `240ms`。

## 配置文件

配置文件默认位于 `~/.config/sky-mirror/config.json`。如果设置了 `XDG_CONFIG_HOME`，程序和启动脚本使用该目录下的 `sky-mirror/config.json`。

下面的示例可直接复制后按需修改：

```json
{
  "theme": {
    "background": "#0F1117",
    "focused_border": "#5EEAD4",
    "unfocused_border": "#262B38",
    "dot_active": "#5EEAD4",
    "dot_inactive": "#64748B",
    "slot_gap_px": 8,
    "border_width_px": 2
  },
  "animation": {
    "enabled": true,
    "flip_style": "depth_stack",
    "card_flip_duration_ms": 240,
    "layout_transition_duration_ms": 200,
    "scroll_cooldown_ms": 120
  },
  "default_split_ratio": 0.5,
  "terminal_command": "foot",
  "default_width": 1280,
  "default_height": 720
}
```

支持 `#RRGGBB` 和 `#RRGGBBAA` 颜色格式。动画时长、滚轮冷却时间和默认分割比例超出支持范围时会自动钳制；缺失配置或配置文件无法读取时使用默认值。

## 受控 smoke 验证

在已有 Wayland 宿主合成器的终端执行下面的命令。

```bash
# Optional: set these explicitly for a non-default Wayland session.
# export XDG_RUNTIME_DIR=/mnt/wslg/runtime-dir
# export WAYLAND_DISPLAY=wayland-0
./scripts/smoke_nested.sh
```

脚本会优先使用已设置的 `XDG_RUNTIME_DIR`，否则探测 WSLg 的 `/mnt/wslg/runtime-dir`，再探测桌面会话的 `/run/user/$(id -u)`；`WAYLAND_DISPLAY` 默认使用 `wayland-0`。它会构建并启动 Nested 合成器，使用两个独立的 `foot` 进程连接脚本打印出的私有 socket，并在一个有界启动 deadline 内等待客户端接入、XDG toplevel 接管、SHM 导入、`wl_buffer.release` 与 frame callback done 事件排队。server 标记带有 Core 窗口 ID，脚本会为两个不同窗口分别核对这些事件。随后脚本只终止第一个 client，等待其窗口清理标记，再确认第二个 client 在有限 smoke 窗口内保持存活。标记是 server 侧 callback 或清理观察，只证明本次受控链路，不代表 client 已消费事件，也不代表长期稳定性。

默认启动 deadline 为 15 秒，成功后的保持窗口为 3 秒，进程回收 deadline 为 2 秒。可通过 `SKY_MIRROR_SMOKE_STARTUP_TIMEOUT_SEC`、`SKY_MIRROR_SMOKE_HOLD_SEC` 和 `SKY_MIRROR_SMOKE_REAP_TIMEOUT_SEC` 调整正整数预算。宿主 Wayland socket 或 `cargo`、`stdbuf`、`foot` 缺失时脚本输出明确的 `SKIP`。构建失败、Winit 宿主初始化、双客户端生命周期或后续运行失败时脚本输出明确的 `FAIL`，并保留合成器与两个客户端日志路径。

这个 smoke 脚本不注入键盘或指针事件，也不验证宿主窗口焦点、槽位点击或 Split 分割线拖拽。它不能作为物理输入成功的证据。R3 输入审计使用 `sky_mirror_nested` 的窄范围单元测试覆盖快捷键状态清理与分割线按钮 owner 规则；缺少 GUI 注入工具时，不把 smoke 结果外推为真实键盘或指针验证。
