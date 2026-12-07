#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# WSLg exposes /mnt/wslg/runtime-dir; desktop Wayland sessions normally use
# /run/user/<uid>. Prefer an explicitly supplied directory, then probe these
# known locations without inventing a directory that cannot contain a socket.
if [[ -n "${XDG_RUNTIME_DIR:-}" ]]; then
    RUNTIME_DIR="$XDG_RUNTIME_DIR"
elif [[ -d /mnt/wslg/runtime-dir ]]; then
    RUNTIME_DIR=/mnt/wslg/runtime-dir
elif command -v id >/dev/null 2>&1 && -d "/run/user/$(id -u)"; then
    RUNTIME_DIR="/run/user/$(id -u)"
else
    RUNTIME_DIR=""
fi
UPSTREAM_DISPLAY="${WAYLAND_DISPLAY:-wayland-0}"
STARTUP_TIMEOUT_SEC="${SKY_MIRROR_SMOKE_STARTUP_TIMEOUT_SEC:-15}"
HOLD_SEC="${SKY_MIRROR_SMOKE_HOLD_SEC:-3}"
REAP_TIMEOUT_SEC="${SKY_MIRROR_SMOKE_REAP_TIMEOUT_SEC:-2}"
LOG_FILE="$(mktemp "${TMPDIR:-/tmp}/sky-mirror-smoke.XXXXXX.log")"
CLIENT_LOG="$(mktemp "${TMPDIR:-/tmp}/sky-mirror-smoke-client-a.XXXXXX.log")"
SECOND_CLIENT_LOG="$(mktemp "${TMPDIR:-/tmp}/sky-mirror-smoke-client-b.XXXXXX.log")"
NESTED_PID=""
FOOT_PID=""
SECOND_FOOT_PID=""
NESTED_SOCKET_PATH=""
WINDOW_A_ID=""
WINDOW_B_ID=""
PREEXISTING_RUNTIME_ENTRIES=()
RUNTIME_SNAPSHOT_TAKEN=0

stop_pid() {
    local pid="$1"
    [[ -n "$pid" ]] || return 0
    kill "$pid" 2>/dev/null || true
    local deadline=$((SECONDS + REAP_TIMEOUT_SEC))
    while kill -0 "$pid" 2>/dev/null && (( SECONDS < deadline )); do
        sleep 0.05
    done
    kill -KILL "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
}

cleanup() {
    local status=$?
    set +e
    stop_pid "$FOOT_PID"
    stop_pid "$SECOND_FOOT_PID"
    stop_pid "$NESTED_PID"
    cleanup_unrecorded_sockets
    [[ -n "$NESTED_SOCKET_PATH" ]] && rm -f "$NESTED_SOCKET_PATH" "$NESTED_SOCKET_PATH.lock"
    if [[ "$status" -eq 0 || "$status" -eq 77 ]]; then
        rm -f "$LOG_FILE" "$CLIENT_LOG" "$SECOND_CLIENT_LOG"
    else
        echo "Evidence logs retained: $LOG_FILE $CLIENT_LOG $SECOND_CLIENT_LOG" >&2
    fi
}
trap cleanup EXIT
trap "exit 130" INT
trap "exit 143" TERM

skip() {
    echo "SKIP: $*" >&2
    exit 77
}

fail_with_logs() {
    echo "FAIL: $*" >&2
    echo "--- nested compositor log ---" >&2
    cat "$LOG_FILE" >&2
    echo "--- Wayland client log ---" >&2
    cat "$CLIENT_LOG" >&2
    echo "--- second Wayland client log ---" >&2
    cat "$SECOND_CLIENT_LOG" >&2
    exit 1
}

was_preexisting_runtime_entry() {
    local candidate="$1"
    local entry
    for entry in "${PREEXISTING_RUNTIME_ENTRIES[@]}"; do
        [[ "$entry" == "$candidate" ]] && return 0
    done
    return 1
}

cleanup_unrecorded_sockets() {
    [[ -n "$NESTED_SOCKET_PATH" ]] && return 0
    [[ "$RUNTIME_SNAPSHOT_TAKEN" -eq 1 ]] || return 0
    [[ -z "$RUNTIME_DIR" || ! -d "$RUNTIME_DIR" ]] && return 0

    local candidate
    for candidate in "$RUNTIME_DIR"/sky-mirror-{1..63} "$RUNTIME_DIR"/sky-mirror-{1..63}.lock; do
        [[ -e "$candidate" || -S "$candidate" ]] || continue
        was_preexisting_runtime_entry "$candidate" && continue
        rm -f -- "$candidate"
    done
}

parse_positive_integer() {
    local name="$1"
    local value="$2"
    if [[ ! "$value" =~ ^[1-9][0-9]*$ ]]; then
        echo "FAIL: $name must be a positive integer (got: $value)" >&2
        exit 2
    fi
    # Keep arithmetic below safe from overflow while still rejecting values
    # that Bash cannot represent as a signed integer.
    if (( ${#value} > 9 )) || (( 10#$value > 2147483647 )); then
        echo "FAIL: $name is too large (got: $value)" >&2
        exit 2
    fi
    printf '%s\n' "$((10#$value))"
}

STARTUP_TIMEOUT_SEC="$(parse_positive_integer SKY_MIRROR_SMOKE_STARTUP_TIMEOUT_SEC "$STARTUP_TIMEOUT_SEC")"
HOLD_SEC="$(parse_positive_integer SKY_MIRROR_SMOKE_HOLD_SEC "$HOLD_SEC")"
REAP_TIMEOUT_SEC="$(parse_positive_integer SKY_MIRROR_SMOKE_REAP_TIMEOUT_SEC "$REAP_TIMEOUT_SEC")"

runtime_socket_path() {
    local display="$1"
    if [[ "$display" = /* ]]; then
        printf '%s\n' "$display"
    else
        printf '%s/%s\n' "$RUNTIME_DIR" "$display"
    fi
}

wait_for_marker_count() {
    local marker="$1"
    local expected="$2"
    local deadline="$3"
    local count
    while (( SECONDS < deadline )); do
        count="$(grep -cF "$marker" "$LOG_FILE" || true)"
        if (( count >= expected )); then
            return 0
        fi
        if [[ -z "$NESTED_PID" ]] || ! kill -0 "$NESTED_PID" 2>/dev/null; then
            fail_with_logs "sky_mirror_nested exited before $marker count reached $expected"
        fi
        sleep 0.1
    done
    fail_with_logs "timed out waiting for $marker count $expected"
}

wait_for_admitted_window_ids() {
    local expected="$1"
    local deadline="$2"
    local ids
    while (( SECONDS < deadline )); do
        mapfile -t ids < <(
            sed -n 's/.*SKY_MIRROR_SMOKE_TOPLEVEL_ADMITTED window=\([0-9][0-9]*\).*/\1/p' "$LOG_FILE" \
                | awk '!seen[$0]++'
        )
        if (( ${#ids[@]} >= expected )); then
            WINDOW_A_ID="${ids[0]}"
            [[ "$expected" -lt 2 ]] || WINDOW_B_ID="${ids[1]}"
            return 0
        fi
        if [[ -z "$NESTED_PID" ]] || ! kill -0 "$NESTED_PID" 2>/dev/null; then
            fail_with_logs "sky_mirror_nested exited before $expected distinct windows were admitted"
        fi
        sleep 0.1
    done
    fail_with_logs "timed out waiting for $expected distinct admitted windows"
}

wait_for_window_marker() {
    local marker="$1"
    local window_id="$2"
    local deadline="$3"
    while (( SECONDS < deadline )); do
        grep -Eq "${marker} window=${window_id}([[:space:]]|$)" "$LOG_FILE" && return 0
        if [[ -z "$NESTED_PID" ]] || ! kill -0 "$NESTED_PID" 2>/dev/null; then
            fail_with_logs "sky_mirror_nested exited before $marker for window $window_id"
        fi
        sleep 0.1
    done
    fail_with_logs "timed out waiting for $marker for window $window_id"
}

if [[ -z "$RUNTIME_DIR" || ! -d "$RUNTIME_DIR" ]]; then
    skip "XDG_RUNTIME_DIR does not exist; set it to a valid WSLg or Wayland runtime directory"
fi
if [[ ! -S "$(runtime_socket_path "$UPSTREAM_DISPLAY")" ]]; then
    skip "upstream Wayland socket is unavailable: $UPSTREAM_DISPLAY in $RUNTIME_DIR"
fi
command -v cargo >/dev/null 2>&1 || skip "cargo is required to build sky_mirror_nested"
command -v stdbuf >/dev/null 2>&1 || skip "stdbuf is required to preserve compositor and client logs"
command -v foot >/dev/null 2>&1 || skip "foot is required as the nested Wayland client"

export XDG_RUNTIME_DIR="$RUNTIME_DIR"
export WAYLAND_DISPLAY="$UPSTREAM_DISPLAY"
cd "$ROOT_DIR"

echo "Building sky_mirror_nested..."
if ! cargo build --release --features smithay-linux --bin sky_mirror_nested >>"$LOG_FILE" 2>&1; then
    fail_with_logs "cargo build failed"
fi

if [[ ! -x "$ROOT_DIR/target/release/sky_mirror_nested" ]]; then
    fail_with_logs "cargo build did not produce target/release/sky_mirror_nested"
fi

echo "Starting nested compositor..."
for candidate in "$RUNTIME_DIR"/sky-mirror-{1..63} "$RUNTIME_DIR"/sky-mirror-{1..63}.lock; do
    [[ -e "$candidate" || -S "$candidate" ]] && PREEXISTING_RUNTIME_ENTRIES+=("$candidate")
done
RUNTIME_SNAPSHOT_TAKEN=1
SKY_MIRROR_SMOKE_EVIDENCE=1 \
    stdbuf -oL -eL "$ROOT_DIR/target/release/sky_mirror_nested" >"$LOG_FILE" 2>&1 &
NESTED_PID=$!

nested_display=""
startup_deadline=$((SECONDS + STARTUP_TIMEOUT_SEC))
while (( SECONDS < startup_deadline )); do
    if [[ -s "$LOG_FILE" ]]; then
        nested_display="$(sed -n 's/^ *SKY_MIRROR_WAYLAND_DISPLAY=//p' "$LOG_FILE" | head -n 1)"
    fi
    [[ -n "$nested_display" ]] && break
    if ! kill -0 "$NESTED_PID" 2>/dev/null; then
        fail_with_logs "sky_mirror_nested exited before publishing its socket"
    fi
    sleep 0.1
done

[[ -n "$nested_display" ]] || fail_with_logs "timed out waiting for SKY_MIRROR_WAYLAND_DISPLAY"
nested_socket="$(runtime_socket_path "$nested_display")"
NESTED_SOCKET_PATH="$nested_socket"
[[ -S "$nested_socket" ]] || fail_with_logs "nested Wayland socket was not created: $nested_socket"

echo "Connecting foot to $nested_display..."
WAYLAND_DISPLAY="$nested_display" WAYLAND_DEBUG=1 \
    stdbuf -oL -eL foot >"$CLIENT_LOG" 2>&1 &
FOOT_PID=$!

# Both clients must reach import, release, and callback evidence under one
# startup deadline. A missing early marker must not grant later markers a new
# timeout budget.
marker_deadline="$startup_deadline"
wait_for_marker_count SKY_MIRROR_SMOKE_CLIENT_ACCEPTED 1 "$marker_deadline"
wait_for_marker_count SKY_MIRROR_SMOKE_TOPLEVEL_ADMITTED 1 "$marker_deadline"
wait_for_admitted_window_ids 1 "$marker_deadline"
wait_for_window_marker SKY_MIRROR_SMOKE_BUFFER_IMPORTED "$WINDOW_A_ID" "$marker_deadline"
wait_for_window_marker SKY_MIRROR_SMOKE_BUFFER_RELEASE_QUEUED "$WINDOW_A_ID" "$marker_deadline"
wait_for_window_marker SKY_MIRROR_SMOKE_FRAME_CALLBACK_DONE_QUEUED "$WINDOW_A_ID" "$marker_deadline"

echo "Connecting second foot to $nested_display..."
WAYLAND_DISPLAY="$nested_display" WAYLAND_DEBUG=1 \
    stdbuf -oL -eL foot >"$SECOND_CLIENT_LOG" 2>&1 &
SECOND_FOOT_PID=$!

wait_for_marker_count SKY_MIRROR_SMOKE_CLIENT_ACCEPTED 2 "$marker_deadline"
wait_for_marker_count SKY_MIRROR_SMOKE_TOPLEVEL_ADMITTED 2 "$marker_deadline"
wait_for_admitted_window_ids 2 "$marker_deadline"
wait_for_window_marker SKY_MIRROR_SMOKE_BUFFER_IMPORTED "$WINDOW_B_ID" "$marker_deadline"
wait_for_window_marker SKY_MIRROR_SMOKE_BUFFER_RELEASE_QUEUED "$WINDOW_B_ID" "$marker_deadline"
wait_for_window_marker SKY_MIRROR_SMOKE_FRAME_CALLBACK_DONE_QUEUED "$WINDOW_B_ID" "$marker_deadline"

# Disconnect only client A. The cleanup marker proves that its toplevel was
# removed while client B remains alive for the rest of the bounded window.
kill "$FOOT_PID" 2>/dev/null || true
disconnect_deadline=$((SECONDS + STARTUP_TIMEOUT_SEC))
wait_for_window_marker SKY_MIRROR_SMOKE_WINDOW_CLEANED "$WINDOW_A_ID" "$disconnect_deadline"
stop_pid "$FOOT_PID"
FOOT_PID=""
kill -0 "$SECOND_FOOT_PID" 2>/dev/null \
    || fail_with_logs "second Wayland client exited after first client disconnect"

hold_deadline=$((SECONDS + HOLD_SEC))
while (( SECONDS < hold_deadline )); do
    kill -0 "$NESTED_PID" 2>/dev/null || fail_with_logs "nested compositor exited during the smoke window"
    kill -0 "$SECOND_FOOT_PID" 2>/dev/null \
        || fail_with_logs "second Wayland client exited during the smoke window"
    sleep 0.1
done

echo "PASS: bounded two-client nested Wayland lifecycle evidence collected"
echo "  SKY_MIRROR_SMOKE_CLIENT_ACCEPTED"
echo "  SKY_MIRROR_SMOKE_TOPLEVEL_ADMITTED"
echo "  SKY_MIRROR_SMOKE_BUFFER_IMPORTED"
echo "  SKY_MIRROR_SMOKE_BUFFER_RELEASE_QUEUED"
echo "  SKY_MIRROR_SMOKE_FRAME_CALLBACK_DONE_QUEUED"
echo "  SKY_MIRROR_SMOKE_WINDOW_CLEANED"
echo "  compositor and second client remained alive for ${HOLD_SEC}s after first disconnect"
