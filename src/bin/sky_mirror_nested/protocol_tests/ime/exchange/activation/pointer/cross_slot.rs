//! 跨格点击时，先前按放应结算给旧编辑器，未释放的键不能跟随焦点。
use super::*;
use KeyState::{Pressed as Down, Released as Up};

const X: u32 = 45;
const H: u32 = 35;

// 只看 key 不能排除按住的键随 enter 数组泄露。额外的键盘资源还可核对
// 旧焦点收齐一对按放之后才 leave，且不改现有夹具对交付顺序的记录。
#[derive(Debug, PartialEq)]
enum Edge {
    Enter(Vec<u8>),
    Key(u32, wl_keyboard::KeyState),
    Leave,
}

#[derive(Clone, Default)]
struct Wire(Arc<Mutex<Vec<Edge>>>);

impl Dispatch<wl_keyboard::WlKeyboard, Wire> for ClientEvents {
    fn event(
        _: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        wire: &Wire,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let edge = match event {
            wl_keyboard::Event::Enter { keys, .. } => Edge::Enter(keys),
            wl_keyboard::Event::Leave { .. } => Edge::Leave,
            wl_keyboard::Event::Key {
                key,
                state: wayland_client::WEnum::Value(state),
                ..
            } => Edge::Key(key, state),
            _ => return,
        };
        wire.0.lock().unwrap().push(edge);
    }
}

fn observe(editor: &Editor) -> (Wire, wl_keyboard::WlKeyboard) {
    let wire = Wire::default();
    let seat = editor.app.events.seat.as_ref().unwrap();
    let keyboard = seat.get_keyboard(&editor.app.queue.handle(), wire.clone());
    (wire, keyboard)
}

// 每例独占两窗、服务与观察资源，随夹具销毁。只模拟设备源和抓取迟到，
// 实际点击走 handle_input，不能在测试内自行切 Core 焦点或替产品排空暂存。
fn click_other_slot(
    pending: &[(u32, KeyState)],
    held: &[u32],
    delivered: &[(u32, wl_keyboard::KeyState)],
) {
    let mut x = late_panel();
    x.state.config.animation.enabled = false;
    alt(&mut x.state, XKB_KEY_G);
    let mut next = x.editor();
    let mut old = x.editor();
    x.pump(&mut next);
    let click = Observer::bind(&next);
    let (from, _old_keyboard) = observe(&old);
    let (to, _new_keyboard) = observe(&next);
    x.pump(&mut old);
    x.pump(&mut next);
    // 观察资源可能在应用已获焦后才绑定，初始 enter 不属于本次换焦。
    from.0.lock().unwrap().clear();
    assert!(to.0.lock().unwrap().is_empty());
    x.activate(&mut old);
    for (i, &(code, state)) in pending.iter().enumerate() {
        x.state
            .dispatch_key((code + 8).into(), state, 70 + i as u32);
    }
    x.pump(&mut old);
    assert!(old.app.events.key_edges.is_empty());
    assert!(x.state.ime.has_held_keys(), "前置条件不成立，不能判定丢字");

    x.state.move_pointer((100., 100.).into(), 80);
    x.state.bar_pointer_button(83, ButtonState::Pressed);
    x.state.bar_pointer_button(84, ButtonState::Released);
    x.pump(&mut next);
    x.pump(&mut old);
    assert!(old.app.events.enter_serial.is_none());
    assert!(next.app.events.enter_serial.is_some());
    assert!(matches!(
        click.events().as_slice(),
        [
            Received::Button(_, BTN_LEFT, wl_pointer::ButtonState::Pressed),
            Received::Button(_, BTN_LEFT, wl_pointer::ButtonState::Released)
        ]
    ));
    x.activate(&mut next);
    accept_keys(&mut x, &mut next);
    for &code in held {
        x.state.dispatch_key((code + 8).into(), Up, 85);
    }
    x.pump(&mut next);
    assert_eq!(*to.0.lock().unwrap(), [Edge::Enter(vec![])]);
    assert!(next.app.events.key_edges.is_empty());
    assert!(x.panel_events().grab.is_empty());

    // 正控：新目标确能输入，不能因同时吞掉两窗按键而误判隔离成功。
    x.state
        .dispatch_key((45u32 + 8).into(), KeyState::Pressed, 86);
    x.state
        .dispatch_key((45u32 + 8).into(), KeyState::Released, 87);
    x.pump(&mut next);
    assert_eq!(x.panel_events().grab, [(86, 45, 1), (87, 45, 0)]);
    x.pump(&mut old);
    let mut expected: Vec<_> = delivered
        .iter()
        .map(|&(key, state)| Edge::Key(key, state))
        .collect();
    expected.push(Edge::Leave);
    assert_eq!(*from.0.lock().unwrap(), expected);
    assert_eq!(old.app.events.key_edges, delivered);
}

#[test]
fn completed_pair_reaches_original_editor_before_click_moves_focus() {
    click_other_slot(&[(X, Down), (X, Up)], &[], &X_EDGES);
}

#[test]
fn following_held_key_does_not_erase_completed_pair_or_cross_focus() {
    click_other_slot(&[(X, Down), (X, Up), (H, Down)], &[H], &X_EDGES);
}

#[test]
fn held_key_alone_does_not_cross_focus_in_enter_or_release() {
    click_other_slot(&[(H, Down)], &[H], &[]);
}

#[test]
fn earlier_held_key_does_not_hide_a_later_completed_pair() {
    click_other_slot(&[(H, Down), (X, Down), (X, Up)], &[H], &X_EDGES);
}

#[test]
fn repeated_key_keeps_first_pair_and_revokes_last_press() {
    click_other_slot(&[(X, Down), (X, Up), (X, Down)], &[X], &X_EDGES);
}

#[test]
fn overlapping_pairs_reach_the_old_focus_in_wire_order() {
    use wl_keyboard::KeyState::{Pressed, Released};
    click_other_slot(
        &[(X, Down), (H, Down), (X, Up), (H, Up)],
        &[],
        &[(X, Pressed), (H, Pressed), (X, Released), (H, Released)],
    );
}

// 复用独立键盘观察资源。普通键与快捷键都从真实按键归属入口进入，禁止在
// 测试中主动结算或绕过 Alt 前缀。每例的编辑器、抓取和观察资源随连接销毁。
fn shortcut_handoff(trigger: u32, third_slot: bool, leaves: bool) {
    let mut x = late_panel();
    x.state.config.animation.enabled = false;
    alt(&mut x.state, XKB_KEY_G);
    let mut next = x.editor();
    let _middle = third_slot.then(|| x.editor());
    let mut old = x.editor();
    if trigger == XKB_KEY_J {
        // 沿用 motion::check_flip 的两卡准备，实际翻卡必须由下面的组合键执行。
        assert!(x.state.core.move_focused_window_to_slot(0));
        x.state.sync_layout_and_configure();
    }
    x.pump(&mut next);
    let (from, _old_keyboard) = observe(&old);
    let (to, _new_keyboard) = observe(&next);
    x.pump(&mut old);
    x.pump(&mut next);
    from.0.lock().unwrap().clear();
    assert!(to.0.lock().unwrap().is_empty());
    x.activate(&mut old);
    let held = trigger == XKB_KEY_J;
    x.state.handle_key_edge((X + 8).into(), Down, 70);
    x.state.handle_key_edge((X + 8).into(), Up, 71);
    if held {
        x.state.handle_key_edge((H + 8).into(), Down, 72);
    }
    x.pump(&mut old);
    assert!(x.state.ime.has_held_keys());
    assert!(old.app.events.key_edges.is_empty());

    x.state.handle_key_edge(XKB_KEY_ALT_L.into(), Down, 73);
    x.state.handle_key_edge(trigger.into(), Down, 74);
    x.state.handle_key_edge(trigger.into(), Up, 75);
    x.state.handle_key_edge(XKB_KEY_ALT_L.into(), Up, 76);
    x.pump(&mut next);
    x.pump(&mut old);
    if trigger == XKB_KEY_S {
        let ws = x.state.core.compositor.current_workspace().unwrap();
        assert_eq!(ws.layout, LayoutMode::Split);
    }
    assert_eq!(old.app.events.enter_serial.is_none(), leaves);
    assert_eq!(next.app.events.enter_serial.is_some(), leaves);

    if !leaves {
        // 第二格切分屏仍可见。同焦点的首次输入不能因快捷键提前回退为英文。
        assert!(from.0.lock().unwrap().is_empty());
        assert!(to.0.lock().unwrap().is_empty());
        accept_keys(&mut x, &mut old);
        assert_eq!(x.panel_events().grab, [(70, X, 1), (71, X, 0)]);
        assert!(old.app.events.key_edges.is_empty());
        return;
    }

    x.activate(&mut next);
    accept_keys(&mut x, &mut next);
    if held {
        x.state.handle_key_edge((H + 8).into(), Up, 77);
    }
    x.pump(&mut next);
    assert_eq!(*to.0.lock().unwrap(), [Edge::Enter(vec![])]);
    assert!(next.app.events.key_edges.is_empty());
    assert!(x.panel_events().grab.is_empty());
    x.state.handle_key_edge((X + 8).into(), Down, 78);
    x.state.handle_key_edge((X + 8).into(), Up, 79);
    x.pump(&mut next);
    assert_eq!(x.panel_events().grab, [(78, X, 1), (79, X, 0)]);
    x.pump(&mut old);
    assert_eq!(
        *from.0.lock().unwrap(),
        [
            Edge::Key(X, wl_keyboard::KeyState::Pressed),
            Edge::Key(X, wl_keyboard::KeyState::Released),
            Edge::Leave
        ]
    );
    assert_eq!(old.app.events.key_edges, X_EDGES);
}

#[test]
fn shortcut_slot_preserves_completed_input_before_leave() {
    shortcut_handoff(XKB_KEY_1, false, true);
}

#[test]
fn shortcut_flip_preserves_pair_but_not_held_suffix() {
    shortcut_handoff(XKB_KEY_J, false, true);
}

#[test]
fn shortcut_split_preserves_pair_before_hiding_third_editor() {
    shortcut_handoff(XKB_KEY_S, true, true);
}

#[test]
fn shortcut_split_keeps_pending_grab_for_visible_second_editor() {
    shortcut_handoff(XKB_KEY_S, false, false);
}

// 顶栏在按钮释放时执行布局操作。复用真实的鼠标分派、输入法和两个键盘观察器，
// 避免直接调用布局函数掩盖进入不同同步分支的问题。所有连接随 Exchange 销毁。
fn bar_split_handoff(hide_third: bool) {
    let mut x = late_panel();
    x.state.config.animation.enabled = false;
    x.state.desktop = Some(desktop::Desktop::default());
    alt(&mut x.state, XKB_KEY_G);
    let mut next = x.editor();
    let _middle = hide_third.then(|| x.editor());
    let mut old = x.editor();
    x.pump(&mut next);
    let (from, _old_keyboard) = observe(&old);
    let (to, _new_keyboard) = observe(&next);
    x.pump(&mut old);
    x.pump(&mut next);
    from.0.lock().unwrap().clear();
    assert!(to.0.lock().unwrap().is_empty());

    // 默认 800×600 输出上的紧凑顶栏。先验证实际命中的是 Split。
    x.state.move_pointer((508., 22.).into(), 69);
    assert_eq!(
        x.state.desktop_target(),
        Some(desktop::Target::Bar(crate::direct::Control::Layout(
            LayoutMode::Split
        )))
    );
    x.activate(&mut old);
    x.state.handle_key_edge((X + 8).into(), Down, 70);
    x.state.handle_key_edge((X + 8).into(), Up, 71);
    if hide_third {
        // 同码再次按住，新焦点既不能从 enter 继承它，也不能收到孤立释放。
        x.state.handle_key_edge((X + 8).into(), Down, 72);
    }
    x.state.bar_pointer_button(73, ButtonState::Pressed);
    x.pump(&mut old);
    assert!(x.state.ime.has_held_keys());
    assert!(!x.state.is_split_layout());
    assert!(from.0.lock().unwrap().is_empty());
    x.state.bar_pointer_button(74, ButtonState::Released);
    x.pump(&mut next);
    x.pump(&mut old);
    assert!(x.state.is_split_layout());
    assert_eq!(old.app.events.enter_serial.is_none(), hide_third);
    assert_eq!(next.app.events.enter_serial.is_some(), hide_third);

    if !hide_third {
        // 第二格仍有焦点，输入法晚到时必须交给抓取，不能提前向原窗回退。
        assert!(from.0.lock().unwrap().is_empty());
        assert!(to.0.lock().unwrap().is_empty());
        accept_keys(&mut x, &mut old);
        assert_eq!(x.panel_events().grab, [(70, X, 1), (71, X, 0)]);
        assert!(old.app.events.key_edges.is_empty());
        return;
    }

    x.activate(&mut next);
    accept_keys(&mut x, &mut next);
    x.state.handle_key_edge((X + 8).into(), Up, 75);
    x.pump(&mut next);
    assert_eq!(*to.0.lock().unwrap(), [Edge::Enter(vec![])]);
    assert!(x.panel_events().grab.is_empty());
    assert!(next.app.events.key_edges.is_empty());
    x.state.handle_key_edge((X + 8).into(), Down, 76);
    x.state.handle_key_edge((X + 8).into(), Up, 77);
    x.pump(&mut next);
    assert_eq!(x.panel_events().grab, [(76, X, 1), (77, X, 0)]);
    assert_eq!(
        *from.0.lock().unwrap(),
        [
            Edge::Key(X, wl_keyboard::KeyState::Pressed),
            Edge::Key(X, wl_keyboard::KeyState::Released),
            Edge::Leave
        ]
    );
    assert_eq!(old.app.events.key_edges, X_EDGES);
}

#[test]
fn bar_split_hides_third_editor_after_completed_pair_and_revokes_repress() {
    bar_split_handoff(true);
}

#[test]
fn bar_split_preserves_late_grab_in_the_visible_second_editor() {
    bar_split_handoff(false);
}

// 受控协议回归。逐条核对目标应用额外绑定的 wl_keyboard 与原键盘，
// 避免最后一份掩码正确时掩盖中间多发、少发或顺序错误。每例随夹具关闭连接。
mod revoked_modifiers {
    use super::*;

    type Mask = (u32, u32, u32, u32);
    const CLEAR: Mask = (0, 0, 0, 0);

    #[derive(Debug, PartialEq)]
    enum Notice {
        Enter(u32, Vec<u8>),
        Modifiers(u32, Mask),
        Key(u32),
        Leave,
    }

    #[derive(Clone, Default)]
    struct Trace(Arc<Mutex<Vec<Notice>>>);

    impl Trace {
        fn take(&self) -> Vec<Notice> {
            std::mem::take(&mut *self.0.lock().unwrap())
        }

        fn assert_enter(&self, app: &Editor, mask: Mask) -> u32 {
            let serial = app.app.events.enter_serial.unwrap();
            assert_eq!(
                self.take(),
                [
                    Notice::Enter(serial, vec![]),
                    Notice::Modifiers(serial, mask)
                ]
            );
            assert_eq!(app.app.events.keyboard_mods, [mask]);
            assert!(app.app.events.key_edges.is_empty());
            serial
        }
    }

    impl Dispatch<wl_keyboard::WlKeyboard, Trace> for ClientEvents {
        fn event(
            _: &mut Self,
            _: &wl_keyboard::WlKeyboard,
            event: wl_keyboard::Event,
            trace: &Trace,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            let notice = match event {
                wl_keyboard::Event::Enter { serial, keys, .. } => Notice::Enter(serial, keys),
                wl_keyboard::Event::Modifiers {
                    serial,
                    mods_depressed,
                    mods_latched,
                    mods_locked,
                    group,
                    ..
                } => Notice::Modifiers(serial, (mods_depressed, mods_latched, mods_locked, group)),
                wl_keyboard::Event::Key { key, .. } => Notice::Key(key),
                wl_keyboard::Event::Leave { .. } => Notice::Leave,
                _ => return,
            };
            trace.0.lock().unwrap().push(notice);
        }
    }

    fn watch(x: &mut Exchange, next: &mut Editor) -> (Trace, wl_keyboard::WlKeyboard) {
        x.pump(next);
        assert!(next.app.events.enter_serial.is_none());
        let trace = Trace::default();
        let seat = next.app.events.seat.as_ref().unwrap();
        let keyboard = seat.get_keyboard(&next.app.queue.handle(), trace.clone());
        x.pump(next);
        assert!(trace.take().is_empty());
        next.app.events.keyboard_mods.clear();
        (trace, keyboard)
    }

    fn release_text(held: u32) {
        let mut x = late_panel();
        x.state.config.animation.enabled = false;
        alt(&mut x.state, XKB_KEY_G);
        let mut next = x.editor();
        let mut old = x.editor();
        let (trace, _keyboard) = watch(&mut x, &mut next);
        x.activate(&mut old);
        x.state.handle_key_edge((X + 8).into(), Down, 70);
        x.state.handle_key_edge((X + 8).into(), Up, 71);
        x.state.handle_key_edge((held + 8).into(), Down, 72);
        x.pump(&mut old);
        assert!(x.state.ime.has_held_keys());
        assert!(old.app.events.key_edges.is_empty());

        x.state.handle_key_edge(XKB_KEY_ALT_L.into(), Down, 73);
        x.state.handle_key_edge(XKB_KEY_1.into(), Down, 74);
        x.state.handle_key_edge(XKB_KEY_1.into(), Up, 75);
        x.state.handle_key_edge(XKB_KEY_ALT_L.into(), Up, 76);
        x.pump(&mut next);
        x.pump(&mut old);
        assert!(old.app.events.enter_serial.is_none());
        assert_eq!(old.app.events.key_edges, X_EDGES);
        trace.assert_enter(&next, CLEAR);

        // 负控。旧目标没有收到后缀 down，新目标也不能收到 up 或重复的零掩码。
        x.state.handle_key_edge((held + 8).into(), Up, 77);
        x.pump(&mut next);
        x.pump(&mut old);
        assert_eq!(trace.take(), Vec::<Notice>::new());
        assert_eq!(next.app.events.keyboard_mods, [CLEAR]);
        assert!(next.app.events.key_edges.is_empty());
        assert_eq!(old.app.events.key_edges, X_EDGES);
        // 确认新焦点仍能交付同码的新按放，不能靠丢掉后续输入达成隔离。
        x.state.handle_key_edge((held + 8).into(), Down, 78);
        x.state.handle_key_edge((held + 8).into(), Up, 79);
        x.pump(&mut next);
        assert_eq!(
            next.app.events.key_edges,
            [
                (held, wl_keyboard::KeyState::Pressed),
                (held, wl_keyboard::KeyState::Released)
            ]
        );
        assert_eq!(next.app.events.keyboard_mods, [CLEAR]);
    }

    #[test]
    fn held_h_release_does_not_repeat_the_enter_mask() {
        release_text(H);
    }

    #[test]
    fn repressed_x_release_does_not_repeat_the_enter_mask() {
        release_text(X);
    }

    #[test]
    fn grabbed_alt_release_clears_the_inherited_mask_exactly_once() {
        let mut x = Exchange::new();
        x.state.config.animation.enabled = false;
        alt(&mut x.state, XKB_KEY_G);
        let mut next = x.editor();
        let mut old = x.editor();
        let (trace, _keyboard) = watch(&mut x, &mut next);
        x.activate(&mut old);
        // 正控。此处需要经过 Seat 的真实 Alt 按下，不能让延迟的快捷键前缀
        // 替代已交给旧抓取的修饰键。切焦前直接核对服务收到的按下和掩码。
        assert!(!x.state.handle_compositor_shortcut(XKB_KEY_ALT_L, Down));
        x.state.dispatch_key(XKB_KEY_ALT_L.into(), Down, 91);
        x.pump(&mut old);
        assert_eq!(x.panel_events().grab, [(91, 56, 1)]);
        let alt_mask = *x.panel_events().grab_mods.last().unwrap();
        assert_ne!(alt_mask.0, 0);
        assert!(x.state.handle_compositor_shortcut(XKB_KEY_1, Down));
        assert!(x.state.handle_compositor_shortcut(XKB_KEY_1, Up));
        x.pump(&mut next);
        x.pump(&mut old);
        assert!(old.app.events.enter_serial.is_none());
        assert_eq!(x.panel_events().deactivated, 1);
        let enter = trace.assert_enter(&next, alt_mask);

        assert!(!x.state.handle_compositor_shortcut(XKB_KEY_ALT_L, Up));
        x.state.dispatch_key(XKB_KEY_ALT_L.into(), Up, 94);
        x.pump(&mut next);
        x.pump(&mut old);
        let after = trace.take();
        assert!(
            matches!(after.as_slice(), [Notice::Modifiers(serial, CLEAR)] if *serial != enter),
            "{after:?}"
        );
        assert_eq!(next.app.events.keyboard_mods, [alt_mask, CLEAR]);
        assert!(next.app.events.key_edges.is_empty());
        assert!(old.app.events.key_edges.is_empty());
        assert_eq!(x.panel_events().grab, [(91, 56, 1)]);
        x.state.dispatch_key((X + 8).into(), Down, 95);
        x.state.dispatch_key((X + 8).into(), Up, 96);
        x.pump(&mut next);
        assert_eq!(next.app.events.key_edges, X_EDGES);
        assert_eq!(next.app.events.keyboard_mods, [alt_mask, CLEAR]);
    }
}
