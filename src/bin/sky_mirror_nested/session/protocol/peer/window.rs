//! 测试客户只持有本连接的代理。帧回调与 Display 屏障使用不同的用户数据和队列。
use super::super::pool_fd;
use super::*;
use smithay::reexports::rustix::fs::{MemfdFlags, memfd_create};
use std::{
    fs::File,
    os::{fd::AsFd, unix::fs::FileExt},
};
use wayland_client::{
    WEnum,
    protocol::{wl_buffer, wl_shm, wl_shm_pool, wl_surface},
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel};

pub struct Window {
    pub root: wl_surface::WlSurface,
    pub shell: xdg_surface::XdgSurface,
    pub top: xdg_toplevel::XdgToplevel,
    shm: wl_shm::WlShm,
    // 保留旧图代理，不能靠 destroy 或复用旧对象号伪造 release。
    pub images: Vec<(wl_buffer::WlBuffer, wl_callback::WlCallback)>,
}

#[derive(Debug, PartialEq)]
enum Configure {
    Bounds(ObjectId, i32, i32),
    Capabilities(ObjectId, Vec<u32>),
    Top(ObjectId, i32, i32, Vec<u32>),
    Surface(ObjectId, u32),
}

#[derive(Default)]
pub(super) struct Events {
    xrgb: Vec<ObjectId>,
    configs: Vec<Configure>,
    releases: Vec<ObjectId>,
    frames: Vec<ObjectId>,
}

struct Frame;
wayland_client::delegate_noop!(Replies: ignore wl_surface::WlSurface);
wayland_client::delegate_noop!(Replies: ignore wl_shm_pool::WlShmPool);

impl Dispatch<wl_callback::WlCallback, Frame> for Replies {
    fn event(
        s: &mut Self,
        cb: &wl_callback::WlCallback,
        _: wl_callback::Event,
        _: &Frame,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        s.windows.frames.push(cb.id());
    }
}

impl Dispatch<wl_shm::WlShm, ()> for Replies {
    fn event(
        s: &mut Self,
        shm: &wl_shm::WlShm,
        event: wl_shm::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_shm::Event::Format {
            format: WEnum::Value(wl_shm::Format::Xrgb8888),
        } = event
        {
            s.windows.xrgb.push(shm.id());
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for Replies {
    fn event(
        s: &mut Self,
        buffer: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        assert!(matches!(event, wl_buffer::Event::Release));
        s.windows.releases.push(buffer.id());
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for Replies {
    fn event(
        s: &mut Self,
        shell: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let xdg_surface::Event::Configure { serial } = event else {
            panic!("{event:?}")
        };
        s.windows
            .configs
            .push(Configure::Surface(shell.id(), serial));
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for Replies {
    fn event(
        s: &mut Self,
        top: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let words = |bytes: Vec<u8>| {
            assert_eq!(bytes.len() % 4, 0);
            bytes
                .chunks_exact(4)
                .map(|b| u32::from_ne_bytes(b.try_into().unwrap()))
                .collect::<Vec<_>>()
        };
        s.windows.configs.push(match event {
            xdg_toplevel::Event::ConfigureBounds { width, height } => {
                Configure::Bounds(top.id(), width, height)
            }
            xdg_toplevel::Event::WmCapabilities { capabilities } => {
                let mut caps = words(capabilities);
                caps.sort_unstable();
                Configure::Capabilities(top.id(), caps)
            }
            xdg_toplevel::Event::Configure {
                width,
                height,
                states,
            } => Configure::Top(top.id(), width, height, words(states)),
            other => panic!("意外的顶层事件: {other:?}"),
        });
    }
}

impl Peer {
    pub(in super::super) fn open_window(&mut self) {
        let (compositor, base) = self.bind();
        let q = self.queue.handle();
        let (name, version) = self.advertised::<wl_shm::WlShm>();
        let shm = self.registry.bind(name, version, &q, ());
        let root = compositor.create_surface(&q, ());
        let shell = base.get_xdg_surface(&root, &q, ());
        let top = shell.get_toplevel(&q, ());
        assert!(top.version() >= 5);
        self.window = Some(Window {
            root,
            shell,
            top,
            shm,
            images: vec![],
        });
    }

    pub(in super::super) fn role(&self) -> &Window {
        self.window.as_ref().unwrap()
    }

    // 严格校验全部实收事件，不能遗弃一次迟到配置作为下一屏障的回复。
    pub(in super::super) fn configuration(&self, active: bool) -> Option<u32> {
        let w = self.role();
        let e = &self.replies.windows;
        assert_eq!(e.xrgb, [w.shm.id()]);
        assert!(e.frames.is_empty());
        if e.configs.is_empty() {
            return None;
        }
        let Some(Configure::Surface(_, serial)) = e.configs.last() else {
            panic!("{:?}", e.configs)
        };
        let states = if active {
            vec![xdg_toplevel::State::Activated as u32]
        } else {
            vec![]
        };
        assert_eq!(
            e.configs,
            [
                Configure::Bounds(w.top.id(), 0, 0),
                Configure::Capabilities(w.top.id(), vec![1, 2, 3, 4]),
                Configure::Top(w.top.id(), 384, 284, states),
                Configure::Surface(w.shell.id(), *serial),
            ]
        );
        Some(*serial)
    }

    // 每图独立 memfd 与池。只准备下一次提交，调用者另过屏障后才 commit。
    pub(in super::super) fn attach_image(&mut self, shade: u8) -> pool_fd::Entry {
        let q = self.queue.handle();
        let w = self.window.as_mut().unwrap();
        assert_eq!(self.replies.windows.xrgb, [w.shm.id()]);
        let file = File::from(memfd_create(c"session-image", MemfdFlags::CLOEXEC).unwrap());
        let size = 384 * 284 * 4;
        file.write_all_at(&vec![shade; size as usize], 0).unwrap();
        let identity = pool_fd::created(&file);
        let pool = w.shm.create_pool(file.as_fd(), size, &q, ());
        let pixel = pool.create_buffer(0, 384, 284, 384 * 4, wl_shm::Format::Xrgb8888, &q, ());
        pool.destroy();
        w.root.attach(Some(&pixel), 0, 0);
        w.root.damage(0, 0, 384, 284);
        let frame = w.root.frame(&q, Frame);
        w.images.push((pixel, frame));
        identity
    }

    pub(in super::super) fn receive_replacement(&mut self, deadline: Instant) {
        self.receive_until(deadline, |r| !r.windows.releases.is_empty());
        self.check_releases(true);
    }

    pub(in super::super) fn check_releases(&self, replaced: bool) {
        let e = &self.replies.windows;
        if replaced {
            assert_eq!(e.releases, [self.role().images[0].0.id()]);
        } else {
            assert!(e.releases.is_empty());
        }
        assert!(e.frames.is_empty());
    }
}
