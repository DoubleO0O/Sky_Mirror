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

    fn candidate_position(&self) -> Option<(Point<i32, Logical>, Rectangle<i32, Logical>)> {
        let popup = self.ime.popup.as_ref()?;
        if !self.ime.live() || !popup.role.is_alive() || !popup.surface.is_alive() {
            return None;
        }
        let id = self.surface_to_window.get(&self.ime.focus.as_ref()?.id())?;
        let (_, _, rect) = self
            .current_placements()
            .into_iter()
            .find(|(_, window, _)| window == id)?;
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
        let origin = view::ime_origin(anchor, size, bounds);
        // 协议事件以候选 surface 为原点。下翻时局部 y 通常是负数。
        let local = Rectangle::new(anchor.loc - origin, anchor.size);
        Some((origin, local))
    }

    /// 对比上次位置，避免候选 surface.commit 与 rectangle 通知形成反馈循环。
    pub(in super::super) fn position_candidate(&mut self) {
        if self.ime.popup.is_none() {
            return;
        }
        let position = self.candidate_position();
        let popup = self.ime.popup.as_mut().unwrap();
        if popup.position != position {
            popup.position = position;
            if let Some((_, local)) = position {
                popup.role.text_input_rectangle(
                    local.loc.x,
                    local.loc.y,
                    local.size.w,
                    local.size.h,
                );
            }
            self.needs_redraw = true;
            if popup.mapped {
                // 光标可随编辑而移动，静止的指针不会再收到物理 motion。
                self.sync_pointer_focus();
            }
        }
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
        if state.ime.popup.as_ref().is_some_and(|p| p.role == *object) {
            state.ime.popup = None;
            state.needs_redraw = true;
            state.sync_pointer_focus();
        }
    }
}
