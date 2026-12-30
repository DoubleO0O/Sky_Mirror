//! 受控协议回归。宿主边沿由夹具输入，按放、焦点和帧从实际 Wayland 连接读取。
//! 原错误会让已投按下在菜单收尾时消失。每一轮独立创建连接和 Seat，退出即释放。
use super::*;
use ButtonState::{Pressed, Released};
use wayland_client::WEnum::Value;
use wl_pointer::{
    ButtonState as Wire,
    Event::{Button, Enter, Frame, Leave, Motion},
};

const RIGHT: u32 = 273;
const MIDDLE: u32 = 274;

fn assert_click(
    s: &NestedCompositor,
    serial: u32,
    target: &PointerTarget,
    at: Point<f64, Logical>,
) {
    let pointer = s.seat.get_pointer().unwrap();
    let start = s.click_start().expect("实际按下应建立隐式抓取");
    assert!(pointer.has_grab(serial.into()));
    assert_eq!(start.button, BTN_LEFT);
    assert_eq!(start.focus.as_ref(), Some(target));
    assert_eq!(start.location, at);
    assert_eq!(pointer.current_focus().as_ref(), Some(&target.0));
}

#[test]
fn foreign_popup_starts_a_new_click() {
    // B 普通根为对照。B 的未抓取弹窗必须在 A 菜单之前映射。
    for child in [false, true] {
        for prune in [false, true] {
            for right_first in [false, true] {
                let (mut d, mut s, [mut a, mut b], [left, right]) = split_pointer_windows();
                let other = child.then(|| mapped_popup(&mut d, &mut s, &mut b, &right.1, 12));
                let surface = other.as_ref().map_or(&right.0, |w| &w.0);
                let _menu = grab_on_right_press(&mut d, &mut s, &mut a, &left.1);
                let p = s.seat.get_pointer().unwrap();
                let at = if child { (420.5, 21.5) } else { (600., 120.) }.into();
                s.handle_pointer_motion(at, 3);
                let target = s.surface_under(at).unwrap();
                assert_eq!(s.popup_under(at).is_some(), child);
                assert!(s.owns_popup_pointer(&p) && p.current_focus().is_none());
                s.handle_pointer_button(BTN_LEFT, Pressed, 4);
                b.sync_frames(&mut d, &mut s);
                let events = std::mem::take(&mut b.events.pointer_events);
                let [Enter { surface: hit, .. }, rest @ ..] = &events[..] else {
                    panic!("{events:?}")
                };
                assert_eq!(hit, surface);
                let rest = if child {
                    rest
                } else {
                    let [Frame, tail @ ..] = rest else {
                        panic!("{events:?}")
                    };
                    tail
                };
                let [
                    Button {
                        time: 4,
                        button: BTN_LEFT,
                        state: Value(Wire::Pressed),
                        serial,
                        ..
                    },
                    Frame,
                ] = rest
                else {
                    panic!("{events:?}")
                };
                assert_click(&s, *serial, &target, at);
                assert!(s.popup_owner().is_none() && !s.seat.get_keyboard().unwrap().is_grabbed());
                if prune {
                    s.prune_disconnected_windows();
                }
                if right_first {
                    s.handle_pointer_button(RIGHT, Released, 6);
                }
                assert_click(&s, *serial, &target, at);
                assert_eq!(s.seat_buttons.as_slice(), &[BTN_LEFT]);
                let up = if right_first { 7 } else { 6 };
                s.handle_pointer_button(BTN_LEFT, Released, up);
                if !right_first {
                    s.handle_pointer_button(RIGHT, Released, 7);
                }
                a.sync_frames(&mut d, &mut s);
                b.sync_frames(&mut d, &mut s);
                assert!(matches!(
                    a.events.pointer_events.as_slice(),
                    [Leave { surface, .. }, Frame] if surface == &left.0
                ));
                assert!(matches!(
                    b.events.pointer_events.as_slice(),
                    [Button { time, button: BTN_LEFT, state: Value(Wire::Released), .. }, Frame]
                        if *time == up
                ));
                assert_eq!((a.events.popup_done, b.events.popup_done), (1, 0));
                assert!(!p.is_grabbed() && s.seat_buttons.is_empty());
            }
        }
    }
}

fn check_menu_chord(held: u32, blocked: u32, right_held: bool, release_away: bool) {
    let (mut d, mut s, [mut a, mut b], [left, right]) = split_pointer_windows();
    let _other = mapped_popup(&mut d, &mut s, &mut b, &right.1, 12);
    let _menu = grab_on_right_press(&mut d, &mut s, &mut a, &left.1);
    let p = s.seat.get_pointer().unwrap();
    let k = s.seat.get_keyboard().unwrap();
    let serial = s.popup_active_serial().unwrap();
    if !right_held {
        s.handle_pointer_button(RIGHT, Released, 3);
    }
    s.handle_pointer_button(held, Pressed, 4);
    s.handle_pointer_motion((420.5, 21.5).into(), 5);
    a.sync_frames(&mut d, &mut s);
    assert!(matches!(
        a.events.pointer_events.as_slice(),
        [.., Button { button, time: 4, state: Value(Wire::Pressed), .. }, Frame,
            Leave { surface, .. }, Frame] if surface == &left.0 && *button == held
    ));
    a.events.pointer_events.clear();
    let keys = s.seat_buttons.clone();
    assert!(keys.contains(&held) && !keys.contains(&blocked));
    s.handle_pointer_button(blocked, Pressed, 6);
    assert_eq!(s.seat_buttons, keys);
    s.prune_disconnected_windows();
    s.handle_pointer_button(blocked, Released, 7);
    assert_eq!(s.seat_buttons, keys);
    assert!(!s.take_popup_left_release() && !s.dragging_divider);
    if release_away {
        s.handle_pointer_button(held, Released, 8);
        assert_eq!(s.seat_buttons.as_slice(), &[RIGHT]);
    } else if right_held {
        s.handle_pointer_button(RIGHT, Released, 8);
        assert_eq!(s.seat_buttons.as_slice(), &[held]);
    }
    a.sync_frames(&mut d, &mut s);
    b.sync_frames(&mut d, &mut s);
    assert!(p.current_focus().is_none() && s.owns_popup_pointer(&p));
    assert!(p.has_grab(serial) && k.has_grab(serial));
    assert!(a.events.pointer_events.is_empty() && b.events.pointer_events.is_empty());
    assert_eq!(a.events.popup_done, 0);
    s.handle_pointer_motion((100., 120.).into(), 9);
    let last = if release_away { RIGHT } else { held };
    s.handle_pointer_button(last, Released, 10);
    a.sync_frames(&mut d, &mut s);
    b.sync_frames(&mut d, &mut s);
    assert!(matches!(
        a.events.pointer_events.as_slice(),
        [Enter { surface, .. }, Frame,
            Button { button, time: 10, state: Value(Wire::Released), .. }, Frame]
            if surface == &left.0 && *button == last
    ));
    assert!(s.seat_buttons.is_empty() && b.events.pointer_events.is_empty());
    assert!(p.has_grab(serial) && k.has_grab(serial));
}

#[test]
fn foreign_popup_does_not_cancel_a_live_menu_chord() {
    // 中键由 A 根在菜单期间实收。分别覆盖中键独握、中右同握，以及在 B 上松中键。
    for (right_held, middle_away) in [(false, false), (true, false), (true, true)] {
        check_menu_chord(MIDDLE, BTN_LEFT, right_held, middle_away);
    }
}

#[test]
fn foreign_middle_press_keeps_the_menu_left_press() {
    check_menu_chord(BTN_LEFT, MIDDLE, false, false);
}

#[test]
fn foreign_right_repress_keeps_the_menu_left_press() {
    check_menu_chord(BTN_LEFT, RIGHT, false, false);
}

#[test]
fn discard_requires_the_exact_grab_and_unique_ordered_buttons() {
    use smithay::desktop::PopupPointerGrab;
    use smithay::input::pointer::ClickGrab;
    type Menu = PopupPointerGrab<NestedCompositor>;
    let (mut d, mut s, [mut a, _b], left) = split_pointer_pair();
    let _menu = grab_on_right_press(&mut d, &mut s, &mut a, &left.1);
    let p = s.seat.get_pointer().unwrap();
    let serial = s.popup_active_serial().unwrap();
    let focus = p.current_focus().unwrap();
    let keys = [RIGHT, BTN_LEFT];
    assert!(!p.discard_pressed_button::<Menu>(serial, &[RIGHT], RIGHT));
    s.handle_pointer_button(BTN_LEFT, Pressed, 3);
    a.sync_frames(&mut d, &mut s);
    a.events.pointer_events.clear();
    assert!(!p.discard_pressed_button::<Menu>(SERIAL_COUNTER.next_serial(), &keys, RIGHT));
    assert!(!p.discard_pressed_button::<ClickGrab<NestedCompositor>>(serial, &keys, RIGHT));
    assert!(!p.discard_pressed_button::<Menu>(serial, &[BTN_LEFT, RIGHT], RIGHT));
    assert!(!p.discard_pressed_button::<Menu>(serial, &[RIGHT, MIDDLE], RIGHT));
    assert!(!p.discard_pressed_button::<Menu>(serial, &keys, MIDDLE));
    assert!(!p.discard_pressed_button::<Menu>(serial, &[RIGHT, RIGHT], RIGHT));
    assert!(p.discard_pressed_button::<Menu>(serial, &keys, RIGHT));
    assert_eq!(s.seat_buttons.remove(0), RIGHT);
    assert!(!p.discard_pressed_button::<Menu>(serial, &keys, RIGHT));
    assert_eq!(p.current_focus(), Some(focus));
    assert!(p.has_grab(serial) && s.seat.get_keyboard().unwrap().has_grab(serial));
    a.sync_frames(&mut d, &mut s);
    assert!(a.events.pointer_events.is_empty());
    s.handle_pointer_button(BTN_LEFT, Released, 4);
    assert!(s.seat_buttons.is_empty());
}

#[test]
fn closing_menu_keeps_the_same_clients_other_popup_press() {
    other_popup_press(3, false);
}

#[test]
fn closing_menu_retires_only_the_foreign_opener() {
    for right_up in [6, 8] {
        other_popup_press(right_up, false);
    }
}

#[test]
fn remapped_popup_does_not_regain_its_old_press() {
    other_popup_press(3, true);
}

#[test]
fn remapping_while_the_menu_stays_open_cannot_revive_a_press() {
    other_popup_press(0, true);
}

fn same_client_windows() -> (
    Display<NestedCompositor>,
    NestedCompositor,
    TestClient,
    [PointerWindow; 2],
) {
    let (mut d, mut s) = server();
    s.config.animation.enabled = false;
    alt(&mut s, XKB_KEY_G);
    let mut a = TestClient::connect_with_frames(&mut d, &mut s, true);
    let seat = a.events.seat.as_ref().unwrap();
    seat.get_pointer(&a.queue.handle(), ());
    seat.get_keyboard(&a.queue.handle(), ());
    let [left, right] = std::array::from_fn(|_| {
        let w = a.frame_window(&mut d, &mut s);
        w.0.attach(Some(&a.test_pixel()), 0, 0);
        w.0.commit();
        a.sync_frames(&mut d, &mut s);
        w
    });
    alt(&mut s, XKB_KEY_S);
    alt(&mut s, XKB_KEY_1);
    (d, s, a, [left, right])
}

#[test]
fn crossing_a_gap_never_sends_another_windows_release_to_the_popup() {
    for held in [RIGHT, MIDDLE] {
        let (mut d, mut s, mut a, [left, right]) = same_client_windows();
        let other = mapped_popup(&mut d, &mut s, &mut a, &right.1, 12);
        let _menu = grab_on_right_press(&mut d, &mut s, &mut a, &left.1);
        let p = s.seat.get_pointer().unwrap();
        let serial = s.popup_active_serial().unwrap();
        if held == MIDDLE {
            s.handle_pointer_button(RIGHT, Released, 3);
            s.handle_pointer_button(MIDDLE, Pressed, 4);
        }
        s.handle_pointer_motion((1., 120.).into(), 5);
        assert!(p.current_focus().is_none());
        s.handle_pointer_motion((420.5, 21.5).into(), 6);
        a.sync_frames(&mut d, &mut s);
        assert!(matches!(
            a.events.pointer_events.as_slice(),
            [.., Leave { surface: old, .. }, Frame, Enter { surface: new, .. }, Frame]
                if old == &left.0 && new == &other.0
        ));
        assert_eq!(s.seat_buttons.as_slice(), &[held]);
        a.events.pointer_events.clear();
        s.handle_pointer_button(held, Released, 7);
        a.sync_frames(&mut d, &mut s);
        assert!(s.seat_buttons.is_empty() && a.events.pointer_events.is_empty());
        assert!(p.has_grab(serial) && s.seat.get_keyboard().unwrap().has_grab(serial));
        s.handle_pointer_button(held, Pressed, 8);
        s.handle_pointer_button(held, Released, 9);
        a.sync_frames(&mut d, &mut s);
        assert!(matches!(
            a.events.pointer_events.as_slice(),
            [Button { time: 8, button: down, state: Value(Wire::Pressed), .. }, Frame,
             Button { time: 9, button: up, state: Value(Wire::Released), .. }, Frame]
                if *down == held && *up == held
        ));
    }
}

#[test]
fn held_press_stays_on_its_surface_until_the_last_release_over_another_popup() {
    check_popup_chord(BTN_LEFT, MIDDLE);
}

#[test]
fn releasing_middle_first_keeps_the_left_press_until_the_last_release() {
    check_popup_chord(MIDDLE, BTN_LEFT);
}

// 仅销菜单角色时，清抓和外层通知共用一次重命中。菜单留存不生成同步帧。
fn assert_popup_sync(events: &[wl_pointer::Event], destroy: bool, local: (f64, f64)) {
    if !destroy {
        assert!(events.is_empty(), "{events:?}");
        return;
    }
    let [
        Motion {
            surface_x,
            surface_y,
            ..
        },
        Frame,
    ] = events
    else {
        panic!("收起菜单应只在原面同步一次 {events:?}")
    };
    assert_eq!((*surface_x, *surface_y), local);
}

fn check_popup_chord(first: u32, last: u32) {
    for destroy in [false, true] {
        let (mut d, mut s, mut a, [left, right]) = same_client_windows();
        let other = mapped_popup(&mut d, &mut s, &mut a, &right.1, 12);
        let menu = grab_on_right_press(&mut d, &mut s, &mut a, &left.1);
        let p = s.seat.get_pointer().unwrap();
        let origin = p.current_focus().unwrap();
        s.handle_pointer_button(RIGHT, Released, 3);
        s.handle_pointer_button(MIDDLE, Pressed, 4);
        a.sync_frames(&mut d, &mut s);
        let [
            ..,
            Button {
                button: MIDDLE,
                state: Value(Wire::Pressed),
                serial,
                ..
            },
            Frame,
        ] = a.events.pointer_events.as_slice()
        else {
            panic!("缺原始中键按下")
        };
        let serial = *serial;
        a.events.pointer_events.clear();
        let at = (420.5, 21.5).into();
        s.handle_pointer_motion(at, 5);
        let dest = s.popup_under(at).unwrap().0;
        assert_ne!(origin, dest);
        assert_eq!(p.current_focus().as_ref(), Some(&origin));
        s.handle_pointer_button(BTN_LEFT, Pressed, 6);
        if destroy {
            menu.destroy();
        }
        a.sync_frames(&mut d, &mut s);
        if destroy {
            assert!(p.has_grab(serial.into()));
            assert_eq!(s.click_start().unwrap().button, MIDDLE);
        }
        // 单独保存切换时的帧。中间不注入运动，末放前始终停在原收件面。
        let before_release = std::mem::take(&mut a.events.pointer_events);
        s.handle_pointer_button(first, Released, 7);
        assert_eq!(p.current_focus().as_ref(), Some(&origin));
        s.handle_pointer_button(last, Released, 8);
        a.sync_frames(&mut d, &mut s);
        assert_eq!(p.current_focus(), Some(dest));
        let [
            Motion {
                time: 5,
                surface_x: 412.5,
                surface_y: 13.5,
            },
            Frame,
            Button {
                time: 6,
                button: BTN_LEFT,
                state: Value(Wire::Pressed),
                ..
            },
            Frame,
            sync @ ..,
        ] = before_release.as_slice()
        else {
            panic!("原面的移动或按下不完整 {before_release:?}")
        };
        assert_popup_sync(sync, destroy, (412.5, 13.5));
        let events = &a.events.pointer_events;
        assert!(
            matches!(
                events.as_slice(),
                [Button { time: 7, button: b1, state: Value(Wire::Released), .. }, Frame,
                    Button { time: 8, button: b2, state: Value(Wire::Released), .. }, Frame,
                    Leave { surface: old, .. }, Frame,
                    Enter { surface: new, surface_x: 0.5, surface_y: 0.5, .. }, Frame]
                    if (*b1, *b2) == (first, last) && old == &left.0 && new == &other.0
            ),
            "{events:?}"
        );
        assert_eq!(s.owns_popup_pointer(&p), !destroy);
        assert!(s.seat_buttons.is_empty());
    }
}

fn other_popup_press(right_up: u32, remap: bool) {
    let (mut d, mut s, mut a, [left, right]) = same_client_windows();
    let other = mapped_popup(&mut d, &mut s, &mut a, &right.1, 12);
    let menu = grab_on_right_press(&mut d, &mut s, &mut a, &left.1);
    let p = s.seat.get_pointer().unwrap();
    if right_up <= 3 {
        s.handle_pointer_button(RIGHT, Released, 3);
    }
    let at = (420.5, 21.5).into();
    s.handle_pointer_motion(at, 4);
    let target = s.popup_under(at).unwrap();
    assert!(s.owns_popup_pointer(&p));
    assert_eq!(p.current_focus().as_ref(), Some(&target.0));
    assert_ne!(s.click_owner(&target.0).unwrap(), s.popup_owner().unwrap());
    s.handle_pointer_button(BTN_LEFT, Pressed, 5);
    a.sync_frames(&mut d, &mut s);
    let [
        ..,
        Enter { surface, .. },
        Frame,
        Button {
            button: BTN_LEFT,
            time: 5,
            serial,
            state: Value(Wire::Pressed),
            ..
        },
        Frame,
    ] = a.events.pointer_events.as_slice()
    else {
        panic!("{:?}", a.events.pointer_events);
    };
    assert_eq!(surface, &other.0);
    let serial = *serial;
    a.events.pointer_events.clear();
    if remap {
        other.0.attach(None, 0, 0);
        other.0.commit();
        a.sync_frames(&mut d, &mut s);
        assert!(s.click_owner(&target.0).is_none());
        other.0.attach(Some(&a.test_pixel()), 0, 0);
        other.0.commit();
        a.sync_frames(&mut d, &mut s);
        assert_eq!(p.current_focus().as_ref(), Some(&target.0));
    }
    if right_up != 0 {
        menu.destroy();
    }
    a.sync_frames(&mut d, &mut s);
    assert_eq!(s.popup_under(at).as_ref(), Some(&target));
    if remap {
        assert_eq!(s.owns_popup_pointer(&p), right_up == 0);
        if right_up != 0 {
            assert!(s.seat_buttons.is_empty() && !p.is_grabbed());
        }
        s.handle_pointer_button(BTN_LEFT, Released, 7);
        a.sync_frames(&mut d, &mut s);
        assert!(s.seat_buttons.is_empty());
        assert!(
            !a.events
                .pointer_events
                .iter()
                .any(|e| matches!(e, Button { .. }))
        );
        return;
    }
    assert_click(&s, serial, &target, at);
    assert_eq!(s.core.compositor.focus.slot, 0);
    assert_eq!(s.seat_buttons.as_slice(), &[BTN_LEFT]);
    if right_up == 6 {
        s.handle_pointer_button(RIGHT, Released, 6);
        assert_click(&s, serial, &target, at);
    }
    s.handle_pointer_button(BTN_LEFT, Released, 7);
    assert!(!p.is_grabbed());
    if right_up == 8 {
        s.handle_pointer_button(RIGHT, Released, 8);
    }
    a.sync_frames(&mut d, &mut s);
    let events = &a.events.pointer_events;
    assert!(matches!(
        events.as_slice(),
        [
            ..,
            Button {
                button: BTN_LEFT,
                time: 7,
                state: Value(Wire::Released),
                ..
            },
            Frame
        ]
    ));
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, Button { .. } | Enter { .. } | Leave { .. }))
            .count(),
        1
    );
    assert!(s.seat_buttons.is_empty() && !p.is_grabbed());
}

#[test]
fn closing_menu_keeps_the_live_root_click() {
    check_root_click(false);
}

#[test]
fn same_position_and_timestamp_do_not_merge_host_motions() {
    check_root_click(true);
}

fn check_root_click(repeat_motion: bool) {
    for destroy in [false, true] {
        let (mut d, mut s, [mut a, mut b], [left, _right]) = split_pointer_windows();
        let role = grab_on_right_press(&mut d, &mut s, &mut a, &left.1);
        let p = s.seat.get_pointer().unwrap();
        let menu_serial = p.with_grab(|id, _| u32::from(id)).unwrap();
        s.handle_pointer_button(RIGHT, Released, 3);
        let at = (200., 120.).into();
        s.handle_pointer_motion(at, 4);
        let target = s.surface_under(at).unwrap();
        assert_eq!(p.current_focus(), Some(target.0.clone()));
        s.handle_pointer_button(BTN_LEFT, Pressed, 5);
        a.sync_frames(&mut d, &mut s);
        let [
            Button {
                button: RIGHT,
                state: Value(Wire::Released),
                ..
            },
            Frame,
            wl_pointer::Event::Motion { time: 4, .. },
            Frame,
            Button {
                time: 5,
                serial,
                button: BTN_LEFT,
                state: Value(Wire::Pressed),
                ..
            },
            Frame,
        ] = a.events.pointer_events[..]
        else {
            panic!("{:?}", a.events.pointer_events)
        };
        a.events.pointer_events.clear();
        // 销毁时的位置不能冒充按下起点。只销角色，根面和原按下仍存活。
        s.handle_pointer_motion((201., 120.).into(), 6);
        if destroy {
            role.destroy();
        }
        a.sync_frames(&mut d, &mut s);
        assert_eq!(s.seat_buttons.as_slice(), &[BTN_LEFT]);
        if destroy {
            assert_click(&s, serial, &target, at);
            assert!(s.popup_owner().is_none() && !s.seat.get_keyboard().unwrap().is_grabbed());
            // 旧菜单序号不能接管这次新按下。
            assert_ne!(menu_serial, serial);
            let device = a.bind_data_device();
            device.start_drag(None, &left.0, None, menu_serial);
            a.sync_frames(&mut d, &mut s);
            assert_click(&s, serial, &target, at);
            assert!(s.pointer_drag.is_none());
        } else {
            assert!(s.owns_popup_pointer(&p));
        }
        // 原路径直接松键，另测同刻同位的真实运动，避免靠新增运动恢复焦点。
        let before_motion = a.events.pointer_events.len();
        if repeat_motion {
            s.handle_pointer_motion((201., 120.).into(), 6);
            s.handle_pointer_motion((201., 120.).into(), 6);
        }
        s.handle_pointer_button(BTN_LEFT, Released, 7);
        a.sync_frames(&mut d, &mut s);
        b.sync_frames(&mut d, &mut s);
        let ev = &a.events.pointer_events;
        let (before, after) = ev.split_at(before_motion);
        let [
            Motion {
                time: 6,
                surface_x: 193.,
                surface_y: 112.,
            },
            Frame,
            sync @ ..,
        ] = before
        else {
            panic!("根窗口未收到原始移动 {before:?}")
        };
        assert_popup_sync(sync, destroy, (193., 112.));
        let [
            motions @ ..,
            Button {
                button: BTN_LEFT,
                time: 7,
                state: Value(Wire::Released),
                ..
            },
            Frame,
        ] = after
        else {
            panic!("末放未在根窗口闭帧 {after:?}")
        };
        if repeat_motion {
            assert!(
                matches!(
                    motions,
                    [
                        Motion {
                            time: 6,
                            surface_x: 193.,
                            surface_y: 112.
                        },
                        Frame,
                        Motion {
                            time: 6,
                            surface_x: 193.,
                            surface_y: 112.
                        },
                        Frame
                    ]
                ),
                "{motions:?}"
            );
        } else {
            assert!(motions.is_empty(), "{motions:?}");
        }
        assert_eq!(
            ev.iter()
                .filter(|e| matches!(e, Button { .. } | Leave { .. } | Enter { .. }))
                .count(),
            1
        );
        assert!(b.events.pointer_events.is_empty() && s.seat_buttons.is_empty());
        assert_eq!(p.is_grabbed(), !destroy);
    }
}

#[test]
fn restored_click_retargets_only_after_the_last_release() {
    for left_first in [true, false] {
        let (mut d, mut s, [mut a, mut b], [left, right]) = split_pointer_windows();
        let role = grab_on_right_press(&mut d, &mut s, &mut a, &left.1);
        let p = s.seat.get_pointer().unwrap();
        let at = (100., 120.).into();
        let target = s.surface_under(at).unwrap();
        s.handle_pointer_button(RIGHT, Released, 3);
        s.handle_pointer_button(BTN_LEFT, Pressed, 4);
        a.sync_frames(&mut d, &mut s);
        let [
            Button { button: RIGHT, .. },
            Frame,
            Button {
                button: BTN_LEFT,
                serial,
                state: Value(Wire::Pressed),
                ..
            },
            Frame,
        ] = a.events.pointer_events[..]
        else {
            panic!("未建立根面按下")
        };
        a.events.pointer_events.clear();
        role.destroy();
        a.sync_frames(&mut d, &mut s);
        assert_click(&s, serial, &target, at);
        // 拖出原窗后追加中键。新位置不得抢走和弦中的任何一条边。
        s.handle_pointer_motion((600., 120.).into(), 5);
        s.handle_pointer_button(MIDDLE, Pressed, 6);
        let (first, last) = if left_first {
            (BTN_LEFT, MIDDLE)
        } else {
            (MIDDLE, BTN_LEFT)
        };
        s.handle_pointer_button(first, Released, 7);
        assert_click(&s, serial, &target, at);
        assert_eq!(s.seat_buttons.as_slice(), &[last]);
        b.sync_frames(&mut d, &mut s);
        assert!(b.events.pointer_events.is_empty());
        s.handle_pointer_button(last, Released, 8);
        a.sync_frames(&mut d, &mut s);
        b.sync_frames(&mut d, &mut s);
        let ev = &a.events.pointer_events;
        assert!(ev.iter().all(|e| !matches!(e, Enter { .. })));
        let edges: Vec<_> = ev
            .iter()
            .filter_map(|e| match e {
                Button {
                    time,
                    button,
                    state: Value(edge),
                    ..
                } => Some((*time, *button, *edge)),
                _ => None,
            })
            .collect();
        assert_eq!(
            edges,
            [
                (6, MIDDLE, Wire::Pressed),
                (7, first, Wire::Released),
                (8, last, Wire::Released)
            ]
        );
        assert!(matches!(
            ev.as_slice(),
            [.., Button { time: 8, .. }, Frame, Leave { surface, .. }, Frame] if surface == &left.0
        ));
        assert!(matches!(
            b.events.pointer_events.as_slice(),
            [Enter { surface, .. }, Frame] if surface == &right.0
        ));
        assert!(s.seat_buttons.is_empty() && !p.is_grabbed());
    }
}
