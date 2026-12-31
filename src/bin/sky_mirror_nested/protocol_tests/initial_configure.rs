//! 真实 socketpair 分段握手。每例独占 Display 和连接，退出时随作用域释放。
use super::*;
use keyboard_balance::BlurEvent::{Configure, Top};
use smithay::wayland::shell::xdg::XdgToplevelSurfaceData;
use wayland_client::{Proxy, WEnum::Value};
use zxdg_toplevel_decoration_v1::Mode;

fn role(c: &TestClient) -> PointerWindow {
    let (root, shell) = c.xdg_surface();
    let top = shell.get_toplevel(&c.queue.handle(), ());
    (root, shell, top)
}

// 在屏障处同时查客户实收和服务器待确认队列，防止仅延后 flush 掩盖提前排队。
fn waiting(c: &TestClient, w: &ManagedWindow) {
    assert_eq!(c.events.configures, 0);
    assert!(c.events.sizes.is_empty() && c.events.decoration_modes.is_empty());
    assert!(w.last_configured_size.is_none() && w.last_configured_activated.is_none());
    assert!(w.placement_stamp.is_none() && w.pending_buffer.is_none());
    with_states(w.toplevel.wl_surface(), |states| {
        let role = states
            .data_map
            .get::<XdgToplevelSurfaceData>()
            .unwrap()
            .lock()
            .unwrap();
        assert!(!role.initial_configure_sent && role.pending_configures().is_empty());
    });
}

#[test]
fn first_empty_commit_replies_once_before_ack_and_shm() {
    for props in [false, true] {
        let (mut d, mut s) = server();
        alt(&mut s, XKB_KEY_G);
        let mut c = TestClient::connect(&mut d, &mut s);
        c.events.manual_ack = true;
        c.events.blur_trace = Some(Vec::new());
        let (root, shell, top) = role(&c);
        if props {
            top.set_title("首配".into());
            top.set_app_id("test.initial".into());
        }
        assert!(c.sync_frames(&mut d, &mut s).is_empty());
        let id = s.core.compositor.focus.window.unwrap();
        let w = &s.windows[&id];
        assert_eq!(w._client_id.as_ref(), Some(&c.server_id));
        assert_eq!(w.surface_id.protocol_id(), root.id().protocol_id());
        assert_eq!(
            w.toplevel.xdg_toplevel().id().protocol_id(),
            top.id().protocol_id()
        );
        waiting(&c, w);

        root.commit();
        assert!(c.sync_frames(&mut d, &mut s).is_empty());
        let serial = c.events.last_configure.unwrap();
        assert!(matches!(c.events.blur_trace.as_deref().unwrap(),
            [Top(t, (384, 284), true), Configure(x, n)] if t == &top && x == &shell && *n == serial));
        let check = |s: &NestedCompositor, acked: bool, committed: bool| {
            let w = &s.windows[&id];
            assert_eq!(s.surface_to_window[&w.surface_id], id);
            assert_eq!(s.toplevel_to_window[&w.toplevel.xdg_toplevel().id()], id);
            assert_eq!(w.pending_buffer.is_some(), committed);
            with_states(w.toplevel.wl_surface(), |st| {
                let r = st
                    .data_map
                    .get::<XdgToplevelSurfaceData>()
                    .unwrap()
                    .lock()
                    .unwrap();
                assert!(r.initial_configure_sent);
                assert_eq!(r.configure_serial, acked.then_some(Serial::from(serial)));
                assert_eq!(r.current_serial, committed.then_some(Serial::from(serial)));
                if acked {
                    assert!(r.pending_configures().is_empty());
                } else {
                    assert_eq!(r.pending_configures().len(), 1);
                    assert_eq!(r.pending_configures()[0].serial, Serial::from(serial));
                }
            });
        };
        check(&s, false, false);
        shell.ack_configure(serial);
        assert!(c.sync_frames(&mut d, &mut s).is_empty());
        check(&s, true, false);
        let pixel = c.shm_buffer(384, 284);
        root.attach(Some(&pixel), 0, 0);
        assert!(c.sync_frames(&mut d, &mut s).is_empty());
        check(&s, true, false);
        root.commit();
        assert!(c.sync_frames(&mut d, &mut s).is_empty());
        check(&s, true, true);
        assert_eq!(
            s.windows[&id]
                .pending_buffer
                .as_ref()
                .unwrap()
                .id()
                .protocol_id(),
            pixel.id().protocol_id()
        );
        root.commit();
        assert!(c.sync_frames(&mut d, &mut s).is_empty());
        assert_eq!(c.events.configures, 1);
    }
}

#[test]
fn decoration_and_positive_requests_respect_the_initial_commit_only() {
    let (mut d, mut s) = server();
    let mut c = TestClient::connect(&mut d, &mut s);
    let (root, _, top) = role(&c);
    let decoration = c
        .events
        .decorations
        .as_ref()
        .unwrap()
        .get_toplevel_decoration(&top, &c.queue.handle(), ());
    decoration.set_mode(Mode::ClientSide);
    decoration.unset_mode();
    top.set_maximized();
    top.set_fullscreen(None);
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
    waiting(&c, &s.windows[&s.core.compositor.focus.window.unwrap()]);
    root.commit();
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
    assert_eq!(c.events.decoration_modes, [Value(Mode::ServerSide)]);
    assert_eq!(c.events.configures, 1);

    // 尚未挂图，策略未变，独立请求仍应各有新回复。
    for request in 0..4 {
        let old = c.events.last_configure;
        match request {
            0 => decoration.set_mode(Mode::ClientSide),
            1 => decoration.unset_mode(),
            2 => top.set_maximized(),
            _ => top.set_fullscreen(None),
        }
        assert!(c.sync_frames(&mut d, &mut s).is_empty());
        assert_eq!(c.events.configures, request + 2);
        assert_ne!(c.events.last_configure, old);
    }
}

#[test]
fn hidden_first_commit_uses_latest_bounds_without_stealing_focus() {
    let (mut d, mut s) = server();
    alt(&mut s, XKB_KEY_F);
    let mut a = TestClient::connect(&mut d, &mut s);
    let (root, _, _) = role(&a);
    a.sync_frames(&mut d, &mut s);
    let id = s.core.compositor.focus.window.unwrap();
    let mut b = TestClient::connect(&mut d, &mut s);
    let _other = b.frame_window(&mut d, &mut s);
    let focus = s.core.compositor.focus;
    let keyboard = s.seat.get_keyboard().unwrap();
    let target = keyboard.current_focus().unwrap();
    assert_ne!(focus.window, Some(id));
    s.resize_host((1000, 700).into());
    s.sync_layout_and_configure();
    b.sync_frames(&mut d, &mut s);
    assert_eq!(b.events.sizes.last(), Some(&(984, 684)));
    let count = b.events.configures;
    a.sync_frames(&mut d, &mut s);
    waiting(&a, &s.windows[&id]);
    root.commit();
    a.sync_frames(&mut d, &mut s);
    assert_eq!(a.events.sizes, [(984, 684)]);
    assert_eq!(a.events.configures, 1);
    assert!(!a.events.activated);
    b.sync_frames(&mut d, &mut s);
    assert_eq!(b.events.configures, count);
    assert_eq!(s.core.compositor.focus, focus);
    assert_eq!(keyboard.current_focus(), Some(target));
    s.resize_host((800, 600).into());
    a.sync_frames(&mut d, &mut s);
    assert_eq!(a.events.sizes, [(984, 684), (784, 584)]);
}

#[test]
fn destroyed_uncommitted_role_cannot_publish_for_a_replacement() {
    let (mut d, mut s) = server();
    let mut c = TestClient::connect(&mut d, &mut s);
    let (root, shell, top) = role(&c);
    c.sync_frames(&mut d, &mut s);
    let id = s.core.compositor.focus.window.unwrap();
    top.destroy();
    shell.destroy();
    root.destroy();
    c.sync_frames(&mut d, &mut s);
    assert!(!s.windows.contains_key(&id) && !s.core.registry.is_alive(id));
    assert_eq!(c.events.configures, 0);
    c.frame_window(&mut d, &mut s);
    assert_ne!(s.core.compositor.focus.window, Some(id));
    assert_eq!(c.events.configures, 1);
}

#[test]
fn disconnect_before_initial_commit_discards_only_that_role() {
    let (mut d, mut s) = server();
    let (mut a, watch) = TestClient::connect_watched(&mut d, &mut s, false);
    let window = role(&a);
    a.sync_frames(&mut d, &mut s);
    let id = s.core.compositor.focus.window.unwrap();
    let mut b = TestClient::connect(&mut d, &mut s);
    let (root, _, _) = role(&b);
    b.sync_frames(&mut d, &mut s);
    let survivor = s.core.compositor.focus.window.unwrap();
    assert_ne!(id, survivor);
    let peer = a.server_id.clone();
    drop((window, a));
    b.receive_peer_eof(&mut d, &mut s, &peer, watch);
    s.prune_disconnected_windows();
    assert!(!s.windows.contains_key(&id) && !s.core.registry.is_alive(id));
    waiting(&b, &s.windows[&survivor]);
    root.commit();
    b.sync_frames(&mut d, &mut s);
    assert_eq!(b.events.configures, 1);
    assert!(b.events.activated);
}

#[test]
fn refused_role_cannot_bypass_admission_with_mode_requests() {
    let (mut d, mut s) = server();
    s.core.registry.set_next_id(WindowId::MAX);
    let mut c = TestClient::connect(&mut d, &mut s);
    let (root, _, top) = role(&c);
    top.set_maximized();
    top.set_fullscreen(None);
    root.commit();
    c.sync_frames(&mut d, &mut s);
    assert!(
        s.windows.is_empty() && s.surface_to_window.is_empty() && s.toplevel_to_window.is_empty()
    );
    assert_eq!(c.events.configures, 0);
    assert!(c.events.sizes.is_empty());
}

// 两种取消请求分别经真实协议派发。若沿用空默认处理，首配后的独立请求收不到配置对。
#[test]
fn unset_maximized_replies_across_initial_commit_and_remap() {
    check_unset(xdg_toplevel::XdgToplevel::unset_maximized);
}

#[test]
fn unset_fullscreen_replies_across_initial_commit_and_remap() {
    check_unset(xdg_toplevel::XdgToplevel::unset_fullscreen);
}

fn check_unset(unset: fn(&xdg_toplevel::XdgToplevel)) {
    fn serials(w: &ManagedWindow) -> (Vec<Serial>, Option<Serial>, Option<Serial>) {
        with_states(w.toplevel.wl_surface(), |states| {
            let role = states
                .data_map
                .get::<XdgToplevelSurfaceData>()
                .unwrap()
                .lock()
                .unwrap();
            (
                role.pending_configures().iter().map(|p| p.serial).collect(),
                role.configure_serial,
                role.current_serial,
            )
        })
    }

    let (mut d, mut s) = server();
    alt(&mut s, XKB_KEY_G);
    let mut c = TestClient::connect(&mut d, &mut s);
    c.events.manual_ack = true;
    c.events.blur_trace = Some(Vec::new());
    c.events.mode_states = Some(Vec::new());
    let (root, shell, top) = role(&c);
    unset(&top);
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
    let id = s.core.compositor.focus.window.unwrap();
    waiting(&c, &s.windows[&id]);

    let quiet = |c: &mut TestClient, d: &mut _, s: &mut NestedCompositor| {
        assert!(c.sync_frames(d, s).is_empty());
        assert!(c.events.blur_trace.as_ref().unwrap().is_empty());
        assert!(serials(&s.windows[&id]).0.is_empty());
    };
    let mut seen = HashSet::new();
    let mut reply = |c: &mut TestClient, d: &mut _, s: &mut NestedCompositor, phase: &str| {
        assert!(c.sync_frames(d, s).is_empty());
        let (pending, _, current) = serials(&s.windows[&id]);
        let events = std::mem::take(c.events.blur_trace.as_mut().unwrap());
        let [Top(t, (384, 284), true), Configure(x, n)] = events.as_slice() else {
            panic!("{phase} 缺少唯一普通态配置对或顺序错误: {events:?}, pending={pending:?}");
        };
        assert_eq!((t, x), (&top, &shell));
        assert_eq!(
            std::mem::take(c.events.mode_states.as_mut().unwrap()),
            (xdg_toplevel::State::Activated as u32).to_ne_bytes()
        );
        assert!(seen.insert(*n), "{phase} 重用序号 {n}");
        let serial = Serial::from(*n);
        assert_eq!(pending, [serial]);
        shell.ack_configure(*n);
        quiet(c, d, s);
        // ACK 清理待确认项，只有后续根提交才采纳该配置。
        assert_eq!(serials(&s.windows[&id]), (vec![], Some(serial), current));
        serial
    };

    root.commit();
    reply(&mut c, &mut d, &mut s, "首空交");
    unset(&top);
    let first = reply(&mut c, &mut d, &mut s, "首配未挂图");
    assert!(s.windows[&id].pending_buffer.is_none());
    let map = |c: &mut TestClient, d: &mut _, s: &mut NestedCompositor, serial| {
        let pixel = c.shm_buffer(384, 284);
        root.attach(Some(&pixel), 0, 0);
        root.commit();
        quiet(c, d, s);
        let w = &s.windows[&id];
        assert_eq!(serials(w).2, Some(serial));
        assert_eq!(
            w.pending_buffer.as_ref().unwrap().id().protocol_id(),
            pixel.id().protocol_id()
        );
        assert!(s.pointer_window(id).is_some());
    };
    map(&mut c, &mut d, &mut s, first);

    // ACK 和静默屏障隔开两次同值请求，不能按配置内容去重。
    for phase in ["已挂图", "已挂图重复"] {
        unset(&top);
        reply(&mut c, &mut d, &mut s, phase);
    }

    root.attach(None, 0, 0);
    root.commit();
    quiet(&mut c, &mut d, &mut s);
    assert!(s.windows[&id].explicitly_unmapped && s.windows[&id].remap_armed);
    unset(&top);
    let ordinary = reply(&mut c, &mut d, &mut s, "解映间隙");
    assert!(s.windows[&id].remap_armed && s.pointer_window(id).is_none());

    // 普通回复 S 不替代空交后的 R，也不能在实际挂图之前恢复输入资格。
    root.commit();
    let remap = reply(&mut c, &mut d, &mut s, "重挂空交");
    assert_ne!(remap, ordinary);
    assert!(!s.windows[&id].remap_armed && s.pointer_window(id).is_none());
    root.commit();
    quiet(&mut c, &mut d, &mut s);
    assert_eq!(serials(&s.windows[&id]).2, Some(remap));
    unset(&top);
    let latest = reply(&mut c, &mut d, &mut s, "重挂待图");
    assert!(s.pointer_window(id).is_none());
    map(&mut c, &mut d, &mut s, latest);
    unset(&top);
    reply(&mut c, &mut d, &mut s, "重挂后");
}
