//! 只负责由合成器显式启动一个前台输入法和回收其直接子进程。
//! 可信能力是专用连接。服务端点交给主循环后，只有主循环可以登记或断开对应的
//! Wayland Client，撤销授权及清理协议对象。子进程身份不用于判定协议权限。
//!
//! 独立登录可选择固定前台程序。自定义参数仍需受信任的绝对路径包装程序，
//! 由它直接 exec 前台服务，不得将专用 fd 转交给其他应用。只回收直接子进程。

use super::ime::StartPolicy;
use smithay::reexports::rustix::{
    io::{Errno, FdFlags, fcntl_dupfd_cloexec, fcntl_setfd},
    process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal},
};
use std::{
    env,
    ffi::OsString,
    io,
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::{net::UnixStream, process::CommandExt},
    },
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

const CONFIG: &str = "SKY_MIRROR_INPUT_METHOD";
const GRACE: Duration = Duration::from_millis(100);
const BUDGET: Duration = Duration::from_millis(350);

#[cfg(feature = "smithay-session")]
mod profile;
#[cfg(all(test, feature = "smithay-session"))]
mod profile_tests;

/// 唯一持有直接子进程的 owner。只有转入超时回收时才移交 Child。
pub(super) struct ImeLauncher {
    child: Option<Child>,
    pidfd: Option<OwnedFd>,
}

impl ImeLauncher {
    /// 仅独立会话传入配置目录。已有环境路径优先，配置失败不会再尝试另一个服务。
    pub(super) fn start(
        directory: Option<&Path>,
    ) -> io::Result<Option<(Self, UnixStream, StartPolicy)>> {
        Self::configured(env::var_os(CONFIG), directory)
    }

    fn configured(
        value: Option<OsString>,
        directory: Option<&Path>,
    ) -> io::Result<Option<(Self, UnixStream, StartPolicy)>> {
        let Some((command, policy)) = Self::command(value, directory)? else {
            return Ok(None);
        };
        let (owner, stream) = Self::launch(command)?;
        Ok(Some((owner, stream, policy)))
    }

    fn command(
        value: Option<OsString>,
        _directory: Option<&Path>,
    ) -> io::Result<Option<(Command, StartPolicy)>> {
        let Some(program) = value else {
            #[cfg(feature = "smithay-session")]
            if let Some(directory) = _directory {
                return profile::select(directory);
            }
            return Ok(None);
        };
        if !Path::new(&program).is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "输入法必须配置单个绝对可执行文件路径",
            ));
        }
        // 保留整个原生路径，不使用 shell、PATH 搜索、空白分词或变量展开。
        Ok(Some((Command::new(program), StartPolicy::Direct)))
    }

    fn launch(mut command: Command) -> io::Result<(Self, UnixStream)> {
        let (server, client) = UnixStream::pair()?;
        // 即使启动时标准流已关闭，也要让专线避开 0、1、2。父进程中的所有副本
        // 始终带 CLOEXEC，其他线程同时启动普通客户端也无法继承专线。
        let socket = fcntl_dupfd_cloexec(&client, 3)?;
        drop(client);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .env_remove(CONFIG)
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DISPLAY")
            .env_remove("XAUTHORITY")
            .env_remove("XDG_ACTIVATION_TOKEN")
            .env_remove("DESKTOP_STARTUP_ID")
            .env("XDG_SESSION_TYPE", "wayland")
            .env("WAYLAND_SOCKET", socket.as_raw_fd().to_string());

        // SAFETY: fork 后只操作子进程独立的 fd 表，不能分配、加锁或改全局环境。
        // CLOEXEC 保留 Rust 的 exec 错误通道，直到 exec 成功。内核不支持或拒绝
        // close_range 时直接报告启动失败，不能退回到继承未知 fd 的路径。
        unsafe {
            command.pre_exec(move || {
                if libc::syscall(
                    libc::SYS_close_range,
                    3_u32,
                    u32::MAX,
                    libc::CLOSE_RANGE_CLOEXEC,
                ) < 0
                {
                    return Err(io::Error::last_os_error());
                }
                fcntl_setfd(&socket, FdFlags::empty()).map_err(Into::into)
            });
        }
        let child = command.spawn()?;
        drop(command); // 立即释放父端闭包持有的客户端 fd，保证服务退出时能观察到 EOF。
        let pid = Pid::from_child(&child);
        let mut owner = Self {
            child: Some(child),
            pidfd: None,
        };
        // PID 仅从本次成功 spawn 的独占句柄取得。打开失败时由 Drop 补偿，
        // 不向主循环返回没有稳定进程引用的服务。
        owner.pidfd = Some(pidfd_open(pid, PidfdFlags::empty())?);
        Ok((owner, server))
    }

    /// 事件循环非阻塞检查。进程退出不等价于 Client 已经断开，调用方仍须撤权。
    pub(super) fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        match &mut self.child {
            Some(child) => child.try_wait(),
            None => Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "输入法已转入后台回收",
            )),
        }
    }

    /// 调用方应先撤销相应 Client。先请求退出，再限时强制终止，只处理自己的直接子进程。
    pub(super) fn shutdown(&mut self) -> io::Result<()> {
        let Some(child) = &mut self.child else {
            return Ok(());
        };
        if child.try_wait()?.is_some() {
            return Ok(());
        }
        let start = Instant::now();
        if let Some(fd) = &self.pidfd {
            signal(fd, Signal::TERM)?;
            if wait_until(child, start + GRACE)?.is_some() {
                return Ok(());
            }
            signal(fd, Signal::KILL)?;
        } else {
            // 仅在刚 spawn 后 pidfd_open 失败的回滚路径。句柄尚未对外移交，
            // 上方 try_wait 已确认未回收；无其它 waiter，内核不会复用这个子进程号。
            child.kill()?;
        }
        if wait_until(child, start + BUDGET)?.is_none() {
            // 内核可能延迟交付退出状态。后台线程只等待同一个 Child，绝不再次发信号。
            let mut pending = self.child.take().expect("仍由启动器持有的子进程");
            thread::Builder::new()
                .name("ime-reaper".into())
                .spawn(move || {
                    let _ = pending.wait();
                })?;
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "输入法退出超时，已转入后台回收",
            ));
        }
        Ok(())
    }
}

impl Drop for ImeLauncher {
    fn drop(&mut self) {
        // 覆盖插入 Wayland 客户端失败、初始化中止和主循环提前返回。
        if let Err(error) = self.shutdown() {
            eprintln!("[Sky Mirror] 输入法回收失败：{error}");
        }
    }
}

fn signal(fd: &OwnedFd, sig: Signal) -> io::Result<()> {
    match pidfd_send_signal(fd, sig) {
        // 自行退出可能与本次信号竞争。仍由 try_wait 检查真实退出状态。
        Ok(()) | Err(Errno::SRCH) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn wait_until(child: &mut Child, deadline: Instant) -> io::Result<Option<ExitStatus>> {
    loop {
        let status = child.try_wait()?;
        let left = deadline.saturating_duration_since(Instant::now());
        if status.is_some() || left.is_zero() {
            return Ok(status);
        }
        thread::sleep(left.min(Duration::from_millis(5)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::reexports::rustix::io::fcntl_getfd;
    use std::{
        ffi::OsStr,
        io::{Read, Write},
        os::fd::{FromRawFd, RawFd},
    };

    const TEST_TIMEOUT: Duration = Duration::from_secs(5);

    #[test]
    fn unset_is_disabled_and_the_entire_value_is_one_absolute_path() {
        // 缺省不启动。拒绝 PATH、空白命令和相对路径，不能擅自拆分参数。
        assert!(ImeLauncher::configured(None, None).unwrap().is_none());
        for value in ["", "ibus", "./panel", " env panel", "~/panel"] {
            let result = ImeLauncher::configured(Some(value.into()), None);
            assert_eq!(result.err().unwrap().kind(), io::ErrorKind::InvalidInput);
        }
        // 路径含空格必须整体查找。若退化为 shell 或空白分词，这里会执行 true。
        for path in ["/usr/bin/true ignored", "/usr/bin/true; true", "/dev/null"] {
            assert!(ImeLauncher::configured(Some(path.into()), None).is_err());
        }
    }

    #[test]
    fn exec_isolates_fds_and_drop_reaps_only_the_service() {
        const HELPER: &str = "SKY_MIRROR_IME_EXEC_TEST";
        if env::var_os(HELPER).as_deref() == Some(OsStr::new("child")) {
            // 子进程使用完整的 exec 路径。没有真实传来的服务端点就不能回执。
            for key in [CONFIG, "DISPLAY", "WAYLAND_DISPLAY", "XAUTHORITY"] {
                assert!(env::var_os(key).is_none());
            }
            let fd: RawFd = env::var("WAYLAND_SOCKET").unwrap().parse().unwrap();
            assert!(fd >= 3);
            // SAFETY: 测试的唯一子进程接管 launcher 为本次 exec 留下的专用端点。
            let mut socket = unsafe { UnixStream::from_raw_fd(fd) };
            socket.set_read_timeout(Some(TEST_TIMEOUT)).unwrap();
            socket.write_all(b"ready").unwrap();
            // 父端持有服务端点直到 Drop，若收到数据或 EOF，视为测试夹具意外退出。
            let mut byte = [0];
            let _ = socket.read(&mut byte);
            panic!("输入法测试服务应由所有者终止");
        }

        let original = env::var_os("WAYLAND_SOCKET");
        let (mut witness, decoy) = UnixStream::pair().unwrap();
        witness.set_read_timeout(Some(TEST_TIMEOUT)).unwrap();
        let mut cmd = Command::new(env::current_exe().unwrap());
        let module = module_path!().split_once("::").unwrap().1;
        cmd.arg("--exact")
            .arg(format!(
                "{module}::exec_isolates_fds_and_drop_reaps_only_the_service"
            ))
            .env(HELPER, "child")
            .env(CONFIG, "/must/not/recurse")
            .env("DISPLAY", ":993")
            .env("WAYLAND_DISPLAY", "must-not-connect")
            .env("WAYLAND_SOCKET", "invalid")
            .env("XAUTHORITY", "must-not-use");
        // SAFETY: 模拟宿主传入可继承的额外 fd，仅改变 fork 子进程的独立描述符表。
        unsafe {
            cmd.pre_exec(move || fcntl_setfd(&decoy, FdFlags::empty()).map_err(Into::into));
        }
        let (mut owner, mut server) = ImeLauncher::launch(cmd).unwrap();
        server.set_read_timeout(Some(TEST_TIMEOUT)).unwrap();
        let mut reply = [0; 5];
        server.read_exact(&mut reply).unwrap();
        assert_eq!(&reply, b"ready");
        assert!(owner.try_wait().unwrap().is_none());
        assert_eq!(env::var_os("WAYLAND_SOCKET"), original);
        assert!(fcntl_getfd(&server).unwrap().contains(FdFlags::CLOEXEC));
        // 若诱饵 fd 泄露到仍在运行的测试服务，见证端不会收到 EOF。
        assert_eq!(witness.read(&mut [0]).unwrap(), 0);
        assert!(owner.try_wait().unwrap().is_none());
        drop(owner);
        assert_eq!(server.read(&mut [0]).unwrap(), 0);
    }

    #[test]
    fn spontaneous_exit_is_reported_and_shutdown_is_idempotent() {
        // 让直接子进程自行非零退出。回收之后保留原状态，不再对原 PID 发信号。
        let (mut owner, mut server, _) =
            ImeLauncher::configured(Some("/usr/bin/false".into()), None)
                .unwrap()
                .unwrap();
        server.set_read_timeout(Some(TEST_TIMEOUT)).unwrap();
        assert_eq!(server.read(&mut [0]).unwrap(), 0);
        let status = wait_until(owner.child.as_mut().unwrap(), Instant::now() + TEST_TIMEOUT)
            .unwrap()
            .unwrap();
        assert!(!status.success());
        assert_eq!(owner.try_wait().unwrap(), Some(status));
        owner.shutdown().unwrap();
        owner.shutdown().unwrap();
        assert_eq!(owner.try_wait().unwrap(), Some(status));
    }
}
