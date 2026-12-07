#!/usr/bin/env bash
set -Eeuo pipefail

usage() {
    cat <<'HELP'
用法：./scripts/run_sky_mirror.sh [--release | --debug] [--build]
      ./scripts/run_sky_mirror.sh --init-config | --help
  --release      启动优化版（默认），缺少可执行文件时自动构建
  --debug        启动调试版，缺少可执行文件时自动构建
  --build        启动前用 Cargo 构建所选版本
  --init-config  写入默认用户配置后退出，已有文件不覆盖
  --help         显示此帮助
HELP
}

profile=release
build=false
init_config=false
for arg in "$@"; do
    case "$arg" in
        --release) profile=release ;;
        --debug) profile=debug ;;
        --build) build=true ;;
        --init-config) init_config=true ;;
        --help) usage; exit 0 ;;
        *) printf '未知参数：%s\n' "$arg" >&2; usage >&2; exit 2 ;;
    esac
done

if [[ $init_config == true ]]; then
    config_dir=${XDG_CONFIG_HOME-"${HOME:?请设置 HOME}/.config"}/sky-mirror
    config=$config_dir/config.json
    if [[ -e $config || -L $config ]]; then
        printf '配置已存在，不覆盖：%s\n' "$config"
        exit 0
    fi
    mkdir -p -- "$config_dir"
    # 先写完整文件，再以硬链接发布，避免并发初始化覆盖用户配置。
    tmp=$(mktemp -- "$config_dir/.config.json.XXXXXXXX")
    trap 'rm -f -- "$tmp"' EXIT
    cat > "$tmp" <<'JSON'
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
JSON
    if ln -T -- "$tmp" "$config"; then
        printf '已创建默认配置：%s\n' "$config"
    elif [[ -e $config || -L $config ]]; then
        printf '配置已存在，不覆盖：%s\n' "$config"
    else
        exit 1
    fi
    exit 0
fi

export WAYLAND_DISPLAY=${WAYLAND_DISPLAY:-wayland-0}
runtime=
for dir in "${XDG_RUNTIME_DIR:-}" /mnt/wslg/runtime-dir "/run/user/$(id -u)"; do
    [[ $dir == /* && -d $dir && -w $dir && -x $dir ]] || continue
    socket=$WAYLAND_DISPLAY
    [[ $socket == /* ]] || socket=$dir/$socket
    if [[ -S $socket ]]; then
        runtime=$dir
        break
    fi
done
if [[ -z $runtime ]]; then
    printf '未找到可写的运行目录与宿主 Wayland 套接字（WAYLAND_DISPLAY=%s）。\n' "$WAYLAND_DISPLAY" >&2
    printf '请从 Wayland 桌面或 WSLg 终端运行，检查 XDG_RUNTIME_DIR 的路径和权限，并确认 WAYLAND_DISPLAY 指向当前宿主套接字。\n' >&2
    exit 1
fi
export XDG_RUNTIME_DIR=$runtime

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
binary=target/$profile/sky_mirror_nested
if [[ $build == true || ! -x $binary ]]; then
    flags=()
    if [[ $profile == release ]]; then
        flags+=(--release)
    fi
    CARGO_TARGET_DIR=target cargo build --locked "${flags[@]}" --features smithay-linux --bin sky_mirror_nested
fi
exec "$binary"
