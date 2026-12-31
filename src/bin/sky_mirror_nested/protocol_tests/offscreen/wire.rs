//! 每端独立的真实 SHM、回调和屏障。只借用原夹具建连、处理配置和读取就绪事件。
pub(super) mod switch;

use super::*;
use smithay::reexports::rustix::{
    event::{PollFd, PollFlags, poll},
    fs::{MemfdFlags, memfd_create},
    io::Errno,
};
use std::{fs::File, os::unix::fs::FileExt};
use wayland_client::{
    Proxy,
    backend::ObjectId as ClientObject,
    protocol::{wl_buffer, wl_shm},
};

/// 两条连接的协议数字可相同，因此标签和实际代理身份一起核对。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    A,
    B,
}

// 同一连接的回调数字编号可以复用，记录图次并同时核对完整代理身份。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Image {
    A1,
    B1,
    B2,
}

impl Side {
    fn first(self) -> Image {
        match self {
            Self::A => Image::A1,
            Self::B => Image::B1,
        }
    }
}

#[derive(Clone, Copy)]
enum Done {
    Frame(Image),
    Sync(Side, usize),
}

/// 完整累计记录可发现重复回调，不能用覆盖式的最后一个序号代替。
#[derive(Default)]
pub(in super::super) struct Trace {
    releases: Vec<(Image, ClientObject)>,
    frames: Vec<(Image, ClientObject)>,
    syncs: Vec<(Side, usize, ClientObject)>,
}

impl Dispatch<wl_buffer::WlBuffer, Image> for ClientEvents {
    fn event(
        state: &mut Self,
        buffer: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        image: &Image,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        assert!(matches!(event, wl_buffer::Event::Release));
        state
            .offscreen
            .as_mut()
            .unwrap()
            .releases
            .push((*image, buffer.id()));
    }
}

impl Dispatch<wl_callback::WlCallback, Done> for ClientEvents {
    fn event(
        state: &mut Self,
        cb: &wl_callback::WlCallback,
        event: wl_callback::Event,
        tag: &Done,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        assert!(matches!(event, wl_callback::Event::Done { .. }));
        let trace = state.offscreen.as_mut().unwrap();
        match *tag {
            Done::Frame(image) => trace.frames.push((image, cb.id())),
            Done::Sync(side, n) => trace.syncs.push((side, n, cb.id())),
        }
    }
}

struct Peer {
    side: Side,
    client: TestClient,
    watch: PeerEof,
    sent: Vec<(Side, usize, ClientObject)>,
}

impl Peer {
    fn trace(&self) -> &Trace {
        self.client.events.offscreen.as_deref().unwrap()
    }

    fn flush(&self, d: &mut Display<NestedCompositor>) {
        d.backend()
            .flush(Some(self.client.server_id.clone()))
            .unwrap();
    }

    // 只读本端，既不驱动合成器也不发送请求。分包与中断共享同一截止时间。
    fn receive(&mut self, deadline: Instant, ready: impl Fn(&Trace) -> bool) {
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "{:?} 等待协议事件超时", self.side);
            // flush 已在本线程完成。先等正事件，再读尽同次写出的可读分包，
            // 防提前成功时只取到 release 就把早到的 done 误报成单纯丢队列。
            let received = ready(self.trace());
            let wait = if received { Duration::ZERO } else { remaining };
            let mut fds = [PollFd::new(&self.client.conn, PollFlags::IN)];
            match poll(&mut fds, Some(&wait.try_into().unwrap())) {
                Err(Errno::INTR) => continue,
                Err(e) => panic!("{:?} poll 失败 {e}", self.side),
                Ok(0) if received => {
                    assert!(
                        Instant::now() < deadline,
                        "{:?} 接收超过截止时间",
                        self.side
                    );
                    return;
                }
                Ok(0) => panic!("{:?} 等待协议事件超时", self.side),
                Ok(_) => assert_eq!(fds[0].revents(), PollFlags::IN),
            }
            self.client.receive_pending();
            assert!(
                Instant::now() < deadline,
                "{:?} 读取或派发超过截止时间",
                self.side
            );
        }
    }

    // 每次只发一个 sync 并派发一次。先前的每个屏障也须仍然恰好一次。
    fn seal(&mut self, d: &mut Display<NestedCompositor>, s: &mut NestedCompositor) {
        let deadline = Instant::now() + Duration::from_secs(2);
        assert_eq!(self.trace().syncs, self.sent);
        let n = self.sent.len() + 1;
        let c = &self.client;
        let sync = c
            .conn
            .display()
            .sync(&c.queue.handle(), Done::Sync(self.side, n));
        self.sent.push((self.side, n, sync.id()));
        c.conn.flush().unwrap();
        d.dispatch_clients(s).unwrap();
        s.flush_content_pointer();
        self.flush(d);
        self.receive(deadline, |trace| trace.syncs.len() >= n);
        assert_eq!(self.trace().syncs, self.sent);
    }

    // 后到的 configure 会让原夹具在读端自动排入 ACK。额外屏障须排尽 ACK，
    // 且不能继续产生新配置。此步骤只在准备和 B 尾封使用。
    fn settle(&mut self, d: &mut Display<NestedCompositor>, s: &mut NestedCompositor) {
        self.seal(d, s);
        let count = self.client.events.configures;
        self.seal(d, s);
        assert_eq!(self.client.events.configures, count);
    }

    fn image(&self, image: Image) -> wl_buffer::WlBuffer {
        // Wayland XRGB8888 为本机字序，按 u32 写入，标块刻意偏离上下对称轴。
        let (main, mark): (u32, u32) = match image {
            Image::A1 => (0xff21_3345, 0xffeb_3111),
            Image::B1 => (0xff72_8496, 0xff1a_bd4a),
            Image::B2 => (0xffc3_d5e7, 0xff2f_58ef),
        };
        let mut bytes = Vec::with_capacity(384 * 284 * 4);
        for y in 0..284 {
            for x in 0..384 {
                let block = match image {
                    Image::B2 => (272..320).contains(&x) && (192..224).contains(&y),
                    Image::A1 | Image::B1 => (32..80).contains(&x) && (32..64).contains(&y),
                };
                let color = if block { mark } else { main };
                bytes.extend_from_slice(&color.to_ne_bytes());
            }
        }
        let fd = memfd_create(c"offscreen-xrgb", MemfdFlags::CLOEXEC).unwrap();
        let file = File::from(fd);
        file.write_all_at(&bytes, 0).unwrap();
        let shm = self.client.events.shm.as_ref().unwrap();
        let q = self.client.queue.handle();
        let pool = shm.create_pool(file.as_fd(), bytes.len().try_into().unwrap(), &q, TestPixel);
        let buffer = pool.create_buffer(0, 384, 284, 1536, wl_shm::Format::Xrgb8888, &q, image);
        pool.destroy();
        buffer
    }
}

/// 保留原根和首图代理直至自然断连，服务端只记身份，不延长缓冲租约。
pub(super) struct Window {
    peer: Peer,
    pub(super) id: WindowId,
    surface: wl_surface::WlSurface,
    root: ObjectId,
    first_buffer: ObjectId,
    top: ObjectId,
    buffer: wl_buffer::WlBuffer,
    frame: wl_callback::WlCallback,
    queued: ObjectId,
}

impl Window {
    fn open(d: &mut Display<NestedCompositor>, s: &mut NestedCompositor, side: Side) -> Self {
        let (mut client, watch) = TestClient::connect_watched(d, s, false);
        client.events.offscreen = Some(Box::default());
        let (surface, xdg) = client.xdg_surface();
        let role = xdg.get_toplevel(&client.queue.handle(), ());
        let mut peer = Peer {
            client,
            watch,
            side,
            sent: Vec::new(),
        };
        surface.commit();
        peer.settle(d, s);
        assert_eq!(peer.client.events.configures, 1);
        assert_eq!(peer.client.events.sizes, [(384, 284)]);
        let id = s.core.compositor.focus.window.unwrap();
        let w = &s.windows[&id];
        let root = w.surface_id.clone();
        let top = w.toplevel.xdg_toplevel().id();
        assert_eq!(w._client_id.as_ref(), Some(&peer.client.server_id));
        assert_eq!(root.protocol_id(), surface.id().protocol_id());
        assert_eq!(top.protocol_id(), role.id().protocol_id());
        assert!(w.pending_buffer.is_none() && w.pending_callbacks.is_empty());

        let buffer = peer.image(side.first());
        surface.attach(Some(&buffer), 0, 0);
        surface.damage(0, 0, 384, 284);
        let frame = surface.frame(&peer.client.queue.handle(), Done::Frame(side.first()));
        surface.commit();
        peer.seal(d, s);
        let w = &s.windows[&id];
        let [callback] = w.pending_callbacks.as_slice() else {
            panic!("缺少唯一原帧")
        };
        let queued = callback.id();
        assert!(queued.same_client_as(&root) && callback.is_alive());
        assert_eq!(queued.protocol_id(), frame.id().protocol_id());
        Self {
            peer,
            id,
            surface,
            root,
            first_buffer: w.pending_buffer.as_ref().unwrap().id(),
            top,
            buffer,
            frame,
            queued,
        }
    }

    fn live<'a>(&self, s: &'a NestedCompositor) -> &'a ManagedWindow {
        let w = &s.windows[&self.id];
        assert!(s.core.registry.is_alive(self.id) && w.publishable(&s.display_handle));
        assert_eq!(w._client_id.as_ref(), Some(&self.peer.client.server_id));
        assert_eq!(w.surface_id, self.root);
        assert_eq!(w.toplevel.xdg_toplevel().id(), self.top);
        assert_eq!(s.surface_to_window[&self.root], self.id);
        assert_eq!(s.toplevel_to_window[&self.top], self.id);
        w
    }

    fn pending(&self, s: &NestedCompositor) {
        let w = self.live(s);
        let pixel = w.pending_buffer.as_ref().unwrap();
        assert_eq!(pixel.id(), self.first_buffer);
        assert!(pixel.is_alive() && pixel.id().same_client_as(&self.root));
        assert_eq!(pixel.id().protocol_id(), self.buffer.id().protocol_id());
        assert!(w.texture.is_none() && w.last_buffer_error.is_none());
        assert_eq!(w.pending_callbacks.len(), 1);
        assert_eq!(w.pending_callbacks[0].id(), self.queued);
        let trace = self.peer.trace();
        assert!(trace.releases.is_empty() && trace.frames.is_empty());
    }

    fn check(&self, s: &NestedCompositor, stage: Stage) {
        let w = self.live(s);
        let trace = self.peer.trace();
        let side = self.peer.side;
        stage
            .check(
                trace.frames.len(),
                w.pending_callbacks.len(),
                s.needs_redraw,
            )
            .unwrap_or_else(|why| panic!("{side:?} {stage:?} {why:?}"));
        assert_eq!(trace.releases, [(side.first(), self.buffer.id())]);
        match stage {
            Stage::Failed => {
                let cb = &w.pending_callbacks[0];
                assert!(cb.is_alive());
                assert_eq!(cb.id(), self.queued);
            }
            Stage::Retried | Stage::Presented => {
                assert_eq!(trace.frames, [(side.first(), self.frame.id())])
            }
        }
    }
}

pub(super) fn pair(d: &mut Display<NestedCompositor>, s: &mut NestedCompositor) -> [Window; 2] {
    let mut a = Window::open(d, s, Side::A);
    let b = Window::open(d, s, Side::B);
    assert_ne!(a.peer.client.server_id, b.peer.client.server_id);
    assert_ne!(a.id, b.id);
    // B 获焦可能让 A 追加失活配置，先结算其自动 ACK。
    a.peer.settle(d, s);
    a.pending(s);
    b.pending(s);
    assert_eq!(s.windows.len(), 2);
    assert_eq!(s.core.registry.next_id(), 3);
    assert_eq!(s.core.compositor.focus.window, Some(b.id));
    let rect = |x| Rect {
        x,
        y: 8,
        width: 384,
        height: 284,
    };
    assert_eq!(
        s.current_placements(),
        [(0, a.id, rect(8)), (1, b.id, rect(408))]
    );
    assert!(s.needs_redraw);
    [a, b]
}

// 两条连接都先实收，再允许任意一条发屏障。不能用补派发得到预期正事件。
pub(super) fn receive(
    d: &mut Display<NestedCompositor>,
    s: &mut NestedCompositor,
    windows: &mut [Window; 2],
    stage: Stage,
) {
    let deadline = Instant::now() + Duration::from_secs(2);
    for w in &*windows {
        w.peer.flush(d);
    }
    for w in &mut *windows {
        w.peer.receive(deadline, |trace| match stage {
            Stage::Failed => !trace.releases.is_empty(),
            Stage::Retried => !trace.frames.is_empty(),
            Stage::Presented => !trace.releases.is_empty() && !trace.frames.is_empty(),
        });
    }
    // 屏障本身也会驱动服务端，先核实两端原状态，不能让随后的派发修正缺失。
    for w in &*windows {
        w.check(s, stage);
    }
    for w in &mut *windows {
        w.peer.seal(d, s);
    }
    for w in &*windows {
        w.check(s, stage);
    }
}

fn placement(b: &Window, s: &NestedCompositor) {
    b.live(s);
    assert_eq!(
        s.current_placements(),
        [(
            1,
            b.id,
            Rect {
                x: 408,
                y: 8,
                width: 384,
                height: 284
            }
        )]
    );
    assert_eq!(s.core.compositor.focus.window, Some(b.id));
    assert_eq!(s.core.compositor.focus.slot, 1);
}

fn check_exit(s: &NestedCompositor, ids: [WindowId; 2], survivor: Option<&Window>) {
    let count = usize::from(survivor.is_some());
    assert_eq!(s.core.registry.next_id(), 3);
    assert!(s.tail.is_none() && s.cut_gate.is_none());
    assert_eq!(s.windows.len(), count);
    assert_eq!(s.surface_to_window.len(), count);
    assert_eq!(s.toplevel_to_window.len(), count);
    let expected = survivor.map(|w| w.id);
    let core = &s.core.compositor;
    for id in ids {
        assert_eq!(s.core.registry.get(id).unwrap().alive, Some(id) == expected);
    }
    let occupants: Vec<_> = core
        .workspaces
        .iter()
        .flat_map(|ws| ws.window_ids())
        .collect();
    assert_eq!(occupants, expected.as_slice());
    assert_eq!(core.focus.window, expected);
    assert_eq!(core.focus.slot, if survivor.is_some() { 1 } else { 0 });
    let keyboard = s.seat.get_keyboard().unwrap();
    assert_eq!(
        keyboard.current_focus().map(|root| root.id()),
        survivor.map(|w| w.root.clone())
    );
    if let Some(b) = survivor {
        // 单次派发后就在原位，不能依赖 finish 或 B 的下一个屏障纠正布局。
        placement(b, s);
        let w = &s.windows[&b.id];
        assert!(w.texture.is_some() && w.pending_buffer.is_none());
        assert!(w.pending_callbacks.is_empty() && w.last_buffer_error.is_none());
    }
    let report = s.core.validate();
    assert!(report.is_clean(), "{}", report.pretty_print());
}

// 自然关闭客户及全部代理。观察副本在 wait 内消费，先看一次派发的真实结果，
// 后做常规 finish；不能以清扫、下一条 sync 或另一次派发代偿丢失的断连。
fn disconnect(
    d: &mut Display<NestedCompositor>,
    s: &mut NestedCompositor,
    leaving: Window,
    ids: [WindowId; 2],
    survivor: Option<&Window>,
) {
    assert_eq!(s.core.registry.next_id(), 3);
    let id = leaving.peer.client.server_id.clone();
    let Peer { client, watch, .. } = leaving.peer;
    assert_eq!(watch.peer, id);
    drop((leaving.surface, leaving.buffer, leaving.frame, client));
    let deadline = Instant::now() + Duration::from_secs(2);
    watch.wait(d);
    assert!(Instant::now() < deadline, "服务端等待 EOF 超时");
    d.dispatch_clients(s).unwrap();
    assert!(Instant::now() < deadline, "EOF 与单次派发超过共同截止时间");
    assert!(d.handle().backend_handle().get_client_data(id).is_err());
    check_exit(s, ids, survivor);
    s.finish_removals().unwrap();
    s.flush_content_pointer();
    check_exit(s, ids, survivor);
}

fn leave_first(
    d: &mut Display<NestedCompositor>,
    s: &mut NestedCompositor,
    mut windows: [Window; 2],
    stage: Stage,
) -> ([WindowId; 2], Window) {
    // 成功后的额外屏障，排净配置 ACK，确认没有迟到的 release 或 done。
    for w in &mut windows {
        w.peer.settle(d, s);
        w.check(s, stage);
    }
    let [a, mut b] = windows;
    let ids = [a.id, b.id];
    disconnect(d, s, a, ids, Some(&b));

    // A 退出可能让 B 重收配置，独立实收并送完自动 ACK 后才关闭 B。
    b.peer.settle(d, s);
    check_exit(s, ids, Some(&b));
    let trace = b.peer.trace();
    assert_eq!(trace.releases, [(Image::B1, b.buffer.id())]);
    assert_eq!(trace.frames, [(Image::B1, b.frame.id())]);
    (ids, b)
}

pub(super) fn close(
    d: &mut Display<NestedCompositor>,
    s: &mut NestedCompositor,
    windows: [Window; 2],
) {
    let (ids, b) = leave_first(d, s, windows, Stage::Retried);
    disconnect(d, s, b, ids, None);
}
