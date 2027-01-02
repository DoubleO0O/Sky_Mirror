//! 只在菜单映射后落点一次。后续仅由协议请求和常规派发末处理更新焦点。
use super::*;
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_positioner as server_pos;

#[test]
fn parent_geometry_retargets_stationary_pointer_before_popup_ack() {
    stationary(Trigger::Parent);
}

#[test]
fn explicit_popup_commits_retarget_stationary_pointer() {
    stationary(Trigger::Explicit);
}

#[test]
fn first_press_after_parent_geometry_targets_root_before_ack() {
    stationary(Trigger::Press);
}

#[test]
fn fixed_popup_follows_parent_without_configure_at_stationary_pointer() {
    stationary(Trigger::FixedParent);
}

#[test]
fn last_release_retargets_after_parent_geometry_during_click() {
    stationary(Trigger::Held);
}

#[test]
fn idle_popup_commits_do_not_repeat_stationary_motion() {
    stationary(Trigger::Idle);
}

#[test]
fn popup_geometry_and_input_region_retarget_stationary_pointer() {
    stationary(Trigger::Guard);
}

#[derive(Clone, Copy, Debug)]
enum Trigger {
    Parent,
    Explicit,
    Press,
    FixedParent,
    Held,
    Idle,
    Guard,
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

fn stationary(trigger: Trigger) {
    use smithay::wayland::shell::xdg::SurfaceCachedState;
    let (mut d, mut s) = server();
    s.config.animation.enabled = false;
    s.config.theme.slot_gap_px = 8;
    alt(&mut s, XKB_KEY_S);
    let mut c = TestClient::connect_with_frames(&mut d, &mut s, true);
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
    // 父窗至此固定在右槽，不再发键或手工同步布局。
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
    let reactive = !matches!(
        trigger,
        Trigger::FixedParent | Trigger::Idle | Trigger::Guard
    );
    if reactive {
        pos.set_reactive();
    }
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
    let tile_width = if matches!(trigger, Trigger::Guard) {
        102
    } else {
        96
    };
    let tile = c.shm_buffer(tile_width, 40);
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

    let pointer = s.seat.get_pointer().unwrap();
    let seat = c.events.seat.as_ref().unwrap();
    assert_eq!(seat.version(), 5);
    let client_pointer = seat.get_pointer(&q, ());
    assert_eq!(client_pointer.version(), 5);
    settle(&mut c, &mut d, &mut s);
    assert!(pointer.current_focus().is_none() && c.events.pointer_events.is_empty());
    let point = (708., 80.).into();
    s.handle_pointer_motion(point, 101);
    settle(&mut c, &mut d, &mut s);
    let root_server = s.pointer_window(id).unwrap().toplevel.wl_surface().clone();
    let check = |s: &NestedCompositor,
                 dx: i32,
                 ack: u32,
                 current: u32,
                 x: i32,
                 c: &TestClient,
                 count: usize| {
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
            assert_eq!(r.surface_size(), Some((tile_width, 40).into()));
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
            assert!(r.server_pending.is_none());
        });

        let left = 408 + dx + x;
        let hit = (left..left + 96).contains(&708);
        let target: PointerTarget = (menu.clone(), (f64::from(left), 68.).into());
        let want: PointerTarget = if hit {
            target.clone()
        } else {
            (root_server.clone(), (408., 8.).into())
        };
        assert_eq!(s.pointer_location, point);
        assert_eq!(pointer.current_location(), point);
        assert!(!s.retarget_after_dispatch);
        assert_eq!(
            s.popup_under((f64::from(left) + 1., 80.).into()),
            Some(target.clone())
        );
        assert_eq!(s.popup_under(point), hit.then_some(target));
        assert_eq!(s.surface_under(point), Some(want.clone()));
        eprintln!(
            "{trigger:?} dx={dx} current={current} ack={ack} menu_x={left} hit={:?} last={:?} focus={:?} wire={:?} pointer={:?}",
            s.surface_under(point),
            s.last_under,
            pointer.current_focus(),
            c.events.popup_wire,
            c.events.pointer_events
        );
        assert_eq!(pointer.current_focus(), Some(want.0.clone()));
        assert_eq!(s.last_under, Some(want));
        // v5 旧面 leave 自带 frame，换焦后新面 enter 再由 motion 调用方收帧。
        use wl_pointer::Event::{Enter, Frame, Leave};
        let events = c.events.pointer_events.as_slice();
        assert_eq!(events.len(), count);
        let [
            Enter {
                surface: first,
                surface_x: ex,
                surface_y: ey,
                ..
            },
            Frame,
        ] = &events[..2]
        else {
            panic!("初次落位事件错误")
        };
        assert_eq!((first, *ex, *ey), (&surface, 10., 12.));
        for (i, group) in events[2..count.min(10)].chunks(4).enumerate() {
            let [
                Leave {
                    surface: old,
                    serial: a,
                    ..
                },
                Frame,
                Enter {
                    surface: new,
                    serial: b,
                    surface_x: px,
                    surface_y: py,
                    ..
                },
                Frame,
            ] = group
            else {
                panic!("换焦序列错误 {group:?}")
            };
            assert_eq!(a, b);
            let transition = if i == 0 {
                (&surface, &root, 300., 72.)
            } else {
                (&root, &surface, 4., 12.)
            };
            assert_eq!((old, new, *px, *py), transition);
        }
        if count > 10 {
            for (pair, x) in events[10..].chunks(2).zip([20., 10.]) {
                let [
                    wl_pointer::Event::Motion {
                        surface_x: px,
                        surface_y: py,
                        ..
                    },
                    Frame,
                ] = pair
                else {
                    panic!("同面重定位事件错误 {pair:?}")
                };
                assert_eq!((*px, *py), (x, 12.));
            }
        }
    };
    check(&s, 0, s0, s0, 290, &c, 2);
    assert_eq!(c.events.popup_wire, expected);

    if matches!(trigger, Trigger::Guard) {
        use smithay::wayland::compositor::{get_children, get_parent};
        use wl_pointer::Event::{Enter, Frame, Leave, Motion};

        // 角色位置始终为 (290,60)。改变的是菜单缓冲相对窗口几何的原点。
        let verify = |s: &NestedCompositor,
                      c: &TestClient,
                      dx: i32,
                      focus: &WlSurface,
                      count: usize| {
            parent_at(s, 1, 0);
            let origin: PointerTarget = (menu.clone(), (f64::from(698 - dx), 68.).into());
            let inside = focus == menu;
            let want = if inside {
                origin.clone()
            } else {
                (root_server.clone(), (408., 8.).into())
            };
            let events = c.events.pointer_events.as_slice();
            eprintln!(
                "Guard dx={dx} expected={count} wire={:?} events={events:?} hit={:?} last={:?} focus={:?}",
                c.events.popup_wire,
                s.surface_under(point),
                s.last_under,
                pointer.current_focus()
            );
            assert_eq!(events.len(), count);
            assert_eq!(c.events.popup_wire, expected);
            assert!(
                c.events.observe_frames && !s.retarget_after_dispatch && s.seat_buttons.is_empty()
            );
            assert!(get_parent(menu).is_none() && get_children(menu).is_empty());
            assert_eq!(s.xdg_shell_state.popup_surfaces().len(), 1);
            assert_eq!(role.get_parent_surface().as_ref(), Some(&root_server));
            assert_eq!(pointer.current_location(), point);
            assert_eq!(s.pointer_location, point);
            assert_eq!(s.surface_under(point), Some(want.clone()));
            assert_eq!(s.last_under, Some(want.clone()));
            assert_eq!(pointer.current_focus().as_ref(), Some(focus));
            // 旁点在收缩后的 [0,13) 内，排除整面解映或设置空区域。
            assert_eq!(s.popup_under((702., 80.).into()), Some(origin.clone()));
            assert_eq!(s.popup_under(point), inside.then_some(origin));
            with_renderer_surface_state(menu, |r| {
                assert_eq!(r.buffer().unwrap().id(), tile_id);
                assert_eq!(r.surface_size(), Some((102, 40).into()));
            })
            .unwrap();
            with_states(menu, |st| {
                let geometry = st
                    .cached_state
                    .get::<SurfaceCachedState>()
                    .current()
                    .geometry;
                assert_eq!(
                    geometry,
                    Some(Rectangle::new((dx, 0).into(), (96, 40).into()))
                );
                let r = st
                    .data_map
                    .get::<XdgPopupSurfaceData>()
                    .unwrap()
                    .lock()
                    .unwrap();
                assert_eq!(
                    r.current.geometry,
                    Rectangle::new((290, 60).into(), (96, 40).into())
                );
                assert_eq!(r.current_serial, Some(Serial::from(s0)));
                assert!(r.server_pending.is_none() && !r.current.positioner.reactive);
            });
        };

        xdg.set_window_geometry(6, 0, 96, 40);
        settle(&mut c, &mut d, &mut s);
        verify(&s, &c, 0, menu, 2);
        surface.commit();
        settle(&mut c, &mut d, &mut s);
        verify(&s, &c, 6, menu, 4);
        assert!(matches!(
            &c.events.pointer_events[2..],
            [
                Motion {
                    surface_x: 16.,
                    surface_y: 12.,
                    ..
                },
                Frame
            ]
        ));

        let region = c
            .events
            .compositor
            .as_ref()
            .unwrap()
            .create_region(&q, TestPixel);
        region.add(0, 0, 13, 40);
        surface.set_input_region(Some(&region));
        region.destroy();
        settle(&mut c, &mut d, &mut s);
        verify(&s, &c, 6, menu, 4);
        surface.commit();
        settle(&mut c, &mut d, &mut s);
        verify(&s, &c, 6, &root_server, 8);
        assert!(matches!(&c.events.pointer_events[4..],
            [Leave{surface:old,serial:a,..},Frame,Enter{surface:new,serial:b,surface_x:300.,surface_y:72.,..},Frame]
            if old==&surface && new==&root && a==b));

        surface.set_input_region(None);
        settle(&mut c, &mut d, &mut s);
        verify(&s, &c, 6, &root_server, 8);
        surface.commit();
        settle(&mut c, &mut d, &mut s);
        verify(&s, &c, 6, menu, 12);
        assert!(matches!(&c.events.pointer_events[8..],
            [Leave{surface:old,serial:a,..},Frame,Enter{surface:new,serial:b,surface_x:16.,surface_y:12.,..},Frame]
            if old==&root && new==&surface && a==b));
        return;
    }

    if matches!(trigger, Trigger::Idle) {
        use smithay::wayland::compositor::{get_children, get_parent};

        // 保留累计事件，不能让第一轮多报截掉后两轮证据。
        let target: PointerTarget = (menu.clone(), (698., 68.).into());
        let mut counts = Vec::new();
        let mut snapshots = Vec::new();
        let mut stable = true;
        for stage in ["control", "empty", "damage", "empty-again"] {
            if stage == "damage" {
                surface.damage(0, 0, 1, 1);
            }
            if stage != "control" {
                surface.commit();
            }
            settle(&mut c, &mut d, &mut s);
            let buffer =
                with_renderer_surface_state(menu, |r| r.buffer().map(|b| b.id())).flatten();
            let focus = pointer.current_focus();
            let hit = s.surface_under(point);
            let direct = role.get_parent_surface().as_ref() == Some(&root_server)
                && get_parent(menu).is_none()
                && get_children(menu).is_empty()
                && s.xdg_shell_state.popup_surfaces().len() == 1;
            let free = !pointer.is_grabbed()
                && s.seat_buttons.is_empty()
                && s.click_start().is_none()
                && !s.retarget_after_dispatch;
            let valid = c.events.observe_frames
                && direct
                && free
                && buffer.as_ref() == Some(&tile_id)
                && pointer.current_location() == point
                && s.pointer_location == point
                && focus.as_ref() == Some(menu)
                && hit.as_ref() == Some(&target)
                && s.last_under.as_ref() == Some(&target)
                && c.events.popup_wire == expected;
            stable &= valid;
            counts.push(c.events.pointer_events.len());
            snapshots.push(format!(
                "{stage} barrier={} valid={valid} direct={direct} free={free} buffer={buffer:?} focus={focus:?} hit={hit:?} last={:?} wire={:?} pointer={:?}",
                c.events.barrier, s.last_under, c.events.popup_wire, c.events.pointer_events
            ));
        }
        assert!(
            stable && counts == [2; 4],
            "PopupIdle counts={counts:?} expected_buffer={tile_id:?} stages={snapshots:#?}"
        );
        return;
    }

    if matches!(trigger, Trigger::Held) {
        use wayland_client::WEnum::Value;
        use wl_pointer::{
            ButtonState as Key,
            Event::{Button, Enter, Frame, Leave},
        };
        let original: PointerTarget = (menu.clone(), (698., 68.).into());
        let moved: PointerTarget = (menu.clone(), (714., 68.).into());
        let under: PointerTarget = (root_server.clone(), (408., 8.).into());
        let state = || {
            with_states(menu, |st| {
                let data = st.data_map.get::<XdgPopupSurfaceData>().unwrap();
                let r = data.lock().unwrap();
                (
                    r.configure_serial,
                    r.current_serial,
                    r.current,
                    r.server_pending,
                    r.pending_configures()
                        .iter()
                        .map(|p| (p.serial, p.state, p.reposition_token))
                        .collect::<Vec<_>>(),
                )
            })
        };
        let base = state();
        assert!(base.3.is_none() && base.4.is_empty());
        let held = |s: &NestedCompositor| {
            let grab = s.click_start().map(|g| (g.focus, g.location, g.button));
            (
                grab,
                pointer.current_focus(),
                s.last_under.clone(),
                pointer.current_location(),
                s.seat_buttons.to_vec(),
            )
        };
        s.handle_pointer_button(BTN_LEFT, ButtonState::Pressed, 102);
        settle(&mut c, &mut d, &mut s);
        let down = held(&s);
        let press_id = match &c.events.pointer_events[2..] {
            [
                Button {
                    serial,
                    time: 102,
                    button: BTN_LEFT,
                    state: Value(Key::Pressed),
                    ..
                },
                Frame,
            ] => Some(*serial),
            _ => None,
        };
        let bound = || press_id.is_some_and(|n| pointer.has_grab(n.into()));
        let start_ok = bound() && c.events.popup_wire == expected && state() == base;
        parent.set_window_geometry(16, 0, 368, 584);
        settle(&mut c, &mut d, &mut s);
        let pending_ok = held(&s) == down
            && bound()
            && c.events.pointer_events.len() == 4
            && c.events.popup_wire == expected
            && state() == base
            && s.surface_under(point) == Some(original.clone());
        root.commit();
        settle(&mut c, &mut d, &mut s);
        // 抓中分开观察实际命中与抓取归属，不能调用要求未抓取的 parent_at。
        let during = held(&s);
        let active = bound() && s.pointer_location == point && !s.retarget_after_dispatch;
        let dx = with_states(&root_server, |st| {
            st.cached_state
                .get::<SurfaceCachedState>()
                .current()
                .geometry
        });
        let hit = (
            s.popup_under(point),
            s.surface_under(point),
            s.popup_under((715., 80.).into()),
        );
        let cfg = state();
        let before_up = c.events.pointer_events.len();
        let wire_len = c.events.popup_wire.len();
        eprintln!(
            "held down={down:?} during={during:?} active={active} dx={dx:?} hit={hit:?} cfg={cfg:?} events={:?} wire={:?}",
            c.events.pointer_events, c.events.popup_wire
        );

        s.handle_pointer_button(BTN_LEFT, ButtonState::Released, 103);
        settle(&mut c, &mut d, &mut s);
        let released = held(&s);
        let cleared = |s: &NestedCompositor| {
            s.pointer_location == point
                && !pointer.is_grabbed()
                && s.click_map.is_none()
                && s.seat_buttons.is_empty()
                && !s.retarget_after_dispatch
        };
        let up_ok = cleared(&s)
            && state() == cfg
            && c.events.popup_wire.len() == wire_len
            && s.surface_under(point) == Some(under.clone());
        let after_up = c.events.pointer_events.len();
        eprintln!(
            "up snapshot={released:?} events={:?} wire={:?}",
            c.events.pointer_events, c.events.popup_wire
        );
        s.handle_pointer_button(BTN_LEFT, ButtonState::Released, 104);
        settle(&mut c, &mut d, &mut s);
        eprintln!(
            "extra-up events={:?} wire={:?}",
            c.events.pointer_events, c.events.popup_wire
        );
        assert!(start_ok && pending_ok && active);
        assert_eq!(
            down,
            (
                Some((Some(original.clone()), point, BTN_LEFT)),
                Some(menu.clone()),
                Some(original),
                point,
                vec![BTN_LEFT]
            )
        );
        assert_eq!(during, down);
        assert_eq!(dx, Some(Rectangle::new((16, 0).into(), (368, 584).into())));
        assert_eq!(hit, (None, Some(under.clone()), Some(moved)));
        assert_eq!(before_up, 4);
        assert_eq!(wire_len, 4);
        let next = serial(&c);
        assert_ne!(next, s0);
        expected.extend([
            Wire::Geometry(popup.id(), (280, 60, 96, 40)),
            Wire::Configure(xdg.id(), next),
        ]);
        assert_eq!(c.events.popup_wire, expected);
        let mut proposed = base.2;
        proposed.geometry.loc.x = 280;
        assert_eq!(
            cfg,
            (
                base.0,
                base.1,
                base.2,
                None,
                vec![(Serial::from(next), proposed, None)]
            )
        );
        assert!(up_ok);
        assert_eq!(
            released,
            (None, Some(root_server.clone()), Some(under), point, vec![])
        );
        assert_eq!(after_up, 10);
        assert_eq!(c.events.pointer_presses, 1);
        assert!(matches!(&c.events.pointer_events[4..],
            [Button{serial:r,time:103,button:BTN_LEFT,state:Value(Key::Released),..}, Frame,
             Leave{surface:old,serial:a,..}, Frame,
             Enter{surface:new,serial:b,surface_x:300.,surface_y:72.,..}, Frame]
             if Some(*r)!=press_id && a==b && a!=r && old==&surface && new==&root));
        assert_eq!(held(&s), released);
        assert!(cleared(&s) && state() == cfg);
        assert_eq!(
            s.surface_under(point),
            Some((root_server.clone(), (408., 8.).into()))
        );
        parent_at(&s, 1, 16);
        return;
    }

    if matches!(trigger, Trigger::FixedParent) {
        // 只移动父几何。局部横坐标始终是 290，无第二次配置、ACK 或弹层提交。
        let fixed = |s: &NestedCompositor, c: &TestClient, dx, count| {
            eprintln!(
                "fixed dx={dx} focus={:?} last={:?} hit={:?} events={:?} wire={:?}",
                pointer.current_focus(),
                s.last_under,
                s.surface_under(point),
                c.events.pointer_events,
                c.events.popup_wire
            );
            assert_eq!(c.events.popup_wire, expected);
            let clean = with_states(menu, |st| {
                let data = st.data_map.get::<XdgPopupSurfaceData>().unwrap();
                let r = data.lock().unwrap();
                r.pending_configures().is_empty() && r.server_pending.is_none()
            });
            assert!(clean);
            check(s, dx, s0, s0, 290, c, count);
        };
        fixed(&s, &c, 0, 2);
        // 698 → 714 → 710 → 704。中间两次实际命中同一根，原点均为 (408,8)。
        let mut prior = (0, 2);
        for (dx, count) in [(16, 6), (12, 6), (6, 10)] {
            for _ in 0..2 {
                parent.set_window_geometry(dx, 0, 368, 584);
                settle(&mut c, &mut d, &mut s);
                fixed(&s, &c, prior.0, prior.1);
                root.commit();
                settle(&mut c, &mut d, &mut s);
                fixed(&s, &c, dx, count);
                prior = (dx, count);
            }
        }
        return;
    }

    // 新局部 x、token、提交之前的父偏移及事件数、提交之后的事件数。
    let steps: &[(i32, Option<u32>, i32, usize, usize)] = match trigger {
        Trigger::Guard => unreachable!(),
        Trigger::Idle => unreachable!(),
        Trigger::Held => unreachable!(),
        Trigger::FixedParent => unreachable!(),
        Trigger::Press => &[(280, None, 16, 6, 10)],
        Trigger::Parent => &[(280, None, 16, 6, 10), (290, None, 0, 12, 14)],
        // 对照：只提交菜单，先移到 [598,694)，再回到 [704,800)。
        Trigger::Explicit => &[(190, Some(41), 0, 2, 6), (296, Some(42), 0, 6, 10)],
    };
    let mut ids = vec![s0];
    let mut old_x = 290;
    let mut old_dx = 0;
    let mut old_count = 2;
    for &(new_x, token, dx, before, after) in steps {
        let prev = *ids.last().unwrap();
        if let Some(t) = token {
            pos.set_offset(new_x - 290, 0);
            popup.reposition(&pos, t);
            expected.push(Wire::Token(popup.id(), t));
        } else {
            parent.set_window_geometry(dx, 0, 368, 584);
            settle(&mut c, &mut d, &mut s);
            check(&s, old_dx, prev, prev, old_x, &c, old_count);
            assert_eq!(c.events.popup_wire, expected);
            root.commit();
        }
        settle(&mut c, &mut d, &mut s);
        // 先留父已提交、弹层未 ACK 的原始现场，后续请求不能补救此前漏发。
        let snapshot = with_states(menu, |st| {
            let data = st.data_map.get::<XdgPopupSurfaceData>().unwrap();
            let r = data.lock().unwrap();
            (r.configure_serial, r.current_serial, r.current.geometry)
        });
        eprintln!(
            "pre-ack {trigger:?} dx={dx} state={snapshot:?} wire={:?} events={:?} seat={:?} focus={:?} last={:?} popup_hit={:?} hit={:?} deferred={}",
            c.events.popup_wire,
            c.events.pointer_events,
            pointer.current_location(),
            pointer.current_focus(),
            s.last_under,
            s.popup_under(point),
            s.surface_under(point),
            s.retarget_after_dispatch
        );
        assert_eq!(c.events.popup_wire.len(), expected.len() + 2);
        let next = serial(&c);
        assert!(!ids.contains(&next));
        ids.push(next);
        expected.extend([
            Wire::Geometry(popup.id(), (new_x, 60, 96, 40)),
            Wire::Configure(xdg.id(), next),
        ]);
        assert_eq!(c.events.popup_wire, expected);
        if matches!(trigger, Trigger::Press) {
            use wayland_client::WEnum::Value;
            use wl_pointer::{
                ButtonState as WireButton,
                Event::{Button, Enter, Frame, Leave},
            };
            // 不调用原 check：它要求旧焦点已经纠正，会在真正按下前截断错误路径。
            parent_at(&s, 1, 16);
            let target: PointerTarget = (root_server.clone(), (408., 8.).into());
            assert_eq!(
                snapshot,
                (
                    Some(Serial::from(s0)),
                    Some(Serial::from(s0)),
                    Rectangle::new((290, 60).into(), (96, 40).into())
                )
            );
            assert_eq!(
                s.popup_under((715., 80.).into()),
                Some((menu.clone(), (714., 68.).into()))
            );
            assert_eq!(s.popup_under(point), None);
            assert_eq!(s.surface_under(point), Some(target.clone()));
            assert_eq!(s.pointer_location, point);
            assert_eq!(pointer.current_location(), point);
            assert!(s.seat_buttons.is_empty() && s.click_start().is_none());
            let role_state = || {
                with_states(menu, |st| {
                    let data = st.data_map.get::<XdgPopupSurfaceData>().unwrap();
                    let r = data.lock().unwrap();
                    (
                        r.configure_serial,
                        r.current_serial,
                        r.current.geometry,
                        r.pending_configures()
                            .iter()
                            .map(|p| p.serial)
                            .collect::<Vec<_>>(),
                    )
                })
            };
            let initial = role_state();
            assert_eq!(initial.3, vec![Serial::from(next)]);
            let pre = (
                pointer.current_focus(),
                s.last_under.clone(),
                c.events.pointer_events.len(),
            );
            s.handle_pointer_button(BTN_LEFT, ButtonState::Pressed, 102);
            let grab = s.click_start().map(|g| (g.focus, g.location, g.button));
            let down = (
                pointer.current_focus(),
                s.last_under.clone(),
                s.seat_buttons.to_vec(),
            );
            settle(&mut c, &mut d, &mut s);
            let split = c.events.pointer_events.len();
            let press_serial = match &c.events.pointer_events[pre.2..] {
                [
                    ..,
                    Button {
                        serial,
                        time: 102,
                        button: BTN_LEFT,
                        state: Value(WireButton::Pressed),
                        ..
                    },
                    Frame,
                ] => Some(*serial),
                _ => None,
            };
            let bound = press_serial.is_some_and(|v| pointer.has_grab(v.into()));
            let stable = role_state() == initial
                && c.events.popup_wire == expected
                && pointer.current_focus() == down.0
                && s.last_under == down.1;
            eprintln!(
                "down pre={pre:?} down={down:?} grab={grab:?} bound={bound} events={:?} wire={:?}",
                c.events.pointer_events, c.events.popup_wire
            );
            // 不用漏投或迟换焦中断配平。所有接收面断言使用放键之前的快照。
            s.handle_pointer_button(BTN_LEFT, ButtonState::Released, 103);
            settle(&mut c, &mut d, &mut s);
            let events = &c.events.pointer_events;
            eprintln!(
                "up split={split} focus={:?} last={:?} held={:?} grabbed={} events={events:?} wire={:?}",
                pointer.current_focus(),
                s.last_under,
                s.seat_buttons,
                pointer.is_grabbed(),
                c.events.popup_wire
            );
            assert!(
                s.seat_buttons.is_empty() && !pointer.is_grabbed() && s.click_start().is_none()
            );
            assert_eq!(role_state(), initial);
            assert!(stable && bound);
            assert_eq!(c.events.pointer_presses, 1);
            assert_eq!(grab, Some((Some(target.clone()), point, BTN_LEFT)));
            assert_eq!(
                down,
                (
                    Some(root_server.clone()),
                    Some(target.clone()),
                    vec![BTN_LEFT]
                )
            );
            assert_eq!(split, pre.2 + 2, "按键处理期间出现额外换焦或其他事件");
            assert_eq!(pre, (Some(root_server.clone()), Some(target.clone()), 6));
            assert!(matches!(&events[2..6],
                [Leave{surface:old,serial:a,..},Frame,Enter{surface:new,serial:b,surface_x:300.,surface_y:72.,..},Frame]
                    if old==&surface && new==&root && a==b));
            assert!(matches!(&events[split..],
                [Button{serial,time:103,button:BTN_LEFT,state:Value(WireButton::Released),..},Frame]
                    if Some(*serial)!=press_serial));
            assert_eq!(c.events.popup_wire, expected);
            assert_eq!(pointer.current_focus(), Some(root_server.clone()));
            assert_eq!(s.last_under, Some(target));
            assert_eq!(pointer.current_location(), point);
            parent_at(&s, 1, 16);
            return;
        }
        check(&s, dx, prev, prev, old_x, &c, before);
        xdg.ack_configure(next);
        settle(&mut c, &mut d, &mut s);
        assert_eq!(c.events.popup_wire, expected);
        check(&s, dx, next, prev, old_x, &c, before);
        surface.commit();
        settle(&mut c, &mut d, &mut s);
        assert_eq!(c.events.popup_wire, expected);
        check(&s, dx, next, next, new_x, &c, after);
        if token.is_none() {
            parent.set_window_geometry(dx, 0, 368, 584);
            root.commit();
            settle(&mut c, &mut d, &mut s);
            check(&s, dx, next, next, new_x, &c, after);
            assert_eq!(c.events.popup_wire, expected);
        }
        old_dx = dx;
        old_count = after;
        old_x = new_x;
    }
}

#[test]
fn idle_popup_ignores_another_clients_unmapped_role() {
    popup_with_peer(PeerState::Unmapped);
}

#[test]
fn mapped_peer_preserves_idle_motion_suppression_and_input_region_handoff() {
    popup_with_peer(PeerState::Mapped);
}

#[test]
fn idle_popup_does_not_repeat_motion_on_another_clients_menu() {
    popup_with_peer(PeerState::FocusedMenu);
}

#[derive(Clone, Copy, Debug)]
enum PeerState {
    Unmapped,
    Mapped,
    FocusedMenu,
}

fn create_peer_popup(
    client: &TestClient,
    parent: &PointerWindow,
) -> (
    wl_surface::WlSurface,
    xdg_surface::XdgSurface,
    xdg_popup::XdgPopup,
) {
    create_peer_popup_at(client, parent, (0, 0))
}

fn create_peer_popup_at(
    client: &TestClient,
    parent: &PointerWindow,
    anchor: (i32, i32),
) -> (
    wl_surface::WlSurface,
    xdg_surface::XdgSurface,
    xdg_popup::XdgPopup,
) {
    assert_eq!(client.events.seat.as_ref().unwrap().version(), 5);
    let q = client.queue.handle();
    let shell = client.events.shell.as_ref().unwrap();
    let surface = client
        .events
        .compositor
        .as_ref()
        .unwrap()
        .create_surface(&q, ());
    let xdg = shell.get_xdg_surface(&surface, &q, Manual);
    let pos = shell.create_positioner(&q, ());
    pos.set_size(32, 32);
    pos.set_anchor_rect(anchor.0, anchor.1, 1, 1);
    pos.set_anchor(xdg_positioner::Anchor::TopLeft);
    pos.set_gravity(xdg_positioner::Gravity::BottomRight);
    let popup = xdg.get_popup(Some(&parent.1), &pos, &q, Manual);
    pos.destroy();
    surface.commit();
    (surface, xdg, popup)
}

fn map_peer_popup(
    client: &TestClient,
    menu: &wl_surface::WlSurface,
    xdg: &xdg_surface::XdgSurface,
    first: u32,
) -> wayland_client::protocol::wl_buffer::WlBuffer {
    xdg.ack_configure(first);
    let tile = client.shm_buffer(32, 32);
    menu.attach(Some(&tile), 0, 0);
    menu.commit();
    tile
}

fn popup_with_peer(state: PeerState) {
    use smithay::wayland::compositor::{get_children, get_parent};
    use wl_pointer::Event::{Enter, Frame, Leave};

    let (mut d, mut s, [mut a, mut b], [left, right]) = split_pointer_windows();
    assert_ne!(a.server_id, b.server_id);
    // 两端各收首次配置，B 的挂图必须在 A 的采样基准之前完成。
    let (peer, bx, bp) = create_peer_popup(&b, &right);
    settle(&mut b, &mut d, &mut s);
    let (menu, ax, ap) = create_peer_popup(&a, &left);
    settle(&mut a, &mut d, &mut s);
    let first = serial(&a);
    let initial = |popup, xdg, serial| {
        [
            Wire::Geometry(popup, (0, 0, 32, 32)),
            Wire::Configure(xdg, serial),
        ]
    };
    let aw = initial(ap.id(), ax.id(), first);
    let second = serial(&b);
    let bw = initial(bp.id(), bx.id(), second);
    assert_eq!(a.events.popup_wire, aw);
    assert_eq!(b.events.popup_wire, bw);
    let peer_tile = match state {
        PeerState::Unmapped => None,
        PeerState::Mapped | PeerState::FocusedMenu => {
            bx.ack_configure(second);
            let tile = b.shm_buffer(32, 32);
            peer.attach(Some(&tile), 0, 0);
            peer.commit();
            settle(&mut b, &mut d, &mut s);
            settle(&mut a, &mut d, &mut s);
            Some(tile)
        }
    };
    let tile = map_peer_popup(&a, &menu, &ax, first);
    settle(&mut a, &mut d, &mut s);
    settle(&mut b, &mut d, &mut s);

    let lookup = |c: &TestClient,
                  parent: &PointerWindow,
                  child: &wl_surface::WlSurface,
                  popup: &xdg_popup::XdgPopup| {
        let role = s
            .xdg_shell_state
            .popup_surfaces()
            .iter()
            .find(|r| r.wl_surface().client().unwrap().id() == c.server_id)
            .unwrap();
        let root = role.get_parent_surface().unwrap();
        assert_eq!(root.client().unwrap().id(), c.server_id);
        assert_eq!(root.id().protocol_id(), parent.0.id().protocol_id());
        assert_eq!(
            role.wl_surface().id().protocol_id(),
            child.id().protocol_id()
        );
        assert_eq!(
            role.xdg_popup().id().protocol_id(),
            popup.id().protocol_id()
        );
        (role.clone(), root)
    };
    let (ar, left_root) = lookup(&a, &left, &menu, &ap);
    let (br, right_root) = lookup(&b, &right, &peer, &bp);
    let peer_image = || {
        with_renderer_surface_state(br.wl_surface(), |r| {
            r.view()?;
            let image = r.buffer()?.id();
            (r.surface_size() == Some((32, 32).into())).then_some(image)
        })
        .flatten()
    };
    let peer_buffer = peer_tile.as_ref().map(|tile| {
        let image = peer_image().expect("B 应已映射");
        assert_eq!(image.protocol_id(), tile.id().protocol_id());
        image
    });
    let surface = ar.wl_surface();
    let buffer = with_renderer_surface_state(surface, |r| r.buffer().unwrap().id()).unwrap();
    assert_eq!(buffer.protocol_id(), tile.id().protocol_id());
    let pointer = s.seat.get_pointer().unwrap();
    assert_eq!(pointer.current_focus().as_ref(), Some(&left_root));
    let setup = std::mem::take(&mut a.events.pointer_events);
    assert!(b.events.pointer_events.is_empty());
    let peer_focused = matches!(state, PeerState::FocusedMenu);
    let point = if peer_focused {
        (418., 20.)
    } else {
        (18., 20.)
    }
    .into();
    s.handle_pointer_motion(point, 101);
    settle(&mut a, &mut d, &mut s);
    settle(&mut b, &mut d, &mut s);
    if peer_focused {
        // 右根与菜单原点相同，必须按 B 连接上的实际菜单对象确认进入。
        assert!(
            matches!((&a.events.pointer_events[..],&b.events.pointer_events[..]),
            ([Leave{surface:old,serial:x,..},Frame],[Enter{surface:new,serial:y,surface_x:10.,surface_y:12.,..},Frame])
            if old==&left.0 && new==&peer && x==y),
            "PopupPeerMenu setup={setup:?} A={:?} B={:?}",
            a.events.pointer_events,
            b.events.pointer_events
        );
    } else {
        assert!(
            matches!(&a.events.pointer_events[..],
        [Leave{surface:old,serial:x,..},Frame,Enter{surface:new,serial:y,surface_x:10.,surface_y:12.,..},Frame]
        if old==&left.0 && new==&menu && x==y),
            "{:?}",
            a.events.pointer_events
        );
        assert!(b.events.pointer_events.is_empty());
    }

    let menu_target: PointerTarget = (surface.clone(), (8., 8.).into());
    let root_target: PointerTarget = (left_root.clone(), (8., 8.).into());
    let peer_target: PointerTarget = (br.wl_surface().clone(), (408., 8.).into());
    let mut snapshots = Vec::new();
    let mut counts = Vec::new();
    let mut stable = true;
    #[derive(Debug, Clone, Copy)]
    enum Step {
        Control,
        Empty,
        Damage,
        Pending,
        Publish,
    }
    use Step::*;
    let steps: &[Step] = match state {
        PeerState::Unmapped | PeerState::FocusedMenu => &[Control, Empty, Damage],
        PeerState::Mapped => &[Control, Empty, Damage, Pending, Publish],
    };
    for &step in steps {
        let before = a.events.pointer_events.len();
        match step {
            Control => {}
            Empty | Publish => menu.commit(),
            Damage => {
                menu.damage(0, 0, 1, 1);
                menu.commit();
            }
            Pending => {
                let region = a
                    .events
                    .compositor
                    .as_ref()
                    .unwrap()
                    .create_region(&a.queue.handle(), TestPixel);
                region.add(0, 0, 8, 32);
                menu.set_input_region(Some(&region));
                region.destroy();
            }
        }
        settle(&mut a, &mut d, &mut s);
        settle(&mut b, &mut d, &mut s);
        let roles = s.xdg_shell_state.popup_surfaces();
        let registered = roles.len() == 2
            && [(&ar, &left_root), (&br, &right_root)]
                .into_iter()
                .all(|(role, root)| {
                    let child = role.wl_surface();
                    role.alive()
                        && role.is_initial_configure_sent()
                        && role.get_parent_surface().as_ref() == Some(root)
                        && get_parent(child).is_none()
                        && get_children(child).is_empty()
                        && roles.iter().any(|r| {
                            r.wl_surface() == child && r.xdg_popup().id() == role.xdg_popup().id()
                        })
                        && s.surface_to_window
                            .get(&root.id())
                            .and_then(|id| s.windows.get(id))
                            .is_some_and(|w| w.direct_popups.contains_key(&role.xdg_popup().id()))
                });
        let current = |child: &WlSurface| {
            with_states(child, |st| {
                let data = st.data_map.get::<XdgPopupSurfaceData>().unwrap();
                let r = data.lock().unwrap();
                (
                    r.configure_serial,
                    r.current_serial,
                    r.pending_configures()
                        .iter()
                        .map(|p| p.serial)
                        .collect::<Vec<_>>(),
                )
            })
        };
        let active = current(surface);
        let pending = current(br.wl_surface());
        let unmapped = with_renderer_surface_state(br.wl_surface(), |r| {
            r.view().is_none() && r.buffer().is_none()
        })
        .unwrap_or(false);
        let image = with_renderer_surface_state(surface, |r| {
            r.view().and_then(|_| r.buffer().map(|b| b.id()))
        })
        .flatten();
        let focus = pointer.current_focus();
        let hit = s.surface_under(point);
        let free = s.host_focused
            && !pointer.is_grabbed()
            && !s.seat.get_keyboard().unwrap().is_grabbed()
            && s.seat_buttons.is_empty()
            && s.popup_owner().is_none()
            && s.click_start().is_none()
            && !s.retarget_after_dispatch
            && s.cut_gate.is_none()
            && !s.dragging_divider
            && s.divider_drag_button.is_none()
            && s.pointer_drag.is_none()
            && s.started_source.is_none()
            && s.click_map.is_none();
        let peer_hit = s.popup_under((418., 20.).into());
        let peer_now = peer_image();
        let peer_ok = match state {
            PeerState::Unmapped => unmapped && pending == (None, None, vec![Serial::from(second)]),
            PeerState::Mapped | PeerState::FocusedMenu => {
                !unmapped
                    && peer_now.is_some()
                    && peer_now == peer_buffer
                    && pending
                        == (
                            Some(Serial::from(second)),
                            Some(Serial::from(second)),
                            vec![],
                        )
                    && peer_hit.as_ref() == Some(&peer_target)
            }
        };
        // 两面原点相同。按本次增量核对交接，先前的多报不能冲掉换焦证据。
        let published = matches!(step, Publish);
        let target = if peer_focused {
            &peer_target
        } else if published {
            &root_target
        } else {
            &menu_target
        };
        let handoff = !published
            || matches!(a.events.pointer_events.get(before..),
            Some([Leave{surface:old,serial:x,..},Frame,Enter{surface:new,serial:y,surface_x:10.,surface_y:12.,..},Frame])
            if old==&menu && new==&left.0 && x==y);
        let valid = registered
            && free
            && peer_ok
            && handoff
            && s.popup_under(point).as_ref() == (!published).then_some(target)
            && s.popup_under((12., 20.).into()).as_ref() == Some(&menu_target)
            && active == (Some(Serial::from(first)), Some(Serial::from(first)), vec![])
            && image.as_ref() == Some(&buffer)
            && pointer.current_location() == point
            && s.pointer_location == point
            && hit.as_ref() == Some(target)
            && s.last_under.as_ref() == Some(target)
            && focus.as_ref() == Some(&target.0)
            && a.events.observe_frames
            && b.events.observe_frames
            && a.events.popup_wire == aw
            && b.events.popup_wire == bw;
        stable &= valid;
        counts.push((a.events.pointer_events.len(), b.events.pointer_events.len()));
        snapshots.push(format!(
            "{step:?} before={before} handoff={handoff} peer_hit={peer_hit:?} peer_now={peer_now:?} peer_ok={peer_ok} valid={valid} registered={registered} free={free} unmapped={unmapped} current={active:?}/{pending:?} image={image:?} focus={focus:?} hit={hit:?} last={:?} A barrier={} wire={:?} events={:?} B barrier={} wire={:?} events={:?}",
            s.last_under,a.events.barrier,a.events.popup_wire,a.events.pointer_events,b.events.barrier,b.events.popup_wire,b.events.pointer_events
        ));
    }
    let expected: &[(usize, usize)] = match state {
        PeerState::Unmapped => &[(4, 0); 3],
        PeerState::FocusedMenu => &[(2, 2); 3],
        PeerState::Mapped => &[(4, 0), (4, 0), (4, 0), (4, 0), (8, 0)],
    };
    assert!(
        stable && counts.as_slice() == expected,
        "PopupMulti counts={counts:?} state={state:?} peer_buffer={peer_buffer:?} A={surface:?} B={:?} buffer={buffer:?} setup={setup:?} stages={snapshots:#?}",
        br.wl_surface()
    );
}

#[test]
fn idle_popup_does_not_repeat_motion_on_another_clients_root() {
    check_peer_root(false);
}

#[test]
fn idle_popup_ignores_a_third_clients_unmapped_subsurface() {
    check_peer_root(true);
}

// C 保持独立客户端连接和服务端资源，按连接解析客户端数字 ID。只绑定 compositor 和 subcompositor。
struct EmptyPeer {
    client: TestClient,
    parent: WlSurface,
    child: WlSurface,
    role: smithay::reexports::wayland_server::protocol::wl_subsurface::WlSubsurface,
}

fn empty_peer_subsurface(d: &mut Display<NestedCompositor>, s: &mut NestedCompositor) -> EmptyPeer {
    use smithay::reexports::wayland_server::protocol::wl_subsurface::WlSubsurface;
    let (server, socket) = UnixStream::pair().unwrap();
    let owner = d
        .handle()
        .insert_client(server, Arc::new(NestedClientData::default()))
        .unwrap();
    let conn = Connection::from_socket(socket).unwrap();
    let queue = conn.new_event_queue();
    let q = queue.handle();
    let bind = super::super::content_tests::BindSub::default();
    let _registry = conn.display().get_registry(&q, bind.clone());
    let mut client = TestClient {
        conn,
        queue,
        server_id: owner.id(),
        events: ClientEvents::default(),
    };
    settle(&mut client, d, s);
    let compositor = client.events.compositor.as_ref().unwrap();
    let p = compositor.create_surface(&q, ());
    let c = compositor.create_surface(&q, ());
    let link = bind.0.get().unwrap().get_subsurface(&c, &p, &q, TestPixel);
    settle(&mut client, d, s);
    let parent = owner
        .object_from_protocol_id::<WlSurface>(&s.display_handle, p.id().protocol_id())
        .unwrap();
    let child = owner
        .object_from_protocol_id::<WlSurface>(&s.display_handle, c.id().protocol_id())
        .unwrap();
    let role = owner
        .object_from_protocol_id::<WlSubsurface>(&s.display_handle, link.id().protocol_id())
        .unwrap();
    EmptyPeer {
        client,
        parent,
        child,
        role,
    }
}

impl EmptyPeer {
    fn intact(&self, s: &NestedCompositor) -> bool {
        use smithay::wayland::compositor::{
            SUBSURFACE_ROLE, SubsurfaceUserData, get_children, get_parent, get_role,
        };
        let id = &self.client.server_id;
        let bare = |surface: &WlSurface| {
            surface.client().is_some_and(|owner| &owner.id() == id)
                && !s.surface_to_window.contains_key(&surface.id())
                && with_states(surface, |st| {
                    let mut attrs = st.cached_state.get::<SurfaceAttributes>();
                    attrs.current().buffer.is_none() && attrs.pending().buffer.is_none()
                })
                && with_renderer_surface_state(surface, |r| {
                    r.buffer().is_none() && r.view().is_none()
                })
                .unwrap_or(true)
        };
        s.subsurface_roles == 1
            && self.role.client().is_some_and(|owner| &owner.id() == id)
            && self
                .role
                .data::<SubsurfaceUserData>()
                .is_some_and(|r| r.surface() == &self.child)
            && self.parent != self.child
            && bare(&self.parent)
            && bare(&self.child)
            && get_role(&self.parent).is_none()
            && get_role(&self.child) == Some(SUBSURFACE_ROLE)
            && get_parent(&self.parent).is_none()
            && get_parent(&self.child).as_ref() == Some(&self.parent)
            && get_children(&self.parent) == [self.child.clone()]
            && get_children(&self.child).is_empty()
            && s.xdg_shell_state
                .toplevel_surfaces()
                .iter()
                .all(|t| !t.wl_surface().id().same_client_as(&self.parent.id()))
            && s.xdg_shell_state
                .popup_surfaces()
                .iter()
                .all(|p| !p.wl_surface().id().same_client_as(&self.parent.id()))
    }
}

fn check_peer_root(with_third: bool) {
    use smithay::wayland::compositor::{get_children, get_parent};
    use wl_pointer::Event::{Enter, Frame, Leave};

    let (mut d, mut s, [mut a, mut b], [left, right]) = split_pointer_windows();
    assert_ne!(a.server_id, b.server_id);
    assert_eq!(b.events.seat.as_ref().unwrap().version(), 5);
    assert_eq!(s.subsurface_roles, 0);
    let third = with_third.then(|| empty_peer_subsurface(&mut d, &mut s));
    if let Some(c) = &third {
        assert_ne!(c.client.server_id, a.server_id);
        assert_ne!(c.client.server_id, b.server_id);
        assert!(c.intact(&s));
    }
    // B 只持有简单根面，连未映射的弹窗角色也不创建。
    let (menu, xdg, popup) = create_peer_popup(&a, &left);
    settle(&mut a, &mut d, &mut s);
    let first = serial(&a);
    let expected = [
        Wire::Geometry(popup.id(), (0, 0, 32, 32)),
        Wire::Configure(xdg.id(), first),
    ];
    assert_eq!(a.events.popup_wire, expected);
    let tile = map_peer_popup(&a, &menu, &xdg, first);
    settle(&mut a, &mut d, &mut s);
    settle(&mut b, &mut d, &mut s);

    let [only] = s.xdg_shell_state.popup_surfaces() else {
        panic!("仅 A 应有弹窗")
    };
    let role = only.clone();
    let surface = role.wl_surface();
    let parent = role.get_parent_surface().unwrap();
    assert_eq!(surface.client().unwrap().id(), a.server_id);
    assert_eq!(surface.id().protocol_id(), menu.id().protocol_id());
    assert_eq!(
        role.xdg_popup().id().protocol_id(),
        popup.id().protocol_id()
    );
    assert_eq!(parent.client().unwrap().id(), a.server_id);
    assert_eq!(parent.id().protocol_id(), left.0.id().protocol_id());
    let owner = s.surface_to_window[&parent.id()];
    let other = s
        .windows
        .values()
        .find(|w| w._client_id.as_ref() == Some(&b.server_id))
        .unwrap();
    let root = other.toplevel.wl_surface().clone();
    let right_id = other.window_id;
    assert_eq!(root.client().unwrap().id(), b.server_id);
    assert_eq!(root.id().protocol_id(), right.0.id().protocol_id());
    let image = || {
        with_renderer_surface_state(surface, |r| {
            r.view()?;
            r.buffer().map(|b| b.id())
        })
        .flatten()
    };
    let buffer = image().unwrap();
    assert_eq!(buffer.protocol_id(), tile.id().protocol_id());

    let pointer = s.seat.get_pointer().unwrap();
    assert_eq!(pointer.current_focus().as_ref(), Some(&parent));
    let setup = std::mem::take(&mut a.events.pointer_events);
    assert!(
        b.events.pointer_events.is_empty(),
        "{:?}",
        b.events.pointer_events
    );
    let point = (600., 120.).into();
    s.handle_pointer_motion(point, 101);
    settle(&mut a, &mut d, &mut s);
    settle(&mut b, &mut d, &mut s);
    assert!(
        matches!((a.events.pointer_events.as_slice(),b.events.pointer_events.as_slice()),
        ([Leave{surface:old,serial:x,..},Frame],[Enter{surface:new,serial:y,surface_x:192.,surface_y:112.,..},Frame])
        if old==&left.0 && new==&right.0 && x==y),
        "跨连接落位 A={:?} B={:?} setup={setup:?}",
        a.events.pointer_events,
        b.events.pointer_events
    );

    let target: PointerTarget = (root.clone(), (408., 8.).into());
    let menu_target: PointerTarget = (surface.clone(), (8., 8.).into());
    let mut snapshots = Vec::new();
    let mut counts = Vec::new();
    let mut stable = true;
    for stage in ["control", "empty", "damage"] {
        if stage == "damage" {
            menu.damage(0, 0, 1, 1);
        }
        if stage != "control" {
            menu.commit();
        }
        // B 的事件可能由 A 的请求产生，必须先派发 A 再收 B。
        settle(&mut a, &mut d, &mut s);
        settle(&mut b, &mut d, &mut s);
        let current = with_states(surface, |st| {
            let data = st.data_map.get::<XdgPopupSurfaceData>().unwrap();
            let r = data.lock().unwrap();
            (
                r.configure_serial,
                r.current_serial,
                r.pending_configures().is_empty(),
                r.server_pending.is_none(),
            )
        });
        let registered = matches!(s.xdg_shell_state.popup_surfaces(),[r]
            if r.alive() && r.wl_surface()==surface && r.xdg_popup().id()==role.xdg_popup().id()
                && r.get_parent_surface().as_ref()==Some(&parent))
            && s.pointer_window(owner)
                .is_some_and(|w| w.direct_popups.contains_key(&role.xdg_popup().id()))
            && get_parent(surface).is_none()
            && get_children(surface).is_empty();
        let third_ok = third.as_ref().is_some_and(|c| c.intact(&s));
        let simple = s.pointer_window(right_id).is_some_and(|w| {
            w.toplevel.wl_surface() == &root
                && !w.content.custom_input()
                && w.direct_popups.is_empty()
        }) && get_children(&root).is_empty()
            && match &third {
                None => s.subsurface_roles == 0,
                Some(_) => third_ok,
            };
        let free = s.host_focused
            && !pointer.is_grabbed()
            && !s.seat.get_keyboard().unwrap().is_grabbed()
            && s.seat_buttons.is_empty()
            && s.click_start().is_none()
            && s.popup_owner().is_none()
            && s.click_map.is_none()
            && s.cut_gate.is_none()
            && !s.retarget_after_dispatch
            && !s.dragging_divider
            && s.divider_drag_button.is_none()
            && s.pointer_drag.is_none()
            && s.started_source.is_none();
        let focus = pointer.current_focus();
        let hit = s.surface_under(point);
        let side = s.popup_under((18., 20.).into());
        let now = image();
        let valid = registered
            && simple
            && free
            && now.as_ref() == Some(&buffer)
            && current
                == (
                    Some(Serial::from(first)),
                    Some(Serial::from(first)),
                    true,
                    true,
                )
            && s.pointer_location == point
            && pointer.current_location() == point
            && s.popup_under(point).is_none()
            && side.as_ref() == Some(&menu_target)
            && hit.as_ref() == Some(&target)
            && s.last_under.as_ref() == Some(&target)
            && focus.as_ref() == Some(&root)
            && a.events.observe_frames
            && b.events.observe_frames
            && a.events.popup_wire == expected
            && b.events.popup_wire.is_empty();
        stable &= valid;
        counts.push((a.events.pointer_events.len(), b.events.pointer_events.len()));
        let third_ids = third.as_ref().map(|c| {
            (
                &c.client.server_id,
                c.parent.id(),
                c.child.id(),
                c.role.id(),
                third_ok,
            )
        });
        snapshots.push(format!(
            "{stage} third={third_ids:?} roles={} valid={valid} registered={registered} simple={simple} free={free} current={current:?} image={now:?} focus={focus:?} hit={hit:?} side={side:?} last={:?} A barrier={} wire={:?} events={:?} B barrier={} wire={:?} events={:?}",
            s.subsurface_roles,s.last_under,a.events.barrier,a.events.popup_wire,a.events.pointer_events,b.events.barrier,b.events.popup_wire,b.events.pointer_events
        ));
    }
    assert!(
        stable && counts == [(2, 2); 3],
        "PopupPeerFocus counts={counts:?} A={surface:?} B={root:?} buffer={buffer:?} setup={setup:?} stages={snapshots:#?}"
    );
}

#[test]
fn restoring_popup_input_takes_stationary_focus_from_peer_root() {
    restore_peer_input(PeerFocus::Root);
}

#[test]
fn restoring_popup_input_takes_stationary_focus_from_peer_menu() {
    restore_peer_input(PeerFocus::Menu);
}

#[derive(Clone, Copy, Debug)]
enum PeerFocus {
    Root,
    Menu,
}

fn restore_peer_input(source: PeerFocus) {
    use smithay::wayland::{compositor::get_children, shell::xdg::SurfaceCachedState};
    use wl_pointer::Event::{Enter, Frame, Leave};

    let (mut d, mut s, [mut a, mut b], [left, right]) = split_pointer_windows();
    assert_ne!(a.server_id, b.server_id);
    assert_eq!(b.events.seat.as_ref().unwrap().version(), 5);
    // 原夹具的根图只有一个像素。先按真实槽位尺寸挂图，锚点必须在父窗口内。
    let mut prepare = |c: &mut TestClient, win: &PointerWindow, slot: u8| {
        settle(c, &mut d, &mut s);
        let (w, h) = *c.events.sizes.last().unwrap();
        assert_eq!((w, h), (384, 584));
        let image = c.shm_buffer(w, h);
        win.1.set_window_geometry(0, 0, w, h);
        win.0.attach(Some(&image), 0, 0);
        win.0.damage(0, 0, w, h);
        win.0.commit();
        settle(c, &mut d, &mut s);
        let placed = s.current_placements();
        assert_eq!(placed.len(), 2);
        let &(_, id, rect) = placed.iter().find(|p| p.0 == slot).unwrap();
        assert_eq!(
            (rect.x, rect.y, rect.width, rect.height),
            (8 + 400 * i32::from(slot), 8, 384, 584)
        );
        let window = s.pointer_window(id).unwrap();
        let root = window.toplevel.wl_surface();
        assert_eq!(root.client().unwrap().id(), c.server_id);
        assert_eq!(root.id().protocol_id(), win.0.id().protocol_id());
        assert!(!window.content.custom_input() && get_children(root).is_empty());
        assert_eq!(
            window.pending_buffer.as_ref().unwrap().id().protocol_id(),
            image.id().protocol_id()
        );
        with_states(root, |st| {
            let geometry = st
                .cached_state
                .get::<SurfaceCachedState>()
                .current()
                .geometry;
            assert_eq!(geometry, Some(Rectangle::new((0, 0).into(), (w, h).into())));
        });
        (root.clone(), image)
    };
    let (parent, _left_image) = prepare(&mut a, &left, 0);
    let (root, _right_image) = prepare(&mut b, &right, 1);

    // B 菜单和右根共用原点，必须同时区分服务端焦点及客户端收件面。
    let peer = match source {
        PeerFocus::Root => None,
        PeerFocus::Menu => {
            let (child, bx, bp) = create_peer_popup(&b, &right);
            settle(&mut b, &mut d, &mut s);
            let second = serial(&b);
            let expected = [
                Wire::Geometry(bp.id(), (0, 0, 32, 32)),
                Wire::Configure(bx.id(), second),
            ];
            assert_eq!(b.events.popup_wire, expected);
            let image = map_peer_popup(&b, &child, &bx, second);
            settle(&mut b, &mut d, &mut s);
            settle(&mut a, &mut d, &mut s);
            let [only] = s.xdg_shell_state.popup_surfaces() else {
                panic!("B 应先独立映射")
            };
            let server = only.wl_surface().clone();
            assert_eq!(server.client().unwrap().id(), b.server_id);
            assert_eq!(server.id().protocol_id(), child.id().protocol_id());
            assert_eq!(only.xdg_popup().id().protocol_id(), bp.id().protocol_id());
            assert_eq!(only.get_parent_surface().as_ref(), Some(&root));
            let id = with_renderer_surface_state(&server, |r| r.buffer().unwrap().id()).unwrap();
            assert_eq!(id.protocol_id(), image.id().protocol_id());
            Some((
                child,
                server,
                only.xdg_popup().id(),
                image,
                id,
                second,
                expected,
            ))
        }
    };
    let anchor = (376, 12);
    let &(width, height) = a.events.sizes.last().unwrap();
    assert!(anchor.0 >= 0 && anchor.0 + 1 <= width && anchor.1 >= 0 && anchor.1 + 1 <= height);
    let (menu, xdg, popup) = create_peer_popup_at(&a, &left, anchor);
    settle(&mut a, &mut d, &mut s);
    let first = serial(&a);
    let wire = [
        Wire::Geometry(popup.id(), (376, 12, 32, 32)),
        Wire::Configure(xdg.id(), first),
    ];
    assert_eq!(a.events.popup_wire, wire);
    // 菜单覆盖 [384,416)，起初只接收 [384,400)，右根从 408 开始。
    let region = a
        .events
        .compositor
        .as_ref()
        .unwrap()
        .create_region(&a.queue.handle(), TestPixel);
    region.add(0, 0, 16, 32);
    menu.set_input_region(Some(&region));
    region.destroy();
    let tile = map_peer_popup(&a, &menu, &xdg, first);
    settle(&mut a, &mut d, &mut s);
    settle(&mut b, &mut d, &mut s);
    let roles = s.xdg_shell_state.popup_surfaces();
    assert_eq!(roles.len(), if peer.is_some() { 2 } else { 1 });
    let role = roles
        .iter()
        .find(|r| r.wl_surface().client().unwrap().id() == a.server_id)
        .unwrap()
        .clone();
    let surface = role.wl_surface();
    assert_eq!(surface.client().unwrap().id(), a.server_id);
    assert_eq!(surface.id().protocol_id(), menu.id().protocol_id());
    assert_eq!(
        role.xdg_popup().id().protocol_id(),
        popup.id().protocol_id()
    );
    assert_eq!(role.get_parent_surface().as_ref(), Some(&parent));
    let buffer = with_renderer_surface_state(surface, |r| r.buffer().unwrap().id()).unwrap();
    assert_eq!(buffer.protocol_id(), tile.id().protocol_id());

    let pointer = s.seat.get_pointer().unwrap();
    assert_eq!(pointer.current_focus().as_ref(), Some(&parent));
    let setup = std::mem::take(&mut a.events.pointer_events);
    assert!(b.events.pointer_events.is_empty());
    let point = (412., 32.).into();
    let (receiver, prior) = match &peer {
        None => (&right.0, &root),
        Some((child, server, ..)) => (child, server),
    };
    let from: PointerTarget = (prior.clone(), (408., 8.).into());
    let to: PointerTarget = (surface.clone(), (384., 20.).into());
    let verify = |s: &NestedCompositor, a: &TestClient, b: &TestClient, count: usize| {
        let want = if count == 4 { &to } else { &from };
        eprintln!(
            "PeerGuard source={source:?} expected={count} setup={setup:?} focus={:?} last={:?} hit={:?} A={:?} B={:?} wire={:?}/{:?} barriers={}/{}",
            pointer.current_focus(),
            s.last_under,
            s.surface_under(point),
            a.events.pointer_events,
            b.events.pointer_events,
            a.events.popup_wire,
            b.events.popup_wire,
            a.events.barrier,
            b.events.barrier
        );
        assert_eq!(
            (a.events.pointer_events.len(), b.events.pointer_events.len()),
            (count, count)
        );
        assert_eq!(a.events.popup_wire, wire);
        assert!(a.events.observe_frames && b.events.observe_frames);
        let roles = s.xdg_shell_state.popup_surfaces();
        assert!(roles.iter().any(|p| p.alive()
            && p.wl_surface() == surface
            && p.xdg_popup().id() == role.xdg_popup().id()));
        match &peer {
            None => {
                assert_eq!(roles.len(), 1);
                assert!(b.events.popup_wire.is_empty());
                assert_eq!(s.popup_under(point), (count == 4).then_some(to.clone()));
            }
            Some((_, server, role_id, _image, id, second, expected)) => {
                assert_eq!(roles.len(), 2);
                assert!(roles.iter().any(|p| p.alive()
                    && p.wl_surface() == server
                    && &p.xdg_popup().id() == role_id
                    && p.get_parent_surface().as_ref() == Some(&root)));
                assert_eq!(&b.events.popup_wire, expected);
                assert_eq!(
                    s.core.compositor.focus.window,
                    Some(s.surface_to_window[&parent.id()])
                );
                assert_eq!(s.popup_under(point).as_ref(), Some(want));
                // A 的右边界为 416，此点应一直能命中 B，排除 B 消失导致的换焦。
                assert_eq!(s.popup_under((420., 32.).into()).as_ref(), Some(&from));
                with_renderer_surface_state(server, |r| {
                    assert!(r.view().is_some());
                    assert_eq!(r.surface_size(), Some((32, 32).into()));
                    assert_eq!(&r.buffer().unwrap().id(), id);
                })
                .unwrap();
                with_states(server, |st| {
                    let data = st.data_map.get::<XdgPopupSurfaceData>().unwrap();
                    let r = data.lock().unwrap();
                    assert_eq!(r.current_serial, Some(Serial::from(*second)));
                    assert_eq!(r.configure_serial, r.current_serial);
                    assert!(r.pending_configures().is_empty() && r.server_pending.is_none());
                });
            }
        }
        assert!(
            s.host_focused
                && s.seat_buttons.is_empty()
                && !pointer.is_grabbed()
                && !s.retarget_after_dispatch
        );
        assert!(s.popup_owner().is_none() && s.pointer_drag.is_none() && s.subsurface_roles == 0);
        assert!(
            s.cut_gate.is_none()
                && !s.dragging_divider
                && s.click_start().is_none()
                && s.click_map.is_none()
        );
        assert!(!s.seat.get_keyboard().unwrap().is_grabbed());
        assert_eq!(s.pointer_location, point);
        assert_eq!(pointer.current_location(), point);
        assert_eq!(pointer.current_focus().as_ref(), Some(&want.0));
        assert_eq!(s.last_under.as_ref(), Some(want));
        assert_eq!(s.surface_under(point).as_ref(), Some(want));
        assert_eq!(s.popup_under((388., 32.).into()).as_ref(), Some(&to));
        with_renderer_surface_state(surface, |r| {
            assert_eq!(r.surface_size(), Some((32, 32).into()));
            assert_eq!(r.buffer().unwrap().id(), buffer);
        })
        .unwrap();
        with_states(surface, |st| {
            let mut attrs = st.cached_state.get::<SurfaceAttributes>();
            match &attrs.current().input_region {
                Some(input) => {
                    assert_eq!(count, 2);
                    assert!(input.contains((4, 12)) && !input.contains((28, 12)));
                }
                None => assert_eq!(count, 4),
            }
            drop(attrs);
            let data = st.data_map.get::<XdgPopupSurfaceData>().unwrap();
            let r = data.lock().unwrap();
            assert_eq!(r.current_serial, Some(Serial::from(first)));
            assert_eq!(
                r.current.geometry,
                Rectangle::new(anchor.into(), (32, 32).into())
            );
            assert!(r.pending_configures().is_empty() && r.server_pending.is_none());
        });
    };

    s.handle_pointer_motion(point, 101);
    settle(&mut a, &mut d, &mut s);
    settle(&mut b, &mut d, &mut s);
    verify(&s, &a, &b, 2);
    assert!(
        matches!((&a.events.pointer_events[..],&b.events.pointer_events[..]),
        ([Leave{surface:old,serial:x,..},Frame],[Enter{surface:new,serial:y,surface_x:4.,surface_y:24.,..},Frame])
        if old==&left.0 && new==receiver && x==y)
    );

    menu.set_input_region(None);
    settle(&mut a, &mut d, &mut s);
    settle(&mut b, &mut d, &mut s);
    verify(&s, &a, &b, 2);
    menu.commit();
    settle(&mut a, &mut d, &mut s);
    settle(&mut b, &mut d, &mut s);
    verify(&s, &a, &b, 4);
    assert!(
        matches!((&b.events.pointer_events[2..],&a.events.pointer_events[2..]),
        ([Leave{surface:old,serial:x,..},Frame],[Enter{surface:new,serial:y,surface_x:28.,surface_y:12.,..},Frame])
        if old==receiver && new==&menu && x==y)
    );
}
