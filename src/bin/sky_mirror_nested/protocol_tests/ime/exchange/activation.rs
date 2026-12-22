//! 激活时抓取尚未到达的受控协议回归。应用和输入法各有真实 Wayland 连接。
use super::*;
mod generation;
mod initial;
mod pointer;
#[cfg(feature = "smithay-session")]
mod slot_click_revoke;

/// 与 IBus、Fcitx5 一样先绑定回送接口，等编辑器启用后才请求抓取。
/// 此时尚无设备、键图或抓取，仅绑定管理器不得让服务收到任何按键。
fn late_panel() -> Exchange {
    let mut x = Exchange::connect(false);
    x.state.ime.start_policy = crate::linux_nested::ime::StartPolicy::Grab;
    let (registry, name) = x
        .panel
        .events
        .ime_registry
        .virtual_keyboard
        .as_ref()
        .unwrap();
    let _: ZwpVirtualKeyboardManagerV1 = registry.bind(*name, 1, &x.panel.queue.handle(), ());
    x.panel.pump(&mut x.display, &mut x.state);
    x
}

fn accept_keys(x: &mut Exchange, app: &mut Editor) {
    x.grab = Some(x.method.grab_keyboard(&x.panel.queue.handle(), ()));
    x.pump(app);
    assert!(x.panel_events().map.is_some());
}

#[test]
fn first_edges_reach_only_the_grab_of_this_activation() {
    let mut x = late_panel();
    let mut app = x.editor();
    // 未启用和只有 enable 都应直达应用，之后也不能补给服务。
    x.key(&mut app);
    app.input.enable();
    x.pump(&mut app);
    x.key(&mut app);
    assert_eq!(app.app.events.key_edges, X_EDGES.repeat(2));
    app.app.events.key_edges.clear();
    app.input.commit();
    x.pump(&mut app);
    assert_eq!(x.panel_events().activated, 1);

    // 服务仍在处理 activate。按键由原 Seat 入口送入，不在发送端等待 grab。
    x.key(&mut app);
    x.state
        .dispatch_key((35u32 + 8).into(), KeyState::Pressed, 80);
    x.pump(&mut app);
    assert!(x.panel_events().grab.is_empty());
    assert!(
        app.app.events.key_edges.is_empty(),
        "首字符绕过了已激活的输入法"
    );
    accept_keys(&mut x, &mut app);
    x.state
        .dispatch_key((35u32 + 8).into(), KeyState::Released, 81);
    x.pump(&mut app);
    assert_eq!(
        x.panel_events().grab,
        [(77, 45, 1), (78, 45, 0), (80, 35, 1), (81, 35, 0)]
    );
    assert!(app.app.events.key_edges.is_empty());
    // 显式释放不是又一次激活，后续普通输入应立即到达应用。
    x.grab.take().unwrap().release();
    x.pump(&mut app);
    x.key(&mut app);
    assert_eq!(app.app.events.key_edges, X_EDGES);
}

#[test]
fn a_text_only_service_does_not_delay_the_application() {
    let mut x = Exchange::connect(false);
    let mut app = x.editor();
    x.activate(&mut app);
    x.key(&mut app);
    assert_eq!(app.app.events.key_edges, X_EDGES);
    accept_keys(&mut x, &mut app);
    assert!(x.panel_events().grab.is_empty());
}

#[test]
fn release_stays_with_a_press_which_preceded_activation() {
    let mut x = late_panel();
    let mut app = x.editor();
    x.state
        .dispatch_key((45u32 + 8).into(), KeyState::Pressed, 77);
    x.activate(&mut app);
    accept_keys(&mut x, &mut app);
    x.state
        .dispatch_key((45u32 + 8).into(), KeyState::Released, 78);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, X_EDGES);
    assert!(x.panel_events().grab.is_empty());
}

#[test]
fn an_old_release_cannot_disarm_the_next_first_press() {
    let mut x = late_panel();
    let mut app = x.editor();
    x.state
        .dispatch_key((45u32 + 8).into(), KeyState::Pressed, 75);
    x.activate(&mut app);
    x.state
        .dispatch_key((45u32 + 8).into(), KeyState::Released, 76);
    x.key(&mut app);
    accept_keys(&mut x, &mut app);
    assert_eq!(app.app.events.key_edges, X_EDGES);
    assert_eq!(x.panel_events().grab, [(77, 45, 1), (78, 45, 0)]);
}

#[test]
fn the_same_editor_gets_unclaimed_keys_before_disabling_or_restarting() {
    for restart in [false, true] {
        let mut x = late_panel();
        let mut app = x.editor();
        x.activate(&mut app);
        x.key(&mut app);
        assert!(app.app.events.key_edges.is_empty());
        if restart {
            app.input.enable();
        } else {
            app.input.disable();
        }
        app.input.commit();
        x.pump(&mut app);
        assert_eq!(app.app.events.key_edges, X_EDGES, "restart={restart}");
        accept_keys(&mut x, &mut app);
        assert!(x.panel_events().grab.is_empty());
    }
}

#[test]
fn a_modifier_chord_is_never_held_for_a_late_service() {
    let mut x = late_panel();
    let mut app = x.editor();
    x.state
        .dispatch_key(XKB_KEY_SHIFT_L.into(), KeyState::Pressed, 72);
    x.activate(&mut app);
    x.key(&mut app);
    assert_eq!(&app.app.events.key_edges[1..], X_EDGES);
    x.state
        .dispatch_key(XKB_KEY_SHIFT_L.into(), KeyState::Released, 79);
    accept_keys(&mut x, &mut app);
    assert!(x.panel_events().grab.is_empty());
    assert_eq!(
        app.app.events.key_edges.last(),
        Some(&(42, wl_keyboard::KeyState::Released))
    );
}

#[test]
fn closing_the_service_before_grab_keeps_the_original_delivery() {
    let mut x = late_panel();
    let mut app = x.editor();
    x.activate(&mut app);
    x.key(&mut app);
    disconnect_panel(&mut x);
    app.app.pump(&mut x.display, &mut x.state);
    assert_eq!(app.app.events.key_edges, X_EDGES);
    x.state.check_input_method();
    app.app.pump(&mut x.display, &mut x.state);
    assert_eq!(app.app.events.key_edges, X_EDGES);
}

#[test]
fn bound_manager_without_an_explicit_policy_never_holds_input() {
    let mut x = late_panel();
    x.state.ime.start_policy = Default::default();
    let mut app = x.editor();
    x.activate(&mut app);
    x.key(&mut app);
    assert_eq!(app.app.events.key_edges, X_EDGES);
    accept_keys(&mut x, &mut app);
    assert!(x.panel_events().grab.is_empty());
}

#[test]
fn preedit_service_requires_a_same_generation_response_not_just_a_grab() {
    let mut x = late_panel();
    x.state.ime.start_policy = crate::linux_nested::ime::StartPolicy::Preedit;
    let mut app = x.editor();
    let serial = x.activate(&mut app);
    x.key(&mut app);
    accept_keys(&mut x, &mut app);
    x.state
        .dispatch_key((35u32 + 8).into(), KeyState::Pressed, 81);
    x.pump(&mut app);
    assert!(x.panel_events().grab.is_empty());
    assert!(app.app.events.key_edges.is_empty());
    // 过期代次、空事务都不能冒充引擎的首份预编辑状态。
    x.method.set_preedit_string("".into(), 0, 0);
    x.method.commit(serial.wrapping_sub(1));
    x.method.commit(serial);
    x.pump(&mut app);
    assert!(x.panel_events().grab.is_empty());
    x.method.set_preedit_string("".into(), 0, 0);
    x.method.commit(serial);
    x.pump(&mut app);
    x.state
        .dispatch_key((35u32 + 8).into(), KeyState::Released, 83);
    x.pump(&mut app);
    assert_eq!(
        x.panel_events().grab,
        [(77, 45, 1), (78, 45, 0), (81, 35, 1), (83, 35, 0)]
    );
    assert!(app.app.events.key_edges.is_empty());
}

#[test]
fn pending_keys_are_never_delivered_to_a_later_text_focus() {
    let mut x = late_panel();
    let mut app = x.editor();
    x.activate(&mut app);
    x.key(&mut app);
    x.state
        .dispatch_key((35u32 + 8).into(), KeyState::Pressed, 82);
    x.state.clear_host_focus();
    x.state.restore_host_focus();
    x.pump(&mut app);
    x.activate(&mut app);
    accept_keys(&mut x, &mut app);
    x.state
        .dispatch_key((35u32 + 8).into(), KeyState::Released, 83);
    x.pump(&mut app);
    assert!(x.panel_events().grab.is_empty());
    assert!(app.app.events.key_edges.is_empty());
    x.key(&mut app);
    assert_eq!(x.panel_events().grab, [(77, 45, 1), (78, 45, 0)]);
}

#[test]
fn at_capacity_the_next_press_drains_before_its_own_release() {
    let mut x = late_panel();
    let mut app = x.editor();
    x.activate(&mut app);
    for time in 0..64 {
        x.state.dispatch_key(
            (45u32 + 8).into(),
            if time % 2 == 0 {
                KeyState::Pressed
            } else {
                KeyState::Released
            },
            time,
        );
    }
    x.pump(&mut app);
    assert!(app.app.events.key_edges.is_empty());
    x.state
        .dispatch_key((45u32 + 8).into(), KeyState::Pressed, 64);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges.len(), 65);
    accept_keys(&mut x, &mut app);
    x.state
        .dispatch_key((45u32 + 8).into(), KeyState::Released, 65);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, X_EDGES.repeat(33));
    assert!(x.panel_events().grab.is_empty());
}
