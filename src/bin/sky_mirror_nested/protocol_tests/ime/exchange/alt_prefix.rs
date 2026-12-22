//! 走与真实后端相同的快捷键入口，用独立的应用和输入法连接检查边沿归属。
//! 每例独占协议资源，随夹具释放。首图接受由测试模拟，不代表真实浏览器或 VT 验收。
use super::*;
use smithay::backend::input::KeyState::{Pressed as Down, Released as Up};
use wl_keyboard::KeyState::{Pressed, Released};

const X: u32 = 45 + 8;

fn key(x: &mut Exchange, code: u32, edge: KeyState, time: u32) {
    x.state.handle_key_edge(code.into(), edge, time);
}

fn hold_alt(x: &mut Exchange, app: &mut Editor) {
    key(x, XKB_KEY_ALT_L, Down, 70);
    x.pump(app);
    assert!(app.app.events.key_edges.is_empty());
    assert!(x.panel_events().grab.is_empty());
}

fn active_with_alt() -> (Exchange, Editor, ZwpVirtualKeyboardV1) {
    let mut x = Exchange::new();
    let vk = x.virtual_keyboard();
    let mut app = x.editor();
    x.activate(&mut app);
    hold_alt(&mut x, &mut app);
    (x, app, vk)
}

/// 故意先按 x 再松旧 Alt。仅检查最终的修饰掩码会漏掉中途短暂的串键。
fn fresh_input(x: &mut Exchange, app: &mut Editor, vk: &ZwpVirtualKeyboardV1) {
    key(x, X, Down, 77);
    x.pump(app);
    assert_eq!(x.panel_events().grab, [(77, 45, 1)]);
    key(x, X, Up, 78);
    key(x, XKB_KEY_ALT_L, Up, 79);
    x.pump(app);
    assert_eq!(x.panel_events().grab, [(77, 45, 1), (78, 45, 0)]);
    assert!(x.panel_events().grab_mods.iter().all(|m| m.0 == 0));
    assert!(app.app.events.key_edges.is_empty());
    relay(vk);
    x.pump(app);
    assert_eq!(app.app.events.key_edges, X_EDGES);
    assert!(app.app.events.keyboard_mods.iter().all(|m| m.0 == 0));

    // 正控。新一轮合法 Alt+x 既不能丢掉 Alt，也不能因补发重复送入抓取。
    x.panel.events.ime_events.grab_mods.clear();
    app.app.events.keyboard_mods.clear();
    app.app.events.keyboard_timeline.clear();
    app.app.events.key_edges.clear();
    let chord = [(80, 56, 1), (81, 45, 1), (82, 45, 0), (83, 56, 0)];
    for (time, code, edge) in chord {
        key(x, code + 8, if edge == 1 { Down } else { Up }, time);
    }
    x.pump(app);
    assert_eq!(&x.panel_events().grab[2..], &chord);
    let held = x.panel_events().grab_mods[0];
    let neutral = (0, 0, 0, 0);
    assert_ne!(held.0, 0);
    assert_eq!(x.panel_events().grab_mods, [held, neutral]);
    vk.key(80, 56, 1);
    vk.modifiers(held.0, held.1, held.2, held.3);
    vk.key(81, 45, 1);
    vk.key(82, 45, 0);
    vk.key(83, 56, 0);
    vk.modifiers(0, 0, 0, 0);
    x.pump(app);
    let events = &app.app.events;
    assert_eq!(
        events.key_edges,
        [(56, Pressed), X_EDGES[0], X_EDGES[1], (56, Released)]
    );
    assert_eq!(events.keyboard_mods, [held, neutral]);
    assert_eq!(
        events.keyboard_timeline,
        [(1, 0), (1, 1), (2, 1), (3, 1), (4, 1), (4, 2)]
    );
    assert_eq!(x.panel_events().grab.len(), 6);
}

#[test]
fn layout_shortcuts_do_not_expose_alt_or_defer_the_first_space() {
    let mut x = Exchange::new();
    let vk = x.virtual_keyboard();
    let mut app = x.editor();
    app.input.enable();
    app.input.set_surrounding_text(String::new(), 0, 0);
    app.input.commit();
    x.pump(&mut app);
    let enter = app.app.events.enter_serial.unwrap();
    for (at, code, layout) in [
        (60, XKB_KEY_F, LayoutMode::Fullscreen),
        (64, XKB_KEY_G, LayoutMode::Grid),
    ] {
        key(&mut x, XKB_KEY_ALT_L, Down, at);
        key(&mut x, code, Down, at + 1);
        key(&mut x, code, Up, at + 2);
        key(&mut x, XKB_KEY_ALT_L, Up, at + 3);
        x.pump(&mut app);
        let ws = x.state.core.compositor.current_workspace().unwrap();
        assert_eq!(ws.layout, layout);
        assert_eq!(app.app.events.enter_serial, Some(enter));
        assert!(x.panel_events().grab.is_empty());
        assert!(x.panel_events().grab_mods.iter().all(|m| m.0 == 0));
        assert!(app.app.events.key_edges.is_empty());
        assert!(app.app.events.keyboard_mods.iter().all(|m| m.0 == 0));
    }

    // 首个空格按下本轮已交给输入法，不靠后续释放、绘图或超时推动。
    key(&mut x, XKB_KEY_SPACE, Down, 68);
    x.pump(&mut app);
    assert_eq!(x.panel_events().grab, [(68, 57, 1)]);
    vk.key(68, 57, 1);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, [(57, Pressed)]);
    key(&mut x, XKB_KEY_SPACE, Up, 69);
    x.pump(&mut app);
    vk.key(69, 57, 0);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, [(57, Pressed), (57, Released)]);
}

#[test]
fn another_editor_cannot_inherit_the_old_prefix() {
    let mut x = Exchange::new();
    let vk = x.virtual_keyboard();
    alt(&mut x.state, XKB_KEY_G);
    let mut first = x.editor();
    x.activate(&mut first);
    hold_alt(&mut x, &mut first);
    let mut next = x.editor();
    x.pump(&mut first);
    assert!(first.app.events.enter_serial.is_none());
    x.activate(&mut next);
    fresh_input(&mut x, &mut next, &vk);
    x.pump(&mut first);
    assert!(first.app.events.key_edges.is_empty());
}

#[test]
fn initial_enable_cannot_claim_an_earlier_alt() {
    let mut x = Exchange::new();
    let vk = x.virtual_keyboard();
    let mut app = x.editor();
    hold_alt(&mut x, &mut app);
    x.activate(&mut app);
    fresh_input(&mut x, &mut app, &vk);
}

#[test]
fn first_grab_cannot_claim_an_earlier_alt() {
    let mut x = Exchange::connect(false);
    let mut app = x.editor();
    x.activate(&mut app);
    hold_alt(&mut x, &mut app);
    x.grab = Some(x.method.grab_keyboard(&x.panel.queue.handle(), ()));
    x.pump(&mut app);
    let vk = x.virtual_keyboard();
    fresh_input(&mut x, &mut app, &vk);
}

#[test]
fn disabling_text_input_cannot_replay_alt_on_the_same_surface() {
    let (mut x, mut app, vk) = active_with_alt();
    app.input.disable();
    app.input.commit();
    x.pump(&mut app);
    assert_eq!(x.panel_events().deactivated, 1);
    x.activate(&mut app);
    fresh_input(&mut x, &mut app, &vk);
}

#[test]
fn help_cannot_restore_an_old_prefix_when_keyboard_focus_stays() {
    let mut x = Exchange::new();
    let vk = x.virtual_keyboard();
    let mut app = x.editor();
    x.activate(&mut app);
    let enter = app.app.events.enter_serial.unwrap();
    hold_alt(&mut x, &mut app);
    for (time, visible) in [(71, true), (73, false)] {
        key(&mut x, XKB_KEY_SLASH, Down, time);
        key(&mut x, XKB_KEY_SLASH, Up, time + 1);
        x.pump(&mut app);
        assert_eq!(x.state.help_visible, visible);
        assert_eq!(app.app.events.enter_serial, Some(enter));
    }
    assert_eq!(app.app.events.ime_events.leave, [app.surface.clone()]);
    x.activate(&mut app);
    fresh_input(&mut x, &mut app, &vk);
}

#[test]
fn replacing_the_grab_does_not_adopt_a_held_alt() {
    let (mut x, mut app, vk) = active_with_alt();
    x.grab.take().unwrap().release();
    x.pump(&mut app);
    assert!(x.panel.events.ime_events.map.take().is_some());
    x.grab = Some(x.method.grab_keyboard(&x.panel.queue.handle(), ()));
    x.pump(&mut app);
    assert!(x.panel_events().map.is_some());
    fresh_input(&mut x, &mut app, &vk);
}

#[test]
fn confirming_an_existing_grab_never_steals_an_earlier_alt() {
    let mut x = Exchange::new();
    x.state.ime.start_policy = crate::linux_nested::ime::StartPolicy::Preedit;
    let vk = x.virtual_keyboard();
    let mut app = x.editor();
    let serial = x.activate(&mut app);
    hold_alt(&mut x, &mut app);
    x.method.set_preedit_string("".into(), 0, 0);
    x.method.commit(serial);
    x.pump(&mut app);
    fresh_input(&mut x, &mut app, &vk);
}

#[test]
fn sensitive_field_cannot_inherit_a_grabbed_prefix() {
    let (mut x, mut app, _vk) = active_with_alt();
    app.input
        .set_content_type(ContentHint::HiddenText, ContentPurpose::Normal);
    app.input.commit();
    x.pump(&mut app);
    assert_eq!(x.panel_events().deactivated, 1);
    check_direct_input(&mut x, &mut app);
}

#[test]
fn losing_the_grab_cannot_transfer_alt_to_the_application() {
    let mut x = Exchange::new();
    let mut app = x.editor();
    x.activate(&mut app);
    hold_alt(&mut x, &mut app);
    x.grab.take().unwrap().release();
    x.pump(&mut app);
    check_direct_input(&mut x, &mut app);
}

#[test]
fn replacing_the_virtual_keyboard_drops_the_old_prefix() {
    let (mut x, mut app, vk) = active_with_alt();
    vk.destroy();
    x.pump(&mut app);
    let next = x.virtual_keyboard();
    fresh_input(&mut x, &mut app, &next);
}

#[test]
fn panel_disconnect_never_replays_the_prefix_into_the_editor() {
    let mut x = Exchange::new();
    let mut app = x.editor();
    x.activate(&mut app);
    hold_alt(&mut x, &mut app);
    disconnect_panel(&mut x);
    check_direct_input(&mut x, &mut app);
}

/// 专线可能已经断开，只驱动应用。按住时换代和随后松键都必须有完整的反例。
fn check_direct_input(x: &mut Exchange, app: &mut Editor) {
    key(x, X, Down, 77);
    key(x, X, Up, 78);
    key(x, XKB_KEY_ALT_L, Up, 79);
    app.app.pump(&mut x.display, &mut x.state);
    assert_eq!(app.app.events.key_edges, X_EDGES);
    assert!(app.app.events.keyboard_mods.iter().all(|m| m.0 == 0));
    key(x, XKB_KEY_ALT_L, Down, 80);
    key(x, X, Down, 81);
    key(x, X, Up, 82);
    key(x, XKB_KEY_ALT_L, Up, 83);
    app.app.pump(&mut x.display, &mut x.state);
    assert_eq!(
        app.app.events.key_edges[2..],
        [(56, Pressed), X_EDGES[0], X_EDGES[1], (56, Released)]
    );
}

#[cfg(feature = "smithay-session")]
#[test]
fn seat_pause_does_not_bridge_the_two_activations() {
    let (mut x, mut app, vk) = active_with_alt();
    x.state.pause_seat();
    x.pump(&mut app);
    assert!(app.app.events.enter_serial.is_none());
    x.state.restore_host_focus();
    x.pump(&mut app);
    x.activate(&mut app);
    fresh_input(&mut x, &mut app, &vk);
}

#[test]
fn review_losing_a_valid_keymap_before_destroy_still_retires_the_prefix() {
    let (mut x, mut app, old) = active_with_alt();
    // 合法资源撤下已验证的键图，随后退出。撤权期间不发送 key，
    // 因而这里没有协议错误，也不能以输入法断连代替前缀撤销。
    let (format, fd, size) = x.panel_events().map.as_ref().unwrap();
    old.keymap(*format, fd.as_fd(), *size + 2);
    x.pump(&mut app);
    old.destroy();
    x.pump(&mut app);
    let next = x.virtual_keyboard();
    fresh_input(&mut x, &mut app, &next);
}

/// 正控。没有换焦、换代或撤权时，旧按下仍须与应用组合键按原时序交付。
fn expect_live_chord(x: &mut Exchange, app: &mut Editor, vk: &ZwpVirtualKeyboardV1) {
    key(x, X, Down, 77);
    key(x, X, Up, 78);
    key(x, XKB_KEY_ALT_L, Up, 79);
    x.pump(app);
    assert_eq!(
        x.panel_events().grab,
        [(70, 56, 1), (77, 45, 1), (78, 45, 0), (79, 56, 0)]
    );
    let held = *x
        .panel_events()
        .grab_mods
        .iter()
        .find(|mods| mods.0 != 0)
        .unwrap();
    vk.key(70, 56, 1);
    vk.modifiers(held.0, held.1, held.2, held.3);
    relay(vk);
    vk.key(79, 56, 0);
    vk.modifiers(0, 0, 0, 0);
    x.pump(app);
    assert_eq!(
        app.app.events.key_edges,
        [(56, Pressed), X_EDGES[0], X_EDGES[1], (56, Released)]
    );
    assert_eq!(app.app.events.keyboard_mods.last(), Some(&(0, 0, 0, 0)));
}

#[test]
fn review_never_authorized_keyboard_destruction_cannot_cancel_an_existing_chord() {
    let (mut x, mut app, vk) = active_with_alt();
    let qh = x.panel.queue.handle();
    let (registry, name) = x
        .panel
        .events
        .ime_registry
        .virtual_keyboard
        .as_ref()
        .unwrap();
    let manager: ZwpVirtualKeyboardManagerV1 = registry.bind(*name, 1, &qh, ());
    let invalid = manager.create_virtual_keyboard(x.panel.events.seat.as_ref().unwrap(), &qh, ());
    let (format, fd, size) = x.panel_events().map.as_ref().unwrap();
    invalid.keymap(*format, fd.as_fd(), *size + 2);
    invalid.destroy();
    x.pump(&mut app);
    expect_live_chord(&mut x, &mut app, &vk);
}

#[test]
fn review_unfocused_client_and_cursor_update_do_not_cancel_a_chord() {
    let (mut x, mut app, vk) = active_with_alt();
    let mut other = TestClient::connect(&mut x.display, &mut x.state);
    let qh = other.queue.handle();
    let (registry, name) = other.events.ime_registry.text.as_ref().unwrap();
    let manager: ZwpTextInputManagerV3 = registry.bind(*name, 1, &qh, ());
    let text = manager.get_text_input(other.events.seat.as_ref().unwrap(), &qh, ());
    text.enable();
    text.commit();
    text.disable();
    text.commit();
    text.destroy();
    other.pump(&mut x.display, &mut x.state);
    assert!(other.events.ime_events.enter.is_empty());
    let old = app.app.events.enter_serial.unwrap();
    app.input.set_cursor_rectangle(19, 27, 1, 22);
    app.input.commit();
    x.pump(&mut app);
    assert_eq!(app.app.events.enter_serial, Some(old));
    assert_eq!(x.panel_events().deactivated, 0);
    expect_live_chord(&mut x, &mut app, &vk);
    other.pump(&mut x.display, &mut x.state);
    assert!(other.events.key_edges.is_empty());
}

#[cfg(feature = "smithay-session")]
mod bar_handoff;
