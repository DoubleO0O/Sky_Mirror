#!/usr/bin/env bash
# 在一次性的本地 Git 仓库里验证导出契约。不会下载依赖或执行 makepkg。
set -euo pipefail

here=$(cd -- "$(dirname -- "$0")" && pwd -P)
test -f "$here/prepare.sh" || { echo '缺少固定提交导出工具 prepare.sh' >&2; exit 1; }
sandbox=$(mktemp -d "${TMPDIR:-/tmp}/sky-arch-test.XXXXXXXX")
# 只回收本测试刚创建的临时仓库，不能触及调用方现有文件。
trap 'rm -rf -- "$sandbox"' EXIT
git init -q "$sandbox/source"
cd "$sandbox/source"
mkdir -p packaging/arch src/bin
cp "$here"/{prepare.sh,build.sh,PKGBUILD,sky-mirror.desktop} packaging/arch/
chmod 0755 packaging/arch/{prepare.sh,build.sh}
chmod 0644 packaging/arch/{PKGBUILD,sky-mirror.desktop}
printf '[package]\nname = "sky_mirror"\nversion = "0.1.0"\nedition = "2024"\n[features]\nsmithay-session = []\n' >Cargo.toml
printf 'version = 4\n' >Cargo.lock
printf 'fn main() {}\n' >src/bin/sky_mirror_nested.rs
printf '本地日志不得进包\n' >local.log
git add Cargo.toml Cargo.lock src packaging local.log
git -c user.name=Test -c user.email=test@example.invalid commit -qm fixture
commit=$(git rev-parse HEAD)

reject() {
  if "$@" >"$sandbox/rejected.log" 2>&1; then
    echo "未拒绝不安全的输入 $*" >&2
    exit 1
  fi
}
prepare=(bash packaging/arch/prepare.sh)
reject "${prepare[@]}"
reject "${prepare[@]}" HEAD "$sandbox/bad"
reject "${prepare[@]}" "${commit:0:8}" "$sandbox/bad"
reject "${prepare[@]}" "$commit" "$PWD/inside"
touch untracked
reject "${prepare[@]}" "$commit" "$sandbox/bad"
mv untracked "$sandbox/"
printf '\n' >>Cargo.toml
reject "${prepare[@]}" "$commit" "$sandbox/bad"
git add Cargo.toml
reject "${prepare[@]}" "$commit" "$sandbox/bad"
git -c user.name=Test -c user.email=test@example.invalid commit -qm second
reject "${prepare[@]}" "$commit" "$sandbox/bad"

commit=$(git rev-parse HEAD)
out="$sandbox/ready"
"${prepare[@]}" "$commit" "$out"
reject "${prepare[@]}" "$commit" "$out"
"${prepare[@]}" "$commit" "$sandbox/repeat"
cmp "$out/SHA256SUMS" "$sandbox/repeat/SHA256SUMS"
(
  cd "$out"
  sha256sum --check --strict SHA256SUMS
  archive="sky-mirror-$commit.tar"
  test "$(stat -c %a "$archive")" = 444
  test "$(stat -c %a PKGBUILD)" = 444
  test "$(stat -c %a build.sh)" = 555
  ! grep -q $'\r' PKGBUILD build.sh || exit 1
  tar -tf "$archive" >"$sandbox/members"
  grep -Fxq "sky-mirror-$commit/src/bin/sky_mirror_nested.rs" "$sandbox/members"
  grep -Fxq "sky-mirror-$commit/packaging/arch/sky-mirror.desktop" "$sandbox/members"
  ! grep -Eq '(local[.]log|[.]git/|/PKGBUILD$|[.]sh$)' "$sandbox/members" || exit 1
  ! grep -Eq 'SKIP|@[A-Z_]+@' PKGBUILD build.sh || exit 1
  grep -Fq 'cargo build --release --locked --offline --features smithay-session --bin sky_mirror_nested' PKGBUILD
  # 这里只用占位文件检查打包白名单和路径泄漏保护，不冒充真实的 Arch 编译及登录。
  export CARGO_HOME="$sandbox/cargo"
  srcdir="$sandbox/src"
  pkgdir="$sandbox/pkg"
  mkdir -p "$srcdir/target/release"
  tar -xf "$archive" -C "$srcdir"
  source ./PKGBUILD
  # 启动器通过 Cairo 选择指定字体，不能依赖测试机碰巧装过这些包。
  for dep in cairo ttf-dejavu libinput seatd systemd-libs libdrm libxkbcommon xkeyboard-config; do
    [[ " ${depends[*]} " == *" $dep "* ]] || { echo "缺少会话依赖 $dep" >&2; exit 1; }
  done
  ! grep -q $'\r' "$srcdir/sky-mirror-$commit/packaging/arch/sky-mirror.desktop" || exit 1
  printf '%s/credential\n' "$CARGO_HOME" >"$srcdir/target/release/sky_mirror_nested"
  reject package
  printf '/home/somebody/private/example\n' >"$srcdir/target/release/sky_mirror_nested"
  reject package
  printf 'test-only\n' >"$srcdir/target/release/sky_mirror_nested"
  package
  test "$(stat -c %a "$pkgdir/usr/bin/sky-mirror")" = 755
  grep -Fxq 'Exec=/usr/bin/sky-mirror --session' "$pkgdir/usr/share/wayland-sessions/sky-mirror.desktop"
  test "$(find "$pkgdir" -type f | wc -l)" -eq 2
  chmod u+w "$archive"
  printf x >>"$archive"
  reject sha256sum --check --strict SHA256SUMS
)
# 在 Linux 上单独验证 Git 记录的执行位与归档结果，不能用生成后的 chmod 掩盖问题。
# 使用明确的模式。省略 a 的 +/-x 受调用者的 umask 影响，可能残留组执行权限。
chmod 0644 packaging/arch/build.sh
git add packaging/arch/build.sh
git -c user.name=Test -c user.email=test@example.invalid commit -qm bad-mode
reject "${prepare[@]}" "$(git rev-parse HEAD)" "$sandbox/bad-mode"
chmod 0755 packaging/arch/build.sh
printf 'fn main() {}\r\n' >src/bin/sky_mirror_nested.rs
git add packaging/arch/build.sh src
git -c user.name=Test -c user.email=test@example.invalid commit -qm bad-newline
reject "${prepare[@]}" "$(git rev-parse HEAD)" "$sandbox/bad-newline"
printf 'fn main() {}\n' >src/bin/sky_mirror_nested.rs
git add src
ln -s ../local.log src/leak.rs
git add src/leak.rs
git -c user.name=Test -c user.email=test@example.invalid commit -qm symlink
reject "${prepare[@]}" "$(git rev-parse HEAD)" "$sandbox/bad"
mv src/leak.rs "$sandbox/leak.rs"
printf 'private test output\n' >src/unreviewed.log
git add src
git -c user.name=Test -c user.email=test@example.invalid commit -qm unexpected
reject "${prepare[@]}" "$(git rev-parse HEAD)" "$sandbox/bad"
echo "固定提交、脏树、链接、归档范围、路径防泄漏、安装布局、校验及重复导出检查通过"
