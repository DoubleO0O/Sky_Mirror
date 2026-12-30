//! 同步子面随父发布。用实际 Wayland 连接观察每次提交，只有宿主输入与时钟受控。
//! 旧实现会在子面回调读到旧视图，或在换图时读到临时空视图。各例独立创建并释放连接。
use super::*;
use ButtonState::{Pressed, Released};
use wayland_client::{WEnum::Value, protocol::wl_output};
use wl_pointer::{
    ButtonState as Wire,
    Event::{Button, Enter, Frame, Leave, Motion},
};

fn setup() -> (Tree, wl_surface::WlSurface, WlSubsurface) {
    let (mut t, menu, role) = popup_child_with_size(true, (16, 8));
    t.s.retarget_time = crate::host::RetargetTime::new(|| 885);
    (t, menu, role)
}

fn events(t: &mut Tree) -> Vec<wl_pointer::Event> {
    t.sync();
    std::mem::take(&mut t.c.events.pointer_events)
}

#[test]
fn parent_position_publishes_only_the_final_origin() {
    let (mut t, menu, role) = setup();
    let (child, origin) = t.s.last_under.clone().unwrap();
    role.set_position(-2, -3);
    assert!(events(&mut t).is_empty());
    assert_eq!(t.s.last_under.as_ref().unwrap().1, origin);

    menu.commit();
    let wire = events(&mut t);
    assert!(
        matches!(
            &wire[..],
            [
                Motion {
                    time: 885,
                    surface_x: 3.,
                    surface_y: 4.
                },
                Frame
            ]
        ),
        "{wire:?}"
    );
    assert_eq!(t.s.last_under, Some((child, (18., 18.).into())));

    // 空提交保留原有的一次同步。
    menu.commit();
    let wire = events(&mut t);
    assert!(
        matches!(
            &wire[..],
            [
                Motion {
                    time: 885,
                    surface_x: 3.,
                    surface_y: 4.
                },
                Frame
            ]
        ),
        "{wire:?}"
    );
}

#[test]
fn two_children_publish_once_per_parent_commit_even_in_one_dispatch() {
    let (mut t, menu, role) = setup();
    let other = t.bare();
    let sibling = t.bind(&other, &menu);
    sibling.set_position(24, 24);
    other.attach(Some(&t.c.shm_buffer(4, 4)), 0, 0);
    other.commit();
    role.set_position(-2, -3);
    assert!(events(&mut t).is_empty());
    menu.commit();
    role.set_position(-3, -4);
    menu.commit();
    let wire = events(&mut t);
    assert!(
        matches!(
            &wire[..],
            [
                Motion {
                    time: 885,
                    surface_x: 3.,
                    surface_y: 4.
                },
                Frame,
                Motion {
                    time: 885,
                    surface_x: 4.,
                    surface_y: 5.
                },
                Frame
            ]
        ),
        "{wire:?}"
    );
}

#[test]
fn inherited_sync_waits_for_the_publishing_ancestor() {
    let (mut t, menu, _) = setup();
    let leaf = t.bare();
    let link = t.bind(&leaf, &t.x);
    link.set_desync();
    leaf.attach(Some(&t.c.shm_buffer(8, 8)), 0, 0);
    leaf.commit();
    t.x.commit();
    assert!(events(&mut t).is_empty());
    menu.commit();
    let wire = events(&mut t);
    assert!(
        matches!(&wire[..], [
            Leave { surface: old, .. }, Frame,
            Enter { surface: new, surface_x: 1., surface_y: 1., .. }, Frame
        ] if old == &t.x && new == &leaf),
        "{wire:?}"
    );
}

fn point_near_edge(t: &mut Tree) {
    t.s.handle_pointer_motion((32., 23.).into(), 884);
    let wire = events(t);
    assert!(
        matches!(
            &wire[..],
            [
                Motion {
                    time: 884,
                    surface_x: 12.,
                    surface_y: 2.
                },
                Frame
            ]
        ),
        "{wire:?}"
    );
}

fn assert_parent_enter(t: &mut Tree, menu: &wl_surface::WlSurface) {
    let wire = events(t);
    assert!(
        matches!(&wire[..], [
            Leave { surface: old, serial: l }, Frame,
            Enter { surface: new, serial: r, surface_x: 12., surface_y: 2. }, Frame
        ] if old == &t.x && new == menu && l == r),
        "{wire:?}"
    );
}

#[test]
fn scale_and_rotation_leave_the_child_without_an_old_motion() {
    for rotate in [false, true] {
        let (mut t, menu, _) = setup();
        point_near_edge(&mut t);
        if rotate {
            t.x.set_buffer_transform(wl_output::Transform::_90);
        } else {
            t.x.set_buffer_scale(2);
        }
        t.x.commit();
        assert!(events(&mut t).is_empty());
        menu.commit();
        assert_parent_enter(&mut t, &menu);
    }
}

#[test]
fn desync_publishes_on_unlock_or_its_own_commit() {
    for unlock in [false, true] {
        let (mut t, menu, role) = setup();
        point_near_edge(&mut t);
        if !unlock {
            role.set_desync();
            assert!(events(&mut t).is_empty());
        }
        t.x.set_buffer_scale(2);
        t.x.commit();
        if unlock {
            assert!(events(&mut t).is_empty());
            role.set_desync();
        }
        assert_parent_enter(&mut t, &menu);
    }
}

fn replace_child(t: &mut Tree, menu: &wl_surface::WlSurface) {
    t.x.attach(Some(&t.c.shm_buffer(16, 16)), 0, 0);
    t.x.commit();
    menu.commit();
}

#[test]
fn replacing_the_buffer_never_visits_the_parent() {
    let (mut t, menu, _) = popup_child();
    t.s.retarget_time = crate::host::RetargetTime::new(|| 885);
    let target = t.s.last_under.clone();
    replace_child(&mut t, &menu);
    // 原 v1 客户端没有 frame，只有最终子面的同点运动。
    let wire = events(&mut t);
    assert!(
        matches!(
            &wire[..],
            [Motion {
                time: 885,
                surface_x: 1.,
                surface_y: 1.
            }]
        ),
        "{wire:?}"
    );
    assert_eq!(t.s.last_under, target);
}

fn left_press(t: &mut Tree) -> u32 {
    t.s.handle_pointer_button(BTN_LEFT, Pressed, 880);
    let wire = events(t);
    let [
        Button {
            serial,
            button: BTN_LEFT,
            time: 880,
            state: Value(Wire::Pressed),
            ..
        },
        Frame,
    ] = wire[..]
    else {
        panic!("缺少子面的真实按下 {wire:?}")
    };
    serial
}

fn held_child(grab: bool) -> (Tree, wl_surface::WlSurface) {
    let (mut t, menu, _) = setup();
    let p = t.s.seat.get_pointer().unwrap();
    let child = p.current_focus().unwrap();
    if grab {
        // 同根菜单持有双抓，实投按下落在仍可见的另一个弹窗子面上。
        let _grab = grab_on_right_press(&mut t.d, &mut t.s, &mut t.c, &t.parent);
        t.s.handle_pointer_button(273, Released, 3);
        t.s.handle_pointer_motion((21., 22.).into(), 4);
        t.sync();
        assert!(t.s.popup_grab_serial(&p).is_some());
        assert_eq!(p.current_focus(), Some(child));
        t.c.events.pointer_events.clear();
    }
    let serial = left_press(&mut t);
    assert_eq!(t.s.seat_buttons.as_slice(), &[BTN_LEFT]);
    assert_eq!(t.s.owns_popup_pointer(&p), grab);
    if !grab {
        assert!(p.has_grab(serial.into()) && t.s.click_start().is_some());
    }
    (t, menu)
}

fn check_replacement(grab: bool) {
    let (mut t, menu) = held_child(grab);
    let p = t.s.seat.get_pointer().unwrap();
    let child = p.current_focus();
    let serial = t.s.popup_grab_serial(&p);
    replace_child(&mut t, &menu);
    let wire = events(&mut t);
    let held = t.s.seat_buttons.as_slice() == [BTN_LEFT]
        && p.current_focus() == child
        && t.s.popup_grab_serial(&p) == serial
        && t.s.click_start().is_some() == !grab;
    t.s.handle_pointer_button(BTN_LEFT, Released, 886);
    let released = events(&mut t);
    assert!(held, "换图丢失按下归属 {wire:?}，实放 {released:?}");
    assert!(
        matches!(
            &wire[..],
            [
                Motion {
                    time: 885,
                    surface_x: 1.,
                    surface_y: 1.
                },
                Frame
            ]
        ),
        "{wire:?}"
    );
    assert!(
        matches!(
            &released[..],
            [
                Button {
                    button: BTN_LEFT,
                    time: 886,
                    state: Value(Wire::Released),
                    ..
                },
                Frame
            ]
        ),
        "{released:?}"
    );
    assert!(t.s.seat_buttons.is_empty());
}

#[test]
fn replacement_preserves_the_implicit_click() {
    check_replacement(false);
}

#[test]
fn replacement_preserves_the_menu_press() {
    check_replacement(true);
}

#[test]
fn a_real_unmap_revokes_only_after_publication_and_cannot_be_undone() {
    for grab in [false, true] {
        let (mut t, menu) = held_child(grab);
        t.x.attach(None, 0, 0);
        t.x.commit();
        assert!(events(&mut t).is_empty());
        assert_eq!(t.s.seat_buttons.as_slice(), &[BTN_LEFT]);
        // 两笔有效父提交同批到达，第一次的撤权不能推迟到第二次重挂之后。
        menu.commit();
        replace_child(&mut t, &menu);
        let wire = events(&mut t);
        assert!(t.s.seat_buttons.is_empty());
        assert!(
            matches!(&wire[..], [
                Leave { surface: a, .. }, Frame, Enter { surface: b, .. }, Frame,
                Leave { surface: c, .. }, Frame, Enter { surface: d, .. }, Frame
            ] if a == &t.x && b == &menu && c == &menu && d == &t.x),
            "{wire:?}"
        );
        t.s.handle_pointer_button(BTN_LEFT, Released, 886);
        assert!(events(&mut t).is_empty());
    }
}

#[test]
fn replacement_preserves_an_accepted_drag_offer_until_release() {
    let (mut t, menu, _) = setup();
    t.c.events.accept_copy = true;
    let device = t.c.bind_data_device();
    let source =
        t.c.events
            .manager
            .as_ref()
            .unwrap()
            .create_data_source(&t.c.queue.handle(), ());
    source.offer(MIME.into());
    source.set_actions(wl_data_device_manager::DndAction::Copy);
    let serial = left_press(&mut t);
    device.start_drag(Some(&source), &t.x, None, serial);
    t.sync();
    t.s.handle_pointer_motion((21., 22.).into(), 881);
    t.sync();
    t.sync(); // 接受首次 enter 发来的 offer，再读回 copy。
    assert_eq!(t.c.events.drag_events, ["enter", "copy"]);
    t.c.events.pointer_events.clear();
    replace_child(&mut t, &menu);
    assert!(events(&mut t).is_empty());
    let before_release = t.c.events.drag_events.clone();
    t.s.handle_pointer_button(BTN_LEFT, Released, 886);
    t.sync();
    assert_eq!(
        before_release,
        ["enter", "copy"],
        "实放后 {:?}",
        t.c.events.drag_events
    );
    assert_eq!(t.c.events.drag_motion_times, [885]);
    assert_eq!(
        t.c.events.drag_events,
        ["enter", "copy", "drop", "performed", "leave"]
    );
    assert!(t.s.pointer_drag.is_none() && t.s.seat_buttons.is_empty());
}
