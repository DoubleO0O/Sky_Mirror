//! 同一可见父窗只平移，不换图、不抓取、不发 reposition。
use super::*;
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_positioner as server_pos;

#[test]
fn visible_parent_move_reconstrains_reactive_slide_x() {
    exercise_move(MoveCase::Translate);
}

#[test]
fn right_slot_initial_configure_slides_to_output_edge() {
    exercise_move(MoveCase::StartRight);
}

#[test]
fn nonreactive_slide_x_keeps_parent_local_geometry() {
    exercise_move(MoveCase::Fixed);
}

#[test]
fn reactive_move_with_room_keeps_geometry_without_configure() {
    exercise_move(MoveCase::Fits);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MoveCase {
    Translate,
    StartRight,
    Fixed,
    Fits,
}

fn move_right(s: &mut NestedCompositor) {
    use KeyState::{Pressed, Released};
    s.handle_keyboard_edge(XKB_KEY_ALT_L.into(), Pressed, || 42);
    s.handle_keyboard_edge(XKB_KEY_SHIFT_L.into(), Pressed, || 42);
    s.handle_keyboard_edge(XKB_KEY_2.into(), Pressed, || 42);
    assert!(s.consumed_shortcuts.contains(&XKB_KEY_2));
    s.handle_keyboard_edge(XKB_KEY_2.into(), Released, || 42);
    s.handle_keyboard_edge(XKB_KEY_SHIFT_L.into(), Released, || 42);
    s.handle_keyboard_edge(XKB_KEY_ALT_L.into(), Released, || 42);
    assert!(s.consumed_shortcuts.is_empty() && !s.modifiers.alt() && !s.modifiers.shift());
    assert!(s.seat.get_keyboard().unwrap().pressed_keys().is_empty());
}

fn exercise_move(case: MoveCase) {
    let (mut d, mut s) = server();
    s.config.animation.enabled = false;
    s.config.theme.slot_gap_px = 8;
    alt(&mut s, XKB_KEY_S);
    let mut c = TestClient::connect(&mut d, &mut s);
    let (root, parent, _top) = c.frame_window(&mut d, &mut s);
    let id = s.core.compositor.focus.window.unwrap();
    assert_eq!(c.events.sizes.last(), Some(&(384, 584)));
    let image = c.shm_buffer(384, 584);
    parent.set_window_geometry(0, 0, 384, 584);
    root.attach(Some(&image), 0, 0);
    root.commit();
    settle(&mut c, &mut d, &mut s);
    let w = s.pointer_window(id).unwrap();
    let sid = w.surface_id.clone();
    let buffer = w.pending_buffer.as_ref().unwrap().id();
    assert_eq!(w._client_id.as_ref(), Some(&c.server_id));
    assert_eq!(sid.protocol_id(), root.id().protocol_id());
    assert_eq!(buffer.protocol_id(), image.id().protocol_id());
    let parent_at = |s: &NestedCompositor, slot: u8| {
        let core = &s.core.compositor;
        let ws = core.current_workspace().unwrap();
        assert_eq!(ws.layout, LayoutMode::Split);
        assert_eq!((core.focus.slot, core.focus.window), (slot, Some(id)));
        assert_eq!(ws.slot_window(slot), Some(id));
        assert_eq!(ws.slot_window(1 - slot), None);
        assert_eq!(s.windows.len(), 1);
        let placed = s.current_placements();
        assert_eq!(placed.len(), 1);
        let (at, owner, rect) = placed[0];
        assert_eq!((at, owner), (slot, id));
        assert_eq!((rect.x, rect.y), (8 + 400 * i32::from(slot), 8));
        assert_eq!((rect.width, rect.height), (384, 584));
        let w = s.pointer_window(id).unwrap();
        assert_eq!(w.surface_id, sid);
        assert_eq!(w.pending_buffer.as_ref().unwrap().id(), buffer);
        assert_eq!(w.last_configured_size, Some((384, 584)));
        assert!(w.remap_armed && w.last_buffer_error.is_none());
        assert!(s.host_focused && s.popup_owner().is_none());
        let keyboard = s.seat.get_keyboard().unwrap();
        assert!(!keyboard.is_grabbed());
        assert_eq!(keyboard.current_focus().unwrap().id(), sid);
        assert!(!s.seat.get_pointer().unwrap().is_grabbed());
    };
    parent_at(&s, 0);
    let initial_slot = u8::from(case == MoveCase::StartRight);
    if initial_slot == 1 {
        move_right(&mut s);
        settle(&mut c, &mut d, &mut s);
        parent_at(&s, 1);
    }

    let q = c.queue.handle();
    let surface = c.events.compositor.as_ref().unwrap().create_surface(&q, ());
    let shell = c.events.shell.as_ref().unwrap();
    let xdg = shell.get_xdg_surface(&surface, &q, Manual);
    let pos = shell.create_positioner(&q, ());
    assert_eq!(pos.version(), 3);
    let reactive = case != MoveCase::Fixed;
    let anchor = if case == MoveCase::Fits { 250 } else { 350 };
    pos.set_size(96, 40);
    pos.set_anchor_rect(anchor, 50, 10, 10);
    pos.set_anchor(xdg_positioner::Anchor::BottomRight);
    pos.set_gravity(xdg_positioner::Gravity::BottomRight);
    pos.set_constraint_adjustment(xdg_positioner::ConstraintAdjustment::SlideX);
    if reactive {
        pos.set_reactive();
    }
    let popup = xdg.get_popup(Some(&parent), &pos, &q, Manual);
    assert_eq!(popup.version(), 3);
    surface.commit();
    settle(&mut c, &mut d, &mut s);
    let s0 = serial(&c);
    let x0 = match case {
        MoveCase::StartRight => 296,
        MoveCase::Fits => 260,
        _ => 360,
    };
    let mut expected = vec![
        Wire::Geometry(popup.id(), (x0, 60, 96, 40)),
        Wire::Configure(xdg.id(), s0),
    ];
    assert_eq!(c.events.popup_wire, expected);
    xdg.ack_configure(s0);
    let tile = c.shm_buffer(96, 40);
    xdg.set_window_geometry(0, 0, 96, 40);
    surface.attach(Some(&tile), 0, 0);
    surface.commit();
    settle(&mut c, &mut d, &mut s);
    let [role] = s.xdg_shell_state.popup_surfaces() else {
        panic!("应当只有一个直属弹窗");
    };
    let role = (*role).clone();
    let menu = role.wl_surface();
    assert_eq!(menu.client().unwrap().id(), c.server_id);
    assert_eq!(menu.id().protocol_id(), surface.id().protocol_id());
    assert_eq!(
        role.xdg_popup().id().protocol_id(),
        popup.id().protocol_id()
    );
    let tile_id = with_renderer_surface_state(menu, |r| r.buffer().unwrap().id()).unwrap();
    assert_eq!(tile_id.protocol_id(), tile.id().protocol_id());

    let check = |s: &NestedCompositor, slot: u8, ack: u32, current: u32, x: i32| {
        parent_at(s, slot);
        assert!(role.alive());
        assert_eq!(role.get_parent_surface().unwrap().id(), sid);
        assert_eq!(s.click_owner(menu), Some(id));
        assert_eq!(s.xdg_shell_state.popup_surfaces().len(), 1);
        let current_role = &s.xdg_shell_state.popup_surfaces()[0];
        assert_eq!(current_role.wl_surface(), menu);
        assert_eq!(current_role.xdg_popup().id(), role.xdg_popup().id());
        with_renderer_surface_state(menu, |r| {
            assert_eq!(r.buffer().unwrap().id(), tile_id);
            assert_eq!(r.surface_size(), Some((96, 40).into()));
        })
        .unwrap();
        with_states(menu, |st| {
            let data = st.data_map.get::<XdgPopupSurfaceData>().unwrap();
            let r = data.lock().unwrap();
            assert_eq!(r.configure_serial, Some(Serial::from(ack)));
            assert_eq!(r.current_serial, Some(Serial::from(current)));
            assert_eq!(r.current.positioner.reactive, reactive);
            assert_eq!(
                r.current.positioner.anchor_edges,
                server_pos::Anchor::BottomRight
            );
            assert_eq!(
                r.current.positioner.gravity,
                server_pos::Gravity::BottomRight
            );
            assert_eq!(
                r.current.positioner.constraint_adjustment,
                server_pos::ConstraintAdjustment::SlideX
            );
            let rect = Rectangle::new((anchor, 50).into(), (10, 10).into());
            assert_eq!(r.current.positioner.anchor_rect, rect);
            let geometry = Rectangle::new((x, 60).into(), (96, 40).into());
            assert_eq!(r.current.geometry, geometry);
        });
        let left = 8 + i32::from(slot) * 400 + x;
        let origin = (f64::from(left), 68.);
        assert_eq!(
            s.popup_under((origin.0 + 1., 80.).into()),
            Some((menu.clone(), origin.into()))
        );
        // 旧位置从 768 开始，只有修正后的 704..800 覆盖 720。
        assert_eq!(
            s.popup_under((720., 80.).into()),
            (left <= 720 && 720 < left + 96).then(|| (menu.clone(), origin.into()))
        );
    };
    check(&s, initial_slot, s0, s0, x0);
    assert_eq!(c.events.popup_wire, expected);
    if initial_slot == 1 {
        return;
    }

    move_right(&mut s);
    settle(&mut c, &mut d, &mut s);
    // 先留协议原序列和仍在显示的几何，不靠等下一条配置超时来判定。
    let old = with_states(menu, |st| {
        let data = st.data_map.get::<XdgPopupSurfaceData>().unwrap();
        let r = data.lock().unwrap();
        (r.current_serial, r.current.geometry)
    });
    eprintln!(
        "{case:?} popup={:?} alive={} old={old:?} placed={:?} hit720={:?} hit780={:?} wire={:?}",
        menu.id(),
        role.alive(),
        s.current_placements(),
        s.popup_under((720., 80.).into()),
        s.popup_under((780., 80.).into()),
        c.events.popup_wire
    );
    check(&s, 1, s0, s0, x0);
    if case != MoveCase::Translate {
        assert_eq!(c.events.popup_wire, expected);
        return;
    }

    // 右边界按输出 800 而非父窗 792。自动重约束没有 repositioned token。
    assert_eq!(c.events.popup_wire.len(), 4, "缺少或重复自动配置");
    let s1 = serial(&c);
    assert_ne!(s1, s0);
    expected.extend([
        Wire::Geometry(popup.id(), (296, 60, 96, 40)),
        Wire::Configure(xdg.id(), s1),
    ]);
    assert_eq!(c.events.popup_wire, expected);
    xdg.ack_configure(s1);
    settle(&mut c, &mut d, &mut s);
    check(&s, 1, s1, s0, x0);
    assert_eq!(c.events.popup_wire, expected);
    surface.commit();
    settle(&mut c, &mut d, &mut s);
    check(&s, 1, s1, s1, 296);
    assert_eq!(c.events.popup_wire, expected);
}

#[test]
fn parent_geometry_commit_reconstrains_mapped_popup() {
    use smithay::wayland::shell::xdg::SurfaceCachedState;
    let (mut d, mut s) = server();
    s.config.animation.enabled = false;
    s.config.theme.slot_gap_px = 8;
    alt(&mut s, XKB_KEY_S);
    let mut c = TestClient::connect(&mut d, &mut s);
    let (root, parent, top) = c.frame_window(&mut d, &mut s);
    let id = s.core.compositor.focus.window.unwrap();
    assert_eq!(c.events.sizes.last(), Some(&(384, 584)));
    let image = c.shm_buffer(384, 584);
    parent.set_window_geometry(0, 0, 368, 584);
    root.attach(Some(&image), 0, 0);
    root.commit();
    settle(&mut c, &mut d, &mut s);
    let w = s.pointer_window(id).unwrap();
    let sid = w.surface_id.clone();
    let buffer = w.pending_buffer.as_ref().unwrap().id();
    assert_eq!(w._client_id.as_ref(), Some(&c.server_id));
    assert_eq!(sid.protocol_id(), root.id().protocol_id());
    assert_eq!(buffer.protocol_id(), image.id().protocol_id());
    let top_id = w.toplevel.xdg_toplevel().id();
    assert_eq!(top_id.protocol_id(), top.id().protocol_id());
    let parent_at = |s: &NestedCompositor, slot: u8, dx: i32| {
        let w = s.pointer_window(id).unwrap();
        assert_eq!(w.toplevel.xdg_toplevel().id(), top_id);
        let mapped = w.toplevel.wl_surface();
        assert_eq!(mapped.id(), sid);
        with_states(mapped, |st| {
            let actual = st
                .cached_state
                .get::<SurfaceCachedState>()
                .current()
                .geometry;
            assert_eq!(
                actual,
                Some(Rectangle::new((dx, 0).into(), (368, 584).into()))
            );
        });
        let core = &s.core.compositor;
        let ws = core.current_workspace().unwrap();
        assert_eq!(ws.layout, LayoutMode::Split);
        assert_eq!((core.focus.slot, core.focus.window), (slot, Some(id)));
        assert_eq!(ws.slot_window(slot), Some(id));
        assert_eq!(ws.slot_window(1 - slot), None);
        assert_eq!(s.windows.len(), 1);
        let placed = s.current_placements();
        assert_eq!(placed.len(), 1);
        let (at, owner, rect) = placed[0];
        assert_eq!((at, owner), (slot, id));
        assert_eq!((rect.x, rect.y), (8 + 400 * i32::from(slot), 8));
        assert_eq!((rect.width, rect.height), (384, 584));
        assert_eq!(w.surface_id, sid);
        assert_eq!(w.pending_buffer.as_ref().unwrap().id(), buffer);
        assert_eq!(w.last_configured_size, Some((384, 584)));
        assert!(w.remap_armed && w.last_buffer_error.is_none());
        assert!(s.host_focused && s.popup_owner().is_none());
        let keyboard = s.seat.get_keyboard().unwrap();
        assert!(!keyboard.is_grabbed());
        assert_eq!(keyboard.current_focus().unwrap().id(), sid);
        assert!(!s.seat.get_pointer().unwrap().is_grabbed());
    };
    parent_at(&s, 0, 0);
    move_right(&mut s);
    settle(&mut c, &mut d, &mut s);
    parent_at(&s, 1, 0);
    // 父窗至此固定在右槽。后续只提交 geometry，不再发键或手工同步布局。
    let q = c.queue.handle();
    let surface = c.events.compositor.as_ref().unwrap().create_surface(&q, ());
    let shell = c.events.shell.as_ref().unwrap();
    let xdg = shell.get_xdg_surface(&surface, &q, Manual);
    let pos = shell.create_positioner(&q, ());
    assert_eq!(pos.version(), 3);
    let anchor = 280;
    pos.set_size(96, 40);
    pos.set_anchor_rect(anchor, 50, 10, 10);
    pos.set_anchor(xdg_positioner::Anchor::BottomRight);
    pos.set_gravity(xdg_positioner::Gravity::BottomRight);
    pos.set_constraint_adjustment(xdg_positioner::ConstraintAdjustment::SlideX);
    pos.set_reactive();
    let popup = xdg.get_popup(Some(&parent), &pos, &q, Manual);
    assert_eq!(popup.version(), 3);
    surface.commit();
    settle(&mut c, &mut d, &mut s);
    let s0 = serial(&c);
    let mut expected = vec![
        Wire::Geometry(popup.id(), (290, 60, 96, 40)),
        Wire::Configure(xdg.id(), s0),
    ];
    assert_eq!(c.events.popup_wire, expected);
    xdg.ack_configure(s0);
    let tile = c.shm_buffer(96, 40);
    xdg.set_window_geometry(0, 0, 96, 40);
    surface.attach(Some(&tile), 0, 0);
    surface.commit();
    settle(&mut c, &mut d, &mut s);
    let [role] = s.xdg_shell_state.popup_surfaces() else {
        panic!("应当只有一个直属弹窗");
    };
    let role = (*role).clone();
    let menu = role.wl_surface();
    assert_eq!(menu.client().unwrap().id(), c.server_id);
    assert_eq!(menu.id().protocol_id(), surface.id().protocol_id());
    assert_eq!(
        role.xdg_popup().id().protocol_id(),
        popup.id().protocol_id()
    );
    let tile_id = with_renderer_surface_state(menu, |r| r.buffer().unwrap().id()).unwrap();
    assert_eq!(tile_id.protocol_id(), tile.id().protocol_id());

    let check = |s: &NestedCompositor, dx: i32, ack: u32, current: u32, x: i32| {
        parent_at(s, 1, dx);
        assert!(role.alive());
        assert_eq!(role.get_parent_surface().unwrap().id(), sid);
        assert_eq!(s.click_owner(menu), Some(id));
        assert_eq!(s.xdg_shell_state.popup_surfaces().len(), 1);
        let current_role = &s.xdg_shell_state.popup_surfaces()[0];
        assert_eq!(current_role.wl_surface(), menu);
        assert_eq!(current_role.xdg_popup().id(), role.xdg_popup().id());
        with_renderer_surface_state(menu, |r| {
            assert_eq!(r.buffer().unwrap().id(), tile_id);
            assert_eq!(r.surface_size(), Some((96, 40).into()));
        })
        .unwrap();
        with_states(menu, |st| {
            let data = st.data_map.get::<XdgPopupSurfaceData>().unwrap();
            let r = data.lock().unwrap();
            assert_eq!(r.configure_serial, Some(Serial::from(ack)));
            assert_eq!(r.current_serial, Some(Serial::from(current)));
            assert!(r.current.positioner.reactive);
            assert_eq!(
                r.current.positioner.anchor_edges,
                server_pos::Anchor::BottomRight
            );
            assert_eq!(
                r.current.positioner.gravity,
                server_pos::Gravity::BottomRight
            );
            assert_eq!(
                r.current.positioner.constraint_adjustment,
                server_pos::ConstraintAdjustment::SlideX
            );
            let rect = Rectangle::new((anchor, 50).into(), (10, 10).into());
            assert_eq!(r.current.positioner.anchor_rect, rect);
            let geometry = Rectangle::new((x, 60).into(), (96, 40).into());
            assert_eq!(r.current.geometry, geometry);
        });
        let left = 408 + dx + x;
        let origin = (f64::from(left), 68.);
        let target: PointerTarget = (menu.clone(), origin.into());
        assert_eq!(
            s.popup_under((origin.0 + 1., 80.).into()),
            Some(target.clone())
        );
        assert_eq!(
            s.popup_under((708., 80.).into()),
            (left <= 708 && 708 < left + 96).then_some(target)
        );
    };
    check(&s, 0, s0, s0, 290);
    assert_eq!(c.events.popup_wire, expected);
    let mut serials = vec![s0];
    // 反向恢复时，弹窗提交前局部 280，绝对 688，须核原点。
    for (before, after, old, new) in [(0, 16, 290, 280), (16, 0, 280, 290)] {
        let prev = *serials.last().unwrap();
        parent.set_window_geometry(after, 0, 368, 584);
        settle(&mut c, &mut d, &mut s);
        check(&s, before, prev, prev, old);
        assert_eq!(c.events.popup_wire, expected);

        root.commit();
        settle(&mut c, &mut d, &mut s);
        check(&s, after, prev, prev, old);
        eprintln!(
            "parent dx={after} popup={:?} current={prev} local={old} hit708={:?} wire={:?}",
            menu.id(),
            s.popup_under((708., 80.).into()),
            c.events.popup_wire
        );
        assert_eq!(c.events.popup_wire.len(), expected.len() + 2);
        let next = serial(&c);
        assert!(!serials.contains(&next));
        serials.push(next);
        expected.extend([
            Wire::Geometry(popup.id(), (new, 60, 96, 40)),
            Wire::Configure(xdg.id(), next),
        ]);
        assert_eq!(c.events.popup_wire, expected);

        xdg.ack_configure(next);
        settle(&mut c, &mut d, &mut s);
        check(&s, after, next, prev, old);
        assert_eq!(c.events.popup_wire, expected);
        surface.commit();
        settle(&mut c, &mut d, &mut s);
        check(&s, after, next, next, new);
        assert_eq!(c.events.popup_wire, expected);

        parent.set_window_geometry(after, 0, 368, 584);
        root.commit();
        settle(&mut c, &mut d, &mut s);
        check(&s, after, next, next, new);
        assert_eq!(c.events.popup_wire, expected);
    }
}

#[derive(Clone, Copy, Debug)]
enum TraceStep {
    Mapped,
    Left,
    Right,
    Offset,
    Enable,
    Ack(usize),
    Commit,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PlacementRule {
    Fixed,
    Reactive,
    Shifted,
}

// 动作、槽位、累计事件数、未 ACK 队列、最近 ACK、已提交。数字仅作实际序号的下标。
type TraceRow = (TraceStep, u8, usize, &'static [usize], usize, usize);

#[test]
fn rapid_reversals_keep_latest_reposition_across_partial_ack() {
    use PlacementRule::{Reactive, Shifted};
    use TraceStep::*;
    let plan: [TraceRow; 11] = [
        (Mapped, 1, 2, &[], 0, 0),
        (Left, 0, 4, &[1], 0, 0),
        (Right, 1, 6, &[1, 2], 0, 0),
        (Offset, 1, 9, &[1, 2, 3], 0, 0),
        (Ack(2), 1, 9, &[3], 2, 0),
        (Left, 0, 11, &[3, 4], 2, 0),
        (Ack(4), 0, 11, &[], 4, 0),
        (Right, 1, 13, &[5], 4, 0),
        (Commit, 1, 13, &[5], 4, 4),
        (Ack(5), 1, 13, &[], 5, 4),
        (Commit, 1, 13, &[], 5, 5),
    ];
    let states = [
        (296, Reactive),
        (360, Reactive),
        (296, Reactive),
        (296, Shifted),
        (356, Shifted),
        (296, Shifted),
    ];
    check_popup_trace(&plan, &states, 3);
}

#[test]
fn first_reactive_commit_rechecks_move_before_ack() {
    use PlacementRule::{Fixed, Reactive};
    use TraceStep::*;
    let plan: [TraceRow; 7] = [
        (Mapped, 0, 2, &[], 0, 0),
        (Enable, 0, 5, &[1], 0, 0),
        (Right, 1, 5, &[1], 0, 0),
        (Ack(1), 1, 5, &[], 1, 0),
        (Commit, 1, 7, &[2], 1, 1),
        (Ack(2), 1, 7, &[], 2, 1),
        (Commit, 1, 7, &[], 2, 2),
    ];
    let states = [(360, Fixed), (360, Reactive), (296, Reactive)];
    check_popup_trace(&plan, &states, 1);
}

fn check_popup_trace(plan: &[TraceRow], states: &[(i32, PlacementRule)], token_index: usize) {
    use PlacementRule::{Fixed, Shifted};
    use TraceStep::*;
    use smithay::wayland::shell::xdg::{PopupState, PositionerState, SurfaceCachedState};
    fn move_left(s: &mut NestedCompositor) {
        use KeyState::{Pressed, Released};
        s.handle_keyboard_edge(XKB_KEY_ALT_L.into(), Pressed, || 42);
        s.handle_keyboard_edge(XKB_KEY_SHIFT_L.into(), Pressed, || 42);
        s.handle_keyboard_edge(XKB_KEY_1.into(), Pressed, || 42);
        assert!(s.consumed_shortcuts.contains(&XKB_KEY_1));
        s.handle_keyboard_edge(XKB_KEY_1.into(), Released, || 42);
        s.handle_keyboard_edge(XKB_KEY_SHIFT_L.into(), Released, || 42);
        s.handle_keyboard_edge(XKB_KEY_ALT_L.into(), Released, || 42);
        assert!(s.consumed_shortcuts.is_empty() && !s.modifiers.alt() && !s.modifiers.shift());
        assert!(s.seat.get_keyboard().unwrap().pressed_keys().is_empty());
    }

    let (mut d, mut s) = server();
    s.config.animation.enabled = false;
    s.config.theme.slot_gap_px = 8;
    alt(&mut s, XKB_KEY_S);
    let mut c = TestClient::connect(&mut d, &mut s);
    let (root, parent, top) = c.frame_window(&mut d, &mut s);
    let id = s.core.compositor.focus.window.unwrap();
    assert_eq!(c.events.sizes.last(), Some(&(384, 584)));
    let image = c.shm_buffer(384, 584);
    parent.set_window_geometry(0, 0, 384, 584);
    root.attach(Some(&image), 0, 0);
    root.commit();
    settle(&mut c, &mut d, &mut s);
    let w = s.pointer_window(id).unwrap();
    let sid = w.surface_id.clone();
    let buffer = w.pending_buffer.as_ref().unwrap().id();
    assert_eq!(w._client_id.as_ref(), Some(&c.server_id));
    assert_eq!(sid.protocol_id(), root.id().protocol_id());
    assert_eq!(buffer.protocol_id(), image.id().protocol_id());
    let top_id = w.toplevel.xdg_toplevel().id();
    assert_eq!(top_id.protocol_id(), top.id().protocol_id());
    let parent_at = |s: &NestedCompositor, slot: u8, dx: i32| {
        let w = s.pointer_window(id).unwrap();
        assert_eq!(w.toplevel.xdg_toplevel().id(), top_id);
        let mapped = w.toplevel.wl_surface();
        assert_eq!(mapped.id(), sid);
        with_states(mapped, |st| {
            let actual = st
                .cached_state
                .get::<SurfaceCachedState>()
                .current()
                .geometry;
            assert_eq!(
                actual,
                Some(Rectangle::new((dx, 0).into(), (384, 584).into()))
            );
        });
        let core = &s.core.compositor;
        let ws = core.current_workspace().unwrap();
        assert_eq!(ws.layout, LayoutMode::Split);
        assert_eq!((core.focus.slot, core.focus.window), (slot, Some(id)));
        assert_eq!(ws.slot_window(slot), Some(id));
        assert_eq!(ws.slot_window(1 - slot), None);
        assert_eq!(s.windows.len(), 1);
        let placed = s.current_placements();
        assert_eq!(placed.len(), 1);
        let (at, owner, rect) = placed[0];
        assert_eq!((at, owner), (slot, id));
        assert_eq!((rect.x, rect.y), (8 + 400 * i32::from(slot), 8));
        assert_eq!((rect.width, rect.height), (384, 584));
        assert_eq!(w.surface_id, sid);
        assert_eq!(w.pending_buffer.as_ref().unwrap().id(), buffer);
        assert_eq!(w.last_configured_size, Some((384, 584)));
        assert!(w.remap_armed && w.last_buffer_error.is_none());
        assert!(s.host_focused && s.popup_owner().is_none());
        let keyboard = s.seat.get_keyboard().unwrap();
        assert!(!keyboard.is_grabbed());
        assert_eq!(keyboard.current_focus().unwrap().id(), sid);
        assert!(!s.seat.get_pointer().unwrap().is_grabbed());
    };
    parent_at(&s, 0, 0);
    if plan[0].1 == 1 {
        move_right(&mut s);
        settle(&mut c, &mut d, &mut s);
        parent_at(&s, 1, 0);
    }
    let q = c.queue.handle();
    let surface = c.events.compositor.as_ref().unwrap().create_surface(&q, ());
    let shell = c.events.shell.as_ref().unwrap();
    let xdg = shell.get_xdg_surface(&surface, &q, Manual);
    let pos = shell.create_positioner(&q, ());
    assert_eq!(pos.version(), 3);
    let anchor = 350;
    pos.set_size(96, 40);
    pos.set_anchor_rect(anchor, 50, 10, 10);
    pos.set_anchor(xdg_positioner::Anchor::BottomRight);
    pos.set_gravity(xdg_positioner::Gravity::BottomRight);
    pos.set_constraint_adjustment(xdg_positioner::ConstraintAdjustment::SlideX);
    if states[0].1 != Fixed {
        pos.set_reactive();
    }
    let popup = xdg.get_popup(Some(&parent), &pos, &q, Manual);
    assert_eq!(popup.version(), 3);
    surface.commit();
    settle(&mut c, &mut d, &mut s);
    let s0 = serial(&c);
    let mut expected = vec![
        Wire::Geometry(popup.id(), (states[0].0, 60, 96, 40)),
        Wire::Configure(xdg.id(), s0),
    ];
    assert_eq!(c.events.popup_wire, expected);
    xdg.ack_configure(s0);
    let tile = c.shm_buffer(96, 40);
    xdg.set_window_geometry(0, 0, 96, 40);
    surface.attach(Some(&tile), 0, 0);
    surface.commit();
    settle(&mut c, &mut d, &mut s);
    let [role] = s.xdg_shell_state.popup_surfaces() else {
        panic!("应当只有一个直属弹窗");
    };
    let role = (*role).clone();
    let menu = role.wl_surface();
    assert_eq!(menu.client().unwrap().id(), c.server_id);
    assert_eq!(menu.id().protocol_id(), surface.id().protocol_id());
    assert_eq!(
        role.xdg_popup().id().protocol_id(),
        popup.id().protocol_id()
    );
    let tile_id = with_renderer_surface_state(menu, |r| r.buffer().unwrap().id()).unwrap();
    assert_eq!(tile_id.protocol_id(), tile.id().protocol_id());

    let config = |i: usize| PopupState {
        geometry: Rectangle::new((states[i].0, 60).into(), (96, 40).into()),
        positioner: PositionerState {
            rect_size: (96, 40).into(),
            anchor_rect: Rectangle::new((350, 50).into(), (10, 10).into()),
            anchor_edges: server_pos::Anchor::BottomRight,
            gravity: server_pos::Gravity::BottomRight,
            constraint_adjustment: server_pos::ConstraintAdjustment::SlideX,
            offset: (if states[i].1 == Shifted { -4 } else { 0 }, 0).into(),
            reactive: states[i].1 != Fixed,
            parent_size: None,
            parent_configure: None,
        },
    };

    let mut ids = vec![s0];
    let mut checks = 0;
    for &(step, slot, count, queue, ack, current) in plan {
        match step {
            Mapped => {}
            Left => move_left(&mut s),
            Right => move_right(&mut s),
            Offset => {
                pos.set_offset(-4, 0);
                popup.reposition(&pos, 42);
            }
            Enable => {
                pos.set_reactive();
                popup.reposition(&pos, 42);
            }
            Ack(i) => xdg.ack_configure(ids[i]),
            Commit => surface.commit(),
        }
        settle(&mut c, &mut d, &mut s);
        eprintln!("step={step:?} ids={ids:?} wire={:?}", c.events.popup_wire);
        // 先检查原动作，禁止补发掩盖漏发。每步两次独立取样。
        for repeat in [false, true] {
            if repeat {
                s.sync_layout_and_configure();
                settle(&mut c, &mut d, &mut s);
            }
            parent_at(&s, slot, 0);
            assert!(role.alive());
            assert_eq!(role.get_parent_surface().unwrap().id(), sid);
            assert_eq!(s.click_owner(menu), Some(id));
            assert_eq!(s.xdg_shell_state.popup_surfaces().len(), 1);
            let current_role = &s.xdg_shell_state.popup_surfaces()[0];
            assert_eq!(current_role.wl_surface(), menu);
            assert_eq!(current_role.xdg_popup().id(), role.xdg_popup().id());
            with_renderer_surface_state(menu, |r| {
                assert_eq!(r.buffer().unwrap().id(), tile_id);
                assert_eq!(r.surface_size(), Some((96, 40).into()));
            })
            .unwrap();

            let (pending, acked, applied, draft) = with_states(menu, |st| {
                let data = st.data_map.get::<XdgPopupSurfaceData>().unwrap();
                let r = data.lock().unwrap();
                (
                    r.pending_configures()
                        .iter()
                        .map(|p| (p.serial, p.state, p.reposition_token))
                        .collect::<Vec<_>>(),
                    (r.configure_serial, r.last_acked),
                    (r.current_serial, r.current),
                    r.server_pending,
                )
            });

            // NotReactive 可能未上发却留下草稿，必须连同 Some(同值) 一起拒绝。
            assert_eq!(draft, None, "{step:?} repeat={repeat}");
            checks += 1;
            assert_eq!(acked, (Some(Serial::from(ids[ack])), Some(config(ack))));
            assert_eq!(applied, (Some(Serial::from(ids[current])), config(current)));
            let left = 8 + 400 * i32::from(slot) + states[current].0;
            let target: PointerTarget = (menu.clone(), (f64::from(left), 68.).into());
            assert_eq!(
                s.popup_under((f64::from(left) + 1., 80.).into()),
                Some(target.clone())
            );
            // 提交 s4 后 764 命中 766，错用旧偏移得到 768 则漏。s5 恢复 704。
            for x in [720, 766, 780] {
                assert_eq!(
                    s.popup_under((f64::from(x), 80.).into()),
                    (left..left + 96).contains(&x).then(|| target.clone())
                );
            }

            // 提交切换前后先证 current 与命中，再判断是否漏发。
            assert_eq!(c.events.popup_wire.len(), count, "{step:?} repeat={repeat}");
            if !repeat && count > expected.len() {
                let next = serial(&c);
                assert!(!ids.contains(&next));
                let i = ids.len();
                if i == token_index {
                    expected.push(Wire::Token(popup.id(), 42));
                }
                expected.extend([
                    Wire::Geometry(popup.id(), (states[i].0, 60, 96, 40)),
                    Wire::Configure(xdg.id(), next),
                ]);
                ids.push(next);
            }
            assert_eq!(c.events.popup_wire, expected, "{step:?} repeat={repeat}");
            let want = queue
                .iter()
                .map(|&i| {
                    (
                        Serial::from(ids[i]),
                        config(i),
                        (i == token_index).then_some(42u32),
                    )
                })
                .collect::<Vec<_>>();
            assert_eq!(pending, want, "{step:?} repeat={repeat}");
        }
    }
    assert_eq!(ids.len(), states.len());
    assert_eq!(checks, 2 * plan.len());
}
