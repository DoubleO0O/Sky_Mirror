# Arch 本地安装候选

范围限于可回滚的 Arch Linux x86_64 测试来宾。无参数启动 `/usr/bin/sky-mirror` 仍使用现有 Wayland 宿主。登录器只调用 `/usr/bin/sky-mirror --session`，由同一程序管理显示、输入和会话退出。包装层不会启动另一个合成器，也不会更换默认会话、修改设备权限或启用系统服务。

仓库尚未声明发行许可。此处不填猜测的许可证，产物留作本地验证。成功出包只能证明构建和文件布局，每次候选仍要从登录器实测。

## 使用范围

需要能分配本地 seat 的登录器、普通测试用户、单个可扫描输出、可用的 libseat 和 libinput，以及能发送 `Alt+Shift+Esc` 的键盘。没有完整退出组合键的设备不应进入此会话。先在原会话确认终端可用，再建立独立的回退通道。不要在日用机器上从已有图形桌面直接运行 `--session`。

点击空桌面的 **Terminal** 或 **Files** 打开终端或 Thunar，也可以使用 `Alt+Enter` 和 `Alt+E`。已有应用时，至少 640×360 的输出会在顶部显示焦点格号、标题、布局和应用入口。标题为空时优先显示应用 ID，缺失字形的显示取决于字体覆盖。顶栏占用 44 像素，Full 仍在剩余工作区显示一个格子。更小的输出保留键盘操作和居中面板。

点击 **Split**、**Grid** 或 **Full** 切换布局，快捷键分别为 `Alt+S`、`Alt+G`、`Alt+F`。窄屏只显示布局图标。**hidden** 表示当前布局遮住的非空格数，不包含同格叠层中的后台窗口。分屏只显示前两格，点网格或按 `Alt+G` 可找回另两格。

`Alt+/` 打开或收起快捷键和应用面板。单击面板外的空白处或按 Esc 也能收起。面板打开时，关闭它的普通按键不会输入到下面的应用。拖动或打开菜单时请先结束原操作。退出前保存工作并正常关闭应用，按 `Alt+Shift+Esc` 返回登录器。合成器会请求关闭，断开连接后有界回收自己启动的直接子进程，超时可能终止仍未退出的进程。

独立登录使用配置目录下的 `session-kms.json`，与 Nested 的 `session.json` 分开。正常退出且已收到首帧完成通知才保存状态。历史文件损坏时可以在默认布局下继续测试，退出会报告错误并保留原文件。保存布局不会恢复已关闭的进程。

单输出路径需要一次离屏读回和 CPU 拷贝。启动与重新取得 seat 时，日志中的 `refresh_mHz` 是所选模式的标称刷新率。切换 VT 时应暂停旧输入和提交，返回后重新申请设备。若原显示设备被移除或最后一个退出键盘离线且在等待期内未收到暂停通知，会话会结束。受控虚拟机验证不能替代物理显卡、多屏、锁屏和休眠验收。

## 在独立登录中选择中文输入法

默认使用普通键盘。要试用原生 Wayland 输入法，请先在测试账户中准备好对应框架和中文引擎。安装 Sky Mirror 不会安装输入法、启动系统服务或修改其他桌面的设置。不要再让同一会话的其他启动项重复启动前台服务。

登录前，在 `$XDG_CONFIG_HOME/sky-mirror/input-method` 写入下表中的一个值。未设置 `XDG_CONFIG_HOME` 时通常是 `~/.config/sky-mirror/input-method`，与 `session-kms.json` 同目录。只写小写名称，可带一个换行。目录和文件都要归当前用户所有，组和其他用户不可写。请用实际目录和单链接普通文件，不要用符号链接。

| 文件内容 | 登录时的行为 |
|---|---|
| `fcitx5` | 启动 `/usr/bin/fcitx5 -D`，首次激活时等键盘抓取 |
| `ibus` | 启动 `/usr/lib/ibus/ibus-ui-gtk3 --enable-wayland-im`，首次激活时等预编辑应答。用户的 IBus 总线须已可用 |
| `off` | 不启用预设。文件缺失时同样关闭 |

改动在下次登录生效。文件无效或启动失败时保留普通键盘。若设置过 [Nested 启动变量](../../RUN_NESTED.md#试用原生-wayland-输入法)，合成器继承的 `SKY_MIRROR_INPUT_METHOD` 优先于文件，`SKY_MIRROR_IME_START` 的 `grab`、`preedit` 或 `direct` 可以覆盖首次激活策略。`direct` 立即按现有抓取路由，可能在输入法就绪前把首字母交给应用。其他值沿用预设。仅凭相对路径或 `USERPROFILE` 恢复布局时不会读取输入法预设。要恢复默认行为，请同时取消这两个变量并写入 `off`。普通 Nested 启动不读取此文件。

应用需支持 `text-input-v3`。用测试文本分别核对预编辑、选词上屏、切换窗口后旧窗口不再收键和退出时服务回收。启动程序成功不能证明这些行为已通过。

## 从固定提交生成材料

在来宾使用普通用户和已核验的 Linux Git 工作树。先检查磁盘空间、备用会话、登录器和关机快照。可从只包含已审查提交的本地 Git bundle 恢复源码，无需访问项目远端。以下 `sha` 必须来自外部已审查的完整提交号，不能用分支名、短 SHA 或自动取当前 HEAD 代替。选择已接通 `--session` 的集成提交，单有 `smithay-session` feature 不能证明登录入口可用。

```bash
sha='<已审查的 40 位小写提交号>'
out="$HOME/sky-mirror-input-$sha"
git status --porcelain=v1 --untracked-files=all
bash packaging/arch/prepare.sh "$sha" "$out"
cd "$out"
sha256sum SHA256SUMS
sha256sum --check --strict SHA256SUMS
```

脚本拒绝脏树、未固定的代码、已存在的目标以及工作树内输出。导出时检查 Git 中两个构建脚本的执行位和实际交付文件的 LF 行尾。不要从宿主直接复制工作树，也不要以换行转换绕过检查。归档只含提交中的 Cargo 清单、锁文件、`src` 中的常规 Rust 文件及会话入口。新增非 Rust 编译资源时须先审查并更新白名单。生成的源包、PKGBUILD、脚本和校验清单均为只读。跨环境传输时先独立比对导出时打印的清单摘要，再运行脚本。

## 预取依赖和离线构建

在专用来宾中预先安装 `base-devel` 和 PKGBUILD 列出的依赖。在完整升级后的干净系统检查缺项。默认键映射需要 `xkeyboard-config`，启动器由 Cairo 绘制并使用 DejaVu Sans。不要通过跳过依赖或签名校验继续构建。

```bash
pacman -T base-devel rust pkgconf glibc gcc-libs wayland libxkbcommon xkeyboard-config \
  libinput libdrm systemd-libs seatd libglvnd mesa cairo ttf-dejavu foot thunar
./build.sh fetch
./build.sh build
```

`fetch` 只执行锁定的 `cargo fetch --locked --target x86_64-unknown-linux-gnu` 预取，用当前用户的专用缓存 `${XDG_CACHE_HOME:-$HOME/.cache}/sky-mirror-arch/cargo`。若已准备缓存，可以在两个步骤前统一导出 `SKY_MIRROR_CARGO_HOME` 指向来宾中的绝对路径，避免空格。不要传个人 Cargo 目录、凭据或工具内部状态。

`build` 先验证校验和，再用非提权的 makepkg 和 Cargo 离线模式构建。脚本核对单包内容、打包身份和构建路径。安装包放在材料目录，版本包含项目清单版本、提交时间和完整 SHA。记录 `rustc -Vv`、`cargo -V`、`pacman -Q` 及最终包摘要。固定源码和锁文件不能保证不同工具链、系统包或构建目录下字节完全一致。缓存可由所有者保留复用。预取目录为材料目录下的 `fetch.*`，构建目录为脚本打印的本次 `work`。仅在确认归属且不再使用后按需回收。

## 安装、验证和回退

确认这台来宾没有旧版 `sky-mirror`，两个目标文件都未被占用，备用登录会话仍可选。下列安装与卸载仅适用于这种干净基线。先对照构建时记录的摘要和包内文件列表，默认采用 Arch 的 zstd 包格式。在同一 Bash 中执行，任何检查失败即停止。

```bash
set -euo pipefail
! pacman -Q sky-mirror >/dev/null 2>&1 || exit 1
for target in /usr/bin/sky-mirror /usr/share/wayland-sessions/sky-mirror.desktop; do
  [[ ! -e $target && ! -L $target ]]
done
packages=(./sky-mirror-*.pkg.tar.zst)
[[ ${#packages[@]} == 1 && -f ${packages[0]} ]]
sha256sum -- "${packages[0]}"
pacman -Qip -- "${packages[0]}"
pacman -Qlp -- "${packages[0]}"
sudo pacman -U -- "${packages[0]}"
pacman -Qkk sky-mirror
```

1. 保留备用会话和独立 SSH 通道。正常退出到登录器，手动选择 Sky Mirror 登录。核实活动会话、目标进程、显示设备、输入和实际可见应用。
2. 用鼠标和快捷键分别启动终端、文件管理器。确认标题跟随焦点和改名，菜单点击生效。从第三、四格分别切到分屏，核对高亮、实际收键、隐藏格提示与网格恢复。打开帮助，确认点击不会穿透、跨两个同名按钮拖放不会误启动。用 Alt+Shift+Esc 退出，验证登录器恢复、备用会话可进入，再次登录复查。
3. 在有独立管理通道的测试机上验证切换到空闲 VT 后再返回。比对切换前后的会话号、合成器 PID、原窗口实际收键、设备重新打开及刷新率记录。黑屏、意外退出或输入留在旧会话都算失败。
4. 从备用会话先用 `pacman -Rp --print-format '%n' sky-mirror` 确认只涉及目标包，再执行 `sudo pacman -R sky-mirror`。确认两个目标文件消失、备用会话能再次启动、原有用户文件未变。不得递归移除依赖或用户配置。若登录失败，先从 SSH 保存该次证据，再卸载或按已确认的快照恢复范围回退。

`bash packaging/arch/test-prepare.sh` 使用临时 Git 夹具测试依赖、导出、路径检查和安装布局，不构建真实应用，也不改登录器。
