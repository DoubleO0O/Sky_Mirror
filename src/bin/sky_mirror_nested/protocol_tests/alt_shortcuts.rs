//! 真实 wl_keyboard 连接，图像接受沿用测试替身。这里不模拟浏览器的菜单逻辑。
use super::*;
use smithay::backend::input::KeyState::{Pressed as Down, Released as Up};
use wayland_client::protocol::wl_keyboard::KeyState::{Pressed, Released};

const X: u32 = 45 + 8;

#[path = "alt_pointer.rs"]
mod pointer;

/// 每例独占一组窗口和连接，随场景释放。入场顺序决定初始焦点。
struct Scene {
    display: Display<NestedCompositor>,
    state: NestedCompositor,
    clients: Vec<TestClient>,
    _windows: Vec<xdg_toplevel::XdgToplevel>,
    time: u32,
}

impl Scene {
    fn new(count: usize) -> Self {
        let (mut display, mut state) = server();
        state.core.dispatch_action(Action::SetLayoutGrid);
        state.sync_layout_and_configure();
        let mut clients = Vec::new();
        let mut windows = Vec::new();
        for _ in 0..count {
            let mut app = TestClient::connect(&mut display, &mut state);
            let qh = app.queue.handle();
            app.events.seat.as_ref().unwrap().get_keyboard(&qh, ());
            windows.push(app.open_window(&mut display, &mut state));
            clients.push(app);
        }
        for app in &mut clients {
            app.pump(&mut display, &mut state);
            app.events.keyboard_mods.clear();
            app.events.keyboard_timeline.clear();
            assert!(app.events.key_edges.is_empty());
        }
        assert!(clients[count - 1].events.enter_serial.is_some());
        Self {
            display,
            state,
            clients,
            _windows: windows,
            time: 0,
        }
    }

    /// 每个边沿可跨分发批次。不能只调用快捷键判断或直接向 Seat 注入。
    fn send(&mut self, edges: &[(u32, KeyState)]) {
        for &(code, edge) in edges {
            self.time += 1;
            self.state.handle_key_edge(code.into(), edge, self.time);
            for app in &mut self.clients {
                app.pump(&mut self.display, &mut self.state);
            }
        }
    }

    /// 后续 x 必须只到高亮窗口。额外的裸 Alt 按放或短暂的修饰泄漏也判失败。
    fn expect_plain_x(&mut self, target: usize) {
        self.send(&[(X, Down), (X, Up)]);
        assert_eq!(self.state.core.compositor.focus.slot as usize, target);
        for (slot, app) in self.clients.iter().enumerate() {
            let events = &app.events;
            assert_eq!(events.enter_serial.is_some(), slot == target);
            let expected: &[(u32, wl_keyboard::KeyState)] = if slot == target {
                &[(45, Pressed), (45, Released)]
            } else {
                &[]
            };
            assert_eq!(events.key_edges, expected, "窗口 {slot}");
            assert!(
                events.keyboard_mods.iter().all(|m| *m == (0, 0, 0, 0)),
                "窗口 {slot} 实收修饰 {:?}",
                events.keyboard_mods
            );
        }
    }
}

#[test]
fn fullscreen_keeps_the_next_key_in_the_editor() {
    let mut scene = Scene::new(1);
    scene.send(&[
        (XKB_KEY_ALT_L, Down),
        (XKB_KEY_F, Down),
        (XKB_KEY_F, Up),
        (XKB_KEY_ALT_L, Up),
    ]);
    let ws = scene.state.core.compositor.current_workspace().unwrap();
    assert_eq!(ws.layout, LayoutMode::Fullscreen);
    scene.expect_plain_x(0);
}

#[test]
fn grid_consumes_the_right_alt_even_when_it_is_released_first() {
    let mut scene = Scene::new(1);
    scene
        .state
        .core
        .dispatch_action(Action::SetLayoutFullscreen);
    scene.state.sync_layout_and_configure();
    scene.send(&[
        (XKB_KEY_ALT_R, Down),
        (XKB_KEY_G, Down),
        (XKB_KEY_ALT_R, Up),
        (XKB_KEY_G, Up),
    ]);
    let ws = scene.state.core.compositor.current_workspace().unwrap();
    assert_eq!(ws.layout, LayoutMode::Grid);
    scene.expect_plain_x(0);
}

#[test]
fn slot_change_does_not_transfer_alt_or_its_release() {
    let mut scene = Scene::new(2);
    scene.send(&[
        (XKB_KEY_ALT_L, Down),
        (XKB_KEY_1, Down),
        (XKB_KEY_1, Up),
        (XKB_KEY_ALT_L, Up),
    ]);
    scene.expect_plain_x(0);
}

#[test]
fn host_focus_loss_cancels_an_undecided_alt() {
    let mut scene = Scene::new(1);
    scene.send(&[(XKB_KEY_ALT_L, Down)]);
    scene.state.clear_host_focus();
    scene.state.restore_host_focus();
    scene.send(&[(XKB_KEY_ALT_L, Up)]);
    scene.expect_plain_x(0);
}

#[test]
fn standalone_alt_and_application_chords_keep_both_edges_in_order() {
    // 正控防止简单地吞掉所有 Alt。最后一项还必须保留另一侧 Alt 的释放责任。
    for keys in [
        &[XKB_KEY_ALT_L][..],
        &[XKB_KEY_ALT_R],
        &[XKB_KEY_ALT_L, X],
        &[XKB_KEY_ALT_L, XKB_KEY_SHIFT_L, X],
        &[XKB_KEY_SHIFT_L, XKB_KEY_ALT_L, X],
        &[XKB_KEY_ALT_L, XKB_KEY_ALT_R, X],
    ] {
        let mut scene = Scene::new(1);
        let mut expected = Vec::new();
        for &code in keys {
            scene.send(&[(code, Down)]);
            expected.push((code - 8, Pressed));
        }
        for &code in keys.iter().rev() {
            scene.send(&[(code, Up)]);
            expected.push((code - 8, Released));
        }
        let events = &scene.clients[0].events;
        assert_eq!(events.key_edges, expected, "{keys:?}");
        assert_eq!(events.keyboard_mods.last(), Some(&(0, 0, 0, 0)), "{keys:?}");
        if keys.last() == Some(&X) {
            // 取 x 按下之前最后一份实收掩码。只查最终归零会漏过 Alt+x 变成 x。
            let &(_, count) = events
                .keyboard_timeline
                .iter()
                .find(|&&(n, _)| n == keys.len())
                .unwrap();
            // 测试键图为默认 us。Alt 对应 Mod1，Shift 对应最低位。
            assert!(count > 0);
            let expected_mods = 8 | u32::from(keys.contains(&XKB_KEY_SHIFT_L));
            assert_eq!(events.keyboard_mods[count - 1].0, expected_mods, "{keys:?}");
        }
    }
}

#[test]
fn a_still_held_alt_can_start_an_application_chord_after_fullscreen() {
    // 同一窗口没有失焦，不能因为先前的 F 已被消费，就把后续 Alt+x 变成普通 x。
    let mut scene = Scene::new(1);
    scene.send(&[
        (XKB_KEY_ALT_L, Down),
        (XKB_KEY_F, Down),
        (XKB_KEY_F, Up),
        (X, Down),
    ]);
    let events = &scene.clients[0].events;
    assert_eq!(events.key_edges, [(56, Pressed), (45, Pressed)]);
    assert_ne!(events.keyboard_mods.last().unwrap().0, 0);
    scene.send(&[(X, Up), (XKB_KEY_ALT_L, Up)]);
    let events = &scene.clients[0].events;
    assert_eq!(events.key_edges[2..], [(45, Released), (56, Released)]);
    assert_eq!(events.keyboard_mods.last(), Some(&(0, 0, 0, 0)));
}

#[test]
fn letting_go_of_an_older_key_does_not_turn_a_shortcut_into_a_tap() {
    // 正在松开上一个字母时切到全屏。旧键的释放不属于新的 Alt 组合。
    for before in [true, false] {
        let mut scene = Scene::new(1);
        scene.send(&[(X, Down), (XKB_KEY_ALT_L, Down)]);
        if before {
            scene.send(&[(X, Up)]);
        }
        scene.send(&[(XKB_KEY_F, Down), (XKB_KEY_F, Up)]);
        if !before {
            scene.send(&[(X, Up)]);
        }
        scene.send(&[(XKB_KEY_ALT_L, Up)]);
        assert_eq!(
            scene.clients[0].events.key_edges,
            [(45, Pressed), (45, Released)],
            "先松 x={before}"
        );
        assert!(scene.clients[0].events.keyboard_mods.is_empty());
    }
}

#[test]
fn a_shortcut_release_after_refocus_belongs_to_neither_window() {
    // 离席会清空活跃快捷键。迟到的旧释放要拒收，但下次真的按 F 仍须成对交付。
    let mut scene = Scene::new(1);
    scene.send(&[(XKB_KEY_ALT_L, Down), (XKB_KEY_F, Down)]);
    scene.state.clear_host_focus();
    scene.state.restore_host_focus();
    scene.send(&[
        (XKB_KEY_F, Up),
        (XKB_KEY_ALT_L, Up),
        (XKB_KEY_F, Down),
        (XKB_KEY_F, Up),
    ]);
    assert_eq!(
        scene.clients[0].events.key_edges,
        [(33, Pressed), (33, Released)]
    );
}

#[test]
fn missing_old_release_does_not_eat_the_next_pair() {
    let mut scene = Scene::new(1);
    scene.send(&[(XKB_KEY_ALT_L, Down), (XKB_KEY_F, Down)]);
    scene.state.clear_host_focus();
    scene.state.restore_host_focus();
    scene.send(&[(XKB_KEY_F, Down), (XKB_KEY_F, Up)]);
    assert_eq!(
        scene.clients[0].events.key_edges,
        [(33, Pressed), (33, Released)]
    );
}

#[test]
fn forwarded_alt_does_not_stick_if_the_host_loses_its_release() {
    let mut scene = Scene::new(1);
    scene.send(&[(XKB_KEY_ALT_L, Down), (X, Down), (X, Up)]);
    assert_ne!(scene.clients[0].events.keyboard_mods.last().unwrap().0, 0);
    scene.state.clear_host_focus();
    scene.state.restore_host_focus();
    let keyboard = scene.state.seat.get_keyboard().unwrap();
    assert!(
        keyboard.pressed_keys().is_empty(),
        "按下仍留在已撤权的 Seat"
    );
    scene.send(&[
        (XKB_KEY_ALT_L, Down),
        (XKB_KEY_F, Down),
        (XKB_KEY_F, Up),
        (XKB_KEY_ALT_L, Up),
    ]);
    assert!(keyboard.pressed_keys().is_empty());
    assert_eq!(scene.clients[0].events.keyboard_mods.last().unwrap().0, 0);
}

#[test]
fn shifting_a_card_never_sends_alt_to_either_slot() {
    for alt_first in [false, true] {
        let mut scene = Scene::new(2);
        let (a, b) = if alt_first {
            (XKB_KEY_ALT_L, XKB_KEY_SHIFT_L)
        } else {
            (XKB_KEY_SHIFT_L, XKB_KEY_ALT_L)
        };
        scene.send(&[
            (a, Down),
            (b, Down),
            (XKB_KEY_1, Down),
            (XKB_KEY_1, Up),
            (b, Up),
            (a, Up),
        ]);
        assert_eq!(scene.state.core.compositor.focus.slot, 0);
        for app in &scene.clients {
            assert!(
                app.events.key_edges.iter().all(|(key, _)| *key != 56),
                "先按 Alt={alt_first}，实收 {:?}",
                app.events.key_edges
            );
        }
        let keyboard = scene.state.seat.get_keyboard().unwrap();
        assert!(keyboard.pressed_keys().is_empty());
        assert_eq!(keyboard.modifier_state().serialized.depressed, 0);
    }
}

#[test]
fn modifiers_pressed_after_an_action_are_not_part_of_that_action() {
    let mut scene = Scene::new(1);
    scene.send(&[
        (XKB_KEY_ALT_L, Down),
        (XKB_KEY_F, Down),
        (XKB_KEY_F, Up),
        (XKB_KEY_SHIFT_L, Down),
        (XKB_KEY_ALT_L, Up),
        (XKB_KEY_CTRL_L, Down),
        (XKB_KEY_CTRL_L, Up),
        (XKB_KEY_SHIFT_L, Up),
    ]);
    assert_eq!(
        scene.clients[0].events.key_edges,
        [(42, Pressed), (29, Pressed), (29, Released), (42, Released),]
    );
    assert_eq!(scene.clients[0].events.keyboard_mods.last().unwrap().0, 0);
}

#[test]
fn an_alt_release_without_a_real_press_cannot_reach_the_application() {
    let mut scene = Scene::new(1);
    scene.send(&[
        (XKB_KEY_ALT_L, Up),
        (XKB_KEY_ALT_R, Up),
        (XKB_KEY_ALT_L, Down),
        (XKB_KEY_F, Down),
        (XKB_KEY_F, Up),
        (XKB_KEY_ALT_L, Up),
        (XKB_KEY_ALT_L, Up),
    ]);
    scene.expect_plain_x(0);
}

#[test]
fn a_repeated_reserved_key_does_not_become_a_stranded_application_press() {
    let mut scene = Scene::new(1);
    scene.send(&[
        (XKB_KEY_ALT_L, Down),
        (XKB_KEY_F, Down),
        (XKB_KEY_ALT_L, Up),
        (XKB_KEY_F, Down),
        (XKB_KEY_F, Up),
    ]);
    scene.expect_plain_x(0);
}

// 协议级候选。Scene 独占客户端与 Seat，离开作用域即释放。
// 重复按下由测试注入，不能据此断言某个宿主会实际生成该序列。
#[test]
fn an_application_f_keeps_its_release_when_it_repeats_under_alt() {
    let mut scene = Scene::new(1);
    scene.send(&[(XKB_KEY_F, Down)]);
    assert_eq!(scene.clients[0].events.key_edges, [(33, Pressed)]);

    // F 首次按下已经归应用。重复按下不能把唯一的释放交给快捷键处理器。
    scene.send(&[
        (XKB_KEY_ALT_L, Down),
        (XKB_KEY_F, Down),
        (XKB_KEY_F, Up),
        (XKB_KEY_ALT_L, Up),
    ]);
    let events = &scene.clients[0].events;
    // 只约束 F 的释放责任，避免把未决 Alt 的点按策略写死在此例中。
    assert_eq!(
        events
            .key_edges
            .iter()
            .filter(|&&e| e == (33, Released))
            .count(),
        1,
        "应用已收到 F 按下，却未收到配对释放，实收 {:?}",
        events.key_edges
    );
    let keyboard = scene.state.seat.get_keyboard().unwrap();
    assert!(keyboard.pressed_keys().is_empty());
}

#[test]
fn an_application_shift_cannot_be_recaptured_by_a_pending_alt_prefix() {
    let mut scene = Scene::new(1);
    scene.send(&[(XKB_KEY_SHIFT_L, Down)]);
    assert_eq!(scene.clients[0].events.key_edges, [(42, Pressed)]);

    // 后到的重复 Shift 若被当成新前缀，Alt+F 将连同原来的 Shift 释放一起吞掉。
    scene.send(&[
        (XKB_KEY_ALT_L, Down),
        (XKB_KEY_SHIFT_L, Down),
        (XKB_KEY_F, Down),
        (XKB_KEY_F, Up),
        (XKB_KEY_SHIFT_L, Up),
        (XKB_KEY_ALT_L, Up),
    ]);
    let events = &scene.clients[0].events;
    assert_eq!(events.key_edges, [(42, Pressed), (42, Released)]);
    assert_eq!(events.keyboard_mods.last(), Some(&(0, 0, 0, 0)));
    let keyboard = scene.state.seat.get_keyboard().unwrap();
    assert!(keyboard.pressed_keys().is_empty());
    assert_eq!(keyboard.modifier_state().serialized.depressed, 0);
}

#[test]
fn repeating_alt_before_and_after_delivery_keeps_one_application_pair() {
    // 正控覆盖未决和已转发两个阶段。取消重复保护会把第二次按下再次交付。
    for alt in [XKB_KEY_ALT_L, XKB_KEY_ALT_R] {
        let mut scene = Scene::new(1);
        scene.send(&[(alt, Down), (alt, Down)]);
        assert!(scene.clients[0].events.key_edges.is_empty());
        scene.send(&[(X, Down), (X, Up), (alt, Down), (alt, Up)]);
        let events = &scene.clients[0].events;
        assert_eq!(
            events.key_edges,
            [
                (alt - 8, Pressed),
                (45, Pressed),
                (45, Released),
                (alt - 8, Released),
            ],
            "Alt 键码 {alt}"
        );
        assert_eq!(events.keyboard_mods.last(), Some(&(0, 0, 0, 0)));
        let keyboard = scene.state.seat.get_keyboard().unwrap();
        assert!(keyboard.pressed_keys().is_empty());
    }
}
