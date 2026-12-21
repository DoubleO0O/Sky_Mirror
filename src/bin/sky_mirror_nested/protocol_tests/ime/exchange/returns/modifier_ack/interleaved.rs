//! 两台虚拟键盘共享同一抓取时，核对交错回送的顺序、归属和撤销。
use super::*;

#[test]
fn owner_neutral_survives_another_devices_earlier_x_release() {
    // 准备两个同属专线且键图一致的设备。Super 的按下与掩码均交给 A，X 归 B。
    let (mut x, mut app, owner) = setup();
    let other = x.virtual_keyboard();
    return_down(&mut x, &mut app, &owner, 111);
    physical(&mut x, 45, KeyState::Pressed, 112);
    x.pump(&mut app);
    other.key(112, 45, 1);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, [(SUPER, Pressed), X_EDGES[0]]);

    // 抓取先收到 X 松开，再收到 Super 松开。A 只确认一次中性掩码，B 稍后回送 X。
    physical(&mut x, 45, KeyState::Released, 113);
    physical(&mut x, SUPER, KeyState::Released, 114);
    x.pump(&mut app);
    assert_eq!(x.panel_events().grab_mods.last(), Some(&(0, 0, 0, 0)));
    owner.modifiers(0, 0, 0, 0);
    x.pump(&mut app);
    other.key(113, 45, 0);
    x.pump(&mut app);

    // 两份回包都已到达。不应要求 A 重报，也不应等待下一键或设备销毁来补发。
    let expected = [(SUPER, Pressed), X_EDGES[0], X_EDGES[1], (SUPER, Released)];
    assert_eq!(app.app.events.key_edges, expected);
    assert_eq!(app.app.events.keyboard_mods.last(), Some(&(0, 0, 0, 0)));
    assert_eq!(
        app.app.events.keyboard_timeline,
        [(1, 0), (1, 1), (2, 1), (3, 1), (4, 1), (4, 2)]
    );

    // 此后即使显式回送同一物理释放，也不能再交付第二次。夹具随作用域清理。
    owner.key(114, SUPER, 0);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, expected);
}
#[test]
fn orphan_up_that_releases_x_must_retry_the_earlier_super_ack() {
    // 准备。A 已交付 Super 和掩码，B 已交付 X。夹具在作用域结束时清理连接。
    let (mut x, mut app, a) = setup();
    let b = x.virtual_keyboard();
    return_down(&mut x, &mut app, &a, 131);
    physical(&mut x, 45, KeyState::Pressed, 132);
    x.pump(&mut app);
    b.key(132, 45, 1);
    x.pump(&mut app);
    let downs = [(SUPER, Pressed), X_EDGES[0]];
    assert_eq!(app.app.events.key_edges, downs);

    // A 的归零确认不能替 B 松开 X。B 消费了 Y 的按下，只回送 Y 的释放。
    physical(&mut x, 45, KeyState::Released, 133);
    physical(&mut x, Y, KeyState::Pressed, 134);
    physical(&mut x, Y, KeyState::Released, 135);
    physical(&mut x, SUPER, KeyState::Released, 136);
    x.pump(&mut app);
    assert_eq!(x.panel_events().grab_mods.last(), Some(&(0, 0, 0, 0)));
    a.modifiers(0, 0, 0, 0);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, downs);
    assert_eq!(app.app.events.keyboard_mods.len(), 1);

    // 该回包会先补发 X 的释放，再拒绝孤立的 Y 释放。此时等待条件已经解除。
    b.key(135, Y, 0);
    x.pump(&mut app);
    let expected = [(SUPER, Pressed), X_EDGES[0], X_EDGES[1], (SUPER, Released)];
    assert_eq!(app.app.events.key_edges, expected);
    assert_eq!(app.app.events.keyboard_mods.last(), Some(&(0, 0, 0, 0)));
    assert_eq!(
        app.app.events.keyboard_timeline,
        [(1, 0), (1, 1), (2, 1), (3, 1), (4, 1), (4, 2)]
    );
}

#[test]
fn dropping_the_last_mask_sender_preserves_another_keyboards_confirmation() {
    let (mut x, mut app, a) = setup();
    let b = x.virtual_keyboard();
    // A 回送修饰键，B 回送此时的掩码和普通键。两者在同一编辑器内。
    physical(&mut x, SUPER, KeyState::Pressed, 141);
    x.pump(&mut app);
    let held = *x.panel_events().grab_mods.last().unwrap();
    a.key(141, SUPER, 1);
    b.modifiers(held.0, held.1, held.2, held.3);
    physical(&mut x, 45, KeyState::Pressed, 142);
    x.pump(&mut app);
    b.key(142, 45, 1);
    x.pump(&mut app);
    let downs = [(SUPER, Pressed), X_EDGES[0]];
    assert_eq!(app.app.events.key_edges, downs);
    assert_eq!(app.app.events.keyboard_mods, [held]);
    physical(&mut x, 45, KeyState::Released, 143);
    physical(&mut x, SUPER, KeyState::Released, 144);
    x.pump(&mut app);
    a.modifiers(0, 0, 0, 0);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, downs);

    // 销毁只结清 B 的按键。之后必须先重试 A 已确认的释放，再同步最终掩码。
    b.destroy();
    x.pump(&mut app);
    let expected = [(SUPER, Pressed), X_EDGES[0], X_EDGES[1], (SUPER, Released)];
    assert_eq!(app.app.events.key_edges, expected);
    assert_eq!(app.app.events.keyboard_mods, [held, (0, 0, 0, 0)]);
    assert_eq!(
        app.app.events.keyboard_timeline,
        [(1, 0), (1, 1), (2, 1), (3, 1), (4, 1), (4, 2)]
    );
    a.key(144, SUPER, 0);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, expected);
}

#[test]
fn cross_device_later_release_waits_for_earlier_owner_once() {
    // 准备。两个合法设备分别回送 X、Y 的按下，应用必须已经收到两个边沿。
    let (mut x, mut app, a) = setup();
    let b = x.virtual_keyboard();
    returned_press(&mut x, &mut app, &a, false);
    physical(&mut x, Y, KeyState::Pressed, 78);
    x.pump(&mut app);
    b.key(78, Y, 1);
    x.pump(&mut app);
    let downs = [X_EDGES[0], Y_DOWN];
    assert_eq!(app.app.events.key_edges, downs);

    // 设备 B 先回送自己的释放。不能越过 A，也不能要求 B 重发一次。
    physical(&mut x, 45, KeyState::Released, 79);
    physical(&mut x, Y, KeyState::Released, 80);
    x.pump(&mut app);
    assert_eq!(&x.panel_events().grab[2..], &[(79, 45, 0), (80, Y, 0)]);
    b.key(80, Y, 0);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, downs);
    a.key(79, 45, 0);
    x.pump(&mut app);
    let expected = [X_EDGES[0], Y_DOWN, X_EDGES[1], Y_UP];
    assert_eq!(app.app.events.key_edges, expected, "不得遗留 Y 的按下");

    // 迟到的重复释放没有第二次交付权。夹具退出时回收两台设备。
    b.key(80, Y, 0);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, expected);
}

#[test]
fn cross_device_waiting_pair_retains_both_verified_edges() {
    let (mut x, mut app, a) = setup();
    let b = x.virtual_keyboard();
    returned_press(&mut x, &mut app, &a, true);
    physical(&mut x, Y, KeyState::Pressed, 79);
    physical(&mut x, Y, KeyState::Released, 80);
    x.pump(&mut app);
    assert_eq!(&x.panel_events().grab[2..], &[(79, Y, 1), (80, Y, 0)]);

    // 两条回包均有真实抓取依据。先等待 X 的所有者，随后一次结清 Y 的整对。
    b.key(79, Y, 1);
    b.key(80, Y, 0);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, [X_EDGES[0]]);
    a.key(78, 45, 0);
    x.pump(&mut app);
    assert_eq!(
        app.app.events.key_edges,
        [X_EDGES[0], X_EDGES[1], Y_DOWN, Y_UP]
    );
}

#[test]
fn cross_device_foreign_or_unobserved_edges_cannot_resume_after_unblock() {
    let (mut x, mut app, a) = setup();
    let b = x.virtual_keyboard();
    returned_press(&mut x, &mut app, &a, true);
    // 正控。B 不能冒领 A 的释放，也不能提前预约尚未发生的 Y。
    b.key(78, 45, 0);
    b.key(79, Y, 1);
    b.key(80, Y, 0);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, [X_EDGES[0]]);
    physical(&mut x, Y, KeyState::Pressed, 79);
    physical(&mut x, Y, KeyState::Released, 80);
    x.pump(&mut app);
    a.key(78, 45, 0);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, X_EDGES);
    // 已经到达的物理按放仍须由服务明确回送，不能由先前被拒绝的请求代替。
    b.key(79, Y, 1);
    b.key(80, Y, 0);
    x.pump(&mut app);
    assert_eq!(
        app.app.events.key_edges,
        [X_EDGES[0], X_EDGES[1], Y_DOWN, Y_UP]
    );
}

#[test]
fn cross_device_destroy_cancels_only_the_waiting_devices_requests() {
    let (mut x, mut app, a) = setup();
    let b = x.virtual_keyboard();
    returned_press(&mut x, &mut app, &a, true);
    physical(&mut x, Y, KeyState::Pressed, 79);
    physical(&mut x, Y, KeyState::Released, 80);
    x.pump(&mut app);
    b.key(79, Y, 1);
    b.key(80, Y, 0);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, [X_EDGES[0]]);

    // B 退出时没有任何已交付的按下，不能让失效的设备随后向应用补送整对。
    b.destroy();
    x.pump(&mut app);
    a.key(78, 45, 0);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, X_EDGES);
}

#[test]
fn neutral_precedes_the_already_returned_next_pair() {
    // 两个合法设备分别持有 Super 和 X。先让应用看到两个按下及修饰掩码。
    let (mut x, mut app, a) = setup();
    let b = x.virtual_keyboard();
    return_down(&mut x, &mut app, &a, 111);
    let held = *x.panel_events().grab_mods.last().unwrap();
    physical(&mut x, 45, KeyState::Pressed, 112);
    x.pump(&mut app);
    b.key(112, 45, 1);
    x.pump(&mut app);
    let downs = [(SUPER, Pressed), X_EDGES[0]];
    assert_eq!(app.app.events.key_edges, downs);
    assert_eq!(app.app.events.keyboard_mods, [held]);

    // A 已确认 Super 归零，但不能替 B 归还 X。其后普通 Y 的按放也已确认。
    physical(&mut x, 45, KeyState::Released, 113);
    physical(&mut x, SUPER, KeyState::Released, 114);
    x.pump(&mut app);
    assert_eq!(x.panel_events().grab_mods.last(), Some(&(0, 0, 0, 0)));
    a.modifiers(0, 0, 0, 0);
    x.pump(&mut app);
    physical(&mut x, Y, KeyState::Pressed, 115);
    physical(&mut x, Y, KeyState::Released, 116);
    x.pump(&mut app);
    assert_eq!(
        &x.panel_events().grab[2..],
        &[(113, 45, 0), (114, SUPER, 0), (115, Y, 1), (116, Y, 0)]
    );
    a.key(115, Y, 1);
    a.key(116, Y, 0);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, downs);
    assert_eq!(app.app.events.keyboard_mods, [held]);

    // Red 时六个边沿虽然收齐，Y 却仍带着 Super。必须逐事件确认归零的位置。
    b.key(113, 45, 0);
    x.pump(&mut app);
    assert_eq!(
        app.app.events.key_edges,
        [
            (SUPER, Pressed),
            X_EDGES[0],
            X_EDGES[1],
            (SUPER, Released),
            Y_DOWN,
            Y_UP
        ]
    );
    assert_eq!(app.app.events.keyboard_mods, [held, (0, 0, 0, 0)]);
    assert_eq!(
        app.app.events.keyboard_timeline,
        [
            (1, 0),
            (1, 1),
            (2, 1),
            (3, 1),
            (4, 1),
            (4, 2),
            (5, 2),
            (6, 2)
        ]
    );
    // 两个设备和连接均由本用例的独立夹具回收。
}

#[test]
fn later_owner_return_unblocks_the_waiting_device_first() {
    const Z: u32 = 44;
    let (mut x, mut app, a) = setup();
    let b = x.virtual_keyboard();
    // 原应用已收到 X 按下，输入法略过 X 的显式释放。B 只能等待 A 确认。
    returned_press(&mut x, &mut app, &a, true);
    physical(&mut x, Y, KeyState::Pressed, 79);
    physical(&mut x, Y, KeyState::Released, 80);
    x.pump(&mut app);
    b.key(79, Y, 1);
    b.key(80, Y, 0);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, [X_EDGES[0]]);

    // A 再回送一对真实按键。它只可配平自己的旧释放，不能跳到 B 的 Y 之前。
    physical(&mut x, Z, KeyState::Pressed, 81);
    physical(&mut x, Z, KeyState::Released, 82);
    x.pump(&mut app);
    assert_eq!(
        &x.panel_events().grab[1..],
        &[(78, 45, 0), (79, Y, 1), (80, Y, 0), (81, Z, 1), (82, Z, 0)]
    );
    a.key(81, Z, 1);
    a.key(82, Z, 0);
    x.pump(&mut app);
    let expected = [
        X_EDGES[0],
        X_EDGES[1],
        Y_DOWN,
        Y_UP,
        (Z, Pressed),
        (Z, Released),
    ];
    // Red 时最早的 Y 一直等待，连后面的 A 也无法推进。
    assert_eq!(app.app.events.key_edges, expected);

    // 迟到的 X 释放不能重复交付。设备和客户端随夹具一起退出。
    a.key(78, 45, 0);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, expected);
}

// A 的 X 还没有松开。B 按顺序退回 Super 和两次掩码，但省略显式松键。
// 无论初始零掩码是否回送过，都不能把本轮归零退休到上一次状态上。
fn pending_super_cycle(ack_initial: bool, wrong_device_first: bool) {
    let (mut x, mut app, a) = setup();
    let b = x.virtual_keyboard();
    if ack_initial {
        a.modifiers(0, 0, 0, 0);
        x.pump(&mut app);
        assert_eq!(app.app.events.keyboard_mods, [(0, 0, 0, 0)]);
        app.app.events.keyboard_mods.clear();
        app.app.events.keyboard_timeline.clear();
    }
    returned_press(&mut x, &mut app, &a, true);
    physical(&mut x, SUPER, KeyState::Pressed, 79);
    x.pump(&mut app);
    let held = *x.panel_events().grab_mods.last().unwrap();
    assert_ne!(held.0, 0);
    b.key(79, SUPER, 1);
    b.modifiers(held.0, held.1, held.2, held.3);
    x.pump(&mut app);
    physical(&mut x, SUPER, KeyState::Released, 80);
    x.pump(&mut app);
    assert_eq!(x.panel_events().grab_mods.last(), Some(&(0, 0, 0, 0)));
    if wrong_device_first {
        a.modifiers(0, 0, 0, 0);
    } else {
        b.modifiers(0, 0, 0, 0);
    }
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, [X_EDGES[0]]);
    assert!(app.app.events.keyboard_mods.is_empty());
    a.key(78, 45, 0);
    x.pump(&mut app);
    if wrong_device_first {
        // A 只拥有 X 和初始掩码，不得替 B 确认 Super 的释放。
        assert_eq!(
            app.app.events.key_edges,
            [X_EDGES[0], X_EDGES[1], (SUPER, Pressed)]
        );
        assert_eq!(app.app.events.keyboard_mods, [held]);
        b.modifiers(0, 0, 0, 0);
        x.pump(&mut app);
    }
    // Red 时末尾只有 Super 按下及其掩码，后面没有任何键可再唤醒它。
    assert_eq!(
        app.app.events.key_edges,
        [X_EDGES[0], X_EDGES[1], (SUPER, Pressed), (SUPER, Released)]
    );
    assert_eq!(app.app.events.keyboard_mods, [held, (0, 0, 0, 0)]);
    assert_eq!(
        app.app.events.keyboard_timeline,
        [(1, 0), (2, 0), (3, 0), (3, 1), (4, 1), (4, 2)]
    );
    // 迟到的显式松键不得再交付一次。两台设备随夹具回收。
    b.key(80, SUPER, 0);
    x.pump(&mut app);
    assert_eq!(app.app.events.keyboard_timeline.len(), 6);
}

#[test]
fn ordered_cycle_skips_initial_zero_before_an_already_confirmed_mask() {
    pending_super_cycle(false, false);
}

#[test]
fn ordered_cycle_recognizes_the_pending_press_owner() {
    pending_super_cycle(true, false);
}

#[test]
fn ordered_cycle_rejects_the_previous_mask_owner() {
    pending_super_cycle(true, true);
}

#[test]
fn ordered_mask_waits_for_its_confirmed_press() {
    let (mut x, mut app, a) = setup();
    let b = x.virtual_keyboard();
    returned_press(&mut x, &mut app, &a, true);
    // 请求到达顺序和物理顺序不同。B 的按下已确认，但还在等 A 的旧释放。
    physical(&mut x, SUPER, KeyState::Pressed, 79);
    x.pump(&mut app);
    let held = *x.panel_events().grab_mods.last().unwrap();
    assert_ne!(held.0, 0);
    b.key(79, SUPER, 1);
    b.modifiers(held.0, held.1, held.2, held.3);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, [X_EDGES[0]]);
    assert!(
        app.app.events.keyboard_mods.is_empty(),
        "不得先把 Super 掩码套给 X"
    );
    a.key(78, 45, 0);
    x.pump(&mut app);
    assert_eq!(
        app.app.events.key_edges,
        [X_EDGES[0], X_EDGES[1], (SUPER, Pressed)]
    );
    assert_eq!(
        app.app.events.keyboard_timeline,
        [(1, 0), (2, 0), (3, 0), (3, 1)]
    );
    // 收尾同样经过真实的物理释放与掩码回送。每个用例独立回收设备。
    physical(&mut x, SUPER, KeyState::Released, 80);
    x.pump(&mut app);
    b.modifiers(0, 0, 0, 0);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges.last(), Some(&(SUPER, Released)));
    assert_eq!(app.app.events.keyboard_mods, [held, (0, 0, 0, 0)]);
}

#[test]
fn ordered_mask_only_update_does_not_wait_for_a_consumed_press() {
    // 正控。输入法可以只回送掩码，物理按下本身并不强制要求回包。
    let (mut x, mut app, a) = setup();
    physical(&mut x, SUPER, KeyState::Pressed, 79);
    x.pump(&mut app);
    let held = *x.panel_events().grab_mods.last().unwrap();
    a.modifiers(held.0, held.1, held.2, held.3);
    x.pump(&mut app);
    physical(&mut x, SUPER, KeyState::Released, 80);
    x.pump(&mut app);
    a.modifiers(0, 0, 0, 0);
    x.pump(&mut app);
    assert_eq!(app.app.events.keyboard_mods, [held, (0, 0, 0, 0)]);
    assert!(app.app.events.key_edges.is_empty());
}

#[test]
fn ordered_edges_same_millisecond_distinguish_two_press_owners() {
    let (mut x, mut app, a) = setup();
    let b = x.virtual_keyboard();
    returned_press(&mut x, &mut app, &a, true);
    // 首轮释放和次轮整对同毫秒，B 已确认次轮按下。只有同一轮的释放可配对。
    physical(&mut x, 45, KeyState::Pressed, 78);
    physical(&mut x, 45, KeyState::Released, 78);
    x.pump(&mut app);
    assert_eq!(
        &x.panel_events().grab[1..],
        &[(78, 45, 0), (78, 45, 1), (78, 45, 0)]
    );
    b.key(78, 45, 1);
    b.key(78, 45, 0);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, [X_EDGES[0]]);
    a.key(78, 45, 0);
    x.pump(&mut app);
    let expected = [X_EDGES[0], X_EDGES[1], X_EDGES[0], X_EDGES[1]];
    assert_eq!(app.app.events.key_edges, expected);
    b.key(78, 45, 0);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, expected);
}

#[test]
fn ordered_edges_same_time_cannot_assign_an_unclaimed_second_press() {
    let (mut x, mut app, a) = setup();
    let b = x.virtual_keyboard();
    returned_press(&mut x, &mut app, &a, true);
    physical(&mut x, 45, KeyState::Pressed, 78);
    physical(&mut x, 45, KeyState::Released, 78);
    x.pump(&mut app);
    // B 没有回送第二轮按下，不能凭一次含糊的释放替它提前订下回送权。
    b.key(78, 45, 0);
    a.key(78, 45, 0);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, X_EDGES);
    b.key(78, 45, 1);
    x.pump(&mut app);
    assert_eq!(
        app.app.events.key_edges,
        [X_EDGES[0], X_EDGES[1], X_EDGES[0]]
    );
    b.key(78, 45, 0);
    x.pump(&mut app);
    assert_eq!(
        app.app.events.key_edges,
        [X_EDGES[0], X_EDGES[1], X_EDGES[0], X_EDGES[1]]
    );
}
