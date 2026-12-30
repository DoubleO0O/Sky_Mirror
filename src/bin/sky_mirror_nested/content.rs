//! 普通顶层的内容子面。Smithay 持有父子关系，位置和上下顺序随直接父提交。
//! 每个面只保存自己的提交、挂图和相对层次，不维护另一棵窗口树。
use super::*;
use smithay::{
    backend::renderer::{
        buffer_dimensions, buffer_has_alpha,
        utils::{RendererSurfaceState, on_commit_buffer_handler, with_renderer_surface_state},
    },
    reexports::wayland_server::protocol::wl_surface,
    wayland::compositor::{
        RegionAttributes, SUBSURFACE_ROLE, SubsurfaceCachedState, TraversalAction, get_children,
        get_parent, get_role, is_sync_subsurface, with_surface_tree_downward,
    },
};
use std::{
    cell::RefCell,
    rc::{Rc, Weak},
};

/// 共享的 SHM 可能仍由普通树读取。菜单临时退图时保存原持有者，
/// 同一对象再次使用时交还给渲染器，避免每次换图创建独立的释放责任。
struct Busy {
    buffer: WlBuffer,
    renderers: RefCell<Vec<RendererSurfaceState>>,
}
impl Drop for Busy {
    fn drop(&mut self) {
        if self.renderers.get_mut().is_empty() {
            self.buffer.release();
        }
    }
}
pub(super) struct Lease(Rc<Busy>);
impl std::ops::Deref for Lease {
    type Target = WlBuffer;
    fn deref(&self) -> &WlBuffer {
        &self.0.buffer
    }
}
impl Lease {
    pub(super) fn release(self) -> bool {
        Rc::strong_count(&self.0) == 1
    }
}
#[derive(Default)]
pub(super) struct Buffers(HashMap<ObjectId, Weak<Busy>>);
impl Buffers {
    pub(super) fn acquire(&mut self, b: WlBuffer) -> Lease {
        let weak = self.0.entry(b.id()).or_default();
        Lease(weak.upgrade().unwrap_or_else(|| {
            let busy = Rc::new(Busy {
                buffer: b,
                renderers: RefCell::new(Vec::new()),
            });
            *weak = Rc::downgrade(&busy);
            busy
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
    pub(super) fn custom_input(&self) -> bool {
        let custom =
            |p: &Properties| p.input.is_some() || p.scale > 1 || p.transform != Transform::Normal;
        custom(&self.accepted) || self.next.as_ref().is_some_and(custom)
    }
    pub(super) fn uploaded(&mut self, solid: bool) {
        self.solid = solid;
        if let Some(props) = self.next.take() {
            self.accepted = props;
        }
    }
}

#[derive(Default, Clone, Copy)]
struct Placement {
    offset: Point<i32, Logical>,
    depth: i64,
}

/// 本地提交序号只用于截断同步队列。直接父提交之后的新图不得借旧父提交生效。
struct Update {
    serial: u64,
    locked: bool,
    attach: Option<Option<Lease>>,
    props: Properties,
    frames: Vec<WlCallback>,
}

// 同图变换和换图都要更新 Smithay 的视图，只有换图会使已导入的纹理失效。
#[derive(Default, PartialEq)]
enum PopupUpdate {
    #[default]
    Clean,
    Geometry,
    Buffer,
}

/// 尚未 wl_surface.commit 的挂载不拥有 release，已提交的挂载由 Lease 唯一管理。
#[derive(Default)]
struct Node {
    position: Placement,
    queued_position: std::collections::VecDeque<(u64, Placement)>,
    generation: Rc<()>,
    // 仅断链时需要显式模式，Smithay 会把已无父面的旧同步位继续传下去。
    desync: bool,
    attach: Option<BufferAssignment>,
    frames: Vec<WlCallback>,
    cached: std::collections::VecDeque<Update>,
    current: Properties,
    image: Option<Lease>,
    popup_update: PopupUpdate,
    texture: Option<GlesTexture>,
    uploading: Option<Properties>,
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

impl Update {
    // 保留后一次状态和先前尚未被替换的图。合并时旧回调必须在前。
    fn inherit(&mut self, mut old: Self) {
        self.attach = self.attach.take().or(old.attach);
        old.frames.append(&mut self.frames);
        self.frames = old.frames;
    }
}

/// 父更新被合并后，相邻两次父提交之间不再存在可见边界。只有两段各自
/// 采纳了不同子更新时才向下合并。更早的父、尚未被采纳的后续子提交均不动。
fn fold_dependency(s: &WlSurface, old: u64, new: u64) {
    let local = node(s);
    let mut n = local.borrow_mut();
    let Some(index) = n.queued_position.iter().position(|(i, _)| *i == old) else {
        return;
    };
    let prior = index
        .checked_sub(1)
        .map(|i| n.queued_position[i].0)
        .unwrap_or(0);
    n.queued_position.remove(index);
    let Some(i) = n.cached.partition_point(|u| u.serial <= old).checked_sub(1) else {
        return;
    };
    if n.cached[i].serial <= prior || n.cached.get(i + 1).is_none_or(|u| u.serial > new) {
        return;
    }
    let dropped = n.cached.remove(i).unwrap();
    let old = dropped.serial;
    let new = n.cached[i].serial;
    n.cached[i].inherit(dropped);
    drop(n);
    for child in get_children(s) {
        fold_dependency(&child, old, new);
    }
}

/// 0.7 的 place_above/below 直接改变树序，position 又可能先随 desync 子提交更新。
/// 仅在直接父真的 commit 时取一次带父占位的顺序。同步父还要等祖先生效。
fn latch_children(parent: &WlSurface, serial: u64, replaced: Option<u64>) {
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
            if let Some(old) = replaced {
                fold_dependency(&s, old, serial);
            }
            let local = node(&s);
            let mut n = local.borrow_mut();
            if let Some(u) = n.cached.back_mut() {
                u.locked = true;
            }
            n.queued_position.push_back((
                serial,
                Placement {
                    offset,
                    depth: i as i64 - mid as i64,
                },
            ));
        }
    }
}

// 到真实父链的末端为止。无父面的协议角色还在，但不再是同步约束。
fn detached_sync(s: &WlSurface) -> bool {
    let mut child = s.clone();
    while let Some(parent) = get_parent(&child) {
        if !node(&child).borrow().desync {
            return true;
        }
        child = parent;
    }
    false
}

impl NestedCompositor {
    pub(super) fn content_root(&self, s: &WlSurface) -> Option<WindowId> {
        self.surface_to_window.get(&root_of(s).id()).copied()
    }

    // 挂在裸父下的子面也要保留真实提交边界。暂存内容不授予窗口和输入资格。
    fn owns_content(&self, root: &WlSurface) -> bool {
        self.surface_to_window.contains_key(&root.id())
            || matches!(
                get_role(root),
                None | Some(SUBSURFACE_ROLE | smithay::wayland::shell::xdg::XDG_POPUP_ROLE)
            )
    }

    pub(super) fn content_mode(&mut self, s: &WlSurface, desync: bool) {
        let root = root_of(s);
        if s == &root || !self.owns_content(&root) {
            return;
        }
        node(s).borrow_mut().desync = desync;
        if !desync || self.surface_to_window.contains_key(&root.id()) || detached_sync(s) {
            return;
        }
        let changed =
            Self::apply_branch(s, self.content_serial, true, &mut Vec::new(), detached_sync);
        if changed && get_role(&root) == Some(smithay::wayland::shell::xdg::XDG_POPUP_ROLE) {
            // set_desync 只改同步位，没有后续 commit 回调。立即发布已解除依赖的菜单内容。
            self.commit_popup(s);
        }
    }

    /// 建立关系时接管本面的两类状态。裸面已生效的内容只等新父接纳，
    /// 其原有子更新已在裸父提交时推进，不能再借此次接入采纳后续子更新。
    pub(super) fn adopt_content(&mut self, s: &WlSurface) {
        if !self.owns_content(&root_of(s)) {
            return;
        }
        self.content_pending(s);
        let committed = with_states(s, |st| {
            let mut attrs = st.cached_state.get::<SurfaceAttributes>();
            let a = attrs.current();
            if a.buffer.is_none() && a.frame_callbacks.is_empty() {
                return None;
            }
            Some(Update {
                serial: 0,
                locked: false,
                attach: self.take_assignment(a.buffer.take()),
                props: Properties::from(a),
                frames: std::mem::take(&mut a.frame_callbacks),
            })
        });
        if let Some(u) = committed {
            node(s).borrow_mut().cached.push_back(u);
        }
    }

    fn take_assignment(&mut self, b: Option<BufferAssignment>) -> Option<Option<Lease>> {
        b.map(|b| match b {
            BufferAssignment::NewBuffer(b) => Some(self.buffers.acquire(b)),
            BufferAssignment::Removed => None,
        })
    }

    /// Smithay 0.7 会在同步父提交时取子 pending，先将这两种一次性资源移到面上。
    pub(super) fn content_pending(&self, s: &WlSurface) {
        if (get_parent(s).is_none() && get_role(s) != Some(SUBSURFACE_ROLE))
            || !self.owns_content(&root_of(s))
        {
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
        let root = root_of(s);
        let managed = self.surface_to_window.contains_key(&root.id());
        if !managed && !self.owns_content(&root) {
            return;
        }
        // 卸旧角色后到重绑前，Smithay 仍可能保留无父的同步位。此时本面提交
        // 也由我们接管，不能让已交的帧留在 pending，或在重绑时复活上一代图。
        let between = s == &root && !managed && get_role(s) == Some(SUBSURFACE_ROLE);
        if !managed && !between && s == &root && get_children(s).is_empty() {
            return;
        }
        self.content_serial += 1;
        if s == &root {
            latch_children(s, self.content_serial, None);
            if !managed {
                // 裸父没有可见窗口。只推进已采纳的子状态，不能唤醒宿主或更新 Seat。
                Self::apply_branch(
                    s,
                    self.content_serial,
                    false,
                    &mut Vec::new(),
                    detached_sync,
                );
            }
            if !between {
                return;
            }
        }
        self.content_pending(s);
        let local = node(s);
        let mut n = local.borrow_mut();
        let attach = self.take_assignment(n.attach.take());
        let props = with_states(s, |st| {
            Properties::from(st.cached_state.get::<SurfaceAttributes>().pending())
        });
        // 同一个尚未被父采纳的段只保留最后的图和位置，请求仍保持提交次序。
        let mut u = Update {
            serial: if between { 0 } else { self.content_serial },
            locked: false,
            attach,
            props,
            frames: std::mem::take(&mut n.frames),
        };
        let mut replaced = None;
        if n.cached.back().is_some_and(|old| !old.locked) {
            let old = n.cached.pop_back().unwrap();
            replaced = Some(old.serial);
            u.inherit(old);
        }
        n.cached.push_back(u);
        drop(n);
        if between {
            // 本次真正提交已推进直接子更新，接入时用与裸面 current 相同的截断。
            return;
        }
        latch_children(s, self.content_serial, replaced);
        if !managed && !detached_sync(s) {
            Self::apply_branch(
                s,
                self.content_serial,
                false,
                &mut Vec::new(),
                detached_sync,
            );
        }
    }

    // Nested 无异步提交阻断器。每个 DCU 在本次分发内结清，只有未被直接父
    // 采纳的 SCU 或尚待祖先生效的 SCU 仍在队列中。切换前后的有效同步性都要核。
    pub(super) fn apply_content(&mut self, s: &WlSurface, unlock: bool) {
        let mut invalid = Vec::new();
        if Self::apply_branch(
            s,
            self.content_serial,
            unlock,
            &mut invalid,
            is_sync_subsurface,
        ) {
            self.needs_redraw = true;
            self.content_changed(&invalid);
        }
    }

    fn apply_branch(
        s: &WlSurface,
        through: u64,
        unlock: bool,
        invalid: &mut Vec<WlSurface>,
        sync_for: fn(&WlSurface) -> bool,
    ) -> bool {
        let mut applied = None;
        if get_parent(s).is_none() {
            applied = Some(through);
        } else {
            let local = node(s);
            let mut n = local.borrow_mut();
            while n.cached.front().is_some_and(|u| u.serial <= through) {
                let mut u = n.cached.pop_front().unwrap();
                n.ready.append(&mut u.frames);
                // 上传前保留上一张完整图和配套属性，绝不组合旧尺寸和新输入区。
                if let Some(next) = &u.attach {
                    // 弹窗转回普通根时可继续持有同一图的视图，换图后不可留旧视图。
                    if let Some(old) = &n.image
                        && next.as_ref().is_none_or(|b| old.id() != b.id())
                    {
                        retire_view(s, Some(old));
                    }
                    n.popup_update = PopupUpdate::Buffer;
                } else if n.image.is_some() && n.popup_update == PopupUpdate::Clean {
                    // 原生视图只在 NewBuffer 时更新倍率与方向，同图改属性也须重新发布。
                    let p = n.uploading.as_ref().unwrap_or(&n.current);
                    if (p.scale, p.transform) != (u.props.scale, u.props.transform) {
                        n.popup_update = PopupUpdate::Geometry;
                    }
                }
                match u.attach {
                    Some(Some(b)) => {
                        n.image = Some(b);
                        n.uploading = Some(u.props);
                    }
                    Some(None) => {
                        n.image = None;
                        n.texture = None;
                        n.uploading = None;
                        n.current = u.props;
                        invalid.push(s.clone());
                    }
                    None if n.uploading.is_some() => n.uploading = Some(u.props),
                    None => n.current = u.props,
                }
                applied = Some(u.serial);
            }
        }
        let mut changed = applied.is_some() && get_parent(s).is_some();
        for child in get_children(s) {
            if let Some(cut) = applied {
                let local = node(&child);
                let mut n = local.borrow_mut();
                while n
                    .queued_position
                    .front()
                    .is_some_and(|(seq, _)| *seq <= cut)
                {
                    n.position = n.queued_position.pop_front().unwrap().1;
                    changed = true;
                }
            }
            let sync = sync_for(&child);
            if unlock && !sync {
                changed |= Self::apply_branch(&child, through, true, invalid, sync_for);
            } else if sync && let Some(cut) = applied {
                changed |= Self::apply_branch(&child, cut, false, invalid, sync_for);
            }
        }
        changed
    }

    pub(super) fn detached_content(&mut self, s: &WlSurface) {
        // 父面先死时已经清过旧代。迟到的角色析构不能再清这段时间的新提交。
        if get_parent(s).is_none() {
            return;
        }
        // 解除父关系以前，普通窗口与弹窗都能沿原链找到所属窗口。
        let owned = self.drag_owner(s).is_some();
        unmap_role(s);
        if owned {
            self.needs_redraw = true;
            // 立即撤销整支的按下和拖放资格。等 Smithay 真正卸父且同批销毁结束，
            // 再由 flush_content_pointer 对静止指针重判一次。
            self.retarget_after_dispatch = true;
            self.revoke_invalid_content(std::slice::from_ref(s));
        }
    }
}

/// 菜单仍由 Smithay 渲染。只交出直接父已采纳的内容和已就绪回调，
/// 不破坏子树的下一次提交。根自身的 current 仍由原处理器消费。
impl NestedCompositor {
    pub(super) fn popup_buffers(&mut self, s: &WlSurface) {
        if is_sync_subsurface(s) {
            return;
        }
        let prime = self.stage_popup(s);
        on_commit_buffer_handler::<Self>(s);
        if prime {
            // 新子面尚无状态槽，先让 Smithay 自行注册销毁钩子，再交回闲置状态。
            self.stage_popup(s);
            on_commit_buffer_handler::<Self>(s);
        }
    }

    fn stage_popup(&mut self, s: &WlSurface) -> bool {
        let root = get_parent(s).is_none();
        let local = node(s);
        let mut n = local.borrow_mut();
        let mut attachment = if root {
            with_states(s, |st| {
                st.cached_state
                    .get::<SurfaceAttributes>()
                    .current()
                    .buffer
                    .take()
            })
        } else if std::mem::take(&mut n.popup_update) != PopupUpdate::Clean {
            Some(match &n.image {
                Some(image) => BufferAssignment::NewBuffer(image.0.buffer.clone()),
                None => BufferAssignment::Removed,
            })
        } else {
            None
        };
        if root && let Some(assignment) = attachment.as_ref() {
            let next = match assignment {
                BufferAssignment::NewBuffer(b) => Some(self.buffers.acquire(b.clone())),
                BufferAssignment::Removed => None,
            };
            if let Some(old) = &n.image
                && next.as_ref().is_none_or(|b| old.id() != b.id())
            {
                retire_view(s, Some(old));
            }
            n.image = next;
        }
        let mut prime = false;
        if let (Some(BufferAssignment::NewBuffer(buf)), Some(image)) = (&attachment, &n.image)
            && !image.0.renderers.borrow().is_empty()
            && let Some(size) = buffer_dimensions(buf)
        {
            let restored = with_renderer_surface_state(s, |st| {
                if st.buffer().is_some() {
                    return false;
                }
                *st = image.0.renderers.borrow_mut().pop().unwrap();
                true
            });
            if restored == Some(true) {
                // 同一对象也可能换面或缩放。NewBuffer 使旧纹理失效，并强制整图损伤。
                with_states(s, |st| {
                    st.cached_state
                        .get::<SurfaceAttributes>()
                        .current()
                        .damage
                        .push(smithay::wayland::compositor::Damage::Buffer(
                            Rectangle::from_size(size),
                        ))
                });
            } else if restored.is_none() && !root {
                n.popup_update = PopupUpdate::Buffer;
                attachment = None;
                prime = true;
            }
        }
        with_states(s, |st| {
            let mut attrs = st.cached_state.get::<SurfaceAttributes>();
            let a = attrs.current();
            // Smithay 的父事务可能读到子面尚未提交的属性。只发布与生效图相配的一组。
            if !root && n.image.is_some() {
                let props = n.uploading.as_ref().unwrap_or(&n.current);
                a.buffer_scale = props.scale;
                a.buffer_transform = props.transform.into();
                a.input_region.clone_from(&props.input);
                a.opaque_region.clone_from(&props.opaque);
            }
            a.buffer = attachment;
            a.frame_callbacks.append(&mut n.ready);
        });
        drop(n);
        for child in get_children(s) {
            prime |= self.stage_popup(&child);
        }
        prime
    }
}

// 保留 Smithay 已安装的销毁钩子，待释放全部面锁后再析构旧缓冲和纹理。
fn retire_view(s: &WlSurface, image: Option<&Lease>) {
    if let Some(old) = with_renderer_surface_state(s, std::mem::take)
        && let Some(image) = image
        && old.buffer().is_some_and(|b| b.id() == image.id())
    {
        image.0.renderers.borrow_mut().push(old);
    }
}

// 仅将未送出的菜单回调移回仍活的同一子面。后代的图和角色保持原状。
fn reclaim_frames(s: &WlSurface) {
    if let Some(local) = with_states(s, |st| st.data_map.get::<Local>().cloned()) {
        let mut n = local.borrow_mut();
        with_states(s, |st| {
            let mut attrs = st.cached_state.get::<SurfaceAttributes>();
            let frames = &mut attrs.current().frame_callbacks;
            if !frames.is_empty() {
                frames.append(&mut n.ready);
                std::mem::swap(frames, &mut n.ready);
            }
        });
    }
    for child in get_children(s) {
        reclaim_frames(&child);
    }
}
fn unmap_role(s: &WlSurface) {
    if get_role(&root_of(s)) == Some(smithay::wayland::shell::xdg::XDG_POPUP_ROLE) {
        reclaim_frames(s);
    }
    let Some(local) = with_states(s, |st| st.data_map.get::<Local>().cloned()) else {
        return;
    };
    let mut n = local.borrow_mut();
    retire_view(s, n.image.as_ref());
    // 同父重建不能沿用旧图或抓取。已请求的回调归仍存活的 wl_surface。
    let mut ready = std::mem::take(&mut n.ready);
    for mut u in n.cached.drain(..) {
        ready.append(&mut u.frames);
    }
    let frames = std::mem::take(&mut n.frames);
    let attach = n.attach.take();
    *n = Node {
        ready,
        frames,
        attach,
        ..Default::default()
    };
}

pub(super) fn forget_surface(s: &WlSurface) {
    // Smithay 随后会解除直接子面的父关系，先释放即将孤立的挂图。
    for child in get_children(s) {
        unmap_role(&child);
    }
    if let Some(local) = with_states(s, |st| st.data_map.get::<Local>().cloned()) {
        let mut n = local.borrow_mut();
        retire_view(s, n.image.as_ref());
        *n = Node::default();
    }
}

pub(super) fn pending_request(request: &wl_surface::Request) -> bool {
    matches!(
        request,
        wl_surface::Request::Attach { .. } | wl_surface::Request::Frame { .. }
    )
}

use smithay::backend::renderer::{Texture, element::Element};
use smithay::wayland::compositor::RectangleKind;

type PixelRect = Rectangle<i32, Physical>;
type Pt = Point<f64, Logical>;
type Card = TextureRenderElement<GlesTexture>;

/// #119 静态根按 dst 大小取源，未做整图拉伸。以目标左上角为缓冲原点。
/// 只换算根缓冲倍率和方向。命中沿用活动逻辑槽，绘制使用当帧元素几何。
#[derive(Clone, Copy)]
pub(super) struct Mapping {
    origin: Pt,
    raw: Size<f64, Logical>,
    scale: f64,
    transform: Transform,
}
fn inverse(t: Transform) -> Transform {
    if t.flipped() { t } else { t.invert() }
}
impl Mapping {
    fn new(w: &ManagedWindow, origin: Pt) -> Option<Self> {
        let props = &w.content.accepted;
        let scale = f64::from(props.scale);
        if scale <= 0. {
            return None;
        }
        let size = w.texture.as_ref()?.size();
        Some(Self {
            origin,
            raw: (size.w as f64 / scale, size.h as f64 / scale).into(),
            scale,
            transform: props.transform,
        })
    }
    fn point(self, q: Pt) -> Pt {
        let area = self.transform.transform_size(self.raw);
        self.origin
            + inverse(self.transform)
                .transform_point_in(q, &area)
                .upscale(self.scale)
    }
    fn project(self, offset: Pt, size: Size<f64, Logical>) -> Rectangle<f64, Physical> {
        let a = self.point(offset);
        let b = self.point(offset + size.to_point());
        Rectangle::new(
            (a.x.min(b.x), a.y.min(b.y)).into(),
            ((b.x - a.x).abs(), (b.y - a.y).abs()).into(),
        )
    }
    pub(super) fn local(self, pos: Pt) -> Pt {
        self.transform
            .transform_point_in((pos - self.origin).downscale(self.scale), &self.raw)
    }
}

/// 节点须有图才向下展开。树锁外读取已锁存的深度，父在正负两组之间。
/// 绘制和指针查询共用此顺序，不以本帧是否发过回调决定命中。
fn visit(s: &WlSurface, offset: Pt, visit_layer: &mut impl FnMut(&WlSurface, Pt) -> bool) -> bool {
    let mut children = get_children(s);
    children.reverse();
    children.sort_by_key(|c| node(c).borrow().position.depth);
    let mid = children.partition_point(|c| node(c).borrow().position.depth <= 0);
    for i in 0..=children.len() {
        if i == mid && visit_layer(s, offset) {
            return true;
        }
        if let Some(child) = children.get(i) {
            let local = node(child);
            let n = local.borrow();
            if !n.mapped() || !child.is_alive() {
                continue;
            }
            let p = offset + n.position.offset.to_f64();
            drop(n);
            if visit(child, p, visit_layer) {
                return true;
            }
        }
    }
    false
}

/// 子树在同步状态生效后才可导入。只接受实际成功的 SHM 纹理，不用旧图抵新图。
fn upload(root: &WlSurface, renderer: &mut GlesRenderer, changes: &mut InputChanges) {
    for child in get_children(root) {
        let local = node(&child);
        let mut n = local.borrow_mut();
        if let Some(props) = n.uploading.take() {
            changes.refresh = true;
            // Q → R 保留已导入的同一图，即使客户端已销毁协议缓冲对象。
            let from_popup = n.popup_texture(&child, renderer);
            let texture = from_popup.or_else(|| {
                n.image.as_ref().filter(|b| b.is_alive()).and_then(|b| {
                    renderer
                        .import_shm_buffer(b, None, &[])
                        .map_err(|e| eprintln!("[Sky Mirror] 子面 SHM 导入失败 {e}"))
                        .ok()
                })
            });
            n.texture = texture;
            if n.texture.is_some() {
                n.current = props;
                n.solid = n
                    .image
                    .as_ref()
                    .is_some_and(|b| buffer_has_alpha(b) == Some(false));
            } else {
                retire_view(&child, n.image.as_ref());
                n.image = None;
                changes.invalid.push(child.clone());
            }
        }
        if n.mapped() {
            drop(n);
            upload(&child, renderer, changes);
        }
    }
}

impl Node {
    fn popup_texture<R: Renderer>(&self, s: &WlSurface, renderer: &R) -> Option<R::TextureId>
    where
        R::TextureId: Clone + 'static,
    {
        if self.popup_update == PopupUpdate::Buffer {
            return None;
        }
        with_renderer_surface_state(s, |st| st.texture(renderer.context_id()).cloned()).flatten()
    }

    fn mapped(&self) -> bool {
        self.texture.is_some()
    }
}

/// 只在提交完成的边界通知 Seat。画图期间不调用输入、拖放或按钮接口。
#[derive(Default)]
pub(super) struct InputChanges {
    pub(super) refresh: bool,
    pub(super) invalid: Vec<WlSurface>,
}

/// GLES 纹理方向是子缓冲到逻辑域，再从根逻辑域到原根缓冲。反射不能只加角度。
fn orientation(root: Transform, child: Transform) -> Transform {
    if root == Transform::Normal {
        return child;
    }
    let size = (1., 1.).into();
    let p: Pt = (0.25, 0.125).into();
    let q = inverse(root).transform_point_in(child.transform_point_in(p, &size), &size);
    use Transform::*;
    [
        Normal, _90, _180, _270, Flipped, Flipped90, Flipped180, Flipped270,
    ]
    .into_iter()
    .find(|t| t.transform_point_in(p, &size) == q)
    .unwrap()
}

fn child_card(
    renderer: &GlesRenderer,
    n: &Node,
    map: Mapping,
    offset: Pt,
    card: PixelRect,
    alpha: f32,
) -> Option<Card> {
    let texture = n.texture.as_ref()?;
    let size = texture
        .size()
        .to_logical(n.current.scale, n.current.transform);
    if size.is_empty() {
        return None;
    }
    let full = map.project(offset, size.to_f64());
    let clip = full.intersection(card.to_f64())?;
    let dst: Size<i32, Logical> = (clip.size.w.round() as i32, clip.size.h.round() as i32).into();
    if dst.is_empty() {
        return None;
    }
    // 先在方向已变换的逻辑域裁切，再逆算源像素。TextureRenderElement::src
    // 还会按目标大小换算一次，所以按该大小反解传入的逻辑源区。
    let t = orientation(map.transform, n.current.transform);
    let ratio = f64::from(n.current.scale) / map.scale;
    let part: Rectangle<f64, Logical> = Rectangle::new(
        (
            (clip.loc.x - full.loc.x) * ratio,
            (clip.loc.y - full.loc.y) * ratio,
        )
            .into(),
        (clip.size.w * ratio, clip.size.h * ratio).into(),
    );
    let area = (full.size.w * ratio, full.size.h * ratio).into();
    let pixels = transform_box(inverse(t), part, area);
    let src = inverse(t).transform_rect_in(pixels, &t.transform_size(dst.to_f64()));
    Some(TextureRenderElement::from_static_texture(
        Id::new(),
        renderer.context_id(),
        (clip.loc.x, clip.loc.y),
        texture.clone(),
        1,
        t,
        Some(alpha),
        Some(src),
        Some(dst),
        None,
        Kind::Unspecified,
    ))
}

fn transform_box(
    t: Transform,
    rect: Rectangle<f64, Logical>,
    size: Size<f64, Logical>,
) -> Rectangle<f64, Logical> {
    let a = t.transform_point_in(rect.loc, &size);
    let b = t.transform_point_in(rect.loc + rect.size.to_point(), &size);
    Rectangle::new(
        (a.x.min(b.x), a.y.min(b.y)).into(),
        ((b.x - a.x).abs(), (b.y - a.y).abs()).into(),
    )
}

/// 几何遮挡必须来自已导入图的格式或有效的不透明区域。
fn coverage(
    elem: &Card,
    solid: bool,
    props: &Properties,
    map: Mapping,
    offset: Pt,
) -> Vec<PixelRect> {
    if elem.alpha() < 1. {
        return Vec::new();
    }
    let bounds = elem.geometry(1.0.into());
    if solid {
        return vec![bounds];
    }
    let mut opaque = Vec::new();
    if let Some(region) = &props.opaque {
        for &(kind, r) in &region.rects {
            let area = map.project(offset + r.loc.to_f64(), r.size.to_f64());
            if let Some(rect) = area.intersection(bounds.to_f64()) {
                let rect = rect.to_i32_round();
                match kind {
                    RectangleKind::Add => opaque.push(rect),
                    RectangleKind::Subtract => {
                        opaque = Rectangle::subtract_rects_many(opaque, [rect])
                    }
                }
            }
        }
    }
    opaque
}

type Recipient = (WlSurface, Weak<()>, usize);
#[derive(Default)]
pub(super) struct Scene {
    // 卡片仍按原 z 稳定排序。只有有子面时才建关联和遮挡记录。
    pub(super) cards: Vec<(i32, Card)>,
    layers: HashMap<Id, (Option<Recipient>, Vec<PixelRect>)>,
    pub(super) cover: Vec<PixelRect>,
    pub(super) changes: InputChanges,
}
impl Scene {
    pub(super) fn append(
        &mut self,
        renderer: &mut GlesRenderer,
        w: &ManagedWindow,
        z: i32,
        elem: Card,
        track: bool,
    ) {
        let root = w.toplevel.wl_surface();
        let dst = elem.geometry(1.0.into());
        let alpha = elem.alpha();
        let Some(map) = track
            .then(|| Mapping::new(w, (dst.loc.x as f64, dst.loc.y as f64).into()))
            .flatten()
        else {
            self.cards.push((z, elem));
            return;
        };
        self.layers.insert(
            elem.id().clone(),
            (
                None,
                coverage(
                    &elem,
                    w.content.solid,
                    &w.content.accepted,
                    map,
                    Pt::default(),
                ),
            ),
        );
        if w.last_buffer_error.is_some() {
            self.cards.push((z, elem));
            return;
        }
        let mut base = Some(elem);
        upload(root, renderer, &mut self.changes);
        visit(root, Pt::default(), &mut |s, offset| {
            if s == root {
                self.cards
                    .push((z, base.take().expect("每棵内容树只能有一个根")));
            } else {
                let local = node(s);
                let n = local.borrow();
                if let Some(child) = child_card(renderer, &n, map, offset, dst, alpha) {
                    let recipient = (s.clone(), Rc::downgrade(&n.generation), n.ready.len());
                    self.layers.insert(
                        child.id().clone(),
                        (
                            Some(recipient),
                            coverage(&child, n.solid, &n.current, map, offset),
                        ),
                    );
                    self.cards.push((z, child));
                }
            }
            false
        });
    }

    pub(super) fn finish(
        mut self,
        roots: FrameRecipients,
        elements: &[Card],
        menus: &[impl Element],
        output: PixelRect,
    ) -> FrameBatch {
        let mut batch = FrameBatch::from(roots);
        batch.changes = self.changes;
        if self.layers.is_empty() {
            return batch;
        }
        for menu in menus {
            if menu.alpha() < 1. {
                continue;
            }
            let origin = menu.geometry(1.0.into()).loc;
            for mut r in menu.opaque_regions(1.0.into()) {
                r.loc += origin;
                self.cover.push(r);
            }
        }
        for elem in elements {
            let Some((child, regions)) = self.layers.remove(elem.id()) else {
                continue;
            };
            if let Some(target) = child
                && elem.alpha() > 0.
                && let Some(r) = elem.geometry(1.0.into()).intersection(output)
                && !r.subtract_rects(self.cover.iter().copied()).is_empty()
                && !batch.children.iter().any(|(s, _, _)| s == &target.0)
            {
                batch.children.push(target);
            }
            self.cover.extend(regions);
        }
        batch
    }
}

/// 仅含本次实际绘制的资格，提交失败时直接丢弃，未取走的请求仍归原面。
pub(super) struct FrameBatch {
    pub(super) roots: FrameRecipients,
    children: Vec<Recipient>,
    pub(super) changes: InputChanges,
}
impl From<FrameRecipients> for FrameBatch {
    fn from(roots: FrameRecipients) -> Self {
        Self {
            roots,
            children: Vec::new(),
            changes: InputChanges::default(),
        }
    }
}
impl FrameBatch {
    pub(super) fn complete_children(&self, time: u32) {
        for (s, generation, count) in &self.children {
            if !s.is_alive() || generation.upgrade().is_none() {
                continue;
            }
            let local = node(s);
            let mut n = local.borrow_mut();
            let len = (*count).min(n.ready.len());
            for cb in n.ready.drain(..len) {
                cb.done(time);
            }
        }
    }
}
/// 只沿当前的父链判断子支。目的面与源面可同属一个窗口而分属不同分支。
pub(super) fn descends_from(s: &WlSurface, id: &ObjectId) -> bool {
    let mut cur = Some(s.clone());
    while let Some(x) = cur {
        if x.id() == *id {
            return true;
        }
        cur = get_parent(&x);
    }
    false
}

fn accepts(props: &Properties, local: Pt) -> bool {
    props
        .input
        .as_ref()
        .is_none_or(|r| r.contains(local.to_i32_floor()))
}

impl NestedCompositor {
    pub(super) fn child_owner(&self, s: &WlSurface) -> Option<WindowId> {
        let mut x = s.clone();
        while let Some(parent) = get_parent(&x) {
            if !x.is_alive() || !node(&x).borrow().mapped() {
                return None;
            }
            x = parent;
        }
        let id = *self.surface_to_window.get(&x.id())?;
        let w = self.pointer_window(id)?;
        (s == &x || (w.texture.is_some() && w.last_buffer_error.is_none())).then_some(id)
    }

    pub(super) fn content_under(
        &self,
        w: &ManagedWindow,
        pos: Pt,
        origin: Pt,
    ) -> Option<PointerTarget> {
        let root = w.toplevel.wl_surface();
        // 是否过滤根输入区和根坐标仅由根的生效属性决定，与有无空角色无关。
        if self.subsurface_roles == 0 && !w.content.custom_input() {
            return Some((root.clone(), origin));
        }
        let map = Mapping::new(w, origin);
        let in_root = map.map_or(pos - origin, |m| m.local(pos));
        if map.is_none()
            || w.last_buffer_error.is_some()
            || self.subsurface_roles == 0
            || get_children(root).is_empty()
        {
            return accepts(&w.content.accepted, in_root).then(|| (root.clone(), pos - in_root));
        }
        let mut hit = None;
        visit(root, Pt::default(), &mut |s, offset| {
            let local = in_root - offset;
            if s == root {
                if !accepts(&w.content.accepted, local) {
                    return false;
                }
            } else {
                let source = node(s);
                let n = source.borrow();
                let Some(size) = n.texture.as_ref().map(Texture::size) else {
                    return false;
                };
                let bounds = size
                    .to_logical(n.current.scale, n.current.transform)
                    .to_f64();
                if !Rectangle::from_size(bounds).contains(local) || !accepts(&n.current, local) {
                    return false;
                }
            }
            hit = Some((s.clone(), pos - local));
            true
        });
        hit
    }

    /// ClickGrab 固定按下原点和当时的比例。真实指针始终保存在宿主坐标系。
    pub(super) fn press_map(&self, s: &WlSurface) -> Option<Mapping> {
        let win = self.pointer_window(self.content_root(s)?)?;
        let m = Mapping::new(win, Pt::default())?;
        (m.scale != 1. || m.transform != Transform::Normal || s != win.toplevel.wl_surface())
            .then_some(m)
    }

    pub(super) fn flush_content_pointer(&mut self) {
        if self.cut_gate.is_some() {
            return;
        }
        if std::mem::take(&mut self.retarget_after_dispatch) {
            self.content_changed(&[]);
        }
    }
    pub(super) fn revoke_invalid_content(&mut self, invalid: &[WlSurface]) {
        for s in invalid {
            self.before_drag_destroy(s.id());
            self.revoke_content_press(&s.id());
        }
        self.revoke_stale_click(None);
    }
    pub(super) fn content_changed(&mut self, invalid: &[WlSurface]) {
        if self.cut_gate.is_some() {
            return;
        }
        self.revoke_invalid_content(invalid);
        if !self.host_focused || self.dragging_divider || self.click_start().is_some() {
            return;
        }
        if let Some(drag) = &self.pointer_drag {
            // 不能以静止重判凭空建立首个 offer，或在撤销后自动给下一层投递。
            if drag.target.is_none() {
                return;
            }
        }
        if self.retarget_after_dispatch {
            return;
        }
        let under = self.surface_under(self.pointer_location);
        if self.last_under != under {
            self.send_pointer_motion(under, self.retarget_time.millis());
        }
    }
}

impl Mapping {
    pub(super) fn displacement(self, delta: Pt) -> Pt {
        self.local(delta) - self.local(Pt::default())
    }
}

#[cfg(test)]
pub(super) fn has_popup_texture(s: &WlSurface) -> bool {
    node(s)
        .borrow()
        .popup_texture(s, &smithay::backend::renderer::test::DummyRenderer)
        .is_some()
}

#[cfg(test)]
pub(super) fn retained_views(s: &WlSurface) -> usize {
    node(s)
        .borrow()
        .image
        .as_ref()
        .unwrap()
        .0
        .renderers
        .borrow()
        .len()
}

#[cfg(test)]
pub(super) fn ready_frames(s: &WlSurface) -> Vec<WlCallback> {
    std::mem::take(&mut node(s).borrow_mut().ready)
}
