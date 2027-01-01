mod content_tests;
mod initial_configure;
mod menu_continue;
mod menu_press;
#[cfg(target_os = "linux")]
mod offscreen;
mod pointer_time;
mod reposition;
mod root_frames;
mod selection_disconnect;
use super::*;
use crate::core::session::{SessionState, workspace_from_session};
use std::io::{Read, Write};
use std::os::{fd::AsFd, unix::net::UnixStream};
use std::{process::Command, thread};
use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle,
    backend::WaylandError,
    protocol::{
        wl_callback, wl_compositor, wl_data_device, wl_data_device_manager, wl_data_offer,
        wl_data_source, wl_keyboard, wl_pointer, wl_registry, wl_seat, wl_surface,
    },
};
use wayland_protocols::xdg::{
    decoration::zv1::client::{zxdg_decoration_manager_v1, zxdg_toplevel_decoration_v1},
    shell::client::{xdg_popup, xdg_positioner, xdg_surface, xdg_toplevel, xdg_wm_base},
};

const MIME: &str = "text/plain;charset=utf-8";
const TEXT: &[u8] = "Sky Mirror 剪贴板".as_bytes();

// 像素夹具只需提交缓冲，不消费格式或释放通知。
struct TestPixel;
impl<I: wayland_client::Proxy> Dispatch<I, TestPixel> for ClientEvents {
    fn event(
        _: &mut Self,
        _: &I,
        _: I::Event,
        _: &TestPixel,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

#[derive(Default)]
struct ClientEvents {
    shm: Option<wayland_client::protocol::wl_shm::WlShm>,
    compositor: Option<wl_compositor::WlCompositor>,
    shell: Option<xdg_wm_base::XdgWmBase>,
    seat: Option<wl_seat::WlSeat>,
    manager: Option<wl_data_device_manager::WlDataDeviceManager>,
    selection: Option<wl_data_offer::WlDataOffer>,
    // 仅选择源回归需要在同一连接上跨接口核对事件次序。
    selection_trace: Option<selection_disconnect::Trace>,
    // 失焦回归按连接保留完整代理和键盘原始事件，避免同一客户端的两根互相覆盖。
    blur_trace: Option<Vec<keyboard_balance::BlurEvent>>,
    keyboards: HashMap<wl_keyboard::WlKeyboard, keyboard_balance::Keys>,
    enter_serial: Option<u32>,
    pressed: Vec<u32>,
    key_edges: Vec<(u32, wl_keyboard::KeyState)>,
    accept_copy: bool,
    drag_events: Vec<&'static str>,
    drag_motion_times: Vec<u32>,
    pointer_presses: usize,
    observe_frames: bool,
    pointer_events: Vec<wl_pointer::Event>,
    activated: bool,
    sizes: Vec<(i32, i32)>,
    closes: usize,
    decorations: Option<zxdg_decoration_manager_v1::ZxdgDecorationManagerV1>,
    decoration_modes: Vec<wayland_client::WEnum<zxdg_toplevel_decoration_v1::Mode>>,
    popup_geometry: Vec<(i32, i32, i32, i32)>,
    popup_done: usize,
    repositioned: Vec<u32>,
    popup_wire: Vec<reposition::Wire>,
    configures: usize,
    last_configure: Option<u32>,
    // 首配测试分别确认客户端实收、ACK 和挂图，其他用例沿用即时 ACK。
    manual_ack: bool,
    // 模式请求回归另核原始状态数组，避免只检查 Activated 漏掉伪造的窗口模式。
    mode_states: Option<Vec<u8>>,
    // 仅离屏实绘记录真实对象，不改变原帧夹具的计数和屏障语义。
    #[cfg(target_os = "linux")]
    offscreen: Option<Box<offscreen::Trace>>,
    frame_done: Vec<u32>,
    barrier: u32,
}

impl Dispatch<wl_pointer::WlPointer, ()> for ClientEvents {
    fn event(
        state: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_pointer::Event::Button {
            state: wayland_client::WEnum::Value(wl_pointer::ButtonState::Pressed),
            ..
        } = event
        {
            state.pointer_presses += 1;
        }
        if state.observe_frames {
            state.pointer_events.push(event);
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for ClientEvents {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_shm" => state.shm = Some(registry.bind(name, 1, qh, TestPixel)),
                "wl_compositor" => state.compositor = Some(registry.bind(name, 1, qh, ())),
                "xdg_wm_base" => state.shell = Some(registry.bind(name, version.min(3), qh, ())),
                "zxdg_decoration_manager_v1" => {
                    state.decorations = Some(registry.bind(name, 1, qh, ()))
                }
                "wl_seat" if state.observe_frames => {
                    state.seat = Some(registry.bind(name, version.min(5), qh, ()))
                }
                "wl_seat" => state.seat = Some(registry.bind(name, 1, qh, ())),
                "wl_data_device_manager" if state.observe_frames => {
                    state.manager = Some(registry.bind(name, version.min(3), qh, ()))
                }
                "wl_data_device_manager" => state.manager = Some(registry.bind(name, 1, qh, ())),
                _ => {}
            }
        }
    }
}

wayland_client::delegate_noop!(ClientEvents: ignore wl_compositor::WlCompositor);
wayland_client::delegate_noop!(ClientEvents: ignore wl_surface::WlSurface);
wayland_client::delegate_noop!(ClientEvents: ignore xdg_wm_base::XdgWmBase);
wayland_client::delegate_noop!(ClientEvents: ignore wl_seat::WlSeat);
wayland_client::delegate_noop!(ClientEvents: ignore wl_data_device_manager::WlDataDeviceManager);

wayland_client::delegate_noop!(ClientEvents: ignore zxdg_decoration_manager_v1::ZxdgDecorationManagerV1);
wayland_client::delegate_noop!(ClientEvents: ignore xdg_positioner::XdgPositioner);

impl Dispatch<zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1, ()> for ClientEvents {
    fn event(
        state: &mut Self,
        _: &zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1,
        event: zxdg_toplevel_decoration_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zxdg_toplevel_decoration_v1::Event::Configure { mode } = event {
            state.decoration_modes.push(mode);
        }
    }
}

impl Dispatch<xdg_popup::XdgPopup, ()> for ClientEvents {
    fn event(
        state: &mut Self,
        _: &xdg_popup::XdgPopup,
        event: xdg_popup::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            xdg_popup::Event::Configure {
                x,
                y,
                width,
                height,
            } => state.popup_geometry.push((x, y, width, height)),
            xdg_popup::Event::Repositioned { token } => state.repositioned.push(token),
            xdg_popup::Event::PopupDone => state.popup_done += 1,
            _ => {}
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for ClientEvents {
    fn event(
        state: &mut Self,
        surface: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            if let Some(trace) = &mut state.selection_trace {
                trace.configure(surface, serial);
            }
            if let Some(trace) = &mut state.blur_trace {
                trace.push(keyboard_balance::BlurEvent::Configure(
                    surface.clone(),
                    serial,
                ));
            }
            state.configures += 1;
            state.last_configure = Some(serial);
            if !state.manual_ack {
                surface.ack_configure(serial);
            }
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for ClientEvents {
    fn event(
        state: &mut Self,
        top: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            xdg_toplevel::Event::Close => state.closes += 1,
            xdg_toplevel::Event::Configure {
                width,
                height,
                states,
            } => {
                state.sizes.push((width, height));
                state.activated = states
                    .chunks_exact(4)
                    .any(|bytes| bytes == (xdg_toplevel::State::Activated as u32).to_ne_bytes());
                if let Some(trace) = &mut state.selection_trace {
                    trace.toplevel(top, (width, height), state.activated);
                }
                if let Some(trace) = &mut state.blur_trace {
                    trace.push(keyboard_balance::BlurEvent::Top(
                        top.clone(),
                        (width, height),
                        state.activated,
                    ));
                }
                if let Some(raw) = &mut state.mode_states {
                    *raw = states;
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for ClientEvents {
    fn event(
        state: &mut Self,
        keyboard: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let Some(log) = state.keyboards.get_mut(keyboard) {
            log.observe(&event);
        }
        if let Some(trace) = &mut state.selection_trace {
            trace.keyboard(&event);
        }
        match event {
            wl_keyboard::Event::Enter { serial, .. } => state.enter_serial = Some(serial),
            wl_keyboard::Event::Leave { .. } => state.enter_serial = None,
            wl_keyboard::Event::Key {
                key,
                state: wayland_client::WEnum::Value(edge),
                ..
            } => {
                state.key_edges.push((key, edge));
                if edge == wl_keyboard::KeyState::Pressed {
                    state.pressed.push(key);
                }
            }
            _ => {}
        }
        if let Some(trace) = &mut state.blur_trace {
            trace.push(keyboard_balance::BlurEvent::Keyboard(event));
        }
    }
}

impl Dispatch<wl_data_offer::WlDataOffer, ()> for ClientEvents {
    fn event(
        state: &mut Self,
        offer: &wl_data_offer::WlDataOffer,
        event: wl_data_offer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let Some(trace) = &mut state.selection_trace
            && let wl_data_offer::Event::Offer { mime_type } = event
        {
            trace.mime(offer, mime_type);
        }
    }
}

impl Dispatch<wl_data_device::WlDataDevice, ()> for ClientEvents {
    wayland_client::event_created_child!(ClientEvents, wl_data_device::WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, ())
    ]);
    fn event(
        state: &mut Self,
        _: &wl_data_device::WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let Some(trace) = &mut state.selection_trace {
            trace.device(&event);
        }
        if state.accept_copy {
            use wl_data_device::Event;
            use wl_data_device_manager::DndAction;
            match &event {
                Event::Enter {
                    serial,
                    id: Some(offer),
                    ..
                } => {
                    state.drag_events.push("enter");
                    offer.accept(*serial, Some(MIME.into()));
                    offer.set_actions(DndAction::Copy, DndAction::Copy);
                }
                Event::Motion { time, .. } => state.drag_motion_times.push(*time),
                Event::Drop => state.drag_events.push("drop"),
                Event::Leave => state.drag_events.push("leave"),
                _ => {}
            }
        }
        if let wl_data_device::Event::Selection { id } = event {
            state.selection = id;
        }
    }
}

impl Dispatch<wl_data_source::WlDataSource, ()> for ClientEvents {
    fn event(
        state: &mut Self,
        _: &wl_data_source::WlDataSource,
        event: wl_data_source::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wl_data_source::Event;
        match &event {
            Event::Action {
                dnd_action: wayland_client::WEnum::Value(action),
            } if *action == wl_data_device_manager::DndAction::Copy => {
                state.drag_events.push("copy")
            }
            Event::DndDropPerformed => state.drag_events.push("performed"),
            Event::Cancelled => state.drag_events.push("cancelled"),
            _ => {}
        }
        if let wl_data_source::Event::Send { mime_type, fd } = event {
            assert_eq!(mime_type, MIME);
            std::fs::File::from(fd).write_all(TEXT).unwrap();
        }
    }
}

/// 仅在断连测试中保留指定客户的服务端套接字副本，不持有客户端端点。
struct PeerEof {
    peer: WlClientId,
    socket: UnixStream,
}

impl PeerEof {
    // 并行测试可能短暂继承客户端端点。drop 返回并不保证零超时派发已经能看到 EOF。
    fn wait(self, display: &Display<NestedCompositor>) {
        use smithay::reexports::rustix::{
            event::{PollFd, PollFlags, poll},
            io::Errno,
            net::{RecvFlags, recv},
        };

        fn ready(fd: &impl AsFd, deadline: Instant, label: &str) -> PollFlags {
            let mut fds = [PollFd::new(fd, PollFlags::IN)];
            loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(!remaining.is_zero(), "{label} 等待超时");
                match poll(&mut fds, Some(&remaining.try_into().unwrap())) {
                    Err(Errno::INTR) => continue,
                    Err(e) => panic!("{label} poll 失败: {e}"),
                    Ok(0) => panic!("{label} 等待超时"),
                    Ok(_) => {
                        let flags = fds[0].revents();
                        assert!(
                            !flags.intersects(PollFlags::ERR | PollFlags::NVAL),
                            "{label} 异常: {flags:?}"
                        );
                        return flags;
                    }
                }
            }
        }

        let deadline = Instant::now() + Duration::from_secs(2);
        let flags = ready(&self.socket, deadline, "目标客户 EOF");
        assert!(flags.intersects(PollFlags::IN | PollFlags::HUP));
        // 非空缓冲区的零返回才证明 EOF。不能消费、跳过或替客户派发任何残留请求。
        match recv(
            &self.socket,
            &mut [0_u8; 1][..],
            RecvFlags::PEEK | RecvFlags::DONTWAIT,
        ) {
            Ok((_, 0)) => {}
            Ok(_) => panic!("目标客户仍有未读请求: {:?}", self.peer),
            Err(e) => panic!("目标客户 EOF 检查失败: {e}"),
        }
        // Display 就绪只能作为附加条件，不能单靠另一客户的可读事件判定本端断连。
        let flags = ready(display, deadline, "Display");
        assert!(flags.contains(PollFlags::IN) && !flags.contains(PollFlags::HUP));
    }
}

struct TestClient {
    conn: Connection,
    server_id: WlClientId,
    queue: EventQueue<ClientEvents>,
    events: ClientEvents,
}

impl TestClient {
    /// 每个客户端独占一个 socketpair，作用域结束时关闭；测试无需 Winit 或外部 socket。
    fn connect(display: &mut Display<NestedCompositor>, state: &mut NestedCompositor) -> Self {
        Self::connect_with_frames(display, state, false)
    }

    fn connect_with_frames(
        display: &mut Display<NestedCompositor>,
        state: &mut NestedCompositor,
        observe_frames: bool,
    ) -> Self {
        Self::from_pair(display, state, observe_frames, UnixStream::pair().unwrap())
    }

    fn connect_watched(
        display: &mut Display<NestedCompositor>,
        state: &mut NestedCompositor,
        observe_frames: bool,
    ) -> (Self, PeerEof) {
        let pair = UnixStream::pair().unwrap();
        let socket = pair.0.try_clone().unwrap();
        let client = Self::from_pair(display, state, observe_frames, pair);
        let peer = client.server_id.clone();
        (client, PeerEof { peer, socket })
    }

    fn from_pair(
        display: &mut Display<NestedCompositor>,
        state: &mut NestedCompositor,
        observe_frames: bool,
        (server, client): (UnixStream, UnixStream),
    ) -> Self {
        let server_id = display
            .handle()
            .insert_client(server, Arc::new(NestedClientData::default()))
            .unwrap()
            .id();
        let conn = Connection::from_socket(client).unwrap();
        let queue = conn.new_event_queue();
        conn.display().get_registry(&queue.handle(), ());
        let mut client = Self {
            conn,
            server_id,
            queue,
            events: ClientEvents {
                observe_frames,
                ..ClientEvents::default()
            },
        };
        client.pump(display, state);
        client
    }

    /// 同一线程交替驱动两端；无事件时立即返回，使漏发协议事件表现为断言失败。
    fn pump(&mut self, display: &mut Display<NestedCompositor>, state: &mut NestedCompositor) {
        self.conn.flush().unwrap();
        display.dispatch_clients(state).unwrap();
        state.flush_content_pointer();
        // 逐客户端 flush 才能保留底层 socket 的写入错误。
        display
            .backend()
            .flush(Some(self.server_id.clone()))
            .unwrap();
        self.receive_pending();
    }

    // 对端整条连接关闭后只派发一轮，按本版本的事件循环结算。不发 sync，
    // 以免补泵掩盖本轮漏发的事件。派发请求数为零也可能已经处理了 EOF。
    fn receive_peer_eof(
        &mut self,
        display: &mut Display<NestedCompositor>,
        state: &mut NestedCompositor,
        peer: &WlClientId,
        watch: PeerEof,
    ) {
        assert_eq!(&watch.peer, peer);
        watch.wait(display);
        display.dispatch_clients(state).unwrap();
        let handle = display.handle().backend_handle();
        assert!(handle.get_client_data(peer.clone()).is_err());
        assert!(handle.get_client_data(self.server_id.clone()).is_ok());
        state.finish_removals().unwrap();
        state.flush_content_pointer();
        display
            .backend()
            .flush(Some(self.server_id.clone()))
            .unwrap();
        self.receive_pending();
    }

    fn receive_pending(&mut self) {
        if let Some(guard) = self.queue.prepare_read() {
            match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(err)) if err.kind() == ErrorKind::WouldBlock => {}
                Err(err) => panic!("读取 Wayland 事件失败: {err}"),
            }
        }
        self.queue.dispatch_pending(&mut self.events).unwrap();
    }

    fn xdg_surface(&self) -> (wl_surface::WlSurface, xdg_surface::XdgSurface) {
        let qh = self.queue.handle();
        let surface = self
            .events
            .compositor
            .as_ref()
            .unwrap()
            .create_surface(&qh, ());
        let xdg = self
            .events
            .shell
            .as_ref()
            .unwrap()
            .get_xdg_surface(&surface, &qh, ());
        (surface, xdg)
    }

    fn open_window(&self) -> xdg_toplevel::XdgToplevel {
        let (surface, xdg) = self.xdg_surface();
        let window = xdg.get_toplevel(&self.queue.handle(), ());
        surface.commit();
        window
    }

    fn bind_data_device(&self) -> wl_data_device::WlDataDevice {
        let seat = self.events.seat.as_ref().unwrap();
        seat.get_keyboard(&self.queue.handle(), ());
        self.events
            .manager
            .as_ref()
            .unwrap()
            .get_data_device(seat, &self.queue.handle(), ())
    }
}

fn server() -> (Display<NestedCompositor>, NestedCompositor) {
    let display = Display::new().unwrap();
    let state = NestedCompositor::new(
        display.handle(),
        SkyMirrorConfig::default(),
        "test".into(),
        OutputSize {
            width: 800,
            height: 600,
        },
    )
    .unwrap();
    (display, state)
}

#[test]
fn decoration_requests_keep_server_side_mode_and_receive_configure() {
    use zxdg_toplevel_decoration_v1::Mode;
    let (mut display, mut state) = server();
    let mut client = TestClient::connect(&mut display, &mut state);
    let qh = client.queue.handle();
    let (surface, xdg) = client.xdg_surface();
    let window = xdg.get_toplevel(&qh, ());
    let decoration = client
        .events
        .decorations
        .as_ref()
        .expect("装饰协议 global")
        .get_toplevel_decoration(&window, &qh, ());
    surface.commit();
    client.pump(&mut display, &mut state);
    assert_eq!(
        client.events.decoration_modes,
        [wayland_client::WEnum::Value(Mode::ServerSide)]
    );

    // 即使有效模式相同，set_mode 和 unset_mode 也各自需要 xdg_surface.configure。
    for request in [Some(Mode::ClientSide), None] {
        let before = client.events.configures;
        match request {
            Some(mode) => decoration.set_mode(mode),
            None => decoration.unset_mode(),
        }
        client.pump(&mut display, &mut state);
        assert_eq!(client.events.configures, before + 1);
        assert!(
            client
                .events
                .decoration_modes
                .iter()
                .all(|mode| *mode == wayland_client::WEnum::Value(Mode::ServerSide))
        );
    }
}

#[test]
fn a_popup_cannot_grab_without_an_input_serial_from_its_parent() {
    // 真实协议请求没有对应的按键或按钮。必须拒绝，并保留原窗口的键盘焦点。
    let (mut display, mut state) = server();
    let mut client = TestClient::connect(&mut display, &mut state);
    let qh = client.queue.handle();
    let (root, parent) = client.xdg_surface();
    let _window = parent.get_toplevel(&qh, ());
    root.commit();
    client.pump(&mut display, &mut state);
    let keyboard = state.seat.get_keyboard().unwrap();
    let previous = keyboard.current_focus().unwrap();
    let (_surface, shell) = client.xdg_surface();
    let pos = client
        .events
        .shell
        .as_ref()
        .unwrap()
        .create_positioner(&qh, ());
    pos.set_size(80, 30);
    pos.set_anchor_rect(3, 4, 20, 10);
    let popup = shell.get_popup(Some(&parent), &pos, &qh, ());
    popup.grab(client.events.seat.as_ref().unwrap(), 0);
    client.pump(&mut display, &mut state);
    assert_eq!(client.events.popup_done, 1);
    assert_eq!(keyboard.current_focus(), Some(previous));
    assert!(!keyboard.is_grabbed());
    assert!(!state.seat.get_pointer().unwrap().is_grabbed());
}

#[test]
fn nested_menus_return_both_grabs_when_the_parent_becomes_hidden() {
    // 两个不同连接。第二个窗口拥有一个菜单和复用同一按下序号的子菜单。
    let (mut display, mut state) = server();
    let mut first = TestClient::connect(&mut display, &mut state);
    first.open_window();
    first.pump(&mut display, &mut state);
    let mut client = TestClient::connect(&mut display, &mut state);
    let qh = client.queue.handle();
    let (root, parent) = client.xdg_surface();
    let _role = parent.get_toplevel(&qh, ());
    root.commit();
    client.pump(&mut display, &mut state);
    let keyboard = state.seat.get_keyboard().unwrap();
    let pointer = state.seat.get_pointer().unwrap();
    let root_focus = keyboard.current_focus().unwrap();
    assert_eq!(root_focus.client().unwrap().id(), client.server_id);
    let serial = SERIAL_COUNTER.next_serial();
    state.remember_press(serial, Some(root_focus.clone()));
    let pos = client
        .events
        .shell
        .as_ref()
        .unwrap()
        .create_positioner(&qh, ());
    pos.set_size(64, 24);
    pos.set_anchor_rect(4, 4, 20, 12);
    let mut parent_role = parent;
    let mut stack = Vec::new();
    for _ in 0..2 {
        let (surface, shell) = client.xdg_surface();
        let popup = shell.get_popup(Some(&parent_role), &pos, &qh, ());
        popup.grab(client.events.seat.as_ref().unwrap(), serial.into());
        surface.commit();
        client.pump(&mut display, &mut state);
        assert!(keyboard.has_grab(serial));
        assert!(pointer.has_grab(serial));
        assert_ne!(keyboard.current_focus().unwrap(), root_focus);
        stack.push((popup, surface, parent_role));
        parent_role = shell;
    }
    // 切至第一个客户端后，旧菜单既不能截获键盘，也不能在将来恢复时重现。
    alt(&mut state, XKB_KEY_1);
    alt(&mut state, XKB_KEY_F);
    client.pump(&mut display, &mut state);
    assert_eq!(client.events.popup_done, 2);
    assert!(!keyboard.is_grabbed());
    assert!(!pointer.is_grabbed());
    assert_eq!(
        keyboard.current_focus().unwrap().client().unwrap().id(),
        first.server_id
    );
    assert!(state.popup_owner().is_none());
    // 客户端按子菜单在前的协议顺序解除角色并结束连接。
    for (popup, _, _) in stack.into_iter().rev() {
        popup.destroy();
    }
    client.pump(&mut display, &mut state);
}

#[test]
fn popup_initial_configure_and_reposition_reach_client() {
    let (mut display, mut state) = server();
    let mut client = TestClient::connect(&mut display, &mut state);
    let qh = client.queue.handle();
    let (parent_surface, parent) = client.xdg_surface();
    let _window = parent.get_toplevel(&qh, ());
    parent_surface.commit();
    client.pump(&mut display, &mut state);

    let (surface, xdg) = client.xdg_surface();
    let positioner = client
        .events
        .shell
        .as_ref()
        .unwrap()
        .create_positioner(&qh, ());
    positioner.set_size(20, 10);
    positioner.set_anchor_rect(2, 3, 10, 10);
    positioner.set_anchor(xdg_positioner::Anchor::BottomRight);
    positioner.set_gravity(xdg_positioner::Gravity::BottomRight);
    let popup = xdg.get_popup(Some(&parent), &positioner, &qh, ());
    client.pump(&mut display, &mut state);
    assert!(client.events.popup_geometry.is_empty());
    let before = client.events.configures;
    surface.commit();
    client.pump(&mut display, &mut state);
    assert_eq!(client.events.popup_geometry, [(12, 13, 20, 10)]);
    assert_eq!(client.events.configures, before + 1);

    // 复用 positioner 并改变尺寸和偏移，检查回包携带原 token 与新几何。
    positioner.set_offset(-4, 5);
    positioner.set_size(30, 15);
    popup.reposition(&positioner, 42);
    client.pump(&mut display, &mut state);
    assert_eq!(client.events.repositioned, [42]);
    assert_eq!(
        client.events.popup_geometry,
        [(12, 13, 20, 10), (8, 18, 30, 15)]
    );
    assert_eq!(client.events.configures, before + 2);
}

#[test]
fn spawned_terminal_reaches_its_wayland_server() {
    use std::{env, ffi::OsStr};
    const TEST: &str = "linux_nested::protocol_tests::spawned_terminal_reaches_its_wayland_server";
    const CASE: &str = "SM_TEST_TERMINAL_ROUTE";

    // 同一测试程序扮演隔离驱动和终端。终端只能从生产代码传入的环境选路。
    if env::args_os().next().as_deref() == Some(OsStr::new("/proc/self/exe")) {
        let fallback = env::var(CASE).unwrap() == "fallback";
        assert!(env::var_os("WAYLAND_SOCKET").is_none());
        let name = PathBuf::from(env::var_os("WAYLAND_DISPLAY").unwrap());
        let dir = PathBuf::from(env::var_os("XDG_RUNTIME_DIR").unwrap());
        assert_eq!(name.is_absolute(), fallback);
        if fallback {
            assert!(name.parent() == Some(dir.as_path()));
        }
        Connection::connect_to_env().unwrap().roundtrip().unwrap();
        return;
    }

    if env::var_os(CASE).is_none() {
        runtime_socket::with_private_test_dir(|root| {
            let host_path = root.join("host");
            let host = ListeningSocket::bind_absolute(host_path.clone()).unwrap();
            for case in ["relative", "fallback"] {
                let mut driver = Command::new("timeout");
                driver
                    .env_clear()
                    .arg("15s")
                    .arg(env::current_exe().unwrap())
                    .args(["--exact", TEST])
                    .env(CASE, case)
                    .env("WAYLAND_DISPLAY", &host_path)
                    .env("WAYLAND_SOCKET", "stale");
                if case == "relative" {
                    driver.env("XDG_RUNTIME_DIR", root);
                }
                let output = driver.output().unwrap();
                assert!(
                    host.accept().unwrap().is_none(),
                    "{case}: connected to host"
                );
                assert!(
                    output.status.success()
                        && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                    "{case}: driver failed or did not run"
                );
            }
        });
        return;
    }

    // 只允许上面的合成驱动进入绑定路径，不借用测试运行者的桌面。
    assert!(env::var_os("WAYLAND_SOCKET").as_deref() == Some(OsStr::new("stale")));
    let host = PathBuf::from(env::var_os("WAYLAND_DISPLAY").unwrap());
    let root = host.parent().unwrap();
    assert!(root.parent() == Some(Path::new("/tmp")) && host.ends_with("host"));
    let xdg = env::var_os("XDG_RUNTIME_DIR");
    match env::var(CASE).unwrap().as_str() {
        "relative" => assert!(xdg.as_deref() == Some(root.as_os_str())),
        "fallback" => assert!(xdg.is_none()),
        _ => panic!("unexpected terminal test case"),
    }

    struct Reap(std::process::Child);
    impl Drop for Reap {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let bind = || bind_wayland_socket(Runtime::from_env().unwrap(), false).unwrap();
    let (a, b) = (bind(), bind());
    for (target, other) in [(&a, &b), (&b, &a)] {
        let (mut display, mut state) = server();
        state.socket_name = target.name.clone();
        state.config.terminal_command = format!("/proc/self/exe --exact {TEST}");
        let (pid, child) = state.spawn_terminal().unwrap();
        let mut child = Reap(child);
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut connected = false;
        loop {
            assert!(Instant::now() < deadline, "terminal roundtrip timed out");
            if let Some(stream) = target.listener.accept().unwrap() {
                let mut handle = display.handle();
                let client = handle
                    .insert_client(stream, Arc::new(NestedClientData::default()))
                    .unwrap();
                assert_eq!(client.get_credentials(&handle).unwrap().pid as u32, pid);
                assert!(!connected, "unexpected second connection");
                connected = true;
            }
            display.dispatch_clients(&mut state).unwrap();
            state.flush_content_pointer();
            display.flush_clients().unwrap();
            if let Some(status) = child.0.try_wait().unwrap() {
                assert!(status.success() && connected);
                break;
            }
            thread::sleep(Duration::from_millis(1));
        }
        assert!(other.listener.accept().unwrap().is_none());
    }
}

#[test]
fn nested_starts_with_unallocated_window_ids() {
    let (_display, state) = server();
    assert!(state.windows.is_empty());
    assert_eq!(state.core.registry.next_id(), 1);
    assert!(state.core.registry.get(1).is_none());
}

#[test]
fn failed_run_leaves_the_saved_layout_untouched() {
    let (_display, mut state) = server();
    let file = tests::TempFileGuard::new("runtime");
    state.core.dispatch_action(Action::SetLayoutGrid);
    state.save_session_to_path(&file.0).unwrap();
    let before = std::fs::read(&file.0).unwrap();
    state.core.dispatch_action(Action::SetLayoutSplit);

    let error = state
        .finish_session(&file.0, Err("帧渲染失败".into()))
        .unwrap_err();
    assert_eq!(error.to_string(), "帧渲染失败");
    let after = std::fs::read(&file.0).unwrap();
    assert!(after == before, "运行失败时覆盖了已保存的布局");
}

#[test]
fn failed_restore_preserves_history_and_reaps_pending_child() {
    let (_display, mut state) = server();
    let file = tests::TempFileGuard::new("restore");
    state.save_session_to_path(&file.0).unwrap();
    let mut invalid = SessionState::load_from_path(&file.0).unwrap();
    invalid.workspaces.clear();
    for bytes in [
        b"{".to_vec(),
        vec![0xff],
        serde_json::to_vec(&invalid).unwrap(),
    ] {
        std::fs::write(&file.0, &bytes).unwrap();
        let restored = state.load_session_from_path(&file.0);
        assert!(restored.is_err());
        let child = Command::new("sleep").arg("30").spawn().unwrap();
        let pid = child.id();
        apply_spawn_attempt(
            &mut state.pending_spawn,
            Some(0),
            Some((pid, Some(child))),
            Instant::now(),
        );
        assert!(state.pending_spawn.is_some());
        let error = state.finish_session(&file.0, restored).unwrap_err();
        assert!(state.pending_spawn.is_none());
        assert!(!Path::new(&format!("/proc/{pid}")).try_exists().unwrap());
        assert!(error.to_string().contains("停止保存会话"));
        assert_eq!(std::fs::read(&file.0).unwrap(), bytes);
    }
}

#[test]
fn dangling_session_link_is_not_a_first_start() {
    let (_display, mut state) = server();
    let file = tests::TempFileGuard::new("link");
    let target = file.0.with_extension("missing");
    std::os::unix::fs::symlink(&target, &file.0).unwrap();
    let restored = state.load_session_from_path(&file.0);
    assert!(state.finish_session(&file.0, restored).is_err());
    assert_eq!(std::fs::read_link(&file.0).unwrap(), target);
    assert!(!target.try_exists().unwrap());
}

#[test]
fn first_start_and_successful_restore_save_the_new_layout() {
    let (_display, mut state) = server();
    let file = tests::TempFileGuard::new("normal");
    state.load_session_from_path(&file.0).unwrap();
    state.core.dispatch_action(Action::SetLayoutGrid);
    state.finish_session(&file.0, Ok(())).unwrap();

    let (_display, mut restored) = server();
    restored.load_session_from_path(&file.0).unwrap();
    assert_eq!(
        restored.core.compositor.current_workspace().unwrap().layout,
        LayoutMode::Grid
    );
    restored.core.dispatch_action(Action::SetLayoutSplit);
    restored.finish_session(&file.0, Ok(())).unwrap();
    let saved = SessionState::load_from_path(&file.0).unwrap();
    assert_eq!(
        workspace_from_session(&saved.workspaces[0]).layout,
        LayoutMode::Split
    );
}

#[test]
fn shutdown_preserves_dispatch_error_and_rejects_failed_save() {
    // 可执行文件是普通文件，不可能在其下创建会话目录，无需修改真实用户配置。
    let (_display, mut state) = server();
    let invalid = std::env::current_exe().unwrap().join("session.json");
    let saved = state.finish_session(&invalid, Ok(())).unwrap_err();
    assert!(saved.to_string().contains("保存会话"));

    // 运行失败时不尝试保存，即使目标不可写也要保留原始错误。
    let failed = state.finish_session(&invalid, Err("帧渲染失败".into()));
    assert_eq!(failed.unwrap_err().to_string(), "帧渲染失败");
}

/// 经 Nested 的快捷键入口执行完整按下与释放，避免修饰键污染下一次断言。
fn alt(state: &mut NestedCompositor, key: u32) {
    state.handle_compositor_shortcut(XKB_KEY_ALT_L, KeyState::Pressed);
    assert!(state.handle_compositor_shortcut(key, KeyState::Pressed));
    assert!(state.handle_compositor_shortcut(key, KeyState::Released));
    state.handle_compositor_shortcut(XKB_KEY_ALT_L, KeyState::Released);
}

fn send_test_x_edge(state: &mut NestedCompositor, edge: KeyState) {
    let keyboard = state.seat.get_keyboard().unwrap();
    keyboard.input::<(), _>(
        state,
        (45_u32 + 8).into(),
        edge,
        SERIAL_COUNTER.next_serial(),
        0,
        |_, _, _| FilterResult::Forward,
    );
}

enum CallbackTag {
    Frame(u32),
    Barrier(u32),
}

impl Dispatch<wl_callback::WlCallback, CallbackTag> for ClientEvents {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        tag: &CallbackTag,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            match *tag {
                CallbackTag::Frame(id) => state.frame_done.push(id),
                CallbackTag::Barrier(id) => state.barrier = id,
            }
        }
    }
}

impl TestClient {
    // 逐连接确认屏障，空读不能证明没有收到回调。
    fn sync_frames(
        &mut self,
        display: &mut Display<NestedCompositor>,
        state: &mut NestedCompositor,
    ) -> Vec<u32> {
        let next = self.events.barrier + 1;
        self.conn
            .display()
            .sync(&self.queue.handle(), CallbackTag::Barrier(next));
        for _ in 0..16 {
            self.pump(display, state);
            if self.events.barrier == next {
                return std::mem::take(&mut self.events.frame_done);
            }
        }
        panic!("missing display.sync {next}");
    }

    fn frame_window(
        &mut self,
        display: &mut Display<NestedCompositor>,
        state: &mut NestedCompositor,
    ) -> (
        wl_surface::WlSurface,
        xdg_surface::XdgSurface,
        xdg_toplevel::XdgToplevel,
    ) {
        let before = self.events.configures;
        let (surface, xdg) = self.xdg_surface();
        let top = xdg.get_toplevel(&self.queue.handle(), ());
        surface.commit();
        assert!(self.sync_frames(display, state).is_empty());
        assert!(self.events.configures > before);
        assert!(self.sync_frames(display, state).is_empty());
        (surface, xdg, top)
    }

    fn request_frames(&self, surface: &wl_surface::WlSurface, ids: &[u32]) {
        for &id in ids {
            surface.frame(&self.queue.handle(), CallbackTag::Frame(id));
        }
        surface.commit();
    }

    fn test_pixel(&self) -> wayland_client::protocol::wl_buffer::WlBuffer {
        self.shm_buffer(1, 1)
    }

    fn shm_buffer(&self, w: i32, h: i32) -> wayland_client::protocol::wl_buffer::WlBuffer {
        use smithay::reexports::rustix::fs::{MemfdFlags, memfd_create};
        use wayland_client::protocol::wl_shm::Format;

        assert!(w > 0 && h > 0);
        let qh = self.queue.handle();
        let fd = memfd_create(c"sky-mirror-pixel", MemfdFlags::CLOEXEC).unwrap();
        let file = std::fs::File::from(fd);
        let size = 4 * w * h;
        file.set_len(size as u64).unwrap();
        let shm = self.events.shm.as_ref().unwrap();
        let pool = shm.create_pool(file.as_fd(), size, &qh, TestPixel);
        let pixel = pool.create_buffer(0, w, h, 4 * w, Format::Xrgb8888, &qh, TestPixel);
        pool.destroy();
        pixel
    }
}

// 只模拟宿主提交结果，沿用生产采样；客户端观察真实协议事件。
fn submitted_frame(state: &mut NestedCompositor) -> Vec<(WindowId, f32)> {
    let mut layers = Vec::new();
    let ids = state.visit_frame_cards(&state.current_placements(), |card| {
        layers.push((card.window_id, card.opacity));
    });
    state.complete_frame(ids, Ok(())).unwrap();
    layers
}

#[test]
fn popup_frames_wait_for_root_remap() {
    use smithay::backend::{SwapBuffersError::AlreadySwapped, renderer::test::DummyRenderer};

    let (mut d, mut s) = server();
    let mut c = TestClient::connect_with_frames(&mut d, &mut s, true);
    let (root, parent, _top) = c.frame_window(&mut d, &mut s);
    let (w, h) = *c.events.sizes.last().unwrap();
    root.attach(Some(&c.shm_buffer(w, h)), 0, 0);
    root.commit();
    c.sync_frames(&mut d, &mut s);
    let q = c.queue.handle();
    let pos = c.events.shell.as_ref().unwrap().create_positioner(&q, ());
    pos.set_size(1, 1);
    pos.set_anchor_rect(0, 0, 1, 1);
    let (menu, shell) = c.xdg_surface();
    let popup = shell.get_popup(Some(&parent), &pos, &q, ());
    menu.commit();
    c.sync_frames(&mut d, &mut s);
    assert_eq!(c.events.popup_geometry.last(), Some(&(0, 0, 1, 1)));
    menu.attach(Some(&c.test_pixel()), 0, 0);
    c.request_frames(&menu, &[1]);
    assert!(c.sync_frames(&mut d, &mut s).is_empty());

    // 真实客户端和绘制候选，只有渲染器和宿主提交结果为替身。
    let prepare = |s: &mut NestedCompositor| {
        let placements = s.current_placements();
        s.popup_elements(&mut DummyRenderer, &placements).len()
    };
    assert_eq!(prepare(&mut s), 1);
    s.complete_frame(FrameRecipients::new(), Ok(())).unwrap();
    assert_eq!(c.sync_frames(&mut d, &mut s), [1]);

    // 失败帧留下旧请求。根解映后即使菜单仍有缓冲，新旧请求都不能提前完成。
    c.request_frames(&menu, &[2]);
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
    assert_eq!(prepare(&mut s), 1);
    assert!(
        s.complete_frame(FrameRecipients::new(), Err(AlreadySwapped))
            .is_err()
    );
    root.attach(None, 0, 0);
    root.commit();
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
    c.request_frames(&menu, &[3]);
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
    assert_eq!(prepare(&mut s), 0);
    s.complete_frame(FrameRecipients::new(), Ok(())).unwrap();
    assert!(c.sync_frames(&mut d, &mut s).is_empty());

    // 空提交和 ACK 后仍不绘制。重新挂缓冲并成功提交才一次收齐。
    let before = c.events.configures;
    root.commit();
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
    assert!(c.events.configures > before);
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
    assert_eq!(prepare(&mut s), 0);
    s.complete_frame(FrameRecipients::new(), Ok(())).unwrap();
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
    root.attach(Some(&c.shm_buffer(w, h)), 0, 0);
    root.commit();
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
    for expected in [&[2, 3][..], &[]] {
        assert_eq!(prepare(&mut s), 1);
        s.complete_frame(FrameRecipients::new(), Ok(())).unwrap();
        assert_eq!(c.sync_frames(&mut d, &mut s), expected);
    }
    assert_eq!(c.events.popup_done, 0);
    popup.destroy();
}

#[test]
fn frame_callbacks_wait_for_visible_slot_without_new_commit() {
    let (mut d, mut s) = server();
    s.config.animation.enabled = false;
    alt(&mut s, XKB_KEY_G);
    let mut a = TestClient::connect(&mut d, &mut s);
    let mut b = TestClient::connect(&mut d, &mut s);
    let first = a.frame_window(&mut d, &mut s);
    let id = s.core.compositor.focus.window.unwrap();
    let second = b.frame_window(&mut d, &mut s);
    let other = s.core.compositor.focus.window.unwrap();
    assert!(s.core.move_focused_window_to_slot(0));
    s.sync_layout_and_configure();
    a.request_frames(&first.0, &[101, 102]);
    b.request_frames(&second.0, &[201]);
    assert!(a.sync_frames(&mut d, &mut s).is_empty());
    assert!(b.sync_frames(&mut d, &mut s).is_empty());
    assert_eq!(submitted_frame(&mut s), [(other, 1.0)]);
    assert_eq!(b.sync_frames(&mut d, &mut s), [201]);
    for _ in 0..2 {
        submitted_frame(&mut s);
        assert!(a.sync_frames(&mut d, &mut s).is_empty());
        assert!(b.sync_frames(&mut d, &mut s).is_empty());
        assert_eq!(s.windows[&id].pending_callbacks.len(), 2);
    }
    assert!(!s.needs_redraw);
    alt(&mut s, XKB_KEY_J);
    assert!(s.needs_redraw);
    assert_eq!(submitted_frame(&mut s), [(id, 1.0)]);
    assert_eq!(a.sync_frames(&mut d, &mut s), [101, 102]);
    submitted_frame(&mut s);
    assert!(a.sync_frames(&mut d, &mut s).is_empty());
    assert!(b.sync_frames(&mut d, &mut s).is_empty());
}

#[test]
fn root_frame_completes_only_the_captured_prefix() {
    let (mut d, mut s) = server();
    s.config.animation.enabled = false;
    let mut c = TestClient::connect(&mut d, &mut s);
    let (surface, _xdg, _top) = c.frame_window(&mut d, &mut s);
    let id = s.core.compositor.focus.window.unwrap();
    let capture = |s: &NestedCompositor, expected: usize| {
        let mut layers = Vec::new();
        let batch = s.visit_frame_cards(&s.current_placements(), |card| {
            layers.push((card.window_id, card.opacity));
        });
        assert_eq!(layers, [(id, 1.0)]);
        assert_eq!(batch.len(), 1);
        assert_eq!(s.windows[&id].pending_callbacks.len(), expected);
        batch
    };

    // 同一根连续挂图，采样之后的第二批请求不能借第一帧完成。
    let first = c.test_pixel();
    surface.attach(Some(&first), 0, 0);
    c.request_frames(&surface, &[101, 102]);
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
    let batch = capture(&s, 2);
    let next = c.test_pixel();
    surface.attach(Some(&next), 0, 0);
    c.request_frames(&surface, &[201, 202]);
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
    assert_eq!(s.windows[&id].pending_callbacks.len(), 4);
    s.complete_frame(batch, Ok(())).unwrap();
    assert_eq!(c.sync_frames(&mut d, &mut s), [101, 102]);
    assert_eq!(s.windows[&id].pending_callbacks.len(), 2);
    // 只驱动采样及模拟提交成功，不依赖事件循环自动重绘。
    assert_eq!(submitted_frame(&mut s), [(id, 1.0)]);
    assert_eq!(c.sync_frames(&mut d, &mut s), [201, 202]);

    let empty = capture(&s, 0);
    c.request_frames(&surface, &[301]);
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
    s.complete_frame(empty, Ok(())).unwrap();
    assert!(c.sync_frames(&mut d, &mut s).is_empty());

    // 同一角色完成解映、空交、配置确认及重挂，旧批已无资格，请求仍在。
    let stale = capture(&s, 1);
    let before = c.events.configures;
    surface.attach(None, 0, 0);
    surface.commit();
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
    assert!(s.windows[&id].explicitly_unmapped);
    assert_eq!(c.events.configures, before);
    surface.commit();
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
    assert_eq!(c.events.configures, before + 1);
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
    let remap = c.test_pixel();
    surface.attach(Some(&remap), 0, 0);
    c.request_frames(&surface, &[302]);
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
    assert_eq!(s.core.compositor.focus.window, Some(id));
    assert!(!s.windows[&id].explicitly_unmapped);
    assert!(s.windows[&id].pending_buffer.is_some());
    assert_eq!(s.windows[&id].pending_callbacks.len(), 2);
    s.complete_frame(stale, Ok(())).unwrap();
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
    assert_eq!(s.windows[&id].pending_callbacks.len(), 2);
    assert_eq!(submitted_frame(&mut s), [(id, 1.0)]);
    assert_eq!(c.sync_frames(&mut d, &mut s), [301, 302]);
    assert!(s.windows[&id].pending_callbacks.is_empty());
    submitted_frame(&mut s);
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
}

#[test]
fn frame_callbacks_survive_failed_submit_before_first_buffer() {
    use smithay::backend::SwapBuffersError::AlreadySwapped;
    let (mut d, mut s) = server();
    let mut c = TestClient::connect(&mut d, &mut s);
    let w = c.frame_window(&mut d, &mut s);
    let id = s.core.compositor.focus.window.unwrap();
    w.0.frame(&c.queue.handle(), CallbackTag::Frame(1));
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
    assert!(s.windows[&id].pending_callbacks.is_empty());
    c.request_frames(&w.0, &[2]);
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
    assert!(s.windows[&id].texture.is_none() && s.windows[&id].pending_buffer.is_none());
    let ids = s.visit_frame_cards(&s.current_placements(), |_| {});
    assert!(matches!(
        s.complete_frame(ids, Err(AlreadySwapped)),
        Err(AlreadySwapped)
    ));
    assert!(s.needs_redraw);
    assert_eq!(s.windows[&id].pending_callbacks.len(), 2);
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
    submitted_frame(&mut s);
    assert_eq!(c.sync_frames(&mut d, &mut s), [1, 2]);
    let pixel = c.test_pixel();
    w.0.attach(Some(&pixel), 0, 0);
    w.0.commit();
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
    assert!(s.windows[&id].pending_buffer.is_some());
    c.request_frames(&w.0, &[3]);
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
    submitted_frame(&mut s);
    assert_eq!(c.sync_frames(&mut d, &mut s), [3]);
}

#[test]
fn frame_callbacks_follow_sampled_cards_not_client_or_focus() {
    let (mut d, mut s) = server();
    s.config.animation.enabled = true;
    s.config.animation.card_flip_duration_ms = 240;
    s.flip_style = CardFlipStyle::CrossFade;
    alt(&mut s, XKB_KEY_S);
    let mut c = TestClient::connect(&mut d, &mut s);
    let a = c.frame_window(&mut d, &mut s);
    let first = s.core.compositor.focus.window.unwrap();
    let b = c.frame_window(&mut d, &mut s);
    let second = s.core.compositor.focus.window.unwrap();
    let mut check = |s: &mut NestedCompositor, seq: u32, expected: &[u32]| {
        c.request_frames(&a.0, &[100 + seq]);
        c.request_frames(&b.0, &[200 + seq]);
        assert!(c.sync_frames(&mut d, s).is_empty());
        let layers = submitted_frame(s);
        let mut got = c.sync_frames(&mut d, s);
        got.sort_unstable(); // 不约束两个根面之间的顺序。
        assert_eq!(got, expected);
        layers
    };
    assert_eq!(check(&mut s, 1, &[101, 201]).len(), 2);
    assert!(s.core.move_focused_window_to_slot(0));
    s.sync_layout_and_configure();
    check(&mut s, 2, &[202]);
    alt(&mut s, XKB_KEY_J);
    // 入场透明也要放行活动卡，立即反向后同一透明卡已成为离场端。
    assert_eq!(
        check(&mut s, 3, &[102, 103, 203]),
        [(second, 1.0), (first, 0.0)]
    );
    alt(&mut s, XKB_KEY_K);
    assert_eq!(check(&mut s, 4, &[204]), [(first, 0.0), (second, 1.0)]);
    s.anim.tick(0.08);
    check(&mut s, 5, &[205]);
    for _ in 0..3 {
        s.anim.tick(0.1);
    }
    check(&mut s, 6, &[206]);
    alt(&mut s, XKB_KEY_J);
    s.anim.tick(0.08);
    let layers = check(&mut s, 7, &[104, 105, 106, 107, 207]);
    assert_eq!(layers.len(), 2);
    assert!(layers.iter().all(|(_, alpha)| *alpha > 0.0));
}

#[test]
fn disabled_animation_rebases_layout_and_stops_active_resize() {
    let (mut d, mut s) = server();
    let mut on = s.config.clone();
    on.animation.enabled = true;
    s.apply_config(on.clone());
    let mut c = TestClient::connect(&mut d, &mut s);
    let _window = c.frame_window(&mut d, &mut s);
    let (_, id, original) = s.current_placements()[0];
    assert!(!s.anim.is_animating());

    // 即使切换前没有插值，禁用期间的尺寸变化也会让旧的稳定矩形过期。
    let mut off = on.clone();
    off.animation.enabled = false;
    s.apply_config(off.clone());
    s.resize_host((1024, 768).into());
    let target = s.current_placements()[0].2;
    assert_ne!(target, original);
    s.apply_config(on);
    assert_eq!(
        s.anim.sample_window_rect(id, NO_LAYOUT),
        rect_to_anim(target)
    );
    assert!(!s.anim.is_animating());

    // 新变化仍能启动动画，中途禁用应立即停止调度，保留最终布局重绘。
    s.resize_host((1152, 800).into());
    s.anim.tick(0.05);
    assert!(s.anim.is_animating());
    submitted_frame(&mut s);
    assert!(!s.needs_redraw);
    s.apply_config(off);
    assert!(s.needs_redraw);
    assert!(!s.anim.is_animating());
}

#[test]
fn disabled_animation_does_not_resume_flip_or_release_hidden_callbacks() {
    let (mut d, mut s) = server();
    let mut on = s.config.clone();
    on.animation.enabled = true;
    on.animation.flip_style = CardFlipStyle::CrossFade;
    on.animation.card_flip_duration_ms = 800;
    s.apply_config(on.clone());
    alt(&mut s, XKB_KEY_S);
    let mut c = TestClient::connect(&mut d, &mut s);
    let a = c.frame_window(&mut d, &mut s);
    let first = s.core.compositor.focus.window.unwrap();
    let b = c.frame_window(&mut d, &mut s);
    assert!(s.core.move_focused_window_to_slot(0));
    s.sync_layout_and_configure();
    for _ in 0..3 {
        s.anim.tick(0.1);
    }
    alt(&mut s, XKB_KEY_J);
    s.anim.tick(0.05);
    assert_eq!(submitted_frame(&mut s).len(), 2);

    // 离场卡的请求跨过关闭和重开，只能在再次翻到它时完成一次。
    c.request_frames(&b.0, &[2]);
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
    let mut off = on.clone();
    off.animation.enabled = false;
    s.apply_config(off);
    assert!(!s.anim.is_animating());
    assert_eq!(submitted_frame(&mut s), [(first, 1.0)]);
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
    s.apply_config(on);
    c.request_frames(&a.0, &[1]);
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
    assert_eq!(submitted_frame(&mut s), [(first, 1.0)]);
    assert_eq!(c.sync_frames(&mut d, &mut s), [1]);
    alt(&mut s, XKB_KEY_K);
    assert_eq!(submitted_frame(&mut s).len(), 2);
    assert_eq!(c.sync_frames(&mut d, &mut s), [2]);
    submitted_frame(&mut s);
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
}

// 与所有测试布局均不同。已移除 ID 的采样只能使用调用者提供的回退矩形。
const NO_LAYOUT: AnimRect = AnimRect {
    x: 1.0,
    y: 2.0,
    width: 3.0,
    height: 4.0,
};

#[test]
fn removed_window_layout_is_not_retained_across_repeated_destroy() {
    let (mut d, mut s) = server();
    s.config.animation.enabled = true;
    let mut c = TestClient::connect(&mut d, &mut s);
    // 同一连接反复建立和销毁角色，协议对象编号可以复用，窗口身份不能串用。
    let mut removed = Vec::new();
    for _ in 0..128 {
        let (surface, xdg, top) = c.frame_window(&mut d, &mut s);
        let id = s.core.compositor.focus.window.unwrap();
        let before = s.anim.sample_window_rect(id, NO_LAYOUT);
        assert_ne!(before, NO_LAYOUT);
        assert!(!s.anim.is_animating());
        top.destroy();
        xdg.destroy();
        surface.destroy();
        assert!(c.sync_frames(&mut d, &mut s).is_empty());
        assert!(s.windows.is_empty() && !s.core.registry.is_alive(id));
        assert!(s.surface_to_window.is_empty() && s.toplevel_to_window.is_empty());
        assert_eq!(s.anim.sample_window_rect(id, NO_LAYOUT), NO_LAYOUT, "{id}");
        removed.push(id);
    }
    let _replacement = c.frame_window(&mut d, &mut s);
    for id in removed {
        assert_eq!(s.anim.sample_window_rect(id, NO_LAYOUT), NO_LAYOUT, "{id}");
    }
}

#[test]
fn removed_window_layout_stops_on_disconnect_during_resize() {
    let (mut d, mut s) = server();
    s.config.animation.enabled = true;
    let mut c = TestClient::connect(&mut d, &mut s);
    let w = c.frame_window(&mut d, &mut s);
    let id = s.core.compositor.focus.window.unwrap();
    s.resize_host((1024, 768).into());
    s.anim.tick(0.05);
    assert!(s.anim.is_animating());
    assert_ne!(s.anim.sample_window_rect(id, NO_LAYOUT), NO_LAYOUT);
    // 关闭动画后断连仍须回收已经开始的插值，不能在下一次 tick 写回旧目标。
    s.config.animation.enabled = false;
    drop((w, c));
    for _ in 0..8 {
        d.dispatch_clients(&mut s).unwrap();
        s.flush_content_pointer();
        s.prune_disconnected_windows();
        if s.windows.is_empty() {
            break;
        }
    }
    assert!(s.windows.is_empty() && !s.core.registry.is_alive(id));
    let running = s.anim.is_animating();
    let immediate = s.anim.sample_window_rect(id, NO_LAYOUT);
    for _ in 0..3 {
        s.anim.tick(0.1);
    }
    let settled = s.anim.sample_window_rect(id, NO_LAYOUT);
    assert_eq!(
        (running, immediate, settled),
        (false, NO_LAYOUT, NO_LAYOUT),
        "{id}"
    );
}

#[test]
fn removed_window_layout_preserves_hidden_unmapped_survivor() {
    let (mut d, mut s) = server();
    s.config.animation.enabled = true;
    alt(&mut s, XKB_KEY_G);
    let mut c = TestClient::connect(&mut d, &mut s);
    let a = c.frame_window(&mut d, &mut s);
    let keep = s.core.compositor.focus.window.unwrap();
    let pixel = c.test_pixel();
    a.0.attach(Some(&pixel), 0, 0);
    a.0.commit();
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
    let (surface, xdg, top) = c.frame_window(&mut d, &mut s);
    let gone = s.core.compositor.focus.window.unwrap();
    s.resize_host((1024, 768).into());
    s.anim.tick(0.05);
    let before = s.anim.sample_window_rect(keep, NO_LAYOUT);
    assert_ne!(before, NO_LAYOUT);
    assert!(s.core.move_focused_window_to_slot(0));
    s.sync_layout_and_configure();
    assert!(s.current_placements().iter().all(|p| p.1 != keep));
    a.0.attach(None, 0, 0);
    a.0.commit();
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
    assert!(s.windows[&keep].explicitly_unmapped);
    assert_eq!(s.anim.sample_window_rect(keep, NO_LAYOUT), before);

    // 不让布局同步重建记录，以便发现整表清空或误删存活窗口的回归。
    s.config.animation.enabled = false;
    top.destroy();
    xdg.destroy();
    surface.destroy();
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
    assert!(s.windows.contains_key(&keep) && !s.windows.contains_key(&gone));
    assert_eq!(s.anim.sample_window_rect(keep, NO_LAYOUT), before);
    s.anim.tick(0.05);
    assert!(s.anim.sample_window_rect(keep, NO_LAYOUT).width > before.width);
    assert_eq!(s.anim.sample_window_rect(gone, NO_LAYOUT), NO_LAYOUT);
}

#[test]
fn remap_configures_once_after_empty_commit_without_layout_change() {
    let (mut d, mut s) = server();
    s.config.animation.enabled = false;
    let mut c = TestClient::connect(&mut d, &mut s);
    let (surface, _xdg, _top) = c.frame_window(&mut d, &mut s);
    let focus = s.core.compositor.focus;
    let id = focus.window.unwrap();
    let roots = s.surface_to_window.clone();
    let roles = s.toplevel_to_window.clone();
    let size = *c.events.sizes.last().unwrap();
    let active = c.events.activated;
    let initial = c.events.configures;
    let mut serial = c.events.last_configure.unwrap();
    let pixel = c.test_pixel();
    surface.attach(Some(&pixel), 0, 0);
    surface.commit();
    assert!(c.sync_frames(&mut d, &mut s).is_empty());

    for round in 0..2 {
        let before = initial + round;
        assert!(s.windows[&id].pending_buffer.is_some());
        for _ in 0..3 {
            surface.commit();
        }
        assert!(c.sync_frames(&mut d, &mut s).is_empty());
        assert_eq!(c.events.configures, before);
        // 首轮仅解映一次，第二轮在等待重映期间重复提交 null。
        for _ in 0..=round {
            surface.attach(None, 0, 0);
            surface.commit();
            assert!(c.sync_frames(&mut d, &mut s).is_empty());
            assert_eq!(c.events.configures, before);
            assert!(s.windows[&id].explicitly_unmapped);
            assert!(s.windows[&id].pending_buffer.is_none());
        }

        if round == 0 {
            surface.commit();
        } else {
            c.request_frames(&surface, &[20]);
        }
        assert!(c.sync_frames(&mut d, &mut s).is_empty());
        assert_eq!(
            c.events.configures,
            before + 1,
            "missing or duplicate remap configure"
        );
        let next = c.events.last_configure.unwrap();
        assert_ne!(next, serial);
        serial = next;
        assert_eq!(c.events.sizes.len(), before + 1);
        assert_eq!(c.events.sizes.last(), Some(&size));
        assert_eq!(c.events.activated, active);
        // 分派 configure 时已排队 ACK，下一屏障确认服务端已处理。
        for _ in 0..8 {
            assert!(c.sync_frames(&mut d, &mut s).is_empty());
        }
        if round == 1 {
            surface.attach(None, 0, 0);
            surface.commit();
        }
        surface.commit();
        c.request_frames(&surface, &[21, 22]);
        assert!(c.sync_frames(&mut d, &mut s).is_empty());
        s.sync_layout_and_configure();
        submitted_frame(&mut s);
        assert!(c.sync_frames(&mut d, &mut s).is_empty());
        assert!(s.windows[&id].explicitly_unmapped);
        assert_eq!(c.events.configures, before + 1);

        let next_pixel = c.test_pixel();
        surface.attach(Some(&next_pixel), 0, 0);
        surface.commit();
        assert!(c.sync_frames(&mut d, &mut s).is_empty());
        assert!(!s.windows[&id].explicitly_unmapped);
        assert!(s.windows[&id].pending_buffer.is_some());
        submitted_frame(&mut s);
        let expected: &[u32] = if round == 0 { &[21, 22] } else { &[20, 21, 22] };
        assert_eq!(c.sync_frames(&mut d, &mut s), expected);
        submitted_frame(&mut s);
        assert!(c.sync_frames(&mut d, &mut s).is_empty());
        assert_eq!(c.events.configures, before + 1);
        assert_eq!(s.core.compositor.focus, focus);
        assert_eq!(s.surface_to_window, roots);
        assert_eq!(s.toplevel_to_window, roles);
        assert_eq!(
            s.core
                .compositor
                .current_workspace()
                .unwrap()
                .slot_window(focus.slot),
            Some(id)
        );
    }
}

#[test]
fn remap_disconnect_drops_pending_handshake_and_callbacks() {
    let (mut d, mut s) = server();
    let mut c = TestClient::connect(&mut d, &mut s);
    let w = c.frame_window(&mut d, &mut s);
    let id = s.core.compositor.focus.window.unwrap();
    let pixel = c.test_pixel();
    w.0.attach(Some(&pixel), 0, 0);
    w.0.commit();
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
    assert!(s.windows[&id].pending_buffer.is_some());
    w.0.attach(None, 0, 0);
    c.request_frames(&w.0, &[1]);
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
    assert_eq!(s.windows[&id].pending_callbacks.len(), 1);
    drop((pixel, w, c));
    for _ in 0..8 {
        d.dispatch_clients(&mut s).unwrap();
        s.flush_content_pointer();
        s.prune_disconnected_windows();
        if !s.windows.contains_key(&id) {
            break;
        }
    }
    assert!(!s.windows.contains_key(&id) && !s.core.registry.is_alive(id));
    assert!(!s.surface_to_window.values().any(|v| *v == id));
    assert!(!s.toplevel_to_window.values().any(|v| *v == id));
    let mut other = TestClient::connect(&mut d, &mut s);
    let replacement = other.frame_window(&mut d, &mut s);
    assert_ne!(s.core.compositor.focus.window, Some(id));
    other.request_frames(&replacement.0, &[2]);
    assert!(other.sync_frames(&mut d, &mut s).is_empty());
    assert_eq!(other.events.configures, 1);
    submitted_frame(&mut s);
    assert_eq!(other.sync_frames(&mut d, &mut s), [2]);
}

#[test]
fn frame_callbacks_wait_for_reattach_and_do_not_transfer_on_destroy() {
    let (mut d, mut s) = server();
    s.config.animation.enabled = false;
    alt(&mut s, XKB_KEY_G);
    let mut c = TestClient::connect(&mut d, &mut s);
    let a = c.frame_window(&mut d, &mut s);
    let id = s.core.compositor.focus.window.unwrap();
    let pixel = c.test_pixel();
    a.0.attach(Some(&pixel), 0, 0);
    a.0.commit();
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
    assert!(s.windows[&id].pending_buffer.is_some());
    a.0.attach(None, 0, 0);
    c.request_frames(&a.0, &[101]);
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
    assert!(s.windows[&id].explicitly_unmapped && s.windows[&id].pending_buffer.is_none());
    c.request_frames(&a.0, &[102]);
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
    submitted_frame(&mut s);
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
    assert_eq!(s.windows[&id].pending_callbacks.len(), 2);
    // 上一帧已完成。保留解映期间采样的这一批，跨过重挂后再提交成功。
    let pending = |s: &NestedCompositor| {
        let w = &s.windows[&id];
        let [first, second] = w.pending_callbacks.as_slice() else {
            panic!("应保留两个原回调");
        };
        assert!(first.is_alive() && second.is_alive());
        assert_ne!(first.id(), second.id());
        (
            w.toplevel.wl_surface().id(),
            w.toplevel.xdg_toplevel().id(),
            [first.id(), second.id()],
        )
    };
    let original = pending(&s);
    assert!(s.windows[&id].explicitly_unmapped);
    let gap = s.visit_frame_cards(&s.current_placements(), |_| {});
    assert_eq!(gap.len(), 1);
    assert_eq!(gap[0].window, id);
    assert!(gap[0].prefix.is_none());
    assert_eq!(pending(&s), original);
    // 由实际尺寸改变触发新的 configure，确认 ack 后再重挂。
    let serial = c.events.last_configure.unwrap();
    s.resize_host((1000, 700).into());
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
    assert_ne!(c.events.last_configure.unwrap(), serial);
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
    a.0.attach(Some(&pixel), 0, 0);
    a.0.commit();
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
    assert!(s.windows[&id].pending_buffer.is_some());
    assert!(!s.windows[&id].explicitly_unmapped);
    assert_eq!(pending(&s), original);
    s.complete_frame(gap, Ok(())).unwrap();
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
    assert_eq!(pending(&s), original);
    submitted_frame(&mut s);
    assert_eq!(c.sync_frames(&mut d, &mut s), [101, 102]);
    assert!(s.windows[&id].pending_callbacks.is_empty());
    assert!(c.sync_frames(&mut d, &mut s).is_empty());

    let b = c.frame_window(&mut d, &mut s);
    assert!(s.core.move_focused_window_to_slot(0));
    s.sync_layout_and_configure();
    c.request_frames(&a.0, &[103]);
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
    submitted_frame(&mut s);
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
    assert_eq!(s.windows[&id].pending_callbacks.len(), 1);
    a.2.destroy();
    a.1.destroy();
    a.0.destroy();
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
    assert!(!s.windows.contains_key(&id) && !s.core.registry.is_alive(id));
    assert!(!s.surface_to_window.values().any(|v| *v == id));
    assert!(!s.toplevel_to_window.values().any(|v| *v == id));
    c.request_frames(&b.0, &[201]);
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
    submitted_frame(&mut s);
    assert_eq!(c.sync_frames(&mut d, &mut s), [201]);
    let replacement = c.frame_window(&mut d, &mut s);
    assert!(s.core.move_focused_window_to_slot(0));
    s.sync_layout_and_configure();
    c.request_frames(&replacement.0, &[301]);
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
    submitted_frame(&mut s);
    assert_eq!(c.sync_frames(&mut d, &mut s), [301]);
    submitted_frame(&mut s);
    assert!(c.sync_frames(&mut d, &mut s).is_empty());
}

#[test]
fn frame_sampling_uses_active_layout_only_for_missing_rects() {
    let (_display, mut s) = server();
    s.config.animation.enabled = true;
    let raw = Rect {
        x: 128,
        y: 0,
        width: 300,
        height: 200,
    };
    let goal = rect_to_anim(raw);
    for (outgoing, expected_x) in [(None, 112.0), (Some(16.0), 16.0), (Some(80.0), 72.0)] {
        s.anim = CardAnimationEngine::new();
        s.anim.set_layout_target(2, AnimRect { x: 0.0, ..goal });
        s.anim.set_layout_target(2, goal);
        if let Some(x) = outgoing {
            s.anim.set_layout_target(1, AnimRect { x: 16.0, ..goal });
            s.anim.set_layout_target(1, AnimRect { x, ..goal });
        }
        s.anim
            .trigger_card_flip(0, 1, 2, CardFlipDirection::Next, goal);
        s.anim.tick(0.1);

        // 帧内缺失的离场矩形跟随活动窗插值，公开接口仍按调用方指定的原始矩形回退。
        let mut layers = Vec::new();
        let ids = s.visit_frame_cards(&[(0, 2, raw)], |c| layers.push((c.window_id, c.rect.x)));
        assert!(ids.iter().map(|r| r.window).eq([2, 1]));
        assert_eq!(layers, [(1, expected_x), (2, 112.0)]);
        let public = s.anim.sample_slot_cards(0, 2, goal);
        assert_eq!(public[0].rect.x, outgoing.map_or(128.0, |_| expected_x));
        assert_eq!(public[1].rect.x, 112.0);
    }
}

#[test]
fn frame_callbacks_keep_four_flips_inline_without_truncating_extra_layers() {
    let (_display, mut state) = server();
    state.config.animation.enabled = true;
    let rect = Rect {
        x: 0,
        y: 0,
        width: 100,
        height: 100,
    };
    // 第五槽只作为采样输入，验证内联容量不是接收上限。
    let placements = [0_u8, 1, 2, 3, 4].map(|slot| {
        let active = u64::from(slot) * 2 + 2;
        state.anim.trigger_card_flip(
            slot,
            active - 1,
            active,
            CardFlipDirection::Next,
            rect_to_anim(rect),
        );
        (slot, active, rect)
    });
    state.anim.tick(0.05);
    for count in [4, 5] {
        let mut ids = state.visit_frame_cards(&placements[..count], |_| {});
        if count == 4 {
            assert!(!ids.spilled());
        }
        ids.sort_unstable_by_key(|r| r.window);
        assert!(ids.into_iter().map(|r| r.window).eq(1..=2 * count as u64));
    }
}

#[test]
fn unmapped_flip_endpoint_stays_out_until_new_buffer() {
    let (mut display, mut state) = server();
    state.config.animation.enabled = true;
    state.config.theme.slot_gap_px = 6;
    state.flip_style = CardFlipStyle::CardDeck;
    alt(&mut state, XKB_KEY_G);
    let mut client = TestClient::connect(&mut display, &mut state);
    let qh = client.queue.handle();
    let (surface, xdg) = client.xdg_surface();
    let _first = xdg.get_toplevel(&qh, ());
    surface.commit();
    client.pump(&mut display, &mut state);
    assert!(client.events.configures > 0);
    let first = state.core.compositor.focus.window.unwrap();
    let pixel = client.test_pixel();
    surface.attach(Some(&pixel), 0, 0);
    surface.commit();
    client.pump(&mut display, &mut state);
    assert!(state.windows[&first].pending_buffer.is_some());

    let _second = client.open_window();
    client.pump(&mut display, &mut state);
    let second = state.core.compositor.focus.window.unwrap();
    assert_ne!(first, second);
    assert!(state.core.move_focused_window_to_slot(0));
    state.sync_layout_and_configure();
    let check = |s: &NestedCompositor, active, count| {
        assert_eq!(s.core.compositor.focus.window, Some(active));
        let cards = s.anim.sample_slot_cards(0, active, AnimRect::default());
        assert_eq!(cards.len(), count);
        assert!(cards.iter().any(|card| card.window_id == active));
    };
    alt(&mut state, XKB_KEY_J);
    check(&state, first, 2);
    // 首拍的入场偏移取自翻卡时的目标尺寸。Grid 的 400×300 每边内缩 6。
    let cards = state.anim.sample_slot_cards(0, first, AnimRect::default());
    let incoming = cards.iter().find(|card| card.window_id == first).unwrap();
    assert_eq!(incoming.offset_x, 388.0 * 0.14);
    assert_eq!(incoming.offset_y, 288.0 * 0.22);
    let before = state.visit_frame_cards(&state.current_placements(), |_| {});
    let root = before.iter().find(|r| r.window == first).unwrap();
    let (generation, count) = root.prefix.as_ref().unwrap();
    assert_eq!((*count, generation.strong_count()), (0, 1));
    surface.attach(None, 0, 0);
    surface.commit();
    client.pump(&mut display, &mut state);
    assert!(state.windows[&first].pending_buffer.is_none());
    check(&state, first, 1);
    assert_eq!(generation.strong_count(), 0);
    drop(before);
    let gap = state.visit_frame_cards(&state.current_placements(), |_| {});
    assert!(gap.iter().any(|r| r.window == first && r.prefix.is_none()));
    drop(gap);

    // 空提交不代表重挂。翻出、翻回都应正常选卡，但不生成失效过渡。
    surface.commit();
    client.pump(&mut display, &mut state);
    alt(&mut state, XKB_KEY_K);
    check(&state, second, 1);
    alt(&mut state, XKB_KEY_J);
    check(&state, first, 1);
    client.pump(&mut display, &mut state);
    surface.attach(Some(&pixel), 0, 0);
    surface.commit();
    client.pump(&mut display, &mut state);
    assert!(state.windows[&first].pending_buffer.is_some());
    check(&state, first, 1);
    alt(&mut state, XKB_KEY_J);
    check(&state, second, 2);
}

#[test]
fn nested_close_flushes_the_last_key_release() {
    let (mut display, mut state) = server();
    let mut clients = Vec::new();
    let mut windows = Vec::new();
    for _ in 0..2 {
        let mut client = TestClient::connect(&mut display, &mut state);
        let qh = client.queue.handle();
        client.events.seat.as_ref().unwrap().get_keyboard(&qh, ());
        windows.push(client.open_window());
        client.pump(&mut display, &mut state);
        clients.push(client);
    }
    alt(&mut state, XKB_KEY_1);
    send_test_x_edge(&mut state, KeyState::Pressed);
    for client in &mut clients {
        client.pump(&mut display, &mut state);
    }
    let press = (45, wl_keyboard::KeyState::Pressed);
    assert_eq!(clients[0].events.key_edges, [press]);
    assert!(clients[1].events.key_edges.is_empty());

    let mut events = EventLoop::<NestedCompositor>::try_new().unwrap();
    state.needs_redraw = true;
    events.handle().insert_idle(|state| {
        send_test_x_edge(state, KeyState::Released);
        state.should_quit = true;
    });
    events.dispatch(Duration::ZERO, &mut state).unwrap();
    assert!(state.should_quit_after_dispatch().unwrap());

    // pump 会替服务端发送。这里只读客户端，再读一次检查没有重复边沿。
    for _ in 0..2 {
        for client in &mut clients {
            client.receive_pending();
        }
        assert_eq!(
            clients[0].events.key_edges,
            [press, (45, wl_keyboard::KeyState::Released)]
        );
        assert!(clients[1].events.key_edges.is_empty());
    }
}

// 受控协议回归：仅宿主边沿与时钟为合成输入，焦点和按键取自独立客户端。
mod keyboard_balance {
    use super::*;
    use KeyState::{Pressed as D, Released as U};
    use wl_keyboard::KeyState::{Pressed as Down, Released as Up};

    const X: u32 = 53;

    // 每个连接的每份键盘资源单独记账。enter 同步按住集合，不等于重新按下。
    #[derive(Default)]
    pub(super) struct Keys {
        target: Option<wl_surface::WlSurface>,
        held: HashSet<u32>,
        pending_mods: bool,
        mods: [u32; 4],
        serial: u32,
    }

    impl Keys {
        pub(super) fn observe(&mut self, event: &wl_keyboard::Event) {
            use wl_keyboard::Event::*;
            if self.pending_mods {
                assert!(matches!(event, Modifiers { .. }));
            }
            match event {
                Enter { surface, keys, .. } => {
                    assert!(self.target.replace(surface.clone()).is_none());
                    assert_eq!(keys.len() % 4, 0);
                    self.held = keys
                        .chunks_exact(4)
                        .map(|b| u32::from_ne_bytes(b.try_into().unwrap()))
                        .collect();
                    assert_eq!(self.held.len(), keys.len() / 4);
                    self.pending_mods = true;
                }
                Leave { surface, .. } => {
                    assert_eq!(self.target.take().as_ref(), Some(surface));
                    self.held.clear();
                }
                Modifiers {
                    mods_depressed,
                    mods_latched,
                    mods_locked,
                    group,
                    ..
                } => {
                    self.pending_mods = false;
                    self.mods = [*mods_depressed, *mods_latched, *mods_locked, *group];
                }
                Key {
                    key, state, serial, ..
                } => {
                    assert!(self.target.is_some());
                    match state {
                        wayland_client::WEnum::Value(Down) => {
                            assert!(self.held.insert(*key), "重复按下 {key}");
                            self.serial = *serial;
                        }
                        wayland_client::WEnum::Value(Up) => {
                            assert!(self.held.remove(key), "孤立释放 {key}");
                        }
                        _ => panic!("unexpected key state"),
                    }
                }
                _ => {}
            }
        }
    }

    fn bind(c: &mut TestClient) -> wl_keyboard::WlKeyboard {
        let k = c
            .events
            .seat
            .as_ref()
            .unwrap()
            .get_keyboard(&c.queue.handle(), ());
        c.events.keyboards.insert(k.clone(), Keys::default());
        k
    }

    fn keys<'a>(c: &'a TestClient, k: &wl_keyboard::WlKeyboard) -> &'a Keys {
        let log = &c.events.keyboards[k];
        assert!(!log.pending_mods);
        log
    }

    fn input(s: &mut NestedCompositor, edges: &[(u32, KeyState)]) {
        for &(code, state) in edges {
            s.handle_keyboard_edge(code.into(), state, || 42);
        }
    }

    fn attach_configured(c: &TestClient, surface: &wl_surface::WlSurface) {
        let &(w, h) = c.events.sizes.last().unwrap();
        surface.attach(Some(&c.shm_buffer(w, h)), 0, 0);
        surface.commit();
    }

    include!("host_blur.rs");

    #[test]
    fn unmap_withdraws_focus_until_buffer_and_preserves_held_keys() {
        let (mut d, mut s) = server();
        let mut a = TestClient::connect(&mut d, &mut s);
        let k = bind(&mut a);
        let root = a.frame_window(&mut d, &mut s);
        assert_eq!(keys(&a, &k).target.as_ref(), Some(&root.0));
        attach_configured(&a, &root.0);
        a.sync_frames(&mut d, &mut s);
        let focus = s.core.compositor.focus;
        let kb = s.seat.get_keyboard().unwrap();
        input(&mut s, &[(X, D)]);
        root.0.attach(None, 0, 0);
        root.0.commit();
        a.sync_frames(&mut d, &mut s);
        assert!(kb.current_focus().is_none() && keys(&a, &k).target.is_none());
        assert!(kb.pressed_keys().contains(&X.into()));
        assert_eq!(s.core.compositor.focus, focus);

        // 无焦时放完旧键，新按住的键只通过重映后的 enter 同步。
        input(&mut s, &[(X, U), (X, D), (X, D)]);
        root.0.commit();
        a.sync_frames(&mut d, &mut s);
        a.sync_frames(&mut d, &mut s);
        s.sync_layout_and_configure();
        a.sync_frames(&mut d, &mut s);
        assert!(kb.current_focus().is_none() && keys(&a, &k).target.is_none());
        assert_eq!(a.events.key_edges, [(45, Down)]);
        attach_configured(&a, &root.0);
        a.sync_frames(&mut d, &mut s);
        assert_eq!(keys(&a, &k).target.as_ref(), Some(&root.0));
        assert_eq!(keys(&a, &k).held, HashSet::from([45]));
        input(&mut s, &[(X, U)]);
        a.sync_frames(&mut d, &mut s);
        assert_eq!(a.events.key_edges, [(45, Down), (45, Up)]);
    }

    #[test]
    fn unmap_does_not_select_another_client_or_steal_focus_on_remap() {
        let (mut d, mut s) = server();
        alt(&mut s, XKB_KEY_S);
        let mut b = TestClient::connect(&mut d, &mut s);
        let mut a = TestClient::connect(&mut d, &mut s);
        let kb = bind(&mut b);
        let ka = bind(&mut a);
        let other = b.frame_window(&mut d, &mut s);
        let root = a.frame_window(&mut d, &mut s);
        b.sync_frames(&mut d, &mut s);
        attach_configured(&b, &other.0);
        b.sync_frames(&mut d, &mut s);
        attach_configured(&a, &root.0);
        a.sync_frames(&mut d, &mut s);
        assert_eq!(keys(&a, &ka).target.as_ref(), Some(&root.0));
        input(&mut s, &[(X, D)]);
        root.0.attach(None, 0, 0);
        root.0.commit();
        a.sync_frames(&mut d, &mut s);
        b.sync_frames(&mut d, &mut s);
        assert!(keys(&a, &ka).target.is_none() && keys(&b, &kb).target.is_none());

        // 左槽 B 只在主动切换时继承 X 与左 Alt，数字由合成器消费。
        input(&mut s, &[(XKB_KEY_ALT_L, D), (XKB_KEY_1, D)]);
        b.sync_frames(&mut d, &mut s);
        assert_eq!(keys(&b, &kb).target.as_ref(), Some(&other.0));
        assert_eq!(keys(&b, &kb).held, HashSet::from([45, 56]));
        let entered = b.events.enter_serial.unwrap();
        root.0.commit();
        a.sync_frames(&mut d, &mut s);
        a.sync_frames(&mut d, &mut s);
        attach_configured(&a, &root.0);
        a.sync_frames(&mut d, &mut s);
        input(&mut s, &[(XKB_KEY_1, U), (X, U), (XKB_KEY_ALT_L, U)]);
        b.sync_frames(&mut d, &mut s);
        a.sync_frames(&mut d, &mut s);
        assert_eq!(b.events.enter_serial, Some(entered));
        assert_eq!(b.events.key_edges, [(45, Up), (56, Up)]);
        assert!(keys(&a, &ka).target.is_none());
        assert_eq!(a.events.key_edges, [(45, Down)]);
    }

    #[test]
    fn unmap_clears_data_device_focus_until_reentry() {
        use smithay::wayland::selection::data_device::set_data_device_selection;
        let (mut d, mut s) = server();
        alt(&mut s, XKB_KEY_S);
        let mut b = TestClient::connect(&mut d, &mut s);
        let _other_device = b.bind_data_device();
        let other = b.frame_window(&mut d, &mut s);
        attach_configured(&b, &other.0);
        b.sync_frames(&mut d, &mut s);
        let mut a = TestClient::connect(&mut d, &mut s);
        let _device = a.bind_data_device();
        let root = a.frame_window(&mut d, &mut s);
        attach_configured(&a, &root.0);
        a.sync_frames(&mut d, &mut s);
        set_data_device_selection(&s.display_handle, &s.seat, vec![MIME.into()], ());
        a.sync_frames(&mut d, &mut s);
        b.sync_frames(&mut d, &mut s);
        assert!(b.events.selection.is_none());
        a.events.selection.take().unwrap().destroy();
        root.0.attach(None, 0, 0);
        root.0.commit();
        a.sync_frames(&mut d, &mut s);
        // leave 不保证发 selection(nil)，用新 offer 检查旧目标是否仍在收件。
        set_data_device_selection(&s.display_handle, &s.seat, vec!["text/plain".into()], ());
        root.0.commit();
        a.sync_frames(&mut d, &mut s);
        a.sync_frames(&mut d, &mut s);
        b.sync_frames(&mut d, &mut s);
        assert!(a.events.selection.is_none() && b.events.selection.is_none());
        attach_configured(&a, &root.0);
        a.sync_frames(&mut d, &mut s);
        b.sync_frames(&mut d, &mut s);
        assert!(a.events.selection.is_some() && b.events.selection.is_none());
    }

    #[test]
    fn unmap_with_popup_withdraws_both_grabs_before_host_blur() {
        for grab in [true, false] {
            let (mut d, mut s) = server();
            let mut a = TestClient::connect(&mut d, &mut s);
            let k = bind(&mut a);
            let root = a.frame_window(&mut d, &mut s);
            attach_configured(&a, &root.0);
            a.sync_frames(&mut d, &mut s);
            input(&mut s, &[(X, D)]);
            a.sync_frames(&mut d, &mut s);
            let q = a.queue.handle();
            let pos = a.events.shell.as_ref().unwrap().create_positioner(&q, ());
            pos.set_size(1, 1);
            pos.set_anchor_rect(0, 0, 1, 1);
            let (w, shell) = a.xdg_surface();
            let popup = shell.get_popup(Some(&root.1), &pos, &q, ());
            if grab {
                popup.grab(a.events.seat.as_ref().unwrap(), keys(&a, &k).serial);
            }
            w.commit();
            a.sync_frames(&mut d, &mut s);
            w.attach(Some(&a.test_pixel()), 0, 0);
            w.commit();
            a.sync_frames(&mut d, &mut s);
            let kb = s.seat.get_keyboard().unwrap();
            let ptr = s.seat.get_pointer().unwrap();
            assert_eq!(kb.is_grabbed(), grab);
            assert_eq!(ptr.is_grabbed(), grab);
            assert_eq!(
                keys(&a, &k).target.as_ref(),
                Some(if grab { &w } else { &root.0 })
            );
            root.0.attach(None, 0, 0);
            root.0.commit();
            a.sync_frames(&mut d, &mut s);
            assert!(s.popup_owner().is_none() && !kb.is_grabbed() && !ptr.is_grabbed());
            assert!(kb.current_focus().is_none() && keys(&a, &k).target.is_none());
            assert!(kb.pressed_keys().contains(&X.into()));
            s.clear_host_focus();
            s.restore_host_focus();
            input(&mut s, &[(X, U), (X, D), (X, U)]);
            a.sync_frames(&mut d, &mut s);
            assert!(keys(&a, &k).target.is_none() && kb.pressed_keys().is_empty());
            assert_eq!(a.events.key_edges, [(45, Down)]);
            popup.destroy();
        }
    }

    #[test]
    fn consumed_or_external_press_cannot_release_after_blur() {
        for alt in [XKB_KEY_ALT_L, XKB_KEY_ALT_R] {
            let (mut d, mut s) = server();
            let mut c = TestClient::connect(&mut d, &mut s);
            let k = bind(&mut c);
            let root = c.frame_window(&mut d, &mut s);
            input(&mut s, &[(alt, D), (XKB_KEY_SLASH, D), (alt, U)]);
            c.sync_frames(&mut d, &mut s);
            assert!(s.help_visible && s.consumed_shortcuts.contains(&XKB_KEY_SLASH));
            s.clear_host_focus();
            c.sync_frames(&mut d, &mut s);
            assert!(keys(&c, &k).target.is_none());
            s.restore_host_focus();
            c.sync_frames(&mut d, &mut s);
            assert_eq!(keys(&c, &k).target.as_ref(), Some(&root.0));
            assert!(keys(&c, &k).held.is_empty());
            input(
                &mut s,
                &[
                    (XKB_KEY_SLASH, U),
                    (X, U),
                    (XKB_KEY_SLASH, D),
                    (XKB_KEY_SLASH, U),
                ],
            );
            c.sync_frames(&mut d, &mut s);
            assert_eq!(
                c.events.key_edges,
                [(alt - 8, Down), (alt - 8, Up), (53, Down), (53, Up)]
            );
        }
    }

    #[test]
    fn missing_release_clears_seat_without_replaying_keys_or_resetting_locks() {
        let (mut d, mut s) = server();
        let mut c = TestClient::connect(&mut d, &mut s);
        let k = bind(&mut c);
        let root = c.frame_window(&mut d, &mut s);
        let kb = s.seat.get_keyboard().unwrap();
        // CapsLock 完成一次切换，后续失焦仅配平仍按住的普通键与修饰键。
        input(&mut s, &[(66, D), (66, U)]);
        c.sync_frames(&mut d, &mut s);
        let locked = keys(&c, &k).mods;
        assert_ne!(locked[2], 0);
        for modifier in [
            XKB_KEY_ALT_L,
            XKB_KEY_ALT_R,
            XKB_KEY_CTRL_L,
            XKB_KEY_CTRL_R,
            XKB_KEY_SHIFT_L,
            XKB_KEY_SHIFT_R,
            XKB_KEY_SUPER_L,
            XKB_KEY_SUPER_R,
        ] {
            input(&mut s, &[(modifier, D), (X, D)]);
            c.sync_frames(&mut d, &mut s);
            assert_eq!(keys(&c, &k).held, HashSet::from([modifier - 8, 45]));
            let count = c.events.key_edges.len();
            s.clear_host_focus();
            assert!(kb.current_focus().is_none() && !kb.is_grabbed());
            assert!(kb.pressed_keys().is_empty());
            s.clear_host_focus();
            s.restore_host_focus();
            c.sync_frames(&mut d, &mut s);
            let log = keys(&c, &k);
            assert_eq!(log.target.as_ref(), Some(&root.0));
            assert!(log.held.is_empty());
            assert_eq!(log.mods, locked);
            assert_eq!(c.events.key_edges.len(), count);
            input(&mut s, &[(modifier, U), (X, D)]);
            s.restore_host_focus();
            input(&mut s, &[(X, U), (X, U)]);
            c.sync_frames(&mut d, &mut s);
            assert_eq!(&c.events.key_edges[count..], &[(45, Down), (45, Up)]);
        }
    }

    #[test]
    fn unfocused_edges_do_not_rearm_shortcuts_or_seat() {
        let (_d, mut s) = server();
        s.clear_host_focus();
        input(&mut s, &[(XKB_KEY_ALT_L, D), (XKB_KEY_SLASH, D), (X, D)]);
        assert!(!s.help_visible && !s.modifiers.alt() && s.consumed_shortcuts.is_empty());
        let kb = s.seat.get_keyboard().unwrap();
        assert!(kb.pressed_keys().is_empty());
        s.restore_host_focus();
        // 宿主已聚焦但无客户时，仍须接纳并配平按键。
        input(&mut s, &[(X, D)]);
        assert!(kb.pressed_keys().contains(&X.into()));
        input(&mut s, &[(X, U)]);
        assert!(kb.pressed_keys().is_empty());
    }

    #[test]
    fn repeat_cannot_turn_a_forwarded_key_into_a_shortcut() {
        let (mut d, mut s) = server();
        let mut c = TestClient::connect(&mut d, &mut s);
        let k = bind(&mut c);
        let _root = c.frame_window(&mut d, &mut s);
        let slash = XKB_KEY_SLASH;
        input(
            &mut s,
            &[(slash, D), (XKB_KEY_ALT_L, D), (slash, D), (slash, U)],
        );
        assert!(!s.help_visible);
        input(
            &mut s,
            &[(slash, D), (slash, D), (slash, U), (XKB_KEY_ALT_L, U)],
        );
        c.sync_frames(&mut d, &mut s);
        assert!(s.help_visible && keys(&c, &k).held.is_empty());
        assert_eq!(
            c.events.key_edges,
            [(53, Down), (56, Down), (53, Up), (56, Up)]
        );
    }

    #[test]
    fn layout_and_slot_shortcuts_balance_repeats_and_empty_slots() {
        use LayoutMode::{Fullscreen, Grid, Split};

        // 仅第一格有窗口。空槽、同槽和重复设定布局也要消费快捷键并同步一次。
        let (mut d, mut s) = server();
        let mut c = TestClient::connect(&mut d, &mut s);
        let k = bind(&mut c);
        let root = c.frame_window(&mut d, &mut s);
        let id = s.core.compositor.focus.window.unwrap();
        for (key, expected) in [
            (XKB_KEY_F, Fullscreen),
            (XKB_KEY_SPACE, Split),
            (XKB_KEY_SPACE, Grid),
            (XKB_KEY_SPACE, Fullscreen),
            (XKB_KEY_L, Split),
            (XKB_KEY_L, Grid),
            (XKB_KEY_L, Fullscreen),
            (XKB_KEY_S, Split),
            (XKB_KEY_S, Split),
            (XKB_KEY_G, Grid),
            (XKB_KEY_G, Grid),
            (XKB_KEY_1, Grid),
            (XKB_KEY_2, Grid),
            (XKB_KEY_3, Grid),
            (XKB_KEY_4, Grid),
        ] {
            s.needs_redraw = false;
            input(&mut s, &[(XKB_KEY_ALT_L, D), (key, D)]);
            assert!(s.needs_redraw);
            assert_eq!(s.consumed_shortcuts, HashSet::from([key]));

            // 重复按下不能再切布局。先松 Alt 再松快捷键也不能漏放给客户端。
            s.needs_redraw = false;
            input(&mut s, &[(key, D), (XKB_KEY_ALT_L, U), (key, U)]);
            assert!(!s.needs_redraw && s.consumed_shortcuts.is_empty());
            let core = &s.core.compositor;
            assert_eq!(core.current_workspace().unwrap().layout, expected);
            assert_eq!((core.focus.slot, core.focus.window), (0, Some(id)));
            c.sync_frames(&mut d, &mut s);
            assert_eq!(keys(&c, &k).target.as_ref(), Some(&root.0));
            assert!(keys(&c, &k).held.is_empty());
            assert_eq!(c.events.key_edges, [(56, Down), (56, Up)]);
            c.events.key_edges.clear();
        }
    }

    // 移窗成功与否都归合成器消费。用重绘标志区分首次同步和被过滤的重复按下。
    fn move_with_repeated_digit(s: &mut NestedCompositor, digit: u32) {
        input(s, &[(XKB_KEY_ALT_L, D), (XKB_KEY_SHIFT_L, D)]);
        s.needs_redraw = false;
        input(s, &[(digit, D)]);
        assert!(s.needs_redraw);
        assert_eq!(s.consumed_shortcuts, HashSet::from([digit]));

        s.needs_redraw = false;
        input(s, &[(digit, D), (XKB_KEY_SHIFT_L, U), (XKB_KEY_ALT_L, U)]);
        assert!(!s.needs_redraw);
        assert!(s.consumed_shortcuts.contains(&digit));
        input(s, &[(digit, U)]);
        assert!(s.consumed_shortcuts.is_empty());
        assert!(!s.needs_redraw);
    }

    #[test]
    fn slot_move_shortcuts_keep_digit_edges_and_move_once() {
        use crate::core::workspace::SlotContent;

        // 同一窗口走遍四格。数字按放不能送到客户端，修饰键及随后普通键必须配平。
        let (mut d, mut s) = server();
        alt(&mut s, XKB_KEY_G);
        let mut a = TestClient::connect(&mut d, &mut s);
        let ka = bind(&mut a);
        let wa = a.frame_window(&mut d, &mut s);
        let id = s.core.compositor.focus.window.unwrap();
        let workspace = s.core.compositor.current_workspace;
        for (digit, source, target) in [
            (XKB_KEY_2, 0, 1),
            (XKB_KEY_3, 1, 2),
            (XKB_KEY_4, 2, 3),
            (XKB_KEY_1, 3, 0),
        ] {
            move_with_repeated_digit(&mut s, digit);
            let c = &s.core.compositor;
            assert_eq!(c.current_workspace, workspace);
            assert_eq!((c.focus.slot, c.focus.window), (target, Some(id)));
            let ws = c.current_workspace().unwrap();
            assert_eq!(ws.slot_window(source), None);
            assert_eq!(ws.slot_window(target), Some(id));
            input(&mut s, &[(X, D), (X, U)]);
            a.sync_frames(&mut d, &mut s);
            assert_eq!(keys(&a, &ka).target.as_ref(), Some(&wa.0));
            assert!(keys(&a, &ka).held.is_empty());
            assert_eq!(
                a.events.key_edges,
                [
                    (56, Down),
                    (42, Down),
                    (42, Up),
                    (56, Up),
                    (45, Down),
                    (45, Up)
                ]
            );
            a.events.key_edges.clear();
        }

        // 第二个客户端从槽 1 叠入槽 0，原窗口保留在栈底，按键接收者仍是移入的窗口。
        let mut b = TestClient::connect(&mut d, &mut s);
        let kb = bind(&mut b);
        let wb = b.frame_window(&mut d, &mut s);
        let second = s.core.compositor.focus.window.unwrap();
        assert_ne!(second, id);
        assert_eq!(s.core.compositor.focus.slot, 1);
        move_with_repeated_digit(&mut s, XKB_KEY_1);
        let ws = s.core.compositor.current_workspace().unwrap();
        let SlotContent::Stack(stack) = &ws.slots[0].content else {
            panic!("移入已有窗口的槽位应形成栈");
        };
        assert_eq!(stack.windows, [id, second]);
        assert_eq!(stack.active, 1);
        assert_eq!(ws.slot_window(1), None);
        input(&mut s, &[(X, D), (X, U)]);
        a.sync_frames(&mut d, &mut s);
        b.sync_frames(&mut d, &mut s);
        assert!(a.events.key_edges.is_empty());
        assert_eq!(keys(&b, &kb).target.as_ref(), Some(&wb.0));
        assert!(keys(&b, &kb).held.is_empty());
        assert_eq!(
            b.events.key_edges,
            [
                (56, Down),
                (42, Down),
                (42, Up),
                (56, Up),
                (45, Down),
                (45, Up)
            ]
        );
    }

    #[test]
    fn slot_move_shortcuts_consume_rejected_moves() {
        let (mut d, mut s) = server();
        // 无焦窗和同槽都会拒绝移动，仍要同步并消费完整的数字键序列。
        assert!(s.core.compositor.focus.window.is_none());
        move_with_repeated_digit(&mut s, XKB_KEY_4);
        assert!(s.core.compositor.focus.window.is_none());
        let mut c = TestClient::connect(&mut d, &mut s);
        let k = bind(&mut c);
        let w = c.frame_window(&mut d, &mut s);
        let before = s.core.compositor.focus.window.unwrap();
        assert_eq!(s.core.compositor.focus.slot, 0);
        move_with_repeated_digit(&mut s, XKB_KEY_1);
        c.sync_frames(&mut d, &mut s);
        assert_eq!(s.core.compositor.focus.window, Some(before));
        assert_eq!(s.core.compositor.focus.slot, 0);
        assert_eq!(keys(&c, &k).target.as_ref(), Some(&w.0));
        assert!(keys(&c, &k).held.is_empty());
        assert_eq!(
            c.events.key_edges,
            [(56, Down), (42, Down), (42, Up), (56, Up)]
        );
    }

    /// 四个比例键各自消费按放，重复按下不重排，端点上的新按下仍触发布局同步。
    #[test]
    fn relative_split_shortcuts_keep_physical_key_ownership() {
        let (mut d, mut s) = server();
        let mut c = TestClient::connect(&mut d, &mut s);
        let k = bind(&mut c);
        let _root = c.frame_window(&mut d, &mut s);

        for (alt, first, second, step, endpoint) in [
            (
                XKB_KEY_ALT_L,
                XKB_KEY_LEFT_BRACE,
                XKB_KEY_MINUS,
                -0.05_f32,
                0.25,
            ),
            (
                XKB_KEY_ALT_R,
                XKB_KEY_RIGHT_BRACE,
                XKB_KEY_EQUAL,
                0.05,
                0.75,
            ),
        ] {
            // 同方向的两个物理键可以同时按住，先释放 Alt 也不能向客户端转发孤立释放。
            s.core.adjust_split_ratio(0.5);
            input(&mut s, &[(alt, D), (first, D)]);
            let once = 0.5 + step;
            assert_eq!(s.current_split_ratio().to_bits(), once.to_bits());
            s.needs_redraw = false;
            input(&mut s, &[(first, D)]);
            assert!(!s.needs_redraw);
            input(&mut s, &[(second, D)]);
            assert_eq!(s.current_split_ratio().to_bits(), (once + step).to_bits());
            assert_eq!(s.consumed_shortcuts, HashSet::from([first, second]));
            input(&mut s, &[(alt, U), (first, U), (second, U)]);
            assert!(s.consumed_shortcuts.is_empty());

            s.core.adjust_split_ratio(endpoint);
            s.needs_redraw = false;
            input(&mut s, &[(alt, D), (second, D), (second, U), (alt, U)]);
            assert!(s.needs_redraw);
            assert_eq!(s.current_split_ratio(), endpoint);
            c.sync_frames(&mut d, &mut s);
            let modifier = alt - 8;
            assert_eq!(
                c.events.key_edges,
                [
                    (modifier, Down),
                    (modifier, Up),
                    (modifier, Down),
                    (modifier, Up)
                ]
            );
            c.events.key_edges.clear();
            assert!(keys(&c, &k).held.is_empty());
        }

        // 普通按键已转发后补按 Alt，重复边沿不得夺走客户端的释放。
        input(
            &mut s,
            &[
                (XKB_KEY_MINUS, D),
                (XKB_KEY_ALT_L, D),
                (XKB_KEY_MINUS, D),
                (XKB_KEY_MINUS, U),
                (XKB_KEY_ALT_L, U),
                (X, D),
                (X, U),
            ],
        );
        c.sync_frames(&mut d, &mut s);
        assert_eq!(
            c.events.key_edges,
            [
                (12, Down),
                (56, Down),
                (12, Up),
                (56, Up),
                (45, Down),
                (45, Up)
            ]
        );
        assert!(keys(&c, &k).held.is_empty());
        assert_eq!(s.current_split_ratio(), 0.75);
        s.clear_host_focus();
        input(&mut s, &[(XKB_KEY_ALT_L, D), (XKB_KEY_MINUS, D)]);
        assert_eq!(s.current_split_ratio(), 0.75);
        assert!(s.consumed_shortcuts.is_empty());
    }

    #[test]
    fn shortcut_switch_and_late_bind_inherit_only_forwarded_keys() {
        let (mut d, mut s) = server();
        alt(&mut s, XKB_KEY_G);
        let mut a = TestClient::connect(&mut d, &mut s);
        let mut b = TestClient::connect(&mut d, &mut s);
        let ka = bind(&mut a);
        let kb = bind(&mut b);
        let wa = a.frame_window(&mut d, &mut s);
        let wb = b.frame_window(&mut d, &mut s);
        // B 按住 X 和 Alt，Alt+1 改焦。A 未收到按下，但应接收两次释放。
        input(&mut s, &[(X, D), (XKB_KEY_ALT_L, D), (XKB_KEY_1, D)]);
        a.sync_frames(&mut d, &mut s);
        b.sync_frames(&mut d, &mut s);
        assert!(keys(&b, &kb).target.is_none());
        assert_eq!(b.events.key_edges, [(45, Down), (56, Down)]);
        let late = bind(&mut a);
        a.sync_frames(&mut d, &mut s);
        for k in [&ka, &late] {
            assert_eq!(keys(&a, k).target.as_ref(), Some(&wa.0));
            assert_eq!(keys(&a, k).held, HashSet::from([45, 56]));
        }
        input(&mut s, &[(XKB_KEY_1, U), (X, U), (XKB_KEY_ALT_L, U)]);
        a.sync_frames(&mut d, &mut s);
        assert_eq!(a.events.key_edges, [(45, Up), (45, Up), (56, Up), (56, Up)]);
        input(&mut s, &[(XKB_KEY_ALT_L, D), (XKB_KEY_2, D)]);
        b.sync_frames(&mut d, &mut s);
        assert_eq!(keys(&b, &kb).target.as_ref(), Some(&wb.0));
        assert_eq!(keys(&b, &kb).held, HashSet::from([56]));
        s.clear_host_focus();
        s.restore_host_focus();
        input(&mut s, &[(XKB_KEY_2, U), (XKB_KEY_ALT_L, U)]);
        b.sync_frames(&mut d, &mut s);
        assert!(keys(&b, &kb).held.is_empty());
        assert_eq!(b.events.key_edges, [(45, Down), (56, Down)]);
    }

    #[test]
    fn popup_releases_grabs_before_seat_cleanup() {
        let (mut d, mut s) = server();
        let mut c = TestClient::connect(&mut d, &mut s);
        let k = bind(&mut c);
        let root = c.frame_window(&mut d, &mut s);
        input(&mut s, &[(X, D)]);
        c.sync_frames(&mut d, &mut s);
        let q = c.queue.handle();
        let pos = c.events.shell.as_ref().unwrap().create_positioner(&q, ());
        pos.set_size(64, 24);
        pos.set_anchor_rect(4, 4, 20, 12);
        let (surface, shell) = c.xdg_surface();
        let popup = shell.get_popup(Some(&root.1), &pos, &q, ());
        popup.grab(c.events.seat.as_ref().unwrap(), keys(&c, &k).serial);
        surface.commit();
        c.sync_frames(&mut d, &mut s);
        let kb = s.seat.get_keyboard().unwrap();
        let pointer = s.seat.get_pointer().unwrap();
        assert!(kb.is_grabbed() && pointer.is_grabbed());
        assert_eq!(keys(&c, &k).target.as_ref(), Some(&surface));
        assert_eq!(keys(&c, &k).held, HashSet::from([45]));
        s.clear_host_focus();
        assert!(!kb.is_grabbed() && kb.current_focus().is_none());
        assert!(!pointer.is_grabbed() && pointer.current_focus().is_none());
        s.restore_host_focus();
        c.sync_frames(&mut d, &mut s);
        assert_eq!(keys(&c, &k).target.as_ref(), Some(&root.0));
        assert!(keys(&c, &k).held.is_empty());
        assert_eq!(c.events.key_edges, [(45, Down)]);
    }
}

/// 逐条独立连接收取真实 wl_keyboard、xdg_toplevel 事件。按键从 Seat 送入，
/// 只证明协议分发，宿主的物理输入和实际高亮另做图形验收。
fn assert_key_target(
    display: &mut Display<NestedCompositor>,
    state: &mut NestedCompositor,
    clients: &mut [TestClient],
    expected: Option<usize>,
) {
    send_test_x_edge(state, KeyState::Pressed);
    send_test_x_edge(state, KeyState::Released);
    let mut recipients = Vec::new();
    for (index, client) in clients.iter_mut().enumerate() {
        client.pump(display, state);
        for key in client.events.pressed.drain(..) {
            recipients.push((index, key));
        }
    }
    assert_eq!(
        recipients,
        expected.map(|i| (i, 45)).into_iter().collect::<Vec<_>>(),
        "x 应只送到当前可见的焦点客户端"
    );
    for (index, client) in clients.iter().enumerate() {
        assert_eq!(
            client.events.enter_serial.is_some(),
            expected == Some(index)
        );
        // 已销毁的 toplevel 不再收到用于撤销 Activated 的 configure。
        if state
            .windows
            .values()
            .any(|w| w._client_id.as_ref() == Some(&client.server_id))
        {
            assert_eq!(client.events.activated, expected == Some(index));
        }
    }
}

#[test]
fn split_focus_routes_keys_only_to_visible_clients() {
    // 准备四个独立客户端，按入场顺序各占一格，保留角色句柄测试主动关闭。
    let (mut display, mut state) = server();
    alt(&mut state, XKB_KEY_G);
    let mut clients = Vec::new();
    let mut windows = Vec::new();
    for _ in 0..4 {
        let mut client = TestClient::connect(&mut display, &mut state);
        client
            .events
            .seat
            .as_ref()
            .unwrap()
            .get_keyboard(&client.queue.handle(), ());
        windows.push(client.open_window());
        client.pump(&mut display, &mut state);
        clients.push(client);
    }

    // 原缺陷在这里把 x 送给第 3/4 格。第 2 格切分屏时仍可见，必须保留。
    for (key, before, after) in [(XKB_KEY_3, 2, 0), (XKB_KEY_4, 3, 0), (XKB_KEY_2, 1, 1)] {
        alt(&mut state, XKB_KEY_G);
        alt(&mut state, key);
        assert_key_target(&mut display, &mut state, &mut clients, Some(before));
        alt(&mut state, XKB_KEY_S);
        assert_key_target(&mut display, &mut state, &mut clients, Some(after));
        assert_eq!(state.core.compositor.focus.slot as usize, after);
    }

    // 关掉可见窗口，留下两个隐藏客户端。焦点不可回落到隐藏格，恢复宿主焦点也一样。
    windows[1].destroy();
    clients[1].pump(&mut display, &mut state);
    assert_key_target(&mut display, &mut state, &mut clients, Some(0));
    windows[0].destroy();
    clients[0].pump(&mut display, &mut state);
    state.clear_host_focus();
    state.restore_host_focus();
    assert_key_target(&mut display, &mut state, &mut clients, None);
    assert!(state.core.compositor.focus.window.is_none());
    assert!(state.seat.get_keyboard().unwrap().current_focus().is_none());

    // 切回四宫格后按固定顺序选中第 3 格。其余角色和 socketpair 随作用域释放。
    alt(&mut state, XKB_KEY_G);
    assert_key_target(&mut display, &mut state, &mut clients, Some(2));
}

#[test]
fn split_hidden_requests_do_not_displace_the_visible_second_window() {
    // 两格均有窗口时打开第三个窗口，再显式请求一个不可见槽位。
    let (mut display, mut state) = server();
    alt(&mut state, XKB_KEY_S);
    let mut clients = Vec::new();
    for i in 0..3 {
        let mut client = TestClient::connect(&mut display, &mut state);
        client
            .events
            .seat
            .as_ref()
            .unwrap()
            .get_keyboard(&client.queue.handle(), ());
        client.open_window();
        client.pump(&mut display, &mut state);
        clients.push(client);
        assert_key_target(&mut display, &mut state, &mut clients, Some(i.min(1)));
    }
    alt(&mut state, XKB_KEY_3);
    assert_key_target(&mut display, &mut state, &mut clients, Some(1));
    // 四宫格允许显式切入第 3 格，不能把可用的导航也拦住。
    alt(&mut state, XKB_KEY_G);
    alt(&mut state, XKB_KEY_3);
    assert_key_target(&mut display, &mut state, &mut clients, Some(2));
}

// 两条独立连接。只给这组测试绑定 v5，逐连接检查真实的 wl_pointer.frame。
type PointerWindow = (
    wl_surface::WlSurface,
    xdg_surface::XdgSurface,
    xdg_toplevel::XdgToplevel,
);
fn split_pointer_pair() -> (
    Display<NestedCompositor>,
    NestedCompositor,
    [TestClient; 2],
    PointerWindow,
) {
    let (d, s, clients, [first, _]) = split_pointer_windows();
    (d, s, clients, first)
}
fn split_pointer_windows() -> (
    Display<NestedCompositor>,
    NestedCompositor,
    [TestClient; 2],
    [PointerWindow; 2],
) {
    let (mut d, mut s) = server();
    s.config.animation.enabled = false;
    alt(&mut s, XKB_KEY_G);
    let [(a, first), (b, second)] = std::array::from_fn(|_| {
        let mut c = TestClient::connect_with_frames(&mut d, &mut s, true);
        let seat = c.events.seat.as_ref().unwrap();
        seat.get_pointer(&c.queue.handle(), ());
        seat.get_keyboard(&c.queue.handle(), ());
        let (surface, shell, top) = c.frame_window(&mut d, &mut s);
        surface.attach(Some(&c.test_pixel()), 0, 0);
        surface.commit();
        c.sync_frames(&mut d, &mut s);
        (c, (surface, shell, top))
    });
    let mut clients = [a, b];
    alt(&mut s, XKB_KEY_S);
    alt(&mut s, XKB_KEY_1);
    s.handle_pointer_motion((100., 120.).into(), 1);
    for c in &mut clients {
        c.sync_frames(&mut d, &mut s);
        c.events.pointer_events.clear();
    }
    (d, s, clients, [first, second])
}
// 受控协议回归。用独立 socketpair 真实投递请求，宿主只合成输入。
// B 的 Copy 已经被接受后，任何中断都不得因 unset 把它当作用户末放。
mod pointer_drag {
    use super::*;
    use wl_data_device_manager::DndAction;

    struct Trial {
        d: Display<NestedCompositor>,
        s: NestedCompositor,
        a: TestClient,
        b: TestClient,
        origin: PointerWindow,
        dest: PointerWindow,
        device: wl_data_device::WlDataDevice,
        source: wl_data_source::WlDataSource,
        serial: u32,
    }

    fn copy_source(c: &TestClient) -> wl_data_source::WlDataSource {
        let source = c
            .events
            .manager
            .as_ref()
            .unwrap()
            .create_data_source(&c.queue.handle(), ());
        source.offer(MIME.into());
        source.set_actions(DndAction::Copy);
        source
    }

    fn menu(
        a: &mut TestClient,
        parent: &xdg_surface::XdgSurface,
        d: &mut Display<NestedCompositor>,
        s: &mut NestedCompositor,
    ) -> (wl_surface::WlSurface, Point<f64, Logical>) {
        let qh = a.queue.handle();
        let pos = a.events.shell.as_ref().unwrap().create_positioner(&qh, ());
        pos.set_size(1, 1);
        pos.set_anchor_rect(12, 13, 1, 1);
        pos.set_anchor(xdg_positioner::Anchor::TopLeft);
        pos.set_gravity(xdg_positioner::Gravity::BottomRight);
        let (popup, shell) = a.xdg_surface();
        let _role = shell.get_popup(Some(parent), &pos, &qh, ());
        popup.commit();
        a.sync_frames(d, s);
        popup.attach(Some(&a.test_pixel()), 0, 0);
        popup.commit();
        a.sync_frames(d, s);
        let at = (20.5, 21.5).into();
        assert!(s.popup_under(at).is_some());
        (popup, at)
    }
    impl Trial {
        fn start() -> Self {
            Self::from_press(false)
        }
        fn from_press(on_popup: bool) -> Self {
            let (mut d, mut s, [mut a, mut b], [origin, dest]) = split_pointer_windows();
            b.events.accept_copy = true;
            b.bind_data_device();
            b.sync_frames(&mut d, &mut s);
            let device = a.bind_data_device();
            let source = copy_source(&a);
            let from = if on_popup {
                let (popup, at) = menu(&mut a, &origin.1, &mut d, &mut s);
                s.handle_pointer_motion(at, 1);
                a.sync_frames(&mut d, &mut s);
                a.events.pointer_events.clear();
                popup
            } else {
                origin.0.clone()
            };
            s.handle_pointer_button(BTN_LEFT, ButtonState::Pressed, 2);
            a.sync_frames(&mut d, &mut s);
            let [
                wl_pointer::Event::Button { serial, .. },
                wl_pointer::Event::Frame,
            ] = a.events.pointer_events[..]
            else {
                panic!("missing drag press")
            };
            device.start_drag(Some(&source), &from, None, serial);
            a.sync_frames(&mut d, &mut s);
            assert!(s.pointer_drag.is_some());
            Self {
                d,
                s,
                a,
                b,
                origin,
                dest,
                device,
                source,
                serial,
            }
        }

        fn sync(&mut self) {
            // 先处理 A 的请求，再让 B 收 Enter 并发回接受动作，最后读 A 的协商结果。
            for client in [&mut self.a, &mut self.b] {
                client.sync_frames(&mut self.d, &mut self.s);
            }
            self.b.sync_frames(&mut self.d, &mut self.s);
            self.a.sync_frames(&mut self.d, &mut self.s);
        }

        fn accepted() -> Self {
            let mut t = Self::start();
            t.s.handle_pointer_motion((600., 120.).into(), 3);
            t.sync();
            assert_eq!(t.b.events.drag_events, ["enter"]);
            assert_eq!(t.a.events.drag_events, ["copy"]);
            t
        }

        fn release(&mut self) {
            self.s
                .handle_pointer_button(BTN_LEFT, ButtonState::Released, 5);
            self.sync();
            assert!(self.s.pointer_drag.is_none() && self.s.seat_buttons.is_empty());
            assert!(!self.s.seat.get_pointer().unwrap().is_grabbed());
        }
    }

    #[test]
    fn rejected_same_serial_keeps_original_offer_and_source() {
        let mut t = Trial::accepted();
        // 独立连接持有已有顶层角色的 icon。协议错误仅应断开该连接。
        let mut other = TestClient::connect_with_frames(&mut t.d, &mut t.s, true);
        let device = other.bind_data_device();
        let (icon, xdg) = other.xdg_surface();
        let _role = xdg.get_toplevel(&other.queue.handle(), ());
        let source = copy_source(&other);
        other.sync_frames(&mut t.d, &mut t.s);
        let target = t.s.pointer_drag.as_ref().unwrap().target.clone();
        assert!(target.is_some());
        device.start_drag(Some(&source), &icon, Some(&icon), t.serial);
        other.conn.flush().unwrap();
        t.d.dispatch_clients(&mut t.s).unwrap();
        t.s.flush_content_pointer();
        let _ = other.conn.prepare_read().unwrap().read();
        let err = other.conn.protocol_error().expect("role error");
        assert_eq!(err.code, wl_data_device::Error::Role as u32);
        assert_eq!(err.object_interface, "wl_data_device");
        t.sync();
        assert_eq!(
            t.s.pointer_drag.as_ref().expect("original drag").target,
            target
        );
        assert_eq!(t.a.events.drag_events, ["copy"]);
        t.dest.0.attach(None, 0, 0);
        t.dest.0.commit();
        t.sync();
        assert!(t.s.pointer_drag.as_ref().unwrap().target.is_none());
        t.source.destroy();
        t.sync();
        assert!(t.s.pointer_drag.is_none());
        t.release();
        assert!(!t.b.events.drag_events.contains(&"drop"));
    }

    #[test]
    fn accepted_replacement_does_not_complete_the_old_copy() {
        let mut t = Trial::accepted();
        let new = copy_source(&t.a);
        let origin =
            t.a.events
                .compositor
                .as_ref()
                .unwrap()
                .create_surface(&t.a.queue.handle(), ());
        t.device.start_drag(Some(&new), &origin, None, t.serial);
        t.sync();
        assert_eq!(t.a.events.drag_events, ["copy", "cancelled"]);
        assert_eq!(t.b.events.drag_events, ["enter", "leave"]);
        t.source.destroy();
        t.sync();
        assert!(t.s.pointer_drag.is_some());
        t.s.handle_pointer_motion((600., 120.).into(), 4);
        t.sync();
        origin.destroy();
        t.sync();
        assert!(t.s.pointer_drag.is_none());
        t.release();
        assert_eq!(
            t.a.events.drag_events,
            ["copy", "cancelled", "copy", "cancelled"]
        );
        assert_eq!(t.b.events.drag_events, ["enter", "leave", "enter", "leave"]);
    }

    #[test]
    fn destroying_target_with_a_live_role_revokes_only_the_offer() {
        let mut t = Trial::accepted();
        t.dest.0.destroy();
        t.sync();
        assert!(t.s.pointer_drag.as_ref().unwrap().target.is_none());
        t.release();
        assert_eq!(t.a.events.drag_events, ["copy", "cancelled"]);
        assert_eq!(t.b.events.drag_events, ["enter", "leave"]);
    }

    // 模拟本帧导入失效和 submit 同时失败。输入撤权不能等下一次边沿。
    #[test]
    fn failed_submission_still_withdraws_invalid_offer() {
        let mut t = Trial::accepted();
        let target =
            t.s.pointer_drag
                .as_ref()
                .unwrap()
                .target
                .as_ref()
                .unwrap()
                .0
                .clone();
        let mut batch = FrameBatch::from(FrameRecipients::new());
        batch.changes.refresh = true;
        batch.changes.invalid.push(target);
        assert!(
            t.s.complete_frame(
                batch,
                Err(smithay::backend::SwapBuffersError::AlreadySwapped)
            )
            .is_err()
        );
        t.sync();
        assert!(t.s.pointer_drag.as_ref().unwrap().target.is_none());
        assert_eq!(t.b.events.drag_events, ["enter", "leave"]);
        t.release();
        assert_eq!(t.a.events.drag_events, ["copy", "cancelled"]);
        assert_eq!(t.b.events.drag_events, ["enter", "leave"]);
    }

    #[test]
    fn unmapping_root_cancels_drag_from_popup_before_release() {
        let mut t = Trial::from_press(true);
        t.s.handle_pointer_motion((600., 120.).into(), 3);
        t.sync();
        assert_eq!(t.a.events.drag_events, ["copy"]);
        assert_eq!(t.b.events.drag_events, ["enter"]);
        t.origin.0.attach(None, 0, 0);
        t.origin.0.commit();
        t.sync();
        assert!(t.s.pointer_drag.is_none() && t.s.seat_buttons.is_empty());
        assert!(!t.s.seat.get_pointer().unwrap().is_grabbed());
        t.release();
        assert_eq!(t.a.events.drag_events, ["copy", "cancelled"]);
        assert_eq!(t.b.events.drag_events, ["enter", "leave"]);
    }
    #[test]
    fn destroyed_origin_never_refocuses_its_popup() {
        let mut t = Trial::start();
        let (_menu, at) = menu(&mut t.a, &t.origin.1, &mut t.d, &mut t.s);
        t.s.handle_pointer_motion(at, 3);
        t.origin.0.destroy();
        t.sync();
        assert!(t.s.seat.get_pointer().unwrap().current_focus().is_none());
        t.release();
        assert_eq!(t.a.events.drag_events, ["cancelled"]);
    }

    #[test]
    fn unmap_before_first_motion_has_no_offer() {
        let mut t = Trial::start();
        t.dest.0.attach(None, 0, 0);
        t.dest.0.commit();
        t.sync();
        assert!(t.s.pointer_drag.as_ref().unwrap().target.is_none());
        t.release();
        assert!(t.b.events.drag_events.is_empty());
        assert_eq!(t.a.events.drag_events, ["cancelled"]);
    }

    #[test]
    fn cancelled_before_frame_when_origin_or_data_source_dies() {
        for source_first in [false, true] {
            let mut t = Trial::accepted();
            if source_first {
                t.source.destroy();
            } else {
                t.origin.0.destroy();
            }
            t.sync();
            assert!(t.s.pointer_drag.is_none() && t.s.seat_buttons.is_empty());
            t.s.seat.get_pointer().unwrap().frame(&mut t.s);
            t.release();
            assert_eq!(t.b.events.drag_events, ["enter", "leave"]);
            if !source_first {
                assert_eq!(t.a.events.drag_events, ["copy", "cancelled"]);
            }
        }
    }

    #[test]
    fn disconnect_cancels_before_physical_release() {
        let Trial {
            mut s,
            mut d,
            mut b,
            ..
        } = Trial::accepted();
        b.sync_frames(&mut d, &mut s);
        assert!(s.pointer_drag.is_none() && s.seat_buttons.is_empty());
        s.handle_pointer_button(BTN_LEFT, ButtonState::Released, 5);
        b.sync_frames(&mut d, &mut s);
        assert_eq!(b.events.drag_events, ["enter", "leave"]);
    }

    #[test]
    fn keyboard_balance_blur_revokes_copy_before_resetting_keys() {
        let mut t = Trial::accepted();
        let kb = t.s.seat.get_keyboard().unwrap();
        t.s.handle_keyboard_edge(53u32.into(), KeyState::Pressed, || 4);
        t.sync();
        let before = t.a.events.key_edges.clone();
        assert!(
            !before.is_empty()
                && before
                    .iter()
                    .all(|e| *e == (45, wl_keyboard::KeyState::Pressed))
        );
        t.s.clear_host_focus();
        t.sync();
        assert_eq!(t.a.events.drag_events, ["copy", "cancelled"]);
        assert_eq!(t.b.events.drag_events, ["enter", "leave"]);
        let p = t.s.seat.get_pointer().unwrap();
        assert!(!p.is_grabbed() && p.current_focus().is_none());
        assert!(!kb.is_grabbed() && kb.current_focus().is_none());
        assert!(kb.pressed_keys().is_empty());
        t.s.restore_host_focus();
        t.s.handle_keyboard_edge(53u32.into(), KeyState::Released, || 5);
        t.release();
        assert_eq!(t.a.events.key_edges, before);
        assert!(t.b.events.key_edges.is_empty());
        assert_eq!(t.b.events.drag_events, ["enter", "leave"]);
    }

    #[test]
    fn drag_retarget_uses_input_clock_without_sending_pointer_motion() {
        let mut t = Trial::accepted();
        t.s.handle_pointer_motion((610., 120.).into(), 871);
        let interval = pointer_time::during_retarget(|| t.s.sync_pointer_focus());
        t.sync();
        let [871, retarget] = t.b.events.drag_motion_times[..] else {
            panic!("拖放运动顺序异常 {:?}", t.b.events.drag_motion_times)
        };
        pointer_time::assert_in_interval(retarget, interval);
        assert!(t.b.events.pointer_events.is_empty());
        assert_eq!(t.b.events.drag_events, ["enter"]);
        t.release();
        assert_eq!(t.b.events.drag_events, ["enter", "drop", "leave"]);
    }

    #[test]
    fn drag_retarget_uses_the_waiting_host_event_time() {
        let mut t = Trial::accepted();
        t.s.retarget_time = crate::host::tests::scripted(&[872, 999]);
        let mut queue = t.s.retarget_time.queue();
        queue.push(WinitEvent::Redraw);
        t.s.handle_pointer_motion((610., 120.).into(), 871);
        t.s.sync_pointer_focus();
        drop(queue);
        assert_eq!(t.s.retarget_time.millis(), 999);
        t.sync();
        assert_eq!(t.b.events.drag_motion_times, [871, 872]);
        assert!(t.b.events.pointer_events.is_empty());
        assert_eq!(t.b.events.drag_events, ["enter"]);
        t.release();
        assert_eq!(t.b.events.drag_events, ["enter", "drop", "leave"]);
    }

    #[test]
    fn hiding_drag_origin_in_fullscreen_cancels_before_late_release() {
        let mut t = Trial::accepted();
        // 让源端数据设备也记录意外投递，不清空已有协商记录。
        t.a.events.accept_copy = true;
        let pointer = t.s.seat.get_pointer().unwrap();
        let keyboard = t.s.seat.get_keyboard().unwrap();
        let pos = t.s.pointer_location;
        let ws = t.s.core.compositor.current_workspace().unwrap();
        let [a, b] = [0, 1].map(|slot| ws.slot_window(slot).unwrap());
        let [origin, dest] = [a, b].map(|id| t.s.windows[&id].toplevel.wl_surface().clone());
        assert_eq!(origin.client().unwrap().id(), t.a.server_id);
        assert_eq!(dest.client().unwrap().id(), t.b.server_id);
        let scene = |t: &Trial, layout: LayoutMode, visible: &[WindowId]| {
            assert!(t.s.host_focused);
            assert_eq!(t.s.windows.len(), 2);
            assert_eq!(t.s.pointer_location, pos);
            assert_eq!(t.s.surface_under(pos).unwrap().0, dest);
            let ws = t.s.core.compositor.current_workspace().unwrap();
            assert_eq!(ws.layout, layout);
            assert_eq!([ws.slot_window(0), ws.slot_window(1)], [Some(a), Some(b)]);
            let placed = t.s.current_placements();
            assert!(placed.iter().map(|p| p.1).eq(visible.iter().copied()));
            for (id, root) in [(a, &origin), (b, &dest)] {
                let w = t.s.pointer_window(id).unwrap();
                assert_eq!(w.toplevel.wl_surface(), root);
                assert_eq!(t.s.surface_to_window.get(&root.id()), Some(&id));
                assert!(w.remap_armed && w.pending_buffer.is_some());
            }
        };
        let dragging = |t: &Trial| {
            let serial = Serial::from(t.serial);
            assert_eq!(t.s.seat_buttons.as_slice(), &[BTN_LEFT]);
            assert_eq!(
                pointer.with_grab(|id, g| id == serial && g.is::<DnDGrab<NestedCompositor>>()),
                Some(true)
            );
            assert_eq!(pointer.grab_start_data().unwrap().focus.unwrap().0, origin);
            assert_eq!(
                t.s.pointer_drag.as_ref().unwrap().target,
                Some((dest.clone(), Some(b)))
            );
            assert_eq!(t.a.events.drag_events, ["copy"]);
            assert_eq!(t.b.events.drag_events, ["enter"]);
        };
        scene(&t, LayoutMode::Split, &[a, b]);
        dragging(&t);
        assert_eq!(t.s.core.compositor.focus.window, Some(a));
        let motions = t.b.events.drag_motion_times.len();
        alt(&mut t.s, XKB_KEY_2);
        t.sync();
        scene(&t, LayoutMode::Split, &[a, b]);
        dragging(&t);
        assert!(t.b.events.drag_motion_times.len() > motions);

        let focused = |t: &Trial| {
            assert_eq!(t.s.core.compositor.focus.slot, 1);
            assert_eq!(t.s.core.compositor.focus.window, Some(b));
            assert_eq!(keyboard.current_focus().as_ref(), Some(&dest));
            assert!(!t.a.events.activated && t.b.events.activated);
        };
        focused(&t);
        let stopped = |t: &Trial| {
            assert!(t.s.pointer_drag.is_none() && t.s.seat_buttons.is_empty());
            assert!(!pointer.is_grabbed());
        };
        let cancelled = |t: &Trial| {
            stopped(t);
            focused(t);
            assert_eq!(pointer.current_focus().as_ref(), Some(&dest));
            assert_eq!(t.a.events.drag_events, ["copy", "cancelled"]);
            assert_eq!(t.b.events.drag_events, ["enter", "leave"]);
            let buttons = [&t.a.events, &t.b.events].map(|e| {
                e.pointer_events
                    .iter()
                    .filter(|ev| matches!(ev, wl_pointer::Event::Button { .. }))
                    .count()
            });
            assert_eq!(buttons, [1, 0]);
        };

        // 不移动也不松键。布局同步返回时必须已撤抓，不能等下一次客户派发。
        alt(&mut t.s, XKB_KEY_F);
        stopped(&t);
        t.sync();
        scene(&t, LayoutMode::Fullscreen, &[b]);
        cancelled(&t);

        alt(&mut t.s, XKB_KEY_S);
        t.sync();
        scene(&t, LayoutMode::Split, &[a, b]);
        cancelled(&t);
        let counts = |t: &Trial| {
            [&t.a.events, &t.b.events].map(|e| {
                assert!(e.observe_frames && e.accept_copy);
                (e.pointer_events.len(), e.drag_motion_times.len())
            })
        };
        let before = counts(&t);
        t.release();
        scene(&t, LayoutMode::Split, &[a, b]);
        cancelled(&t);
        assert_eq!(counts(&t), before);
    }

    #[test]
    fn valid_copy_waits_for_last_release() {
        let mut t = Trial::accepted();
        t.s.handle_pointer_button(273, ButtonState::Pressed, 3);
        t.s.handle_pointer_button(273, ButtonState::Released, 4);
        t.sync();
        assert_eq!(t.b.events.drag_events, ["enter"]);
        t.release();
        assert_eq!(t.a.events.drag_events, ["copy", "performed"]);
        assert_eq!(t.b.events.drag_events, ["enter", "drop", "leave"]);
    }
}

#[test]
fn pointer_cancel_loss_drains_all_buttons_before_refocus() {
    use ButtonState::{Pressed, Released};
    use wl_pointer::Event::{Button, Enter, Frame, Leave};
    let (mut d, mut s, [mut a, mut b], _) = split_pointer_pair();
    let p = s.seat.get_pointer().unwrap();
    s.handle_pointer_button(BTN_LEFT, Pressed, 2);
    s.handle_pointer_button(273, Pressed, 3);
    s.handle_pointer_motion((600., 120.).into(), 4);
    a.sync_frames(&mut d, &mut s);
    a.events.pointer_events.clear();
    s.clear_host_focus();
    assert!(!p.is_grabbed() && p.current_focus().is_none());
    s.handle_pointer_motion((600., 120.).into(), 5);
    s.handle_pointer_button(274, Pressed, 6);
    assert!(!p.is_grabbed() && s.core.compositor.focus.slot == 0);
    a.sync_frames(&mut d, &mut s);
    b.sync_frames(&mut d, &mut s);
    assert!(matches!(
        a.events.pointer_events.as_slice(),
        [Leave { .. }, Frame]
    ));
    assert!(b.events.pointer_events.is_empty());
    s.restore_host_focus();
    b.sync_frames(&mut d, &mut s);
    assert!(matches!(
        b.events.pointer_events.as_slice(),
        [Enter { .. }, Frame]
    ));
    s.handle_pointer_button(274, Pressed, 7);
    b.sync_frames(&mut d, &mut s);
    assert!(matches!(
        b.events.pointer_events.as_slice(),
        [
            Enter { .. },
            Frame,
            Button {
                button: 274,
                time: 7,
                ..
            },
            Frame
        ]
    ));
    b.events.pointer_events.clear();
    s.handle_pointer_button(274, Pressed, 8);
    s.handle_pointer_button(BTN_LEFT, Released, 9);
    assert!(p.is_grabbed());
    // 旧右键永不回来，中键依然必须独立结束抓取。
    s.handle_pointer_button(274, Released, 10);
    assert!(!p.is_grabbed());
    b.sync_frames(&mut d, &mut s);
    assert!(matches!(
        b.events.pointer_events.as_slice(),
        [
            Button {
                button: 274,
                time: 10,
                ..
            },
            Frame
        ]
    ));
}

#[test]
fn pointer_cancel_unmap_or_role_loss_precedes_the_next_input() {
    use ButtonState::{Pressed, Released};
    use wl_pointer::Event::{Enter, Frame, Leave};
    for unmap in [true, false] {
        let (mut d, mut s, [mut a, mut b], (root, _, top)) = split_pointer_pair();
        let p = s.seat.get_pointer().unwrap();
        let id = s.core.compositor.focus.window.unwrap();
        s.handle_pointer_button(BTN_LEFT, Pressed, 2);
        if !unmap {
            s.handle_pointer_motion((600., 120.).into(), 3);
        }
        a.sync_frames(&mut d, &mut s);
        a.events.pointer_events.clear();
        if unmap {
            root.attach(None, 0, 0);
            root.commit();
        } else {
            top.destroy();
        }
        a.sync_frames(&mut d, &mut s);
        b.sync_frames(&mut d, &mut s);
        assert!(!p.is_grabbed());
        assert!(matches!(
            a.events.pointer_events.as_slice(),
            [Leave { .. }, Frame]
        ));
        if unmap {
            assert!(s.windows[&id].explicitly_unmapped);
            assert!(p.current_focus().is_none() && s.surface_under(s.pointer_location).is_none());
            root.commit();
            a.sync_frames(&mut d, &mut s);
            root.attach(Some(&a.test_pixel()), 0, 0);
            root.commit();
            a.sync_frames(&mut d, &mut s);
            assert_eq!(
                p.current_focus().as_ref(),
                Some(s.windows[&id].toplevel.wl_surface())
            );
            a.events.pointer_events.clear();
        } else {
            assert!(!s.windows.contains_key(&id));
            assert!(matches!(
                b.events.pointer_events.as_slice(),
                [Enter { .. }, Frame]
            ));
            b.events.pointer_events.clear();
        }
        s.handle_pointer_button(BTN_LEFT, Released, 4);
        a.sync_frames(&mut d, &mut s);
        b.sync_frames(&mut d, &mut s);
        assert!(b.events.pointer_events.is_empty());
        assert!(
            !a.events
                .pointer_events
                .iter()
                .any(|e| matches!(e, wl_pointer::Event::Button { .. }))
        );
    }
}

#[test]
fn pointer_cancel_hidden_or_disconnected_owner_needs_no_late_release() {
    use ButtonState::{Pressed, Released};
    use wl_pointer::Event::{Button, Frame};
    for disconnect in [true, false] {
        let (mut d, mut s, [a, mut b], window) = split_pointer_pair();
        let p = s.seat.get_pointer().unwrap();
        s.handle_pointer_button(BTN_LEFT, Pressed, 2);
        s.handle_pointer_motion((600., 120.).into(), 3);
        if disconnect {
            drop((window, a));
            b.sync_frames(&mut d, &mut s);
            s.prune_disconnected_windows();
            assert_eq!(s.windows.len(), 1);
        } else {
            alt(&mut s, XKB_KEY_2);
            assert!(p.is_grabbed());
            alt(&mut s, XKB_KEY_F);
            assert_eq!(s.windows.len(), 2);
        }
        assert!(!p.is_grabbed());
        assert_eq!(
            p.current_focus().unwrap().client().unwrap().id(),
            b.server_id
        );
        b.sync_frames(&mut d, &mut s);
        b.events.pointer_events.clear();
        s.handle_pointer_button(273, Pressed, 4);
        s.handle_pointer_button(273, Released, 5);
        assert!(!p.is_grabbed());
        s.handle_pointer_button(BTN_LEFT, Released, 6);
        b.sync_frames(&mut d, &mut s);
        assert!(matches!(
            b.events.pointer_events.as_slice(),
            [
                Button {
                    button: 273,
                    time: 4,
                    ..
                },
                Frame,
                Button {
                    button: 273,
                    time: 5,
                    ..
                },
                Frame
            ]
        ));
    }
}

#[test]
fn pointer_cancel_empty_start_and_divider_never_lend_releases() {
    use ButtonState::{Pressed, Released};
    use wl_pointer::Event::{Enter, Frame};
    let (mut d, mut s, [_a, mut b], _) = split_pointer_pair();
    s.handle_pointer_motion((1., 120.).into(), 2);
    s.handle_pointer_button(273, Pressed, 3);
    s.handle_pointer_motion((600., 120.).into(), 4);
    s.handle_pointer_button(BTN_LEFT, Pressed, 5);
    s.handle_pointer_button(273, Released, 6);
    s.handle_pointer_button(BTN_LEFT, Released, 7);
    assert_eq!(s.core.compositor.focus.slot, 0);
    b.sync_frames(&mut d, &mut s);
    assert!(matches!(
        b.events.pointer_events.as_slice(),
        [Enter { .. }, Frame]
    ));
    s.handle_pointer_motion((400., 120.).into(), 8);
    s.handle_pointer_button(BTN_LEFT, Pressed, 9);
    assert!(s.dragging_divider);
    s.clear_host_focus();
    s.restore_host_focus();
    s.handle_pointer_motion((600., 120.).into(), 10);
    b.sync_frames(&mut d, &mut s);
    b.events.pointer_events.clear();
    s.handle_pointer_button(BTN_LEFT, Released, 11);
    b.sync_frames(&mut d, &mut s);
    assert!(b.events.pointer_events.is_empty());
}

#[test]
fn pointer_cancel_menu_switch_balances_only_the_previous_owner() {
    use ButtonState::{Pressed, Released};
    use wl_pointer::Event::{Button, Enter, Frame};
    let (mut d, mut s, [mut a, mut b], (_, parent, _)) = split_pointer_pair();
    let p = s.seat.get_pointer().unwrap();
    s.handle_pointer_button(273, Pressed, 2);
    a.sync_frames(&mut d, &mut s);
    let [
        Button {
            serial,
            button: 273,
            ..
        },
        Frame,
    ] = a.events.pointer_events[..]
    else {
        panic!("missing press")
    };
    let q = a.queue.handle();
    let pos = a.events.shell.as_ref().unwrap().create_positioner(&q, ());
    pos.set_size(64, 24);
    pos.set_anchor_rect(4, 4, 20, 12);
    let (surface, shell) = a.xdg_surface();
    let popup = shell.get_popup(Some(&parent), &pos, &q, ());
    popup.grab(a.events.seat.as_ref().unwrap(), serial);
    surface.commit();
    a.sync_frames(&mut d, &mut s);
    assert!(s.popup_owner().is_some() && p.has_grab(serial.into()));
    s.handle_pointer_motion((600., 120.).into(), 3);
    s.handle_pointer_button(BTN_LEFT, Pressed, 4);
    s.handle_pointer_button(BTN_LEFT, Released, 5);
    assert!(!p.is_grabbed() && s.popup_owner().is_none());
    s.handle_pointer_button(273, Released, 6);
    a.sync_frames(&mut d, &mut s);
    b.sync_frames(&mut d, &mut s);
    assert_eq!(a.events.popup_done, 1);
    assert_eq!(s.core.compositor.focus.slot, 1);
    let events = &b.events.pointer_events;
    assert!(
        matches!(
            events.as_slice(),
            [
                Enter { .. },
                Frame,
                Button {
                    button: BTN_LEFT,
                    time: 4,
                    ..
                },
                Frame,
                Button {
                    button: BTN_LEFT,
                    time: 5,
                    ..
                },
                Frame
            ]
        ),
        "{events:?}"
    );
}

// 以右键原号抓菜单。返回角色，便于单独销毁它而保留根面和连接。
fn grab_on_right_press(
    d: &mut Display<NestedCompositor>,
    s: &mut NestedCompositor,
    a: &mut TestClient,
    parent: &xdg_surface::XdgSurface,
) -> xdg_popup::XdgPopup {
    use wl_pointer::Event::{Button, Frame};

    s.handle_pointer_motion((100., 120.).into(), 1);
    a.sync_frames(d, s);
    a.events.pointer_events.clear();
    s.handle_pointer_button(273, ButtonState::Pressed, 2);
    a.sync_frames(d, s);
    let [
        Button {
            serial,
            button: 273,
            ..
        },
        Frame,
    ] = a.events.pointer_events[..]
    else {
        panic!("missing menu press")
    };
    let q = a.queue.handle();
    let pos = a.events.shell.as_ref().unwrap().create_positioner(&q, ());
    pos.set_size(64, 24);
    pos.set_anchor_rect(4, 4, 20, 12);
    let (surface, shell) = a.xdg_surface();
    let popup = shell.get_popup(Some(parent), &pos, &q, ());
    popup.grab(a.events.seat.as_ref().unwrap(), serial);
    surface.commit();
    a.sync_frames(d, s);
    let p = s.seat.get_pointer().unwrap();
    assert!(s.owns_popup_pointer(&p) && p.has_grab(serial.into()));
    assert!(s.seat.get_keyboard().unwrap().has_grab(serial.into()));
    a.events.pointer_events.clear();
    popup
}

// 保留未销毁的菜单角色，将同一轮内的后续宿主输入和显式 prune 分开控制。
fn menu_over_gap(
    d: &mut Display<NestedCompositor>,
    s: &mut NestedCompositor,
    a: &mut TestClient,
    parent: &xdg_surface::XdgSurface,
) {
    use wl_pointer::Event::{Frame, Leave};
    let _popup = grab_on_right_press(d, s, a, parent);
    s.handle_pointer_motion((1., 120.).into(), 3);
    a.sync_frames(d, s);
    assert!(matches!(
        a.events.pointer_events.as_slice(),
        [Leave { .. }, Frame]
    ));
    a.events.pointer_events.clear();
}

/// 左按只看当次活动区。末区 ID 不等于下标，首区仍保持默认比例。
#[test]
fn divider_press_uses_the_current_split_and_half_open_band() {
    use ButtonState::{Pressed, Released};
    for (id, layout, x, y, hit) in [
        (17, LayoutMode::Split, 292., 120., false),
        (17, LayoutMode::Split, 293., 0., true),
        (17, LayoutMode::Split, 306., 599., true),
        (17, LayoutMode::Split, 307., 120., false),
        (17, LayoutMode::Split, 300., 600., false),
        (17, LayoutMode::Grid, 300., 120., false),
        (99, LayoutMode::Split, 400., 120., false),
    ] {
        let (_display, mut s) = server();
        let last = s.core.compositor.workspaces.last_mut().unwrap();
        last.id = 17;
        last.layout = layout;
        last.set_split_ratio(0.375);
        s.core.compositor.current_workspace = id;
        s.handle_pointer_motion((x, y).into(), 1);
        s.handle_pointer_button(BTN_LEFT, Pressed, 2);
        assert_eq!(s.dragging_divider, hit, "id={id} {layout:?} ({x},{y})");
        assert_eq!(s.divider_drag_button, hit.then_some(BTN_LEFT));
        assert_eq!(s.seat_buttons.is_empty(), hit);
        s.handle_pointer_button(BTN_LEFT, Released, 3);
        assert!(!s.dragging_divider && s.divider_drag_button.is_none());
        assert!(s.seat_buttons.is_empty() && s.click_start().is_none());
    }
}

/// 从 0.375 双向取相邻的 67108 和 67109 个 2^-25。判断依据是坐标换算后的真实位值。
#[test]
fn divider_drag_threshold_controls_redraw_and_both_configures() {
    use crate::core::pointer_geometry::ratio_from_drag_x;
    use ButtonState::{Pressed, Released};
    for (bits, changed, widths) in [
        (0x3ebe_f9db, true, [282, 486]),
        (0x3ebe_f9dc, false, [284, 484]),
        (0x3ec1_0624, false, [284, 484]),
        (0x3ec1_0625, true, [285, 483]),
    ] {
        let (mut d, mut s, mut clients, _) = split_pointer_pair();
        s.core.adjust_split_ratio(0.375);
        s.sync_layout_and_configure();
        s.handle_pointer_motion((300., 120.).into(), 2);
        let before = clients.each_mut().map(|c| {
            c.sync_frames(&mut d, &mut s);
            c.events.pointer_events.clear();
            c.events.configures
        });
        s.handle_pointer_button(BTN_LEFT, Pressed, 3);
        assert!(s.dragging_divider && s.seat_buttons.is_empty());
        let x = 800. * f64::from(f32::from_bits(bits));
        assert_eq!(ratio_from_drag_x(x, s.output_size).to_bits(), bits);
        s.needs_redraw = false;
        s.handle_pointer_motion((x, 120.).into(), 4);
        assert_eq!(s.needs_redraw, changed, "{bits:x}");
        assert_eq!(
            s.current_split_ratio().to_bits(),
            if changed { bits } else { 0x3ec0_0000 }
        );
        s.handle_pointer_button(BTN_LEFT, Released, 5);
        assert!(!s.dragging_divider && s.divider_drag_button.is_none());
        for (i, client) in clients.iter_mut().enumerate() {
            client.sync_frames(&mut d, &mut s);
            assert_eq!(client.events.configures, before[i] + usize::from(changed));
            assert_eq!(client.events.sizes.last(), Some(&(widths[i], 584)));
            assert!(client.events.pointer_events.is_empty());
        }
    }
}

/// 真实左按后切走工作区及布局，后续运动仍更新当次工作区。缺区越阈也须同步可见焦点。
#[test]
fn divider_drag_rechecks_workspace_without_a_second_layout_gate() {
    use ButtonState::{Pressed, Released};
    let (_display, mut s) = server();
    alt(&mut s, XKB_KEY_S);
    s.handle_pointer_motion((400., 120.).into(), 1);
    s.handle_pointer_button(BTN_LEFT, Pressed, 2);
    assert!(s.dragging_divider);
    s.core.compositor.workspaces[2].id = 17;
    s.core.switch_workspace(17);
    alt(&mut s, XKB_KEY_G);
    for (x, expected) in [
        (-1., 0.25_f32),
        (f64::NAN, 0.5),
        (801., 0.75),
        (f64::INFINITY, 0.5),
        (200., 0.25),
        (f64::NEG_INFINITY, 0.5),
        (600., 0.75),
    ] {
        s.needs_redraw = false;
        s.handle_pointer_motion((x, 120.).into(), 3);
        assert!(s.dragging_divider && s.needs_redraw);
        assert_eq!(s.current_split_ratio().to_bits(), expected.to_bits());
        assert_eq!(s.core.compositor.workspaces[0].split_ratio, 0.5);
    }
    // 零宽为受控异常输入，下一次布局同步会恢复 Core 的实际输出宽度。
    s.output_size.width = 0;
    s.handle_pointer_motion((200., 120.).into(), 4);
    assert_eq!(s.output_size.width, 800);
    assert_eq!(s.current_split_ratio(), 0.5);
    assert_eq!(s.core.compositor.workspaces[2].layout, LayoutMode::Grid);
    // 未过阈不能顺便修复原始越界值。绝对设置相同有效值则必须写回。
    s.core.compositor.workspaces[2].split_ratio = 0.9;
    s.needs_redraw = false;
    s.handle_pointer_motion((600., 120.).into(), 5);
    assert!(!s.needs_redraw);
    assert_eq!(
        s.core.compositor.workspaces[2].split_ratio.to_bits(),
        0.9_f32.to_bits()
    );
    s.core.adjust_split_ratio(0.75);
    assert_eq!(s.core.compositor.workspaces[2].split_ratio, 0.75);
    s.core.reset_split_ratio();
    s.core.compositor.current_workspace = 99;
    s.needs_redraw = false;
    s.handle_pointer_motion((400., 120.).into(), 6);
    assert!(!s.needs_redraw);
    assert_eq!(s.core.compositor.focus.workspace, 17);
    s.handle_pointer_motion((420., 120.).into(), 7);
    assert!(s.needs_redraw);
    assert_eq!(s.core.compositor.focus.workspace, 99);
    assert!(
        s.core
            .compositor
            .workspaces
            .iter()
            .all(|w| w.split_ratio == 0.5)
    );
    s.handle_pointer_button(BTN_LEFT, Released, 8);
    assert!(!s.dragging_divider && s.divider_drag_button.is_none() && s.seat_buttons.is_empty());
}

#[test]
fn divider_after_ended_menu_matches_pruned_drag() {
    use ButtonState::{Pressed, Released};
    use wl_pointer::Event::{Button, Enter, Frame};
    for prune in [true, false] {
        for sync in [false, true] {
            let (mut d, mut s, mut clients, (_, parent, _)) = split_pointer_pair();
            menu_over_gap(&mut d, &mut s, &mut clients[0], &parent);
            let p = s.seat.get_pointer().unwrap();
            let k = s.seat.get_keyboard().unwrap();
            s.handle_pointer_button(BTN_LEFT, Pressed, 4);
            assert!(s.popup_owner().is_some() && !p.is_grabbed() && !k.is_grabbed());
            if prune {
                s.prune_disconnected_windows();
            }
            if sync {
                for c in &mut clients {
                    c.sync_frames(&mut d, &mut s);
                }
            }
            s.handle_pointer_button(BTN_LEFT, Released, 5);
            s.handle_pointer_motion((400., 120.).into(), 6);
            assert!(s.seat_buttons.is_empty() && !p.is_grabbed());
            assert_eq!(s.popup_owner().is_none(), prune);
            assert_eq!(s.current_split_ratio(), 0.5);
            // 原来同批这里会变成空起点 ClickGrab，分隔条没有收到新左按。
            s.handle_pointer_button(BTN_LEFT, Pressed, 7);
            assert_eq!(
                s.divider_drag_button,
                Some(BTN_LEFT),
                "prune={prune} sync={sync}"
            );
            assert!(s.popup_owner().is_none() && !p.is_grabbed() && s.seat_buttons.is_empty());
            if sync {
                s.handle_pointer_button(273, Released, 8);
                s.handle_pointer_button(BTN_LEFT, Pressed, 9);
            }
            s.handle_pointer_motion((420., 120.).into(), 10);
            assert!(s.dragging_divider && s.seat_buttons.is_empty());
            assert_eq!(s.current_split_ratio(), 0.525);
            s.handle_pointer_button(BTN_LEFT, Released, 11);
            if !sync {
                s.handle_pointer_button(273, Released, 12);
            }
            assert!(!s.dragging_divider && s.divider_drag_button.is_none());
            s.prune_disconnected_windows();
            for c in &mut clients {
                c.sync_frames(&mut d, &mut s);
                assert!(c.events.pointer_events.is_empty());
            }
            assert_eq!(clients[0].events.popup_done, 1);
            assert_eq!(clients[0].events.sizes.last(), Some(&(403, 584)));
            assert_eq!(clients[1].events.sizes.last(), Some(&(365, 584)));
            // 后续两个活端都能收新点击和键盘。旧右放不得混入。
            for (i, x) in [200., 600.].into_iter().enumerate() {
                s.handle_pointer_motion((x, 120.).into(), 13);
                s.handle_pointer_button(BTN_LEFT, Pressed, 14);
                s.handle_pointer_button(BTN_LEFT, Released, 15);
                assert_key_target(&mut d, &mut s, &mut clients, Some(i));
                assert!(matches!(
                    clients[i].events.pointer_events.as_slice(),
                    [
                        Enter { .. },
                        Frame,
                        Button {
                            button: BTN_LEFT,
                            time: 14,
                            ..
                        },
                        Frame,
                        Button {
                            button: BTN_LEFT,
                            time: 15,
                            ..
                        },
                        Frame
                    ]
                ));
            }
            assert_eq!(clients[0].events.popup_done, 1);
        }
    }
}

#[test]
fn divider_requires_host_release_even_when_motion_drains_the_seat() {
    use ButtonState::{Pressed, Released};
    for (release, button, expected) in [
        (false, BTN_LEFT, false),
        (true, 274, false),
        (true, BTN_LEFT, true),
    ] {
        let (mut d, mut s, [mut a, _b], (_, parent, _)) = split_pointer_pair();
        menu_over_gap(&mut d, &mut s, &mut a, &parent);
        s.handle_pointer_button(BTN_LEFT, Pressed, 4);
        s.handle_pointer_motion((400., 120.).into(), 5);
        assert!(s.seat_buttons.is_empty() && s.popup_owner().is_some());
        // motion 已经内部配平，两条路径只区别是否收到真实宿主左放。
        if release {
            s.handle_pointer_button(BTN_LEFT, Released, 6);
        }
        s.handle_pointer_button(button, Pressed, 7);
        assert_eq!(s.dragging_divider, expected);
        assert_eq!(s.popup_owner().is_none(), expected);
        s.handle_pointer_button(button, Released, 8);
        s.handle_pointer_button(273, Released, 9);
        s.prune_disconnected_windows();
        a.sync_frames(&mut d, &mut s);
        assert_eq!(a.events.popup_done, 1);
    }
}

#[test]
fn divider_rejects_second_release_after_an_intervening_click() {
    use ButtonState::{Pressed, Released};
    for (other, repeat) in [(273, false), (274, false), (273, true), (274, true)] {
        let (mut d, mut s, [mut a, _b], (_, parent, _)) = split_pointer_pair();
        menu_over_gap(&mut d, &mut s, &mut a, &parent);
        s.handle_pointer_button(BTN_LEFT, Pressed, 4);
        s.handle_pointer_button(273, Released, 5);
        assert!(s.seat_buttons.is_empty() && s.popup_owner().is_some());

        // 首次真实左放遇到另一把隐式抓。不得打断它，也不能再用孤立左放补领资格。
        s.handle_pointer_button(other, Pressed, 6);
        s.handle_pointer_button(BTN_LEFT, Released, 7);
        assert_eq!(s.seat_buttons.as_slice(), &[other]);
        assert_eq!(s.click_start().unwrap().button, other);
        s.handle_pointer_button(other, Released, 8);
        assert!(s.click_start().is_none() && s.seat_buttons.is_empty());
        if repeat {
            s.handle_pointer_button(BTN_LEFT, Released, 9);
        }
        s.handle_pointer_motion((400., 120.).into(), 10);
        s.handle_pointer_button(BTN_LEFT, Pressed, 11);
        assert!(!s.dragging_divider, "orphan release after {other}");
        assert!(s.popup_owner().is_some() && s.click_start().is_some());
        s.handle_pointer_button(BTN_LEFT, Released, 12);
        s.prune_disconnected_windows();
        a.sync_frames(&mut d, &mut s);
        assert_eq!(a.events.popup_done, 1);
        assert!(a.events.pointer_events.is_empty());
    }
}

#[test]
fn divider_does_not_borrow_a_menu_release() {
    use ButtonState::{Pressed, Released};
    #[derive(Debug)]
    enum Case {
        Active,
        Held,
        Miss,
        Orphan,
        Replaced,
    }
    use Case::*;
    for case in [Active, Held, Miss, Orphan, Replaced] {
        let (mut d, mut s, [mut a, mut b], (_, parent, _)) = split_pointer_pair();
        menu_over_gap(&mut d, &mut s, &mut a, &parent);
        if !matches!(case, Active | Orphan) {
            s.handle_pointer_button(BTN_LEFT, Pressed, 4);
            if !matches!(case, Held) {
                s.handle_pointer_button(BTN_LEFT, Released, 5);
            }
        }
        if matches!(case, Miss) {
            // 下一次真实按下未命中，不得再借这次资格。
            s.handle_pointer_button(BTN_LEFT, Pressed, 6);
            assert!(s.click_start().is_some() && s.popup_owner().is_some());
            s.handle_pointer_button(BTN_LEFT, Released, 7);
        }
        if matches!(case, Replaced) {
            s.clear_host_focus();
            s.restore_host_focus();
            assert!(s.popup_owner().is_none());
            menu_over_gap(&mut d, &mut s, &mut a, &parent);
        }
        if matches!(case, Orphan | Replaced) {
            // 中键撤菜单，孤立的左放不能证明本代有左按。
            s.handle_pointer_button(274, Pressed, 8);
            s.handle_pointer_button(BTN_LEFT, Released, 9);
        }
        s.handle_pointer_motion((400., 120.).into(), 10);
        assert!(s.popup_owner().is_some());
        s.handle_pointer_button(BTN_LEFT, Pressed, 11);
        assert!(
            !s.dragging_divider && s.divider_drag_button.is_none(),
            "{case:?}"
        );
        s.handle_pointer_motion((420., 120.).into(), 12);
        assert_eq!(s.current_split_ratio(), 0.5);
        s.handle_pointer_button(BTN_LEFT, Released, 13);
        s.handle_pointer_button(273, Released, 14);
        s.prune_disconnected_windows();
        b.sync_frames(&mut d, &mut s);
        assert!(
            !b.events
                .pointer_events
                .iter()
                .any(|e| matches!(e, wl_pointer::Event::Button { .. }))
        );
    }
}

#[test]
fn pointer_cancel_does_not_take_over_an_active_drag() {
    use wl_pointer::Event::{Button, Frame};
    let (mut d, mut s, [mut a, _b], (root, _, _)) = split_pointer_pair();
    let p = s.seat.get_pointer().unwrap();
    let device = a.bind_data_device();
    s.handle_pointer_button(BTN_LEFT, ButtonState::Pressed, 2);
    a.sync_frames(&mut d, &mut s);
    let [Button { serial, .. }, Frame] = a.events.pointer_events[..] else {
        panic!("missing press")
    };
    device.start_drag(None, &root, None, serial);
    a.sync_frames(&mut d, &mut s);
    s.handle_pointer_motion((600., 120.).into(), 3);
    s.handle_pointer_button(273, ButtonState::Released, 4);
    assert_eq!(
        p.with_grab(|id, g| id == serial.into() && g.is::<DnDGrab<NestedCompositor>>()),
        Some(true)
    );
    s.handle_pointer_button(BTN_LEFT, ButtonState::Released, 5);
    assert!(!p.is_grabbed());
    s.handle_pointer_motion((100., 120.).into(), 6);
    a.sync_frames(&mut d, &mut s);
    a.events.pointer_events.clear();
    s.handle_pointer_button(BTN_LEFT, ButtonState::Pressed, 7);
    a.sync_frames(&mut d, &mut s);
    let [Button { serial, .. }, Frame] = a.events.pointer_events[..] else {
        panic!("missing second press")
    };
    device.start_drag(None, &root, None, serial);
    a.sync_frames(&mut d, &mut s);
    assert_eq!(
        p.with_grab(|_, g| g.is::<DnDGrab<NestedCompositor>>()),
        Some(true)
    );
    s.clear_host_focus();
    assert!(!p.is_grabbed() && p.current_focus().is_none());
}

#[test]
fn click_grab_keeps_chord_and_retargets_only_after_last_release() {
    use ButtonState::{Pressed, Released};
    use wl_pointer::Event::{Button, Enter, Frame, Leave};
    const RIGHT: u32 = 273;
    // 普通单键、跨分隔条追加左键、跨窗追加右键的两种释放顺序。
    for (first, extra, last) in [
        (BTN_LEFT, None, BTN_LEFT),
        (RIGHT, Some(BTN_LEFT), RIGHT),
        (BTN_LEFT, Some(RIGHT), BTN_LEFT),
        (BTN_LEFT, Some(RIGHT), RIGHT),
    ] {
        let (mut d, mut s, mut clients, _) = split_pointer_pair();
        let pointer = s.seat.get_pointer().unwrap();
        s.handle_pointer_button(first, Pressed, 2);
        assert!(s.click_start().is_some());
        let x = if first == RIGHT { 400. } else { 600. };
        s.handle_pointer_motion((x, 120.).into(), 3);
        let mut expected = vec![(first, true, 2)];
        if let Some(second) = extra {
            s.handle_pointer_button(second, Pressed, 4);
            assert!(!s.dragging_divider && s.divider_drag_button.is_none());
            s.handle_pointer_motion((600., 120.).into(), 5);
            assert_key_target(&mut d, &mut s, &mut clients, Some(0));
            let up = if last == first { second } else { first };
            s.handle_pointer_button(up, Released, 6);
            expected.extend([(second, true, 4), (up, false, 6)]);
        }
        assert!(pointer.is_grabbed());
        assert_eq!(s.current_split_ratio(), 0.5);
        assert_key_target(&mut d, &mut s, &mut clients, Some(0));
        assert!(clients[1].events.pointer_events.is_empty());
        s.handle_pointer_button(last, Released, 7);
        expected.push((last, false, 7));
        for c in &mut clients {
            c.sync_frames(&mut d, &mut s);
        }
        assert!(!pointer.is_grabbed());
        assert_eq!(s.core.compositor.focus.slot, 0);
        let a = &clients[0].events.pointer_events;
        let b = &clients[1].events.pointer_events;
        let edges: Vec<_> = a
            .iter()
            .filter_map(|e| match e {
                Button {
                    button,
                    state: wayland_client::WEnum::Value(edge),
                    time,
                    ..
                } => Some((*button, *edge == wl_pointer::ButtonState::Pressed, *time)),
                _ => None,
            })
            .collect();
        assert_eq!(edges, expected);
        assert!(
            matches!(
                a.as_slice(),
                [.., Button { time: 7, .. }, Frame, Leave { .. }, Frame]
            ),
            "{a:?}"
        );
        assert!(matches!(b.as_slice(), [Enter { .. }, Frame]), "{b:?}");
        assert_key_target(&mut d, &mut s, &mut clients, Some(0));

        // 末放后不再移动或同步布局，直接续击 B 才转移键盘焦点。
        s.handle_pointer_button(BTN_LEFT, Pressed, 8);
        s.handle_pointer_button(BTN_LEFT, Released, 9);
        assert_key_target(&mut d, &mut s, &mut clients, Some(1));
        let b = &clients[1].events.pointer_events;
        assert!(
            matches!(
                b.as_slice(),
                [
                    ..,
                    Button { time: 8, .. },
                    Frame,
                    Button { time: 9, .. },
                    Frame
                ]
            ),
            "{b:?}"
        );
    }
}

#[test]
fn cross_slot_right_click_preserves_the_pointer_origin() {
    use wayland_client::WEnum::Value;
    use wl_pointer::Event::{Button, Enter, Frame};

    // 从左格移到右格，单纯悬停不切换键盘焦点。
    let (mut d, mut s, mut clients, windows) = split_pointer_windows();
    s.handle_pointer_motion((600., 120.).into(), 2);
    let target = s.surface_under(s.pointer_location).unwrap();
    assert_eq!((target.1.x, target.1.y), (408., 8.));
    assert_eq!(s.core.compositor.focus.slot, 0);
    for c in &mut clients {
        c.sync_frames(&mut d, &mut s);
    }
    clients[0].events.pointer_events.clear();

    // 切换焦点时命中原点不变，按下前不能额外插入 Motion 和 Frame。
    s.handle_pointer_button(273, ButtonState::Pressed, 3);
    assert_eq!(s.core.compositor.focus.slot, 1);
    assert_eq!(s.click_start().unwrap().focus, Some(target));
    s.handle_pointer_button(273, ButtonState::Released, 4);
    assert!(s.click_start().is_none());
    assert_key_target(&mut d, &mut s, &mut clients, Some(1));
    assert!(clients[0].events.pointer_events.is_empty());
    let events = &clients[1].events.pointer_events;
    assert!(
        matches!(
            events.as_slice(),
            [
                Enter {
                    surface,
                    surface_x: 192.,
                    surface_y: 112.,
                    ..
                },
                Frame,
                Button {
                    button: 273,
                    state: Value(wl_pointer::ButtonState::Pressed),
                    time: 3,
                    ..
                },
                Frame,
                Button {
                    button: 273,
                    state: Value(wl_pointer::ButtonState::Released),
                    time: 4,
                    ..
                },
                Frame
            ] if surface == &windows[1].0
        ),
        "{events:?}"
    );
}

#[test]
fn click_grab_refreshes_local_coordinates_only_when_origin_changes() {
    use wl_pointer::Event::{Button, Frame, Motion};
    let (mut d, mut s, [mut a, mut b], _) = split_pointer_pair();
    s.handle_pointer_button(BTN_LEFT, ButtonState::Pressed, 2);
    s.handle_pointer_button(BTN_LEFT, ButtonState::Released, 3);
    a.sync_frames(&mut d, &mut s);
    let events = &a.events.pointer_events;
    assert!(
        matches!(
            events.as_slice(),
            [Button { time: 2, .. }, Frame, Button { time: 3, .. }, Frame]
        ),
        "{events:?}"
    );
    // B 仍在指针下，右格原点从 x=408 移到 x=458。末放应刷新一次局部坐标。
    s.handle_pointer_motion((600., 120.).into(), 4);
    s.handle_pointer_button(BTN_LEFT, ButtonState::Pressed, 5);
    s.resize_host((900, 600).into());
    b.sync_frames(&mut d, &mut s);
    b.events.pointer_events.clear();
    s.handle_pointer_button(BTN_LEFT, ButtonState::Released, 6);
    b.sync_frames(&mut d, &mut s);
    let events = &b.events.pointer_events;
    assert!(
        matches!(
            events.as_slice(),
            [
                Button { time: 6, .. },
                Frame,
                Motion {
                    time: 6,
                    surface_x: 142.,
                    ..
                },
                Frame
            ]
        ),
        "{events:?}"
    );
}

fn mapped_popup(
    d: &mut Display<NestedCompositor>,
    s: &mut NestedCompositor,
    c: &mut TestClient,
    parent: &xdg_surface::XdgSurface,
    x: i32,
) -> (
    wl_surface::WlSurface,
    xdg_surface::XdgSurface,
    xdg_popup::XdgPopup,
) {
    let q = c.queue.handle();
    let pos = c.events.shell.as_ref().unwrap().create_positioner(&q, ());
    pos.set_size(1, 1);
    pos.set_anchor_rect(x, 13, 1, 1);
    pos.set_anchor(xdg_positioner::Anchor::TopLeft);
    pos.set_gravity(xdg_positioner::Gravity::BottomRight);
    let (surface, shell) = c.xdg_surface();
    let role = shell.get_popup(Some(parent), &pos, &q, ());
    surface.commit();
    c.sync_frames(d, s);
    surface.attach(Some(&c.test_pixel()), 0, 0);
    surface.commit();
    c.sync_frames(d, s);
    (surface, shell, role)
}

#[test]
fn popup_miss_keeps_slot_order_when_overlapping_menus_change_focus() {
    let (mut d, mut s, [mut a, mut b], [left, right]) = split_pointer_windows();
    // 两个根窗口的菜单覆盖右格同一像素。改变键盘焦点后，菜单顺序必须跟随。
    let left_menu = mapped_popup(&mut d, &mut s, &mut a, &left.1, 412);
    let right_menu = mapped_popup(&mut d, &mut s, &mut b, &right.1, 12);
    let point = (420.5, 21.5).into();
    let pointer = s.seat.get_pointer().unwrap();
    s.handle_pointer_motion(point, 1);
    assert_eq!(
        pointer.current_focus().unwrap().client().unwrap().id(),
        a.server_id
    );
    alt(&mut s, XKB_KEY_2);
    let (front, origin) = s.surface_under(point).unwrap();
    assert_eq!(front.client().unwrap().id(), b.server_id);
    assert_eq!(origin, (420., 21.).into());
    assert_eq!(pointer.current_focus(), Some(front));

    // 菜单外是各自的逻辑槽位，间隙仍为空。静止销毁后按同一点重新命中。
    for (x, client, origin_x) in [(100., &a, 8.), (421., &b, 408.)] {
        let (hit, origin) = s.surface_under((x, 21.5).into()).unwrap();
        assert_eq!(hit.client().unwrap().id(), client.server_id);
        assert_eq!(origin, (origin_x, 8.).into());
    }
    assert!(s.surface_under((400., 21.5).into()).is_none());
    let (aid, bid) = (a.server_id.clone(), b.server_id.clone());
    for ((surface, shell, role), client, expected) in
        [(right_menu, &mut b, aid), (left_menu, &mut a, bid)]
    {
        role.destroy();
        shell.destroy();
        surface.destroy();
        client.sync_frames(&mut d, &mut s);
        assert_eq!(
            pointer.current_focus().unwrap().client().unwrap().id(),
            expected
        );
    }
}

#[test]
fn click_grab_tracks_popup_identity_when_covered_and_moved() {
    use ButtonState::{Pressed, Released};
    let (mut d, mut s) = server();
    s.config.animation.enabled = false;
    alt(&mut s, XKB_KEY_S);
    let mut a = TestClient::connect(&mut d, &mut s);
    let _first = a.frame_window(&mut d, &mut s);
    let mut b = TestClient::connect_with_frames(&mut d, &mut s, true);
    let qh = b.queue.handle();
    b.events.seat.as_ref().unwrap().get_pointer(&qh, ());
    let (root, parent, _top) = b.frame_window(&mut d, &mut s);
    root.attach(Some(&b.test_pixel()), 0, 0);
    root.commit();
    b.sync_frames(&mut d, &mut s);
    let mut popup = |s: &mut NestedCompositor, parent: &xdg_surface::XdgSurface, x, y| {
        let pos = b.events.shell.as_ref().unwrap().create_positioner(&qh, ());
        pos.set_size(1, 1);
        pos.set_anchor_rect(x, y, 1, 1);
        pos.set_anchor(xdg_positioner::Anchor::TopLeft);
        pos.set_gravity(xdg_positioner::Gravity::BottomRight);
        let (surface, shell) = b.xdg_surface();
        let role = shell.get_popup(Some(parent), &pos, &qh, ());
        surface.commit();
        b.sync_frames(&mut d, s);
        surface.attach(Some(&b.test_pixel()), 0, 0);
        surface.commit();
        b.sync_frames(&mut d, s);
        (shell, surface, role)
    };
    // 未显式 grab 的弹窗。子菜单随后完全盖住按下点，两者还会一起随右格移位。
    let menu = popup(&mut s, &parent, 12, 13);
    let point = (420.5, 21.5).into();
    let original = s.popup_under(point).unwrap().0;
    s.handle_pointer_motion(point, 1);
    s.handle_pointer_button(273, Pressed, 2);
    let _child = popup(&mut s, &menu.0, 0, 0);
    let child = s.popup_under(point).unwrap().0;
    assert_ne!(original, child);
    for (x, time) in [(400., 3), (450., 6)] {
        if x == 450. {
            s.resize_host((900, 600).into());
            assert!(s.popup_under(point).is_none());
        }
        s.handle_pointer_motion((x, 120.).into(), time);
        s.handle_pointer_button(BTN_LEFT, Pressed, time + 1);
        assert!(!s.dragging_divider);
        assert_eq!(s.click_start().unwrap().focus.unwrap().0, original);
        s.handle_pointer_button(BTN_LEFT, Released, time + 2);
    }
    s.handle_pointer_motion((470.5, 21.5).into(), 9);
    s.handle_pointer_button(273, Released, 10);
    assert_eq!(s.seat.get_pointer().unwrap().current_focus(), Some(child));
}

#[test]
fn stationary_pointer_follows_layout_before_next_click() {
    // 指针落在左下角。分屏后不移动，下一次按键不能投递到已隐藏的第 3 格。
    let (mut display, mut state) = server();
    alt(&mut state, XKB_KEY_G);
    let mut clients = Vec::new();
    for _ in 0..4 {
        let mut client = TestClient::connect(&mut display, &mut state);
        client
            .events
            .seat
            .as_ref()
            .unwrap()
            .get_pointer(&client.queue.handle(), ());
        client.open_window();
        client.pump(&mut display, &mut state);
        clients.push(client);
    }
    state.pointer_location = (180.0, 450.0).into();
    state.sync_pointer_focus();
    let pointer = state.seat.get_pointer().unwrap();
    assert_eq!(
        pointer.current_focus().unwrap().client().unwrap().id(),
        clients[2].server_id
    );
    alt(&mut state, XKB_KEY_S);
    for button_state in [ButtonState::Pressed, ButtonState::Released] {
        pointer.button(
            &mut state,
            &ButtonEvent {
                button: 0x110,
                state: button_state,
                serial: SERIAL_COUNTER.next_serial(),
                time: 1,
            },
        );
        pointer.frame(&mut state);
    }
    let observed: Vec<_> = clients
        .iter_mut()
        .map(|c| {
            c.pump(&mut display, &mut state);
            c.events.pointer_presses
        })
        .collect();
    assert_eq!(observed, [1, 0, 0, 0]);
}

#[test]
fn alt_q_requests_close_only_from_focus_and_waits_for_destroy() {
    let (mut display, mut state) = server();
    let mut first = TestClient::connect(&mut display, &mut state);
    first.open_window();
    first.pump(&mut display, &mut state);
    let mut second = TestClient::connect(&mut display, &mut state);
    let window = second.open_window();
    second.pump(&mut display, &mut state);
    let focused = state.core.compositor.focus.window.unwrap();

    // 客户端可推迟响应 close；按下/释放 Q 后应只收到一个事件，窗口仍存活。
    state.handle_compositor_shortcut(XKB_KEY_ALT_L, KeyState::Pressed);
    assert!(state.handle_compositor_shortcut(XKB_KEY_Q, KeyState::Pressed));
    assert!(state.handle_compositor_shortcut(XKB_KEY_Q, KeyState::Released));
    second.pump(&mut display, &mut state);
    first.pump(&mut display, &mut state);
    assert_eq!((first.events.closes, second.events.closes), (0, 1));
    assert!(state.core.registry.is_alive(focused));
    assert!(state.windows.contains_key(&focused));

    // 客户端主动销毁角色后由同一 destroy 回调释放映射并写入 tombstone。
    window.destroy();
    second.pump(&mut display, &mut state);
    assert!(!state.core.registry.is_alive(focused));
    assert_eq!(state.windows.len(), 1);
    assert!(!state.surface_to_window.values().any(|id| *id == focused));
    assert!(!state.toplevel_to_window.values().any(|id| *id == focused));
}

#[test]
fn delayed_destroy_closes_the_requested_window_after_focus_moves() {
    use wl_keyboard::KeyState::{Pressed, Released};

    // 两个真实协议连接。A 收到关闭请求后仍在线，等键焦交给 B 才销毁角色。
    let (mut d, mut s, mut clients, (_, _, top)) = split_pointer_pair();
    let requested = s.core.compositor.focus.window.unwrap();
    alt(&mut s, XKB_KEY_Q);
    alt(&mut s, XKB_KEY_2);
    for client in &mut clients {
        client.sync_frames(&mut d, &mut s);
    }
    let survivor = s.core.compositor.focus.window.unwrap();
    assert_ne!(requested, survivor);
    assert_eq!((clients[0].events.closes, clients[1].events.closes), (1, 0));
    assert!(s.core.registry.is_alive(requested));

    // 若误用销毁时的焦点，A 的工作区引用会残留，B 也无法继续收键。
    top.destroy();
    for client in &mut clients {
        client.sync_frames(&mut d, &mut s);
    }
    assert!(!s.core.registry.get(requested).unwrap().alive);
    assert!(!s.windows.contains_key(&requested));
    assert_eq!(
        s.core.compositor.current_workspace().unwrap().window_ids(),
        [survivor]
    );
    assert!(s.core.registry.is_alive(survivor));
    assert_eq!(s.core.compositor.focus.window, Some(survivor));
    assert_key_target(&mut d, &mut s, &mut clients, Some(1));
    assert!(clients[0].events.key_edges.is_empty());
    assert_eq!(clients[1].events.key_edges, [(45, Pressed), (45, Released)]);
}

#[test]
fn resize_keeps_only_the_current_host_mode_and_ignores_repeats() {
    let (_display, mut state) = server();
    state.resize_host((1200, 800).into());
    state.resize_host((0, 0).into());

    // 宿主最小化时，Core 与输出 mode 都使用合法的最小尺寸。
    let mode = state.output.current_mode().unwrap();
    assert_eq!(mode.size, (1, 1).into());
    assert_eq!(state.output.preferred_mode(), Some(mode));
    assert_eq!(state.output.modes(), vec![mode]);
    assert_eq!(
        state.core.compositor.current_output_size(),
        OutputSize {
            width: 1,
            height: 1
        }
    );

    state.needs_redraw = false;
    state.resize_host((1, 1).into());
    assert!(!state.needs_redraw);
}

#[test]
fn resize_configures_visible_and_hidden_toplevels() {
    let (mut display, mut state) = server();
    state
        .core
        .compositor
        .current_workspace_mut()
        .unwrap()
        .layout = LayoutMode::Fullscreen;
    let mut first = TestClient::connect(&mut display, &mut state);
    first.open_window();
    first.pump(&mut display, &mut state);
    let mut second = TestClient::connect(&mut display, &mut state);
    second.open_window();
    second.pump(&mut display, &mut state);

    // 全屏布局中第一个窗口已隐藏；两端都应看到扣除间距后的新尺寸。
    state.resize_host((1000, 700).into());
    first.pump(&mut display, &mut state);
    second.pump(&mut display, &mut state);
    let gap = 2 * state.config.theme.slot_gap_px as i32;
    let expected = (1000 - gap, 700 - gap);
    assert_eq!(second.events.sizes.last(), Some(&expected));
    assert_eq!(first.events.sizes.last(), Some(&expected));
    assert_eq!(
        state.output.current_mode().unwrap().size,
        (1000, 700).into()
    );
    assert_eq!(
        state.core.compositor.current_output_size(),
        OutputSize {
            width: 1000,
            height: 700
        }
    );
}

#[test]
fn clipboard_transfers_bytes_after_keyboard_focus_changes_client() {
    let (mut display, mut state) = server();
    let mut first = TestClient::connect(&mut display, &mut state);
    let device = first.bind_data_device();
    first.open_window();
    first.pump(&mut display, &mut state);
    let source = first
        .events
        .manager
        .as_ref()
        .unwrap()
        .create_data_source(&first.queue.handle(), ());
    source.offer(MIME.into());
    device.set_selection(Some(&source), first.events.enter_serial.unwrap());
    first.pump(&mut display, &mut state);

    // 第二个连接取得键盘焦点后，用自己的 offer 和 fd 读取第一个连接写出的字节。
    let mut second = TestClient::connect(&mut display, &mut state);
    second.bind_data_device();
    second.open_window();
    second.pump(&mut display, &mut state);
    let offer = second
        .events
        .selection
        .as_ref()
        .expect("聚焦客户端应收到剪贴板 offer");
    let (mut reader, writer) = UnixStream::pair().unwrap();
    offer.receive(MIME.into(), writer.as_fd());
    drop(writer);
    second.pump(&mut display, &mut state);
    first.pump(&mut display, &mut state);
    reader.set_nonblocking(true).unwrap();
    let mut received = Vec::new();
    reader.read_to_end(&mut received).unwrap();
    assert_eq!(received, TEXT);
}

/// 用真实 socketpair 凭据匹配一次启动。角色创建早于首个缓冲，重映不会再次接入。
#[test]
fn admission_routes_one_role_and_keeps_identity_on_remap() {
    let (mut d, mut s) = server();
    alt(&mut s, XKB_KEY_G);
    let mut clients = [
        TestClient::connect(&mut d, &mut s),
        TestClient::connect(&mut d, &mut s),
    ];
    for c in &clients {
        c.events
            .seat
            .as_ref()
            .unwrap()
            .get_keyboard(&c.queue.handle(), ());
    }
    let _first = clients[0].frame_window(&mut d, &mut s);
    let pending = |s: &mut NestedCompositor| {
        apply_spawn_attempt(
            &mut s.pending_spawn,
            Some(3),
            Some((std::process::id(), None)),
            Instant::now(),
        );
    };
    pending(&mut s);
    let (root, _xdg, top) = clients[1].frame_window(&mut d, &mut s);
    assert!(s.pending_spawn.is_none());
    assert_eq!(
        (s.core.compositor.focus.slot, s.core.compositor.focus.window),
        (3, Some(2))
    );
    let managed = &s.windows[&2];
    assert!(managed.pending_buffer.is_none());
    let sid = managed.toplevel.wl_surface().id();
    let tid = managed.toplevel.xdg_toplevel().id();
    assert_eq!(managed._client_id.as_ref(), Some(&clients[1].server_id));
    assert_eq!(s.surface_to_window[&sid], 2);
    assert_eq!(s.toplevel_to_window[&tid], 2);
    assert_key_target(&mut d, &mut s, &mut clients, Some(1));

    let pixel = clients[1].test_pixel();
    root.attach(Some(&pixel), 0, 0);
    root.commit();
    clients[1].sync_frames(&mut d, &mut s);
    root.attach(None, 0, 0);
    root.commit();
    clients[1].sync_frames(&mut d, &mut s);
    assert!(s.windows[&2].explicitly_unmapped);
    pending(&mut s);
    root.commit();
    clients[1].sync_frames(&mut d, &mut s);
    clients[1].sync_frames(&mut d, &mut s);
    root.attach(Some(&pixel), 0, 0);
    root.commit();
    clients[1].sync_frames(&mut d, &mut s);
    assert!(!s.windows[&2].explicitly_unmapped);
    assert_eq!(s.core.registry.next_id(), 3);
    assert!(s.pending_spawn.is_some());
    assert_eq!(s.surface_to_window[&sid], 2);
    assert_eq!(s.toplevel_to_window[&tid], 2);
    top.destroy();
    clients[1].sync_frames(&mut d, &mut s);
    assert!(!s.windows.contains_key(&2));
    assert!(!s.surface_to_window.contains_key(&sid));
    assert!(!s.toplevel_to_window.contains_key(&tid));
    assert!(!s.core.registry.is_alive(2));
}

#[test]
fn admission_exhaustion_leaves_expired_pending_and_platform_untouched() {
    let (mut d, mut s) = server();
    let mut c = TestClient::connect(&mut d, &mut s);
    s.core.registry.set_next_id(WindowId::MAX - 1);
    let _first = c.frame_window(&mut d, &mut s);
    assert!(s.core.registry.is_alive(WindowId::MAX - 1));
    let focus = s.core.compositor.focus;
    let roots = s.surface_to_window.clone();
    let roles = s.toplevel_to_window.clone();
    let count = c.events.configures;
    apply_spawn_attempt(
        &mut s.pending_spawn,
        Some(2),
        Some((std::process::id(), None)),
        Instant::now() - Duration::from_secs(6),
    );
    // 只派发 get_toplevel，不进入事件循环的独立过期轮询。
    let (_surface, xdg) = c.xdg_surface();
    let _top = xdg.get_toplevel(&c.queue.handle(), ());
    s.needs_redraw = false;
    c.sync_frames(&mut d, &mut s);
    assert!(s.pending_spawn.is_some());
    assert!(!s.needs_redraw);
    assert_eq!(s.core.registry.next_id(), WindowId::MAX);
    assert_eq!(s.core.registry.records().len(), 1);
    assert_eq!(s.core.compositor.focus, focus);
    assert_eq!(s.surface_to_window, roots);
    assert_eq!(s.toplevel_to_window, roles);
    assert_eq!(s.windows.len(), 1);
    assert_eq!(c.events.configures, count);
}

#[test]
fn admission_full_grid_moves_only_the_matched_root_after_natural_assignment() {
    use crate::core::workspace::SlotContent;
    let (mut d, mut s) = server();
    alt(&mut s, XKB_KEY_G);
    let mut c = TestClient::connect(&mut d, &mut s);
    for _ in 0..5 {
        c.frame_window(&mut d, &mut s);
    }
    s.core
        .cycle_focused_stack(StackCycleDirection::Prev)
        .unwrap();
    assert_eq!(s.core.compositor.focus.window, Some(1));
    apply_spawn_attempt(
        &mut s.pending_spawn,
        Some(1),
        Some((std::process::id(), None)),
        Instant::now(),
    );
    c.frame_window(&mut d, &mut s);
    assert!(s.pending_spawn.is_none());
    let ws = s.core.compositor.current_workspace().unwrap();
    for (slot, ids) in [(0, [1, 5]), (1, [2, 6])] {
        let SlotContent::Stack(stack) = &ws.slots[slot].content else {
            panic!("expected stack")
        };
        assert_eq!(stack.windows, ids);
        assert_eq!(stack.active, 1);
    }
    assert_eq!(s.core.compositor.focus.window, Some(6));
    // 同连接的下一窗口不沿用已消费的目标。
    c.frame_window(&mut d, &mut s);
    assert_eq!(
        (s.core.compositor.focus.slot, s.core.compositor.focus.window),
        (0, Some(7))
    );
    assert_eq!(
        (
            s.windows.len(),
            s.surface_to_window.len(),
            s.toplevel_to_window.len()
        ),
        (7, 7, 7)
    );
}
