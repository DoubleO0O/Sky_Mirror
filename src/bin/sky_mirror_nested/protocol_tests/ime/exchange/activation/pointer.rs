//! 应用端用同一条 Wayland 连接、同一个事件队列记录两类设备的实际交付顺序。
//! 仅在这里绑定额外的观察资源，不改变通用测试客户端的按键或指针回调。
use super::*;
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Received {
    Key(u32, u32, wl_keyboard::KeyState),
    Button(u32, u32, wl_pointer::ButtonState),
}

#[derive(Clone, Default)]
struct Trace(Arc<Mutex<Vec<Received>>>);

impl Dispatch<wl_keyboard::WlKeyboard, Trace> for ClientEvents {
    fn event(
        _: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        trace: &Trace,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_keyboard::Event::Key {
            serial,
            key,
            state: wayland_client::WEnum::Value(edge),
            ..
        } = event
        {
            trace
                .0
                .lock()
                .unwrap()
                .push(Received::Key(serial, key, edge));
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, Trace> for ClientEvents {
    fn event(
        _: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        trace: &Trace,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_pointer::Event::Button {
            serial,
            button,
            state: wayland_client::WEnum::Value(edge),
            ..
        } = event
        {
            trace
                .0
                .lock()
                .unwrap()
                .push(Received::Button(serial, button, edge));
        }
    }
}

/// 独立资源与应用原有键盘属于同一 Seat。原键盘仍可交叉检查是否重发了边沿。
struct Observer {
    trace: Trace,
    _keyboard: wl_keyboard::WlKeyboard,
    _pointer: wl_pointer::WlPointer,
}

impl Observer {
    fn bind(editor: &Editor) -> Self {
        let seat = editor.app.events.seat.as_ref().unwrap();
        let queue = editor.app.queue.handle();
        let trace = Trace::default();
        Self {
            _keyboard: seat.get_keyboard(&queue, trace.clone()),
            _pointer: seat.get_pointer(&queue, trace.clone()),
            trace,
        }
    }

    fn events(&self) -> Vec<Received> {
        self.trace.0.lock().unwrap().clone()
    }
}

fn click(x: &mut Exchange) {
    // 与真实宿主入口一样，先取得按钮序号再给转发函数。若它需补交旧按键，
    // 则旧键的实收序号必须排在按钮之前，不能把先取得的序号照搬到补交之后。
    for (state, time) in [(ButtonState::Pressed, 83), (ButtonState::Released, 84)] {
        x.state.forward_pointer_button(ButtonEvent {
            button: BTN_LEFT,
            state,
            serial: SERIAL_COUNTER.next_serial(),
            time,
        });
    }
}

fn click_while_waiting() -> (Exchange, Editor, Observer) {
    let mut x = late_panel();
    x.state.config.animation.enabled = false;
    let mut editor = x.editor();
    let observer = Observer::bind(&editor);
    x.pump(&mut editor);
    x.state.move_pointer((100., 100.).into(), 70);
    x.pump(&mut editor);
    let pointer = x.state.seat.get_pointer().unwrap();
    assert_eq!(
        pointer.current_focus().unwrap().client().unwrap().id(),
        editor.app.server_id
    );
    x.activate(&mut editor);
    x.key(&mut editor);
    assert!(observer.events().is_empty(), "准备阶段首键未处于交接中");
    assert!(editor.app.events.key_edges.is_empty());
    click(&mut x);
    x.pump(&mut editor);
    (x, editor, observer)
}

#[test]
fn same_surface_pointer_down_follows_held_keys_and_their_serials() {
    let (mut x, mut editor, observer) = click_while_waiting();
    let events = observer.events();
    let [
        Received::Key(down, 45, wl_keyboard::KeyState::Pressed),
        Received::Key(up, 45, wl_keyboard::KeyState::Released),
        Received::Button(press, BTN_LEFT, wl_pointer::ButtonState::Pressed),
        Received::Button(release, BTN_LEFT, wl_pointer::ButtonState::Released),
    ] = events.as_slice()
    else {
        panic!("同窗点击越过了先前输入或按放不完整 {events:?}");
    };
    // 其它并行测试也会分配全局 serial，只要求回绕意义上的严格递增，不要求相邻。
    for (earlier, later) in [(*down, *up), (*up, *press), (*press, *release)] {
        assert!(
            (1..(1u32 << 31)).contains(&later.wrapping_sub(earlier)),
            "实收序号倒退 {events:?}"
        );
    }
    assert_eq!(editor.app.events.key_edges, X_EDGES);
    accept_keys(&mut x, &mut editor);
    assert!(
        x.panel_events().grab.is_empty(),
        "新抓取重新收到已回退的文本"
    );
    assert_eq!(observer.events(), events);
}

#[test]
fn click_serial_still_opens_the_menu_after_the_editor_disables_input() {
    let (mut x, mut editor, observer) = click_while_waiting();
    let serial = observer
        .events()
        .into_iter()
        .find_map(|e| match e {
            Received::Button(serial, BTN_LEFT, wl_pointer::ButtonState::Pressed) => Some(serial),
            _ => None,
        })
        .expect("应用未收到按钮按下");
    // 应用处理点击后结束编辑，再用刚实收的按钮 serial 发起菜单抓取。
    // 若旧文本在 disable 时才补发，其 serial 会覆盖合法的菜单凭据。
    editor.input.disable();
    editor.input.commit();
    x.pump(&mut editor);
    assert_eq!(editor.app.events.key_edges, X_EDGES);
    let qh = editor.app.queue.handle();
    let pos = editor
        .app
        .events
        .shell
        .as_ref()
        .unwrap()
        .create_positioner(&qh, ());
    pos.set_size(64, 24);
    pos.set_anchor_rect(4, 4, 20, 12);
    let (surface, role) = editor.app.xdg_surface();
    let popup = role.get_popup(Some(&editor.role), &pos, &qh, ());
    popup.grab(editor.app.events.seat.as_ref().unwrap(), serial);
    surface.commit();
    x.pump(&mut editor);
    assert!(x.state.seat.get_keyboard().unwrap().has_grab(serial.into()));
    assert!(x.state.seat.get_pointer().unwrap().has_grab(serial.into()));
    assert!(x.panel_events().grab.is_empty());
    popup.destroy();
    x.pump(&mut editor);
    assert!(x.state.popup_owner().is_none());
}

#[test]
fn switching_slots_before_pointer_delivery_cannot_transfer_a_held_key() {
    let mut x = late_panel();
    x.state.config.animation.enabled = false;
    alt(&mut x.state, XKB_KEY_G);
    let mut first = x.editor();
    let observer = Observer::bind(&first);
    let mut second = x.editor();
    x.pump(&mut first);
    x.activate(&mut second);
    x.key(&mut second);
    x.state
        .dispatch_key((35u32 + 8).into(), KeyState::Pressed, 79);
    x.pump(&mut second);
    assert!(second.app.events.key_edges.is_empty());

    // 复用 handle_input 中不同格位按下的顺序，命中后先切 Core 和 Seat 焦点，
    // 再转发物理按钮。不能把第二窗口的旧文本补到新按钮目标。
    let point = (100., 100.).into();
    x.state.move_pointer(point, 80);
    let slot = x.state.slot_at(point).unwrap();
    assert_ne!(slot, x.state.core.compositor.focus.slot);
    let pointer = x.state.seat.get_pointer().unwrap();
    assert_eq!(
        pointer.current_focus().unwrap().client().unwrap().id(),
        first.app.server_id
    );
    x.state.core.dispatch_action(Action::FocusSlot(slot));
    x.state.sync_layout_and_configure();
    click(&mut x);
    x.pump(&mut first);
    x.pump(&mut second);
    assert!(first.app.events.enter_serial.is_some());
    assert!(second.app.events.enter_serial.is_none());
    assert!(matches!(
        observer.events().as_slice(),
        [
            Received::Button(_, BTN_LEFT, wl_pointer::ButtonState::Pressed),
            Received::Button(_, BTN_LEFT, wl_pointer::ButtonState::Released)
        ]
    ));
    x.activate(&mut first);
    accept_keys(&mut x, &mut first);
    x.state
        .dispatch_key((35u32 + 8).into(), KeyState::Released, 85);
    x.pump(&mut first);
    assert!(first.app.events.key_edges.is_empty());
    assert!(
        x.panel_events().grab.is_empty(),
        "旧窗口文本或孤立释放进入新抓取"
    );

    // 正向校验新焦点的输入仍畅通，排除把全体按键吞掉造成的假阴性。
    x.state
        .dispatch_key((45u32 + 8).into(), KeyState::Pressed, 86);
    x.state
        .dispatch_key((45u32 + 8).into(), KeyState::Released, 87);
    x.pump(&mut first);
    assert_eq!(x.panel_events().grab, [(86, 45, 1), (87, 45, 0)]);
    assert!(first.app.events.key_edges.is_empty());
}

#[cfg(feature = "smithay-session")]
mod cross_slot;
