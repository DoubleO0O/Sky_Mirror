//! 两条真实 Wayland 连接验证文本输入、专线抓取和回送。只模拟顶层首图接受，
//! 不以协议实收推断实体键盘、候选窗像素、外部输入法引擎或真正的 VT 切换。
use super::*;
use std::os::fd::OwnedFd;
use wayland_protocols::wp::text_input::zv3::client::{
    zwp_text_input_manager_v3::ZwpTextInputManagerV3,
    zwp_text_input_v3::{self as text, ContentHint, ContentPurpose, ZwpTextInputV3},
};
use wayland_protocols_misc::{
    zwp_input_method_v2::client::{
        zwp_input_method_keyboard_grab_v2::{self as grab, ZwpInputMethodKeyboardGrabV2},
        zwp_input_method_manager_v2::ZwpInputMethodManagerV2,
        zwp_input_method_v2::{self as method, ZwpInputMethodV2},
        zwp_input_popup_surface_v2::{self as popup, ZwpInputPopupSurfaceV2},
    },
    zwp_virtual_keyboard_v1::client::{
        zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
        zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
    },
};

/// 文本连接上的原始编辑事件。把 done 保留在序列中，能发现提前发送或串批。
#[derive(Debug, PartialEq)]
enum Edit {
    Preedit(Option<String>, i32, i32),
    Commit(Option<String>),
    Delete(u32, u32),
    Done(u32),
}

/// 每条连接独立记录。输入法的 done 计数和应用的 commit 计数属于不同对象。
#[derive(Default)]
pub(crate) struct Events {
    enter: Vec<wl_surface::WlSurface>,
    leave: Vec<wl_surface::WlSurface>,
    edits: Vec<Edit>,
    activated: usize,
    deactivated: usize,
    done: u32,
    surrounding: Vec<String>,
    grab: Vec<(u32, u32, u32)>,
    grab_mods: Vec<(u32, u32, u32, u32)>,
    map: Option<(u32, OwnedFd, u32)>,
    rectangles: Vec<(i32, i32, i32, i32)>,
}

wayland_client::delegate_noop!(ClientEvents: ignore ZwpTextInputManagerV3);
wayland_client::delegate_noop!(ClientEvents: ignore ZwpInputMethodManagerV2);
wayland_client::delegate_noop!(ClientEvents: ignore ZwpVirtualKeyboardManagerV1);
wayland_client::delegate_noop!(ClientEvents: ignore ZwpVirtualKeyboardV1);

impl Dispatch<ZwpTextInputV3, ()> for ClientEvents {
    fn event(
        state: &mut Self,
        _: &ZwpTextInputV3,
        event: text::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let out = &mut state.ime_events;
        match event {
            text::Event::Enter { surface } => out.enter.push(surface),
            text::Event::Leave { surface } => out.leave.push(surface),
            text::Event::PreeditString {
                text,
                cursor_begin,
                cursor_end,
            } => {
                out.edits
                    .push(Edit::Preedit(text, cursor_begin, cursor_end));
            }
            text::Event::CommitString { text } => out.edits.push(Edit::Commit(text)),
            text::Event::DeleteSurroundingText {
                before_length,
                after_length,
            } => {
                out.edits.push(Edit::Delete(before_length, after_length));
            }
            text::Event::Done { serial } => out.edits.push(Edit::Done(serial)),
            _ => {}
        }
    }
}

impl Dispatch<ZwpInputMethodV2, ()> for ClientEvents {
    fn event(
        state: &mut Self,
        _: &ZwpInputMethodV2,
        event: method::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let out = &mut state.ime_events;
        match event {
            method::Event::Activate => out.activated += 1,
            method::Event::Deactivate => out.deactivated += 1,
            method::Event::Done => out.done = out.done.wrapping_add(1),
            method::Event::SurroundingText { text, .. } => out.surrounding.push(text),
            method::Event::Unavailable => panic!("唯一可信服务意外被拒绝"),
            _ => {}
        }
    }
}

impl Dispatch<ZwpInputMethodKeyboardGrabV2, ()> for ClientEvents {
    fn event(
        state: &mut Self,
        _: &ZwpInputMethodKeyboardGrabV2,
        event: grab::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let out = &mut state.ime_events;
        match event {
            grab::Event::Keymap { format, fd, size } => out.map = Some((format.into(), fd, size)),
            grab::Event::Key {
                time, key, state, ..
            } => out.grab.push((time, key, state.into())),
            grab::Event::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            } => out
                .grab_mods
                .push((mods_depressed, mods_latched, mods_locked, group)),
            _ => {}
        }
    }
}

impl Dispatch<ZwpInputPopupSurfaceV2, ()> for ClientEvents {
    fn event(
        state: &mut Self,
        _: &ZwpInputPopupSurfaceV2,
        event: popup::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let popup::Event::TextInputRectangle {
            x,
            y,
            width,
            height,
        } = event
        {
            state.ime_events.rectangles.push((x, y, width, height));
        }
    }
}

/// 先绑定唯一输入法，再创建应用。首次 activate 前就允许申请抓取，但此时不能收键。
struct Exchange {
    display: Display<NestedCompositor>,
    state: NestedCompositor,
    panel: TestClient,
    method: ZwpInputMethodV2,
    grab: Option<ZwpInputMethodKeyboardGrabV2>,
}

struct Editor {
    app: TestClient,
    input: ZwpTextInputV3,
    surface: wl_surface::WlSurface,
    role: xdg_surface::XdgSurface,
}

impl Exchange {
    fn new() -> Self {
        Self::connect(true)
    }

    /// 服务可以在收到 activate/done 后才申请抓取，强制预抓取会掩盖首键竞态。
    fn connect(early_grab: bool) -> Self {
        let (mut display, mut state) = server();
        let mut panel = service(&mut display, &mut state);
        let qh = panel.queue.handle();
        let (registry, name) = panel
            .events
            .ime_registry
            .method
            .as_ref()
            .expect("未公布专线输入法");
        let manager: ZwpInputMethodManagerV2 = registry.bind(*name, 1, &qh, ());
        let method = manager.get_input_method(panel.events.seat.as_ref().unwrap(), &qh, ());
        let grab = early_grab.then(|| method.grab_keyboard(&qh, ()));
        panel.pump(&mut display, &mut state);
        Self {
            display,
            state,
            panel,
            method,
            grab,
        }
    }

    fn panel_events(&self) -> &Events {
        &self.panel.events.ime_events
    }

    fn editor(&mut self) -> Editor {
        let mut app = TestClient::connect(&mut self.display, &mut self.state);
        let qh = app.queue.handle();
        let seat = app.events.seat.as_ref().unwrap();
        seat.get_keyboard(&qh, ());
        let (registry, name) = app
            .events
            .ime_registry
            .text
            .as_ref()
            .expect("应用未收到 text-input");
        let manager: ZwpTextInputManagerV3 = registry.bind(*name, 1, &qh, ());
        let input = manager.get_text_input(seat, &qh, ());
        // 与 TestClient::open_window 相同的首图路径，另保留 surface 做精确身份断言。
        let (surface, xdg) = app.xdg_surface();
        let _window = xdg.get_toplevel(&qh, ());
        surface.commit();
        app.pump(&mut self.display, &mut self.state);
        app.attach_buffer(&surface);
        app.pump_accepted_image(&mut self.display, &mut self.state);
        assert_eq!(
            app.events.ime_events.enter.as_slice(),
            std::slice::from_ref(&surface)
        );
        assert!(app.events.enter_serial.is_some());
        Editor {
            app,
            input,
            surface,
            role: xdg,
        }
    }

    /// 先处理应用请求，再处理服务请求，最后把文本或按键回执送达应用。
    fn pump(&mut self, editor: &mut Editor) {
        editor.app.pump(&mut self.display, &mut self.state);
        self.panel.pump(&mut self.display, &mut self.state);
        editor.app.pump(&mut self.display, &mut self.state);
    }

    fn activate(&mut self, editor: &mut Editor) -> u32 {
        let before = (self.panel_events().activated, self.panel_events().done);
        editor.input.enable();
        editor.input.set_surrounding_text("draft".into(), 5, 5);
        editor.input.set_cursor_rectangle(6, 7, 8, 9);
        editor.input.commit();
        self.pump(editor);
        let events = self.panel_events();
        assert_eq!(events.activated, before.0 + 1);
        assert_ne!(events.done, before.1);
        assert_eq!(events.surrounding.last().map(String::as_str), Some("draft"));
        // 新上下文收到的任何编辑载荷都可能来自旧窗口，不能在建立测量基线时吞掉。
        assert!(
            editor
                .app
                .events
                .ime_events
                .edits
                .iter()
                .all(|edit| matches!(edit, Edit::Done(_)))
        );
        editor.app.events.ime_events.edits.clear();
        events.done
    }

    fn key(&mut self, editor: &mut Editor) {
        self.state
            .dispatch_key((45u32 + 8).into(), KeyState::Pressed, 77);
        self.state
            .dispatch_key((45u32 + 8).into(), KeyState::Released, 78);
        self.pump(editor);
    }

    fn virtual_keyboard(&mut self) -> ZwpVirtualKeyboardV1 {
        let qh = self.panel.queue.handle();
        let (registry, name) = self
            .panel
            .events
            .ime_registry
            .virtual_keyboard
            .as_ref()
            .unwrap();
        let manager: ZwpVirtualKeyboardManagerV1 = registry.bind(*name, 1, &qh, ());
        let vk = manager.create_virtual_keyboard(self.panel.events.seat.as_ref().unwrap(), &qh, ());
        // 复用服务从真实 grab 收到的 XKB 键图，避免虚拟事件靠测试专用映射过关。
        let (format, fd, size) = self.panel_events().map.as_ref().expect("未收到抓取键图");
        assert_eq!(*format, wl_keyboard::KeymapFormat::XkbV1 as u32);
        assert!(*size > 0);
        vk.keymap(*format, fd.as_fd(), *size);
        self.panel.pump(&mut self.display, &mut self.state);
        vk
    }
}

const X_EDGES: [(u32, wl_keyboard::KeyState); 2] = [
    (45, wl_keyboard::KeyState::Pressed),
    (45, wl_keyboard::KeyState::Released),
];

fn relay(vk: &ZwpVirtualKeyboardV1) {
    vk.key(77, 45, 1);
    vk.key(78, 45, 0);
}

mod activation;
mod alt_prefix;

#[test]
fn ime_preedit_and_commit_are_atomic_and_use_the_editors_serial() {
    let mut x = Exchange::new();
    let mut app = x.editor();
    let serial = x.activate(&mut app);
    x.method.set_preedit_string("ni".into(), 2, 2);
    x.pump(&mut app);
    assert!(
        app.app.events.ime_events.edits.is_empty(),
        "未 commit 就发送了预编辑"
    );
    x.method.commit(serial);
    x.pump(&mut app);
    assert_eq!(
        app.app.events.ime_events.edits,
        [Edit::Preedit(Some("ni".into()), 2, 2), Edit::Done(1),]
    );

    app.app.events.ime_events.edits.clear();
    x.method.commit_string("你".into());
    x.pump(&mut app);
    assert!(
        app.app.events.ime_events.edits.is_empty(),
        "未 commit 就上屏"
    );
    x.method.commit(serial);
    x.pump(&mut app);
    // 应用只 commit 过一次。输入法提交了两次，不能把它们当成应用序号。
    assert_eq!(
        app.app.events.ime_events.edits,
        [Edit::Commit(Some("你".into())), Edit::Done(1)]
    );
}

#[test]
fn ime_grab_and_virtual_keyboard_are_scoped_to_the_active_editor() {
    let mut x = Exchange::new();
    let vk = x.virtual_keyboard();
    let mut app = x.editor();
    // 专线已申请抓取但应用尚未启用。真实按键直达应用，虚拟回送无权注入。
    relay(&vk);
    x.pump(&mut app);
    assert!(app.app.events.key_edges.is_empty());
    x.key(&mut app);
    assert_eq!(app.app.events.key_edges, X_EDGES);
    assert!(x.panel_events().grab.is_empty());

    app.app.events.key_edges.clear();
    x.activate(&mut app);
    x.key(&mut app);
    assert_eq!(x.panel_events().grab, [(77, 45, 1), (78, 45, 0)]);
    assert!(app.app.events.key_edges.is_empty());
    relay(&vk);
    x.pump(&mut app);
    assert_eq!(app.app.events.key_edges, X_EDGES);
    assert_eq!(x.panel_events().grab.len(), 2, "虚拟回送重新进入抓取");

    // 释放抓取但不关闭服务。已经绑定的虚拟设备也必须失去输入权。
    x.grab.take().unwrap().release();
    x.pump(&mut app);
    app.app.events.key_edges.clear();
    relay(&vk);
    x.pump(&mut app);
    assert!(app.app.events.key_edges.is_empty());
    x.key(&mut app);
    assert_eq!(app.app.events.key_edges, X_EDGES);
}

#[test]
fn ime_returned_menu_key_authorizes_only_the_serial_seen_by_the_editor() {
    let mut x = Exchange::new();
    let vk = x.virtual_keyboard();
    let mut editor = x.editor();
    x.activate(&mut editor);
    // 真实应用根据它在 wl_keyboard 上收到的菜单键序号抓取，不能使用服务端猜测的序号。
    const MENU: u32 = 139;
    x.state
        .dispatch_key((MENU + 8).into(), KeyState::Pressed, 77);
    x.pump(&mut editor);
    assert_eq!(x.panel_events().grab, [(77, MENU, 1)]);
    assert!(editor.app.events.last_press_serial.is_none());
    vk.key(77, MENU, 1);
    x.pump(&mut editor);
    let serial = editor.app.events.last_press_serial.unwrap();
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
    let (menu, shell) = editor.app.xdg_surface();
    let popup = shell.get_popup(Some(&editor.role), &pos, &qh, ());
    popup.grab(editor.app.events.seat.as_ref().unwrap(), serial);
    menu.commit();
    x.pump(&mut editor);
    assert!(x.state.seat.get_keyboard().unwrap().has_grab(serial.into()));
    assert!(x.state.seat.get_pointer().unwrap().has_grab(serial.into()));
    assert_eq!(x.panel_events().deactivated, 1);
    x.state
        .dispatch_key((MENU + 8).into(), KeyState::Released, 78);
    popup.destroy();
    x.pump(&mut editor);
    assert!(x.state.popup_owner().is_none());
}

#[test]
fn ime_old_serial_never_writes_to_another_or_reentered_editor() {
    let mut x = Exchange::new();
    alt(&mut x.state, XKB_KEY_G);
    let mut first = x.editor();
    let old = x.activate(&mut first);
    x.method.commit_string("跨窗残留".into());
    x.pump(&mut first);
    assert!(first.app.events.ime_events.edits.is_empty());

    let mut second = x.editor();
    x.pump(&mut first);
    assert_eq!(first.app.events.ime_events.leave, [first.surface.clone()]);
    assert_eq!(x.panel_events().deactivated, 1);
    let fresh = x.activate(&mut second);
    assert_ne!(fresh, old);
    x.method.commit_string("迟到请求".into());
    x.method.commit(old);
    x.pump(&mut second);
    x.pump(&mut first);
    assert!(first.app.events.ime_events.edits.is_empty());
    assert!(second.app.events.ime_events.edits.is_empty());
    x.method.commit_string("新窗".into());
    x.method.commit(fresh);
    x.pump(&mut second);
    assert_eq!(
        second.app.events.ime_events.edits,
        [Edit::Commit(Some("新窗".into())), Edit::Done(1)]
    );

    // 通过实际快捷键重新聚焦第一个应用，不能复用之前同一对象的旧授权。
    alt(&mut x.state, XKB_KEY_1);
    x.pump(&mut first);
    x.pump(&mut second);
    assert_eq!(second.app.events.ime_events.leave, [second.surface.clone()]);
    assert_eq!(first.app.events.ime_events.enter.len(), 2);
    let again = x.activate(&mut first);
    assert_ne!(again, old);
    x.method.set_preedit_string("stale".into(), 5, 5);
    x.method.commit(old);
    x.pump(&mut first);
    assert!(first.app.events.ime_events.edits.is_empty());
    x.method.commit_string("返回".into());
    x.method.commit(again);
    x.pump(&mut first);
    assert_eq!(
        first.app.events.ime_events.edits,
        [Edit::Commit(Some("返回".into())), Edit::Done(2)]
    );
}

#[test]
fn ime_disable_takes_effect_at_commit_and_invalidates_pending_edits() {
    let mut x = Exchange::new();
    let mut app = x.editor();
    let old = x.activate(&mut app);
    x.method.set_preedit_string("old".into(), 3, 3);
    x.pump(&mut app);
    app.input.disable();
    x.pump(&mut app);
    assert_eq!(x.panel_events().deactivated, 0);
    app.input.commit();
    x.pump(&mut app);
    assert_eq!(x.panel_events().deactivated, 1);
    assert!(app.app.events.ime_events.leave.is_empty());
    x.key(&mut app);
    assert_eq!(app.app.events.key_edges, X_EDGES);
    assert!(x.panel_events().grab.is_empty());

    let fresh = x.activate(&mut app);
    assert_ne!(fresh, old);
    x.method.commit_string("迟到".into());
    x.method.commit(old);
    x.pump(&mut app);
    assert!(app.app.events.ime_events.edits.is_empty());
    x.method.commit_string("现在".into());
    x.method.commit(fresh);
    x.pump(&mut app);
    assert_eq!(
        app.app.events.ime_events.edits,
        [Edit::Commit(Some("现在".into())), Edit::Done(3)]
    );
}

#[test]
fn ime_private_content_cannot_expose_surrounding_text_or_keys() {
    for (hint, purpose) in [
        (ContentHint::HiddenText, ContentPurpose::Normal),
        (ContentHint::empty(), ContentPurpose::Password),
    ] {
        for already_active in [false, true] {
            let mut x = Exchange::new();
            let vk = x.virtual_keyboard();
            let mut app = x.editor();
            if already_active {
                x.activate(&mut app);
            } else {
                app.input.enable();
            }
            let before = x.panel_events().surrounding.clone();
            // 把 surrounding 放在内容类型之前，必须等同一批的敏感标志一起生效。
            app.input.set_surrounding_text("private".into(), 7, 7);
            app.input.set_content_type(hint, purpose);
            app.input.commit();
            x.pump(&mut app);
            assert_eq!(x.panel_events().activated, usize::from(already_active));
            assert_eq!(x.panel_events().deactivated, usize::from(already_active));
            assert_eq!(x.panel_events().surrounding, before);
            relay(&vk);
            x.pump(&mut app);
            assert!(app.app.events.key_edges.is_empty());
            x.key(&mut app);
            assert_eq!(app.app.events.key_edges, X_EDGES);
            assert!(x.panel_events().grab.is_empty());
        }
    }
}

#[test]
fn ime_candidate_is_neither_a_toplevel_nor_a_keyboard_target() {
    let mut x = Exchange::new();
    let mut app = x.editor();
    // 其他协议测试只用 1×1 图像。此处真实提供匹配布局的图像，否则光标完全
    // 位于可见源图外，无法验证未缩放时的输入矩形。
    let bounds = x.state.current_placements()[0].2;
    app.app
        .attach_shm(&app.surface, bounds.width as i32, bounds.height as i32);
    app.app.pump_accepted_image(&mut x.display, &mut x.state);
    x.activate(&mut app);
    let focus = x.state.core.compositor.focus.window.unwrap();
    let keyboard = x.state.seat.get_keyboard().unwrap();
    let surface = keyboard.current_focus().unwrap();
    let qh = x.panel.queue.handle();
    let candidate = x
        .panel
        .events
        .compositor
        .as_ref()
        .unwrap()
        .create_surface(&qh, ());
    let popup = x.method.get_input_popup_surface(&candidate, &qh, ());
    x.panel.attach_shm(&candidate, 48, 24);
    candidate.commit();
    x.pump(&mut app);
    app.input.set_cursor_rectangle(12, 13, 1, 18);
    app.input.commit();
    x.pump(&mut app);
    assert!(
        x.panel_events()
            .rectangles
            .iter()
            .any(|&(_, _, w, h)| (w, h) == (1, 18))
    );
    assert_eq!(x.state.windows.len(), 1);
    assert_eq!(x.state.core.compositor.focus.window, Some(focus));
    assert_eq!(keyboard.current_focus(), Some(surface));
    assert!(app.app.events.ime_events.leave.is_empty());
    x.key(&mut app);
    assert_eq!(x.panel_events().grab, [(77, 45, 1), (78, 45, 0)]);
    popup.destroy();
    candidate.destroy();
    x.pump(&mut app);
    assert_eq!(x.state.core.compositor.focus.window, Some(focus));
}

fn verify_stationary_pointer(hide: bool) {
    let mut x = Exchange::new();
    let mut app = x.editor();
    let bounds = x.state.current_placements()[0].2;
    app.app
        .attach_shm(&app.surface, bounds.width as i32, bounds.height as i32);
    app.app.pump_accepted_image(&mut x.display, &mut x.state);
    let qh = app.app.queue.handle();
    let _mouse = app.app.events.seat.as_ref().unwrap().get_pointer(&qh, ());
    x.activate(&mut app);
    let qh = x.panel.queue.handle();
    let _panel_mouse = x.panel.events.seat.as_ref().unwrap().get_pointer(&qh, ());
    let candidate = x
        .panel
        .events
        .compositor
        .as_ref()
        .unwrap()
        .create_surface(&qh, ());
    let popup = x.method.get_input_popup_surface(&candidate, &qh, ());
    x.panel.attach_shm(&candidate, 48, 24);
    candidate.commit();
    x.pump(&mut app);
    let (before, origin) = x.state.candidate_surface().unwrap();
    let pointer = x.state.seat.get_pointer().unwrap();
    let point = (origin.x as f64 + 6., origin.y as f64 + 8.).into();
    x.state.move_pointer(point, 10);
    x.pump(&mut app);
    assert_eq!(pointer.current_focus(), Some(before.clone()));
    assert!(x.panel.events.pointer_enter.is_some());
    if hide {
        app.input.disable();
    } else {
        app.input.set_cursor_rectangle(120, 7, 8, 9);
    }
    app.input.commit();
    x.pump(&mut app);
    // 改变光标矩形或关闭输入法后没有鼠标移动。下一个按钮要按当前画面命中。
    let (under, _) = x.state.surface_under(point).unwrap();
    assert_ne!(under, before);
    assert_eq!(pointer.current_focus(), Some(under));
    assert!(x.panel.events.pointer_enter.is_none());
    assert!(app.app.events.pointer_enter.is_some());
    for state in [ButtonState::Pressed, ButtonState::Released] {
        x.state.forward_pointer_button(ButtonEvent {
            button: BTN_LEFT,
            state,
            serial: SERIAL_COUNTER.next_serial(),
            time: 11,
        });
    }
    x.pump(&mut app);
    assert_eq!(app.app.events.pointer_presses, 1);
    assert_eq!(x.panel.events.pointer_presses, 0);
    popup.destroy();
    candidate.destroy();
    x.pump(&mut app);
}

#[test]
fn ime_stationary_pointer_retargets_when_candidate_moves() {
    verify_stationary_pointer(false);
}

#[test]
fn ime_stationary_pointer_retargets_when_candidate_hides() {
    verify_stationary_pointer(true);
}

fn verify_focus_loss(lose_focus: fn(&mut NestedCompositor)) {
    let mut x = Exchange::new();
    let mut app = x.editor();
    let old = x.activate(&mut app);
    x.key(&mut app);
    assert_eq!(x.panel_events().grab.len(), 2);
    lose_focus(&mut x.state);
    x.pump(&mut app);
    assert_eq!(app.app.events.ime_events.leave, [app.surface.clone()]);
    assert_eq!(x.panel_events().deactivated, 1);
    x.method.commit_string("inactive".into());
    x.method.commit(old);
    x.key(&mut app);
    assert_eq!(x.panel_events().grab.len(), 2);
    assert!(app.app.events.key_edges.is_empty());
    assert!(app.app.events.ime_events.edits.is_empty());

    x.state.restore_host_focus();
    x.pump(&mut app);
    assert_eq!(app.app.events.ime_events.enter.len(), 2);
    // 重新 enter 后应用尚未 enable，之前的抓取不能自动生效。
    x.key(&mut app);
    assert_eq!(app.app.events.key_edges, X_EDGES);
    assert_eq!(x.panel_events().grab.len(), 2);
    let again = x.activate(&mut app);
    assert_ne!(again, old);
    x.key(&mut app);
    assert_eq!(&x.panel_events().grab[2..], &[(77, 45, 1), (78, 45, 0)]);
    assert_eq!(app.app.events.key_edges, X_EDGES);
}

#[test]
fn ime_host_focus_loss_revokes_until_an_explicit_new_enable() {
    verify_focus_loss(NestedCompositor::clear_host_focus);
}

#[cfg(feature = "smithay-session")]
#[test]
fn ime_session_pause_revokes_until_an_explicit_new_enable() {
    // 只验证独立会话实际调用的撤权入口及恢复路径，不模拟内核 VT 事件。
    verify_focus_loss(NestedCompositor::pause_seat);
}

/// 不切换实际键盘目标，分别触发不同的输入法授权终点。
#[derive(Clone, Copy)]
enum Revoke {
    Disable,
    Hidden,
    Ungrab,
    Help,
}

fn returned_press(
    x: &mut Exchange,
    editor: &mut Editor,
    vk: &ZwpVirtualKeyboardV1,
    up_already_grabbed: bool,
) {
    // 建立确实送达过应用的按下，不能用服务已经请求回送来代替。
    x.state
        .dispatch_key((45u32 + 8).into(), KeyState::Pressed, 77);
    x.pump(editor);
    assert_eq!(x.panel_events().grab, [(77, 45, 1)]);
    assert!(editor.app.events.key_edges.is_empty());
    vk.key(77, 45, 1);
    x.pump(editor);
    assert_eq!(editor.app.events.key_edges, [X_EDGES[0]]);
    if up_already_grabbed {
        // 真实释放已经离开 Seat，应用侧却仍只收到按下。撤权后不会再来第二个物理 up。
        x.state
            .dispatch_key((45u32 + 8).into(), KeyState::Released, 78);
        x.pump(editor);
        assert_eq!(x.panel_events().grab, [(77, 45, 1), (78, 45, 0)]);
        assert_eq!(editor.app.events.key_edges, [X_EDGES[0]]);
    }
}

fn revoke_with_outstanding_up(how: Revoke, up_already_grabbed: bool) {
    let mut x = Exchange::new();
    let vk = x.virtual_keyboard();
    let mut editor = x.editor();
    x.activate(&mut editor);
    let enter = editor.app.events.enter_serial.unwrap();
    returned_press(&mut x, &mut editor, &vk, up_already_grabbed);

    match how {
        Revoke::Disable => {
            editor.input.disable();
            editor.input.commit();
        }
        Revoke::Hidden => {
            editor
                .input
                .set_content_type(ContentHint::HiddenText, ContentPurpose::Normal);
            editor.input.commit();
        }
        Revoke::Ungrab => x.grab.take().unwrap().release(),
        Revoke::Help => {
            x.state.modifiers.update(XKB_KEY_ALT_L, KeyState::Pressed);
            assert!(
                x.state
                    .handle_compositor_shortcut(XKB_KEY_SLASH, KeyState::Pressed)
            );
            assert!(
                x.state
                    .handle_compositor_shortcut(XKB_KEY_SLASH, KeyState::Released)
            );
            assert!(x.state.help_visible);
        }
    }
    x.pump(&mut editor);
    if !matches!(how, Revoke::Ungrab) {
        assert_eq!(x.panel_events().deactivated, 1);
    }
    if !up_already_grabbed {
        // 允许按键在撤权时立即平衡，也可在实际释放时补齐，最终必须严格一次。
        x.state
            .dispatch_key((45u32 + 8).into(), KeyState::Released, 78);
        x.pump(&mut editor);
        assert_eq!(x.panel_events().grab, [(77, 45, 1)]);
    }
    // 迟到回包可能根本不会到达。禁止等它解卡，也不能把撤权后的回包发第二次。
    assert_eq!(
        editor.app.events.key_edges, X_EDGES,
        "撤权后 X 仍按住或重复释放"
    );
    vk.key(78, 45, 0);
    x.pump(&mut editor);
    assert_eq!(editor.app.events.key_edges, X_EDGES);
    assert_eq!(editor.app.events.enter_serial, Some(enter));
    if matches!(how, Revoke::Help) {
        // 帮助只撤销文本输入，不向同一键盘目标发送 leave。关闭后需要重新 enable。
        assert_eq!(editor.app.events.ime_events.leave.len(), 1);
        assert!(
            x.state
                .handle_compositor_shortcut(XKB_KEY_SLASH, KeyState::Pressed)
        );
        assert!(
            x.state
                .handle_compositor_shortcut(XKB_KEY_SLASH, KeyState::Released)
        );
        x.state.modifiers.update(XKB_KEY_ALT_L, KeyState::Released);
        x.pump(&mut editor);
        assert!(!x.state.help_visible);
        assert_eq!(editor.app.events.ime_events.enter.len(), 2);
    } else {
        assert!(editor.app.events.ime_events.leave.is_empty());
    }

    // 同键再次按放必须直达原应用，旧代的释放负债不能吞掉下一次输入。
    editor.app.events.key_edges.clear();
    x.state
        .dispatch_key((45u32 + 8).into(), KeyState::Pressed, 79);
    x.state
        .dispatch_key((45u32 + 8).into(), KeyState::Released, 80);
    x.pump(&mut editor);
    assert_eq!(editor.app.events.key_edges, X_EDGES);
}

#[test]
fn ime_help_balances_a_returned_press_before_physical_up() {
    revoke_with_outstanding_up(Revoke::Help, false);
}

#[test]
fn ime_help_balances_an_up_awaiting_virtual_return() {
    revoke_with_outstanding_up(Revoke::Help, true);
}

#[test]
fn ime_disable_balances_a_returned_press_before_physical_up() {
    revoke_with_outstanding_up(Revoke::Disable, false);
}

#[test]
fn ime_sensitive_balances_a_returned_press_before_physical_up() {
    revoke_with_outstanding_up(Revoke::Hidden, false);
}

#[test]
fn ime_ungrab_balances_a_returned_press_before_physical_up() {
    revoke_with_outstanding_up(Revoke::Ungrab, false);
}

#[test]
fn ime_disable_balances_an_up_awaiting_virtual_return() {
    revoke_with_outstanding_up(Revoke::Disable, true);
}

#[test]
fn ime_sensitive_balances_an_up_awaiting_virtual_return() {
    revoke_with_outstanding_up(Revoke::Hidden, true);
}

#[test]
fn ime_ungrab_balances_an_up_awaiting_virtual_return() {
    revoke_with_outstanding_up(Revoke::Ungrab, true);
}

#[test]
fn ime_existing_grab_gets_held_modifiers_before_first_key() {
    let mut x = Exchange::new();
    let mut app = x.editor();
    x.state
        .dispatch_key((42u32 + 8).into(), KeyState::Pressed, 70);
    x.pump(&mut app);
    let held = *app.app.events.keyboard_mods.last().unwrap();
    assert_ne!(held.0, 0);
    assert!(x.panel_events().grab_mods.is_empty());
    x.activate(&mut app);
    // 服务在激活之前已经建立抓取，不能等首个字符之后才获知 Shift。
    assert_eq!(x.panel_events().grab_mods, [held]);
    x.key(&mut app);
    x.state
        .dispatch_key((42u32 + 8).into(), KeyState::Released, 80);
    x.pump(&mut app);
    assert_eq!(x.panel_events().grab, [(77, 45, 1), (78, 45, 0)]);
    assert_eq!(x.panel_events().grab_mods, [held, (0, 0, 0, 0)]);
    assert_eq!(app.app.events.keyboard_mods.last(), Some(&(0, 0, 0, 0)));
}

#[test]
fn ime_fast_shift_a_keeps_modifier_transitions_in_keyboard_event_order() {
    let mut x = Exchange::new();
    let vk = x.virtual_keyboard();
    let mut editor = x.editor();
    x.activate(&mut editor);
    // 去掉 enter 时的初始修饰状态。按键、修饰及两类事件合并后的次序均从此处计数。
    let events = &mut editor.app.events;
    assert!(events.key_edges.is_empty());
    events.keyboard_mods.clear();
    events.keyboard_timeline.clear();
    x.panel.events.ime_events.grab_mods.clear();
    let keys = [(101, 42u32, 1), (102, 30, 1), (103, 30, 0), (104, 42, 0)];
    for (time, key, edge) in keys {
        let state = if edge == 1 {
            KeyState::Pressed
        } else {
            KeyState::Released
        };
        x.state.dispatch_key((key + 8).into(), state, time);
    }
    x.pump(&mut editor);
    assert_eq!(x.panel_events().grab, keys);
    assert!(editor.app.events.keyboard_timeline.is_empty());
    let mods = &x.panel_events().grab_mods;
    assert_eq!(mods.len(), 2);
    let shifted = mods[0];
    let neutral = (0, 0, 0, 0);
    assert_ne!(shifted.0, 0);
    assert_eq!(mods[1], neutral);

    // 服务读完整批时 Seat 已回到零修饰，合法的早先 Shift 状态仍应随相应按键回送。
    vk.key(101, 42, 1);
    vk.modifiers(shifted.0, shifted.1, shifted.2, shifted.3);
    vk.key(102, 30, 1);
    vk.key(103, 30, 0);
    vk.key(104, 42, 0);
    vk.modifiers(0, 0, 0, 0);
    x.pump(&mut editor);
    let app = &editor.app.events;
    use wl_keyboard::KeyState::{Pressed, Released};
    assert_eq!(
        app.key_edges,
        [(42, Pressed), (30, Pressed), (30, Released), (42, Released)]
    );
    assert_eq!(app.keyboard_mods, [shifted, neutral]);
    assert_eq!(
        app.keyboard_timeline,
        [(1, 0), (1, 1), (2, 1), (3, 1), (4, 1), (4, 2)]
    );
}

#[test]
fn ime_disconnected_service_balances_pending_up_and_restores_real_keyboard() {
    let mut x = Exchange::new();
    let vk = x.virtual_keyboard();
    let mut editor = x.editor();
    x.activate(&mut editor);
    let enter = editor.app.events.enter_serial.unwrap();
    returned_press(&mut x, &mut editor, &vk, true);
    disconnect_panel(&mut x);
    editor.app.pump(&mut x.display, &mut x.state);
    assert_eq!(editor.app.events.key_edges, X_EDGES);
    assert_eq!(editor.app.events.enter_serial, Some(enter));
    // 不再 pump 已失效的专线，只检查原应用是否继续收到真实 Seat 的下一次按放。
    editor.app.events.key_edges.clear();
    x.state
        .dispatch_key((45u32 + 8).into(), KeyState::Pressed, 79);
    x.state
        .dispatch_key((45u32 + 8).into(), KeyState::Released, 80);
    editor.app.pump(&mut x.display, &mut x.state);
    assert_eq!(editor.app.events.key_edges, X_EDGES);
}

fn disconnect_panel(x: &mut Exchange) {
    // 模拟服务崩溃，直接断开真实的客户端 socket，不发送 release/disable，
    // 不从测试中调用 stop_input_method 或直接修改服务端状态。
    UnixStream::from(x.panel.conn.as_fd().try_clone_to_owned().unwrap())
        .shutdown(std::net::Shutdown::Both)
        .unwrap();
    x.state.dispatch_clients(&mut x.display).unwrap();
    x.state.check_input_method();
}

#[test]
fn ime_disconnect_keeps_the_release_debt_for_a_consumed_press() {
    let mut x = Exchange::new();
    let mut editor = x.editor();
    x.activate(&mut editor);
    let enter = editor.app.events.enter_serial.unwrap();
    x.state
        .dispatch_key((45u32 + 8).into(), KeyState::Pressed, 77);
    x.pump(&mut editor);
    assert_eq!(x.panel_events().grab, [(77, 45, 1)]);
    assert!(editor.app.events.key_edges.is_empty());

    // 与已回送 down 的用例相反：应用从未收到 down。即使整个通道被移除，
    // 这一笔真实 up 也必须由合成器吸收，不能作为孤立释放落进普通客户端。
    disconnect_panel(&mut x);
    x.state
        .dispatch_key((45u32 + 8).into(), KeyState::Released, 78);
    editor.app.pump(&mut x.display, &mut x.state);
    assert_eq!(editor.app.events.enter_serial, Some(enter));
    assert!(editor.app.events.key_edges.is_empty());
    x.state
        .dispatch_key((45u32 + 8).into(), KeyState::Pressed, 79);
    x.state
        .dispatch_key((45u32 + 8).into(), KeyState::Released, 80);
    editor.app.pump(&mut x.display, &mut x.state);
    assert_eq!(editor.app.events.key_edges, X_EDGES);
}

#[test]
fn ime_switching_windows_while_alt_is_grabbed_resets_the_new_clients_modifiers() {
    let mut x = Exchange::new();
    alt(&mut x.state, XKB_KEY_G);
    let mut first = x.editor();
    let mut second = x.editor();
    x.pump(&mut first);
    assert!(first.app.events.enter_serial.is_none());
    x.activate(&mut second);
    first.app.events.keyboard_mods.clear();
    x.panel.events.ime_events.grab_mods.clear();

    // alt() 只走快捷键判断。此处还要像真实输入后端一样，把未消费的
    // Alt 边沿交给 Seat，才能重现 XKB 内部状态与新窗口修饰状态不同步。
    assert!(
        !x.state
            .handle_compositor_shortcut(XKB_KEY_ALT_L, KeyState::Pressed)
    );
    x.state
        .dispatch_key(XKB_KEY_ALT_L.into(), KeyState::Pressed, 91);
    x.pump(&mut second);
    assert_eq!(x.panel_events().grab, [(91, 56, 1)]);
    assert_ne!(x.panel_events().grab_mods.last().unwrap().0, 0);
    assert!(
        x.state
            .handle_compositor_shortcut(XKB_KEY_1, KeyState::Pressed)
    );
    assert!(
        x.state
            .handle_compositor_shortcut(XKB_KEY_1, KeyState::Released)
    );
    x.pump(&mut first);
    x.pump(&mut second);
    assert!(first.app.events.enter_serial.is_some());
    assert!(second.app.events.enter_serial.is_none());
    assert_eq!(x.panel_events().deactivated, 1);
    assert_eq!(x.state.core.compositor.focus.slot, 0);

    assert!(
        !x.state
            .handle_compositor_shortcut(XKB_KEY_ALT_L, KeyState::Released)
    );
    x.state
        .dispatch_key(XKB_KEY_ALT_L.into(), KeyState::Released, 94);
    x.pump(&mut first);
    x.pump(&mut second);
    // 即使按键本身被归为旧代，当前窗口仍要收到正确的修饰状态。
    // 在下一笔普通输入前检查，避免后续按键偶然修正状态造成假通过。
    assert_eq!(first.app.events.keyboard_mods.last(), Some(&(0, 0, 0, 0)));
    assert!(first.app.events.key_edges.iter().all(|e| e.0 != 2));
    assert!(second.app.events.key_edges.iter().all(|e| e.0 != 2));
    first.app.events.key_edges.clear();
    x.key(&mut first);
    assert_eq!(first.app.events.key_edges, X_EDGES);
    assert_eq!(first.app.events.keyboard_mods.last(), Some(&(0, 0, 0, 0)));
}

#[cfg(feature = "smithay-session")]
mod motion;
mod returns;
