//! 通过真实 Wayland 连接核对虚拟键盘的回送责任。测试只模拟应用图像接纳，
//! 每个用例独立创建显示、设备与客户端，作用域结束后由夹具回收。
use super::*;

const Y: u32 = 21;
const Y_DOWN: (u32, wl_keyboard::KeyState) = (Y, wl_keyboard::KeyState::Pressed);
const Y_UP: (u32, wl_keyboard::KeyState) = (Y, wl_keyboard::KeyState::Released);

fn physical(x: &mut Exchange, key: u32, state: KeyState, time: u32) {
    x.state.dispatch_key((key + 8).into(), state, time);
}

#[test]
fn ime_later_return_balances_a_skipped_release_before_the_next_press() {
    let mut x = Exchange::new();
    let vk = x.virtual_keyboard();
    let mut editor = x.editor();
    x.activate(&mut editor);
    returned_press(&mut x, &mut editor, &vk, true);

    // X 的释放已经到达输入法，输入法先归还 Y。只丢弃整个队列前缀会令 X 卡住。
    physical(&mut x, Y, KeyState::Pressed, 79);
    physical(&mut x, Y, KeyState::Released, 80);
    x.pump(&mut editor);
    assert_eq!(&x.panel_events().grab[2..], &[(79, Y, 1), (80, Y, 0)]);
    vk.key(79, Y, 1);
    vk.key(80, Y, 0);
    x.pump(&mut editor);
    let expected = [X_EDGES[0], X_EDGES[1], Y_DOWN, Y_UP];
    assert_eq!(editor.app.events.key_edges, expected, "X 必须先于 Y 松开");

    // 晚到的释放与重复回包不能再向应用发送同一边沿。
    vk.key(78, 45, 0);
    vk.key(80, Y, 0);
    x.pump(&mut editor);
    assert_eq!(editor.app.events.key_edges, expected);
}

#[test]
fn ime_destroy_releases_only_the_keys_owned_by_that_virtual_keyboard() {
    let mut x = Exchange::new();
    let first = x.virtual_keyboard();
    let second = x.virtual_keyboard();
    let mut editor = x.editor();
    x.activate(&mut editor);
    returned_press(&mut x, &mut editor, &first, false);
    physical(&mut x, Y, KeyState::Pressed, 79);
    x.pump(&mut editor);
    second.key(79, Y, 1);
    x.pump(&mut editor);
    assert_eq!(editor.app.events.key_edges, [X_EDGES[0], Y_DOWN]);

    // 两个设备共用合法抓取，一个退出不应把另一个设备的 Y 也释放。
    first.destroy();
    x.pump(&mut editor);
    assert_eq!(
        editor.app.events.key_edges,
        [X_EDGES[0], Y_DOWN, X_EDGES[1]],
        "仅清算第一个设备先前回送的 X"
    );
    physical(&mut x, 45, KeyState::Released, 80);
    physical(&mut x, Y, KeyState::Released, 81);
    x.pump(&mut editor);
    second.key(80, 45, 0);
    second.key(81, Y, 0);
    x.pump(&mut editor);
    assert_eq!(
        editor.app.events.key_edges,
        [X_EDGES[0], Y_DOWN, X_EDGES[1], Y_UP]
    );
}

#[test]
fn ime_destroy_restores_released_modifier_before_the_next_key() {
    let mut x = Exchange::new();
    let vk = x.virtual_keyboard();
    let mut editor = x.editor();
    x.activate(&mut editor);
    physical(&mut x, 42, KeyState::Pressed, 81);
    x.pump(&mut editor);
    let held = *x.panel_events().grab_mods.last().unwrap();
    assert_ne!(held.0, 0);
    vk.key(81, 42, 1);
    vk.modifiers(held.0, held.1, held.2, held.3);
    x.pump(&mut editor);
    assert_eq!(editor.app.events.keyboard_mods.last(), Some(&held));

    // 真实 Shift 已松开，设备在送回修饰状态前退出。不能让应用继续处于大写状态。
    physical(&mut x, 42, KeyState::Released, 82);
    x.pump(&mut editor);
    assert_eq!(x.panel_events().grab_mods.last(), Some(&(0, 0, 0, 0)));
    vk.destroy();
    x.pump(&mut editor);
    assert_eq!(editor.app.events.keyboard_mods.last(), Some(&(0, 0, 0, 0)));
    assert_eq!(
        editor.app.events.key_edges,
        [
            (42, wl_keyboard::KeyState::Pressed),
            (42, wl_keyboard::KeyState::Released)
        ]
    );
}

#[test]
fn ime_late_keys_from_the_previous_editor_never_reach_the_next_client() {
    let mut x = Exchange::new();
    let vk = x.virtual_keyboard();
    alt(&mut x.state, XKB_KEY_G);
    let mut first = x.editor();
    x.activate(&mut first);
    x.key(&mut first);
    let mut second = x.editor();
    x.pump(&mut first);
    x.activate(&mut second);
    assert_eq!(first.app.events.ime_events.leave, [first.surface.clone()]);

    // 第一应用的回包已过期。同一设备在新目标的新物理事件仍可正常使用。
    relay(&vk);
    x.pump(&mut second);
    assert!(second.app.events.key_edges.is_empty());
    physical(&mut x, 45, KeyState::Pressed, 177);
    physical(&mut x, 45, KeyState::Released, 178);
    x.pump(&mut second);
    vk.key(177, 45, 1);
    vk.key(178, 45, 0);
    x.pump(&mut second);
    x.pump(&mut first);
    assert_eq!(second.app.events.key_edges, X_EDGES);
    assert!(first.app.events.key_edges.is_empty());
}

#[test]
fn ime_wrong_keymap_size_cancels_the_previous_valid_mapping() {
    let mut x = Exchange::new();
    let vk = x.virtual_keyboard();
    let mut editor = x.editor();
    x.activate(&mut editor);
    x.key(&mut editor);
    let owner = x
        .display
        .handle()
        .backend_handle()
        .get_client_data(x.panel.server_id.clone())
        .unwrap();

    // 使用已知键图文件但无效的声明长度。直接检查协议拒绝，不能把断连超时当作通过。
    let (format, fd, size) = x.panel_events().map.as_ref().unwrap();
    vk.keymap(*format, fd.as_fd(), *size + 2);
    vk.key(77, 45, 1);
    x.panel.conn.flush().unwrap();
    x.state.dispatch_clients(&mut x.display).unwrap();
    let reason = owner
        .downcast_ref::<NestedClientData>()
        .unwrap()
        .disconnected_reason
        .get();
    let Some(DisconnectReason::ProtocolError(error)) = reason else {
        panic!("未见无效键图拒绝：{reason:?}");
    };
    assert_eq!(error.object_interface, "zwp_virtual_keyboard_v1");
    assert_eq!(error.code, 0);
    x.state.check_input_method();
    editor.app.pump(&mut x.display, &mut x.state);
    assert!(editor.app.events.key_edges.is_empty());
}

#[test]
fn ime_full_history_preserves_an_outstanding_physical_release() {
    let mut x = Exchange::new();
    let vk = x.virtual_keyboard();
    let mut editor = x.editor();
    x.activate(&mut editor);
    returned_press(&mut x, &mut editor, &vk, true);

    // 让抓取再消费 4096 个边沿。回包历史有界，但不能逐出已交给应用的 X 的唯一释放。
    for i in 0..2048 {
        physical(&mut x, Y, KeyState::Pressed, 100 + i * 2);
        physical(&mut x, Y, KeyState::Released, 101 + i * 2);
        if i % 32 == 31 {
            x.pump(&mut editor);
        }
    }
    assert_eq!(x.panel_events().grab.len(), 4098);
    vk.key(78, 45, 0);
    x.pump(&mut editor);
    assert_eq!(editor.app.events.key_edges, X_EDGES);
}

/// 用真实抓取与虚拟键盘对照按放顺序。这里模拟服务的选择性回送，不推断外部引擎行为。
mod modifier_ack;
