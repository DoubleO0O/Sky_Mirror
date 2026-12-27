//! 普通顶层的内容子面。Smithay 持有父子关系，位置和上下顺序随直接父提交。
//! 每个面只保存自己的提交、挂图和相对层次，不维护另一棵窗口树。
use super::*;
use smithay::{
    backend::renderer::{buffer_has_alpha, utils::Buffer},
    reexports::wayland_server::protocol::wl_surface,
    wayland::compositor::{
        RegionAttributes, SubsurfaceCachedState, TraversalAction, get_children, get_parent,
        is_sync_subsurface, with_surface_tree_downward,
    },
};
use std::{
    cell::RefCell,
    rc::{Rc, Weak},
};

/// 根和内容子面的同一个忙缓冲共用 Smithay 的析构释放，最后一份结束才排队。
pub(super) struct Lease(Rc<Buffer>);
impl std::ops::Deref for Lease {
    type Target = WlBuffer;
    fn deref(&self) -> &WlBuffer {
        &self.0
    }
}
impl Lease {
    pub(super) fn release(self) -> bool {
        Rc::strong_count(&self.0) == 1
    }
}
#[derive(Default)]
pub(super) struct Buffers(HashMap<ObjectId, Weak<Buffer>>);
impl Buffers {
    pub(super) fn acquire(&mut self, b: WlBuffer) -> Lease {
        let weak = self.0.entry(b.id()).or_default();
        Lease(weak.upgrade().unwrap_or_else(|| {
            let held = Rc::new(Buffer::with_implicit(b));
            *weak = Rc::downgrade(&held);
            held
        }))
    }
    pub(super) fn forget(&mut self, b: &WlBuffer) {
        self.0.remove(&b.id());
    }
}

#[derive(Default)]
struct Properties {
    scale: i32,
    transform: Transform,
    input: Option<RegionAttributes>,
    opaque: Option<RegionAttributes>,
}
impl Properties {
    fn from(a: &SurfaceAttributes) -> Self {
        Self {
            scale: a.buffer_scale,
            transform: a.buffer_transform.into(),
            input: a.input_region.clone(),
            opaque: a.opaque_region.clone(),
        }
    }
}
#[derive(Default)]
pub(super) struct Root {
    accepted: Properties,
    next: Option<Properties>,
    solid: bool,
}
impl Root {
    pub(super) fn update(&mut self, attrs: &SurfaceAttributes, waiting: bool) {
        let props = Properties::from(attrs);
        if waiting {
            self.next = Some(props);
        } else {
            self.next = None;
            self.accepted = props;
        }
    }
    pub(super) fn uploaded(&mut self, solid: bool) {
        self.solid = solid;
        self.accepted = self.next.take().unwrap_or_default();
    }
}

#[derive(Default, Clone, Copy)]
struct Placement {
    offset: Point<i32, Logical>,
    depth: i64,
}

/// 尚未 wl_surface.commit 的挂载不拥有 release，已提交的挂载由 Lease 唯一管理。
#[derive(Default)]
struct Node {
    position: Placement,
    queued_position: Option<Placement>,
    attach: Option<BufferAssignment>,
    frames: Vec<WlCallback>,
    pending: Option<Option<Lease>>,
    cached: Option<Properties>,
    waiting: Vec<WlCallback>,
    current: Properties,
    image: Option<Lease>,
    texture: Option<GlesTexture>,
    solid: bool,
    ready: Vec<WlCallback>,
}
type Local = Rc<RefCell<Node>>;
fn node(s: &WlSurface) -> Local {
    with_states(s, |st| st.data_map.get_or_insert(Local::default).clone())
}

pub(super) fn root_of(s: &WlSurface) -> WlSurface {
    let mut root = s.clone();
    while let Some(p) = get_parent(&root) {
        root = p;
    }
    root
}

/// 0.7 的 place_above/below 直接改变树序，position 又可能先随 desync 子提交更新。
/// 仅在直接父真的 commit 时取一次带父占位的顺序。同步父还要等祖先生效。
fn latch_children(parent: &WlSurface) {
    if get_children(parent).is_empty() {
        return;
    }
    let mut layers = Vec::new();
    with_surface_tree_downward(
        parent,
        (),
        |s, _, _| {
            if s == parent {
                TraversalAction::DoChildren(())
            } else {
                TraversalAction::SkipChildren
            }
        },
        |s, st, _| {
            let offset = st
                .cached_state
                .get::<SubsurfaceCachedState>()
                .pending()
                .location;
            layers.push((s.clone(), offset));
        },
        |_, _, _| true,
    );
    let Some(mid) = layers.iter().position(|(s, _)| s == parent) else {
        return;
    };
    for (i, (s, offset)) in layers.into_iter().enumerate() {
        if s != *parent {
            node(&s).borrow_mut().queued_position = Some(Placement {
                offset,
                depth: i as i64 - mid as i64,
            });
        }
    }
}

impl NestedCompositor {
    pub(super) fn content_root(&self, s: &WlSurface) -> Option<WindowId> {
        self.surface_to_window.get(&root_of(s).id()).copied()
    }

    /// 0.7 在同步父提交时也会取未提交的子 pending。仅在真实子请求边界接管
    /// 两种一次性资源，其他客户端协议和菜单仍原样委派。
    pub(super) fn content_pending(&self, s: &WlSurface) {
        if get_parent(s).is_none() || self.content_root(s).is_none() {
            return;
        }
        let local = node(s);
        let mut n = local.borrow_mut();
        with_states(s, |states| {
            let mut guard = states.cached_state.get::<SurfaceAttributes>();
            let a = guard.pending();
            if a.buffer.is_some() {
                n.attach = a.buffer.take();
            }
            n.frames.append(&mut a.frame_callbacks);
        });
    }

    pub(super) fn content_commit(&mut self, s: &WlSurface) {
        if self.content_root(s).is_none() {
            return;
        }
        latch_children(s);
        if self.surface_to_window.contains_key(&s.id()) {
            return;
        }
        self.content_pending(s);
        let local = node(s);
        let mut n = local.borrow_mut();
        let n = &mut *n;
        if let Some(b) = n.attach.take() {
            n.pending = Some(match b {
                BufferAssignment::NewBuffer(b) => Some(self.buffers.acquire(b)),
                BufferAssignment::Removed => None,
            });
        }
        n.cached = Some(with_states(s, |st| {
            Properties::from(st.cached_state.get::<SurfaceAttributes>().pending())
        }));
        n.waiting.append(&mut n.frames);
    }

    /// 生效事务只从不受同步祖先约束的提交开始。遇到独立 desync 分支
    /// 不跨过去取其孙面的状态。set_desync 解开最后约束时也要兑现已有缓存。
    pub(super) fn apply_content(&mut self, s: &WlSurface, unlock: bool) {
        let mut invalid = Vec::new();
        let mut changed = false;
        self.apply_branch(s, unlock, &mut invalid, &mut changed);
        if changed {
            self.needs_redraw = true;
            self.content_changed(&invalid);
        }
    }

    fn apply_branch(
        &self,
        s: &WlSurface,
        unlock: bool,
        invalid: &mut Vec<WlSurface>,
        changed: &mut bool,
    ) {
        if get_parent(s).is_some() {
            let local = node(s);
            let mut n = local.borrow_mut();
            let n = &mut *n;
            if let Some(props) = n.cached.take() {
                n.current = props;
                n.ready.append(&mut n.waiting);
                if let Some(b) = n.pending.take() {
                    if b.is_none() {
                        invalid.push(s.clone());
                    }
                    n.image = b;
                    n.texture = None;
                }
                *changed = true;
            }
        }
        for child in get_children(s) {
            let sync = is_sync_subsurface(&child);
            if !unlock || !sync {
                let local = node(&child);
                let mut n = local.borrow_mut();
                if let Some(pos) = n.queued_position.take() {
                    n.position = pos;
                    *changed = true;
                }
            }
            if sync != unlock {
                self.apply_branch(&child, unlock, invalid, changed);
            }
        }
    }

    pub(super) fn detached_content(&mut self, s: &WlSurface) {
        let local = node(s);
        let mut n = local.borrow_mut();
        // 同父重建不能沿用旧图或抓取。已请求的回调归仍存活的 wl_surface。
        let mut ready = std::mem::take(&mut n.ready);
        ready.append(&mut n.waiting);
        let frames = std::mem::take(&mut n.frames);
        *n = Node {
            ready,
            frames,
            ..Default::default()
        };
        drop(n);
        self.needs_redraw = true;
        self.content_changed(std::slice::from_ref(s));
    }

    fn content_changed(&mut self, _: &[WlSurface]) {}
}

pub(super) fn forget_surface(s: &WlSurface) {
    if let Some(local) = with_states(s, |st| st.data_map.get::<Local>().cloned()) {
        *local.borrow_mut() = Node::default();
    }
}

pub(super) fn pending_request(request: &wl_surface::Request) -> bool {
    matches!(
        request,
        wl_surface::Request::Attach { .. } | wl_surface::Request::Frame { .. }
    )
}
