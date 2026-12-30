//! 终端启动与单条待关联进程的所有权管理。

use std::{
    io::{self, Write},
    path::Path,
    process::{Child, Command},
    thread,
    time::{Duration, Instant},
};

/// `Alt+Shift+Enter` 期望新窗口进入指定槽位的最长等待窗口期。
const PENDING_SPAWN_TTL: Duration = Duration::from_secs(5);

pub(super) fn spawn_terminal(command: &str, socket_name: &str) -> Option<(u32, Child)> {
    spawn_terminal_with_diagnostics(command, socket_name, io::stdout(), io::stderr())
}

/// 诊断写失败不能中断 Child 的移交，也不能阻止调用方在启动失败后清理旧记录。
fn spawn_terminal_with_diagnostics(
    command: &str,
    socket_name: &str,
    mut stdout: impl Write,
    mut stderr: impl Write,
) -> Option<(u32, Child)> {
    let cmd = command.trim();
    if cmd.is_empty() {
        let _ = writeln!(stderr, "[Sky Mirror] terminal_command 为空，跳过启动客户端");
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
            let _ = writeln!(
                stdout,
                "[Sky Mirror] 已启动客户端 `{cmd}` (pid={pid}) -> WAYLAND_DISPLAY={}",
                socket_name
            );
            Some((pid, child))
        }
        Err(err) => {
            let _ = writeln!(stderr, "[Sky Mirror] 启动客户端 `{cmd}` 失败: {err}");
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

    /// 只关闭测试管道的读端，记录诊断本次写入的真实错误，不替换进程标准流。
    struct ClosedPipe {
        writer: io::PipeWriter,
        error: Option<io::ErrorKind>,
    }

    impl ClosedPipe {
        fn new() -> Self {
            let (reader, writer) = io::pipe().unwrap();
            drop(reader);
            Self {
                writer,
                error: None,
            }
        }
    }

    impl Write for ClosedPipe {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let result = self.writer.write(bytes);
            self.error = result.as_ref().err().map(io::Error::kind);
            result
        }

        fn flush(&mut self) -> io::Result<()> {
            self.writer.flush()
        }
    }

    /// 沿用启动后再替换旧项的顺序。先收回所有自有 Child，再断言 PID 与槽位。
    fn attempt(command: &str, stdout: impl Write, stderr: impl Write) -> Option<u32> {
        let old = Command::new("/bin/sleep").arg("1").spawn().unwrap();
        let old_pid = old.id();
        let mut pending = Some(PendingSpawn {
            slot: Some(1),
            pid: old_pid,
            child: Some(old),
            created_at: Instant::now(),
        });
        let spawned = spawn_terminal_with_diagnostics(command, "td-socket", stdout, stderr);
        let pid = spawned.as_ref().map(|(pid, _)| *pid);
        apply_spawn_attempt(
            &mut pending,
            Some(2),
            spawned.map(|(pid, child)| (pid, Some(child))),
            Instant::now(),
        );
        let entry = pending
            .as_ref()
            .map(|p| (p.pid, p.child.as_ref().map(Child::id), p.slot));
        cleanup_pending_spawn(&mut pending);

        assert_eq!(entry, pid.map(|id| (id, Some(id), Some(2))));
        for owned_pid in [Some(old_pid), pid].into_iter().flatten() {
            let path = format!("/proc/{owned_pid}");
            assert!(!Path::new(&path).try_exists().unwrap(), "{path} 仍存在");
        }
        pid
    }

    /// 成功日志仍走 stdout，断管时也应交出真实句柄并完成待关联登记。
    #[test]
    fn broken_stdout_preserves_spawned_child() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let pid = attempt("  /bin/true  ", &mut stdout, &mut stderr).unwrap();
        assert_eq!(
            stdout,
            format!(
                "[Sky Mirror] 已启动客户端 `/bin/true` (pid={pid}) -> WAYLAND_DISPLAY=td-socket\n"
            )
            .as_bytes()
        );
        assert!(stderr.is_empty());

        let mut closed = ClosedPipe::new();
        assert!(attempt("/bin/true", &mut closed, &mut stderr).is_some());
        assert_eq!(closed.error, Some(io::ErrorKind::BrokenPipe));
        assert!(stderr.is_empty());
    }

    /// 目录不能作为程序执行。空命令仅验证函数边界，两者都不得保留旧项。
    #[test]
    fn broken_stderr_preserves_failed_and_empty_attempts() {
        // Linux 对执行目录返回 EACCES，按当前系统语言生成同一错误的显示文本。
        let denied = io::Error::from_raw_os_error(13);
        let failure = format!("[Sky Mirror] 启动客户端 `/` 失败: {denied}\n");
        for (command, expected) in [
            (" / ", failure.as_str()),
            (
                "  \t",
                "[Sky Mirror] terminal_command 为空，跳过启动客户端\n",
            ),
        ] {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            assert!(attempt(command, &mut stdout, &mut stderr).is_none());
            assert_eq!(stderr, expected.as_bytes());
            assert!(stdout.is_empty());

            let mut closed = ClosedPipe::new();
            assert!(attempt(command, &mut stdout, &mut closed).is_none());
            assert_eq!(closed.error, Some(io::ErrorKind::BrokenPipe));
            assert!(stdout.is_empty());
        }
    }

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

    #[test]
    fn admission_pending_slot_includes_deadline_and_consumes_a_match_only_once() {
        let now = Instant::now();
        for (age, expected) in [
            (PENDING_SPAWN_TTL - Duration::from_nanos(1), Some(2)),
            (PENDING_SPAWN_TTL, Some(2)),
            (PENDING_SPAWN_TTL + Duration::from_nanos(1), None),
        ] {
            let mut pending = None;
            apply_spawn_attempt(&mut pending, Some(2), Some((42, None)), now);
            assert_eq!(
                resolve_pending_spawn_slot(&mut pending, Some(42), now + age),
                expected
            );
            assert!(pending.is_none());
            assert_eq!(
                resolve_pending_spawn_slot(&mut pending, Some(42), now + age),
                None
            );
        }
        let mut pending = None;
        apply_spawn_attempt(&mut pending, None, Some((42, None)), now);
        for pid in [None, Some(41), Some(42)] {
            assert_eq!(resolve_pending_spawn_slot(&mut pending, pid, now), None);
            assert_eq!(pending.is_some(), pid != Some(42));
        }
    }
}
