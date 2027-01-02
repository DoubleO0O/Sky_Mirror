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
pub(super) struct BindSub(pub(super) Arc<OnceLock<WlSubcompositor>>);
impl Dispatch<wl_registry::WlRegistry, BindSub> for ClientEvents {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        bind: &BindSub,
        _: &Connection,
        q: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            if interface == "wl_subcompositor" {
                bind.0.set(registry.bind(name, 1, q, TestPixel)).unwrap();
            } else if interface == "wl_compositor" {
                state.compositor = Some(registry.bind(name, version.min(4), q, ()));
            }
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
    parent: xdg_surface::XdgSurface,
    sub: WlSubcompositor,
    x: wl_surface::WlSurface,
    role: WlSubsurface,
}
impl Tree {
    fn new() -> Self {
        Self::with_frames(false)
    }

    fn with_frames(frames: bool) -> Self {
        let (mut d, mut s) = server();
        s.config.animation.enabled = false;
        let mut c = TestClient::connect_with_frames(&mut d, &mut s, frames);
        let bind = BindSub::default();
        let q = c.queue.handle();
        let _reg = c.conn.display().get_registry(&q, bind.clone());
        let (root, parent, _top) = c.frame_window(&mut d, &mut s);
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
            parent,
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
fn pending_attachment_survives_a_commit_between_roles() {
    let mut t = Tree::new();
    let (image, released) = t.pixels(4, 4, 1);
    t.x.attach(Some(&image), 0, 0);
    t.x.frame(&t.c.queue.handle(), CallbackTag::Frame(87));
    t.role.destroy();
    t.x.commit();
    let role = t.bind(&t.x, &t.root);
    t.root.commit();
    assert!(t.sync().is_empty());
    let child = server_child(t.server_root());
    assert_eq!(content::ready_frames(&child).len(), 1);
    assert_eq!(released.0.load(Ordering::Relaxed), 0);
    role.destroy();
    t.sync();
    assert_eq!(released.0.load(Ordering::Relaxed), 1);
}

// 同一子面换父，先前的请求仍归本面。菜单父抢交不可带出未交图。
// 若裸父后来变成菜单，已交子图应交接给菜单且不得提前释放。
#[test]
fn popup_adoption_transfers_only_committed_child_content() {
    use smithay::backend::renderer::test::DummyRenderer;
    for (bare, unlock) in [(false, false), (true, false), (false, true)] {
        let mut t = Tree::new();
        let q = t.c.queue.handle();
        let menu = t.bare();
        let (image, released) = t.pixels(4, 4, 1);
        let shell = t.c.events.shell.clone().unwrap();
        let pos = shell.create_positioner(&q, ());
        pos.set_size(8, 8);
        pos.set_anchor_rect(0, 0, 1, 1);
        let popup = || {
            let xdg = shell.get_xdg_surface(&menu, &q, ());
            xdg.get_popup(Some(&t.parent), &pos, &q, ())
        };
        let mut role = None;
        if !bare {
            role = Some(popup());
        }
        if bare {
            t.role.destroy();
        }
        t.x.attach(Some(&image), 0, 0);
        t.x.frame(&q, CallbackTag::Frame(92));
        if !bare {
            t.role.destroy();
        }
        let xr = t.bind(&t.x, &menu);
        if bare {
            t.x.commit();
            role = Some(popup());
        }
        menu.commit();
        assert!(t.sync().is_empty());
        menu.attach(Some(&t.c.shm_buffer(8, 8)), 0, 0);
        menu.commit();
        assert!(t.sync().is_empty());
        let draw = |t: &mut Tree| {
            let placements = t.s.current_placements();
            let n = t.s.popup_elements(&mut DummyRenderer, &placements).len();
            t.s.complete_frame(FrameRecipients::new(), Ok(())).unwrap();
            (n, t.sync())
        };
        if !bare {
            assert_eq!(draw(&mut t), (1, vec![]));
            t.x.set_buffer_scale(2);
            t.x.commit();
            // 新倍率还没有对应的提交。父提交或真正解除同步只能采用已交的 2。
            t.x.set_buffer_scale(1);
            if unlock {
                xr.set_desync();
            } else {
                menu.commit();
            }
            assert!(t.sync().is_empty());
        }
        assert_eq!(draw(&mut t), (2, vec![92]));
        let surface = server_child(t.s.xdg_shell_state.popup_surfaces()[0].wl_surface());
        let scale =
            smithay::backend::renderer::utils::with_renderer_surface_state(&surface, |st| {
                st.buffer_scale()
            });
        assert_eq!(scale, Some(if bare { 1 } else { 2 }));
        if !bare {
            t.x.commit();
            if !unlock {
                menu.commit();
            }
            assert!(t.sync().is_empty());
            assert_eq!(draw(&mut t), (2, vec![]));
            assert_eq!(
                smithay::backend::renderer::utils::with_renderer_surface_state(&surface, |st| st
                    .buffer_scale()),
                Some(1)
            );
        }
        assert_eq!(released.0.load(Ordering::Relaxed), 0);
        xr.destroy();
        let _root = t.bind(&t.x, &t.root);
        t.root.commit();
        assert!(t.sync().is_empty());
        assert_eq!(released.0.load(Ordering::Relaxed), 1);
        assert!(content::ready_frames(&server_child(t.server_root())).is_empty());
        role.unwrap().destroy();
        t.sync();
    }
}

// Q 不能穿过已交的中间面直接取 L 的新提交。Q → R → Q 保持 L 活图，
// 即使客户端没有再次 attach，也只能在最后一个读者结束后归还。
#[test]
fn popup_adoption_respects_parent_cut_and_live_descendants() {
    use smithay::backend::renderer::test::DummyRenderer;
    let mut t = Tree::new();
    let q = t.c.queue.handle();
    let menu = t.bare();
    let leaf = t.bare();
    t.role.destroy();
    let mid = t.bind(&t.x, &menu);
    let lr = t.bind(&leaf, &t.x);
    let (a, r) = t.pixels(4, 4, 1);
    let (m, _) = t.pixels(8, 8, 2);
    t.x.attach(Some(&m), 0, 0);
    t.x.commit();
    leaf.attach(Some(&a), 0, 0);
    t.c.request_frames(&leaf, &[93]);
    let shell = t.c.events.shell.clone().unwrap();
    let pos = shell.create_positioner(&q, ());
    pos.set_size(8, 8);
    pos.set_anchor_rect(0, 0, 1, 1);
    let xdg = shell.get_xdg_surface(&menu, &q, ());
    let popup = xdg.get_popup(Some(&t.parent), &pos, &q, ());
    menu.commit();
    assert!(t.sync().is_empty());
    menu.attach(Some(&t.c.shm_buffer(8, 8)), 0, 0);
    let draw = |t: &mut Tree| {
        menu.commit();
        assert!(t.sync().is_empty());
        let placements = t.s.current_placements();
        let n = t.s.popup_elements(&mut DummyRenderer, &placements).len();
        t.s.complete_frame(FrameRecipients::new(), Ok(())).unwrap();
        (n, t.sync())
    };
    assert_eq!(draw(&mut t), (2, vec![]));
    t.x.commit();
    assert_eq!(draw(&mut t), (3, vec![93]));
    mid.destroy();
    let root = t.bind(&t.x, &t.root);
    t.x.attach(Some(&t.c.test_pixel()), 0, 0);
    t.x.commit();
    t.root.commit();
    assert!(t.sync().is_empty());
    assert_eq!(r.0.load(Ordering::Relaxed), 0);
    root.destroy();
    let again = t.bind(&t.x, &menu);
    t.x.attach(Some(&t.c.test_pixel()), 0, 0);
    t.x.commit();
    assert_eq!(draw(&mut t), (3, vec![]));
    assert_eq!(r.0.load(Ordering::Relaxed), 0);
    lr.destroy();
    again.destroy();
    popup.destroy();
    t.sync();
    assert_eq!(r.0.load(Ordering::Relaxed), 1);
}

// 普通面仍持有同一对象时，菜单反复挂图和清空不得累积已闲置的视图。
// 跨面 release 交付没有协议计数保证，这里只检查项目的忙期保护。
#[test]
fn popup_reuses_a_busy_buffer_without_retaining_each_replacement() {
    let mut t = Tree::new();
    let q = t.c.queue.handle();
    let (menu, shell) = t.c.xdg_surface();
    let pos = t.c.events.shell.as_ref().unwrap().create_positioner(&q, ());
    pos.set_size(4, 4);
    pos.set_anchor_rect(0, 0, 1, 1);
    let popup = shell.get_popup(Some(&t.parent), &pos, &q, ());
    menu.commit();
    t.sync();
    let (a, r) = t.pixels(4, 4, 1);
    t.x.attach(Some(&a), 0, 0);
    t.x.commit();
    t.root.commit();
    t.sync();
    let child = server_child(t.server_root());
    menu.attach(Some(&t.c.shm_buffer(4, 4)), 0, 0);
    menu.commit();
    let previous = t.bare();
    let old = t.bind(&previous, &menu);
    for _ in 0..64 {
        previous.attach(Some(&a), 0, 0);
        previous.commit();
        menu.commit();
        previous.attach(None, 0, 0);
        previous.commit();
        menu.commit();
        t.sync();
        assert_eq!(r.0.load(Ordering::Relaxed), 0);
    }
    old.destroy();
    let views = content::retained_views(&child);
    assert!(views <= 1, "{views} idle renderer states");
    // 同一对象改挂另一张面，无 damage，倍率与输入区取自新面。
    let leaf = t.bare();
    let role = t.bind(&leaf, &menu);
    let empty =
        t.c.events
            .compositor
            .as_ref()
            .unwrap()
            .create_region(&q, TestPixel);
    leaf.set_input_region(Some(&empty));
    leaf.set_buffer_scale(2);
    leaf.attach(Some(&a), 0, 0);
    leaf.commit();
    menu.commit();
    t.sync();
    let surface = server_child(t.s.xdg_shell_state.popup_surfaces()[0].wl_surface());
    let size = smithay::backend::renderer::utils::with_renderer_surface_state(&surface, |st| {
        st.surface_size()
    })
    .flatten()
    .unwrap();
    assert_eq!((size.w, size.h), (2, 2));
    assert!(with_states(&surface, |st| !st
        .cached_state
        .get::<SurfaceAttributes>()
        .current()
        .input_region
        .as_ref()
        .unwrap()
        .contains((0, 0))));
    role.destroy();
    empty.destroy();
    t.sync();
    assert_eq!(r.0.load(Ordering::Relaxed), 0);
    assert_eq!(content::retained_views(&child), 1);
    t.role.destroy();
    popup.destroy();
    t.sync();
    assert!(r.0.load(Ordering::Relaxed) > 0);
}

#[path = "popup_txn.rs"]
mod popup_txn;

// 原卸载用例沿用 v1 指针。事务用例在绑定 seat 之前选择 v5，以核对完整帧。
fn popup_child() -> (Tree, wl_surface::WlSurface, WlSubsurface) {
    popup_child_with_size(false, (16, 16))
}

fn popup_child_with_size(
    frames: bool,
    (w, h): (i32, i32),
) -> (Tree, wl_surface::WlSurface, WlSubsurface) {
    let mut t = Tree::with_frames(frames);
    t.c.events.observe_frames = true;
    t.role.destroy();
    t.root.attach(Some(&t.c.shm_buffer(128, 128)), 0, 0);
    t.root.commit();
    t.sync();
    let q = t.c.queue.handle();
    let pos = t.c.events.shell.as_ref().unwrap().create_positioner(&q, ());
    pos.set_size(32, 32);
    pos.set_anchor_rect(12, 13, 1, 1);
    pos.set_anchor(xdg_positioner::Anchor::TopLeft);
    pos.set_gravity(xdg_positioner::Gravity::BottomRight);
    let (menu, shell) = t.c.xdg_surface();
    let _popup = shell.get_popup(Some(&t.parent), &pos, &q, ());
    menu.commit();
    t.sync();
    let role = t.bind(&t.x, &menu);
    t.x.attach(Some(&t.c.shm_buffer(w, h)), 0, 0);
    t.x.commit();
    menu.attach(Some(&t.c.shm_buffer(32, 32)), 0, 0);
    menu.commit();
    t.sync();
    t.s.handle_pointer_motion((21., 22.).into(), 1);
    t.sync();
    let events = &t.c.events.pointer_events;
    let enter = if frames {
        assert!(matches!(events.last(), Some(wl_pointer::Event::Frame)));
        events.iter().rev().nth(1)
    } else {
        events.last()
    };
    assert!(matches!(enter, Some(wl_pointer::Event::Enter { surface, .. }) if surface == &t.x));
    t.c.events.pointer_events.clear();
    t.s.needs_redraw = false;
    (t, menu, role)
}

#[test]
fn popup_child_retry_respects_parent_commit() {
    use smithay::{
        backend::{
            SwapBuffersError::AlreadySwapped,
            renderer::{element::Element, test::DummyRenderer},
        },
        wayland::compositor::{get_parent, is_sync_subsurface},
    };
    use wayland_client::Proxy;

    let (mut t, menu, _role) = popup_child();
    let q = t.c.queue.handle();
    let [popup] = t.s.xdg_shell_state.popup_surfaces() else {
        panic!("应恰有一层弹窗");
    };
    let parent = popup.wl_surface().clone();
    let child = server_child(&parent);
    assert_eq!(child.client().unwrap().id(), t.c.server_id);
    assert!(parent.id().same_client_as(&child.id()));
    assert_eq!(parent.id().protocol_id(), menu.id().protocol_id());
    assert_eq!(child.id().protocol_id(), t.x.id().protocol_id());

    let settle = |t: &mut Tree, expected: &[u32]| {
        assert_eq!(t.sync(), expected);
        assert!(t.sync().is_empty());
        assert_eq!(t.c.events.popup_done, 0);
        assert_eq!(get_parent(&child).as_ref(), Some(&parent));
        assert!(is_sync_subsurface(&child));
    };
    // 仅借读 Smithay 当前帧请求，不从子面的任何队列取走回调。
    let current = || {
        with_states(&child, |st| {
            let mut attrs = st.cached_state.get::<SurfaceAttributes>();
            match attrs.current().frame_callbacks.as_slice() {
                [] => None,
                [cb] => {
                    assert!(cb.is_alive() && cb.id().same_client_as(&child.id()));
                    Some(cb.id())
                }
                _ => panic!("同步子面混入了其他回调"),
            }
        })
    };
    let submit = |t: &mut Tree, expected: Option<&ObjectId>, result| {
        let placements = t.s.current_placements();
        let elements = t.s.popup_elements(&mut DummyRenderer, &placements);
        // 唯一弹层的最前元素就是子面，完全落在输出内，前方没有遮挡。
        let [front, back] = elements.as_slice() else {
            panic!("应恰有子面和弹层父面两个元素");
        };
        assert_eq!(front.id(), &Id::from_wayland_resource(&child));
        assert_eq!(back.id(), &Id::from_wayland_resource(&parent));
        assert_eq!(front.alpha(), 1.0);
        let rect = front.geometry(1.0.into());
        let size = t.s.output_size;
        let output =
            Rectangle::<i32, Physical>::from_size((size.width as i32, size.height as i32).into());
        assert_eq!((rect.size.w, rect.size.h), (16, 16));
        assert!(output.contains_rect(rect));
        assert_eq!(current().as_ref(), expected);
        t.s.complete_frame(FrameRecipients::new(), result)
    };

    settle(&mut t, &[]);
    let a = t.x.frame(&q, CallbackTag::Frame(101));
    t.x.commit();
    settle(&mut t, &[]);
    assert!(current().is_none());
    menu.commit();
    settle(&mut t, &[]);
    let first = current().unwrap();
    assert!(a.is_alive());
    assert_eq!(first.protocol_id(), a.id().protocol_id());
    assert!(matches!(
        submit(&mut t, Some(&first), Err(AlreadySwapped)),
        Err(AlreadySwapped)
    ));
    settle(&mut t, &[]);
    assert_eq!(current().as_ref(), Some(&first));

    // B 已在相同子面提交，父面尚未再次提交。重试只能兑现 A。
    let b = t.x.frame(&q, CallbackTag::Frame(202));
    t.x.commit();
    settle(&mut t, &[]);
    assert!(a.is_alive() && b.is_alive());
    assert_ne!(first.protocol_id(), b.id().protocol_id());
    assert_eq!(current().as_ref(), Some(&first));
    submit(&mut t, Some(&first), Ok(())).unwrap();
    settle(&mut t, &[101]);
    assert!(current().is_none());

    menu.commit();
    settle(&mut t, &[]);
    let second = current().unwrap();
    assert!(b.is_alive());
    assert_eq!(second.protocol_id(), b.id().protocol_id());
    submit(&mut t, Some(&second), Ok(())).unwrap();
    settle(&mut t, &[202]);
    assert!(current().is_none());
    submit(&mut t, None, Ok(())).unwrap();
    settle(&mut t, &[]);
}

#[test]
fn popup_detach_retargets_hover_and_balances_the_next_click() {
    use wl_pointer::Event::{Enter, Leave};
    let (mut t, menu, role) = popup_child();
    role.destroy();
    t.sync();
    assert!(matches!(&t.c.events.pointer_events[..],
        [Leave { surface: old, .. }, Enter { surface, .. }] if old == &t.x && surface == &menu));
    assert!(t.s.needs_redraw);
    t.s.needs_redraw = false;
    t.c.events.pointer_events.clear();
    t.x.destroy();
    t.sync();
    assert!(!t.s.needs_redraw && t.c.events.pointer_events.is_empty());
    next_click(&mut t);
}

fn next_click(t: &mut Tree) {
    use wl_pointer::Event::Button;
    t.s.handle_pointer_button(BTN_LEFT, ButtonState::Pressed, 301);
    t.s.handle_pointer_button(BTN_LEFT, ButtonState::Released, 302);
    t.sync();
    assert!(matches!(
        &t.c.events.pointer_events[..],
        [
            Button {
                time: 301,
                state: wayland_client::WEnum::Value(wl_pointer::ButtonState::Pressed),
                ..
            },
            Button {
                time: 302,
                state: wayland_client::WEnum::Value(wl_pointer::ButtonState::Released),
                ..
            }
        ]
    ));
}

#[test]
fn popup_detach_cancels_held_click_without_forwarding_an_orphan_release() {
    let (mut t, menu, role) = popup_child();
    let p = t.s.seat.get_pointer().unwrap();
    t.s.handle_pointer_button(BTN_LEFT, ButtonState::Pressed, 102);
    t.sync();
    assert!(p.is_grabbed());
    t.c.events.pointer_events.clear();
    role.destroy();
    t.sync();
    assert!(!p.is_grabbed() && t.s.seat_buttons.is_empty());
    assert!(matches!(&t.c.events.pointer_events[..],
        [wl_pointer::Event::Leave { surface: old, .. },
         wl_pointer::Event::Enter {surface, ..}] if old == &t.x && surface == &menu));
    t.c.events.pointer_events.clear();
    t.s.handle_pointer_button(BTN_LEFT, ButtonState::Released, 103);
    t.sync();
    assert!(t.c.events.pointer_events.is_empty());
    next_click(&mut t);
}

#[test]
fn popup_detach_preserves_sibling_grab_but_not_same_surface_recreated_in_batch() {
    use wl_pointer::Event::{Enter, Leave};
    let (mut t, menu, role) = popup_child();
    let sibling = t.bare();
    let other = t.bind(&sibling, &menu);
    other.set_position(24, 24);
    sibling.attach(Some(&t.c.shm_buffer(8, 8)), 0, 0);
    sibling.commit();
    menu.commit();
    t.sync();
    let p = t.s.seat.get_pointer().unwrap();
    t.s.handle_pointer_button(BTN_LEFT, ButtonState::Pressed, 101);
    t.sync();
    assert!(p.is_grabbed());
    t.c.events.pointer_events.clear();
    other.destroy();
    t.sync();
    assert!(p.is_grabbed() && t.c.events.pointer_events.is_empty());
    assert_eq!(t.s.seat_buttons.as_slice(), &[BTN_LEFT]);

    role.destroy();
    let _new = t.bind(&t.x, &menu);
    t.x.attach(Some(&t.c.shm_buffer(16, 16)), 0, 0);
    t.x.commit();
    menu.commit();
    t.sync();
    assert!(!p.is_grabbed() && t.s.seat_buttons.is_empty());
    assert!(matches!(&t.c.events.pointer_events[..],
        [Leave { surface: old, .. }, Enter { surface, .. }] if old == &t.x && surface == &t.x));
    t.c.events.pointer_events.clear();
    t.s.handle_pointer_button(BTN_LEFT, ButtonState::Released, 102);
    t.sync();
    assert!(t.c.events.pointer_events.is_empty());
    next_click(&mut t);
}

#[test]
fn popup_detach_retargets_only_once_after_batch_removal() {
    let (mut t, menu, role) = popup_child();
    let leaf = t.bare();
    let lr = t.bind(&leaf, &t.x);
    leaf.attach(Some(&t.c.shm_buffer(8, 8)), 0, 0);
    leaf.commit();
    t.x.commit();
    menu.commit();
    t.sync();
    assert!(matches!(t.c.events.pointer_events.last(),
        Some(wl_pointer::Event::Enter { surface, .. }) if surface == &leaf));
    t.c.events.pointer_events.clear();
    t.s.needs_redraw = false;
    lr.destroy();
    role.destroy();
    t.x.destroy();
    t.sync();
    assert!(t.s.needs_redraw);
    assert!(matches!(&t.c.events.pointer_events[..],
        [wl_pointer::Event::Leave { surface: old, .. },
         wl_pointer::Event::Enter {surface, ..}] if old == &leaf && surface == &menu));
}

// 卸掉祖先时，起点在该支内要取消；仅目的面消失只撤 offer，
// 不能把静止重判变成又一次拖入或把迟放变成投放。
#[test]
fn popup_detach_distinguishes_drag_origin_from_target() {
    for from_leaf in [false, true] {
        let (mut t, menu, role) = popup_child();
        let leaf = t.bare();
        let _lr = t.bind(&leaf, &t.x);
        leaf.attach(Some(&t.c.shm_buffer(8, 8)), 0, 0);
        leaf.commit();
        t.x.commit();
        menu.commit();
        let device = t.c.bind_data_device();
        t.c.events.accept_copy = true;
        t.sync();
        if !from_leaf {
            t.s.handle_pointer_motion((46., 46.).into(), 2);
            t.sync();
        }
        let origin = if from_leaf {
            leaf.clone()
        } else {
            menu.clone()
        };
        assert!(matches!(t.c.events.pointer_events.last(),
            Some(wl_pointer::Event::Enter { surface, .. }) if surface == &origin));
        t.s.handle_pointer_button(BTN_LEFT, ButtonState::Pressed, 3);
        t.sync();
        let Some(wl_pointer::Event::Button { serial, .. }) = t.c.events.pointer_events.last()
        else {
            panic!("missing drag press");
        };
        device.start_drag(None, &origin, None, *serial);
        t.sync();
        t.s.handle_pointer_motion((21., 22.).into(), 4);
        t.sync();
        let target = t.s.pointer_drag.as_ref().unwrap().target.as_ref().unwrap();
        assert_eq!(
            target.0,
            server_child(&server_child(
                t.s.xdg_shell_state.popup_surfaces()[0].wl_surface()
            ))
        );
        role.destroy();
        t.sync();
        if from_leaf {
            assert!(t.s.pointer_drag.is_none() && t.s.seat_buttons.is_empty());
        } else {
            assert!(t.s.pointer_drag.as_ref().unwrap().target.is_none());
            assert_eq!(t.s.seat_buttons.as_slice(), &[BTN_LEFT]);
        }
        t.s.handle_pointer_button(BTN_LEFT, ButtonState::Released, 5);
        t.sync();
        assert!(!t.c.events.drag_events.contains(&"drop"));
        assert!(t.s.pointer_drag.is_none() && t.s.seat_buttons.is_empty());
    }
}

// 先让弹窗导入叶面，再只迁移中间面。几何提交仍应命中这张图，
// 而真正的 attach（即使复用同一对象）必须拒绝旧纹理。
#[test]
fn popup_texture_follows_the_same_image_across_geometry_changes() {
    use smithay::backend::renderer::test::DummyRenderer;
    use wayland_client::protocol::wl_output;
    for rotate in [false, true] {
        for replace in [true, false] {
            let (mut t, menu, role) = popup_child();
            let leaf = t.bare();
            let _link = t.bind(&leaf, &t.x);
            let (old, releases) = t.pixels(8, 8, 0x00ff00);
            leaf.attach(Some(&old), 0, 0);
            leaf.commit();
            t.x.commit();
            menu.commit();
            t.sync();
            let placements = t.s.current_placements();
            assert_eq!(t.s.popup_elements(&mut DummyRenderer, &placements).len(), 3);
            t.s.complete_frame(FrameRecipients::new(), Ok(())).unwrap();
            t.sync();
            let l = server_child(&server_child(
                t.s.xdg_shell_state.popup_surfaces()[0].wl_surface(),
            ));
            assert!(content::has_popup_texture(&l));
            assert_eq!(releases.0.load(Ordering::Relaxed), 0);
            if !replace {
                old.destroy();
            }
            role.destroy();
            t.sync();
            let _new = t.bind(&t.x, &t.root);
            if replace {
                leaf.attach(Some(&old), 0, 0);
                leaf.damage(0, 0, 8, 8);
                leaf.commit();
            }
            if rotate {
                leaf.set_buffer_transform(wl_output::Transform::_180);
            } else {
                leaf.set_buffer_scale(2);
            }
            leaf.commit();
            t.x.attach(Some(&t.c.shm_buffer(16, 16)), 0, 0);
            t.x.commit();
            t.sync();
            assert!(content::has_popup_texture(&l));
            t.root.commit();
            t.sync();
            assert_eq!(
                content::has_popup_texture(&l),
                !replace,
                "rotate={rotate}, replace={replace}"
            );
            leaf.attach(None, 0, 0);
            leaf.commit();
            t.x.commit();
            t.root.commit();
            t.sync();
            assert!(!content::has_popup_texture(&l));
        }
    }
}

#[test]
fn subsurface_role_rejects_xdg_wrapper_at_creation() {
    for removed in [false, true] {
        let mut t = Tree::new();
        if removed {
            t.role.destroy();
            t.sync();
        }
        let q = t.c.queue.handle();
        let shell = t.c.events.shell.as_ref().unwrap();
        let wm_id = wayland_client::Proxy::id(shell).protocol_id();
        // 不请求 toplevel 或 popup。单独的包装请求就应在原 wm_base 上报错。
        let _invalid = shell.get_xdg_surface(&t.x, &q, ());
        t.c.conn.display().sync(&q, CallbackTag::Barrier(0));
        t.c.conn.flush().unwrap();
        t.d.dispatch_clients(&mut t.s).unwrap();
        t.s.flush_content_pointer();
        let _ = t.d.backend().flush(Some(t.c.server_id.clone()));
        let _ = t.c.conn.prepare_read().unwrap().read();
        let err = t.c.conn.protocol_error().expect("expected role error");
        assert_eq!(err.code, 0);
        assert_eq!(err.object_interface, "xdg_wm_base");
        assert_eq!(err.object_id, wm_id);
        let mut other = TestClient::connect(&mut t.d, &mut t.s);
        let _ok = other.frame_window(&mut t.d, &mut t.s);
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
