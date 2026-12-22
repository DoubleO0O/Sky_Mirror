//! 测试设备只替代物理按钮和滚动源。走实际 handle_input、Seat 和客户端协议，
//! 不从合成器内部状态推断客户收到的键或修饰掩码。图像仍沿用父模块的受控入口。
use super::*;
use smithay::backend::{
    input::{AxisRelativeDirection, AxisSource, Event, UnusedEvent},
    winit::WinitVirtualDevice,
};
use std::sync::{Arc, Mutex};
use wayland_client::WEnum::Value;

/// Winit 的事件构造字段是私有的。只实现两个被测类型，其他事件不可构造。
struct Mouse;

impl InputBackend for Mouse {
    type Device = WinitVirtualDevice;
    type PointerButtonEvent = Sample<(u32, ButtonState)>;
    type PointerAxisEvent = Sample<(Axis, f64)>;
    type KeyboardKeyEvent = UnusedEvent;
    type PointerMotionEvent = UnusedEvent;
    type PointerMotionAbsoluteEvent = UnusedEvent;
    type GestureSwipeBeginEvent = UnusedEvent;
    type GestureSwipeUpdateEvent = UnusedEvent;
    type GestureSwipeEndEvent = UnusedEvent;
    type GesturePinchBeginEvent = UnusedEvent;
    type GesturePinchUpdateEvent = UnusedEvent;
    type GesturePinchEndEvent = UnusedEvent;
    type GestureHoldBeginEvent = UnusedEvent;
    type GestureHoldEndEvent = UnusedEvent;
    type TouchDownEvent = UnusedEvent;
    type TouchUpEvent = UnusedEvent;
    type TouchMotionEvent = UnusedEvent;
    type TouchCancelEvent = UnusedEvent;
    type TouchFrameEvent = UnusedEvent;
    type TabletToolAxisEvent = UnusedEvent;
    type TabletToolProximityEvent = UnusedEvent;
    type TabletToolTipEvent = UnusedEvent;
    type TabletToolButtonEvent = UnusedEvent;
    type SwitchToggleEvent = UnusedEvent;
    type SpecialEvent = UnusedEvent;
}

struct Sample<T>(u32, T);

impl<T> Event<Mouse> for Sample<T> {
    fn time(&self) -> u64 {
        u64::from(self.0) * 1000
    }

    fn device(&self) -> WinitVirtualDevice {
        WinitVirtualDevice
    }
}

impl PointerButtonEvent<Mouse> for Sample<(u32, ButtonState)> {
    fn button_code(&self) -> u32 {
        self.1.0
    }

    fn state(&self) -> ButtonState {
        self.1.1
    }
}

impl PointerAxisEvent<Mouse> for Sample<(Axis, f64)> {
    fn amount(&self, _: Axis) -> Option<f64> {
        None
    }

    fn amount_v120(&self, axis: Axis) -> Option<f64> {
        let (target, value) = self.1;
        Some(if axis == target { value } else { 0.0 })
    }

    fn source(&self) -> AxisSource {
        AxisSource::Wheel
    }

    fn relative_direction(&self, _: Axis) -> AxisRelativeDirection {
        AxisRelativeDirection::Identical
    }
}

#[derive(Debug, PartialEq)]
enum Receipt {
    Button(wl_pointer::ButtonState),
    OtherButton(u32, wl_pointer::ButtonState),
    Axis(wl_pointer::Axis, f64),
}

/// 单次按钮或滚轮回调发生时客户端已知的修饰状态。每个私有连接单独记录。
#[derive(Clone, Default)]
struct Trace(Arc<Mutex<Vec<(Receipt, u32)>>>);

impl Dispatch<wl_pointer::WlPointer, Trace> for ClientEvents {
    fn event(
        state: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        trace: &Trace,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let observed = match event {
            wl_pointer::Event::Button {
                state: Value(edge),
                button: BTN_LEFT,
                ..
            } => Receipt::Button(edge),
            wl_pointer::Event::Button {
                state: Value(edge),
                button,
                ..
            } => Receipt::OtherButton(button, edge),
            wl_pointer::Event::Axis {
                axis: Value(axis),
                value,
                ..
            } => Receipt::Axis(axis, value),
            _ => return,
        };
        let depressed = state.keyboard_mods.last().map_or(0, |m| m.0);
        trace.0.lock().unwrap().push((observed, depressed));
    }
}

impl Scene {
    fn flush_mouse(&mut self) {
        for app in &mut self.clients {
            app.pump(&mut self.display, &mut self.state);
        }
    }

    fn mouse(&mut self, client: usize, at: (f64, f64)) -> Trace {
        let trace = Trace::default();
        let app = &self.clients[client];
        let qh = app.queue.handle();
        app.events
            .seat
            .as_ref()
            .unwrap()
            .get_pointer(&qh, trace.clone());
        self.flush_mouse();
        self.time += 1;
        self.state.move_pointer(at.into(), self.time);
        self.flush_mouse();
        trace
    }

    fn button(&mut self, edge: ButtonState) {
        self.coded_button(BTN_LEFT, edge);
    }

    fn coded_button(&mut self, code: u32, edge: ButtonState) {
        self.time += 1;
        self.state
            .handle_input::<Mouse>(SmithayInputEvent::PointerButton {
                event: Sample(self.time, (code, edge)),
            });
        self.flush_mouse();
    }

    fn scroll(&mut self, axis: Axis, units: f64) {
        self.time += 1;
        self.state
            .handle_input::<Mouse>(SmithayInputEvent::PointerAxis {
                event: Sample(self.time, (axis, units)),
            });
        self.flush_mouse();
    }
}

#[test]
fn client_click_and_horizontal_wheel_see_alt_before_their_first_event() {
    use wl_pointer::{Axis::HorizontalScroll, ButtonState as Edge};
    let mut scene = Scene::new(1);
    let trace = scene.mouse(0, (100., 100.));
    for wheel in [true, false] {
        scene.send(&[(XKB_KEY_ALT_L, Down)]);
        if wheel {
            scene.scroll(Axis::Horizontal, -120.);
        } else {
            scene.button(ButtonState::Pressed);
            scene.button(ButtonState::Released);
        }
        scene.send(&[(XKB_KEY_ALT_L, Up)]);
    }
    let events = &scene.clients[0].events;
    let alt = events.keyboard_mods.first().unwrap().0;
    assert_ne!(alt, 0);
    assert_eq!(events.keyboard_mods.last().unwrap().0, 0);
    assert_eq!(events.key_edges, [(56, Pressed), (56, Released)].repeat(2));
    assert_eq!(
        *trace.0.lock().unwrap(),
        [
            (Receipt::Axis(HorizontalScroll, -15.), alt),
            (Receipt::Button(Edge::Pressed), alt),
            (Receipt::Button(Edge::Released), alt),
        ]
    );
}

#[test]
fn alt_click_changing_slots_drops_old_prefix_before_delivering_the_button() {
    use wl_pointer::ButtonState as Edge;
    let mut scene = Scene::new(2);
    let trace = scene.mouse(0, (100., 100.));
    assert_eq!(scene.state.core.compositor.focus.slot, 1);
    scene.send(&[(XKB_KEY_ALT_L, Down)]);
    scene.button(ButtonState::Pressed);
    scene.button(ButtonState::Released);
    scene.send(&[(XKB_KEY_ALT_L, Up)]);
    scene.expect_plain_x(0);
    assert_eq!(
        *trace.0.lock().unwrap(),
        [
            (Receipt::Button(Edge::Pressed), 0),
            (Receipt::Button(Edge::Released), 0),
        ]
    );
}

#[test]
fn empty_grid_cell_cannot_turn_alt_click_into_a_menu_tap() {
    let mut scene = Scene::new(1);
    let trace = scene.mouse(0, (600., 450.));
    assert!(
        scene
            .state
            .seat
            .get_pointer()
            .unwrap()
            .current_focus()
            .is_none()
    );
    assert!(scene.state.slot_at(scene.state.pointer_location).is_none());
    scene.send(&[(XKB_KEY_ALT_L, Down)]);
    scene.button(ButtonState::Pressed);
    scene.button(ButtonState::Released);
    scene.send(&[(XKB_KEY_ALT_L, Up)]);
    assert!(trace.0.lock().unwrap().is_empty());
    scene.expect_plain_x(0);
}

#[test]
fn empty_grid_cell_cannot_turn_alt_wheel_into_a_menu_tap() {
    let mut scene = Scene::new(1);
    let trace = scene.mouse(0, (600., 450.));
    assert!(
        scene
            .state
            .seat
            .get_pointer()
            .unwrap()
            .current_focus()
            .is_none()
    );
    scene.send(&[(XKB_KEY_ALT_L, Down)]);
    scene.scroll(Axis::Horizontal, 120.);
    scene.send(&[(XKB_KEY_ALT_L, Up)]);
    assert!(trace.0.lock().unwrap().is_empty());
    scene.expect_plain_x(0);
}

#[test]
fn scroll_cooldown_and_stop_consume_alt_even_when_the_focused_card_does_not_change() {
    let mut scene = Scene::new(1);
    let trace = scene.mouse(0, (100., 100.));
    scene.state.config.animation.scroll_cooldown_ms = 10_000;
    let recent = Instant::now();
    scene.state.last_scroll_flip = Some(recent);
    scene.send(&[(XKB_KEY_ALT_L, Down)]);
    scene.scroll(Axis::Vertical, -120.);
    scene.scroll(Axis::Vertical, 0.);
    scene.send(&[(XKB_KEY_ALT_L, Up)]);
    assert_eq!(scene.state.last_scroll_flip, Some(recent));
    assert!(trace.0.lock().unwrap().is_empty());
    scene.expect_plain_x(0);
}

#[test]
fn alt_wheel_switches_the_card_before_the_next_key() {
    let mut scene = Scene::new(2);
    scene.state.config.animation.enabled = false;
    assert!(scene.state.core.move_focused_window_to_slot(0));
    scene.state.sync_layout_and_configure();
    let trace = scene.mouse(0, (100., 100.));
    assert!(scene.clients[1].events.enter_serial.is_some());
    scene.send(&[(XKB_KEY_ALT_R, Down)]);
    scene.scroll(Axis::Vertical, 120.);
    scene.send(&[(XKB_KEY_ALT_R, Up)]);
    assert!(scene.state.last_scroll_flip.is_some());
    assert!(trace.0.lock().unwrap().is_empty());
    scene.expect_plain_x(0);
}

#[cfg(feature = "smithay-session")]
#[test]
fn pause_retires_held_keys_and_a_click_before_the_next_lease() {
    let mut scene = Scene::new(1);
    let trace = scene.mouse(0, (100., 100.));
    scene.send(&[(XKB_KEY_ALT_L, Down)]);
    scene.button(ButtonState::Pressed);
    assert!(scene.state.seat.get_pointer().unwrap().is_grabbed());
    assert_eq!(trace.0.lock().unwrap().len(), 1);
    scene.send(&[(XKB_KEY_F, Down)]);
    scene.state.pause_seat();
    scene.flush_mouse();
    let keyboard = scene.state.seat.get_keyboard().unwrap();
    assert!(keyboard.current_focus().is_none());
    assert!(keyboard.pressed_keys().is_empty());
    assert_eq!(keyboard.modifier_state().serialized.depressed, 0);
    assert!(!scene.state.seat.get_pointer().unwrap().is_grabbed());
    assert!(scene.state.forwarded_buttons.is_empty());
    let old_edges = scene.clients[0].events.key_edges.len();
    let old_clicks = trace.0.lock().unwrap().len();
    scene.state.restore_host_focus();
    scene.send(&[(XKB_KEY_F, Up), (XKB_KEY_ALT_L, Up)]);
    scene.button(ButtonState::Released);
    assert_eq!(trace.0.lock().unwrap().len(), old_clicks);
    scene.send(&[(X, Down), (X, Up)]);
    let app = &scene.clients[0].events;
    assert_eq!(app.key_edges[old_edges..], [(45, Pressed), (45, Released)]);
    assert_eq!(app.keyboard_mods.last().unwrap().0, 0);
}

#[test]
fn two_application_chords_can_follow_one_layout_command_while_alt_is_held() {
    let mut scene = Scene::new(1);
    scene.send(&[(XKB_KEY_ALT_L, Down), (XKB_KEY_G, Down), (XKB_KEY_G, Up)]);
    for _ in 0..2 {
        scene.send(&[(X, Down), (X, Up)]);
    }
    scene.send(&[(XKB_KEY_ALT_L, Up)]);
    let events = &scene.clients[0].events;
    assert_eq!(
        events.key_edges,
        [
            (56, Pressed),
            (45, Pressed),
            (45, Released),
            (45, Pressed),
            (45, Released),
            (56, Released),
        ]
    );
    let alt = events.keyboard_mods.first().unwrap().0;
    assert_ne!(alt, 0);
    for edge in [2, 4] {
        let count = events
            .keyboard_timeline
            .iter()
            .find(|t| t.0 == edge)
            .unwrap()
            .1;
        assert_ne!(count, 0);
        assert_eq!(events.keyboard_mods[count - 1].0, alt);
    }
    assert_eq!(events.keyboard_mods.last().unwrap().0, 0);
}

#[test]
fn horizontal_wheel_over_another_client_cannot_open_the_focused_clients_menu() {
    // 指针在 A、键盘在 B。滚动不能换焦，也不能给 B 一次没有对应滚动的 Alt 单击。
    let mut scene = Scene::new(2);
    let trace = scene.mouse(0, (100., 100.));
    assert_eq!(scene.state.core.compositor.focus.slot, 1);
    let focus = scene
        .state
        .seat
        .get_pointer()
        .unwrap()
        .current_focus()
        .unwrap();
    assert_eq!(focus.client().unwrap().id(), scene.clients[0].server_id);
    scene.send(&[(XKB_KEY_ALT_L, Down)]);
    scene.scroll(Axis::Horizontal, 120.);
    scene.send(&[(XKB_KEY_ALT_L, Up)]);
    assert_eq!(
        *trace.0.lock().unwrap(),
        [(Receipt::Axis(wl_pointer::Axis::HorizontalScroll, 15.), 0)]
    );
    scene.expect_plain_x(1);
}

#[test]
fn dragging_the_divider_consumes_alt_without_sending_a_button_to_a_window() {
    let mut scene = Scene::new(2);
    scene.state.core.dispatch_action(Action::SetLayoutSplit);
    scene.state.sync_layout_and_configure();
    let left = scene.mouse(0, (100., 120.));
    let right = scene.mouse(1, (400., 120.));
    let previous = scene.state.current_split_ratio();
    assert_eq!(scene.state.core.compositor.focus.slot, 1);
    scene.send(&[(XKB_KEY_ALT_R, Down)]);
    scene.button(ButtonState::Pressed);
    assert!(scene.state.dragging_divider);
    scene.time += 1;
    scene.state.move_pointer((510., 120.).into(), scene.time);
    scene.button(ButtonState::Released);
    assert!(!scene.state.dragging_divider);
    assert!(scene.state.current_split_ratio() > previous);
    scene.send(&[(XKB_KEY_ALT_R, Up)]);
    assert!(left.0.lock().unwrap().is_empty());
    assert!(right.0.lock().unwrap().is_empty());
    scene.expect_plain_x(1);
}

#[test]
fn stray_pointer_release_does_not_flush_a_consumed_prefix() {
    // 无主人的尾释放不属于应用，也不应取得新的键盘抓取序号。
    let mut scene = Scene::new(1);
    let trace = scene.mouse(0, (100., 100.));
    scene.send(&[(XKB_KEY_ALT_L, Down), (XKB_KEY_F, Down), (XKB_KEY_F, Up)]);
    scene.button(ButtonState::Released);
    scene.send(&[(XKB_KEY_ALT_L, Up)]);
    assert!(trace.0.lock().unwrap().is_empty());
    scene.expect_plain_x(0);
}

/// 复用真实客户端连接，只替换物理鼠标。每轮退出时 Scene 释放窗口和连接。
fn start_split_drag(alt_before_button: bool) -> (Scene, Trace, Trace) {
    let mut scene = Scene::new(2);
    scene.state.core.dispatch_action(Action::SetLayoutSplit);
    scene.state.sync_layout_and_configure();
    let left = scene.mouse(0, (100., 120.));
    let right = scene.mouse(1, (400., 120.));
    assert_eq!(scene.state.core.compositor.focus.slot, 1);
    if alt_before_button {
        scene.send(&[(XKB_KEY_ALT_L, Down)]);
    }
    scene.button(ButtonState::Pressed);
    assert!(scene.state.dragging_divider);
    if !alt_before_button {
        scene.send(&[(XKB_KEY_ALT_L, Down)]);
    }
    let previous = scene.state.current_split_ratio();
    scene.time += 1;
    scene.state.move_pointer((510., 120.).into(), scene.time);
    scene.flush_mouse();
    assert!(scene.state.current_split_ratio() > previous);
    (scene, left, right)
}

#[test]
fn alt_held_during_split_resize_is_consumed_in_either_release_order() {
    // 准备与执行。先抓住分隔条，再按 Alt 并实际改变比例。两轮只交换释放顺序。
    for alt_first in [false, true] {
        let (mut scene, left, right) = start_split_drag(false);
        if alt_first {
            scene.send(&[(XKB_KEY_ALT_L, Up)]);
            assert!(scene.state.dragging_divider);
        }
        scene.button(ButtonState::Released);
        assert!(!scene.state.dragging_divider);
        assert_eq!(scene.state.divider_drag_button, None);
        if !alt_first {
            scene.send(&[(XKB_KEY_ALT_L, Up)]);
        }
        // 若拖动只在按钮释放时消费前缀，先松 Alt 会泄漏裸按放。两窗都不能收到按钮。
        assert!(left.0.lock().unwrap().is_empty());
        assert!(right.0.lock().unwrap().is_empty());
        scene.expect_plain_x(1);
    }
}

#[test]
fn split_drag_release_cannot_consume_shift_pressed_after_the_last_resize() {
    // 准备。Alt 已参与抓取和改比例。最后一次改比例后才按的 Shift 不属于这次操作。
    let (mut scene, left, right) = start_split_drag(true);
    scene.send(&[(XKB_KEY_SHIFT_L, Down), (XKB_KEY_ALT_L, Up)]);
    assert!(scene.state.dragging_divider);
    scene.button(ButtonState::Released);
    assert!(!scene.state.dragging_divider);
    assert_eq!(scene.state.divider_drag_button, None);
    scene.send(&[(XKB_KEY_SHIFT_L, Up), (X, Down), (X, Up)]);

    // 再次消费会吞掉 Shift 两沿。检查客户端的实收顺序和 x 按下前的修饰状态。
    assert!(left.0.lock().unwrap().is_empty());
    assert!(right.0.lock().unwrap().is_empty());
    assert!(scene.clients[0].events.key_edges.is_empty());
    let events = &scene.clients[1].events;
    assert_eq!(
        events.key_edges,
        [(42, Pressed), (42, Released), (45, Pressed), (45, Released)]
    );
    let &(_, count) = events
        .keyboard_timeline
        .iter()
        .find(|&&(n, _)| n == 3)
        .unwrap();
    assert!(count > 0);
    assert_eq!(events.keyboard_mods[count - 1], (0, 0, 0, 0));
}

#[cfg(feature = "smithay-session")]
#[test]
fn desktop_help_scroll_never_delivers_a_bare_alt_to_the_obscured_editor() {
    for axis in [Axis::Vertical, Axis::Horizontal] {
        let mut scene = Scene::new(1);
        scene.state.desktop = Some(desktop::Desktop::default());
        scene.state.set_direct_help(true);
        assert!(scene.state.help_visible);
        // 帮助已开启后才按 Alt。覆盖滚动本身被面板截住但松键仍会触发菜单的路径。
        scene.send(&[(XKB_KEY_ALT_L, Down)]);
        scene.scroll(axis, -120.);
        scene.send(&[(XKB_KEY_ALT_L, Up)]);
        assert!(scene.state.help_visible);
        scene.state.set_direct_help(false);
        scene.expect_plain_x(0);
    }
}

#[cfg(feature = "smithay-session")]
#[test]
fn desktop_help_axis_stop_alone_does_not_consume_a_new_alt_tap() {
    let mut scene = Scene::new(1);
    scene.state.desktop = Some(desktop::Desktop::default());
    scene.state.set_direct_help(true);
    // 旧滚动的结束通知没有新位移，不能冒充本轮按下的 Alt 组合。
    scene.send(&[(XKB_KEY_ALT_L, Down)]);
    scene.scroll(Axis::Vertical, 0.);
    scene.send(&[(XKB_KEY_ALT_L, Up)]);
    assert_eq!(
        scene.clients[0].events.key_edges,
        [(56, Pressed), (56, Released)]
    );
}

/// 每个场景使用独立的真实协议客户端和 Seat。按钮来自测试设备，随场景释放。
/// 选择没有启动动作的顶栏背景或帮助遮罩，不依赖应用进程和渲染时序。
#[cfg(feature = "smithay-session")]
fn press_desktop_background(help: bool, alt_first: bool) -> (Scene, Trace) {
    let mut scene = Scene::new(1);
    scene.state.desktop = Some(desktop::Desktop::default());
    scene.state.sync_layout_and_configure();
    scene.state.set_direct_help(help);
    let trace = scene.mouse(0, (10., if help { 100. } else { 10. }));
    let expected = if help {
        desktop::Target::Backdrop
    } else {
        desktop::Target::Bar(crate::direct::Control::Background)
    };
    assert_eq!(scene.state.desktop_target(), Some(expected));
    if alt_first {
        scene.send(&[(XKB_KEY_ALT_L, Down)]);
    }
    scene.button(ButtonState::Pressed);
    assert!(!scene.state.desktop.as_ref().unwrap().pointer_idle());
    (scene, trace)
}

#[cfg(feature = "smithay-session")]
#[test]
fn desktop_click_keeps_a_later_shift_without_replaying_either_alt() {
    const LEFT: u32 = XKB_KEY_ALT_L;
    const RIGHT: u32 = XKB_KEY_ALT_R;
    const SHIFT: u32 = XKB_KEY_SHIFT_L;
    // 左 Alt 用于桌面点击，Shift 在按钮按下后加入。若又按右 Alt，
    // 两个已消费的按键不再连续。把按钮释放插入每种松键次序的所有间隙。
    for releases in [
        &[LEFT, SHIFT][..],
        &[SHIFT, LEFT],
        &[SHIFT, RIGHT, LEFT],
        &[SHIFT, LEFT, RIGHT],
        &[LEFT, SHIFT, RIGHT],
        &[LEFT, RIGHT, SHIFT],
        &[RIGHT, LEFT, SHIFT],
        &[RIGHT, SHIFT, LEFT],
    ] {
        for help in [false, true] {
            for split in 0..=releases.len() {
                let (mut scene, trace) = press_desktop_background(help, true);
                scene.send(&[(SHIFT, Down)]);
                if releases.contains(&RIGHT) {
                    scene.send(&[(RIGHT, Down)]);
                }
                let (before, after) = releases.split_at(split);
                for &code in before {
                    scene.send(&[(code, Up)]);
                }
                scene.button(ButtonState::Released);
                for &code in after {
                    scene.send(&[(code, Up)]);
                }
                scene.send(&[(X, Down), (X, Up)]);

                // 桌面持有完整点击，客户端只收 Shift 和无修饰的 x，Seat 没有残留。
                assert!(!scene.state.help_visible);
                assert!(scene.state.desktop.as_ref().unwrap().pointer_idle());
                assert!(trace.0.lock().unwrap().is_empty());
                let events = &scene.clients[0].events;
                assert_eq!(
                    events.key_edges,
                    [(42, Pressed), (42, Released), (45, Pressed), (45, Released)],
                    "帮助遮罩={help}，按钮松开前={before:?}，之后={after:?}"
                );
                assert_eq!(events.keyboard_mods.last().unwrap().0, 0);
                assert!(
                    scene
                        .state
                        .seat
                        .get_keyboard()
                        .unwrap()
                        .pressed_keys()
                        .is_empty()
                );
            }
        }
    }
}

#[cfg(feature = "smithay-session")]
#[test]
fn desktop_button_alone_neither_delays_shift_nor_leaks_a_late_alt_tap() {
    for alt_first in [false, true] {
        let (mut scene, trace) = press_desktop_background(false, false);
        // 没有 Alt 前缀，Shift 必须在鼠标松开以前到达。
        scene.send(&[(XKB_KEY_SHIFT_L, Down)]);
        assert_eq!(scene.clients[0].events.key_edges, [(42, Pressed)]);
        scene.button(ButtonState::Released);
        scene.send(&[(XKB_KEY_SHIFT_L, Up)]);

        // 顶栏接管按钮后才按的右 Alt，不能因任一释放顺序唤起底窗菜单。
        scene.button(ButtonState::Pressed);
        scene.send(&[(XKB_KEY_ALT_R, Down)]);
        if alt_first {
            scene.send(&[(XKB_KEY_ALT_R, Up)]);
        }
        scene.button(ButtonState::Released);
        if !alt_first {
            scene.send(&[(XKB_KEY_ALT_R, Up)]);
        }
        assert!(trace.0.lock().unwrap().is_empty());
        assert_eq!(
            scene.clients[0].events.key_edges,
            [(42, Pressed), (42, Released)]
        );
        assert_eq!(scene.clients[0].events.keyboard_mods.last().unwrap().0, 0);
    }
}

#[cfg(feature = "smithay-session")]
#[test]
fn a_still_held_desktop_alt_can_modify_x_after_a_separate_shift_tap() {
    let (mut scene, trace) = press_desktop_background(false, true);
    scene.send(&[(XKB_KEY_SHIFT_L, Down)]);
    scene.button(ButtonState::Released);
    scene.send(&[(XKB_KEY_SHIFT_L, Up)]);
    assert_eq!(
        scene.clients[0].events.key_edges,
        [(42, Pressed), (42, Released)]
    );

    // 单独的 Shift 不能提前重放 Alt，也不能吞掉随后真实的 Alt+x。
    scene.send(&[(X, Down), (X, Up), (XKB_KEY_ALT_L, Up)]);
    assert!(trace.0.lock().unwrap().is_empty());
    let events = &scene.clients[0].events;
    assert_eq!(
        events.key_edges,
        [
            (42, Pressed),
            (42, Released),
            (56, Pressed),
            (45, Pressed),
            (45, Released),
            (56, Released),
        ]
    );
    let &(_, n) = events
        .keyboard_timeline
        .iter()
        .find(|&&(edge, _)| edge == 4)
        .unwrap();
    assert_eq!(events.keyboard_mods[n - 1].0, 8);
    assert_eq!(events.keyboard_mods.last().unwrap().0, 0);
}

const BTN_RIGHT: u32 = 0x111;

#[test]
fn chorded_click_keeps_keyboard_with_the_client_receiving_both_buttons() {
    use wl_pointer::ButtonState as Edge;

    // 两个独立连接。首次左键按下选择 A，并保有其隐式抓取。
    let mut scene = Scene::new(2);
    scene.state.config.animation.enabled = false;
    let a = scene.mouse(0, (100., 100.));
    let b = scene.mouse(1, (100., 100.));
    scene.button(ButtonState::Pressed);
    assert_eq!(scene.state.core.compositor.focus.slot, 0);
    let pointer = scene.state.seat.get_pointer().unwrap();
    assert!(pointer.is_grabbed());
    let owner = pointer.current_focus().unwrap();
    assert_eq!(owner.client().unwrap().id(), scene.clients[0].server_id);

    // 跨窗拖动时再按右键。记录客户实际收到的按放与文本，不只检查 Core。
    scene.time += 1;
    scene.state.move_pointer((600., 100.).into(), scene.time);
    scene.flush_mouse();
    assert_eq!(scene.state.slot_at((600., 100.).into()), Some(1));
    assert_eq!(pointer.current_focus().as_ref(), Some(&owner));
    scene.coded_button(BTN_RIGHT, ButtonState::Pressed);
    let during = scene.state.core.compositor.focus.slot;
    scene.send(&[(X, Down), (X, Up)]);
    scene.coded_button(BTN_RIGHT, ButtonState::Released);
    scene.button(ButtonState::Released);

    // 最后松开才交还指针。下一次独立点击不需再移动，B 必须可以正常收键。
    assert!(!pointer.is_grabbed());
    assert!(scene.state.forwarded_buttons.is_empty());
    scene.button(ButtonState::Pressed);
    scene.button(ButtonState::Released);
    const Y: u32 = 21 + 8;
    scene.send(&[(Y, Down), (Y, Up)]);
    assert_eq!(
        *a.0.lock().unwrap(),
        [
            (Receipt::Button(Edge::Pressed), 0),
            (Receipt::OtherButton(BTN_RIGHT, Edge::Pressed), 0),
            (Receipt::OtherButton(BTN_RIGHT, Edge::Released), 0),
            (Receipt::Button(Edge::Released), 0),
        ]
    );
    assert_eq!(
        *b.0.lock().unwrap(),
        [
            (Receipt::Button(Edge::Pressed), 0),
            (Receipt::Button(Edge::Released), 0)
        ]
    );
    let keys = |i: usize| scene.clients[i].events.key_edges.as_slice();
    assert_eq!(
        (during, keys(0), keys(1)),
        (
            0,
            &[(45, Pressed), (45, Released)][..],
            &[(21, Pressed), (21, Released)][..]
        )
    );
    assert_eq!(scene.state.core.compositor.focus.slot, 1);
}

#[test]
fn chorded_click_cannot_start_a_divider_drag_inside_an_application_grab() {
    use wl_pointer::ButtonState as Edge;

    // A 持有右键。左键恰好在分隔条按下，仍归同一个隐式抓取。
    let mut scene = Scene::new(2);
    scene.state.config.animation.enabled = false;
    scene.state.core.dispatch_action(Action::SetLayoutSplit);
    scene.state.sync_layout_and_configure();
    let a = scene.mouse(0, (100., 120.));
    let b = scene.mouse(1, (100., 120.));
    scene.coded_button(BTN_RIGHT, ButtonState::Pressed);
    assert!(scene.state.seat.get_pointer().unwrap().is_grabbed());
    let before = scene.state.current_split_ratio();
    scene.time += 1;
    scene.state.move_pointer((400., 120.).into(), scene.time);
    scene.button(ButtonState::Pressed);
    let captured = scene.state.dragging_divider;
    scene.time += 1;
    scene.state.move_pointer((510., 120.).into(), scene.time);
    scene.button(ButtonState::Released);
    scene.coded_button(BTN_RIGHT, ButtonState::Released);

    // 同一段移动应只供原客户使用。普通拖分隔条由既有相同位置的正控覆盖。
    assert_eq!(
        (
            captured,
            scene.state.current_split_ratio(),
            a.0.lock().unwrap().as_slice()
        ),
        (
            false,
            before,
            &[
                (Receipt::OtherButton(BTN_RIGHT, Edge::Pressed), 0),
                (Receipt::Button(Edge::Pressed), 0),
                (Receipt::Button(Edge::Released), 0),
                (Receipt::OtherButton(BTN_RIGHT, Edge::Released), 0),
            ][..]
        )
    );
    assert!(b.0.lock().unwrap().is_empty());
    assert!(scene.state.forwarded_buttons.is_empty());
    assert!(!scene.state.seat.get_pointer().unwrap().is_grabbed());
    scene.expect_plain_x(0);
}

#[test]
fn chorded_click_releasing_the_first_button_keeps_alt_and_the_second_with_a() {
    use wl_pointer::ButtonState as Edge;

    // A 按住左键后才按 Alt。越过 B 追加右键，并先松开最早按下的左键。
    let mut scene = Scene::new(2);
    scene.state.config.animation.enabled = false;
    let a = scene.mouse(0, (100., 100.));
    let b = scene.mouse(1, (100., 100.));
    scene.button(ButtonState::Pressed);
    let pointer = scene.state.seat.get_pointer().unwrap();
    let owner = pointer.current_focus().unwrap();
    assert_eq!(owner.client().unwrap().id(), scene.clients[0].server_id);
    scene.send(&[(XKB_KEY_ALT_L, Down)]);
    scene.time += 1;
    scene.state.move_pointer((600., 100.).into(), scene.time);
    assert_eq!(scene.state.slot_at(scene.state.pointer_location), Some(1));
    scene.coded_button(BTN_RIGHT, ButtonState::Pressed);
    scene.button(ButtonState::Released);
    assert!(pointer.is_grabbed());
    assert_eq!(pointer.current_focus().as_ref(), Some(&owner));
    assert_eq!(scene.state.core.compositor.focus.slot, 0);
    assert_eq!(scene.state.forwarded_buttons.len(), 1);
    assert!(scene.state.forwarded_buttons.contains(&BTN_RIGHT));

    // 最后一次释放时 Alt 已经抬起。指针返回 B，键盘与两对按钮均留给 A。
    scene.send(&[(XKB_KEY_ALT_L, Up)]);
    scene.coded_button(BTN_RIGHT, ButtonState::Released);
    assert!(!pointer.is_grabbed());
    assert!(scene.state.forwarded_buttons.is_empty());
    assert_eq!(
        pointer.current_focus().unwrap().client().unwrap().id(),
        scene.clients[1].server_id
    );
    assert_eq!(scene.state.core.compositor.focus.slot, 0);
    assert_eq!(
        scene.clients[0].events.key_edges,
        [(56, Pressed), (56, Released)]
    );
    assert!(scene.clients[1].events.key_edges.is_empty());
    assert_eq!(
        *a.0.lock().unwrap(),
        [
            (Receipt::Button(Edge::Pressed), 0),
            (Receipt::OtherButton(BTN_RIGHT, Edge::Pressed), 8),
            (Receipt::Button(Edge::Released), 8),
            (Receipt::OtherButton(BTN_RIGHT, Edge::Released), 0),
        ]
    );
    assert!(b.0.lock().unwrap().is_empty());
}

#[test]
fn chorded_click_from_an_empty_cell_cannot_select_the_crossed_window() {
    use wl_pointer::ButtonState as Edge;

    // 空格起按没有客户端。确认实际建立无目标抓取，避免把夹具未命中算作通过。
    let mut scene = Scene::new(2);
    scene.state.config.animation.enabled = false;
    let a = scene.mouse(0, (600., 450.));
    let b = scene.mouse(1, (600., 450.));
    assert_eq!(scene.state.core.compositor.focus.slot, 1);
    assert!(scene.state.slot_at(scene.state.pointer_location).is_none());
    let pointer = scene.state.seat.get_pointer().unwrap();
    assert!(pointer.current_focus().is_none());
    scene.button(ButtonState::Pressed);
    assert!(pointer.is_grabbed());
    assert!(pointer.grab_start_data().unwrap().focus.is_none());

    // 拖入 A 期间的追加按放不得穿透，也不能把键盘从 B 切走。
    scene.time += 1;
    scene.state.move_pointer((100., 100.).into(), scene.time);
    assert_eq!(scene.state.slot_at(scene.state.pointer_location), Some(0));
    scene.coded_button(BTN_RIGHT, ButtonState::Pressed);
    assert_eq!(scene.state.core.compositor.focus.slot, 1);
    scene.button(ButtonState::Released);
    assert!(pointer.is_grabbed());
    assert!(pointer.current_focus().is_none());
    scene.coded_button(BTN_RIGHT, ButtonState::Released);
    assert!(!pointer.is_grabbed());
    assert!(scene.state.forwarded_buttons.is_empty());
    assert_eq!(
        pointer.current_focus().unwrap().client().unwrap().id(),
        scene.clients[0].server_id
    );
    assert_eq!(scene.state.core.compositor.focus.slot, 1);
    assert!(a.0.lock().unwrap().is_empty());
    assert!(b.0.lock().unwrap().is_empty());

    // 没有额外指针位移，新点击可选中 A 并真实收键。
    scene.button(ButtonState::Pressed);
    scene.button(ButtonState::Released);
    assert_eq!(
        *a.0.lock().unwrap(),
        [
            (Receipt::Button(Edge::Pressed), 0),
            (Receipt::Button(Edge::Released), 0)
        ]
    );
    assert!(b.0.lock().unwrap().is_empty());
    scene.expect_plain_x(0);
}
