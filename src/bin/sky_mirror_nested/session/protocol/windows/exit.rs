//! 受控协议回归：宿主先关时，保存最后布局与销毁尚未提交的内容是两项独立要求。
//! 只替换宿主事件来源。原客户 B 保活到后采，不靠客户先断、补派发或事后 EOF。
use super::super::{
    Display, OutputSize, SkyMirrorConfig, calloop, register_loop, rustix, with_private_test_dir,
};
use super::*;
use crate::{
    core::session::{SessionLayoutMode, SessionSlotContent, SessionState},
    linux_nested::{
        CutError, CutGate, DisconnectReason, KeyState, Runtime as SocketRuntime, WinitEvent,
        WlSurface, XKB_KEY_ALT_L, XKB_KEY_RIGHT_BRACE, bind_wayland_socket, finish_nested,
    },
};
use smithay::{
    reexports::winit::platform::pump_events::PumpStatus, wayland::compositor::add_destruction_hook,
};
use std::{
    any::Any,
    fs,
    os::unix::fs::MetadataExt,
    path::Path,
    sync::{
        Arc, Weak,
        atomic::{AtomicUsize, Ordering},
    },
};

mod save;

type Witness = Weak<dyn Any + Send + Sync>;

fn witness(resource: &impl Resource) -> Witness {
    assert!(resource.is_alive());
    Arc::downgrade(resource.object_data().unwrap())
}

// 钩只持计数器。弱见证指向实际 object_data，不把后端失效等同于资源销毁。
struct Root {
    data: Witness,
    hooks: Arc<AtomicUsize>,
}

impl Root {
    fn watch(surface: &WlSurface) -> Self {
        let hooks = Arc::new(AtomicUsize::new(0));
        let counter = hooks.clone();
        let _ = add_destruction_hook::<NestedCompositor, _>(surface, move |_, _| {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        Self {
            data: witness(surface),
            hooks,
        }
    }

    fn sample(&self) -> (usize, usize) {
        (self.hooks.load(Ordering::SeqCst), self.data.strong_count())
    }
}

// B1 仍由窗口持有。B2 两件只在同一根的 pending 中，离开闭包即释放借用。
fn staged(s: &NestedCompositor, b: &Peer, key: &Identity) -> [Witness; 2] {
    let w = key.live(s, b);
    with_states(w.toplevel.wl_surface(), |states| {
        let mut attrs = states.cached_state.get::<SurfaceAttributes>();
        let current = attrs.current();
        assert!(current.buffer.is_none() && current.frame_callbacks.is_empty());
        let pending = attrs.pending();
        let Some(BufferAssignment::NewBuffer(pixel)) = &pending.buffer else {
            panic!("B2 未保持挂起")
        };
        let [frame] = pending.frame_callbacks.as_slice() else {
            panic!("B2 应仅有一个待交帧请求")
        };
        assert_eq!((pixel.id(), frame.id()), key.images[1]);
        assert!(
            matches!(pending.damage.as_slice(), [Damage::Surface(r)] if (r.loc.x,r.loc.y,r.size.w,r.size.h)==(0,0,384,284))
        );
        [witness(pixel), witness(frame)]
    })
}

fn ratio(s: &NestedCompositor) -> f32 {
    s.core.compositor.current_workspace().unwrap().split_ratio
}

// Winit 键事件字段私有。Redraw 仅承载测试键沿，真实 HostQueue 将关闭移至批尾。
// 限 Alt+] 一次，Grid 下比例入档，B 不应收到额外 configure。
fn last_batch(s: &mut NestedCompositor) {
    assert!(!s.should_quit);
    assert_eq!(ratio(s), 0.5);
    let keys = [
        (XKB_KEY_ALT_L, KeyState::Pressed),
        (XKB_KEY_RIGHT_BRACE, KeyState::Pressed),
        (XKB_KEY_RIGHT_BRACE, KeyState::Released),
        (XKB_KEY_ALT_L, KeyState::Released),
    ];
    let mut queue = s.retarget_time.queue();
    assert!(queue.pump(|q| {
        q.push(WinitEvent::CloseRequested);
        for _ in &keys {
            q.push(WinitEvent::Redraw);
        }
        PumpStatus::Continue
    }));
    let mut edges = keys.into_iter().enumerate();
    let action = queue
        .dispatch(
            true,
            |_| unreachable!(),
            |event| {
                assert!(!s.should_quit);
                if let Some((i, (key, edge))) = edges.next() {
                    assert!(matches!(event, WinitEvent::Redraw));
                    let stamp = s.retarget_time.millis();
                    s.handle_keyboard_edge(key.into(), edge, || stamp);
                    assert_eq!(ratio(s), if i == 0 { 0.5 } else { 0.55 });
                } else {
                    assert!(matches!(event, WinitEvent::CloseRequested));
                    s.handle_host_event(event);
                }
            },
        )
        .unwrap();
    assert!(matches!(action, super::super::PostAction::Remove));
    assert!(s.should_quit);
}

// 用独立固定值核对全部工作区、槽、焦点和下一编号，不拿恢复时过滤过的状态比较。
fn check_saved(bytes: &[u8], both: bool) {
    assert_eq!(bytes.len(), if both { 1348 } else { 1319 });
    let saved: SessionState = serde_json::from_slice(bytes).unwrap();
    assert_eq!(serde_json::to_vec_pretty(&saved).unwrap(), bytes);
    let f = saved.focus;
    assert_eq!((f.workspace, f.slot, f.window), (0, 1, Some(2)));
    assert_eq!((saved.current_workspace, saved.next_window_id), (0, 3));
    assert_eq!(saved.workspaces.len(), 3);
    for (i, ws) in saved.workspaces.iter().enumerate() {
        assert_eq!(ws.id as usize, i);
        if i == 0 {
            assert!(matches!(ws.layout, SessionLayoutMode::Grid));
            assert_eq!(ws.split_ratio, if both { 0.5 } else { 0.55 });
        } else {
            assert!(matches!(ws.layout, SessionLayoutMode::Fullscreen));
            assert_eq!(ws.split_ratio, 0.5);
        }
        assert_eq!(ws.slots.len(), 4);
        for (j, slot) in ws.slots.iter().enumerate() {
            assert_eq!(slot.id as usize, j);
            if both && (i, j) == (0, 0) {
                assert!(matches!(slot.content, SessionSlotContent::Single(1)));
            } else if (i, j) == (0, 1) {
                assert!(matches!(slot.content, SessionSlotContent::Single(2)));
            } else {
                assert!(matches!(slot.content, SessionSlotContent::Empty));
            }
        }
    }
}

fn report_saved(bytes: &[u8]) {
    let raw: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    eprintln!("EXIT1 saved bytes={} raw={raw}", bytes.len());
}

#[test]
fn host_close_retires_staged_window() {
    let mut result = None;
    with_private_test_dir(|dir| {
        result = Some((dir.to_owned(), exercise(dir).unwrap()));
    });
    let (dir, (before, (hooks, strong))) = result.unwrap();
    assert_absent(&dir);

    // 只为预先锁定的 B 根、B2 和 B2-frame 自持组合发出专用诊断。其他异常另判。
    if (hooks, strong) == (0, [1, 1, 1]) {
        panic!("EXIT1_RETAINED staged B survived compositor drop");
    }
    assert_eq!((hooks, strong), (1, [0; 3]), "非预期的 B 清退结果");
    assert_eq!(before, (1, [0; 3]), "不得依赖 compositor 析构清退");
}

fn assert_absent(path: &Path) {
    assert!(
        matches!(path.symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound),
        "应不存在目录项 {path:?}"
    );
}

// 不能以活客枚举代替逐代核对。回调、主动标记和点派目标分别验证，拒绝重复。
fn exact(actual: &[WlClientId], expected: &[WlClientId]) {
    use std::collections::HashSet;
    let set = |ids: &[WlClientId]| ids.iter().cloned().collect::<HashSet<_>>();
    assert_eq!(actual.len(), expected.len());
    assert_eq!(set(actual).len(), actual.len());
    assert_eq!(set(actual), set(expected));
}

fn check_clients(
    state: &NestedCompositor,
    original: &super::super::WeakHandle,
    clients: &[WlClientId],
    kills: &[WlClientId],
) {
    let handle = original.upgrade().expect("原后端提前释放");
    let mut listed = Vec::new();
    handle.with_all_clients(|id| listed.push(id));
    assert!(listed.is_empty(), "清退后仍有活客: {listed:?}");
    for id in clients {
        assert!(handle.get_client_data(id.clone()).is_err(), "{id:?} 未离表");
    }
    assert!(state.departures.pending().is_empty());
    exact(&state.departures.observed.lock().unwrap(), clients);
    exact(&state.exit_trace.kills, kills);
    // 只有已标记客户时才允许从它们中选取目标。零客绝不派发。
    let targets = if kills.is_empty() { clients } else { kills };
    match state.exit_trace.targeted.as_slice() {
        [] => assert!(targets.is_empty()),
        [id] => assert!(targets.contains(id)),
        other => panic!("多次清退派发: {other:?}"),
    }
}

fn check_empty(state: &NestedCompositor, windows: WindowId) {
    assert!(
        state.windows.is_empty()
            && state.surface_to_window.is_empty()
            && state.toplevel_to_window.is_empty()
    );
    assert!(state.cut_gate.is_none() && state.tail.is_none() && !state.retarget_after_dispatch);
    let focus = &state.core.compositor.focus;
    assert_eq!((focus.workspace, focus.slot, focus.window), (0, 0, None));
    assert!(state.seat.get_keyboard().unwrap().current_focus().is_none());
    assert!(state.seat.get_pointer().unwrap().current_focus().is_none());
    assert_eq!(state.core.registry.next_id(), windows + 1);
    let records = state.core.registry.records();
    assert_eq!(records.len(), windows as usize);
    for id in 1..=windows {
        assert!(!state.core.registry.get(id).unwrap().alive);
    }
    let report = state.core.validate();
    assert!(report.is_clean(), "{}", report.pretty_print());
}

type TestResult<T> = Result<T, Box<dyn std::error::Error>>;

// 监听器移入事件环，原 BoundSocket 的目录和文件守卫留至闭包完成。
fn with_session<T>(
    dir: &Path,
    path: &Path,
    run: impl FnOnce(SessionLoop, &Path, StartResult) -> TestResult<T>,
) -> TestResult<T> {
    assert!(smithay::input::pointer::supports_disconnected_focus());
    let runtime = SocketRuntime::for_session(
        Some(dir.as_os_str().to_owned()),
        rustix::process::geteuid().as_raw(),
    )?;
    let display = Display::<NestedCompositor>::new()?;
    let original = display.handle().backend_handle().downgrade();
    let bound = bind_wayland_socket(runtime, false)?;
    assert_eq!(bound.name, "sky-mirror-1");
    let socket = dir.join(&bound.name);
    let mut state = NestedCompositor::new(
        display.handle(),
        SkyMirrorConfig::default(),
        bound.name,
        OutputSize {
            width: 800,
            height: 600,
        },
    )?;
    let restored = state.load_session_from_path(path);
    let session = register_loop(original, display, bound.listener, state, false)?;
    run(session, &socket, restored)
}

type ResourceSample = (usize, [usize; 3]);

fn exercise(dir: &Path) -> TestResult<(ResourceSample, ResourceSample)> {
    let path = dir.join("exit-session.json");
    assert_absent(&path);
    with_session(dir, &path, |mut session, socket, restored| {
        assert!(restored.is_ok());

        let handle = session.events.handle();
        let weak_loop = handle.downgrade();
        assert!(!weak_loop.expired());

        // 准备两窗，先装 A、B 根钩，再让 A 自然断开。B 停在第二次 attach 屏障。
        let (mut a, ia) = session.connect(socket, "A1");
        let (mut b, ib) = session.connect(socket, "B1");
        let mut pair = session.open_pair(&mut a, ia, &mut b, ib)?;
        assert_eq!((pair.first.id, pair.second.id, pair.next), (1, 2, 3));
        let first = Root::watch(
            pair.first
                .live(&session.data.state, &a)
                .toplevel
                .wl_surface(),
        );
        let second = Root::watch(
            pair.second
                .live(&session.data.state, &b)
                .toplevel
                .wl_surface(),
        );
        assert!(!Weak::ptr_eq(&first.data, &second.data));
        pair.stage_second(&mut session, a, &mut b)?;
        assert!(session.data.state.departures.pending().is_empty());
        exact(
            &session.data.state.departures.observed.lock().unwrap(),
            std::slice::from_ref(&pair.first.owner),
        );
        assert_eq!(first.sample(), (1, 0));
        assert_eq!(second.sample().0, 0);
        let pending = staged(&session.data.state, &b, &pair.second);
        assert!(!Weak::ptr_eq(&pending[0], &pending[1]));
        eprintln!(
            "EXIT1 staged A={:?} B={:?} ids={:?}",
            first.sample(),
            second.sample(),
            pair.second.images
        );

        // 唯一末轮既处理 B-tail 又派发宿主末批。退出位只由 handle_host_event 设置。
        let deadline = session.deadline();
        b.send("B-tail");
        handle.insert_idle(|data| last_batch(&mut data.state));
        session.data.dispatched = false;
        session.data.display_calls = 0;
        session.events.dispatch(
            deadline
                .checked_duration_since(std::time::Instant::now())
                .unwrap(),
            &mut session.data,
        )?;
        assert!(session.data.dispatched && session.data.state.should_quit);
        assert_eq!(session.data.display_calls, 1);
        b.check_window_tail(false);
        assert!(session.data.state.should_quit_after_dispatch()?);
        b.receive(deadline);
        b.check_releases(false);
        pair.survivor(&session, &b, 1);
        let same = staged(&session.data.state, &b, &pair.second);
        assert!(pending.iter().zip(&same).all(|(a, b)| Weak::ptr_eq(a, b)));
        assert_eq!(second.sample().0, 0);
        assert_eq!(ratio(&session.data.state), 0.55);
        eprintln!(
            "EXIT1 flushed B-tail=1 release=0 frame=0 ratio={} display_calls={} quit={}",
            ratio(&session.data.state),
            session.data.display_calls,
            session.data.state.should_quit
        );

        // 收尾调用与无参 run 相同。此后不再泵送、读客户或手工清表。
        let mut state = session.data.state;
        finish_nested(
            handle,
            session.events,
            session.sources,
            &mut state,
            &path,
            Ok(()),
            restored,
        )?;
        assert_eq!(state.exit_trace.saves, 1);
        assert!(weak_loop.expired());
        assert_absent(socket);
        assert_absent(&socket.with_extension("lock"));
        let metadata = path.symlink_metadata()?;
        assert!(metadata.is_file() && metadata.nlink() == 1);
        let bytes = fs::read(&path)?;
        check_saved(&bytes, false);
        report_saved(&bytes);

        // 保持 B 在线，在 compositor 析构前就必须已完成真实清退。
        let counts = || {
            [
                second.data.strong_count(),
                pending[0].strong_count(),
                pending[1].strong_count(),
            ]
        };
        eprintln!(
            "EXIT1 before_drop windows={} A={:?} B_hook={} strong={:?}",
            state.windows.len(),
            first.sample(),
            second.sample().0,
            counts()
        );
        let before = (second.sample().0, counts());
        check_clients(
            &state,
            &session.original,
            &[pair.first.owner.clone(), pair.second.owner.clone()],
            std::slice::from_ref(&pair.second.owner),
        );
        check_empty(&state, 2);
        assert_eq!(first.sample(), (1, 0));
        drop(state);
        assert!(session.original.upgrade().is_none());
        assert_eq!(first.sample(), (1, 0));
        let hooks = second.sample().0;
        let strong = counts();
        eprintln!(
            "EXIT1 after_drop backend=gone A={:?} B_hook={hooks} strong={strong:?}",
            first.sample()
        );
        drop(b);
        let after = path.symlink_metadata()?;
        assert_eq!((after.dev(), after.ino()), (metadata.dev(), metadata.ino()));
        assert!(after.is_file() && after.nlink() == 1);
        assert_eq!(fs::read(&path)?, bytes);
        fs::remove_file(&path)?;
        assert_absent(&path);
        Ok((before, (hooks, strong)))
    })
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Boundary {
    Empty,
    Windowless,
    Marked,
    Mixed,
    TwoWindows,
    Runtime,
    Restore,
    Save,
    HeldLoop,
    RuntimeAndCleanup,
    Cleanup,
}

#[test]
fn empty_host_close() {
    boundary(Boundary::Empty);
}

#[test]
fn windowless_host_close() {
    boundary(Boundary::Windowless);
}

#[test]
fn marked_windowless_host_close() {
    boundary(Boundary::Marked);
}

#[test]
fn mixed_windowless_host_close() {
    boundary(Boundary::Mixed);
}

#[test]
fn two_live_windows_host_close() {
    boundary(Boundary::TwoWindows);
}

#[test]
fn runtime_error_still_retires() {
    boundary(Boundary::Runtime);
}

#[test]
fn restore_error_still_retires() {
    boundary(Boundary::Restore);
}

#[test]
fn save_error_still_retires() {
    boundary(Boundary::Save);
}

#[test]
fn held_loop_refuses_save() {
    boundary(Boundary::HeldLoop);
}

#[test]
fn runtime_error_precedes_cleanup_error() {
    boundary(Boundary::RuntimeAndCleanup);
}

#[test]
fn cleanup_error_keeps_saved_layout() {
    boundary(Boundary::Cleanup);
}

fn boundary(case: Boundary) {
    let mut root = None;
    with_private_test_dir(|dir| {
        root = Some(dir.to_owned());
        let path = dir.join("boundary.json");
        assert_absent(&path);
        if matches!(case, Boundary::Restore | Boundary::RuntimeAndCleanup) {
            fs::write(&path, b"invalid JSON").unwrap();
        }
        with_session(dir, &path, |session, socket, restored| {
            run_boundary(case, session, socket, &path, restored)
        })
        .unwrap();
        assert_absent(&path);
    });
    assert_absent(&root.unwrap());
}

// 伴客保活，三次自然断开各自只走一轮，确认旧代已离表且断开通知不积成历史。
fn rotate(
    session: &mut SessionLoop,
    socket: &Path,
    peer: &mut Peer,
    live: &WlClientId,
) -> StartResult {
    let mut old = Vec::new();
    for tag in ["turn-1", "turn-2", "turn-3"] {
        let (short, gone) = session.connect(socket, tag);
        assert!(!old.contains(&gone));
        drop(short);
        session.turn_checked(session.deadline(), None, |s| {
            assert_eq!(s.data.display_calls, 1);
            assert!(s.active(live) && !s.active(&gone));
            assert!(s.data.state.departures.pending().is_empty());
            let observed = std::mem::take(&mut *s.data.state.departures.observed.lock().unwrap());
            assert_eq!(observed, [gone.clone()]);
        })?;
        old.push(gone);
        session.sync(peer, tag)?;
        assert!(old.iter().all(|id| !session.active(id)));
    }
    Ok(())
}

#[derive(Default)]
struct Clients {
    peers: Vec<Peer>,
    ids: Vec<WlClientId>,
    roots: Vec<Root>,
}

fn connect_clients(
    case: Boundary,
    session: &mut SessionLoop,
    socket: &Path,
) -> TestResult<Clients> {
    use Boundary::*;
    let mut clients = Clients::default();
    if matches!(case, Empty | HeldLoop) {
        return Ok(clients);
    }
    let (mut a, ia) = session.connect(socket, "A1");
    clients.ids.push(ia.clone());
    if !matches!(case, Windowless | Marked) {
        if case == Mixed {
            rotate(session, socket, &mut a, &ia)?;
        }
        let (mut b, ib) = session.connect(socket, "B1");
        clients.ids.push(ib.clone());
        if case != Mixed {
            let pair = session.open_pair(&mut a, ia, &mut b, ib)?;
            assert_eq!((pair.first.id, pair.second.id, pair.next), (1, 2, 3));
            let state = &session.data.state;
            let first = pair.first.live(state, &a).toplevel.wl_surface();
            let second = pair.second.live(state, &b).toplevel.wl_surface();
            clients
                .roots
                .extend([Root::watch(first), Root::watch(second)]);
            if matches!(case, Cleanup | RuntimeAndCleanup) {
                // 只在真实销毁时注入原清退门故障，保存前不能有此故障。
                let _ = add_destruction_hook::<NestedCompositor, _>(first, move |s, _| {
                    assert!(s.cut_gate.is_none());
                    assert_eq!(s.exit_trace.saves, usize::from(case == Cleanup));
                    s.cut_gate = Some(CutGate::Failed(1, CutError::Identity));
                });
            }
        }
        clients.peers.push(b);
    }
    clients.peers.push(a);
    Ok(clients)
}

fn file_image(path: &Path) -> TestResult<(u64, u64, Vec<u8>)> {
    let meta = path.symlink_metadata()?;
    assert!(meta.is_file() && meta.nlink() == 1);
    Ok((meta.dev(), meta.ino(), fs::read(path)?))
}

fn run_boundary(
    case: Boundary,
    mut session: SessionLoop,
    socket: &Path,
    path: &Path,
    restored: StartResult,
) -> StartResult {
    use Boundary::*;
    let runtime_error = matches!(case, Runtime | RuntimeAndCleanup);
    let restore_error = matches!(case, Restore | RuntimeAndCleanup);
    let cleanup_error = matches!(case, Cleanup | RuntimeAndCleanup);
    let forbidden = runtime_error || restore_error || case == HeldLoop;
    assert_eq!(restored.is_err(), restore_error);
    let restore_message = restored.as_ref().err().map(ToString::to_string);
    if restore_error {
        assert!(restore_message.as_ref().unwrap().contains("停止保存会话"));
    }

    // 保存错用真实目录占住目标；其余禁存场在退出前保留同一个原件。
    let protected = if case == Save {
        fs::create_dir(path)?;
        path.join("original")
    } else {
        path.to_owned()
    };
    if !restore_error && (forbidden || case == Save) {
        assert_absent(&protected);
        fs::write(&protected, b"preserve original")?;
    }
    let seed = (forbidden || case == Save).then(|| file_image(&protected).unwrap());
    let clients = connect_clients(case, &mut session, socket)?;
    let counts = match case {
        Empty | HeldLoop => (0, 0),
        Windowless | Marked => (1, 0),
        Mixed => (2, 0),
        _ => (2, 2),
    };
    assert_eq!((clients.ids.len(), clients.roots.len()), counts);
    assert_eq!(clients.peers.len(), clients.ids.len());
    exact(&session.clients(), &clients.ids);
    assert!(session.data.state.departures.pending().is_empty());
    assert!(
        session
            .data
            .state
            .departures
            .observed
            .lock()
            .unwrap()
            .is_empty()
    );
    assert_eq!(session.data.state.windows.len(), clients.roots.len());

    // 预先标记最后一个无窗客。点派必须优先选择尚活者，没有活客才选该隐藏代。
    let marked = usize::from(matches!(case, Marked | Mixed));
    let (live, hidden) = clients.ids.split_at(clients.ids.len() - marked);
    if let [id] = hidden {
        session
            .data
            .state
            .display_handle
            .backend_handle()
            .kill_client(id.clone(), DisconnectReason::ConnectionClosed);
    }
    let outcome = if runtime_error {
        let err = session.fail_dispatch().expect_err("预期事件源派发错误");
        assert!(err.is::<calloop::Error>());
        Err(err)
    } else {
        session
            .data
            .state
            .handle_host_event(WinitEvent::CloseRequested);
        assert!(session.data.state.should_quit_after_dispatch()?);
        Ok(())
    };
    exact(&session.clients(), live);
    assert!(clients.ids.iter().all(|id| session.active(id)));
    let mut state = session.data.state;
    assert!(state.cut_gate.is_none());
    assert_eq!(state.departures.pending(), hidden.iter().cloned().collect());
    exact(&state.departures.observed.lock().unwrap(), hidden);
    assert!(clients.roots.iter().all(|r| r.sample().0 == 0));
    let expected = serde_json::to_vec_pretty(&state.core.session_snapshot())?;
    let handle = session.events.handle();
    let weak = handle.downgrade();
    let held = (case == HeldLoop).then(|| session.events.handle());
    let result = finish_nested(
        handle,
        session.events,
        session.sources,
        &mut state,
        path,
        outcome,
        restored,
    );
    assert_eq!(state.exit_trace.saves, usize::from(!forbidden));
    assert_eq!(weak.expired(), held.is_none());
    drop(held);
    assert!(weak.expired());
    assert_absent(socket);
    assert_absent(&socket.with_extension("lock"));

    eprintln!(
        "EXIT1 case={case:?} saves={} kills={} targeted={} result={result:?}",
        state.exit_trace.saves,
        state.exit_trace.kills.len(),
        state.exit_trace.targeted.len()
    );
    match case {
        Runtime | RuntimeAndCleanup => {
            let err = result.unwrap_err().downcast::<calloop::Error>().unwrap();
            let calloop::Error::OtherError(source) = *err else {
                panic!("未保留运行首错")
            };
            assert_eq!(
                source.downcast::<std::io::Error>().unwrap().to_string(),
                "session dispatch sentinel"
            );
        }
        Restore => assert_eq!(result.unwrap_err().to_string(), restore_message.unwrap()),
        Save => assert!(
            result
                .unwrap_err()
                .to_string()
                .starts_with(&format!("保存会话 {} 失败:", path.display()))
        ),
        HeldLoop => assert!(result.unwrap_err().to_string().contains("事件循环仍被持有")),
        Cleanup => assert_eq!(
            result.unwrap_err().to_string(),
            "window 1 first removal refused: Identity"
        ),
        _ => result?,
    }
    check_clients(&state, &session.original, &clients.ids, live);
    if cleanup_error {
        assert!(matches!(
            state.cut_gate,
            Some(CutGate::Failed(1, CutError::Identity))
        ));
        assert!(clients.roots.iter().all(|root| root.sample().0 == 1));
    } else {
        check_empty(&state, clients.roots.len() as WindowId);
        assert!(clients.roots.iter().all(|root| root.sample() == (1, 0)));
    }

    let image = file_image(&protected)?;
    if let Some(original) = seed {
        assert_eq!(image, original);
    } else {
        assert_eq!(image.2, expected);
        if matches!(case, TwoWindows | Cleanup) {
            check_saved(&image.2, true);
            report_saved(&image.2);
        }
    }
    drop(state);
    assert!(session.original.upgrade().is_none());
    assert!(clients.roots.iter().all(|root| root.sample() == (1, 0)));
    drop(clients);
    assert_eq!(file_image(&protected)?, image);
    fs::remove_file(&protected)?;
    if case == Save {
        fs::remove_dir(path)?;
    }
    Ok(())
}
