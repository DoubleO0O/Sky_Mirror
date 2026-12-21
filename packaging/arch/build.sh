#!/usr/bin/env bash
# 前置下载与离线构建分开。只使用专属 Cargo 缓存，构建时不提权，也不安装包。
set -euo pipefail
fail() { printf 'build: %s\n' "$*" >&2; exit 1; }
[[ $# == 1 && ( $1 == fetch || $1 == build ) ]] || fail '用法：./build.sh fetch | build'
[[ $EUID != 0 && -e /etc/arch-release && $(uname -m) == x86_64 ]] ||
  fail '请使用 Arch x86_64 测试来宾中的普通用户'

cd -- "$(dirname -- "$0")"
bundle=$(pwd -P)
commit='@COMMIT@'
[[ $commit =~ ^[0-9a-f]{40}$ ]] || fail '请从 prepare.sh 生成的目录运行'
archive="sky-mirror-$commit.tar"
sha256sum --check --strict SHA256SUMS
export CARGO_HOME=${SKY_MIRROR_CARGO_HOME:-"${XDG_CACHE_HOME:-$HOME/.cache}/sky-mirror-arch/cargo"}
[[ $CARGO_HOME == /* && $CARGO_HOME != *[[:space:]]* ]] ||
  fail '请使用不含空白字符的绝对缓存路径'
mkdir -p -- "$CARGO_HOME"
# 使用规范路径，确保 rustc 的路径重映射与 Cargo 实际使用的位置一致。
CARGO_HOME=$(cd -- "$CARGO_HOME" && pwd -P)
[[ $CARGO_HOME != *[[:space:]]* ]] || fail '缓存的真实路径含空白字符'

if [[ $1 == fetch ]]; then
  fetchdir=$(mktemp -d "$bundle/fetch.XXXXXXXX")
  tar -xf "$archive" -C "$fetchdir"
  cd "$fetchdir/sky-mirror-$commit"
  cargo fetch --locked --target x86_64-unknown-linux-gnu
  exit 0
fi

# makepkg 只接触此次校验的副本。随机隔离构建目录，避免污染源码与复用旧的 target。
work=$(mktemp -d /var/tmp/sky-mirror-build.XXXXXXXX)
printf 'work=%s\n' "$work"
cp -- PKGBUILD "$archive" "$work/"
cd "$work"
export SOURCE_DATE_EPOCH='@EPOCH@' CARGO_NET_OFFLINE=true
export PACKAGER='Sky Mirror local build'
export BUILDDIR="$work" SRCDEST="$work" PKGDEST="$bundle" LOGDEST="$work" SRCPKGDEST="$work"
makepkg --config /etc/makepkg.conf --verifysource
makepkg --config /etc/makepkg.conf --clean
package=$(makepkg --config /etc/makepkg.conf --packagelist)
[[ -f $package && $package == "$bundle/"* ]] || fail '未生成预期的单个包'
# 审核压缩成品而非仅审核 install 命令，拒绝附加的启动钩子、配置和私有输出。
payload=$(bsdtar -tf "$package" | sed -E 's|^\./||; /\/$/d; /^\.(PKGINFO|BUILDINFO|MTREE)$/d' | LC_ALL=C sort)
[[ $payload == $'usr/bin/sky-mirror\nusr/share/wayland-sessions/sky-mirror.desktop' ]] ||
  fail '成品含额外文件或缺少指定入口'
# makepkg 会写入打包者及构建目录。不能只检查二进制而遗漏归档元数据。
metadata=$(bsdtar -xOf "$package" .PKGINFO .BUILDINFO)
packagers=$(awk '/^packager = /' <<<"$metadata" | LC_ALL=C sort -u)
[[ $packagers == 'packager = Sky Mirror local build' &&
   $metadata != *"$HOME/"* && $metadata != *"$CARGO_HOME/"* &&
   $metadata != *"$bundle/"* && $metadata != *'/home/'* ]] ||
  fail '成品元数据出现个人路径或未使用本地打包身份'
printf '%s\n' "$payload"
sha256sum -- "$package"
