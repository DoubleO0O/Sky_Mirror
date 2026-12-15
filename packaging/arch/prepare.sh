#!/usr/bin/env bash
# 只消费经调用者明确固定的当前提交，避免把本地改动、测试输出或个人配置带进构建材料。
set -euo pipefail
export LC_ALL=C GIT_NO_REPLACE_OBJECTS=1 GIT_OPTIONAL_LOCKS=0

fail() { printf 'prepare: %s\n' "$*" >&2; exit 1; }
[[ $# == 2 && $1 =~ ^[0-9a-f]{40}$ ]] ||
  fail '用法：prepare.sh <完整 HEAD SHA> <仓库外的全新目录>'
commit=$1
[[ ! -e $2 && ! -L $2 ]] || fail '目标目录已存在'
dest=$(realpath -m -- "$2")
repo=$(git rev-parse --show-toplevel)
cd "$repo"
repo=$(pwd -P)
[[ $(git rev-parse --verify 'HEAD^{commit}') == "$commit" ]] || fail '指定提交与 HEAD 不一致'
status=$(git status --porcelain=v1 --untracked-files=all)
[[ -z $status ]] || fail '工作树、索引或未跟踪文件不干净'
[[ $dest != "$repo" && $dest != "$repo/"* ]] || fail '请使用工作树外的目标目录'

# 当前编译期资源仅有 Rust 源码及 Cargo.toml。新增资源必须先审查，再扩大名单。
files=(Cargo.toml Cargo.lock src packaging/arch/sky-mirror.desktop)
tree=$(git ls-tree -r "$commit" -- "${files[@]}" packaging/arch/{PKGBUILD,build.sh,prepare.sh})
while IFS=$'\t' read -r meta path; do
  [[ $meta == '100644 blob '* || $meta == '100755 blob '* ]] ||
    fail "拒绝链接、子模块或非普通文件 $path"
  case "$path" in
    packaging/arch/build.sh|packaging/arch/prepare.sh)
      [[ $meta == '100755 blob '* ]] || fail "提交中的脚本缺少执行位 $path" ;;
    Cargo.toml|Cargo.lock|packaging/arch/PKGBUILD|packaging/arch/sky-mirror.desktop) ;;
    *) [[ $path =~ ^src/([A-Za-z0-9_-]+/)*[A-Za-z0-9_-]+\.rs$ ]] ||
        fail "未审查的构建资源 $path" ;;
  esac
done <<<"$tree"

manifest=$(git show "$commit:Cargo.toml")
version=$(awk '/^\[package\]/{p=1;next} /^\[/{p=0} p && /^version *=/ {print $3}' <<<"$manifest" | tr -d '"')
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || fail 'Cargo.toml 中缺少可用于 pkgver 的版本'
grep -Eq '^smithay-session[[:space:]]*=' <<<"$manifest" || fail '该提交还没有 smithay-session feature'
epoch=$(git show -s --format=%ct "$commit")
[[ $epoch =~ ^[0-9]+$ ]] || fail '提交时间无效'

umask 077
mkdir -- "$dest"
archive="sky-mirror-$commit.tar"
git -c tar.umask=0022 archive --format=tar --prefix="sky-mirror-$commit/" \
  "$commit" -- "${files[@]}" >"$dest/$archive"
digest=$(sha256sum <"$dest/$archive")
for input in PKGBUILD build.sh; do
  git show "$commit:packaging/arch/$input" |
    sed -e "s/@COMMIT@/$commit/g" -e "s/@EPOCH@/$epoch/g" \
        -e "s/@VERSION@/$version/g" -e "s/@SHA256@/${digest%% *}/g" >"$dest/$input"
done
cd "$dest"
# 检查实际交付字节。归档过滤器可能更改行尾，遇到这种情况只拒绝，不改 Git 策略。
check_lf() { awk 'index($0, "\r") { bad=1 } END { exit bad }' "$@"; }
tar -xOf "$archive" | check_lf || fail '源归档读取失败或含 CR，请从 Linux Git 工作树导出'
check_lf PKGBUILD build.sh || fail '生成的打包文件未使用 LF'
sha256sum -- "$archive" PKGBUILD build.sh >SHA256SUMS
chmod 0444 -- "$archive" PKGBUILD SHA256SUMS
chmod 0555 build.sh
printf 'source=%s\ncommit=%s\n' "$dest" "$commit"
sha256sum SHA256SUMS
