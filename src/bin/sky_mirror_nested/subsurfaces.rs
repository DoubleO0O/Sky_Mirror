//! 受管顶层的内容子树。根仍由 ManagedWindow 上传和释放，子层缓冲只归
//! Smithay 的 renderer state。子层没有 Core 身份，不改变键盘目标或窗口布局。
use super::*;
use smithay::{
    backend::renderer::{
        element::{
            Element,
            surface::{WaylandSurfaceRenderElement, render_elements_from_surface_tree},
            utils::{CropRenderElement, Relocate, RelocateRenderElement, RescaleRenderElement},
        },
        utils::on_commit_buffer_handler,
    },
    wayland::compositor::{TraversalAction, get_children, get_parent, with_surface_tree_downward},
};

type Root = TextureRenderElement<GlesTexture>;
type Child = CropRenderElement<
    RelocateRenderElement<RescaleRenderElement<WaylandSurfaceRenderElement<GlesRenderer>>>,
>;

// 每张卡片内保持客户端的前后层级，再由同一个稳定排序按卡片深度统一绘制。
smithay::render_elements! {
    pub(super) CardElement<=GlesRenderer>;
    Root=Root,
    Child=Child,
}

/// 仅保存上一次构图的角色关系和本次可见的子表面身份，不保存客户缓冲或回调。
/// 角色可以先于 wl_surface 销毁，这时不会收到新的 wl_surface.commit。
#[derive(Default)]
pub(super) struct Subsurfaces {
    links: HashMap<Id, (WlSurface, WlSurface)>,
    visible: HashSet<Id>,
}

/// 一次待提交画面私有的子层回调。与根回调分开保存，既不会把子图误当作
/// 根独占的首帧，也不在全局状态跨越已完成批次保留旧身份。
#[derive(Default)]
pub(super) struct ChildFrames(Vec<(WlSurface, Vec<WlCallback>)>);

impl ChildFrames {
    /// 独立会话的首帧优化只适用于根独占的批次。
    #[cfg(feature = "smithay-session")]
    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// 原绑定被放弃，同一批次改用另一幅画面。先把所有旧请求归还给原表面，
    /// 再按最终可见集重新封存。期间后来提交的回调须排在原请求之后。
    fn restore_before_repaint(&mut self) {
        for (surface, mut earlier) in self.0.drain(..) {
            if !surface.is_alive() {
                continue;
            }
            with_states(&surface, |states| {
                let mut attrs = states.cached_state.get::<SurfaceAttributes>();
                let pending = &mut attrs.current().frame_callbacks;
                earlier.append(pending);
                *pending = earlier;
            });
        }
    }

    /// 仅由 FrameBatch 的完成入口调用。断连会使回调失效，此时只归还本批所有权。
    pub(super) fn presented(&mut self, time: Duration) {
        for (_, callbacks) in self.0.drain(..) {
            for callback in callbacks {
                if callback.is_alive() {
                    callback.done(time.as_millis() as u32);
                }
            }
        }
    }
}

impl NestedCompositor {
    /// 顶层注册表是唯一归属依据。XDG 菜单和输入法候选各自管理自己的树。
    pub(super) fn commit_content_child(&mut self, surface: &WlSurface) -> bool {
        let Some(mut root) = get_parent(surface) else {
            return false;
        };
        while let Some(parent) = get_parent(&root) {
            root = parent;
        }
        if !self.surface_to_window.contains_key(&root.id()) {
            return false;
        }
        // desync 在本次生效，同步子表面由 Smithay 留待其非同步祖先一并应用。
        on_commit_buffer_handler::<Self>(surface);
        self.needs_redraw = true;
        true
    }
}

/// 必须在根的 buffer、damage 和回调已被 ManagedWindow 取走之后调用。
/// 此时 Smithay 只会接管子树，包含随根一起生效的同步提交和位置变化。
pub(super) fn commit_children(root: &WlSurface) -> bool {
    if get_children(root).is_empty() {
        return false;
    }
    on_commit_buffer_handler::<NestedCompositor>(root);
    true
}

impl Subsurfaces {
    /// wl_subsurface.destroy 会立即解绑父子关系，不能等下一幅应用画面才清掉残图。
    pub(super) fn detached(&mut self) -> bool {
        let before = self.links.len();
        self.links.retain(|_, (child, parent)| {
            child.is_alive() && parent.is_alive() && get_parent(child).as_ref() == Some(parent)
        });
        before != self.links.len()
    }

    /// 读回放弃、重新绑定或提交中断均不能将本次可见性带到下一幅画面。
    pub(super) fn begin(&mut self) {
        self.links.clear();
        self.visible.clear();
    }

    /// 在树锁内只采集角色关系及直接子层顺序。处理器仍会访问根自身，从而保留
    /// place_below 与 place_above 的分界。导入和嵌套遍历必须在解锁后执行。
    fn layers(&mut self, root: &WlSurface) -> Vec<WlSurface> {
        let mut order = Vec::new();
        with_surface_tree_downward(
            root,
            None::<WlSurface>,
            |s, _, _| TraversalAction::DoChildren(Some(s.clone())),
            |s, _, parent| {
                if let Some(parent) = parent {
                    self.links
                        .insert(Id::from_wayland_resource(s), (s.clone(), parent.clone()));
                    if parent != root {
                        return;
                    }
                }
                order.push(s.clone());
            },
            |_, _, _| true,
        );
        order
    }

    /// 子树坐标相对根的逻辑原点。先裁去根的窗口阴影，再与正在绘制的卡片共用
    /// 位移、非等比缩放、透明度和裁剪边界。根纹理本身仍使用原有的变换。
    pub(super) fn append(
        &mut self,
        cards: &mut Vec<(i32, CardElement)>,
        renderer: &mut GlesRenderer,
        root: &WlSurface,
        view: view::SurfaceView,
        depth: i32,
        element: Root,
    ) {
        if get_children(root).is_empty() {
            cards.push((depth, element.into()));
            return;
        }
        let dst = element.geometry(1.0.into());
        let alpha = element.alpha();
        let factors = (
            f64::from(dst.size.w) / f64::from(view.src.size.w),
            f64::from(dst.size.h) / f64::from(view.src.size.h),
        );
        let origin = (-view.src.loc.x, -view.src.loc.y);
        let mut base = Some(element);
        for layer in self.layers(root) {
            if layer == *root {
                cards.push((depth, base.take().expect("子树只能包含一次根表面").into()));
                continue;
            }
            let content: Vec<WaylandSurfaceRenderElement<GlesRenderer>> =
                render_elements_from_surface_tree(
                    renderer,
                    &layer,
                    origin,
                    1.0,
                    alpha,
                    Kind::Unspecified,
                );
            for part in content {
                let scaled = RescaleRenderElement::from_element(part, (0, 0).into(), factors);
                let moved =
                    RelocateRenderElement::from_element(scaled, dst.loc, Relocate::Relative);
                if let Some(clipped) = CropRenderElement::from_element(moved, 1.0, dst) {
                    cards.push((depth, clipped.into()));
                }
            }
        }
    }

    /// 与 draw_render_elements 的前景到背景顺序一致。只记成功导入、未裁空且
    /// 未被前景完全遮住的子层，绝不以收到 commit 作为已绘制的依据。
    pub(super) fn mark_visible(
        &mut self,
        elements: &[CardElement],
        output: Rectangle<i32, Physical>,
    ) {
        if self.links.is_empty() {
            return;
        }
        let mut opaque = Vec::new();
        for elem in elements {
            let geometry = elem.geometry(1.0.into());
            let Some(clip) = geometry.intersection(output) else {
                continue;
            };
            if elem.alpha() == 0.0 || clip.subtract_rects(opaque.iter().copied()).is_empty() {
                continue;
            }
            if matches!(elem, CardElement::Child(_)) {
                self.visible.insert(elem.id().clone());
            }
            opaque.extend(
                elem.opaque_regions(1.0.into())
                    .into_iter()
                    .map(|mut region| {
                        region.loc += geometry.loc;
                        region
                    }),
            );
        }
    }

    /// Nested 在分发事件前封存，直接会话在接受提交时封存。封存本身不发 done。
    pub(super) fn collect(&mut self, batch: &mut FrameBatch) {
        batch.1.restore_before_repaint();
        for id in self.visible.drain() {
            let Some((surface, _)) = self.links.get(&id) else {
                continue;
            };
            let callbacks = with_states(surface, |states| {
                let mut attrs = states.cached_state.get::<SurfaceAttributes>();
                std::mem::take(&mut attrs.current().frame_callbacks)
            });
            if !callbacks.is_empty() {
                batch.1.0.push((surface.clone(), callbacks));
            }
        }
    }
}
