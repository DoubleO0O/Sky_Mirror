use super::*;
mod interleaved;
mod keymap_loss;
use wl_keyboard::KeyState::{Pressed, Released};

const SUPER: u32 = 125;
const SPACE: u32 = 57;

/// 每次独立创建协议连接。保留服务已收到的初始掩码，只重置应用侧计数。
fn setup() -> (Exchange, Editor, ZwpVirtualKeyboardV1) {
    let mut x = Exchange::new();
    let vk = x.virtual_keyboard();
    let mut app = x.editor();
    x.activate(&mut app);
    assert_eq!(x.panel_events().grab_mods.last(), Some(&(0, 0, 0, 0)));
    app.app.events.keyboard_mods.clear();
    app.app.events.keyboard_timeline.clear();
    (x, app, vk)
}

fn return_down(x: &mut Exchange, app: &mut Editor, vk: &ZwpVirtualKeyboardV1, at: u32) {
    physical(x, SUPER, KeyState::Pressed, at);
    x.pump(app);
    let held = *x.panel_events().grab_mods.last().unwrap();
    assert_ne!(held.0, 0);
    vk.key(at, SUPER, 1);
    vk.modifiers(held.0, held.1, held.2, held.3);
    x.pump(app);
    assert_eq!(app.app.events.key_edges.last(), Some(&(SUPER, Pressed)));
    assert_eq!(app.app.events.keyboard_mods.last(), Some(&held));
}

#[test]
fn consumed_space_releases_super_before_neutral_without_another_key() {
    let (mut x, mut app, vk) = setup();
    return_down(&mut x, &mut app, &vk, 61);
    physical(&mut x, SPACE, KeyState::Pressed, 62);
    physical(&mut x, SPACE, KeyState::Released, 63);
    physical(&mut x, SUPER, KeyState::Released, 64);
    x.pump(&mut app);
    assert_eq!(
        x.panel_events().grab,
        [
            (61, SUPER, 1),
            (62, SPACE, 1),
            (63, SPACE, 0),
            (64, SUPER, 0)
        ]
    );
    assert_eq!(x.panel_events().grab_mods.last(), Some(&(0, 0, 0, 0)));
    assert_eq!(app.app.events.key_edges, [(SUPER, Pressed)]);

    // 只回送修饰状态。旧实现会一直欠着 Super 的释放，直到下一次按键回包。
    vk.modifiers(0, 0, 0, 0);
    x.pump(&mut app);
    let paired = [(SUPER, Pressed), (SUPER, Released)];
    assert_eq!(app.app.events.key_edges, paired);
    assert_eq!(
        app.app.events.keyboard_timeline,
        [(1, 0), (1, 1), (2, 1), (2, 2)]
    );

    // 迟来的相同释放和重复状态都没有第二张交付凭据。
    vk.key(64, SUPER, 0);
    vk.modifiers(0, 0, 0, 0);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, paired);
    assert_eq!(app.app.events.keyboard_mods.len(), 2);
}

#[test]
fn late_ordinary_pair_still_has_its_original_return_rights() {
    let (mut x, mut app, vk) = setup();
    return_down(&mut x, &mut app, &vk, 61);
    x.key(&mut app);
    physical(&mut x, SUPER, KeyState::Released, 79);
    x.pump(&mut app);
    vk.modifiers(0, 0, 0, 0);
    x.pump(&mut app);
    // 修饰状态不能代替键盘回包确认整个前缀。普通键迟到时仍需整对交付。
    relay(&vk);
    x.pump(&mut app);
    assert_eq!(
        app.app.events.key_edges,
        [(SUPER, Pressed), (SUPER, Released), X_EDGES[0], X_EDGES[1]]
    );
}

#[test]
fn initial_zero_is_not_a_release_or_a_license_to_inject_it() {
    let (mut x, mut app, vk) = setup();
    physical(&mut x, SUPER, KeyState::Pressed, 71);
    x.pump(&mut app);
    vk.key(71, SUPER, 1);
    vk.modifiers(0, 0, 0, 0);
    vk.key(72, SUPER, 0);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, [(SUPER, Pressed)]);
    physical(&mut x, SUPER, KeyState::Released, 72);
    x.pump(&mut app);
    vk.key(72, SUPER, 0);
    x.pump(&mut app);
    assert_eq!(
        app.app.events.key_edges,
        [(SUPER, Pressed), (SUPER, Released)]
    );
}

#[test]
fn stale_ack_cannot_release_a_second_press_in_the_same_millisecond() {
    let (mut x, mut app, vk) = setup();
    return_down(&mut x, &mut app, &vk, 90);
    physical(&mut x, SUPER, KeyState::Released, 90);
    x.pump(&mut app);
    vk.key(90, SUPER, 0);
    x.pump(&mut app);
    // 上一轮释放已交付，但上一轮的零掩码还在途中。两次的时间和键码完全相同。
    physical(&mut x, SUPER, KeyState::Pressed, 90);
    physical(&mut x, SUPER, KeyState::Released, 90);
    x.pump(&mut app);
    vk.key(90, SUPER, 1);
    vk.modifiers(0, 0, 0, 0);
    x.pump(&mut app);
    assert_eq!(
        app.app.events.key_edges,
        [(SUPER, Pressed), (SUPER, Released), (SUPER, Pressed)]
    );
    vk.key(90, SUPER, 0);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges.last(), Some(&(SUPER, Released)));
    assert_eq!(app.app.events.key_edges.len(), 4);
}

#[test]
fn another_virtual_device_cannot_balance_the_original_owners_press() {
    let (mut x, mut app, vk) = setup();
    let other = x.virtual_keyboard();
    return_down(&mut x, &mut app, &vk, 85);
    physical(&mut x, SUPER, KeyState::Released, 86);
    x.pump(&mut app);
    other.modifiers(0, 0, 0, 0);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, [(SUPER, Pressed)]);
    vk.key(86, SUPER, 0);
    x.pump(&mut app);
    assert_eq!(
        app.app.events.key_edges,
        [(SUPER, Pressed), (SUPER, Released)]
    );
}

#[test]
fn leaving_the_editor_revokes_the_ack_and_the_explicit_release() {
    let (mut x, mut first, vk) = setup();
    return_down(&mut x, &mut first, &vk, 87);
    physical(&mut x, SUPER, KeyState::Released, 88);
    x.pump(&mut first);
    let mut next = x.editor();
    x.pump(&mut first);
    assert!(first.app.events.enter_serial.is_none());
    x.activate(&mut next);
    vk.modifiers(0, 0, 0, 0);
    vk.key(88, SUPER, 0);
    x.pump(&mut next);
    x.pump(&mut first);
    assert!(next.app.events.key_edges.is_empty());
    assert_eq!(first.app.events.key_edges, [(SUPER, Pressed)]);
}

#[test]
fn foreign_neutral_does_not_steal_the_owners_only_ack() {
    // 两个设备持有同一可信客户端和相同键图，仍只有原先交付按下的资源能结清它。
    let (mut x, mut app, owner) = setup();
    let other = x.virtual_keyboard();
    return_down(&mut x, &mut app, &owner, 85);
    let held = *app.app.events.keyboard_mods.last().unwrap();
    physical(&mut x, SUPER, KeyState::Released, 86);
    x.pump(&mut app);
    other.modifiers(0, 0, 0, 0);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, [(SUPER, Pressed)]);
    let intermediate = app.app.events.keyboard_mods.clone();
    // 这里故意没有 owner.key(up)。只向另一个资源拒发按键却取走凭据仍会卡键。
    owner.modifiers(0, 0, 0, 0);
    x.pump(&mut app);
    let pair = [(SUPER, Pressed), (SUPER, Released)];
    assert_eq!(
        app.app.events.key_edges, pair,
        "非 owner 不能耗尽真实释放的确认"
    );
    assert_eq!(intermediate, [held], "不能先给应用提前归零");
    assert_eq!(app.app.events.keyboard_mods, [held, (0, 0, 0, 0)]);
    other.destroy();
    owner.key(86, SUPER, 0);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, pair);
}

#[test]
fn left_and_right_super_share_a_bit_but_owe_two_releases() {
    const RIGHT: u32 = 126;
    for (first, last) in [(SUPER, RIGHT), (RIGHT, SUPER)] {
        let (mut x, mut app, vk) = setup();
        return_down(&mut x, &mut app, &vk, 91);
        let held = *x.panel_events().grab_mods.last().unwrap();
        physical(&mut x, RIGHT, KeyState::Pressed, 92);
        x.pump(&mut app);
        vk.key(92, RIGHT, 1);
        x.pump(&mut app);
        assert_eq!(
            app.app.events.key_edges,
            [(SUPER, Pressed), (RIGHT, Pressed)]
        );
        physical(&mut x, first, KeyState::Released, 93);
        x.pump(&mut app);
        assert_eq!(x.panel_events().grab_mods.last(), Some(&held));
        physical(&mut x, last, KeyState::Released, 94);
        x.pump(&mut app);
        assert_eq!(x.panel_events().grab_mods.last(), Some(&(0, 0, 0, 0)));
        // 真实抓取只有最后一次释放令掩码归零。两次独立按下都曾交付，均需配平。
        vk.modifiers(0, 0, 0, 0);
        x.pump(&mut app);
        let expected = [
            (SUPER, Pressed),
            (RIGHT, Pressed),
            (first, Released),
            (last, Released),
        ];
        assert_eq!(app.app.events.key_edges, expected, "先释放键码 {first}");
        assert_eq!(
            app.app.events.keyboard_timeline,
            [(1, 0), (1, 1), (2, 1), (3, 1), (4, 1), (4, 2)]
        );
        vk.key(93, first, 0);
        vk.key(94, last, 0);
        x.pump(&mut app);
        assert_eq!(app.app.events.key_edges, expected, "不能重复释放");
    }
}

#[test]
fn earlier_delivered_key_release_cannot_strand_super() {
    let (mut x, mut app, vk) = setup();
    return_down(&mut x, &mut app, &vk, 101);
    physical(&mut x, 45, KeyState::Pressed, 102);
    x.pump(&mut app);
    vk.key(102, 45, 1);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, [(SUPER, Pressed), X_EDGES[0]]);
    physical(&mut x, 45, KeyState::Released, 103);
    physical(&mut x, SUPER, KeyState::Released, 104);
    x.pump(&mut app);
    // 较早的 X 已经交给应用。零掩码不得使 Super 的真实释放丢失，也不能越过 X。
    vk.modifiers(0, 0, 0, 0);
    x.pump(&mut app);
    vk.key(103, 45, 0);
    x.pump(&mut app);
    let expected = [(SUPER, Pressed), X_EDGES[0], X_EDGES[1], (SUPER, Released)];
    assert_eq!(app.app.events.key_edges, expected);
    assert_eq!(
        app.app.events.keyboard_timeline,
        [(1, 0), (1, 1), (2, 1), (3, 1), (4, 1), (4, 2)]
    );
    vk.key(104, SUPER, 0);
    vk.modifiers(0, 0, 0, 0);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, expected);
    assert_eq!(app.app.events.keyboard_mods.len(), 2);
}

#[test]
fn full_modifier_history_cannot_strand_an_earlier_delivered_super() {
    const SHIFT: u32 = 42;
    // 准备：应用实收 Super 按下及非零掩码，初始掩码已经退休。
    let (mut x, mut app, vk) = setup();
    return_down(&mut x, &mut app, &vk, 61);
    let held = *app.app.events.keyboard_mods.last().unwrap();
    physical(&mut x, SUPER, KeyState::Released, 62);

    // 执行：输入法消费 2048 对 Shift，不回送任何一对。两个历史各收到
    // 4097 条记录。按键队列保护 Super 松开，掩码队列的原始实现会逐出它。
    for i in 0..2048 {
        physical(&mut x, SHIFT, KeyState::Pressed, 100 + 2 * i);
        physical(&mut x, SHIFT, KeyState::Released, 101 + 2 * i);
        if i % 32 == 31 {
            x.pump(&mut app);
        }
    }
    // 第 4098 个物理边沿只增加按键历史，恰好逐出首对 Shift 的松开。
    // 最老的零掩码仍指向这次松开。只回送一次当前的中性掩码。
    physical(&mut x, Y, KeyState::Pressed, 4200);
    x.pump(&mut app);
    assert_eq!(x.panel_events().grab.len(), 4099);
    assert_eq!(x.panel_events().grab_mods.last(), Some(&(0, 0, 0, 0)));
    assert_eq!(app.app.events.key_edges, [(SUPER, Pressed)]);
    vk.modifiers(0, 0, 0, 0);
    x.pump(&mut app);
    let after_ack = app.app.events.key_edges.clone();
    let timeline = app.app.events.keyboard_timeline.clone();

    // 清理：物理 Y 松开和迟到的显式 Super 松开均不得改变首次确认的结果。
    physical(&mut x, Y, KeyState::Released, 4201);
    vk.key(62, SUPER, 0);
    x.pump(&mut app);
    // Red：只收到中性掩码而缺 Super 松开。Green：先结清按下，随后归零且不重复。
    let pair = [(SUPER, Pressed), (SUPER, Released)];
    assert_eq!(after_ack, pair);
    assert_eq!(timeline, [(1, 0), (1, 1), (2, 1), (2, 2)]);
    assert_eq!(app.app.events.key_edges, pair);
    assert_eq!(app.app.events.keyboard_mods, [held, (0, 0, 0, 0)]);
}

#[test]
fn same_owner_modifiers_accept_partial_and_coalesced_releases() {
    // 准备单设备对照。两种修饰键、两种松开顺序分别覆盖逐笔回送和仅回最终掩码。
    for extra in [42u32, 29] {
        for (first, last) in [(SUPER, extra), (extra, SUPER)] {
            for coalesced in [false, true] {
                let (mut x, mut app, vk) = setup();
                return_down(&mut x, &mut app, &vk, 121);
                let held = *x.panel_events().grab_mods.last().unwrap();
                physical(&mut x, extra, KeyState::Pressed, 122);
                x.pump(&mut app);
                let both = *x.panel_events().grab_mods.last().unwrap();
                assert_ne!(both.0 & !held.0, 0);
                vk.key(122, extra, 1);
                vk.modifiers(both.0, both.1, both.2, both.3);
                x.pump(&mut app);
                let downs = [(SUPER, Pressed), (extra, Pressed)];
                assert_eq!(app.app.events.key_edges, downs);
                assert_eq!(app.app.events.keyboard_mods, [held, both]);

                // 只以原抓取的真实掩码确认。逐笔确认时不应提前松开尚按住的键。
                physical(&mut x, first, KeyState::Released, 123);
                x.pump(&mut app);
                let mid = *x.panel_events().grab_mods.last().unwrap();
                assert_eq!(
                    mid.0,
                    if first == SUPER {
                        both.0 & !held.0
                    } else {
                        held.0
                    }
                );
                if !coalesced {
                    vk.modifiers(mid.0, mid.1, mid.2, mid.3);
                    x.pump(&mut app);
                    assert_eq!(
                        app.app.events.key_edges,
                        [downs[0], downs[1], (first, Released)]
                    );
                    assert_eq!(app.app.events.keyboard_mods, [held, both, mid]);
                }
                physical(&mut x, last, KeyState::Released, 124);
                x.pump(&mut app);
                let zero = (0, 0, 0, 0);
                assert_eq!(x.panel_events().grab_mods.last(), Some(&zero));
                vk.modifiers(0, 0, 0, 0);
                x.pump(&mut app);

                // Red 为漏放、越序或提前归零。Green 要求两路各自闭合，迟到回包无重复。
                let expected = [downs[0], downs[1], (first, Released), (last, Released)];
                assert_eq!(app.app.events.key_edges, expected);
                let mut timeline = vec![(1, 0), (1, 1), (2, 1), (2, 2), (3, 2)];
                if coalesced {
                    timeline.extend([(4, 2), (4, 3)]);
                    assert_eq!(app.app.events.keyboard_mods, [held, both, zero]);
                } else {
                    timeline.extend([(3, 3), (4, 3), (4, 4)]);
                    assert_eq!(app.app.events.keyboard_mods, [held, both, mid, zero]);
                }
                assert_eq!(app.app.events.keyboard_timeline, timeline);
                vk.key(123, first, 0);
                vk.key(124, last, 0);
                x.pump(&mut app);
                assert_eq!(app.app.events.key_edges, expected);
                // 每次循环结束后独立夹具负责断连与回收。
            }
        }
    }
}

#[test]
fn split_modifier_owners_retire_releases_in_physical_order() {
    // 准备两个同一抓取、相同键图的虚拟键盘。A 交付 Super，B 交付 Shift 或 Ctrl。
    // 各自只回送本设备按键的真实修饰变化，不依赖后续普通键、销毁或显式 key-up。
    for extra in [42u32, 29] {
        for (first, last) in [(SUPER, extra), (extra, SUPER)] {
            let (mut x, mut app, a) = setup();
            let b = x.virtual_keyboard();
            return_down(&mut x, &mut app, &a, 111);
            let super_mask = *x.panel_events().grab_mods.last().unwrap();
            physical(&mut x, extra, KeyState::Pressed, 112);
            x.pump(&mut app);
            let both = *x.panel_events().grab_mods.last().unwrap();
            assert_ne!(both.0 & !super_mask.0, 0, "第二个修饰键须增加独立位");
            b.key(112, extra, 1);
            b.modifiers(both.0, both.1, both.2, both.3);
            x.pump(&mut app);
            assert_eq!(
                app.app.events.key_edges,
                [(SUPER, Pressed), (extra, Pressed)]
            );
            assert_eq!(app.app.events.keyboard_mods, [super_mask, both]);

            // 只让各自按下的 owner 发送相应掩码，按真实松开顺序逐笔确认。
            let (first_owner, last_owner) = if first == SUPER { (&a, &b) } else { (&b, &a) };
            physical(&mut x, first, KeyState::Released, 113);
            x.pump(&mut app);
            let middle = *x.panel_events().grab_mods.last().unwrap();
            assert_eq!(
                middle.0,
                if first == SUPER {
                    both.0 & !super_mask.0
                } else {
                    super_mask.0
                }
            );
            first_owner.modifiers(middle.0, middle.1, middle.2, middle.3);
            x.pump(&mut app);
            physical(&mut x, last, KeyState::Released, 114);
            x.pump(&mut app);
            assert_eq!(x.panel_events().grab_mods.last(), Some(&(0, 0, 0, 0)));
            last_owner.modifiers(0, 0, 0, 0);
            x.pump(&mut app);

            // Red 依据为实收按下仍有未配平项。Green 还须确认先释放再更新掩码。
            let expected = [
                (SUPER, Pressed),
                (extra, Pressed),
                (first, Released),
                (last, Released),
            ];
            assert_eq!(
                app.app.events.key_edges, expected,
                "修饰键 {extra}，先松 {first}"
            );
            assert_eq!(
                app.app.events.keyboard_mods,
                [super_mask, both, middle, (0, 0, 0, 0)]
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
                    (4, 4)
                ]
            );

            // 迟到的显式释放不能重复交付。每次循环末尾由独立夹具回收连接。
            first_owner.key(113, first, 0);
            last_owner.key(114, last, 0);
            x.pump(&mut app);
            assert_eq!(app.app.events.key_edges, expected);
        }
    }
}

/// 对照用例。首个 X 真实松开以后再按下，第二轮即使也在 Super 确认前，也有独立回送权。
#[test]
fn a_new_x_pair_before_the_super_ack_keeps_its_return_rights() {
    // 准备与回收。每次使用独立连接，作用域结束后由夹具回收。
    let (mut x, mut app, vk) = setup();
    return_down(&mut x, &mut app, &vk, 111);
    physical(&mut x, 45, KeyState::Pressed, 112);
    x.pump(&mut app);
    vk.key(112, 45, 1);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, [(SUPER, Pressed), X_EDGES[0]]);

    // 执行。两次不同按放之间存在真实释放，第二轮整对仍未回送。
    physical(&mut x, 45, KeyState::Released, 113);
    physical(&mut x, 45, KeyState::Pressed, 114);
    physical(&mut x, 45, KeyState::Released, 115);
    physical(&mut x, SUPER, KeyState::Released, 116);
    x.pump(&mut app);
    vk.modifiers(0, 0, 0, 0);
    x.pump(&mut app);
    let paired = [(SUPER, Pressed), X_EDGES[0], X_EDGES[1], (SUPER, Released)];
    assert_eq!(app.app.events.key_edges, paired);

    // 断言。按整个前缀粗略删除同码按下的修复会在这里失败。
    vk.key(114, 45, 1);
    vk.key(115, 45, 0);
    x.pump(&mut app);
    assert_eq!(&app.app.events.key_edges[..4], &paired);
    assert_eq!(&app.app.events.key_edges[4..], &X_EDGES);
}

/// 在 returns.rs 的 modifier_ack 模块内加入。独立协议夹具由作用域回收。
#[test]
fn late_repeat_cannot_revive_a_key_balanced_by_the_super_ack() {
    // 准备。Super 与 X 的首次按下已经交给当前编辑器。
    let (mut x, mut app, vk) = setup();
    return_down(&mut x, &mut app, &vk, 101);
    physical(&mut x, 45, KeyState::Pressed, 102);
    x.pump(&mut app);
    vk.key(102, 45, 1);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, [(SUPER, Pressed), X_EDGES[0]]);

    // 执行。X 未松开时又收到同码按下，专线尚未回送它；随后两键依次松开。
    physical(&mut x, 45, KeyState::Pressed, 103);
    physical(&mut x, 45, KeyState::Released, 104);
    physical(&mut x, SUPER, KeyState::Released, 105);
    x.pump(&mut app);
    assert_eq!(
        x.panel_events().grab,
        [
            (101, SUPER, 1),
            (102, 45, 1),
            (103, 45, 1),
            (104, 45, 0),
            (105, SUPER, 0)
        ]
    );
    assert_eq!(x.panel_events().grab_mods.last(), Some(&(0, 0, 0, 0)));
    vk.modifiers(0, 0, 0, 0);
    x.pump(&mut app);
    let paired = [(SUPER, Pressed), X_EDGES[0], X_EDGES[1], (SUPER, Released)];
    assert_eq!(app.app.events.key_edges, paired);

    // Red 预期在这里。旧重复按下不可在唯一一次真实松开已被配平后重新生效。
    vk.key(103, 45, 1);
    x.pump(&mut app);
    assert_eq!(
        app.app.events.key_edges, paired,
        "迟到的重复 X 按下复活了已配平的键"
    );

    // Green 还需保证迟到的真实释放无副作用，并保留下一轮合法按放。
    vk.key(104, 45, 0);
    vk.key(105, SUPER, 0);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, paired);
    physical(&mut x, 45, KeyState::Pressed, 106);
    physical(&mut x, 45, KeyState::Released, 107);
    x.pump(&mut app);
    vk.key(106, 45, 1);
    vk.key(107, 45, 0);
    x.pump(&mut app);
    assert_eq!(&app.app.events.key_edges[..4], &paired);
    assert_eq!(&app.app.events.key_edges[4..], &X_EDGES);
}

// 受控协议回归。旧代普通键松开时，Seat 的当前物理状态可与同一编辑器已收到的
// 修饰状态不同。两条时间线各自重建抓取与虚拟设备，不要求另一用例先运行。
fn revoked_text_during_shift(returned_down: bool) {
    const H: u32 = 35;
    const SHIFT: u32 = 42;
    let (mut x, mut app, vk) = setup();
    let enter = app.app.events.enter_serial.unwrap();
    physical(&mut x, H, KeyState::Pressed, 100);
    x.pump(&mut app);
    assert_eq!(x.panel_events().grab, [(100, H, 1)]);
    app.input.disable();
    app.input.commit();
    x.pump(&mut app);
    assert_eq!(x.panel_events().deactivated, 1);
    x.activate(&mut app);
    assert_eq!(app.app.events.enter_serial, Some(enter));
    assert!(app.app.events.key_edges.is_empty());
    assert_eq!(x.panel_events().grab_mods.last(), Some(&(0, 0, 0, 0)));
    // 同焦点撤权本身可能结清上一代的掩码。只观察重新启用后的交接。
    app.app.events.keyboard_mods.clear();
    app.app.events.keyboard_timeline.clear();
    x.panel.events.ime_events.grab_mods.clear();
    physical(&mut x, SHIFT, KeyState::Pressed, 101);
    x.pump(&mut app);
    let shifted = *x.panel_events().grab_mods.last().unwrap();
    assert_ne!(shifted.0, 0);
    assert!(app.app.events.keyboard_timeline.is_empty());

    let up_at = if returned_down {
        // 服务已收到完整按放，应用仅收到回送的按下。物理归零不能代替回送释放。
        physical(&mut x, SHIFT, KeyState::Released, 102);
        x.pump(&mut app);
        assert_eq!(x.panel_events().grab_mods, [shifted, (0, 0, 0, 0)]);
        vk.key(101, SHIFT, 1);
        vk.modifiers(shifted.0, shifted.1, shifted.2, shifted.3);
        x.pump(&mut app);
        assert_eq!(app.app.events.key_edges, [(SHIFT, Pressed)]);
        assert_eq!(app.app.events.keyboard_mods, [shifted]);
        102
    } else {
        // 反向对照。物理仍按下，但抓取尚未回送，编辑器不应提前看到非零掩码。
        104
    };
    let before = app.app.events.keyboard_timeline.clone();
    physical(&mut x, H, KeyState::Released, 103);
    x.pump(&mut app);
    assert_eq!(app.app.events.enter_serial, Some(enter));
    assert_eq!(app.app.events.keyboard_timeline, before);
    if !returned_down {
        assert_eq!(x.panel_events().grab_mods, [shifted]);
        vk.key(101, SHIFT, 1);
        vk.modifiers(shifted.0, shifted.1, shifted.2, shifted.3);
        x.pump(&mut app);
        assert_eq!(app.app.events.key_edges, [(SHIFT, Pressed)]);
        assert_eq!(app.app.events.keyboard_mods, [shifted]);
        physical(&mut x, SHIFT, KeyState::Released, up_at);
        x.pump(&mut app);
    }

    // 旧代 H 的释放只结清旧债。新代 Shift 必须仍能按序完整回送，且各边沿仅一次。
    assert_eq!(
        x.panel_events().grab,
        [(100, H, 1), (101, SHIFT, 1), (up_at, SHIFT, 0)]
    );
    assert_eq!(x.panel_events().grab_mods, [shifted, (0, 0, 0, 0)]);
    vk.key(up_at, SHIFT, 0);
    vk.modifiers(0, 0, 0, 0);
    x.pump(&mut app);
    assert_eq!(
        app.app.events.key_edges,
        [(SHIFT, Pressed), (SHIFT, Released)]
    );
    assert_eq!(app.app.events.keyboard_mods, [shifted, (0, 0, 0, 0)]);
    assert_eq!(
        app.app.events.keyboard_timeline,
        [(1, 0), (1, 1), (2, 1), (2, 2)]
    );
}

#[test]
fn revoked_text_release_cannot_overtake_an_unreturned_shift_up() {
    revoked_text_during_shift(true);
}

#[test]
fn revoked_text_release_cannot_reveal_an_unreturned_shift_down() {
    revoked_text_during_shift(false);
}
