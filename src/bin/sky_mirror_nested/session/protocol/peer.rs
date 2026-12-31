//! 客户端只送自己的请求并读本端响应，不借服务端派发或刷写。

use smithay::reexports::rustix::event::{PollFd, PollFlags, Timespec, poll};
use std::{
    io::Read,
    os::unix::net::UnixStream,
    path::Path,
    time::{Duration, Instant},
};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle,
    backend::ObjectId,
    protocol::{wl_callback, wl_compositor::WlCompositor, wl_registry},
};
use wayland_protocols::xdg::shell::client::xdg_wm_base::{self, XdgWmBase};

mod window;

#[derive(Default)]
struct Replies {
    globals: Vec<(u32, String, u32)>,
    done: Vec<(&'static str, ObjectId)>,
    windows: window::Events,
}

impl Dispatch<wl_registry::WlRegistry, ()> for Replies {
    fn event(
        state: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            state.globals.push((name, interface, version));
        }
    }
}

impl Dispatch<wl_callback::WlCallback, &'static str> for Replies {
    fn event(
        state: &mut Self,
        callback: &wl_callback::WlCallback,
        event: wl_callback::Event,
        tag: &&'static str,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        assert!(matches!(event, wl_callback::Event::Done { .. }));
        state.done.push((*tag, callback.id()));
    }
}

wayland_client::delegate_noop!(Replies: ignore WlCompositor);

impl Dispatch<XdgWmBase, ()> for Replies {
    fn event(
        _: &mut Self,
        _: &XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        panic!("意外的 shell 事件: {event:?}");
    }
}

/// 每条连接有自己的事件队列、创建序列和最终 EOF 观察端。
pub(super) struct Peer {
    pub(super) window: Option<window::Window>,
    connection: Connection,
    queue: EventQueue<Replies>,
    observer: UnixStream,
    registry: wl_registry::WlRegistry,
    replies: Replies,
    sent: Vec<(&'static str, ObjectId)>,
}

impl Peer {
    pub(super) fn connect(path: &Path) -> Self {
        let observer = UnixStream::connect(path).unwrap();
        let connection = Connection::from_socket(observer.try_clone().unwrap()).unwrap();
        let queue = connection.new_event_queue();
        let registry = connection.display().get_registry(&queue.handle(), ());
        Self {
            window: None,
            connection,
            queue,
            observer,
            registry,
            replies: Replies::default(),
            sent: vec![],
        }
    }

    fn advertised<P: Proxy>(&self) -> (u32, u32) {
        let interface = P::interface();
        let (name, _, version) = self
            .replies
            .globals
            .iter()
            .find(|(_, global, _)| global == interface.name)
            .expect("未收到所需全局对象");
        (*name, (*version).min(interface.version))
    }

    pub(super) fn bind(&self) -> (WlCompositor, XdgWmBase) {
        assert_eq!(self.replies.done.len(), 1);
        let q = self.queue.handle();
        let (name, version) = self.advertised::<WlCompositor>();
        let compositor = self
            .registry
            .bind::<WlCompositor, _, _>(name, version, &q, ());
        let (name, version) = self.advertised::<XdgWmBase>();
        let shell = self.registry.bind::<XdgWmBase, _, _>(name, version, &q, ());
        (compositor, shell)
    }

    pub(super) fn send(&mut self, tag: &'static str) {
        self.quiet();
        let callback = self.connection.display().sync(&self.queue.handle(), tag);
        self.sent.push((tag, callback.id()));
        self.connection.flush().unwrap();
    }

    fn readable(&self, delay: Duration) -> bool {
        let mut fds = [PollFd::new(&self.connection, PollFlags::IN)];
        poll(&mut fds, Some(&Timespec::try_from(delay).unwrap())).unwrap() != 0
    }

    pub(super) fn quiet(&mut self) {
        self.queue.dispatch_pending(&mut self.replies).unwrap();
        assert_eq!(self.replies.done, self.sent);
        assert!(!self.readable(Duration::ZERO), "客户端仍有未消费事件");
    }

    // 只能在服务端资源仍活、没有下一轮派发或额外刷写时调用。
    pub(super) fn receive(&mut self, deadline: Instant) {
        self.receive_until(deadline, |_| true);
    }

    // 新图的 release 与 sync 可以分包。始终沿用发请求前的期限，只从本端读取。
    fn receive_until(&mut self, deadline: Instant, ready: impl Fn(&Replies) -> bool) {
        while self.replies.done.len() < self.sent.len() || !ready(&self.replies) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if self.replies.done == self.sent && !ready(&self.replies) {
                assert!(
                    !remaining.is_zero() && self.readable(remaining),
                    "B2 已收到同步回复，缺少 B1.release"
                );
            } else {
                assert!(
                    !remaining.is_zero() && self.readable(remaining),
                    "未收到 {:?}",
                    self.sent.last()
                );
            }
            let reader = self.queue.prepare_read().expect("已有未派发事件");
            reader.read().unwrap();
            self.queue.dispatch_pending(&mut self.replies).unwrap();
        }
        self.quiet();
        if self.sent.len() == 1 {
            self.advertised::<WlCompositor>();
            self.advertised::<XdgWmBase>();
        }
    }

    // 两场有窗退出都须实证尾回复尚未到达，只有已提交 B2 的场景才应见 B1.release。
    pub(super) fn check_window_tail(&mut self, replaced: bool) {
        self.queue.dispatch_pending(&mut self.replies).unwrap();
        assert!(self.window.is_some());
        assert_eq!(self.sent.last().unwrap().0, "B-tail");
        assert_eq!(self.replies.done, self.sent[..self.sent.len() - 1]);
        self.check_releases(replaced);
        assert!(!self.readable(Duration::ZERO), "B-tail 在退出刷写前已到达");
    }

    pub(super) fn before_exit_flush(&mut self) {
        if self.window.is_some() {
            return self.check_window_tail(true);
        }
        self.queue.dispatch_pending(&mut self.replies).unwrap();
        assert_eq!(self.sent.last().unwrap().0, "B3");
        assert_eq!(self.replies.done, self.sent[..2]);
        assert!(!self.readable(Duration::ZERO), "B3 在退出刷写前已到达");
    }

    // 只有服务端所有者已销毁、业务事件已读尽后，观察副本才读唯一一个字节。
    pub(super) fn eof(mut self) {
        self.observer.set_nonblocking(false).unwrap();
        self.observer
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        assert_eq!(self.observer.read(&mut [0]).unwrap(), 0, "有残留协议字节");
    }
}
