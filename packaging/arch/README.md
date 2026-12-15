# Arch 本地安装候选

范围限于可回滚的 Arch Linux x86_64 测试来宾。无参数启动 `/usr/bin/sky-mirror` 仍使用现有 Wayland 宿主。登录器只调用 `/usr/bin/sky-mirror --session`，由同一程序管理显示、输入和会话退出。包装层不会启动另一个合成器，也不会更换默认会话、修改设备权限或启用系统服务。

仓库尚未声明发行许可。此处不填猜测的许可证，产物留作本地验证。成功出包只能证明构建和文件布局，独立登录仍须实测。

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
pacman -Qk sky-mirror
```

1. 保留备用会话和独立 SSH 通道。正常退出到登录器，手动选择 Sky Mirror 登录。核实活动会话、目标进程、显示设备、输入和实际可见应用。
2. 测试 Alt+Enter 终端、Alt+E 文件管理器、布局切换和菜单点击。核对可见焦点与实际事件接收者。用 Alt+Shift+Esc 退出，验证登录器恢复、备用会话可进入，再次登录复查。
3. 从备用会话执行 `sudo pacman -R sky-mirror`。确认两个目标文件消失、备用会话能再次启动、原有用户文件未变。不得递归移除依赖或用户配置。若登录失败，先从 SSH 保存该次证据，再卸载或按已确认的快照恢复范围回退。

`bash packaging/arch/test-prepare.sh` 使用临时 Git 夹具测试依赖、导出、路径检查和安装布局，不构建真实应用，也不改登录器。
