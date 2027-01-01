//! Nested 指针命中、按键归属与抓取配平。状态仍由合成器和 Seat 持有。

use super::{BTN_LEFT, ManagedWindow, NestedCompositor, PointerTarget, popups::PopupPress};
use crate::core::{
    action::Action,
    layout::{Rect, WindowPlacement},
    pointer_geometry::{hit_divider, ratio_from_drag_x},
    workspace::{LayoutMode, WindowId},
};
use smithay::{
    backend::input::ButtonState,
    input::pointer::{ButtonEvent, ClickGrab, Focus, GrabStartData, MotionEvent, PointerHandle},
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Logical, Point, SERIAL_COUNTER},
};

/// Split 分割线的可抓取宽度（逻辑像素）。
const DIVIDER_GRAB_WIDTH: u32 = 14;

pub(super) fn divider_press_allowed(button: u32) -> bool {
    button == BTN_LEFT
}

pub(super) fn divider_release_owned(owner_button: Option<u32>, button: u32) -> bool {
    owner_button == Some(button)
}

/// nested 指针命中复用 Core 几何的半开矩形约束，避免边界重复命中。
pub(super) fn pointer_point_in_rect(pos: Point<f64, Logical>, rect: Rect) -> bool {
    pos.x.is_finite()
        && pos.y.is_finite()
        && pos.x >= rect.x as f64
        && pos.y >= rect.y as f64
        && pos.x < rect.x as f64 + rect.width as f64
        && pos.y < rect.y as f64 + rect.height as f64
}

// 仅在 cancel_pointer_buttons 的同步调用栈中隔离 Seat 配平事件。
// Focus::Clear 先送 leave。公开 unset_grab 会恢复旧 pending_focus，故在
// 最后一次 frame 内用内部句柄退出，不转发按钮、空帧或中间焦点。
mod cancel_grab {
    use super::NestedCompositor as State;
    use smithay::input::pointer::*;
    use smithay::utils::Serial;

    pub(super) struct Cancel(pub GrabStartData<State>, pub Serial, pub u32);

    pub(super) struct Recovery {
        pub start: GrabStartData<State>,
        pub retired: u32,
        pub sent: bool,
    }

    macro_rules! ignore {
        ($($name:ident($($arg:ty),*)),*) => {
            $(fn $name(&mut self, _: &mut State, _: &mut PointerInnerHandle<'_, State>, $(_: $arg),*) {})*
        };
    }

    macro_rules! ignore_gestures {
        () => {
            ignore!(
                motion(Option<super::PointerTarget>, &MotionEvent),
                relative_motion(Option<super::PointerTarget>, &RelativeMotionEvent),
                axis(AxisFrame),
                gesture_swipe_begin(&GestureSwipeBeginEvent),
                gesture_swipe_update(&GestureSwipeUpdateEvent),
                gesture_swipe_end(&GestureSwipeEndEvent),
                gesture_pinch_begin(&GesturePinchBeginEvent),
                gesture_pinch_update(&GesturePinchUpdateEvent),
                gesture_pinch_end(&GesturePinchEndEvent),
                gesture_hold_begin(&GestureHoldBeginEvent),
                gesture_hold_end(&GestureHoldEndEvent)
            );
        };
    }

    impl PointerGrab<State> for Recovery {
        fn start_data(&self) -> &GrabStartData<State> {
            &self.start
        }

        fn button(
            &mut self,
            data: &mut State,
            handle: &mut PointerInnerHandle<'_, State>,
            event: &ButtonEvent,
        ) {
            if event.button != self.retired
                && event.state == super::ButtonState::Released
                && handle.current_focus().as_ref().map(|p| &p.0)
                    == self.start.focus.as_ref().map(|p| &p.0)
            {
                handle.button(data, event);
                self.sent = true;
            }
        }

        fn frame(&mut self, data: &mut State, handle: &mut PointerInnerHandle<'_, State>) {
            if std::mem::take(&mut self.sent) {
                handle.frame(data);
            }
            if data.seat_buttons.is_empty() {
                handle.unset_grab(self, data, super::SERIAL_COUNTER.next_serial(), 0, false);
            }
        }

        fn unset(&mut self, _: &mut State) {}

        ignore_gestures!();
    }

    impl PointerGrab<State> for Cancel {
        fn start_data(&self) -> &GrabStartData<State> {
            &self.0
        }

        fn frame(&mut self, data: &mut State, handle: &mut PointerInnerHandle<'_, State>) {
            let (serial, time) = (self.1, self.2);
            handle.unset_grab(self, data, serial, time, false);
        }

        fn unset(&mut self, _: &mut State) {}

        ignore!(button(&ButtonEvent));
        ignore_gestures!();
    }
}

impl NestedCompositor {
    pub(super) fn sync_pointer_focus(&mut self) {
        if self.cut_gate.is_some() {
            return;
        }
        self.revoke_stale_click(None);
        if !self.retarget_after_dispatch {
            self.retarget_pointer(None);
        }
    }

    pub(super) fn retarget_pointer(&mut self, pressed_on: Option<PointerTarget>) {
        self.retarget_pointer_in(pressed_on, None, None);
    }

    /// 仅在同一次布局结算内接受已经内缩的矩形，独立刷新时重新计算。
    pub(super) fn retarget_pointer_in(
        &mut self,
        pressed_on: Option<PointerTarget>,
        placed: Option<&[(u8, WindowId, Rect)]>,
        input_time: Option<u32>,
    ) {
        if self.cut_gate.is_some() {
            return;
        }
        let under = self
            .host_focused
            .then(|| match placed {
                Some(placed) => self.surface_under_in(self.pointer_location, placed),
                None => self.surface_under(self.pointer_location),
            })
            .flatten();
        // 仅点击切换键盘焦点且目标和原点未变时，避免多余的 motion 和 frame。
        if pressed_on.is_none() || pressed_on != under {
            // 显式输入（包括回绕后的 0）优先。静止重判才取宿主队列时间或同源钟。
            let time = input_time.unwrap_or_else(|| self.retarget_time.millis());
            self.send_pointer_motion(under, time);
        }
    }

    pub(super) fn send_pointer_motion(
        &mut self,
        mut under: Option<(WlSurface, Point<f64, Logical>)>,
        time: u32,
    ) {
        if self.cut_gate.is_some() {
            return;
        }
        let mut location = self.pointer_location;
        if let Some(start) = self.click_start().or_else(|| self.recovery_start()) {
            if let Some(map) = self.click_map {
                location = start.location + map.displacement(location - start.location);
            }
        } else {
            if let Some((focus, mapped)) = self.menu_motion_target(under.as_ref()) {
                under = Some(focus);
                location = mapped;
            }
            self.last_under = under.clone();
        }
        if let Some(pointer) = self.seat.get_pointer() {
            let serial = SERIAL_COUNTER.next_serial();
            if self.pointer_drag.is_some() {
                let target = under
                    .as_ref()
                    .map(|(s, _)| (s.clone(), self.click_owner(s)));
                if let Some(drag) = self.pointer_drag.as_mut() {
                    drag.target = target;
                }
            }
            pointer.motion(
                self,
                under,
                &MotionEvent {
                    location,
                    serial,
                    time,
                },
            );
            pointer.frame(self);
        }
    }

    /// Winit 已将宿主坐标变换到输出坐标。拖动分隔条时由布局同步处理指针。
    pub(super) fn handle_pointer_motion(&mut self, pos: Point<f64, Logical>, time: u32) {
        if self.cut_gate.is_some() {
            return;
        }
        self.pointer_location = pos;
        self.revoke_stale_click(None);
        if !self.host_focused {
            return;
        }
        if self.dragging_divider {
            self.update_divider_drag();
            return;
        }
        self.send_pointer_motion(self.surface_under(pos), time);
    }
    /// 只复制 Smithay 的隐式抓取快照，空起点也要保留到末放。锁内不可重入。
    pub(super) fn click_start(&self) -> Option<GrabStartData<Self>> {
        self.seat.get_pointer()?.with_grab(|_, grab| {
            grab.is::<ClickGrab<Self>>()
                .then(|| grab.start_data().clone())
        })?
    }

    pub(super) fn recover_menu_releases(
        &mut self,
        pointer: &PointerHandle<Self>,
        start: GrabStartData<Self>,
        retired: u32,
    ) {
        pointer.set_grab(
            self,
            cancel_grab::Recovery {
                start,
                retired,
                sent: false,
            },
            SERIAL_COUNTER.next_serial(),
            Focus::Keep,
        );
    }

    fn recovery_start(&self) -> Option<GrabStartData<Self>> {
        self.seat.get_pointer()?.with_grab(|_, grab| {
            grab.is::<cancel_grab::Recovery>()
                .then(|| grab.start_data().clone())
        })?
    }

    /// 只由失效的 ClickGrab、无主的残键或核准序号的菜单和拖放收尾调用。
    pub(super) fn cancel_pointer_buttons(&mut self, pointer: &PointerHandle<Self>) {
        let serial = SERIAL_COUNTER.next_serial();
        let time = self.start_time.elapsed().as_millis() as u32;
        let start = GrabStartData {
            focus: None,
            button: self.seat_buttons.first().copied().unwrap_or_default(),
            location: self.pointer_location,
        };
        self.forget_press();
        self.click_map = None;
        self.last_under = None;
        pointer.set_grab(
            self,
            cancel_grab::Cancel(start, serial, time),
            serial,
            Focus::Clear,
        );
        // 必须经外层 button 才会更新 Smithay 的 pressed_buttons。
        for button in std::mem::take(&mut self.seat_buttons) {
            pointer.button(
                self,
                &ButtonEvent {
                    button,
                    state: ButtonState::Released,
                    serial: SERIAL_COUNTER.next_serial(),
                    time,
                },
            );
        }
        pointer.frame(self);
    }

    /// 失焦时立即撤销。表面仍活不代表顶层角色、弹窗或可见布局仍有效。
    pub(super) fn revoke_stale_click(&mut self, placed: Option<&[WindowPlacement]>) -> bool {
        if self.seat_buttons.is_empty() {
            return false;
        }
        let Some(pointer) = self.seat.get_pointer() else {
            return false;
        };
        if let Some(start) = self.click_start().or_else(|| self.recovery_start()) {
            if self.host_focused
                && pointer.current_focus().as_ref() == start.focus.as_ref().map(|v| &v.0)
                && start.focus.is_none_or(|(surface, _)| {
                    self.click_owner(&surface).is_some_and(|id| {
                        // 可见性变化在布局同步时处理。高频物理输入只核对表面身份。
                        placed.is_none_or(|windows| windows.iter().any(|p| p.window == id))
                    })
                })
            {
                return false;
            }
        } else if pointer.is_grabbed() {
            // 菜单和拖放有各自的交接协议，不能仅凭当前焦点为空判失效。
            return false;
        }
        // Smithay 也可能已因起点死亡撤抓，但仍有旧按键留在 Seat。
        self.cancel_pointer_buttons(&pointer);
        true
    }

    pub(super) fn handle_pointer_button(&mut self, button: u32, state: ButtonState, time: u32) {
        if self.cut_gate.is_some() {
            return;
        }
        if state == ButtonState::Pressed && self.recovery_start().is_some() {
            return;
        }
        let left_press = button == BTN_LEFT && state == ButtonState::Pressed;
        let after_menu = left_press && self.take_popup_left_release();
        if self.revoke_stale_click(None) {
            self.retarget_pointer_in(None, None, Some(time));
        }
        // 在旧债配平之后、任何早退或正常放键出账之前观察本次宿主边沿。
        if button == BTN_LEFT && state == ButtonState::Released {
            self.observe_popup_left_release();
        }
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let recovery = self.recovery_start();
        let click = self.click_start().or_else(|| recovery.clone());
        let mut enter = None;
        if state == ButtonState::Pressed {
            if !self.host_focused
                || self.seat_buttons.contains(&button)
                || self.divider_drag_button == Some(button)
            {
                return;
            }
            // 隐式抓取（含空起点）与拖放都不能让追加键启动桌面交互。
            if !pointer.is_grabbed() || self.owns_popup_pointer(&pointer) {
                if let Some(hit) = self.popup_under(self.pointer_location) {
                    match self.prepare_popup_press(&pointer, &hit.0) {
                        PopupPress::Blocked => return,
                        PopupPress::Enter => enter = Some(hit),
                        PopupPress::Forward => {}
                    }
                } else if self.begin_divider_drag(button, after_menu, &pointer) {
                    return;
                } else if let Some((slot, target)) = self.toplevel_under(self.pointer_location)
                    && self.core.compositor.focus.slot != slot
                {
                    let pressed_on = (!pointer.is_grabbed()
                        && pointer.current_focus().as_ref() == Some(&target.0))
                    .then_some(target);
                    self.request_action(Action::FocusSlot(slot));
                    self.sync_layout_after_change(pressed_on);
                }
            }
            // 先由旧菜单配平，再登记新目标。分隔条消费的按下不进入此表。
            self.seat_buttons.push(button);
        } else if divider_release_owned(self.divider_drag_button, button) {
            self.dragging_divider = false;
            self.divider_drag_button = None;
            return;
        } else if let Some(index) = self.seat_buttons.iter().position(|&code| code == button) {
            if self.finish_unroutable_release(&pointer, button, index) {
                return;
            }
            if recovery.is_some() {
                self.seat_buttons.retain(|b| *b != button);
            } else {
                self.seat_buttons.remove(index);
            }
        } else {
            // 无主迟放既不投递，也不能结束新抓取或制造空帧。
            return;
        }

        let serial = SERIAL_COUNTER.next_serial();
        if let Some(hit) = enter {
            // 初次进入与真实按下共用序号和帧，不恢复旧 pending_focus 或补按。
            self.last_under = Some(hit.clone());
            pointer.motion(
                self,
                Some(hit),
                &MotionEvent {
                    location: self.pointer_location,
                    serial,
                    time,
                },
            );
        }
        if state == ButtonState::Pressed {
            if click.is_none() {
                self.click_map = pointer.current_focus().and_then(|s| self.press_map(&s));
            }
            self.remember_press(serial, pointer.current_focus());
        }
        let menu = if left_press {
            self.popup_grab_serial(&pointer)
        } else {
            None
        };
        pointer.button(
            self,
            &ButtonEvent {
                button,
                state,
                serial,
                time,
            },
        );
        pointer.frame(self);
        self.track_menu_button(&pointer, button, state, serial, time);
        if let Some(serial) = menu {
            self.observe_popup_dismissal(&pointer, serial);
        }

        // 正常末放先投原目标，再更新静止命中。同一点不额外发送 motion。
        if state == ButtonState::Released
            && let Some(start) = click
            && !pointer.is_grabbed()
        {
            let under = self.surface_under(self.pointer_location);
            let mut old = start.focus;
            if let Some(map) = self.click_map.take()
                && let Some((_, origin)) = old.as_mut()
            {
                let delta = self.pointer_location - start.location;
                *origin += delta - map.displacement(delta);
            }
            self.last_under = old.clone();
            if under != old {
                self.send_pointer_motion(under, time);
            }
        }
    }

    pub(super) fn pointer_window(&self, id: WindowId) -> Option<&ManagedWindow> {
        self.windows
            .get(&id)
            .filter(|w| !w.explicitly_unmapped && w.publishable(&self.display_handle))
    }

    /// 协议测试在事件处理结束后读取生效比例。
    #[cfg(test)]
    pub(super) fn current_split_ratio(&self) -> f32 {
        self.core
            .compositor
            .current_workspace()
            .map(|ws| ws.effective_split_ratio())
            .unwrap_or(0.5)
    }

    /// 若指针位于 Split 分割线抓取区内，进入拖拽状态。
    fn begin_divider_drag(
        &mut self,
        button: u32,
        after_menu: bool,
        pointer: &PointerHandle<Self>,
    ) -> bool {
        let menu = self.popup_owner().is_some();
        if (menu && !after_menu) || !divider_press_allowed(button) {
            return false;
        }
        let Some(workspace) = self.core.compositor.current_workspace() else {
            return false;
        };
        if workspace.layout != LayoutMode::Split {
            return false;
        }
        let hit = hit_divider(
            self.pointer_location.x,
            self.pointer_location.y,
            self.output_size,
            workspace.effective_split_ratio(),
            DIVIDER_GRAB_WIDTH,
        );
        // 只在此次按下确实命中时清退已结束的菜单，不提前触发整轮焦点同步。
        if menu && (!hit || !self.finish_popup_for_divider(pointer)) {
            return false;
        }
        self.dragging_divider = hit;
        self.divider_drag_button = hit.then_some(button);
        hit
    }

    /// 每次运动重新定位当前区。达到阈值就同步，拖动中切布局或缺区也沿用该规则。
    fn update_divider_drag(&mut self) {
        let next = ratio_from_drag_x(self.pointer_location.x, self.output_size);
        if !self.core.apply_split_ratio(next, Some(0.002)) {
            return;
        }
        self.sync_layout_and_configure();
        self.needs_redraw = true;
    }

    pub(super) fn surface_under(&self, pos: Point<f64, Logical>) -> Option<PointerTarget> {
        // 只在本次查询中共享逻辑布局。弹窗未中时仍按原槽位逆序查顶层。
        self.surface_under_in(pos, &self.current_placements())
    }

    fn surface_under_in(
        &self,
        pos: Point<f64, Logical>,
        placements: &[(u8, WindowId, Rect)],
    ) -> Option<PointerTarget> {
        self.popup_under_in(pos, Some(placements)).or_else(|| {
            self.toplevel_under_in(pos, placements)
                .map(|(_, target)| target)
        })
    }

    fn toplevel_under(&self, pos: Point<f64, Logical>) -> Option<(u8, PointerTarget)> {
        self.toplevel_under_in(pos, &self.current_placements())
    }

    fn toplevel_under_in(
        &self,
        pos: Point<f64, Logical>,
        placements: &[(u8, WindowId, Rect)],
    ) -> Option<(u8, PointerTarget)> {
        for &(slot, win_id, rect) in placements.iter().rev() {
            if pointer_point_in_rect(pos, rect)
                && let Some(managed) = self.pointer_window(win_id)
            {
                let origin = (rect.x as f64, rect.y as f64).into();
                if let Some(target) = self.content_under(managed, pos, origin) {
                    return Some((slot, target));
                }
            }
        }
        None
    }
}
