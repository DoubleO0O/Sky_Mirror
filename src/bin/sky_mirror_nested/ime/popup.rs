//! 候选框仅借用已有弹窗树的合成、指针命中和帧回调，不进入 XDG 菜单
//! 抓取链。角色与缓冲区生命周期分开，切换编辑器后旧缓冲区不能重新显现。
use super::*;
use smithay::{
    backend::renderer::utils::{on_commit_buffer_handler, with_renderer_surface_state},
    reexports::wayland_protocols_misc::zwp_input_method_v2::server::zwp_input_popup_surface_v2 as popup,
    wayland::{
        compositor::{get_parent, get_role, give_role},
        input_method::INPUT_POPUP_SURFACE_ROLE,
    },
};

pub(super) struct Candidate {
    role: Popup,
    surface: WlSurface,
    mapped: bool,
    position: Option<(Point<i32, Logical>, Rectangle<i32, Logical>)>,
}

impl Candidate {
    pub(super) fn hide(&mut self) -> bool {
        let visible = self.mapped && self.position.is_some();
        self.mapped = false;
        self.position = None;
        visible
    }
}

impl NestedCompositor {
    pub(super) fn new_candidate(&mut self, method: &Method, role: Popup, surface: WlSurface) {
        if self
            .ime
            .popup
            .as_ref()
            .is_some_and(|p| p.role.is_alive() && p.surface.is_alive())
            || (give_role(&surface, INPUT_POPUP_SURFACE_ROLE).is_err()
                && get_role(&surface) != Some(INPUT_POPUP_SURFACE_ROLE))
        {
            method.post_error(0u32, "input popup needs an unused surface role");
            return;
        }
        self.ime.popup = Some(Candidate {
            role,
            surface,
            mapped: false,
            position: None,
        });
        self.position_candidate();
    }

    /// 处理角色树和迟到的空提交，避免普通窗口或菜单路径重复消费缓冲区。
    pub(in super::super) fn commit_candidate(&mut self, surface: &WlSurface) -> bool {
        let mut root = surface.clone();
        while let Some(parent) = get_parent(&root) {
            root = parent;
        }
        if get_role(&root) != Some(INPUT_POPUP_SURFACE_ROLE) {
            return false;
        }
        let live = self.ime.live();
        if surface == &root
            && let Some(popup) = &mut self.ime.popup
            && popup.surface == root
        {
            with_states(surface, |states| {
                let mut attrs = states.cached_state.get::<SurfaceAttributes>();
                if let Some(assignment) = &attrs.current().buffer {
                    popup.mapped = live && matches!(assignment, BufferAssignment::NewBuffer(_));
                }
            });
        }
        on_commit_buffer_handler::<Self>(surface);
        self.position_candidate();
        self.needs_redraw = true;
        self.sync_pointer_focus();
        true
    }

    fn candidate_position(
        &self,
        placements: &[(u8, WindowId, Rect)],
        sampled: &mut Option<(u8, Vec<CardLayerTransform>)>,
    ) -> Option<(Point<i32, Logical>, Rectangle<i32, Logical>)> {
        let popup = self.ime.popup.as_ref()?;
        if !self.ime.live() || !popup.role.is_alive() || !popup.surface.is_alive() {
            return None;
        }
        let id = self.surface_to_window.get(&self.ime.focus.as_ref()?.id())?;
        let &(slot, window, target) = placements.iter().find(|(_, window, _)| window == id)?;
        // 翻卡时旧卡可能仍可见，绝不能使用旧卡的坐标。新卡透明的一帧只暂停
        // 显示和命中，不改变 mapped；真正失焦仍由 hide 撤销缓冲区资格。
        let rect = if self.config.animation.enabled && self.anim.is_animating() {
            // 即使新卡透明，也把同一份采样交给绘制端绘制旧卡。只在本帧借用。
            let (_, cards) = sampled.insert((slot, self.sampled_cards(slot, window, target)));
            let card = cards
                .iter()
                .find(|card| card.window_id == window && card.opacity > 0.0)?;
            let (x, y, size) = Self::card_geometry(card);
            Rect {
                x: x.round() as i32,
                y: y.round() as i32,
                width: size.w as u32,
                height: size.h as u32,
            }
        } else {
            target
        };
        let view = self.windows.get(id)?.views.current?;
        let anchor = view.ime_anchor(rect, self.ime.cursor_rect());
        let size = with_renderer_surface_state(&popup.surface, |s| s.surface_size())
            .flatten()
            .unwrap_or_default();
        let bounds = Rectangle::new(
            (0, self.bar_height() as i32).into(),
            (
                self.output_size.width as i32,
                self.layout_size().height as i32,
            )
                .into(),
        );
        // 缩小输出后，旧位置可能整个落在输出外。此时不能把一个孤立候选框
        // 夹到屏幕边缘。只隐藏本帧的位置，编辑器进入新输出后仍可复用缓冲区。
        let editor = Rectangle::new(
            (rect.x, rect.y).into(),
            (rect.width as i32, rect.height as i32).into(),
        );
        editor.intersection(bounds)?;
        let origin = view::ime_origin(anchor, size, bounds);
        // 协议事件以候选 surface 为原点。下翻时局部 y 通常是负数。
        let local = Rectangle::new(anchor.loc - origin, anchor.size);
        Some((origin, local))
    }

    /// 光标、角色或布局请求可在两帧之间到达。提前更新命中并请求重绘。
    pub(in super::super) fn position_candidate(&mut self) {
        if self.ime.popup.is_some() {
            let placements = self.current_placements();
            if self.update_candidate(&placements, &mut None) {
                self.needs_redraw = true;
            }
        }
    }

    /// 动画时钟独立于客户端提交。将已采样的槽位交还本帧，避免为定位而重复分配和插值。
    pub(in super::super) fn refresh_candidate_frame(
        &mut self,
        placements: &[(u8, WindowId, Rect)],
    ) -> Option<(u8, Vec<CardLayerTransform>)> {
        let mut sampled = None;
        // 输入法可以等首个 text_input_rectangle 才提交缓冲，不能用 mapped 限制几何通知。
        if self.ime.popup.is_some() && self.ime.live() {
            self.update_candidate(placements, &mut sampled);
        }
        sampled
    }

    /// 屏幕原点改变时重算静止指针。仅局部矩形变化才通知输入法，避免提交反馈循环。
    fn update_candidate(
        &mut self,
        placements: &[(u8, WindowId, Rect)],
        sampled: &mut Option<(u8, Vec<CardLayerTransform>)>,
    ) -> bool {
        let position = self.candidate_position(placements, sampled);
        let popup = self.ime.popup.as_mut().unwrap();
        let before = popup.position;
        if before == position {
            return false;
        }
        popup.position = position;
        if let Some((_, local)) = position
            && before.is_none_or(|(_, old)| old != local)
        {
            popup
                .role
                .text_input_rectangle(local.loc.x, local.loc.y, local.size.w, local.size.h);
        }
        if popup.mapped && before.map(|p| p.0) != position.map(|p| p.0) {
            self.sync_pointer_focus();
        }
        true
    }

    /// 绘制和指针命中从同一份绝对位置读取，候选框不参与窗口分配或键盘焦点选择。
    pub(in super::super) fn candidate_surface(&self) -> Option<(WlSurface, Point<i32, Logical>)> {
        let popup = self.ime.popup.as_ref()?;
        if !popup.mapped || !self.ime.live() || !popup.surface.is_alive() || !popup.role.is_alive()
        {
            return None;
        }
        let (origin, _) = popup.position?;
        Some((popup.surface.clone(), origin))
    }
}

impl Dispatch<Popup, ()> for NestedCompositor {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &Popup,
        _: popup::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
    }

    fn destroyed(state: &mut Self, _: WlClientId, object: &Popup, _: &()) {
        state.ime.finish_choice();
        if state.ime.popup.as_ref().is_some_and(|p| p.role == *object) {
            state.ime.popup = None;
            state.needs_redraw = true;
            state.sync_pointer_focus();
        }
    }
}
