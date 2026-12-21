//! 通过真实协议连接验证按住鼠标时的窗口与弹窗生命周期。

use super::*;

fn hold_left_click(state: &mut NestedCompositor) {
    // 复用合成器的按钮账本和真实 Smithay 抓取，只替代物理设备这一端。
    let pointer = state.seat.get_pointer().unwrap();
    state.forward_pointer_button(ButtonEvent {
        button: BTN_LEFT,
        state: ButtonState::Pressed,
        serial: SERIAL_COUNTER.next_serial(),
        time: 11,
    });
    assert_eq!(
        pointer.with_grab(|_, g| g.is::<ClickGrab<NestedCompositor>>()),
        Some(true)
    );
}

#[cfg(feature = "smithay-session")]
#[test]
fn click_grab_ends_when_popup_role_dies_but_surface_lives() {
    close_popup_during_click(true);
}

#[cfg(feature = "smithay-session")]
#[test]
fn click_grab_ends_when_popup_is_unmapped_but_role_lives() {
    close_popup_during_click(false);
}

#[cfg(feature = "smithay-session")]
fn close_popup_during_click(destroy: bool) {
    // 仅模拟顶层图像导入。弹窗通过真实 SHM 树命中，不请求显式 popup grab。
    let (mut display, mut state) = server();
    state.desktop = Some(desktop::Desktop::on_display(&state.display_handle));
    state.config.animation.enabled = false;
    let mut client = TestClient::connect(&mut display, &mut state);
    let qh = client.queue.handle();
    let mouse = client.events.seat.as_ref().unwrap().get_pointer(&qh, ());
    let (root, parent) = client.xdg_surface();
    let _top = parent.get_toplevel(&qh, ());
    root.commit();
    client.pump(&mut display, &mut state);
    client.attach_shm(&root, 784, 540);
    client.pump_accepted_image(&mut display, &mut state);
    let pos = client
        .events
        .shell
        .as_ref()
        .unwrap()
        .create_positioner(&qh, ());
    pos.set_size(80, 50);
    pos.set_anchor_rect(210, 200, 20, 20);
    pos.set_anchor(xdg_positioner::Anchor::BottomRight);
    pos.set_gravity(xdg_positioner::Gravity::BottomRight);
    let (menu, shell) = client.xdg_surface();
    let popup = shell.get_popup(Some(&parent), &pos, &qh, ());
    menu.commit();
    client.pump(&mut display, &mut state);
    client.attach_shm(&menu, 80, 50);
    client.pump(&mut display, &mut state);

    let point = (245., 287.).into();
    state.move_pointer(point, 10);
    client.pump(&mut display, &mut state);
    let pointer = state.seat.get_pointer().unwrap();
    let (owner, _) = state.popup_under(point).unwrap();
    assert!(state.popup_owner().is_none());
    assert_eq!(pointer.current_focus().as_ref(), Some(&owner));
    let old = client.events.pointer_enter.unwrap();
    state.needs_redraw = false;
    mouse.set_cursor(old, None, 0, 0);
    client.pump(&mut display, &mut state);
    assert!(state.needs_redraw, "弹窗未能隐藏光标");

    hold_left_click(&mut state);
    state.move_pointer((100., 100.).into(), 12);
    state.sync_pointer_focus();
    client.pump(&mut display, &mut state);
    assert_eq!(client.events.pointer_presses, 1);
    assert!(pointer.is_grabbed(), "拖出仍可见的弹窗不应取消按下");
    assert_eq!(pointer.current_focus().as_ref(), Some(&owner));
    state.move_pointer(point, 13);
    if destroy {
        popup.destroy();
    } else {
        menu.attach(None, 0, 0);
        menu.commit();
    }
    client.pump(&mut display, &mut state);
    assert!(owner.is_alive() && state.popup_under(point).is_none());
    assert!(!pointer.is_grabbed(), "不可见的弹窗仍有隐式抓取");
    assert!(state.forwarded_buttons.is_empty());
    let (under, _) = state.surface_under(point).unwrap();
    assert_ne!(under, owner);
    assert_eq!(pointer.current_focus(), Some(under));

    // 父窗口应收到新的 enter，不能继承原来的隐藏状态或接受旧序号。
    let fresh = client.events.pointer_enter.unwrap();
    assert_ne!(fresh, old);
    state.needs_redraw = false;
    mouse.set_cursor(old, None, 0, 0);
    client.pump(&mut display, &mut state);
    assert!(!state.needs_redraw);
    mouse.set_cursor(fresh, None, 0, 0);
    client.pump(&mut display, &mut state);
    assert!(state.needs_redraw, "父窗口继承了弹窗隐藏的光标");
}

#[cfg(feature = "smithay-session")]
#[test]
fn click_grab_enters_neighbor_once_when_owner_closes_mid_drag() {
    cross_window(End::Close);
}

#[cfg(feature = "smithay-session")]
#[test]
fn click_grab_retargets_on_release_without_a_second_motion() {
    cross_window(End::Release);
}

#[cfg(feature = "smithay-session")]
#[test]
fn click_grab_retargets_when_drag_and_drop_ends_without_a_second_motion() {
    cross_window(End::Drop);
}

#[cfg(feature = "smithay-session")]
#[derive(Debug, Clone, Copy)]
enum End {
    Close,
    Release,
    Drop,
}

#[cfg(feature = "smithay-session")]
fn cross_window(end: End) {
    // 两个独立客户端分别位于左上、右上格。只统计第二条连接实际收到的边界事件。
    let (mut display, mut state) = server();
    state.desktop = Some(desktop::Desktop::on_display(&state.display_handle));
    state.config.animation.enabled = false;
    alt(&mut state, XKB_KEY_G);
    let mut a = TestClient::connect(&mut display, &mut state);
    let mut b = TestClient::connect(&mut display, &mut state);
    let _pa = a
        .events
        .seat
        .as_ref()
        .unwrap()
        .get_pointer(&a.queue.handle(), ());
    let _pb = b
        .events
        .seat
        .as_ref()
        .unwrap()
        .get_pointer(&b.queue.handle(), ());
    let data_device = a.bind_data_device();
    let (surface, xdg) = a.xdg_surface();
    let role = xdg.get_toplevel(&a.queue.handle(), ());
    surface.commit();
    a.pump(&mut display, &mut state);
    a.attach_buffer(&surface);
    a.pump_accepted_image(&mut display, &mut state);
    let _other = b.open_window(&mut display, &mut state);
    state.move_pointer((100., 100.).into(), 10);
    a.pump(&mut display, &mut state);
    b.pump(&mut display, &mut state);
    let counts = |c: &TestClient| {
        let e = &c.events;
        [
            e.pointer_enters,
            e.pointer_leaves,
            e.pointer_presses,
            e.pointer_releases,
        ]
    };
    let before = counts(&b);
    let pointer = state.seat.get_pointer().unwrap();
    let owner = pointer.current_focus().unwrap();
    assert_eq!(owner.client().unwrap().id(), a.server_id);
    let target = (600., 100.).into();
    let (neighbor, _) = state.surface_under(target).unwrap();
    assert_eq!(neighbor.client().unwrap().id(), b.server_id);

    hold_left_click(&mut state);
    state.move_pointer(target, 12);
    state.sync_pointer_focus();
    a.pump(&mut display, &mut state);
    b.pump(&mut display, &mut state);
    assert_eq!(a.events.pointer_presses, 1);
    assert!(pointer.is_grabbed() && state.forwarded_buttons.contains(&BTN_LEFT));
    assert_eq!(pointer.current_focus().as_ref(), Some(&owner));
    assert_eq!(counts(&b), before, "跨窗拖动提前交还了焦点");

    // 在指针已经移到邻窗后才发起拖放，之后不再移动。仅靠按钮释放完成交还。
    if matches!(end, End::Drop) {
        let serial = pointer.with_grab(|serial, _| serial).unwrap();
        data_device.start_drag(None, &surface, None, serial.into());
        a.pump(&mut display, &mut state);
        assert_eq!(
            pointer.with_grab(|_, g| g
                .is::<smithay::wayland::selection::data_device::DnDGrab<NestedCompositor>>()),
            Some(true)
        );
        assert!(pointer.current_focus().is_none());
    }
    if matches!(end, End::Close) {
        role.destroy();
        a.pump(&mut display, &mut state);
    }
    state.forward_pointer_button(ButtonEvent {
        button: BTN_LEFT,
        state: ButtonState::Released,
        serial: SERIAL_COUNTER.next_serial(),
        time: 13,
    });
    a.pump(&mut display, &mut state);
    b.pump(&mut display, &mut state);
    assert!(owner.is_alive() && !pointer.is_grabbed());
    assert!(state.forwarded_buttons.is_empty());
    assert_eq!(
        pointer.current_focus(),
        Some(neighbor),
        "松开后没有重新命中邻窗 {end:?}"
    );
    assert_eq!(
        a.events.pointer_releases,
        usize::from(matches!(end, End::Release))
    );
    assert!(b.events.pointer_position.is_some());
    assert_eq!(
        counts(&b),
        [before[0] + 1, before[1], before[2], before[3]],
        "相邻窗口收到重复进入或孤立按钮"
    );
}

#[test]
fn destroyed_toplevel_releases_only_its_own_click_while_surface_lives() {
    // 用两条真实连接驱动角色生命周期。只模拟图片接受，不依赖 EGL。
    let (mut display, mut state) = server();
    state.config.animation.enabled = false;
    alt(&mut state, XKB_KEY_G);
    let mut first = TestClient::connect(&mut display, &mut state);
    let mut second = TestClient::connect(&mut display, &mut state);
    let qh = first.queue.handle();
    let _pointer = first.events.seat.as_ref().unwrap().get_pointer(&qh, ());
    let role = first.open_window(&mut display, &mut state);
    let other = second.open_window(&mut display, &mut state);
    state.move_pointer((100., 100.).into(), 10);
    first.pump(&mut display, &mut state);
    let pointer = state.seat.get_pointer().unwrap();
    let owner = pointer.current_focus().unwrap();
    assert_eq!(owner.client().unwrap().id(), first.server_id);
    hold_left_click(&mut state);
    first.pump(&mut display, &mut state);
    assert!(pointer.is_grabbed());
    assert_eq!(first.events.pointer_presses, 1);
    // 关闭旁边的顶层不能抢走仍可见的按下，也不能把它的释放吞掉。
    other.destroy();
    second.pump(&mut display, &mut state);
    assert!(pointer.is_grabbed() && state.forwarded_buttons.contains(&BTN_LEFT));
    assert_eq!(pointer.current_focus().as_ref(), Some(&owner));
    // 仅销毁 xdg_toplevel，客户端、xdg_surface 和 wl_surface 此时均未销毁。
    role.destroy();
    first.pump(&mut display, &mut state);
    assert!(owner.is_alive() && state.windows.is_empty());
    assert!(!pointer.is_grabbed(), "顶层销毁后仍有隐式抓取");
    assert!(state.forwarded_buttons.is_empty());
    assert!(pointer.current_focus().is_none());
    assert!(first.events.pointer_position.is_none());
}
