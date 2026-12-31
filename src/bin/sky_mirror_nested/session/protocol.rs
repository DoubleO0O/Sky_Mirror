//! 使用真实私有监听和原 Display 的受控协议测试，不读取或恢复会话。

use super::{
    run_session,
    tests::{descriptors, isolated_case},
};
use crate::linux_nested::runtime_socket::with_private_test_dir;
use std::{
    env,
    os::fd::{AsFd, AsRawFd},
    path::PathBuf,
};

fn isolated(test: &str) -> bool {
    if env::var("SM_TEST_SESSION_ACQUIRE").as_deref() == Ok("protocol") {
        return false;
    }
    with_private_test_dir(|root| {
        isolated_case(
            root,
            Some(root),
            "protocol",
            &format!("linux_nested::session::protocol::{test}"),
        );
    });
    true
}

#[test]
fn only_success_transfers_the_original_resources() {
    if isolated("only_success_transfers_the_original_resources") {
        return;
    }
    let dir = PathBuf::from(env::var_os("XDG_RUNTIME_DIR").unwrap());
    let before = descriptors();
    let mut calls = 0;
    let failure = run_session(
        |_, _| {
            calls += 1;
            Err("acquisition refused".into())
        },
        |(), _, _| panic!("拒绝取权后进入服务分支"),
    )
    .unwrap_err();
    assert_eq!(failure.to_string(), "acquisition refused");
    assert_eq!(calls, 1);
    assert_eq!(descriptors(), before);

    let mut served = 0;
    run_session(
        |display, bound| {
            calls += 1;
            Ok((
                display.as_fd().as_raw_fd(),
                bound.listener.as_fd().as_raw_fd(),
            ))
        },
        |ticket, display, bound| {
            served += 1;
            assert_eq!(
                ticket,
                (
                    display.as_fd().as_raw_fd(),
                    bound.listener.as_fd().as_raw_fd()
                )
            );
            assert_eq!(bound.name, "sky-mirror-1");
            assert!(dir.join(&bound.name).exists());
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(calls, 2);
    assert_eq!(served, 1, "取权成功后未交付原监听与 Display");
    assert_eq!(descriptors(), before);
}

mod peer;
mod pool_fd;
mod windows;

use super::{BoundSocket, Display, NestedCompositor, StartResult};
use crate::linux_nested::{
    EventLoop, Generic, Interest, OutputSize, PollMode, PostAction, SkyMirrorConfig, WlClientId,
    accept_clients, dispatch_wayland,
};
use peer::Peer;
use smithay::reexports::{calloop, rustix, wayland_server::backend::WeakHandle};
use std::{
    fs, io,
    os::fd::BorrowedFd,
    path::Path,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, PartialEq)]
enum Case {
    Disconnect,
    Windows,
    Exit,
    RegisterError,
    DispatchError,
}

struct LoopData {
    state: NestedCompositor,
    dispatched: bool,
    display_calls: usize,
}

// 测试第二源保有原 Display，但向 poll 暴露普通文件。Linux epoll 的注册应实际失败。
struct Unpollable {
    _display: Display<NestedCompositor>,
    file: fs::File,
}

impl AsFd for Unpollable {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.file.as_fd()
    }
}

// 两种第二源共用同一注册与失败路径。先退循环和已注册监听，再退未接入的源，
// 只把原错误传回调用者，不能让 InsertError 带着 Display 离开作用域。
fn register_second<S: AsFd + 'static>(
    events: EventLoop<'static, LoopData>,
    source: S,
    mut dispatch: impl FnMut(
        &mut calloop::generic::NoIoDrop<S>,
        &mut LoopData,
    ) -> io::Result<PostAction>
    + 'static,
) -> calloop::Result<EventLoop<'static, LoopData>> {
    let handle = events.handle();
    let registration = handle.insert_source(
        Generic::new(source, Interest::READ, PollMode::Level),
        move |_, source, data| dispatch(source, data),
    );
    drop(handle);
    if let Err(failure) = registration {
        drop(events);
        drop(failure.inserted);
        return Err(failure.error);
    }
    Ok(events)
}

// 以取权时取得的后端弱引用查表，既能识别错用另一 Display，也不延长连接寿命。
struct Grant<'a> {
    backend: WeakHandle,
    listener: i32,
    display: i32,
    releases: &'a std::cell::Cell<u8>,
}

impl Drop for Grant<'_> {
    fn drop(&mut self) {
        self.releases.set(self.releases.get() + 1);
    }
}

// events 最先析构。源回调不持有 LoopHandle，避免延长监听和 Display 的生命周期。
struct SessionLoop {
    original: WeakHandle,
    events: EventLoop<'static, LoopData>,
    data: LoopData,
    limit: Instant,
    // 只保留测试图池的值身份，随 serve 返回，不延长服务端资源寿命。
    pools: Vec<pool_fd::Pool>,
}

impl SessionLoop {
    fn deadline(&self) -> Instant {
        self.limit.min(Instant::now() + Duration::from_secs(2))
    }

    fn clients(&self) -> Vec<WlClientId> {
        let mut ids = Vec::new();
        self.original
            .upgrade()
            .expect("取权时的 Display 已释放")
            .with_all_clients(|id| ids.push(id));
        ids
    }

    fn active(&self, id: &WlClientId) -> bool {
        self.original
            .upgrade()
            .expect("取权时的 Display 已释放")
            .get_client_data(id.clone())
            .is_ok()
    }

    // 常规轮先判退出，再按主线清理和刷写。退出轮在同一轮已分发后才置位，
    // 刷前、刷后均不靠下一次 dispatch 推进客户端。
    fn turn(&mut self, deadline: Instant, exiting: Option<&mut Peer>) -> StartResult {
        self.turn_checked(deadline, exiting, |_| {})
    }

    // 在常规清扫有机会修补现场前，直接核验本轮真实 Display 回调的结果。
    fn turn_checked(
        &mut self,
        deadline: Instant,
        exiting: Option<&mut Peer>,
        before_prune: impl FnOnce(&Self),
    ) -> StartResult {
        self.data.dispatched = false;
        self.data.display_calls = 0;
        let timeout = deadline
            .checked_duration_since(Instant::now())
            .expect("会话轮已超时");
        self.events.dispatch(timeout, &mut self.data)?;
        before_prune(self);
        let state = &mut self.data.state;
        if let Some(peer) = exiting {
            assert!(self.data.dispatched, "末轮尚未派发 Display");
            peer.before_exit_flush();
            state.should_quit = true;
            assert!(state.should_quit_after_dispatch()?);
            peer.receive(deadline);
            return Ok(());
        }
        assert!(!state.should_quit_after_dispatch()?);
        state.prune_disconnected_windows();
        state.finish_removals()?;
        state.flush_client_events()
    }

    fn sync(&mut self, peer: &mut Peer, tag: &'static str) -> StartResult {
        let deadline = self.deadline();
        peer.send(tag);
        self.turn(deadline, None)?;
        assert!(self.data.dispatched);
        peer.receive(deadline);
        Ok(())
    }

    // 串行接入，每次只接受一个新增的完整 ClientId。枚举时不递归持后端锁查表。
    fn connect(&mut self, path: &Path, tag: &'static str) -> (Peer, WlClientId) {
        let before = self.clients();
        let mut peer = Peer::connect(path);
        self.turn(self.deadline(), None).unwrap();
        let mut current = self.clients();
        assert_eq!(current.len(), before.len() + 1);
        current.retain(|id| !before.contains(id));
        assert_eq!(current.len(), 1);
        let id = current.pop().unwrap();
        assert!(self.active(&id));
        self.sync(&mut peer, tag).unwrap();
        (peer, id)
    }

    fn exercise(&mut self, case: Case, socket: &Path, alive: &mut Vec<Peer>) -> StartResult {
        let (mut a, ia) = self.connect(socket, "A1");
        let (mut b, ib) = self.connect(socket, "B1");
        assert_ne!(ia, ib);
        assert!(self.active(&ia) && self.active(&ib));
        if case != Case::Windows {
            a.bind();
            self.sync(&mut a, "A2")?;
            b.bind();
            self.sync(&mut b, "B2")?;
        }
        assert!(self.active(&ia) && self.active(&ib));
        match case {
            Case::Windows => self.windows(a, ia, &mut b, ib)?,
            Case::Disconnect => {
                // 含观察副本，全部主动关闭。普通派发确认 A 离表，之后才能发 B3。
                drop(a);
                self.turn(self.deadline(), None)?;
                assert!(self.data.dispatched && !self.active(&ia) && self.active(&ib));
                self.sync(&mut b, "B3")?;
                assert!(self.active(&ib));
            }
            Case::Exit => {
                self.sync(&mut a, "A3")?;
                a.quiet();
                b.quiet();
                assert!(self.active(&ia) && self.active(&ib));
                let deadline = self.deadline();
                b.send("B3");
                self.turn(deadline, Some(&mut b))?;
                assert!(self.active(&ia) && self.active(&ib));
                a.quiet();
                alive.push(a);
            }
            Case::DispatchError => {
                alive.extend([a, b]);
                // 两端均已完成绑定，额外可读源在同一个循环中返回可识别的派发错误。
                let (reader, writer) = rustix::pipe::pipe()?;
                self.events
                    .handle()
                    .insert_source(
                        Generic::new(reader, Interest::READ, PollMode::Level),
                        |_, _, _| Err(io::Error::other("session dispatch sentinel")),
                    )
                    .map_err(|err| err.error)?;
                rustix::io::write(&writer, b"x")?;
                self.turn(self.deadline(), None)?;
                panic!("派发错误未传播");
            }
            Case::RegisterError => unreachable!(),
        }
        alive.push(b);
        Ok(())
    }
}

// 先创建状态，再移动两件注册源。剩余目录和 fd 守卫在整个循环退完之后才释放。
fn serve(
    case: Case,
    original: WeakHandle,
    display: Display<NestedCompositor>,
    bound: BoundSocket,
    alive: &mut Vec<Peer>,
    pools: &mut Vec<pool_fd::Pool>,
) -> StartResult {
    let socket = PathBuf::from(env::var_os("XDG_RUNTIME_DIR").unwrap()).join(&bound.name);
    let state = NestedCompositor::new(
        display.handle(),
        SkyMirrorConfig::default(),
        bound.name.clone(),
        OutputSize {
            width: 800,
            height: 600,
        },
    )?;
    let events = EventLoop::<LoopData>::try_new()?;
    let handle = events.handle();
    handle
        .insert_source(
            Generic::new(bound.listener, Interest::READ, PollMode::Level),
            |_, listener, data| {
                accept_clients(listener, data.state.display_handle.clone())?;
                Ok(PostAction::Continue)
            },
        )
        .map_err(|err| err.error)?;
    drop(handle);
    let events = if case == Case::RegisterError {
        let second = Unpollable {
            _display: display,
            file: fs::File::open(env::current_exe()?)?,
        };
        register_second(events, second, |_, _| unreachable!())?
    } else {
        register_second(events, display, |display, data| {
            data.display_calls += 1;
            let action = dispatch_wayland(display, &mut data.state)?;
            data.dispatched = true;
            Ok(action)
        })?
    };
    let mut session = SessionLoop {
        original,
        events,
        data: LoopData {
            state,
            dispatched: false,
            display_calls: 0,
        },
        limit: Instant::now() + Duration::from_secs(20),
        pools: Vec::new(),
    };
    let result = session.exercise(case, &socket, alive);
    *pools = session.pools;
    result
}

fn check(case: Case, name: &str) {
    if isolated(name) {
        return;
    }
    let dir = PathBuf::from(env::var_os("XDG_RUNTIME_DIR").unwrap());
    let before = descriptors();
    let window_base = (case == Case::Windows).then(|| pool_fd::baseline(&before));
    let mut pools = Vec::new();
    let mut alive = Vec::new();
    let mut acquired = 0;
    let mut served = 0;
    let releases = std::cell::Cell::new(0);
    let result = run_session(
        |display, bound| {
            acquired += 1;
            assert_eq!(bound.name, "sky-mirror-1");
            Ok(Grant {
                backend: display.handle().backend_handle().downgrade(),
                display: display.as_fd().as_raw_fd(),
                listener: bound.listener.as_fd().as_raw_fd(),
                releases: &releases,
            })
        },
        |ticket, display, bound| {
            served += 1;
            assert_eq!(ticket.display, display.as_fd().as_raw_fd());
            assert_eq!(ticket.listener, bound.listener.as_fd().as_raw_fd());
            let result = serve(
                case,
                ticket.backend.clone(),
                display,
                bound,
                &mut alive,
                &mut pools,
            );
            assert!(ticket.backend.upgrade().is_none(), "Display 仍有持有者");
            result
        },
    );
    assert_eq!((acquired, served, releases.get()), (1, 1, 1));
    let expected = match case {
        Case::Disconnect | Case::Windows => 1,
        Case::RegisterError => 0,
        Case::Exit | Case::DispatchError => 2,
    };
    assert_eq!(alive.len(), expected);
    for peer in alive {
        peer.eof();
    }
    // 只在正常完成双窗链时容许已登记池异步退场。出错仍走原严格检查并保留 result。
    if let (Some(base), Ok(())) = (window_base, &result) {
        pool_fd::after_eof(&base, &pools);
    }
    // 保留原返回值，防止错误携带尚未释放的源，直到 fd 核对与同名重绑都通过。
    assert_eq!(descriptors(), before);
    assert!(!dir.join("sky-mirror-1").try_exists().unwrap());
    assert!(!dir.join("sky-mirror-1.lock").try_exists().unwrap());
    let rebound = super::start(|_, bound| {
        assert_eq!(bound.name, "sky-mirror-1");
        Err("rebound".into())
    });
    assert_eq!(rebound.unwrap_err().to_string(), "rebound");
    assert_eq!(descriptors(), before);
    match case {
        Case::Disconnect | Case::Exit | Case::Windows => result.unwrap(),
        Case::RegisterError | Case::DispatchError => {
            let err = result.unwrap_err().downcast::<calloop::Error>().unwrap();
            match (case, *err) {
                (Case::RegisterError, calloop::Error::IoError(io)) => {
                    assert_eq!(
                        io.raw_os_error(),
                        Some(rustix::io::Errno::PERM.raw_os_error())
                    );
                }
                (Case::DispatchError, calloop::Error::OtherError(source)) => {
                    let io = source.downcast::<io::Error>().unwrap();
                    assert_eq!(io.kind(), io::ErrorKind::Other);
                    assert_eq!(io.to_string(), "session dispatch sentinel");
                }
                (_, other) => panic!("错误种类不符: {other:?}"),
            }
        }
    }
}

#[test]
fn disconnect_then_sync() {
    check(Case::Disconnect, "disconnect_then_sync");
}

#[test]
fn windows_disconnect_then_commit() {
    check(Case::Windows, "windows_disconnect_then_commit");
}

#[test]
fn session_image_fd_controls() {
    if !isolated("session_image_fd_controls") {
        pool_fd::controls();
    }
}

#[test]
fn exit_flush() {
    check(Case::Exit, "exit_flush");
}

#[test]
fn registration_error() {
    check(Case::RegisterError, "registration_error");
}

#[test]
fn dispatch_error() {
    check(Case::DispatchError, "dispatch_error");
}
