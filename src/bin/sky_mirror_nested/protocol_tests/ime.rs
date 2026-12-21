//! 使用独立 socketpair 核对服务端真实广播范围，与外部进程无关。
use super::*;

mod exchange;
pub(super) use exchange::Events;

#[derive(Default)]
pub(super) struct Registry {
    text: Option<(wl_registry::WlRegistry, u32)>,
    method: Option<(wl_registry::WlRegistry, u32)>,
    virtual_keyboard: Option<(wl_registry::WlRegistry, u32)>,
}

impl Registry {
    pub(super) fn observe(
        &mut self,
        registry: &wl_registry::WlRegistry,
        name: u32,
        interface: &str,
    ) {
        let slot = match interface {
            "zwp_text_input_manager_v3" => &mut self.text,
            "zwp_input_method_manager_v2" => &mut self.method,
            "zwp_virtual_keyboard_manager_v1" => &mut self.virtual_keyboard,
            _ => return,
        };
        assert!(slot.replace((registry.clone(), name)).is_none());
    }
}

fn service(display: &mut Display<NestedCompositor>, state: &mut NestedCompositor) -> TestClient {
    let (server, client) = UnixStream::pair().unwrap();
    let server_id = state.attach_input_method(server).unwrap();
    let conn = Connection::from_socket(client).unwrap();
    let queue = conn.new_event_queue();
    conn.display().get_registry(&queue.handle(), ());
    let mut client = TestClient {
        conn,
        server_id,
        queue,
        events: ClientEvents::default(),
    };
    client.pump(display, state);
    client
}

#[test]
fn ime_only_the_private_connection_sees_privileged_managers() {
    // 未配置时保持旧客户端选择的输入模块。接通专线后，同进程同 uid 的普通
    // 客户端只能看到 text-input，不能创建键盘抓取或虚拟设备。断言基于实收。
    let (mut display, mut state) = server();
    let mut before = TestClient::connect(&mut display, &mut state);
    assert!(before.events.ime_registry.text.is_none());
    let panel = service(&mut display, &mut state);
    let after = TestClient::connect(&mut display, &mut state);
    before.pump(&mut display, &mut state);
    assert!(panel.events.ime_registry.method.is_some());
    assert!(panel.events.ime_registry.virtual_keyboard.is_some());
    for app in [before, after] {
        assert!(app.events.ime_registry.text.is_some());
        assert!(app.events.ime_registry.method.is_none());
        assert!(app.events.ime_registry.virtual_keyboard.is_none());
    }
}

// 使用专线提供的同一全局名称检查绑定权限；隐藏广播本身不足以证明拒绝绑定。
// 两端都是测试创建的 socketpair，无需外部桌面、进程或系统输入设备。
#[test]
fn ime_ordinary_clients_cannot_bind_the_private_managers_by_name() {
    use wayland_protocols_misc::{
        zwp_input_method_v2::client::zwp_input_method_manager_v2::ZwpInputMethodManagerV2,
        zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
    };
    let (mut display, mut state) = server();
    let mut panel = service(&mut display, &mut state);
    for virtual_keys in [false, true] {
        let app = TestClient::connect(&mut display, &mut state);
        let owner = display
            .handle()
            .backend_handle()
            .get_client_data(app.server_id.clone())
            .unwrap();
        let (registry, _) = app.events.ime_registry.text.as_ref().unwrap();
        let globals = &panel.events.ime_registry;
        let qh = app.queue.handle();
        let (interface, name) = if virtual_keys {
            let name = globals.virtual_keyboard.as_ref().unwrap().1;
            let _: ZwpVirtualKeyboardManagerV1 = registry.bind(name, 1, &qh, ());
            ("zwp_virtual_keyboard_manager_v1", name)
        } else {
            let name = globals.method.as_ref().unwrap().1;
            let _: ZwpInputMethodManagerV2 = registry.bind(name, 1, &qh, ());
            ("zwp_input_method_manager_v2", name)
        };
        app.conn.flush().unwrap();
        display.dispatch_clients(&mut state).unwrap();
        // 客户端驱动可能把 display.invalid_object 翻译成 EINVAL。用服务端
        // 同一 ClientData 的断开原因核对被拒绝的管理器、版本和全局名。
        let reason = owner
            .downcast_ref::<NestedClientData>()
            .unwrap()
            .disconnected_reason
            .get();
        let Some(DisconnectReason::ProtocolError(error)) = reason else {
            panic!("没有收到明确的绑定拒绝：{reason:?}");
        };
        assert_eq!(error.object_interface, "wl_display");
        assert_eq!(error.code, 0);
        assert_eq!(
            error.message,
            format!("Invalid binding of {interface} version 1 for global {name}.")
        );
        let _mark = panel.conn.display().sync(&panel.queue.handle(), 1_u32);
        panel.pump(&mut display, &mut state);
        assert_eq!(panel.events.frames.pop(), Some(1));
    }
}
