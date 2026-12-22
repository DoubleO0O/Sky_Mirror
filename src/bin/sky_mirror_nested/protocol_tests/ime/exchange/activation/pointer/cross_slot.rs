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
