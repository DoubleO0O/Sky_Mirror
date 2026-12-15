# Sky Mirror

Sky Mirror 是一个卡片式 Wayland 合成器：X/Y 平面上的四个槽位决定窗口放在哪里，每个槽位沿 Z 轴叠放卡片，不切换布局也能翻到下一扇窗口。

第一次体验建议用 **Nested 模式**。Sky Mirror 在现有 Linux Wayland 桌面或 WSLg 中打开一个窗口，关闭窗口即可回到宿主。

另有一个用于可回滚 Arch 测试机的[独立会话候选版](packaging/arch/README.md)。同一个程序通过 `--session` 接管单个输出和输入设备，登录器提供单独的 Sky Mirror 选项。请保留原会话和快照，先在测试机上验证。

## 现在能做什么

- **整理窗口**：在全屏、分屏、四宫格之间切换；拖动分割线调整两侧比例。卡片可以跨槽移动，每槽独立循环翻页，有 9 种翻页动画、6 套主题预设。主题、动画和分屏设置支持配置热重载。
- **运行客户端**：原生 Wayland 应用连接 Sky Mirror 自己的 socket，可在同一 Nested 会话内复制粘贴，接收普通滚轮事件。按 `Alt+Q` 是向应用请求关闭，不会强杀进程。
- **适应窗口变化**。调整宿主窗口尺寸时，Sky Mirror 更新布局并通知客户端重新绘制，支持服务端装饰协商。
- **使用应用菜单**。受控 GTK 3 验证覆盖了 `xdg_popup` 菜单的显示、点击和关闭。点击其他窗口或用快捷键切换时，菜单释放抓取，按键跟随高亮窗口。复核方法见 [Nested 运行说明](RUN_NESTED.md)。

## 从两张卡片开始

在已运行的 Linux Wayland 桌面或 WSL2 + WSLg 终端进入仓库根目录。首次构建推荐用 rustup 的 stable Rust（含 Cargo）。在 Ubuntu 上准备 `build-essential`、`libxkbcommon-dev`，并安装默认演示终端 `foot`；已验证的构建环境见[项目指南](PROJECT_GUIDE.md)。

```bash
./scripts/run_sky_mirror.sh
```

点击 Sky Mirror 窗口，按 `Alt+Enter` 打开第一个终端，再按 `Alt+Shift+Enter` 在同槽叠放第二个。用 `Alt+J` / `Alt+K` 来回翻页。脚本在缺少 release 可执行文件时自动构建；更新源码后用 `./scripts/run_sky_mirror.sh --build` 重新构建。连接其他客户端、初始化配置和动画示例见 [Nested 上手指南](RUN_NESTED.md)。

如需手动构建并运行，在同一终端执行：

```bash
cargo build --locked --release --features smithay-linux --bin sky_mirror_nested
./target/release/sky_mirror_nested
```

## 快捷键

| 快捷键或手势 | 操作 |
| --- | --- |
| `Alt+Enter` / `Alt+Shift+Enter` | 打开终端 / 在当前槽位叠加新终端 |
| `Alt+1` 至 `Alt+4` | 聚焦指定槽位；同时按 `Shift` 将聚焦窗口移过去 |
| `Alt+J` / `Alt+K` 或 `Alt+垂直滚轮` | 在同槽翻页；不按 `Alt` 的滚轮交给客户端 |
| `Alt+Space` 或 `Alt+L` | 循环切换布局 |
| `Alt+F` / `Alt+S` / `Alt+G` | 直接切换到全屏 / 分屏 / 四宫格 |
| `Alt+[` 或 `Alt+-`；`Alt+]` 或 `Alt+=` | 减小 / 增大左侧分屏比例，每次 5 个百分点，范围 25%–75%；也可拖动分割线 |
| `Alt+V` / `Alt+T` | 切换翻页特效 / 主题预设 |
| `Alt+/` | 显示或隐藏无字体的几何帮助面板 |
| `Alt+Q` | 请求聚焦窗口关闭，由客户端决定是否接受 |

## 配置与恢复

默认配置目录是 `~/.config/sky-mirror/`，设置 `XDG_CONFIG_HOME` 时则使用该目录下的 `sky-mirror/`。`./scripts/run_sky_mirror.sh --init-config` 只初始化 `config.json` 并退出，不覆盖已有文件。运行中若配置无效，保留上一次有效设置。

正常退出后，Nested 将布局保存到 `session.json`，独立登录保存到 `session-kms.json`。原文件无法读取或会话运行失败时，保留原内容。恢复只涉及工作区和布局等数据，**不会重新启动应用或恢复旧的 Wayland 连接**。

## 验证

在仓库根目录运行单元测试：

```bash
cargo test --locked --bin sky_mirror
cargo test --locked --features smithay-linux --bin sky_mirror_nested
```

有 Wayland 宿主、`cargo`、`stdbuf` 和 `foot` 时，可运行 `./scripts/smoke_nested.sh`。先退出其他 Sky Mirror 实例，测试结束前也不要在同一运行目录启动新实例，以免清理时影响其他 socket。它让两个客户端连接私有 socket，核对各自的服务端接管、SHM 导入、buffer 释放与帧回调排队标记，再终止一个客户端，检查另一个在有限观察期内仍存活。`SKIP` 不是通过；即使通过，也不证明客户端已消费回调、物理键鼠有效或系统可长期稳定运行。

## 后续目标与当前限制

客户端缓冲区验证覆盖 SHM。受控 GTK 3 用例检查了窗口四角、点击位置和菜单抓取，仍缺少更多工具包、缩放比例和拖放组合的实测。独立会话只面向单输出测试环境，走 GLES 离屏绘制和 CPU 拷贝到 KMS 扫描缓冲。尚未验证物理 GPU、休眠恢复、多屏和长期日用。当前没有 XWayland 或锁屏支持。
