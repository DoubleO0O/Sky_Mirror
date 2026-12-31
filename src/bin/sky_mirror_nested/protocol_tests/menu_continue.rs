//! 双连接协议回归。A 的菜单持有抓取，B 在不同阶段断开连接。
//! 用真实 socketpair 收发请求和事件，由测试注入宿主输入。三个场景均不注入锁故障。

use super::*;
use wayland_client::{
    Proxy,
    WEnum::Value,
    protocol::{wl_subcompositor::WlSubcompositor, wl_subsurface::WlSubsurface},
};
use wl_pointer::ButtonState as Wire;
use wl_pointer::Event::{Button, Enter, Frame, Leave, Motion};

enum PeerExit {
    RootOnly,
    WithPopup,
    DestroyPopupFirst,
}

#[test]
fn regrab_menu_survives_peer_popup_eof() {
    continue_menu(PeerExit::WithPopup);
}

#[test]
fn still_menu_survives_peer_root_eof() {
    continue_menu(PeerExit::RootOnly);
}

#[test]
fn regrab_menu_survives_explicit_tip_then_eof() {
    continue_menu(PeerExit::DestroyPopupFirst);
}

// 只补绑子面协议，保留各连接已有的 compositor 和 seat。
#[derive(Clone, Default)]
struct SubcompositorBind(Arc<std::sync::OnceLock<WlSubcompositor>>);

impl Dispatch<wl_registry::WlRegistry, SubcompositorBind> for ClientEvents {
    fn event(
        _: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        bind: &SubcompositorBind,
        _: &Connection,
        q: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name, interface, ..
        } = event
            && interface == "wl_subcompositor"
        {
            bind.0.set(registry.bind(name, 1, q, TestPixel)).unwrap();
        }
    }
}

// 子面角色销毁与弹窗提交必须在同一轮完成。普通 sync_frames 可以多次派发，
// 这里仅派发一次并只在末尾刷新一次，避免多跑一轮掩盖漏发。
fn deferred_batch(
    d: &mut Display<NestedCompositor>,
    s: &mut NestedCompositor,
    a: &mut TestClient,
    role: &WlSubsurface,
    popup: &wl_surface::WlSurface,
) {
    let barrier = a.events.barrier + 1;
    role.destroy();
    popup.commit();
    a.conn
        .display()
        .sync(&a.queue.handle(), CallbackTag::Barrier(barrier));
    a.conn.flush().unwrap();
    d.dispatch_clients(s).unwrap();

    s.finish_removals().unwrap();
    s.flush_content_pointer();
    d.backend().flush(Some(a.server_id.clone())).unwrap();
    a.receive_pending();
    assert_eq!(a.events.barrier, barrier);
}

// 每段事件以新的 sync 回包为界。提前关闭菜单或遗留帧回调都应失败。
fn collect(
    a: &mut TestClient,
    d: &mut Display<NestedCompositor>,
    s: &mut NestedCompositor,
    stage: &str,
) -> Vec<wl_pointer::Event> {
    let before = a.events.barrier;
    assert!(a.sync_frames(d, s).is_empty(), "{stage}");
    assert_eq!(a.events.barrier, before + 1, "{stage}");
    assert_eq!(a.events.popup_done, 0, "{stage}");
    std::mem::take(&mut a.events.pointer_events)
}

fn assert_motion(events: &[wl_pointer::Event], time: u32, position: (f64, f64)) {
    let [
        Motion {
            time: t,
            surface_x,
            surface_y,
        },
        Frame,
    ] = events
    else {
        panic!("期望一次移动及帧结束，收到 {events:?}");
    };
    assert_eq!((*t, *surface_x, *surface_y), (time, position.0, position.1));
}

// 每次按放各有且仅有一个按钮事件和一帧。序号不得沿用之前的输入或菜单抓取。
fn click(
    a: &mut TestClient,
    d: &mut Display<NestedCompositor>,
    s: &mut NestedCompositor,
    time: u32,
    button: u32,
    prior: u32,
    handoff: u32,
) -> u32 {
    s.handle_pointer_button(button, ButtonState::Pressed, time);
    let press = collect(a, d, s, "按下");
    let [
        Button {
            button: code,
            state: Value(Wire::Pressed),
            serial: down,
            time: t,
            ..
        },
        Frame,
    ] = press[..]
    else {
        panic!("按下事件不符 {press:?}")
    };
    assert_eq!((code, t), (button, time));
    assert_ne!(down, prior);
    assert_ne!(down, handoff);
    s.handle_pointer_button(button, ButtonState::Released, time + 1);
    let release = collect(a, d, s, "释放");
    let [
        Button {
            button: code,
            state: Value(Wire::Released),
            serial: up,
            time: t,
            ..
        },
        Frame,
    ] = release[..]
    else {
        panic!("释放事件不符 {release:?}")
    };
    assert_eq!((code, t), (button, time + 1));
    assert_ne!(up, down);
    assert_ne!(up, handoff);
    assert!(collect(a, d, s, "点击后静默").is_empty());
    up
}

fn map_window(c: &TestClient, win: &PointerWindow, (w, h): (i32, i32)) {
    win.1.set_window_geometry(0, 0, w, h);
    win.0.attach(Some(&c.shm_buffer(w, h)), 0, 0);
    win.0.damage(0, 0, w, h);
    win.0.commit();
}

fn split_clients(
    d: &mut Display<NestedCompositor>,
    s: &mut NestedCompositor,
) -> ([(TestClient, PointerWindow); 2], PeerEof) {
    fn setup(
        mut c: TestClient,
        d: &mut Display<NestedCompositor>,
        s: &mut NestedCompositor,
    ) -> (TestClient, PointerWindow) {
        let seat = c.events.seat.as_ref().unwrap();
        seat.get_pointer(&c.queue.handle(), ());
        seat.get_keyboard(&c.queue.handle(), ());
        let win = c.frame_window(d, s);
        map_window(&c, &win, *c.events.sizes.last().unwrap());
        c.sync_frames(d, s);
        (c, win)
    }

    s.config.animation.enabled = false;
    alt(s, XKB_KEY_G);
    let a = TestClient::connect_with_frames(d, s, true);
    let (mut a, first) = setup(a, d, s);
    let (b, watch) = TestClient::connect_watched(d, s, true);
    let (mut b, second) = setup(b, d, s);
    alt(s, XKB_KEY_S);
    alt(s, XKB_KEY_1);

    // 800×600 双栏各内缩 8 像素。按客户端实际收到的尺寸映射，确保弹窗交叠。
    for (c, win) in [(&mut a, &first), (&mut b, &second)] {
        c.sync_frames(d, s);
        let (w, h) = *c.events.sizes.last().unwrap();
        assert_eq!((w, h), (384, 584));
        map_window(c, win, (w, h));
        c.sync_frames(d, s);
    }
    ([(a, first), (b, second)], watch)
}

struct Menu {
    surface: wl_surface::WlSurface,
    shell: xdg_surface::XdgSurface,
    popup: xdg_popup::XdgPopup,
}

fn grab_menu(a: &TestClient, first: &PointerWindow, serial: u32) -> Menu {
    let q = a.queue.handle();
    let pos = a.events.shell.as_ref().unwrap().create_positioner(&q, ());
    pos.set_size(64, 24);
    pos.set_anchor_rect(92, 112, 1, 1);
    pos.set_anchor(xdg_positioner::Anchor::TopLeft);
    pos.set_gravity(xdg_positioner::Gravity::BottomRight);
    let (surface, shell) = a.xdg_surface();
    let popup = shell.get_popup(Some(&first.1), &pos, &q, ());
    popup.grab(a.events.seat.as_ref().unwrap(), serial);
    pos.destroy();
    Menu {
        surface,
        shell,
        popup,
    }
}

// 先实际交接到 A 的首个菜单再收起，下一次抓取必须使用新的按下号。
fn close_first_menu(
    d: &mut Display<NestedCompositor>,
    s: &mut NestedCompositor,
    a: &mut TestClient,
    b: &mut TestClient,
    first: &PointerWindow,
    serial: u32,
) {
    let Menu {
        surface,
        shell,
        popup,
    } = grab_menu(a, first, serial);
    a.sync_frames(d, s);
    surface.commit();
    a.sync_frames(d, s);
    assert_eq!(a.events.popup_geometry, [(92, 112, 64, 24)]);
    a.sync_frames(d, s);
    surface.attach(Some(&a.shm_buffer(64, 24)), 0, 0);
    surface.damage(0, 0, 64, 24);
    surface.commit();
    a.sync_frames(d, s);
    b.sync_frames(d, s);

    let [
        Button {
            button: 273,
            time: 2,
            ..
        },
        Frame,
        Button {
            button: 273,
            time: 3,
            state: Value(Wire::Released),
            ..
        },
        Frame,
        Motion { .. },
        Frame,
        Leave { surface: from, .. },
        Frame,
        Enter { surface: to, .. },
        Frame,
    ] = &a.events.pointer_events[..]
    else {
        panic!("首次菜单交接异常 {:?}", a.events.pointer_events)
    };
    assert_eq!(from, &first.0);
    assert_eq!(to, &surface);
    assert_eq!(a.events.popup_done, 0);
    popup.destroy();
    shell.destroy();
    surface.destroy();
    a.sync_frames(d, s);
    b.sync_frames(d, s);
}

// B 的无抓弹窗从右栏跨过分隔条，与 A 的按压移动相交。
// 保留所有相关代理至断连，显销场景仅提前销毁弹窗角色。
struct PeerPopup {
    role: xdg_popup::XdgPopup,
    shell: xdg_surface::XdgSurface,
    surface: wl_surface::WlSurface,
    _child: wl_surface::WlSurface,
    _subsurface: WlSubsurface,
    _registry: wl_registry::WlRegistry,
    _bind: SubcompositorBind,
    _queue: QueueHandle<ClientEvents>,
}

fn prepare_regrab(
    d: &mut Display<NestedCompositor>,
    s: &mut NestedCompositor,
    a: &mut TestClient,
    b: &mut TestClient,
    second: &PointerWindow,
    old_serial: u32,
) -> (u32, PeerPopup) {
    let qb = b.queue.handle();
    let bind_b = SubcompositorBind::default();
    let registry = b.conn.display().get_registry(&qb, bind_b.clone());
    b.sync_frames(d, s);
    let aux = b
        .events
        .compositor
        .as_ref()
        .unwrap()
        .create_surface(&qb, ());
    let three = bind_b
        .0
        .get()
        .unwrap()
        .get_subsurface(&aux, &second.0, &qb, TestPixel);
    let pos = b.events.shell.as_ref().unwrap().create_positioner(&qb, ());
    pos.set_size(144, 48);
    pos.set_anchor_rect(0, 112, 1, 1);
    pos.set_anchor(xdg_positioner::Anchor::TopLeft);
    pos.set_gravity(xdg_positioner::Gravity::BottomLeft);
    let (tip, tip_shell) = b.xdg_surface();
    let tip_role = tip_shell.get_popup(Some(&second.1), &pos, &qb, ());
    pos.destroy();
    tip.commit();
    b.sync_frames(d, s);
    assert_eq!(b.events.popup_geometry, [(-144, 112, 144, 48)]);
    b.sync_frames(d, s);
    tip.attach(Some(&b.shm_buffer(144, 48)), 0, 0);
    tip.damage(0, 0, 144, 48);
    tip.commit();
    b.sync_frames(d, s);
    a.sync_frames(d, s);
    s.handle_pointer_motion((100., 120.).into(), 10);
    a.sync_frames(d, s);
    b.sync_frames(d, s);
    assert_eq!(a.events.popup_done, 0);
    assert!(a.events.pointer_events.iter().all(
        |event| !matches!(event, Button { .. }) || matches!(event, Button { time: 2 | 3, .. })
    ));
    assert_eq!(
        a.events
            .pointer_events
            .iter()
            .filter(|e| matches!(e, Button { .. }))
            .count(),
        2
    );
    a.events.pointer_events.clear();
    b.events.pointer_events.clear();
    s.handle_pointer_button(273, ButtonState::Pressed, 11);
    a.sync_frames(d, s);
    let [
        Button {
            serial,
            button: 273,
            state: Value(Wire::Pressed),
            ..
        },
        Frame,
    ] = a.events.pointer_events[..]
    else {
        panic!("未收到第二次按下")
    };
    assert_ne!(serial, old_serial);
    s.handle_pointer_motion((320., 132.).into(), 12);
    a.sync_frames(d, s);
    b.sync_frames(d, s);
    let [Button { time: 11, .. }, Frame, motion @ ..] = &a.events.pointer_events[..] else {
        panic!("按压后移动的事件顺序不符 {:?}", a.events.pointer_events);
    };
    assert_motion(motion, 12, (312., 124.));
    a.events.pointer_events.clear();
    let empty = b
        .events
        .compositor
        .as_ref()
        .unwrap()
        .create_region(&qb, TestPixel);
    tip.set_input_region(Some(&empty));
    empty.destroy();
    deferred_batch(d, s, b, &three, &tip);
    a.sync_frames(d, s);
    b.sync_frames(d, s);
    assert_eq!(b.events.popup_done, 0);
    (
        serial,
        PeerPopup {
            role: tip_role,
            shell: tip_shell,
            surface: tip,
            _child: aux,
            _subsurface: three,
            _registry: registry,
            _bind: bind_b,
            _queue: qb,
        },
    )
}

fn online(d: &Display<NestedCompositor>, id: &WlClientId) -> bool {
    d.handle()
        .backend_handle()
        .get_client_data(id.clone())
        .is_ok()
}

// 先确认 B 显销角色的请求已执行，A/B 均在线。单独取完这次事件，
// 避免把它的同位移动误算到稍后的 EOF。
fn destroy_peer_popup(
    d: &mut Display<NestedCompositor>,
    s: &mut NestedCompositor,
    a: &mut TestClient,
    b: &mut TestClient,
    second: &PointerWindow,
    peer: &PeerPopup,
) {
    assert!(peer.role.is_alive() && peer.shell.is_alive() && peer.surface.is_alive());
    s.retarget_time = crate::host::RetargetTime::new(|| 12);
    let barrier = b.events.barrier + 1;
    peer.role.destroy();
    b.conn
        .display()
        .sync(&b.queue.handle(), CallbackTag::Barrier(barrier));
    b.conn.flush().unwrap();
    d.dispatch_clients(s).unwrap();
    assert!(online(d, &b.server_id));
    assert!(online(d, &a.server_id));
    s.finish_removals().unwrap();
    s.flush_content_pointer();
    d.backend().flush(Some(b.server_id.clone())).unwrap();
    b.receive_pending();
    assert_eq!(b.events.barrier, barrier);
    assert_eq!(b.events.popup_done, 0);
    assert!(b.events.pointer_events.is_empty());
    assert!(peer.shell.is_alive() && peer.surface.is_alive() && second.0.is_alive());
    let tip_events = collect(a, d, s, "显式销毁 B 的弹窗");
    assert_motion(&tip_events, 12, (312., 124.));
}

fn continue_menu(exit: PeerExit) {
    use ButtonState::{Pressed, Released};

    let regrab = !matches!(exit, PeerExit::RootOnly);
    let (mut d, mut s) = server();
    let ([(mut a, first), (mut b, second)], watch) = split_clients(&mut d, &mut s);
    // 两个独立子面分别在菜单首次提交和附着缓冲时撤销角色。
    let q = a.queue.handle();
    let bind = SubcompositorBind::default();
    let _registry = a.conn.display().get_registry(&q, bind.clone());
    a.sync_frames(&mut d, &mut s);
    let sub = bind.0.get().unwrap();
    let [(child_one, one), (child_two, two)] = std::array::from_fn(|_| {
        let child = a.events.compositor.as_ref().unwrap().create_surface(&q, ());
        let role = sub.get_subsurface(&child, &first.0, &q, TestPixel);
        (child, role)
    });
    a.sync_frames(&mut d, &mut s);
    s.handle_pointer_motion((100., 120.).into(), 1);
    for c in [&mut a, &mut b] {
        c.sync_frames(&mut d, &mut s);
        c.events.pointer_events.clear();
    }
    s.handle_pointer_button(273, Pressed, 2);
    a.sync_frames(&mut d, &mut s);
    let [
        Button {
            button: 273,
            state: Value(Wire::Pressed),
            serial,
            ..
        },
        Frame,
    ] = a.events.pointer_events[..]
    else {
        panic!("缺少 A 的菜单按下号")
    };
    s.handle_pointer_button(273, Released, 3);

    let (serial, peer_popup) = if regrab {
        close_first_menu(&mut d, &mut s, &mut a, &mut b, &first, serial);
        let (next, peer) = prepare_regrab(&mut d, &mut s, &mut a, &mut b, &second, serial);
        (next, Some(peer))
    } else {
        // 指针停在 B 的根上，A 仍使用先前的有效按下号请求抓取。
        s.handle_pointer_motion((600., 120.).into(), 4);
        b.sync_frames(&mut d, &mut s);
        assert!(matches!(&b.events.pointer_events[..],
            [Enter { surface, .. }, Frame] if surface == &second.0
        ));
        b.events.pointer_events.clear();
        let released = collect(&mut a, &mut d, &mut s, "静止指针交接");
        assert!(matches!(&released[..], [
            Button { time: 2, .. }, Frame,
            Button { button: 273, time: 3, state: Value(Wire::Released), .. }, Frame,
            Leave { surface, .. }, Frame
        ] if surface == &first.0));
        (serial, None)
    };

    let menu = grab_menu(&a, &first, serial);
    let Menu {
        popup,
        shell,
        surface,
    } = &menu;
    a.sync_frames(&mut d, &mut s);
    if regrab {
        s.handle_pointer_button(273, Released, 13);
        let release = collect(&mut a, &mut d, &mut s, "重新抓取后松键");
        assert!(matches!(&release[..], [
            Button { button: 273, time: 13, state: Value(Wire::Released), serial: up, .. }, Frame
        ] if *up != serial));
        b.sync_frames(&mut d, &mut s);
    }
    let before = a.events.configures;
    deferred_batch(&mut d, &mut s, &mut a, &one, surface);
    assert_eq!(a.events.configures, before + 1);

    assert_eq!(a.events.popup_geometry.len(), if regrab { 2 } else { 1 });
    assert_eq!(a.events.popup_geometry.last(), Some(&(92, 112, 64, 24)));
    a.sync_frames(&mut d, &mut s);
    b.sync_frames(&mut d, &mut s);
    shell.set_window_geometry(0, 0, 64, 24);
    surface.attach(Some(&a.shm_buffer(64, 24)), 0, 0);
    surface.damage(0, 0, 64, 24);
    deferred_batch(&mut d, &mut s, &mut a, &two, surface);
    b.sync_frames(&mut d, &mut s);
    a.sync_frames(&mut d, &mut s);
    assert_eq!((a.events.popup_done, b.events.popup_done), (0, 0));

    assert!(child_one.is_alive() && child_two.is_alive());
    assert!(a.events.pointer_events.is_empty() && b.events.pointer_events.is_empty());

    if matches!(exit, PeerExit::DestroyPopupFirst) {
        let peer = peer_popup.as_ref().expect("B 已映射无抓弹窗");
        destroy_peer_popup(&mut d, &mut s, &mut a, &mut b, &second, peer);
        assert!(popup.is_alive() && surface.is_alive());
        assert!(collect(&mut a, &mut d, &mut s, "显销后静默").is_empty());
    }

    // 单轮派发后、结算前，按原连接代查表。请求数为零也可能已经处理 EOF。
    let id_a = a.server_id.clone();
    let id_b = b.server_id.clone();
    assert_ne!(id_a, id_b);
    assert!(online(&d, &id_a));
    assert!(online(&d, &id_b));
    s.retarget_time = crate::host::RetargetTime::new(|| 15);
    drop((peer_popup, second, b));
    assert_eq!(watch.peer, id_b);
    watch.wait(&d);
    d.dispatch_clients(&mut s).unwrap();
    assert!(!online(&d, &id_b));
    assert!(online(&d, &id_a));
    s.finish_removals().unwrap();
    s.flush_content_pointer();
    let eof = collect(&mut a, &mut d, &mut s, "B 断连");
    if regrab {
        assert_motion(&eof, 15, (312., 124.));
    } else {
        assert!(eof.is_empty());
    }
    assert!(collect(&mut a, &mut d, &mut s, "断连后静默").is_empty());

    check_menu_and_root(&mut d, &mut s, &mut a, &first, menu, serial, regrab);
    assert!(!online(&d, &id_b));
    assert!(online(&d, &id_a));
}

// 先在菜单按放左键并再次移动，再主动收起菜单，在原根窗口按放右键。
fn check_menu_and_root(
    d: &mut Display<NestedCompositor>,
    s: &mut NestedCompositor,
    a: &mut TestClient,
    first: &PointerWindow,
    menu: Menu,
    serial: u32,
    regrab: bool,
) {
    let Menu {
        surface,
        shell,
        popup,
    } = menu;
    s.handle_pointer_motion((110., 130.).into(), 20);
    let moved = collect(a, d, s, "进入菜单");
    let focus = if regrab {
        let [
            Leave {
                surface: from,
                serial: leave,
                ..
            },
            Frame,
            rest @ ..,
        ] = &moved[..]
        else {
            panic!("缺少根窗口离开事件")
        };
        assert_eq!(from, &first.0);
        assert!(matches!(rest, [Enter { serial, .. }, Frame] if serial == leave));
        rest
    } else {
        &moved[..]
    };
    let [
        Enter {
            surface: to,
            serial: entered,
            surface_x,
            surface_y,
            ..
        },
        Frame,
    ] = focus
    else {
        panic!("缺少菜单进入事件")
    };
    assert_eq!(to, &surface);
    assert_eq!((*surface_x, *surface_y), (10., 10.));
    assert_ne!(*entered, serial);
    let menu_up = click(a, d, s, 21, 272, *entered, serial);
    assert!(popup.is_alive() && surface.is_alive());
    s.handle_pointer_motion((112., 132.).into(), 23);
    let inside = collect(a, d, s, "菜单仍可用");
    assert_motion(&inside, 23, (12., 12.));

    // 留住 surface 代理，等 Leave 验证完再销毁。
    popup.destroy();
    let closed = collect(a, d, s, "收起菜单");
    let [
        Leave { surface: from, .. },
        Frame,
        Enter {
            surface: to,
            surface_x,
            surface_y,
            ..
        },
        Frame,
    ] = &closed[..]
    else {
        panic!("收起菜单应只从菜单切回根窗口一次 {closed:?}")
    };
    assert_eq!(from, &surface);
    assert_eq!(to, &first.0);
    assert_eq!((*surface_x, *surface_y), (104., 124.));
    shell.destroy();
    surface.destroy();
    assert!(collect(a, d, s, "销毁菜单表面").is_empty());
    s.handle_pointer_motion((112., 122.).into(), 24);
    let root = collect(a, d, s, "根窗口移动");
    assert_motion(&root, 24, (104., 114.));
    click(a, d, s, 25, 273, menu_up, serial);
}
