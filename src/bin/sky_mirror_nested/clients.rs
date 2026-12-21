//! 直接会话启动的客户端。进程寿命独立于窗口和槽位，关闭窗口与断开
//! Wayland 连接由会话循环负责，这里只回收自己成功 spawn 的直接子进程。

use std::{
    io,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const SLOT_TTL: Duration = Duration::from_secs(5);
const CLOSE_GRACE: Duration = Duration::from_millis(250);
const SHUTDOWN_BUDGET: Duration = Duration::from_secs(1);

struct SessionChild {
    child: Child,
    /// 首个匹配此子进程 PID 的 toplevel 可认领槽位。到期只撤销意图。
    slot: Option<(u8, Instant)>,
}

/// 直接会话唯一的子进程 owner。不得通过进程名、进程组或客户端提供的 PID 发信号。
#[derive(Default)]
pub(super) struct SessionClients {
    children: Vec<SessionChild>,
}

impl SessionClients {
    /// 沿用配置中的空白分词规则，不经过 shell 展开。重复启动保留之前的每个客户端。
    pub(super) fn start_terminal(
        &mut self,
        command: &str,
        socket: &str,
        slot: Option<u8>,
    ) -> io::Result<()> {
        self.spawn(client_command(command, socket)?, slot)
    }

    /// Thunar 可将请求转交给其他实例。只跟踪本次启动得到的 Child，不接管转交目标。
    pub(super) fn start_files(&mut self, socket: &str) -> io::Result<()> {
        self.spawn(client_command("thunar", socket)?, None)
    }

    fn spawn(&mut self, mut command: Command, slot: Option<u8>) -> io::Result<()> {
        self.reap();
        let child = command.spawn()?;
        self.children.push(SessionChild {
            child,
            slot: slot.map(|index| (index, Instant::now() + SLOT_TTL)),
        });
        Ok(())
    }

    /// 只用 Wayland peer credentials 的 PID 匹配。一次命中只消费意图，不移交 Child。
    pub(super) fn take_slot(&mut self, pid: Option<u32>) -> Option<u8> {
        let pid = pid?;
        self.reap();
        let entry = self
            .children
            .iter_mut()
            .find(|entry| entry.child.id() == pid)?;
        entry.slot.take().map(|(slot, _)| slot)
    }

    /// 主循环非阻塞回收，包含从未创建窗口和已转交请求的进程。
    pub(super) fn reap(&mut self) {
        self.reap_at(Instant::now());
    }

    fn reap_at(&mut self, now: Instant) {
        self.children.retain_mut(|entry| {
            if entry.slot.is_some_and(|(_, deadline)| now >= deadline) {
                entry.slot = None;
            }
            match entry.child.try_wait() {
                Ok(Some(_)) => false,
                Ok(None) => true,
                Err(_) => {
                    // 无法确认进程状态时不再允许按 PID 认领，保留句柄留待下次 reap。
                    entry.slot = None;
                    true
                }
            }
        });
    }

    /// 所有子进程共享一个截止时间，避免每多开一个终端，退出就额外等待一次。
    fn drain_until(&mut self, deadline: Instant) {
        while !self.children.is_empty() {
            self.reap();
            let remaining = deadline.saturating_duration_since(Instant::now());
            if self.children.is_empty() || remaining.is_zero() {
                break;
            }
            thread::sleep(remaining.min(Duration::from_millis(10)));
        }
    }

    /// 在会话循环发送关闭请求后调用。先允许客户端自行退出，再只终止仍存活的自有 Child。
    pub(super) fn shutdown(&mut self) {
        let start = Instant::now();
        self.drain_until(start + CLOSE_GRACE);
        for entry in &mut self.children {
            if matches!(entry.child.try_wait(), Ok(None)) {
                // kill 与自然退出可能竞争。以下一轮 try_wait 判定是否已回收。
                let _ = entry.child.kill();
            }
        }
        self.drain_until(start + SHUTDOWN_BUDGET);
        if !self.children.is_empty() {
            // 极端情况下内核可能延迟交付退出状态。交给单个后台 waiter，
            // 不阻塞返回登录器，也不为每个已匹配的窗口常驻一条线程。
            let remaining = std::mem::take(&mut self.children);
            eprintln!(
                "[Sky Mirror] {} 个子进程尚未确认退出，转入后台回收",
                remaining.len()
            );
            if let Err(error) =
                thread::Builder::new()
                    .name("client-reaper".into())
                    .spawn(move || {
                        for mut entry in remaining {
                            let _ = entry.child.wait();
                        }
                    })
            {
                eprintln!("[Sky Mirror] 无法启动后台回收线程：{}", error.kind());
            }
        }
    }
}

impl Drop for SessionClients {
    fn drop(&mut self) {
        // 覆盖会话初始化或运行中途报错的提前返回。显式 shutdown 后集合为空。
        self.shutdown();
    }
}

/// 仅构造子进程的环境。保留当前用户会话的运行目录和 D-Bus，清除旧显示与激活信息。
fn client_command(command: &str, socket: &str) -> io::Result<Command> {
    let mut parts = command.split_whitespace();
    let executable = parts
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "客户端命令为空"))?;
    if socket.trim().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Wayland 套接字名称为空",
        ));
    }
    let mut child = Command::new(executable);
    child
        .args(parts)
        .env("WAYLAND_DISPLAY", socket)
        .env("XDG_SESSION_TYPE", "wayland")
        .env("GDK_BACKEND", "wayland")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for key in [
        "WAYLAND_SOCKET",
        "DISPLAY",
        "XAUTHORITY",
        "XDG_ACTIVATION_TOKEN",
        "DESKTOP_STARTUP_ID",
        "GIO_LAUNCHED_DESKTOP_FILE",
        "GIO_LAUNCHED_DESKTOP_FILE_PID",
        "DBUS_STARTER_ADDRESS",
        "DBUS_STARTER_BUS_TYPE",
    ] {
        child.env_remove(key);
    }
    Ok(child)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        collections::BTreeMap,
        ffi::OsStr,
        io::Read,
        os::{fd::OwnedFd, unix::net::UnixStream},
    };

    #[test]
    fn arguments_stay_literal_and_only_the_child_uses_the_new_socket() {
        // 直接检查 Command 的环境差量，不改全局环境，不启动指定的图形应用。
        let command = client_command("foot --title $HOME ; echo literal", "wayland-test").unwrap();
        assert_eq!(command.get_program(), "foot");
        assert!(
            command
                .get_args()
                .eq(["--title", "$HOME", ";", "echo", "literal"])
        );
        let changes: BTreeMap<_, _> = command.get_envs().collect();
        for (key, value) in [
            ("WAYLAND_DISPLAY", "wayland-test"),
            ("XDG_SESSION_TYPE", "wayland"),
            ("GDK_BACKEND", "wayland"),
        ] {
            assert_eq!(changes.get(OsStr::new(key)), Some(&Some(OsStr::new(value))));
        }
        for key in [
            "WAYLAND_SOCKET",
            "DISPLAY",
            "XAUTHORITY",
            "XDG_ACTIVATION_TOKEN",
            "DESKTOP_STARTUP_ID",
        ] {
            assert_eq!(changes.get(OsStr::new(key)), Some(&None));
        }
        assert!(client_command("  ", "wayland-test").is_err());
        assert!(client_command("foot", "").is_err());
    }

    #[test]
    fn first_launch_still_matches_after_a_second_launch() -> io::Result<()> {
        // 两个真实短期子进程按反序映射，失败的第三次启动也不能清理前两次。
        let mut owner = SessionClients::default();
        owner.start_terminal("sleep 10", "wayland-test", Some(1))?;
        let first = owner.children[0].child.id();
        owner.start_terminal("sleep 10", "wayland-test", Some(2))?;
        let second = owner.children[1].child.id();
        // NUL 使 spawn 在内核执行新程序前确定失败，不依赖某个命令是否安装。
        let failure = owner
            .start_terminal("invalid\0program", "wayland-test", Some(0))
            .unwrap_err();
        assert_eq!(failure.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(owner.take_slot(None), None);
        assert_eq!(owner.take_slot(Some(0)), None);
        assert_eq!(owner.take_slot(Some(second)), Some(2));
        assert_eq!(owner.take_slot(Some(first)), Some(1));
        assert_eq!(owner.take_slot(Some(first)), None);
        assert_eq!(owner.children.len(), 2);
        owner.shutdown();
        owner.shutdown();
        assert!(owner.children.is_empty());
        Ok(())
    }

    #[test]
    fn slot_expiry_keeps_a_live_child_owned() -> io::Result<()> {
        // 直接推进逻辑时钟至五秒边界，不实际等待五秒。Drop 后用匿名 socket 的 EOF
        // 核对进程已退出，不依赖扫描系统进程或向裸 PID 发信号。
        let (mut reader, writer) = UnixStream::pair()?;
        reader.set_read_timeout(Some(Duration::from_secs(2)))?;
        let mut command = client_command("sleep 10", "wayland-test")?;
        command.stdout(OwnedFd::from(writer));
        let mut owner = SessionClients::default();
        owner.spawn(command, Some(1))?;
        let pid = owner.children[0].child.id();
        let deadline = owner.children[0].slot.unwrap().1;
        owner.reap_at(deadline);
        assert_eq!(owner.take_slot(Some(pid)), None);
        assert!(owner.children[0].child.try_wait()?.is_none());
        drop(owner);
        assert_eq!(reader.read(&mut [0])?, 0);
        Ok(())
    }

    #[test]
    fn handing_off_a_request_never_targets_another_owners_process() -> io::Result<()> {
        // true 只模拟转交方已退出，不声称完成真实 Thunar 或 D-Bus 验收。
        let mut other = SessionClients::default();
        other.start_terminal("sleep 10", "wayland-test", None)?;
        let mut owner = SessionClients::default();
        owner.spawn(client_command("true", "wayland-test")?, None)?;
        owner.children[0].child.wait()?;
        owner.reap();
        assert!(owner.children.is_empty());
        owner.shutdown();
        assert!(other.children[0].child.try_wait()?.is_none());
        Ok(())
    }
}
