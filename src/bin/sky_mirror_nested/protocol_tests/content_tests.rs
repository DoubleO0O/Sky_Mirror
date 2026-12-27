//! 普通内容树走真实 Wayland 分发。每段通过 display.sync 确认请求已处理。
//! 独立绑定子协议的做法取自 #99 的 protocol_tests/subsurfaces.rs。
use super::*;
use smithay::reexports::rustix::fs::{MemfdFlags, memfd_create};
use std::sync::{
    OnceLock,
    atomic::{AtomicUsize, Ordering},
};
use wayland_client::protocol::{
    wl_buffer, wl_subcompositor::WlSubcompositor, wl_subsurface::WlSubsurface,
};

#[derive(Clone, Default)]
struct BindSub(Arc<OnceLock<WlSubcompositor>>);
impl Dispatch<wl_registry::WlRegistry, BindSub> for ClientEvents {
    fn event(
        _: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        bind: &BindSub,
        _: &Connection,
        q: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name, interface, ..
        } = event
            && interface == "wl_subcompositor"
        {
            bind.0.set(registry.bind(name, 1, q, TestPixel)).unwrap();
        }
    }
}

#[derive(Default, Clone)]
struct Releases(Arc<AtomicUsize>);
impl Dispatch<wl_buffer::WlBuffer, Releases> for ClientEvents {
    fn event(
        _: &mut Self,
        _: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        r: &Releases,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_buffer::Event::Release) {
            r.0.fetch_add(1, Ordering::Relaxed);
        }
    }
}
struct Tree {
    d: Display<NestedCompositor>,
    s: NestedCompositor,
    c: TestClient,
    root: wl_surface::WlSurface,
    sub: WlSubcompositor,
    x: wl_surface::WlSurface,
    role: WlSubsurface,
}
impl Tree {
    fn new() -> Self {
        let (mut d, mut s) = server();
        s.config.animation.enabled = false;
        let mut c = TestClient::connect(&mut d, &mut s);
        let bind = BindSub::default();
        let q = c.queue.handle();
        let _reg = c.conn.display().get_registry(&q, bind.clone());
        let (root, _xdg, _top) = c.frame_window(&mut d, &mut s);
        let sub = bind.0.get().unwrap().clone();
        let x = c.events.compositor.as_ref().unwrap().create_surface(&q, ());
        let role = sub.get_subsurface(&x, &root, &q, TestPixel);
        role.set_position(30, 20);
        c.events.seat.as_ref().unwrap().get_pointer(&q, ());
        c.sync_frames(&mut d, &mut s);
        Self {
            d,
            s,
            c,
            root,
            sub,
            x,
            role,
        }
    }
    fn sync(&mut self) -> Vec<u32> {
        self.c.sync_frames(&mut self.d, &mut self.s)
    }
    fn pixels(&self, w: i32, h: i32, rgb: u32) -> (wl_buffer::WlBuffer, Releases) {
        let q = self.c.queue.handle();
        let mut f = std::fs::File::from(memfd_create(c"child", MemfdFlags::CLOEXEC).unwrap());
        f.write_all(&(0xff000000 | rgb).to_le_bytes().repeat((w * h) as usize))
            .unwrap();
        let pool =
            self.c
                .events
                .shm
                .as_ref()
                .unwrap()
                .create_pool(f.as_fd(), 4 * w * h, &q, TestPixel);
        let count = Releases::default();
        let buf = pool.create_buffer(
            0,
            w,
            h,
            4 * w,
            wayland_client::protocol::wl_shm::Format::Xrgb8888,
            &q,
            count.clone(),
        );
        pool.destroy();
        (buf, count)
    }
}

fn server_child(parent: &WlSurface) -> WlSurface {
    smithay::wayland::compositor::get_children(parent)
        .pop()
        .unwrap()
}

impl Tree {
    fn bare(&self) -> wl_surface::WlSurface {
        self.c
            .events
            .compositor
            .as_ref()
            .unwrap()
            .create_surface(&self.c.queue.handle(), ())
    }
    fn bind(&self, s: &wl_surface::WlSurface, p: &wl_surface::WlSurface) -> WlSubsurface {
        self.sub
            .get_subsurface(s, p, &self.c.queue.handle(), TestPixel)
    }
    fn server_root(&self) -> &WlSurface {
        self.s
            .windows
            .values()
            .next()
            .unwrap()
            .toplevel
            .wl_surface()
    }
}

// 父先交不可偷取挂图或帧。角色销毁前仍未提交的挂图属于存活的面。
#[test]
fn adoption_preserves_pending_until_the_child_commits() {
    let mut t = Tree::new();
    t.role.destroy();
    let (old, r) = t.pixels(4, 4, 0);
    let (b, used) = t.pixels(4, 4, 1);
    t.x.attach(Some(&old), 0, 0);
    t.x.frame(&t.c.queue.handle(), CallbackTag::Frame(81));
    let role = t.bind(&t.x, &t.root);
    t.root.commit();
    assert!(t.sync().is_empty());
    assert!(content::ready_frames(&server_child(t.server_root())).is_empty());
    t.x.attach(Some(&b), 0, 0);
    role.destroy();
    let next = t.bind(&t.x, &t.root);
    t.root.commit();
    t.x.commit();
    assert!(t.sync().is_empty());
    assert!(content::ready_frames(&server_child(t.server_root())).is_empty());
    t.root.commit();
    assert!(t.sync().is_empty());
    let ready = content::ready_frames(&server_child(t.server_root()));
    assert_eq!(ready.len(), 1);
    next.destroy();
    t.x.destroy();
    t.sync();
    assert_eq!(r.0.load(Ordering::Relaxed), 0);
    assert_eq!(used.0.load(Ordering::Relaxed), 1);
}

// 裸父先交时只采纳第一幅子图。第二幅必须等下一次直接父提交。
#[test]
fn adoption_observes_the_last_real_parent_cut() {
    for committed in [true, false] {
        let mut t = Tree::new();
        let mid = t.bare();
        t.role.destroy();
        let leaf = t.bare();
        let lr = t.bind(&leaf, &mid);
        let (a, ra) = t.pixels(4, 4, 1);
        let (b, rb) = t.pixels(4, 4, 2);
        let (m, rm) = t.pixels(8, 8, 3);
        leaf.attach(Some(&a), 0, 0);
        t.c.request_frames(&leaf, &[81]);
        mid.attach(Some(&m), 0, 0);
        mid.frame(&t.c.queue.handle(), CallbackTag::Frame(82));
        let (pending, rp) = t.pixels(6, 6, 4);
        if committed {
            mid.commit();
            // 已交 82 和未交 83 在接入时必须分开保存。
            mid.attach(Some(&pending), 0, 0);
            mid.frame(&t.c.queue.handle(), CallbackTag::Frame(83));
        }
        let mr = t.bind(&mid, &t.root);
        leaf.attach(Some(&b), 0, 0);
        t.c.request_frames(&leaf, &[84]);
        t.root.commit();
        assert!(t.sync().is_empty());
        let middle = server_child(t.server_root());
        let child = server_child(&middle);
        let first = usize::from(committed);
        assert_eq!(content::ready_frames(&middle).len(), first);
        assert_eq!(content::ready_frames(&child).len(), first);
        assert_eq!(ra.0.load(Ordering::Relaxed), 1 - first);
        assert_eq!(rm.0.load(Ordering::Relaxed), 0);
        assert_eq!(rp.0.load(Ordering::Relaxed), 0);
        mid.commit();
        t.root.commit();
        assert!(t.sync().is_empty());
        assert_eq!(content::ready_frames(&middle).len(), 1);
        assert_eq!(rm.0.load(Ordering::Relaxed), first);
        assert_eq!(content::ready_frames(&child).len(), 2 - first);
        assert_eq!(ra.0.load(Ordering::Relaxed), 1);
        lr.destroy();
        mr.destroy();
        t.sync();
        assert_eq!(rb.0.load(Ordering::Relaxed), 1);
        assert_eq!(rm.0.load(Ordering::Relaxed), 1);
        assert_eq!(rp.0.load(Ordering::Relaxed), first);
    }
}

// 断链只撤失父的角色。仍有直接父的叶面可以更新或清空，无须重交。
// 新附件未提交时必须保留旧图，下一次真实提交仍须带上积累的帧请求。
#[test]
fn detached_leaf_keeps_real_commits_and_ignores_pending_images() {
    for (remove, submit) in [(false, true), (true, true), (false, false)] {
        let mut t = Tree::new();
        let l = t.bare();
        let g = t.bare();
        let lr = t.bind(&l, &t.x);
        let gr = t.bind(&g, &l);
        let (a, ra) = t.pixels(4, 4, 1);
        let (b, rb) = t.pixels(4, 4, 2);
        let (fresh, _) = t.pixels(4, 4, 3);
        g.attach(Some(&a), 0, 0);
        t.c.request_frames(&g, &[81]);
        l.commit();
        t.x.commit();
        t.root.commit();
        assert!(t.sync().is_empty());
        let leaf = server_child(&server_child(&server_child(t.server_root())));
        t.role.destroy();
        t.x.destroy();
        lr.destroy();
        t.sync();
        t.s.needs_redraw = false;
        g.attach((!remove).then_some(&b), 0, 0);
        g.frame(&t.c.queue.handle(), CallbackTag::Frame(82));
        if submit {
            g.commit();
        }
        l.commit();
        assert!(t.sync().is_empty());
        assert!(!t.s.needs_redraw);
        let _new = t.bind(&l, &t.root);
        l.attach(Some(&t.c.test_pixel()), 0, 0);
        l.commit();
        t.root.commit();
        assert!(t.sync().is_empty());
        assert_eq!(ra.0.load(Ordering::Relaxed), usize::from(submit));
        assert_eq!(rb.0.load(Ordering::Relaxed), 0);
        g.attach(Some(&fresh), 0, 0);
        t.c.request_frames(&g, &[83]);
        l.commit();
        t.root.commit();
        assert!(t.sync().is_empty());
        assert_eq!(rb.0.load(Ordering::Relaxed), usize::from(submit && !remove));
        // 仅核同一面已具备的队列顺序。这里不模拟宿主显示。
        for cb in content::ready_frames(&leaf) {
            cb.done(42);
        }
        assert_eq!(t.sync(), [81, 82, 83]);
        gr.destroy();
        t.sync();
    }
}

#[test]
fn shared_buffer_waits_for_final_user() {
    let mut t = Tree::new();
    let (b, releases) = t.pixels(40, 24, 0x00ff00);
    // 相同对象重复挂到根，另有同步子面在使用。任一次替换都不能提前允许覆写。
    for surface in [&t.root, &t.x, &t.root] {
        surface.attach(Some(&b), 0, 0);
        surface.commit();
    }
    t.sync();
    assert_eq!(releases.0.load(Ordering::Relaxed), 0);
    t.root.attach(None, 0, 0);
    t.root.commit();
    t.sync();
    assert_eq!(releases.0.load(Ordering::Relaxed), 0);
    t.role.destroy();
    t.sync();
    assert_eq!(releases.0.load(Ordering::Relaxed), 1);
    t.x.destroy();
    t.sync();
    assert_eq!(releases.0.load(Ordering::Relaxed), 1);
}

#[test]
fn only_effective_updates_wake_the_host() {
    let mut t = Tree::new();
    let (b, _) = t.pixels(40, 24, 0x00ff00);
    t.s.needs_redraw = false;
    t.x.attach(Some(&b), 0, 0);
    t.c.request_frames(&t.x, &[81]);
    assert!(t.sync().is_empty());
    assert!(!t.s.needs_redraw);
    t.root.commit();
    t.sync();
    assert!(t.s.needs_redraw);
    t.s.needs_redraw = false;
    t.role.set_desync();
    t.x.attach(None, 0, 0);
    t.x.commit();
    assert!(t.sync().is_empty());
    assert!(t.s.needs_redraw);
    t.s.needs_redraw = false;
    t.role.destroy();
    t.sync();
    assert!(t.s.needs_redraw);
}

#[test]
fn grandchild_commits_stop_at_the_parent_update() {
    // L1 → P1 → L2 → R1。仅 L1 可随 P1 生效，L2 仍等下一次直接父提交。
    let mut t = Tree::new();
    let q = t.c.queue.handle();
    let leaf =
        t.c.events
            .compositor
            .as_ref()
            .unwrap()
            .create_surface(&q, ());
    let _r = t.sub.get_subsurface(&leaf, &t.x, &q, TestPixel);
    let (first, a) = t.pixels(8, 8, 0xff0000);
    let (second, b) = t.pixels(8, 8, 0x00ff00);
    leaf.attach(Some(&first), 0, 0);
    leaf.commit();
    t.x.commit();
    leaf.attach(Some(&second), 0, 0);
    leaf.commit();
    t.root.commit();
    t.sync();
    assert_eq!(a.0.load(Ordering::Relaxed), 0);
    t.root.commit();
    t.sync();
    assert_eq!(a.0.load(Ordering::Relaxed), 0);
    t.x.commit();
    t.root.commit();
    t.sync();
    assert_eq!(a.0.load(Ordering::Relaxed), 1);
    assert_eq!(b.0.load(Ordering::Relaxed), 0);
    leaf.destroy();
    t.sync();
    assert_eq!(b.0.load(Ordering::Relaxed), 1);
}

#[test]
fn repeated_unlatched_images_release_superseded_shm() {
    let mut t = Tree::new();
    let mut counts = Vec::new();
    for _ in 0..16 {
        let (buf, r) = t.pixels(4, 4, 0);
        t.x.attach(Some(&buf), 0, 0);
        t.x.commit();
        counts.push(r);
    }
    t.sync();
    assert!(
        counts[..15]
            .iter()
            .all(|r| r.0.load(Ordering::Relaxed) == 1)
    );
    assert_eq!(counts[15].0.load(Ordering::Relaxed), 0);
}

#[test]
fn superseding_a_parent_retires_only_unreachable_descendant_images() {
    // R 暂停，P 与可选的 M 每轮都提交，合并被替代的依赖，所有帧请求仍有序。
    for (extra, frames) in [(false, true), (true, false), (true, true)] {
        let mut t = Tree::new();
        let q = t.c.queue.handle();
        let make = || {
            t.c.events
                .compositor
                .as_ref()
                .unwrap()
                .create_surface(&q, ())
        };
        let mid = make();
        let leaf = make();
        let _m = t.sub.get_subsurface(&mid, &t.x, &q, TestPixel);
        let _l = t
            .sub
            .get_subsurface(&leaf, if extra { &mid } else { &t.x }, &q, TestPixel);
        let mut counts = Vec::new();
        for i in 0..64 {
            let (b, r) = t.pixels(4, 4, i);
            leaf.attach(Some(&b), 0, 0);
            if frames {
                leaf.frame(&q, CallbackTag::Frame(i + 1));
            }
            leaf.commit();
            if extra {
                mid.commit();
            }
            t.x.commit();
            assert!(t.sync().is_empty());
            counts.push(r);
        }
        assert_eq!(
            counts
                .iter()
                .map(|r| r.0.load(Ordering::Relaxed))
                .sum::<usize>(),
            63
        );
        assert_eq!(counts.last().unwrap().0.load(Ordering::Relaxed), 0);
        t.root.commit();
        assert!(t.sync().is_empty());
        let root = t.s.windows.values().next().unwrap().toplevel.wl_surface();
        let child = |s: &WlSurface| smithay::wayland::compositor::get_children(s).pop().unwrap();
        let x = child(root);
        let leaf = if extra { child(&child(&x)) } else { child(&x) };
        let requests = content::ready_frames(&leaf);
        assert_eq!(requests.len(), if frames { 64 } else { 0 });
        for cb in requests {
            cb.done(42);
        }
        assert_eq!(
            t.sync(),
            if frames {
                (1..=64).collect()
            } else {
                Vec::new()
            }
        );
    }
}

#[test]
fn empty_role_does_not_change_root_input() {
    let mut t = Tree::new();
    let q = t.c.queue.handle();
    let at = (50., 35.).into();
    assert!(t.s.surface_under(at).is_some());
    let empty =
        t.c.events
            .compositor
            .as_ref()
            .unwrap()
            .create_region(&q, TestPixel);
    t.root.set_input_region(Some(&empty));
    empty.destroy();
    t.root.commit();
    t.sync();
    assert!(t.s.surface_under(at).is_none());
    t.role.destroy();
    t.sync();
    assert!(t.s.surface_under(at).is_none());
    let _new_role = t.sub.get_subsurface(&t.x, &t.root, &q, TestPixel);
    t.sync();
    assert!(t.s.surface_under(at).is_none());
    t.root.set_input_region(None);
    t.root.commit();
    t.sync();
    assert!(t.s.surface_under(at).is_some());
}

#[test]
fn orphaned_role_releases_committed_image_on_teardown() {
    for parent_dies in [false, true] {
        let mut t = Tree::new();
        let q = t.c.queue.handle();
        let leaf =
            t.c.events
                .compositor
                .as_ref()
                .unwrap()
                .create_surface(&q, ());
        let role = t.sub.get_subsurface(&leaf, &t.x, &q, TestPixel);
        let (buf, r) = t.pixels(8, 8, 0xff0000);
        leaf.attach(Some(&buf), 0, 0);
        leaf.commit();
        t.x.commit();
        t.root.commit();
        t.sync();
        assert_eq!(r.0.load(Ordering::Relaxed), 0);
        if parent_dies {
            t.x.destroy();
        } else {
            t.role.destroy();
        }
        t.sync();
        if parent_dies {
            assert_eq!(r.0.load(Ordering::Relaxed), 1);
        }
        role.destroy();
        t.sync();
        assert_eq!(r.0.load(Ordering::Relaxed), 1);
        leaf.destroy();
        t.sync();
        assert_eq!(r.0.load(Ordering::Relaxed), 1);
    }
}
