//! 复用顶栏的 Mouse 事件、真实 wl_keyboard 和输入法连接。只模拟图像接纳和协议对端。
//! 每种释放顺序都独立建连，夹具退出时回收窗口、抓取与虚拟键盘。
use super::*;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Route {
    /// 文本已启用，输入法从未申请键盘抓取。
    Direct,
    /// 从点击前到下一个普通键始终由同一抓取接收。
    Grab,
    /// 顶栏持有鼠标时更换抓取，新 Shift 在交接后按下。
    Replaced,
    /// 旧抓取已退出，Shift 的按下已给应用，新抓取只能同步状态，不能抢走释放。
    Late,
}

fn reacquire(x: &mut Exchange, app: &mut Editor) {
    x.grab = Some(x.method.grab_keyboard(&x.panel.queue.handle(), ()));
    x.pump(app);
    assert!(x.panel_events().map.is_some());
}

fn exercise(route: Route, button_first: bool, shift: u32) {
    let mut x = Exchange::connect(route != Route::Direct);
    x.state.desktop = Some(desktop::Desktop::default());
    let mut app = x.editor();
    x.activate(&mut app);
    let vk = (route != Route::Direct).then(|| x.virtual_keyboard());
    let pointer_count = app.app.bar_pointer_count();
    x.pump(&mut app);
    x.state.move_pointer((10., 10.).into(), 69);
    x.pump(&mut app);
    assert_eq!(
        x.state.desktop_target(),
        Some(desktop::Target::Bar(crate::direct::Control::Background))
    );
    hold_alt(&mut x, &mut app);
    x.state.bar_pointer_button(71, ButtonState::Pressed);
    x.pump(&mut app);
    assert!(!x.state.desktop.as_ref().unwrap().pointer_idle());

    let changed = matches!(route, Route::Replaced | Route::Late);
    if changed {
        x.grab.take().unwrap().release();
        x.pump(&mut app);
        assert!(x.panel.events.ime_events.map.take().is_some());
        if route == Route::Replaced {
            reacquire(&mut x, &mut app);
        }
    }
    // 注销抓取可能再同步一次中性掩码。只在两端确认未见 Alt 后重置测量起点。
    assert!(x.panel_events().grab_mods.iter().all(|m| m.0 == 0));
    assert!(x.panel_events().grab.is_empty());
    assert!(app.app.events.keyboard_mods.iter().all(|m| m.0 == 0));
    assert!(app.app.events.key_edges.is_empty());
    x.panel.events.ime_events.grab_mods.clear();
    app.app.events.keyboard_mods.clear();
    app.app.events.keyboard_timeline.clear();
    let code = shift - 8;
    let held = (1, 0, 0, 0);
    let neutral = (0, 0, 0, 0);
    key(&mut x, shift, Down, 72);
    x.pump(&mut app);
    if route == Route::Late {
        assert_eq!(app.app.events.key_edges, [(code, Pressed)]);
        assert_eq!(app.app.events.keyboard_mods, [held]);
        reacquire(&mut x, &mut app);
        assert_eq!(x.panel_events().grab_mods, [held]);
    } else if route == Route::Replaced {
        // 旧 Alt 已撤销，此时没有合法前缀能把 Shift 延后到鼠标松开。
        assert_eq!(x.panel_events().grab, [(72, code, 1)]);
        assert_eq!(x.panel_events().grab_mods, [held]);
    }

    // 交换按钮释放和 Shift 释放。每条边沿后都让真实协议往返。
    let up = if button_first { 74 } else { 73 };
    for at in [73, 74] {
        if at == up {
            key(&mut x, shift, Up, at);
        } else {
            x.state.bar_pointer_button(at, ButtonState::Released);
        }
        x.pump(&mut app);
    }
    assert!(x.state.desktop.as_ref().unwrap().pointer_idle());
    assert_eq!(pointer_count(), 0);
    let via_grab = matches!(route, Route::Grab | Route::Replaced);
    if via_grab {
        assert_eq!(x.panel_events().grab, [(72, code, 1), (up, code, 0)]);
        assert_eq!(x.panel_events().grab_mods, [held, neutral]);
        assert!(app.app.events.key_edges.is_empty());
        let vk = vk.as_ref().unwrap();
        vk.key(72, code, 1);
        vk.modifiers(held.0, held.1, held.2, held.3);
        vk.key(up, code, 0);
        vk.modifiers(0, 0, 0, 0);
        x.pump(&mut app);
    } else {
        assert!(x.panel_events().grab.is_empty());
        if route == Route::Late {
            assert_eq!(x.panel_events().grab_mods, [held, neutral]);
        } else {
            assert!(x.panel_events().grab_mods.is_empty());
        }
    }
    let pair = [(code, Pressed), (code, Released)];
    assert_eq!(
        app.app.events.key_edges, pair,
        "{route:?}, button_first={button_first}"
    );
    assert_eq!(app.app.events.keyboard_mods, [held, neutral]);
    if via_grab {
        assert_eq!(
            app.app.events.keyboard_timeline,
            [(1, 0), (1, 1), (2, 1), (2, 2)]
        );
    }

    // 稳定归属下，仍按住的 Alt 可以合法组成 Alt+x，所以先松 Alt。
    // 抓取交接后反过来，在旧 Alt 仍物理按住时敲 x，才能识别旧前缀跨代复活。
    if !changed {
        key(&mut x, XKB_KEY_ALT_L, Up, 76);
        x.pump(&mut app);
    }
    let start = if via_grab { 2 } else { 0 };
    let expected = [(77, 45, 1), (78, 45, 0)];
    for (index, edge) in [Down, Up].into_iter().enumerate() {
        key(&mut x, X, edge, expected[index].0);
        x.pump(&mut app);
        // 交接后每条边沿都必须即时到达新抓取。只查最终数组会漏掉等旧 Alt 松开才补发的错误。
        if changed {
            assert_eq!(&x.panel_events().grab[start..], &expected[..=index]);
            assert_eq!(x.panel_events().grab_mods, [held, neutral]);
            assert_eq!(app.app.events.key_edges, pair);
        }
    }
    if changed {
        key(&mut x, XKB_KEY_ALT_L, Up, 79);
        x.pump(&mut app);
    }
    if let Some(vk) = vk.as_ref() {
        assert_eq!(&x.panel_events().grab[start..], &expected);
        assert_eq!(x.panel_events().grab_mods, [held, neutral]);
        assert_eq!(app.app.events.key_edges, pair);
        relay(vk);
        x.pump(&mut app);
    } else {
        assert!(x.panel_events().grab.is_empty());
        assert!(x.panel_events().grab_mods.is_empty());
    }
    assert_eq!(
        app.app.events.key_edges,
        [pair[0], pair[1], X_EDGES[0], X_EDGES[1]]
    );
    assert_eq!(app.app.events.keyboard_mods, [held, neutral]);
    let keyboard = x.state.seat.get_keyboard().unwrap();
    assert!(keyboard.pressed_keys().is_empty());
    assert_eq!(keyboard.modifier_state().serialized.depressed, 0);
}

#[test]
fn active_grab_gets_the_shift_pressed_after_the_bar_click() {
    for button_first in [true, false] {
        exercise(Route::Grab, button_first, XKB_KEY_SHIFT_L);
    }
}

#[test]
fn enabled_editor_without_a_grab_keeps_the_same_shift_pair() {
    // 保留输入法协议连接但不抓键，区别于顶栏原有的纯应用测例。
    exercise(Route::Direct, true, XKB_KEY_SHIFT_L);
}

#[test]
fn new_grab_gets_the_later_shift_but_not_the_old_desktop_alt() {
    exercise(Route::Replaced, false, XKB_KEY_SHIFT_R);
}

#[test]
fn late_grab_syncs_shift_without_stealing_the_applications_release() {
    exercise(Route::Late, true, XKB_KEY_SHIFT_R);
}
