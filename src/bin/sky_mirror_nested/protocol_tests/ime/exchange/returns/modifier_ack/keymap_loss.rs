//! 通过应用与输入法的独立 Wayland 连接验证单台回送设备撤权时的顺序。
//! 每例使用 setup 的新抓取和键图，夹具随作用域退出清理。没有外部引擎。
use super::*;

const SHIFT: u32 = 42;
const SHIFT_DOWN: (u32, wl_keyboard::KeyState) = (SHIFT, Pressed);
const SHIFT_UP: (u32, wl_keyboard::KeyState) = (SHIFT, Released);
const CLEAR: (u32, u32, u32, u32) = (0, 0, 0, 0);

/// 沿用真实抓取提供的文件，只有声明长度变化。撤权期间不调用失效设备的
/// key 或 modifiers，以免协议错误和随后的断连掩盖释放缺失。
fn reload(x: &mut Exchange, app: &mut Editor, vk: &ZwpVirtualKeyboardV1, valid: bool) {
    let (format, fd, size) = x.panel_events().map.as_ref().unwrap();
    vk.keymap(*format, fd.as_fd(), if valid { *size } else { *size + 2 });
    x.pump(app);
}

fn awaiting_shift_up() -> (Exchange, Editor, ZwpVirtualKeyboardV1) {
    let (mut x, mut app, vk) = setup();
    physical(&mut x, SHIFT, KeyState::Pressed, 71);
    x.pump(&mut app);
    let held = *x.panel_events().grab_mods.last().unwrap();
    assert_ne!(held.0, 0);
    vk.key(71, SHIFT, 1);
    vk.modifiers(held.0, held.1, held.2, held.3);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, [SHIFT_DOWN]);
    assert_eq!(app.app.events.keyboard_mods, [held]);

    // 松键已由 Seat 处理并到达抓取，应用仍等原设备归还释放和修饰状态。
    physical(&mut x, SHIFT, KeyState::Released, 72);
    x.pump(&mut app);
    assert_eq!(x.panel_events().grab, [(71, SHIFT, 1), (72, SHIFT, 0)]);
    assert_eq!(x.panel_events().grab_mods.last(), Some(&CLEAR));
    assert_eq!(app.app.events.key_edges, [SHIFT_DOWN]);
    (x, app, vk)
}

#[test]
fn invalid_keymap_retires_the_shift_pair_without_waiting_for_destroy() {
    let (mut x, mut app, vk) = awaiting_shift_up();
    reload(&mut x, &mut app, &vk, false);
    // Red。设备仍存在，但已无权归还这次释放。当前编辑器必须立即解锁。
    assert_eq!(app.app.events.key_edges, [SHIFT_DOWN, SHIFT_UP]);
    assert_eq!(app.app.events.keyboard_mods.last(), Some(&CLEAR));
    assert_eq!(
        app.app.events.keyboard_timeline,
        [(1, 0), (1, 1), (2, 1), (2, 2)]
    );

    // 再次失效、恢复、迟到的旧回复和最终销毁均不能重放。新一轮 X 正常回送。
    reload(&mut x, &mut app, &vk, false);
    reload(&mut x, &mut app, &vk, true);
    vk.key(72, SHIFT, 0);
    vk.modifiers(0, 0, 0, 0);
    x.pump(&mut app);
    x.key(&mut app);
    relay(&vk);
    x.pump(&mut app);
    vk.destroy();
    x.pump(&mut app);
    assert_eq!(
        app.app.events.key_edges,
        [SHIFT_DOWN, SHIFT_UP, X_EDGES[0], X_EDGES[1]]
    );
    assert_eq!(app.app.events.keyboard_mods.len(), 2);
}

#[test]
fn matching_keymap_and_an_unrelated_loss_preserve_the_shift_owner() {
    let (mut x, mut app, vk) = awaiting_shift_up();
    let other = x.virtual_keyboard();
    // 正控。相同键图保持权限，另一台设备失效不能替 owner 松键。
    reload(&mut x, &mut app, &vk, true);
    reload(&mut x, &mut app, &other, false);
    assert_eq!(app.app.events.key_edges, [SHIFT_DOWN]);
    assert_eq!(app.app.events.keyboard_mods.len(), 1);
    vk.key(72, SHIFT, 0);
    vk.modifiers(0, 0, 0, 0);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, [SHIFT_DOWN, SHIFT_UP]);
    assert_eq!(app.app.events.keyboard_mods.last(), Some(&CLEAR));
}

fn later_pair(destroy: bool) {
    let (mut x, mut app, first) = awaiting_shift_up();
    let second = x.virtual_keyboard();
    // X 的整对确认正在等待 Shift 的按下者，不能要求第二台设备重发。
    x.key(&mut app);
    relay(&second);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, [SHIFT_DOWN]);
    if destroy {
        first.destroy();
        x.pump(&mut app);
    } else {
        reload(&mut x, &mut app, &first, false);
    }
    // Red。只在最后补零也会让应用在 X 按下时仍看到 Shift。
    assert_eq!(
        app.app.events.key_edges,
        [SHIFT_DOWN, SHIFT_UP, X_EDGES[0], X_EDGES[1]]
    );
    assert_eq!(app.app.events.keyboard_mods.last(), Some(&CLEAR));
    assert_eq!(
        app.app.events.keyboard_timeline,
        [(1, 0), (1, 1), (2, 1), (2, 2), (3, 2), (4, 2)]
    );
}

#[test]
fn invalid_keymap_clears_shift_before_another_keyboards_waiting_x() {
    later_pair(false);
}

#[test]
fn destroy_clears_shift_before_another_keyboards_waiting_x() {
    later_pair(true);
}

#[test]
fn retiring_shift_does_not_apply_the_next_super_to_an_earlier_x() {
    let (mut x, mut app, first) = awaiting_shift_up();
    let second = x.virtual_keyboard();
    x.key(&mut app);
    relay(&second);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, [SHIFT_DOWN]);

    // 排在 X 之后的物理 Super 尚未回送。只读当前 Seat 状态会把这次变化提前。
    physical(&mut x, SUPER, KeyState::Pressed, 79);
    x.pump(&mut app);
    let later = *x.panel_events().grab_mods.last().unwrap();
    assert_ne!(later, CLEAR);
    assert_ne!(app.app.events.keyboard_mods.last(), Some(&later));
    reload(&mut x, &mut app, &first, false);
    assert_eq!(
        app.app.events.key_edges,
        [SHIFT_DOWN, SHIFT_UP, X_EDGES[0], X_EDGES[1]]
    );
    assert_eq!(app.app.events.keyboard_mods.last(), Some(&CLEAR));
    assert_eq!(
        app.app.events.keyboard_timeline,
        [(1, 0), (1, 1), (2, 1), (2, 2), (3, 2), (4, 2)]
    );

    // 另一台设备可稍后按原顺序交付真实 Super 和掩码，再只用归零确认配平。
    second.key(79, SUPER, 1);
    second.modifiers(later.0, later.1, later.2, later.3);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges.last(), Some(&(SUPER, Pressed)));
    assert_eq!(app.app.events.keyboard_mods.last(), Some(&later));
    physical(&mut x, SUPER, KeyState::Released, 80);
    x.pump(&mut app);
    second.modifiers(0, 0, 0, 0);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges.last(), Some(&(SUPER, Released)));
    assert_eq!(app.app.events.keyboard_mods.last(), Some(&CLEAR));
    assert_eq!(
        &app.app.events.keyboard_timeline[6..],
        &[(5, 2), (5, 3), (6, 3), (6, 4)]
    );
}

#[test]
fn invalidated_waiting_device_cannot_resume_an_old_confirmation() {
    let (mut x, mut app, owner) = awaiting_shift_up();
    let waiting = x.virtual_keyboard();
    x.key(&mut app);
    relay(&waiting);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, [SHIFT_DOWN]);

    // 失效的是正在等待的设备，不能替原设备解除 Shift，也不能保留旧确认。
    reload(&mut x, &mut app, &waiting, false);
    reload(&mut x, &mut app, &waiting, true);
    assert_eq!(app.app.events.key_edges, [SHIFT_DOWN]);
    owner.modifiers(0, 0, 0, 0);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, [SHIFT_DOWN, SHIFT_UP]);
    assert_eq!(app.app.events.keyboard_mods.last(), Some(&CLEAR));

    // 失效前尚未交付的 X 不能通过下一次正常回送复活。
    physical(&mut x, Y, KeyState::Pressed, 79);
    physical(&mut x, Y, KeyState::Released, 80);
    x.pump(&mut app);
    waiting.key(79, Y, 1);
    waiting.key(80, Y, 0);
    x.pump(&mut app);
    assert_eq!(
        app.app.events.key_edges,
        [SHIFT_DOWN, SHIFT_UP, Y_DOWN, Y_UP]
    );
}

#[test]
fn later_shift_cycle_is_not_retired_with_the_first_device() {
    let (mut x, mut app, first) = awaiting_shift_up();
    let second = x.virtual_keyboard();
    let held = app.app.events.keyboard_mods[0];
    // 同键的新一轮真实按放也已进入抓取。第二台设备稍晚确认，第一台撤权时
    // 只能处理旧按下的第一次释放，不能因为键码相同就取走第二轮的掩码。
    physical(&mut x, SHIFT, KeyState::Pressed, 73);
    physical(&mut x, SHIFT, KeyState::Released, 74);
    x.pump(&mut app);
    assert_eq!(
        &x.panel_events().grab[2..],
        &[(73, SHIFT, 1), (74, SHIFT, 0)]
    );
    reload(&mut x, &mut app, &first, false);
    assert_eq!(app.app.events.key_edges, [SHIFT_DOWN, SHIFT_UP]);
    assert_eq!(app.app.events.keyboard_mods.last(), Some(&CLEAR));

    second.key(73, SHIFT, 1);
    second.modifiers(held.0, held.1, held.2, held.3);
    second.modifiers(0, 0, 0, 0);
    x.pump(&mut app);
    assert_eq!(
        app.app.events.key_edges,
        [SHIFT_DOWN, SHIFT_UP, SHIFT_DOWN, SHIFT_UP]
    );
    assert_eq!(app.app.events.keyboard_mods, [held, CLEAR, held, CLEAR]);
}

/// 键盘 A 交付 Shift，B 交付相应的组合掩码。这是同一抓取的两台有效设备。
/// 以下两例只改变 A 的撤权方式，均不用 B 补发一份归零掩码来触发解锁。
fn split_shift_owner_at_retirement(destroy: bool) {
    let (mut x, mut app, a) = setup();
    let b = x.virtual_keyboard();
    physical(&mut x, SHIFT, KeyState::Pressed, 71);
    x.pump(&mut app);
    let held = *x.panel_events().grab_mods.last().unwrap();
    assert_ne!(held, CLEAR);
    a.key(71, SHIFT, 1);
    b.modifiers(held.0, held.1, held.2, held.3);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, [SHIFT_DOWN]);
    assert_eq!(app.app.events.keyboard_mods, [held]);

    // 松键真实到达，B 随后的 X 已经确认，但 A 尚未回送释放。
    physical(&mut x, SHIFT, KeyState::Released, 72);
    x.pump(&mut app);
    assert_eq!(x.panel_events().grab_mods.last(), Some(&CLEAR));
    x.key(&mut app);
    relay(&b);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, [SHIFT_DOWN]);
    assert_eq!(app.app.events.keyboard_mods, [held]);

    if destroy {
        a.destroy();
        x.pump(&mut app);
    } else {
        reload(&mut x, &mut app, &a, false);
    }
    // Red。以最后一次掩码的发送者代替按键所有者，会让 X 仍带 Shift。
    assert_eq!(
        app.app.events.key_edges,
        [SHIFT_DOWN, SHIFT_UP, X_EDGES[0], X_EDGES[1]]
    );
    assert_eq!(app.app.events.keyboard_mods, [held, CLEAR]);
    assert_eq!(
        app.app.events.keyboard_timeline,
        [(1, 0), (1, 1), (2, 1), (2, 2), (3, 2), (4, 2)]
    );

    // 归零已完成，迟到的掩码不应再交付。每轮在作用域结束时独立回收。
    b.modifiers(0, 0, 0, 0);
    x.pump(&mut app);
    assert_eq!(app.app.events.keyboard_mods, [held, CLEAR]);
}

#[test]
fn keymap_loss_retires_shift_when_another_device_supplied_the_mask() {
    split_shift_owner_at_retirement(false);
}

#[test]
fn destroy_retires_shift_when_another_device_supplied_the_mask() {
    split_shift_owner_at_retirement(true);
}

/// 撤权补出的松键关闭的是旧一轮按下。该轮尚未回送的同码连发不能
/// 在设备恢复后成为孤立按下。下一轮真实按放仍应有独立回送资格。
fn check_retired_repeat(destroy: bool, physical_up_before_retirement: bool) {
    let (mut x, mut app, first) = setup();
    let other = x.virtual_keyboard();
    returned_press(&mut x, &mut app, &first, false);
    physical(&mut x, 45, KeyState::Pressed, 78);
    if physical_up_before_retirement {
        physical(&mut x, 45, KeyState::Released, 79);
    }
    x.pump(&mut app);
    assert_eq!(&x.panel_events().grab[..2], &[(77, 45, 1), (78, 45, 1)]);
    assert_eq!(app.app.events.key_edges, [X_EDGES[0]]);

    // 两条入口都应该仅结清应用已收到的首个 X。
    let active = if destroy {
        first.destroy();
        x.pump(&mut app);
        &other
    } else {
        reload(&mut x, &mut app, &first, false);
        reload(&mut x, &mut app, &first, true);
        &first
    };
    assert_eq!(app.app.events.key_edges, X_EDGES);

    // Red 依据。重复按下发生在同一次物理松开之前，不是一次新按下。
    active.key(78, 45, 1);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, X_EDGES);
    if !physical_up_before_retirement {
        physical(&mut x, 45, KeyState::Released, 79);
        x.pump(&mut app);
    }
    active.key(79, 45, 0);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, X_EDGES);

    // 作用域回收前，验证新一轮物理按放仍然正常。
    physical(&mut x, 45, KeyState::Pressed, 80);
    physical(&mut x, 45, KeyState::Released, 81);
    x.pump(&mut app);
    active.key(80, 45, 1);
    active.key(81, 45, 0);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, X_EDGES.repeat(2));
}

#[test]
fn old_repeat_cannot_reopen_a_pair_after_keymap_recovery() {
    check_retired_repeat(false, true);
}

#[test]
fn old_repeat_cannot_reopen_a_pair_after_destroy_while_still_held() {
    check_retired_repeat(true, false);
}

#[test]
fn real_repress_already_in_the_grab_survives_retirement() {
    let (mut x, mut app, first) = setup();
    let other = x.virtual_keyboard();
    returned_press(&mut x, &mut app, &first, true);
    // 正控。首轮物理释放 78 已到，后续 79、80 即使早于撤权也必须保留。
    physical(&mut x, 45, KeyState::Pressed, 79);
    physical(&mut x, 45, KeyState::Released, 80);
    x.pump(&mut app);
    reload(&mut x, &mut app, &first, false);
    assert_eq!(app.app.events.key_edges, X_EDGES);
    other.key(79, 45, 1);
    other.key(80, 45, 0);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, X_EDGES.repeat(2));
}

#[test]
fn retirement_orders_two_releases_on_opposite_sides_of_a_waiting_pair() {
    // A 已向应用回送两个修饰键，B 尚未发送任何边沿。
    let (mut x, mut app, a) = setup();
    let b = x.virtual_keyboard();
    return_down(&mut x, &mut app, &a, 71);
    let held = *x.panel_events().grab_mods.last().unwrap();
    physical(&mut x, SHIFT, KeyState::Pressed, 72);
    x.pump(&mut app);
    let both = *x.panel_events().grab_mods.last().unwrap();
    assert_ne!(both, held);
    a.key(72, SHIFT, 1);
    a.modifiers(both.0, both.1, both.2, both.3);
    x.pump(&mut app);
    assert_eq!(app.app.events.keyboard_mods, [held, both]);

    // Shift 松开后按 X，Super 松开后按 Y。两个普通键都已由 B 确认，
    // 两份真实掩码均已交给抓取，但 A 在归还它们之前失去键图。
    physical(&mut x, SHIFT, KeyState::Released, 73);
    x.pump(&mut app);
    assert_eq!(x.panel_events().grab_mods.last(), Some(&held));
    x.key(&mut app);
    relay(&b);
    x.pump(&mut app);
    physical(&mut x, SUPER, KeyState::Released, 79);
    physical(&mut x, Y, KeyState::Pressed, 80);
    physical(&mut x, Y, KeyState::Released, 81);
    x.pump(&mut app);
    assert_eq!(x.panel_events().grab_mods.last(), Some(&CLEAR));
    b.key(80, Y, 1);
    b.key(81, Y, 0);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, [(SUPER, Pressed), SHIFT_DOWN]);
    assert_eq!(app.app.events.keyboard_mods, [held, both]);

    reload(&mut x, &mut app, &a, false);
    // Red。只退休第一次释放会使 Y 仍带 Super，一次性退完则让 X 丢失
    // Super。要求在各自物理边界清算，不能依赖新输入或 B 额外发送掩码。
    assert_eq!(app.app.events.keyboard_mods, [held, both, held, CLEAR]);
    assert_eq!(
        app.app.events.key_edges,
        [
            (SUPER, Pressed),
            SHIFT_DOWN,
            SHIFT_UP,
            X_EDGES[0],
            X_EDGES[1],
            (SUPER, Released),
            Y_DOWN,
            Y_UP,
        ]
    );
    assert_eq!(
        app.app.events.keyboard_timeline,
        [
            (1, 0),
            (1, 1),
            (2, 1),
            (2, 2),
            (3, 2),
            (3, 3),
            (4, 3),
            (5, 3),
            (6, 3),
            (6, 4),
            (7, 4),
            (8, 4),
        ]
    );
    // 连接、键图与测试设备由 setup 创建，离开本例时一并回收。
}

#[test]
fn retirement_keeps_its_neutral_behind_an_earlier_foreign_release() {
    // A 已交付 Super 和掩码，B 已交付 X，两台都在同一次抓取中。
    let (mut x, mut app, a) = setup();
    let b = x.virtual_keyboard();
    return_down(&mut x, &mut app, &a, 71);
    let held = *x.panel_events().grab_mods.last().unwrap();
    physical(&mut x, 45, KeyState::Pressed, 72);
    x.pump(&mut app);
    b.key(72, 45, 1);
    x.pump(&mut app);
    let downs = [(SUPER, Pressed), X_EDGES[0]];
    assert_eq!(app.app.events.key_edges, downs);
    assert_eq!(app.app.events.keyboard_mods, [held]);

    // 两次真实释放都已在抓取中。A 的失效不能替仍有效的 B 确认 X，
    // 也不能让 A 的归零义务随资源身份一起丢失。
    physical(&mut x, 45, KeyState::Released, 73);
    physical(&mut x, SUPER, KeyState::Released, 74);
    x.pump(&mut app);
    assert_eq!(x.panel_events().grab_mods.last(), Some(&CLEAR));
    reload(&mut x, &mut app, &a, false);
    assert!(!app.app.events.key_edges.contains(&X_EDGES[1]));
    b.key(73, 45, 0);
    x.pump(&mut app);

    // 唯一一次迟到的合法确认已经到达。无须 A 重新注册、B 重试或下一键。
    assert_eq!(app.app.events.keyboard_mods, [held, CLEAR]);
    assert_eq!(
        app.app.events.key_edges,
        [(SUPER, Pressed), X_EDGES[0], X_EDGES[1], (SUPER, Released)]
    );
    assert_eq!(
        app.app.events.keyboard_timeline,
        [(1, 0), (1, 1), (2, 1), (3, 1), (4, 1), (4, 2)]
    );
    // 新抓取与编辑器均由 setup 创建，离开本例时回收。
}

#[test]
fn retirement_does_not_consume_an_unconfirmed_ordinary_pair() {
    // X 在 Super 释放之前已进入抓取。输入法稍后才选择用另一台设备回送它。
    let (mut x, mut app, a) = setup();
    let b = x.virtual_keyboard();
    return_down(&mut x, &mut app, &a, 71);
    x.key(&mut app);
    physical(&mut x, SUPER, KeyState::Released, 79);
    x.pump(&mut app);
    assert_eq!(x.panel_events().grab_mods.last(), Some(&CLEAR));
    assert_eq!(app.app.events.key_edges, [(SUPER, Pressed)]);

    // 清算不应自己交付 X，也不能像稍后的显式键回包一样退休整个前缀。
    a.destroy();
    x.pump(&mut app);
    assert_eq!(
        app.app.events.key_edges,
        [(SUPER, Pressed), (SUPER, Released)]
    );
    assert_eq!(app.app.events.keyboard_mods.last(), Some(&CLEAR));
    relay(&b);
    x.pump(&mut app);
    let expected = [(SUPER, Pressed), (SUPER, Released), X_EDGES[0], X_EDGES[1]];
    assert_eq!(app.app.events.key_edges, expected);
    relay(&b);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, expected);
}

#[test]
fn retiring_the_mask_sender_does_not_spend_the_live_key_owners_release() {
    // Super 按下归 B，最后一份掩码由 A 发送。仅让 A 失效，B 仍获授权。
    let (mut x, mut app, a) = setup();
    let b = x.virtual_keyboard();
    physical(&mut x, SUPER, KeyState::Pressed, 71);
    x.pump(&mut app);
    let held = *x.panel_events().grab_mods.last().unwrap();
    assert_ne!(held, CLEAR);
    b.key(71, SUPER, 1);
    a.modifiers(held.0, held.1, held.2, held.3);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, [(SUPER, Pressed)]);
    assert_eq!(app.app.events.keyboard_mods, [held]);

    physical(&mut x, SUPER, KeyState::Released, 72);
    x.pump(&mut app);
    assert_eq!(x.panel_events().grab_mods.last(), Some(&CLEAR));
    reload(&mut x, &mut app, &a, false);
    // A 不是按下者。失去掩码发送者不可替 B 释放，也不可清空 B 的归零凭据。
    assert_eq!(app.app.events.key_edges, [(SUPER, Pressed)]);
    b.modifiers(0, 0, 0, 0);
    x.pump(&mut app);
    let paired = [(SUPER, Pressed), (SUPER, Released)];
    assert_eq!(app.app.events.key_edges, paired);
    assert_eq!(app.app.events.keyboard_mods, [held, CLEAR]);
    assert_eq!(
        app.app.events.keyboard_timeline,
        [(1, 0), (1, 1), (2, 1), (2, 2)]
    );

    // 显式松键即使稍后到达也不能重复交付。连接由本例独立回收。
    b.key(72, SUPER, 0);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, paired);
}

#[test]
fn retiring_an_ordinary_release_keeps_the_prior_explicit_super_up_in_sync() {
    // 同一台设备已回送 Super 的按下、掩码，以及 X 的按下。
    let (mut x, mut app, a) = setup();
    return_down(&mut x, &mut app, &a, 71);
    let held = *x.panel_events().grab_mods.last().unwrap();
    physical(&mut x, 45, KeyState::Pressed, 72);
    x.pump(&mut app);
    a.key(72, 45, 1);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, [(SUPER, Pressed), X_EDGES[0]]);

    // Super 的真实松键已通过显式按键回送，只有归零掩码尚未回送。
    // X 不改变掩码，故稍后的退役队列里只剩普通松键。
    physical(&mut x, SUPER, KeyState::Released, 73);
    x.pump(&mut app);
    assert_eq!(x.panel_events().grab_mods.last(), Some(&CLEAR));
    a.key(73, SUPER, 0);
    x.pump(&mut app);
    let earlier = [(SUPER, Pressed), X_EDGES[0], (SUPER, Released)];
    assert_eq!(app.app.events.key_edges, earlier);
    physical(&mut x, 45, KeyState::Released, 74);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, earlier);

    // v4 的回退点。若仅凭有普通松键排队便禁用同步，应用仍带 Super。
    // 销毁之后已无原设备可重报归零，不能依赖下一次输入才清算。
    a.destroy();
    x.pump(&mut app);
    assert_eq!(
        app.app.events.key_edges,
        [(SUPER, Pressed), X_EDGES[0], (SUPER, Released), X_EDGES[1]]
    );
    assert_eq!(app.app.events.keyboard_mods, [held, CLEAR]);
    // 客户端与抓取随夹具退出回收。
}

#[test]
fn explicit_up_resyncs_before_pending_x_and_preserves_a_later_shift() {
    let (mut x, mut app, a) = setup();
    let b = x.virtual_keyboard();
    return_down(&mut x, &mut app, &a, 71);
    let held = *x.panel_events().grab_mods.last().unwrap();
    physical(&mut x, 45, KeyState::Pressed, 72);
    x.pump(&mut app);
    a.key(72, 45, 1);
    x.pump(&mut app);

    // 应用已收到 Super 松键，但设备尚未同步归零掩码。
    physical(&mut x, SUPER, KeyState::Released, 73);
    x.pump(&mut app);
    a.key(73, SUPER, 0);
    x.pump(&mut app);
    physical(&mut x, 45, KeyState::Released, 74);
    physical(&mut x, Y, KeyState::Pressed, 75);
    physical(&mut x, Y, KeyState::Released, 76);
    physical(&mut x, SHIFT, KeyState::Pressed, 77);
    x.pump(&mut app);
    let later = *x.panel_events().grab_mods.last().unwrap();
    assert_ne!(later, held);
    assert_ne!(later, CLEAR);
    b.key(75, Y, 1);
    b.key(76, Y, 0);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges.len(), 3);

    // A 退出时，X 的松键和 B 的 Y 都在两份掩码之间。不能提前送出后来的 Shift。
    a.destroy();
    x.pump(&mut app);
    assert_eq!(app.app.events.keyboard_mods, [held, CLEAR]);
    assert_eq!(
        app.app.events.keyboard_timeline,
        [
            (1, 0),
            (1, 1),
            (2, 1),
            (3, 1),
            (3, 2),
            (4, 2),
            (5, 2),
            (6, 2)
        ]
    );
    assert_eq!(&app.app.events.key_edges[3..], &[X_EDGES[1], Y_DOWN, Y_UP]);

    // 新一轮真实按下及对应掩码仍可回送。夹具在当前作用域回收。
    b.key(77, SHIFT, 1);
    b.modifiers(later.0, later.1, later.2, later.3);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges.last(), Some(&SHIFT_DOWN));
    assert_eq!(app.app.events.keyboard_mods, [held, CLEAR, later]);
}

#[test]
fn a_consumed_modifier_cycle_is_not_an_explicit_returned_release() {
    // A 只确认抓取最初的中性掩码，没有向应用回送过 Shift 或 Super。
    let (mut x, mut app, a) = setup();
    let b = x.virtual_keyboard();
    a.modifiers(0, 0, 0, 0);
    x.pump(&mut app);
    assert_eq!(app.app.events.keyboard_mods, [CLEAR]);

    // 输入法消费三个修饰边沿。只回送 X 时，先前未回送的边沿会退出按键历史。
    physical(&mut x, SHIFT, KeyState::Pressed, 71);
    physical(&mut x, SUPER, KeyState::Pressed, 72);
    physical(&mut x, SUPER, KeyState::Released, 73);
    physical(&mut x, 45, KeyState::Pressed, 74);
    x.pump(&mut app);
    let shift_only = *x.panel_events().grab_mods.last().unwrap();
    assert_ne!(shift_only, CLEAR);
    a.key(74, 45, 1);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, [X_EDGES[0]]);
    assert_eq!(app.app.events.keyboard_mods, [CLEAR]);

    // 两个真实修饰键现在都已松开。B 的 Y 必须等 A 的 X 结清。
    physical(&mut x, SHIFT, KeyState::Released, 75);
    physical(&mut x, 45, KeyState::Released, 76);
    physical(&mut x, Y, KeyState::Pressed, 77);
    physical(&mut x, Y, KeyState::Released, 78);
    x.pump(&mut app);
    assert_eq!(x.panel_events().grab_mods.last(), Some(&CLEAR));
    b.key(77, Y, 1);
    b.key(78, Y, 0);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, [X_EDGES[0]]);

    // Red。Super 松键离开队列不代表应用收过它。不能把当时仍按住的
    // Shift 引入后来的 X 松开及 Y 整对。新连接和抓取由夹具回收。
    a.destroy();
    x.pump(&mut app);
    assert_eq!(
        app.app.events.key_edges,
        [X_EDGES[0], X_EDGES[1], Y_DOWN, Y_UP]
    );
    assert_eq!(app.app.events.keyboard_mods, [CLEAR]);
}
