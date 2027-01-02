//! 只跟踪本例的两个角色对象。父窗仍用原夹具自动 ACK。
mod reactive;
mod stack;
mod stationary;
use super::*;
use smithay::{
    backend::renderer::utils::with_renderer_surface_state, wayland::shell::xdg::XdgPopupSurfaceData,
};
use wayland_client::{Proxy, backend::ObjectId as ClientObject};

#[derive(Debug, PartialEq)]
pub(super) enum Wire {
    Token(ClientObject, u32),
    Geometry(ClientObject, (i32, i32, i32, i32)),
    Configure(ClientObject, u32),
}

struct Manual;

impl Dispatch<xdg_popup::XdgPopup, Manual> for ClientEvents {
    fn event(
        state: &mut Self,
        popup: &xdg_popup::XdgPopup,
        event: xdg_popup::Event,
        _: &Manual,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.popup_wire.push(match event {
            xdg_popup::Event::Repositioned { token } => Wire::Token(popup.id(), token),
            xdg_popup::Event::Configure {
                x,
                y,
                width,
                height,
            } => Wire::Geometry(popup.id(), (x, y, width, height)),
            other => panic!("弹窗意外退场或收到未知事件 {other:?}"),
        });
    }
}

impl Dispatch<xdg_surface::XdgSurface, Manual> for ClientEvents {
    fn event(
        state: &mut Self,
        surface: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        _: &Manual,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let xdg_surface::Event::Configure { serial } = event else {
            panic!("意外的 xdg_surface 事件");
        };
        state.popup_wire.push(Wire::Configure(surface.id(), serial));
    }
}

fn settle(c: &mut TestClient, d: &mut Display<NestedCompositor>, s: &mut NestedCompositor) {
    for _ in 0..2 {
        assert!(c.sync_frames(d, s).is_empty());
    }
}

fn serial(c: &TestClient) -> u32 {
    let Some(Wire::Configure(_, serial)) = c.events.popup_wire.last() else {
        panic!("缺少弹窗配置结尾");
    };
    *serial
}

#[test]
fn hidden_root_repositions_mapped_popup_before_split_returns() {
    exercise(Case::Fullscreen);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Case {
    Fullscreen,
    Covered,
    Outside,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase {
    Original,
    Hidden,
    Restored,
}

type Paint<'a> = dyn FnMut(&mut NestedCompositor, [WindowId; 2], Phase) + 'a;

fn exercise(case: Case) {
    run(case, |c, _| c.shm_buffer(384, 584), None);
}

// 只有独占离屏场提供绘制回调，两个栈场沿用普通协议入口。
#[cfg(target_os = "linux")]
pub(super) fn exercise_offscreen(
    root_buffer: fn(&TestClient, bool) -> wayland_client::protocol::wl_buffer::WlBuffer,
    paint: &mut Paint<'_>,
) {
    run(Case::Fullscreen, root_buffer, Some(paint));
}

fn run(
    case: Case,
    root_buffer: fn(&TestClient, bool) -> wayland_client::protocol::wl_buffer::WlBuffer,
    mut paint: Option<&mut Paint<'_>>,
) {
    use stack::{flip, shortcut, top};
    assert!(paint.is_none() || case == Case::Fullscreen);
    let (mut d, mut s) = server();
    s.config.animation.enabled = false;
    s.config.theme.slot_gap_px = 8;
    alt(&mut s, XKB_KEY_S);
    let mut window = |is_left| {
        let mut c = TestClient::connect(&mut d, &mut s);
        let root = c.frame_window(&mut d, &mut s);
        let id = s.core.compositor.focus.window.unwrap();
        assert_eq!(c.events.sizes.last(), Some(&(384, 584)));
        root.0.attach(Some(&root_buffer(&c, is_left)), 0, 0);
        root.0.commit();
        settle(&mut c, &mut d, &mut s);
        let w = s.pointer_window(id).unwrap();
        assert_eq!(w._client_id.as_ref(), Some(&c.server_id));
        assert_eq!(w.surface_id.protocol_id(), root.0.id().protocol_id());
        assert_eq!(w.last_configured_size, Some((384, 584)));
        (c, root, id, w.surface_id.clone())
    };
    let (mut a, _left, left, left_sid) = window(true);
    let (mut b, right_root, right, right_sid) = window(false);
    assert_ne!(a.server_id, b.server_id);
    assert_ne!(left, right);

    let members = [right, left];
    let workspace = s.core.compositor.current_workspace;
    let buffer = s.windows[&right].pending_buffer.as_ref().unwrap().id();
    if case != Case::Fullscreen {
        shortcut(&mut s, &mut d, &mut a, &mut b, XKB_KEY_1);
        assert_eq!(s.core.compositor.focus.window, Some(left));
        shortcut(&mut s, &mut d, &mut a, &mut b, XKB_KEY_2);
        top(&s, members, 1, 1);
        shortcut(&mut s, &mut d, &mut a, &mut b, XKB_KEY_J);
        flip(&s, members, StackCycleDirection::Next, 0);
    }

    let q = b.queue.handle();
    let surface = b.events.compositor.as_ref().unwrap().create_surface(&q, ());
    let shell = b.events.shell.as_ref().unwrap();
    let xdg = shell.get_xdg_surface(&surface, &q, Manual);
    let pos = shell.create_positioner(&q, ());
    pos.set_size(20, 10);
    pos.set_anchor_rect(2, 3, 10, 10);
    pos.set_anchor(xdg_positioner::Anchor::BottomRight);
    pos.set_gravity(xdg_positioner::Gravity::BottomRight);
    let popup = xdg.get_popup(Some(&right_root.1), &pos, &q, Manual);
    assert_eq!(popup.version(), 3);
    surface.commit();
    settle(&mut b, &mut d, &mut s);
    let s0 = serial(&b);
    let mut expected = vec![
        Wire::Geometry(popup.id(), (12, 13, 20, 10)),
        Wire::Configure(xdg.id(), s0),
    ];
    assert_eq!(b.events.popup_wire, expected);
    xdg.ack_configure(s0);
    surface.attach(Some(&b.shm_buffer(20, 10)), 0, 0);
    surface.commit();
    settle(&mut b, &mut d, &mut s);

    let [role] = s.xdg_shell_state.popup_surfaces() else {
        panic!("应当只有一个弹窗");
    };
    let role = (*role).clone();
    let menu = role.wl_surface();
    assert_eq!(menu.client().unwrap().id(), b.server_id);
    assert_eq!(menu.id().protocol_id(), surface.id().protocol_id());
    assert_eq!(
        role.xdg_popup().id().protocol_id(),
        popup.id().protocol_id()
    );
    // 整栈隐藏时，ACK 和提交都应保留首图的完整定位参数和几何。
    let outside_initial = (case == Case::Outside).then(|| {
        with_states(menu, |st| {
            st.data_map
                .get::<XdgPopupSurfaceData>()
                .unwrap()
                .lock()
                .unwrap()
                .current
        })
    });
    let check = |s: &NestedCompositor, ack: u32, current: u32, shown: bool, imported: bool| {
        assert_eq!(s.core.compositor.current_workspace, workspace);
        if !imported {
            assert_eq!(
                s.windows[&right].pending_buffer.as_ref().unwrap().id(),
                buffer
            );
        }
        let parent = &s.windows[&right];
        assert!(parent.initial.is_none() && parent.last_buffer_error.is_none());
        assert!(parent.direct_popups.contains_key(&role.xdg_popup().id()));
        let layout = s.current_placements();
        if case == Case::Fullscreen {
            let ws = s.core.compositor.current_workspace().unwrap();
            assert_eq!(
                ws.layout,
                if shown {
                    LayoutMode::Split
                } else {
                    LayoutMode::Fullscreen
                }
            );
            assert_eq!(ws.slot_window(0), Some(left));
            assert_eq!(ws.slot_window(1), Some(right));
            assert!(layout.iter().any(|p| p.1 == left));
        } else if shown {
            top(s, members, 1, 0);
        } else {
            top(s, members, if case == Case::Covered { 1 } else { 2 }, 1);
        }
        for (id, sid) in [(left, &left_sid), (right, &right_sid)] {
            let w = s.pointer_window(id).unwrap();
            assert_eq!(&w.surface_id, sid);
            if imported {
                assert!(w.remap_armed && w.pending_buffer.is_none());
                assert!(w.texture.is_some() && w.last_buffer_error.is_none());
            } else {
                assert!(w.remap_armed && w.pending_buffer.as_ref().unwrap().is_alive());
            }
        }
        assert!(role.alive() && s.popup_owner().is_none());
        assert_eq!(role.get_parent_surface().unwrap().id(), right_sid);
        assert_eq!(s.click_owner(menu), Some(right));
        assert_eq!(layout.iter().any(|p| p.1 == right), shown);

        // Outside 提交 s1 仍用旧图，不能只看提交序号。
        let old = case == Case::Outside || current == s0;
        let size = if old { (20, 10) } else { (30, 15) };
        with_states(menu, |st| {
            let r = st
                .data_map
                .get::<XdgPopupSurfaceData>()
                .unwrap()
                .lock()
                .unwrap();
            assert_eq!(r.configure_serial, Some(Serial::from(ack)));
            assert_eq!(r.current_serial, Some(Serial::from(current)));
            if let Some(initial) = outside_initial {
                assert_eq!(r.last_acked, Some(initial));
                assert_eq!(r.current, initial);
            }
            let loc = if old { (12, 13) } else { (8, 18) };
            let offset = if old { (0, 0) } else { (-4, 5) };
            assert_eq!(r.current.geometry, Rectangle::new(loc.into(), size.into()));
            assert_eq!(r.current.positioner.offset, offset.into());
            assert_eq!(r.current.positioner.rect_size, size.into());
        });
        let view = with_renderer_surface_state(menu, |r| r.surface_size()).unwrap();
        assert_eq!(view, Some(size.into()));
        // 旧点在新原点上方，新点在旧原点左侧。只放大缓冲无法通过。
        assert_eq!(
            s.popup_under((421.5, 22.5).into()),
            (shown && old).then(|| (menu.clone(), (420., 21.).into()))
        );
        assert_eq!(
            s.popup_under((417.5, 27.5).into()),
            (shown && !old).then(|| (menu.clone(), (416., 26.).into()))
        );
    };
    check(&s, s0, s0, true, false);
    let mut imported = false;
    match case {
        Case::Fullscreen => {
            alt(&mut s, XKB_KEY_1);
            settle(&mut a, &mut d, &mut s);
            settle(&mut b, &mut d, &mut s);
            assert_eq!(s.core.compositor.focus.window, Some(left));
            check(&s, s0, s0, true, false);
            assert_eq!(b.events.popup_wire, expected);
            if let Some(draw) = &mut paint {
                draw(&mut s, [left, right], Phase::Original);
                settle(&mut a, &mut d, &mut s);
                settle(&mut b, &mut d, &mut s);
                imported = true;
                check(&s, s0, s0, true, imported);
                assert_eq!(b.events.popup_wire, expected);
            }
            alt(&mut s, XKB_KEY_F);
            settle(&mut a, &mut d, &mut s);
            settle(&mut b, &mut d, &mut s);
            assert_eq!(s.core.compositor.focus.window, Some(left));
        }
        Case::Covered => {
            shortcut(&mut s, &mut d, &mut a, &mut b, XKB_KEY_J);
            flip(&s, members, StackCycleDirection::Next, 1);
        }
        Case::Outside => {
            shortcut(&mut s, &mut d, &mut a, &mut b, XKB_KEY_3);
            stack::separated(&s, members);
            assert_eq!(s.click_owner(menu), Some(right));
            assert_eq!(b.events.popup_wire, expected);
            shortcut(&mut s, &mut d, &mut a, &mut b, XKB_KEY_3);
        }
    }
    check(&s, s0, s0, false, imported);
    assert_eq!(b.events.popup_wire, expected);

    pos.set_offset(-4, 5);
    pos.set_size(30, 15);
    popup.reposition(&pos, 42);
    settle(&mut b, &mut d, &mut s);
    let s1 = serial(&b);
    assert_ne!(s0, s1);
    // 整栈不在 Split 中时只守住本次改动范围，旧几何不是长期产品要求。
    let geometry = if case == Case::Outside {
        (12, 13, 20, 10)
    } else {
        (8, 18, 30, 15)
    };
    expected.extend([
        Wire::Token(popup.id(), 42),
        Wire::Geometry(popup.id(), geometry),
        Wire::Configure(xdg.id(), s1),
    ]);
    assert_eq!(b.events.popup_wire, expected);
    check(&s, s0, s0, false, imported);
    xdg.ack_configure(s1);
    settle(&mut b, &mut d, &mut s);
    check(&s, s1, s0, false, imported);
    if case == Case::Outside {
        assert_eq!(b.events.popup_wire, expected);
        surface.attach(Some(&b.shm_buffer(20, 10)), 0, 0);
        surface.commit();
        // 先让 B 发出提交，A 过屏障后再收尽 B 的事件。
        settle(&mut b, &mut d, &mut s);
        settle(&mut a, &mut d, &mut s);
        settle(&mut b, &mut d, &mut s);
        check(&s, s1, s1, false, false);
        assert_eq!(b.events.popup_wire, expected);
        return;
    }
    surface.attach(Some(&b.shm_buffer(30, 15)), 0, 0);
    surface.commit();
    settle(&mut b, &mut d, &mut s);
    check(&s, s1, s1, false, imported);
    if let Some(draw) = &mut paint {
        assert_eq!(b.events.popup_wire, expected);
        draw(&mut s, [left, right], Phase::Hidden);
        settle(&mut a, &mut d, &mut s);
        settle(&mut b, &mut d, &mut s);
        check(&s, s1, s1, false, true);
        assert_eq!(b.events.popup_wire, expected);
    }

    if case == Case::Covered {
        shortcut(&mut s, &mut d, &mut a, &mut b, XKB_KEY_K);
        flip(&s, members, StackCycleDirection::Prev, 0);
    } else {
        alt(&mut s, XKB_KEY_S);
        settle(&mut a, &mut d, &mut s);
        settle(&mut b, &mut d, &mut s);
    }
    check(&s, s1, s1, true, imported);
    if let Some(draw) = &mut paint {
        assert_eq!(b.events.popup_wire, expected);
        draw(&mut s, [left, right], Phase::Restored);
        settle(&mut a, &mut d, &mut s);
        settle(&mut b, &mut d, &mut s);
        check(&s, s1, s1, true, true);
    }
    assert_eq!(b.events.popup_wire, expected);
}
