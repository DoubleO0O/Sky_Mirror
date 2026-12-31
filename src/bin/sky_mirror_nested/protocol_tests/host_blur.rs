// 只在这一组受控 socketpair 上启用。每条连接只绑定一份键盘，原样保留
// enter、leave、modifiers 和 key，连同配置按客户端实收顺序检查。
#[derive(Debug)]
pub(super) enum BlurEvent {
    Top(xdg_toplevel::XdgToplevel, (i32, i32), bool),
    Configure(xdg_surface::XdgSurface, u32),
    Keyboard(wl_keyboard::Event),
}

// 首个屏障收齐本段，第二个排完客户端即时 ACK。迟到事件不可混进下一段。
fn blur_phase(
    c: &mut TestClient,
    d: &mut Display<NestedCompositor>,
    s: &mut NestedCompositor,
) -> Vec<BlurEvent> {
    assert!(c.sync_frames(d, s).is_empty());
    let events = std::mem::take(c.events.blur_trace.as_mut().unwrap());
    let pointers = c.events.pointer_events.len();
    assert!(c.sync_frames(d, s).is_empty());
    let late = c.events.blur_trace.as_ref().unwrap();
    assert!(late.is_empty(), "屏障后迟到事件 {late:?}");
    assert_eq!(c.events.pointer_events.len(), pointers);
    assert_eq!(c.events.closes, 0);
    events
}

// 用建窗时的完整代理核对配置对，再从同一服务端根只读最后 ACK。
// configure_serial 在 ACK 时更新，不能用仍停留在上次提交的 current_serial。
fn blur_configure<'a>(
    events: &'a [BlurEvent],
    root: &PointerWindow,
    window: &ManagedWindow,
    active: bool,
) -> &'a [BlurEvent] {
    use smithay::wayland::shell::xdg::XdgToplevelSurfaceData;

    let [
        BlurEvent::Top(top, size, activated),
        BlurEvent::Configure(xdg, serial),
        rest @ ..,
    ] = events
    else {
        panic!("配置对不完整 {events:?}");
    };
    assert_eq!((top, xdg), (&root.2, &root.1));
    assert_eq!((*size, *activated), ((384, 284), active));
    with_states(window.toplevel.wl_surface(), |states| {
        let role = states
            .data_map
            .get::<XdgToplevelSurfaceData>()
            .unwrap()
            .lock()
            .unwrap();
        assert_eq!(role.configure_serial, Some(Serial::from(*serial)));
        assert!(role.pending_configures().is_empty());
    });
    rest
}

#[test]
fn host_blur_two_roots_eof_restore() {
    use BlurEvent::{Keyboard, Top};
    use wayland_client::{Proxy, WEnum::Value};
    use wl_keyboard::Event as K;
    use wl_pointer::Event::{Enter, Frame, Leave};

    // 准备 A1 持指焦、B3 持键焦；B2 与 B3 同连接，协议号只在连接内比较。
    let (mut d, mut s) = server();
    alt(&mut s, XKB_KEY_G);
    let mut a = TestClient::connect_with_frames(&mut d, &mut s, true);
    let (mut b, watch) = TestClient::connect_watched(&mut d, &mut s, true);
    a.events.blur_trace = Some(Vec::new());
    b.events.blur_trace = Some(Vec::new());
    let _pa = a
        .events
        .seat
        .as_ref()
        .unwrap()
        .get_pointer(&a.queue.handle(), ());
    let ka = bind(&mut a);
    let kb = bind(&mut b);
    let mut map = |c: &mut TestClient| {
        let w = c.frame_window(&mut d, &mut s);
        attach_configured(c, &w.0);
        assert!(c.sync_frames(&mut d, &mut s).is_empty());
        w
    };
    let aw = map(&mut a);
    let b2 = map(&mut b);
    let b3 = map(&mut b);
    s.handle_pointer_motion((100., 120.).into(), 1);
    let p = s.seat.get_pointer().unwrap();
    let k = s.seat.get_keyboard().unwrap();
    let backend = d.handle().backend_handle();
    let dead = b.server_id.clone();
    assert_ne!(dead, a.server_id);
    {
        let a_setup = blur_phase(&mut a, &mut d, &mut s);
        let b_setup = blur_phase(&mut b, &mut d, &mut s);
        assert_eq!(s.windows.len(), 3);
        assert_eq!(s.surface_to_window.len(), 3);
        assert_eq!(s.toplevel_to_window.len(), 3);
        for (id, root, owner, setup) in [
            (1, &aw, &a.server_id, &a_setup),
            (2, &b2, &dead, &b_setup),
            (3, &b3, &dead, &b_setup),
        ] {
            let w = &s.windows[&id];
            let sid = w.toplevel.wl_surface().id();
            let tid = w.toplevel.xdg_toplevel().id();
            assert_eq!(w.window_id, id);
            assert_eq!(w._client_id.as_ref(), Some(owner));
            assert_eq!(w.surface_id, sid);
            assert_eq!(backend.get_client(sid.clone()).unwrap(), *owner);
            assert_eq!(backend.get_client(tid.clone()).unwrap(), *owner);
            assert_eq!(sid.protocol_id(), root.0.id().protocol_id());
            assert_eq!(tid.protocol_id(), root.2.id().protocol_id());
            assert_eq!(s.surface_to_window.get(&sid), Some(&id));
            assert_eq!(s.toplevel_to_window.get(&tid), Some(&id));
            // 不依赖遍历窗口的次序，也不把 B 最后一条配置当成 B3。
            let at = setup
                .iter()
                .rposition(|e| matches!(e, Top(top, ..) if top == &root.2))
                .unwrap();
            blur_configure(&setup[at..], root, w, id == 3);
        }
    }
    let survivor = s.windows[&1].surface_id.clone();
    let role = s.windows[&1].toplevel.xdg_toplevel().id();
    assert!(s.host_focused && !a.events.activated);
    assert_eq!(s.core.compositor.focus.window, Some(3));
    assert_eq!(p.current_focus().unwrap().id(), survivor);
    assert!(p.last_enter().is_some());
    assert_eq!(k.current_focus().unwrap().id(), s.windows[&3].surface_id);
    assert_eq!(k.last_enter().map(u32::from), b.events.enter_serial);
    assert_eq!(keys(&b, &kb).target.as_ref(), Some(&b3.0));
    assert!(keys(&b, &kb).held.is_empty());
    assert!(keys(&a, &ka).target.is_none());
    let (ac, bc) = (a.events.configures, b.events.configures);
    let (az, bz) = (a.events.sizes.len(), b.events.sizes.len());
    let m = a.events.pointer_events.len();
    let empty = |s: &NestedCompositor| {
        assert!(!s.host_focused && s.last_under.is_none());
        assert!(p.current_focus().is_none() && p.last_enter().is_none() && !p.is_grabbed());
        assert!(k.current_focus().is_none() && k.last_enter().is_none() && !k.is_grabbed());
    };

    // 失焦只撤销 B3 的激活和键焦。误发到 B2，或短暂换焦后又撤销，都必须失败。
    eprintln!("BLUR clear A={aw:?} B2={b2:?} B3={b3:?}");
    s.clear_host_focus();
    assert!(blur_phase(&mut a, &mut d, &mut s).is_empty());
    {
        let received = blur_phase(&mut b, &mut d, &mut s);
        let rest = blur_configure(&received, &b3, &s.windows[&3], false);
        assert!(
            matches!(rest, [Keyboard(K::Leave { surface, .. })] if surface == &b3.0),
            "{rest:?}"
        );
    }
    empty(&s);
    assert!(keys(&a, &ka).target.is_none() && keys(&b, &kb).target.is_none());
    assert!(!a.events.activated && !b.events.activated);
    assert!(a.events.key_edges.is_empty() && b.events.key_edges.is_empty());
    assert_eq!((a.events.configures, b.events.configures), (ac, bc + 1));
    assert_eq!(&b.events.sizes[bz..], &[(384, 284)]);
    assert!(
        matches!(&a.events.pointer_events[m..], [Leave { surface, .. }, Frame] if surface == &aw.0)
    );

    // 整连接 EOF，不显式销毁任一角色。只派发一次，先核离表和双根解绑，再结算尾批次。
    eprintln!("BLUR EOF {dead:?}");
    drop((kb, b2, b3, b));
    assert_eq!(watch.peer, dead);
    watch.wait(&d);
    d.dispatch_clients(&mut s).unwrap();
    assert!(backend.get_client_data(dead.clone()).is_err());
    assert!(backend.get_client_data(a.server_id.clone()).is_ok());
    assert!(s.tail.is_none() && s.cut_gate.is_none());
    assert_eq!(s.windows.len(), 1);
    assert_eq!(s.windows[&1].surface_id, survivor);
    assert_eq!(s.windows[&1].toplevel.xdg_toplevel().id(), role);
    assert_eq!(s.surface_to_window.len(), 1);
    assert_eq!(s.toplevel_to_window.len(), 1);
    assert_eq!(s.surface_to_window.get(&survivor), Some(&1));
    assert_eq!(s.toplevel_to_window.get(&role), Some(&1));
    assert!(s.core.registry.is_alive(1));
    for id in [2, 3] {
        assert!(!s.core.registry.is_alive(id));
    }
    assert_eq!(
        s.core.compositor.current_workspace().unwrap().window_ids(),
        [1]
    );
    empty(&s);
    s.finish_removals().unwrap();
    s.flush_content_pointer();
    assert!(blur_phase(&mut a, &mut d, &mut s).is_empty());
    empty(&s);
    assert!(!a.events.activated && keys(&a, &ka).target.is_none());
    assert!(a.events.key_edges.is_empty());
    assert_eq!((a.events.configures, a.events.sizes.len()), (ac, az));
    assert_eq!(a.events.pointer_events.len(), m + 2);

    // 不再移动指针。只允许 A1 一次激活、空键 enter、同号零修饰键和原位置重入。
    eprintln!("BLUR restore");
    s.restore_host_focus();
    let received = blur_phase(&mut a, &mut d, &mut s);
    let rest = blur_configure(&received, &aw, &s.windows[&1], true);
    let [
        Keyboard(K::Enter {
            serial,
            surface,
            keys: held,
            ..
        }),
        Keyboard(K::Modifiers {
            serial: mods,
            mods_depressed: 0,
            mods_latched: 0,
            mods_locked: 0,
            group: 0,
            ..
        }),
    ] = rest
    else {
        panic!("恢复键序异常 {rest:?}");
    };
    let enter = a.events.enter_serial.unwrap();
    assert_eq!(surface, &aw.0);
    assert!(held.is_empty());
    assert_eq!((*serial, *mods), (enter, enter));
    assert!(s.host_focused && a.events.activated);
    assert_eq!(a.events.configures, ac + 1);
    assert_eq!(&a.events.sizes[az..], &[(384, 284)]);
    assert_eq!(s.core.compositor.focus.window, Some(1));
    assert_eq!(k.current_focus().unwrap().id(), survivor);
    assert_eq!(k.last_enter(), Some(Serial::from(enter)));
    assert_eq!(keys(&a, &ka).target.as_ref(), Some(&aw.0));
    assert!(keys(&a, &ka).held.is_empty() && a.events.key_edges.is_empty());
    assert_eq!(keys(&a, &ka).mods, [0; 4]);
    assert_eq!(p.current_focus().unwrap().id(), survivor);
    let [
        Enter {
            serial,
            surface,
            surface_x,
            surface_y,
            ..
        },
        Frame,
    ] = &a.events.pointer_events[m + 2..]
    else {
        panic!("恢复时应只收到一次指针 enter 和 frame");
    };
    assert_eq!(surface, &aw.0);
    assert_eq!((*surface_x, *surface_y), (92., 112.));
    assert_eq!(p.last_enter(), Some(Serial::from(*serial)));

    // 最后一段不得夹入额外 leave/enter、修饰键或配置。A 连接随夹具退出关闭。
    eprintln!("BLUR key");
    input(&mut s, &[(X, D), (X, U)]);
    let received = blur_phase(&mut a, &mut d, &mut s);
    assert!(
        matches!(
            received.as_slice(),
            [
                Keyboard(K::Key {
                    key: 45,
                    state: Value(Down),
                    ..
                }),
                Keyboard(K::Key {
                    key: 45,
                    state: Value(Up),
                    ..
                })
            ]
        ),
        "{received:?}"
    );
    assert_eq!(a.events.key_edges, [(45, Down), (45, Up)]);
    assert!(keys(&a, &ka).held.is_empty());
    assert_eq!(keys(&a, &ka).target.as_ref(), Some(&aw.0));
    assert_eq!(a.events.enter_serial, Some(enter));
    assert_eq!(
        (a.events.configures, a.events.sizes.len()),
        (ac + 1, az + 1)
    );
    assert_eq!(a.events.pointer_events.len(), m + 4);
    assert!(backend.get_client_data(dead).is_err());
    assert!(backend.get_client_data(a.server_id.clone()).is_ok());
}
