//! 终端启动与单条待关联进程的所有权管理。

use std::{
    path::Path,
    process::{Child, Command},
    thread,
    time::{Duration, Instant},
};

/// `Alt+Shift+Enter` 期望新窗口进入指定槽位的最长等待窗口期。
const PENDING_SPAWN_TTL: Duration = Duration::from_secs(5);

pub(super) fn spawn_terminal(command: &str, socket_name: &str) -> Option<(u32, Child)> {
    let cmd = command.trim();
    if cmd.is_empty() {
        eprintln!("[Sky Mirror] terminal_command 为空，跳过启动客户端");
        return None;
    }
    let mut parts = cmd.split_whitespace();
    let bin = parts.next()?;
    let args: Vec<&str> = parts.collect();
    let mut command = Command::new(bin);
    command
        .args(args)
        .env("WAYLAND_DISPLAY", socket_name)
        .env_remove("WAYLAND_SOCKET");
    let display = Path::new(socket_name);
    if display.is_absolute()
        && let Some(parent) = display.parent()
    {
        command.env("XDG_RUNTIME_DIR", parent);
    }
    match command.spawn() {
        Ok(child) => {
            let pid = child.id();
            println!(
                "[Sky Mirror] 已启动客户端 `{cmd}` (pid={pid}) -> WAYLAND_DISPLAY={}",
                socket_name
            );
            Some((pid, child))
        }
        Err(err) => {
            eprintln!("[Sky Mirror] 启动客户端 `{cmd}` 失败: {err}");
            None
        }
    }
}

pub(super) struct PendingSpawn {
    slot: Option<u8>,
    pid: u32,
    child: Option<Child>,
    created_at: Instant,
}

impl PendingSpawn {
    pub(super) fn remaining(&self) -> Duration {
        PENDING_SPAWN_TTL.saturating_sub(self.created_at.elapsed())
    }
}

/// 释放 pending 记录前必须终止并 reap 仍在运行的子进程，避免遗留孤儿客户端。
pub(super) fn cleanup_pending_spawn(pending: &mut Option<PendingSpawn>) {
    let Some(mut entry) = pending.take() else {
        return;
    };
    let Some(mut child) = entry.child.take() else {
        return;
    };
    if matches!(child.try_wait(), Ok(None)) {
        let _ = child.kill();
    }
    let _ = child.wait();
}

/// 将已匹配 toplevel 的子进程交给后台 wait，避免 Drop Child 造成未 reap 的僵尸。
fn reap_spawn_child(child: Option<Child>) {
    let Some(mut child) = child else {
        return;
    };
    thread::spawn(move || {
        let _ = child.wait();
    });
}

/// 启动尝试完成后先回收旧记录。生产调用必须将同一次启动的 PID 和 Child 一起传入。
/// 即使未指定槽位也要登记；仅单元测试可传入不带句柄的模拟 PID。
pub(super) fn apply_spawn_attempt(
    pending: &mut Option<PendingSpawn>,
    requested_slot: Option<u8>,
    spawn_result: Option<(u32, Option<Child>)>,
    now: Instant,
) {
    cleanup_pending_spawn(pending);
    if let Some((pid, child)) = spawn_result {
        *pending = Some(PendingSpawn {
            slot: requested_slot,
            pid,
            child,
            created_at: now,
        });
    }
}

/// 清理已超时或子进程已退出但未创建 toplevel 的待分配槽位记录。
pub(super) fn prune_pending_spawn(pending: &mut Option<PendingSpawn>, now: Instant) {
    let Some(entry) = pending.as_mut() else {
        return;
    };
    let expired = now.saturating_duration_since(entry.created_at) > PENDING_SPAWN_TTL;
    let exited = entry
        .child
        .as_mut()
        .is_some_and(|child| matches!(child.try_wait(), Ok(Some(_))));
    if expired || exited {
        cleanup_pending_spawn(pending);
    }
}

/// 匹配成功时消费整个 pending 条目，并把仍存活的子进程交给后台 wait/reap。
pub(super) fn resolve_pending_spawn_slot(
    pending: &mut Option<PendingSpawn>,
    client_pid: Option<u32>,
    now: Instant,
) -> Option<u8> {
    prune_pending_spawn(pending, now);
    let expected_pid = pending.as_ref()?.pid;
    if client_pid != Some(expected_pid) {
        return None;
    }
    // 凭据 PID 只用于比较。即使没有槽提示，匹配后也只移交等待，不再终止该进程。
    let entry = pending.take()?;
    reap_spawn_child(entry.child);
    entry.slot
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_spawn_clears_on_failure_exit_timeout_and_isolates_unrelated_clients() {
        let now = Instant::now();
        let mut pending: Option<PendingSpawn> = None;

        // Seed a valid pending spawn first.
        apply_spawn_attempt(&mut pending, Some(2), Some((4242, None)), now);
        assert!(pending.is_some());

        // Failed or empty spawn must clear previous pending slot!
        apply_spawn_attempt(&mut pending, Some(1), None, now + Duration::from_millis(10));
        assert!(pending.is_none());

        // Seed again for client PID isolation & timeout tests.
        apply_spawn_attempt(&mut pending, Some(3), Some((5001, None)), now);
        // Different client PID must not consume slot 3.
        assert_eq!(
            resolve_pending_spawn_slot(&mut pending, Some(9999), now + Duration::from_millis(50)),
            None
        );
        assert!(pending.is_some());

        // Missing client PID (None) must NOT consume slot 3 and must preserve pending.
        assert_eq!(
            resolve_pending_spawn_slot(&mut pending, None, now + Duration::from_millis(55)),
            None
        );
        assert!(pending.is_some());

        // Matching client PID consumes slot 3.
        assert_eq!(
            resolve_pending_spawn_slot(&mut pending, Some(5001), now + Duration::from_millis(60)),
            Some(3)
        );
        assert!(pending.is_none());

        // Expired pending spawn must be cleared and not move any window.
        apply_spawn_attempt(&mut pending, Some(1), Some((5002, None)), now);
        assert_eq!(
            resolve_pending_spawn_slot(&mut pending, Some(5002), now + Duration::from_secs(10)),
            None
        );
        assert!(pending.is_none());

        // Spawned child that already exited without opening a toplevel clears pending.
        let mut exited_child = Command::new("true").spawn().expect("spawn true");
        let _ = exited_child.wait();
        let exited_pid = exited_child.id();
        apply_spawn_attempt(
            &mut pending,
            Some(2),
            Some((exited_pid, Some(exited_child))),
            now,
        );
        assert_eq!(
            resolve_pending_spawn_slot(
                &mut pending,
                Some(exited_pid),
                now + Duration::from_millis(20),
            ),
            None
        );
        assert!(pending.is_none());
    }

    #[test]
    fn pending_spawn_cleanup_kills_and_reaps_unmatched_child() {
        let child = Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("sleep child must start");
        let pid = child.id();
        let mut pending = Some(PendingSpawn {
            slot: Some(0),
            pid,
            child: Some(child),
            created_at: Instant::now(),
        });

        cleanup_pending_spawn(&mut pending);

        assert!(pending.is_none());
        let status = Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stderr(std::process::Stdio::null())
            .status()
            .expect("kill -0 must run");
        assert!(!status.success(), "pending child {pid} must be reaped");
    }
}
