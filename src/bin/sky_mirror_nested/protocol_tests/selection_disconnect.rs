//! 私有 Display 和两条 socketpair 上的受控协议回归。只记录客户端收到的事件。
//! 对象号限定在各自连接内，分配次序不能证明服务端的析构顺序或中途焦点。
//! xdg_surface 沿用公共夹具的立即 ACK，核对线上 ACK 顺序需另看 WAYLAND_DEBUG=client。
use super::*;

#[test]
fn fullscreen_between() {
    disconnect(Layout::Fullscreen);
}

#[test]
fn grid_stack_between() {
    disconnect(Layout::GridStack);
}

#[test]
fn split_control() {
    disconnect(Layout::Split);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layout {
    Fullscreen,
    GridStack,
    Split,
}

fn id(proxy: &impl wayland_client::Proxy) -> u32 {
    proxy.id().protocol_id()
}

// 分开记录新 offer、MIME 和选择，避免仅查最后一个值时漏掉重复通知或短暂的 nil。
#[derive(Debug, PartialEq, Eq)]
enum Received {
    Top(u32, (i32, i32), bool),
    Configure(u32, u32),
    Enter(u32, u32, Vec<u8>),
    Modifiers(u32, [u32; 4]),
    Leave,
    Key(u32, wl_keyboard::KeyState),
    Offer(u32),
    Mime(u32, String),
    Selection(Option<u32>),
}

/// 每个测试客户端独立记录配置、键盘与选择事件，跨阶段保留最后的键盘目标。
#[derive(Default)]
pub(super) struct Trace {
    root: Option<u32>,
    events: Vec<Received>,
}

impl Trace {
    pub(super) fn toplevel(
        &mut self,
        top: &xdg_toplevel::XdgToplevel,
        size: (i32, i32),
        active: bool,
    ) {
        self.events.push(Received::Top(id(top), size, active));
    }

    pub(super) fn configure(&mut self, surface: &xdg_surface::XdgSurface, serial: u32) {
        self.events.push(Received::Configure(id(surface), serial));
    }

    pub(super) fn keyboard(&mut self, event: &wl_keyboard::Event) {
        use wl_keyboard::Event::*;
        let received = match event {
            Enter {
                serial,
                surface,
                keys,
            } => {
                self.root = Some(id(surface));
                Received::Enter(*serial, id(surface), keys.clone())
            }
            Modifiers {
                serial,
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
            } => Received::Modifiers(
                *serial,
                [*mods_depressed, *mods_latched, *mods_locked, *group],
            ),
            Leave { .. } => {
                self.root = None;
                Received::Leave
            }
            Key {
                key,
                state: wayland_client::WEnum::Value(edge),
                ..
            } => Received::Key(*key, *edge),
            Key { .. } => panic!("无法识别的键状态"),
            _ => return,
        };
        self.events.push(received);
    }

    pub(super) fn device(&mut self, event: &wl_data_device::Event) {
        self.events.push(match event {
            wl_data_device::Event::DataOffer { id: offer } => Received::Offer(id(offer)),
            wl_data_device::Event::Selection { id: offer } => {
                Received::Selection(offer.as_ref().map(id))
            }
            _ => panic!("选择传输期间意外收到拖放事件"),
        });
    }

    pub(super) fn mime(&mut self, offer: &wl_data_offer::WlDataOffer, mime: String) {
        self.events.push(Received::Mime(id(offer), mime));
    }
}

fn trace(client: &TestClient) -> &Trace {
    client.events.selection_trace.as_ref().unwrap()
}

fn take_events(client: &mut TestClient) -> Vec<Received> {
    std::mem::take(&mut client.events.selection_trace.as_mut().unwrap().events)
}

fn sync(c: &mut TestClient, d: &mut Display<NestedCompositor>, s: &mut NestedCompositor) {
    assert!(c.sync_frames(d, s).is_empty());
    assert_eq!(c.events.closes, 0);
}

fn attach(
    c: &mut TestClient,
    d: &mut Display<NestedCompositor>,
    s: &mut NestedCompositor,
    window: &PointerWindow,
    (width, height): (i32, i32),
) {
    let buffer = c.shm_buffer(width, height);
    window.0.attach(Some(&buffer), 0, 0);
    window.0.commit();
    sync(c, d, s);
}

const GRID_SIZE: (i32, i32) = (384, 284);

fn map_grid(
    c: &mut TestClient,
    d: &mut Display<NestedCompositor>,
    s: &mut NestedCompositor,
) -> PointerWindow {
    let window = c.frame_window(d, s);
    assert_eq!(c.events.sizes.last(), Some(&GRID_SIZE));
    attach(c, d, s, &window, GRID_SIZE);
    window
}

// 经宿主键盘入口按下组合键并逆序释放，不直接改动布局或焦点。
fn chord(s: &mut NestedCompositor, keys: &[u32]) {
    for &key in keys {
        s.handle_keyboard_edge(key.into(), KeyState::Pressed, || 10);
    }
    for &key in keys.iter().rev() {
        s.handle_keyboard_edge(key.into(), KeyState::Released, || 11);
    }
}

fn triplet(offer: u32) -> [Received; 3] {
    [
        Received::Offer(offer),
        Received::Mime(offer, MIME.into()),
        Received::Selection(Some(offer)),
    ]
}

#[test]
fn initial_configure_after_fullscreen_cover_preserves_handoff() {
    run_disconnect(Layout::Fullscreen, true);
}

#[test]
fn initial_configure_after_stack_cover_preserves_handoff() {
    run_disconnect(Layout::GridStack, true);
}

fn disconnect(layout: Layout) {
    run_disconnect(layout, false);
}

fn run_disconnect(layout: Layout, delayed: bool) {
    let (mut d, mut s) = server();
    s.config.animation.enabled = false;
    alt(&mut s, XKB_KEY_G);
    let mut a = TestClient::connect(&mut d, &mut s);
    a.events.selection_trace = Some(Trace::default());
    let _receiver = a.bind_data_device();
    let (mut b, watch) = TestClient::connect_watched(&mut d, &mut s, false);
    b.events.selection_trace = Some(Trace::default());
    let device = b.bind_data_device();

    // 全屏和分屏从 B1/A2/B3 开始，堆叠从 A1/B2/B3 开始。B 的两个角色之间分配
    // 唯一的选择源。延迟组让 A 先登记，等 B 完成遮挡后再初交，其余次序相同。
    let stack = layout == Layout::GridStack;
    let open_a =
        |d: &mut Display<NestedCompositor>, s: &mut NestedCompositor, a: &mut TestClient| {
            if !delayed {
                return map_grid(a, d, s);
            }
            let (root, shell) = a.xdg_surface();
            let top = shell.get_toplevel(&a.queue.handle(), ());
            sync(a, d, s);
            (root, shell, top)
        };
    let early = stack.then(|| open_a(&mut d, &mut s, &mut a));
    let first = map_grid(&mut b, &mut d, &mut s);
    let source = b
        .events
        .manager
        .as_ref()
        .unwrap()
        .create_data_source(&b.queue.handle(), ());
    source.offer(MIME.into());
    let survivor = early.unwrap_or_else(|| open_a(&mut d, &mut s, &mut a));
    let last = map_grid(&mut b, &mut d, &mut s);
    let ids = (id(&first.2), id(&source), id(&last.2));
    assert!(
        ids.0 < ids.1 && ids.1 < ids.2,
        "B 的对象号未命中前提 {ids:?}"
    );

    chord(
        &mut s,
        &[XKB_KEY_ALT_L, if stack { XKB_KEY_2 } else { XKB_KEY_1 }],
    );
    for _ in 0..3 {
        sync(&mut a, &mut d, &mut s);
        sync(&mut b, &mut d, &mut s);
    }
    assert_eq!(trace(&b).root, Some(id(&first.0)));
    let size = match layout {
        Layout::Fullscreen => {
            chord(&mut s, &[XKB_KEY_ALT_L, XKB_KEY_F]);
            (784, 584)
        }
        Layout::GridStack => {
            // 把 B2 移到 A1 所在的槽上，B3 留在第三槽。
            chord(&mut s, &[XKB_KEY_ALT_L, XKB_KEY_SHIFT_L, XKB_KEY_1]);
            GRID_SIZE
        }
        Layout::Split => {
            chord(&mut s, &[XKB_KEY_ALT_L, XKB_KEY_S]);
            (384, 584)
        }
    };
    for _ in 0..2 {
        sync(&mut a, &mut d, &mut s);
        sync(&mut b, &mut d, &mut s);
    }
    let active = trace(&b)
        .events
        .iter()
        .rev()
        .find(|event| matches!(event, Received::Top(top, ..) if *top == id(&first.2)));
    assert_eq!(active, Some(&Received::Top(id(&first.2), size, true)));
    match layout {
        Layout::Fullscreen => attach(&mut b, &mut d, &mut s, &first, size),
        Layout::Split => {
            assert_eq!(a.events.sizes.last(), Some(&size));
            attach(&mut a, &mut d, &mut s, &survivor, size);
        }
        Layout::GridStack => {}
    }

    if delayed {
        let (window, w) = s
            .windows
            .iter()
            .find(|(_, w)| w._client_id.as_ref() == Some(&a.server_id))
            .unwrap();
        let window = *window;
        assert!(w.placement_stamp.is_none() && w.last_configured_size.is_none());
        assert_eq!(a.events.configures, 0);
        survivor.0.commit();
        sync(&mut a, &mut d, &mut s);
        assert_eq!(a.events.configures, 1);
        assert_eq!(a.events.sizes, [GRID_SIZE]);
        assert!(!a.events.activated);
        assert!(matches!(
            s.windows[&window].placement_stamp,
            Some(PlacementStamp::Hidden {
                size: GRID_SIZE,
                cover: Some(_)
            })
        ));
        // 后续不再触发布局。首配若没留下旧尺寸与遮挡，断连首段就无法完成交接。
        attach(&mut a, &mut d, &mut s, &survivor, GRID_SIZE);
    }

    // 只用 B 实收的首根 enter 序号。要求 B 收到完整同号三元组，A 没有旧选择。
    assert_eq!(trace(&b).root, Some(id(&first.0)));
    let serial = b.events.enter_serial.unwrap();
    take_events(&mut b);
    take_events(&mut a);
    device.set_selection(Some(&source), serial);
    for _ in 0..2 {
        sync(&mut b, &mut d, &mut s);
        sync(&mut a, &mut d, &mut s);
    }
    let own = id(b
        .events
        .selection
        .as_ref()
        .expect("B 设置选择后未收到 offer"));
    assert_eq!(trace(&b).events, triplet(own));
    assert!(b.events.drag_events.is_empty());
    assert_eq!(b.events.enter_serial, Some(serial));
    assert!(trace(&a).events.is_empty());
    assert!(!a.events.activated && a.events.enter_serial.is_none() && a.events.selection.is_none());

    // 两端先核完整连接代。释放 B 持有的全部代理和连接，不单独销毁角色或源。
    let peer = b.server_id.clone();
    assert_ne!(peer, a.server_id);
    let handle = d.handle().backend_handle();
    assert!(handle.get_client_data(peer.clone()).is_ok());
    assert!(handle.get_client_data(a.server_id.clone()).is_ok());
    eprintln!(
        "{layout:?} 断连前 B(角色, 源, 角色)={ids:?} enter={serial} A根={}",
        id(&survivor.0)
    );
    drop((first, source, last, device, b));
    a.receive_peer_eof(&mut d, &mut s, &peer, watch);
    check_survivor(&mut a, &mut d, &mut s, &survivor, size);
}

fn check_survivor(
    a: &mut TestClient,
    d: &mut Display<NestedCompositor>,
    s: &mut NestedCompositor,
    window: &PointerWindow,
    size: (i32, i32),
) {
    use Received::*;
    // 首段在任何 receive、sync 之前封存。新配置和空键 enter 各一次，
    // 修饰键须与 enter 同序。按连接匹配动态序号，不绑定全局序号值。
    let first = take_events(a);
    eprintln!("断连首段 {first:?}");
    let enter = a.events.enter_serial.expect("A 未收到 enter");
    let configure = a.events.last_configure.unwrap();
    let prefix = [
        Top(id(&window.2), size, true),
        Configure(id(&window.1), configure),
        Enter(enter, id(&window.0), vec![]),
        Modifiers(enter, [0; 4]),
    ];
    let selection = first.strip_prefix(&prefix).expect("A 的配置或键盘首段不符");
    let current = a.events.selection.as_ref().map(id);
    if let Some(offer) = &a.events.selection {
        assert_eq!(selection, triplet(id(offer)));
        // 断开的源仍可能留下元数据。只读一个字节就能区分空 EOF、意外正文和超时。
        let (mut reader, writer) = UnixStream::pair().unwrap();
        offer.receive(MIME.into(), writer.as_fd());
        drop(writer);
        a.pump(d, s);
        reader
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let read = reader.read(&mut [0_u8; 1]).expect("未读到选择管道 EOF");
        assert_eq!(read, 0, "断开的源不应再提供正文");
        eprintln!("选择管道空 EOF");
    } else {
        // 明确的 nil 仍跑完后续检查，最后判失败。静默或残缺的三元组立即失败。
        assert_eq!(selection, [Selection(None)], "选择事件缺失或不完整");
        eprintln!("selection(nil)，未请求正文");
    }

    // 两次独立 sync 都不允许补发或替换，再由存活连接实收一次 X 按放。
    for round in 1..=2 {
        sync(a, d, s);
        let late = take_events(a);
        eprintln!("同步 {round} 迟到事件 {late:?}");
        assert!(late.is_empty());
    }
    chord(s, &[45 + 8]);
    sync(a, d, s);
    let keys = take_events(a);
    eprintln!("A 续收按键 {keys:?}");
    assert_eq!(
        keys,
        [
            Key(45, wl_keyboard::KeyState::Pressed),
            Key(45, wl_keyboard::KeyState::Released)
        ]
    );
    assert_eq!(trace(a).root, Some(id(&window.0)));
    assert_eq!(a.events.enter_serial, Some(enter));
    assert!(a.events.activated);
    assert_eq!(a.events.selection.as_ref().map(id), current);
    assert!(
        current.is_some(),
        "A 首段应收到新 offer、MIME 和 selection(Some)，实收 nil"
    );
}
