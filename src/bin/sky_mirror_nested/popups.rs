//! XDG 弹窗属于父窗口的 surface 树，不分配 Core 窗口、槽位或独立焦点记录。
use super::*;
use smithay::{
    backend::renderer::{
        ImportAll,
        element::{
            Element,
            surface::{WaylandSurfaceRenderElement, render_elements_from_surface_tree},
        },
    },
    desktop::{
        PopupGrab, PopupKeyboardGrab, PopupKind, PopupManager, PopupPointerGrab,
        PopupUngrabStrategy, WindowSurfaceType, find_popup_root_surface, get_popup_toplevel_coords,
        utils::{send_frames_surface_tree, under_from_surface_tree},
    },
    input::pointer::{ClickGrab, Focus},
    wayland::{compositor::get_parent, shell::xdg::SurfaceCachedState},
};

type Origin = Point<i32, Logical>;

/// 只跟踪本次菜单被左按撤销后的宿主边沿，随菜单换代或退场丢弃。
enum LeftDismissal {
    AwaitRelease,
    Released,
}

// Resource 的协议号及后端代号都可能跨 Display 相同，原对象数据也必须相同。
fn same_object<R: Resource>(a: &R, b: &R) -> bool {
    !a.id().is_null()
        && a.id() == b.id()
        && a.object_data()
            .zip(b.object_data())
            .is_some_and(|(x, y)| Arc::ptr_eq(x, y))
}

pub(super) struct DirectPopup {
    client: WlClientId,
    owner: WindowId,
    parent: ToplevelSurface,
    popup: PopupSurface,
}

impl DirectPopup {
    fn capture(state: &NestedCompositor, popup: &PopupSurface) -> Option<Self> {
        let parent = popup.get_parent_surface()?;
        let owner = *state.surface_to_window.get(&parent.id())?;
        let w = state.windows.get(&owner)?;
        let client = w._client_id.as_ref()?;
        let role = popup.xdg_popup();
        // new_popup 内后端尚未装回新角色的数据。Smithay 已先登记原角色，
        // 从当前 Shell 的登记表比对两份 Arc，另外由 Display 核两种 ID 及面。
        let known = state
            .xdg_shell_state
            .popup_surfaces()
            .iter()
            .rev()
            .find(|p| p.xdg_popup().id() == role.id())?;
        (w.window_id == owner
            && w.publishable(&state.display_handle)
            && state.core.registry.is_alive(owner)
            && state
                .toplevel_to_window
                .get(&w.toplevel.xdg_toplevel().id())
                == Some(&owner)
            && same_object(w.toplevel.wl_surface(), &parent)
            && popup.alive()
            && state.local_role(popup.wl_surface(), role, client)
            && same_object(known.wl_surface(), popup.wl_surface())
            && same_object(known.xdg_popup(), role))
        .then(|| Self {
            client: client.clone(),
            owner,
            parent: w.toplevel.clone(),
            popup: popup.clone(),
        })
    }

    fn matches(&self, other: &PopupSurface) -> bool {
        same_object(self.popup.wl_surface(), other.wl_surface())
            && same_object(self.popup.xdg_popup(), other.xdg_popup())
    }

    fn bound_to(&self, state: &NestedCompositor, cut: &PeerCut) -> bool {
        self.client == cut.client
            && self.owner == cut.window
            && self.parent.wl_surface().id() == cut.sid
            && self.parent.xdg_toplevel().id() == cut.tid
            && self.popup.wl_surface().id().same_client_as(&cut.sid)
            && self.popup.xdg_popup().id().same_client_as(&cut.sid)
            && state.windows.get(&cut.window).is_some_and(|w| {
                same_object(self.parent.wl_surface(), w.toplevel.wl_surface())
                    && same_object(self.parent.xdg_toplevel(), w.toplevel.xdg_toplevel())
            })
    }
}

// 只为一次未写入的菜单重试保留原 A。销毁凭据只可消费一次。
struct MenuRetry {
    cut: PeerCut,
    menu: DirectPopup,
    destroyed: Option<DirectPopup>,
}

struct ActivePopup {
    owner: WindowId,
    grab: PopupGrab<NestedCompositor>,
    left: Option<LeftDismissal>,
}

/// Smithay 管理树与抓取链。记录在此的序号只对应已经转发的用户输入。
#[derive(Default)]
pub(super) struct Popups {
    manager: PopupManager,
    retry: Option<Box<MenuRetry>>,
    active: Option<ActivePopup>,
    press: Option<(WindowId, Serial)>,
    pressed_surface: Option<WlSurface>,
    drawn: Vec<WlSurface>,
    visible: HashSet<Id>,
}

impl NestedCompositor {
    fn live_menu(&self, cut: &PeerCut) -> Option<DirectPopup> {
        let CutKind::WithMenu(id, serial) = &cut.kind else {
            return None;
        };
        let active = self.popups.active.as_ref()?;
        let target = active.grab.current_grab()?;
        let keyboard = self.seat.get_keyboard()?;
        if active.left.is_some()
            || active.grab.has_ended()
            || active.grab.serial() != *serial
            || !self.host_focused
            || self.core.compositor.focus.window != Some(active.owner)
            || self.pointer_window(active.owner).is_none()
            || target.id() != *id
            || id.same_client_as(&cut.sid)
            || !same_object(&target, &keyboard.current_focus()?)
            || keyboard.with_grab(|s, g| s == *serial && g.is::<PopupKeyboardGrab<Self>>())
                != Some(true)
            || self.pointer_drag.is_some()
            || self.started_source.is_some()
            || self.dragging_divider
            || self.divider_drag_button.is_some()
            || !self.seat_buttons.is_empty()
            || self.click_map.is_some()
            || self.popups.press.is_some()
            || self.popups.pressed_surface.is_some()
        {
            return None;
        }
        let PopupKind::Xdg(popup) = self.popups.manager.find_popup(&target)? else {
            return None;
        };
        let menu = DirectPopup::capture(self, &popup)?;
        (menu.owner == active.owner
            && menu.client != cut.client
            && same_object(&target, popup.wl_surface()))
        .then_some(menu)
    }

    pub(super) fn remember_menu_retry(&mut self, cut: &PeerCut) {
        self.popups.retry = self.live_menu(cut).map(|menu| {
            Box::new(MenuRetry {
                cut: cut.clone(),
                menu,
                destroyed: None,
            })
        });
    }

    fn same_menu(&self, retry: &MenuRetry) -> bool {
        self.live_menu(&retry.cut).is_some_and(|m| {
            m.owner == retry.menu.owner
                && m.client == retry.menu.client
                && retry.menu.matches(&m.popup)
                && same_object(m.parent.wl_surface(), retry.menu.parent.wl_surface())
                && same_object(m.parent.xdg_toplevel(), retry.menu.parent.xdg_toplevel())
        })
    }

    fn single_departure(&self, queue: &[PeerCut], retry: &MenuRetry, tip: &DirectPopup) -> bool {
        let cut = &retry.cut;
        queue == std::slice::from_ref(cut)
            && self.tail.is_none()
            && tip.bound_to(self, cut)
            && self
                .display_handle
                .backend_handle()
                .get_client_data(cut.client.clone())
                .is_err()
            && !self
                .windows
                .iter()
                .any(|(&id, w)| id != cut.window && w._client_id.as_ref() == Some(&cut.client))
            && self.xdg_shell_state.popup_surfaces().iter().all(|p| {
                let id = p.wl_surface().id();
                let role = p.xdg_popup().id();
                !id.is_null()
                    && !role.is_null()
                    && id.same_client_as(&role)
                    && !id.same_client_as(&cut.sid)
            })
    }

    fn take_direct_popup(&mut self, popup: &PopupSurface) -> Option<DirectPopup> {
        let parent = popup.get_parent_surface()?;
        let owner = self.surface_to_window.get(&parent.id())?;
        self.windows
            .get_mut(owner)?
            .direct_popups
            .remove(&popup.xdg_popup().id())
    }

    pub(super) fn end_popup(&mut self, popup: &PopupSurface) {
        let origin = self.take_direct_popup(popup);
        if self.cut_gate.is_none() {
            self.popup_changed();
            return;
        }
        // Smithay 已取出角色，回调返回后才清父指针。这里仅消费登记，不碰指针锁。
        if let Some(CutGate::Retry(queue)) = &self.cut_gate
            && let Some(retry) = &self.popups.retry
            && retry.destroyed.is_none()
            && let Some(tip) = origin
            && tip.matches(popup)
            && popup
                .get_parent_surface()
                .is_some_and(|p| same_object(&p, tip.parent.wl_surface()))
            && self.single_departure(queue, retry, &tip)
        {
            self.popups.retry.as_mut().unwrap().destroyed = Some(tip);
            return;
        }
        self.stop_interleaving();
    }

    pub(super) fn drop_menu_retry(&mut self) {
        self.popups.retry = None;
    }

    pub(super) fn deferred_popup(&self) -> bool {
        self.popups
            .retry
            .as_ref()
            .is_some_and(|r| r.destroyed.is_some())
    }

    // 只有已延期的回调限制后继队列。指针抓类型和原号由 revoke_departed 紧邻撤权非阻塞复查。
    pub(super) fn check_popup_retry(
        &mut self,
        queue: &[PeerCut],
    ) -> Result<(), (WindowId, CutError)> {
        if let Some(retry) = &self.popups.retry
            && let Some(tip) = &retry.destroyed
        {
            if !self.single_departure(queue, retry, tip) || !self.same_menu(retry) {
                return Err((retry.cut.window, CutError::Changed));
            }
        } else {
            self.popups.retry = None;
        }
        Ok(())
    }

    pub(super) fn settle_popup_retry(&mut self) -> Result<(), CutError> {
        if let Some(retry) = &self.popups.retry {
            // 已撤权并首删。只清树，沿用随后的布局同步完成一次指针重判和重绘。
            self.popups.manager.cleanup();
            let CutKind::WithMenu(_, serial) = retry.cut.kind else {
                return Err(CutError::PostWriteFault);
            };
            if !self.same_menu(retry)
                || !self.seat.get_pointer().is_some_and(|p| {
                    p.try_matches_grab::<PopupPointerGrab<Self>>(serial) == Ok(true)
                })
            {
                return Err(CutError::PostWriteFault);
            }
        }
        self.settle_removal();
        self.popups.retry = None;
        Ok(())
    }

    /// 读取当前弹窗抓取序号，用于在断连清退前后核对同一把抓。
    pub(super) fn popup_active_serial(&self) -> Option<Serial> {
        self.popups.active.as_ref().map(|menu| menu.grab.serial())
    }

    /// 将处于弹窗上的键盘目标映射回其 Core 窗口，供可见性判断使用。
    pub(super) fn popup_owner(&self) -> Option<WindowId> {
        self.popups.active.as_ref().map(|menu| menu.owner)
    }

    pub(super) fn popup_focus(&self) -> Option<WlSurface> {
        self.popups.active.as_ref()?.grab.current_grab()
    }

    /// 拖放撤销必须保留解映前的归属，即使该面当前已不能接收指针。
    pub(super) fn drag_owner(&self, s: &WlSurface) -> Option<WindowId> {
        let root = content::root_of(s);
        if let Some(id) = self.surface_to_window.get(&root.id()) {
            return Some(*id);
        }
        let popup = self.popups.manager.find_popup(&root)?;
        let parent = find_popup_root_surface(&popup).ok()?;
        self.surface_to_window.get(&parent.id()).copied()
    }

    /// 隐式抓取跟随表面身份。弹窗移位或被覆盖后，按下时的坐标已不能证明归属。
    pub(super) fn click_owner(&self, surface: &WlSurface) -> Option<WindowId> {
        use smithay::backend::renderer::utils::with_renderer_surface_state;
        if !surface.is_alive() {
            return None;
        }
        if self.content_root(surface).is_some() {
            return self.child_owner(surface);
        }
        // 弹窗树仍以 Smithay 的缓冲视图和父链为准。
        let mut root = surface.clone();
        loop {
            if !with_renderer_surface_state(&root, |state| state.view().is_some())? {
                return None;
            }
            let Some(parent) = get_parent(&root) else {
                break;
            };
            root = parent;
        }
        let id = self.drag_owner(&root)?;
        self.pointer_window(id).map(|_| id)
    }

    pub(super) fn revoke_content_press(&mut self, id: &ObjectId) {
        if self
            .popups
            .pressed_surface
            .as_ref()
            .is_some_and(|s| content::descends_from(s, id))
        {
            self.forget_press();
        }
    }

    /// 撤权前核对已登记的按压面与根窗口，遇到空标识拒绝整次清理。
    pub(super) fn valid_press_ids(&self) -> bool {
        self.popups
            .pressed_surface
            .as_ref()
            .is_none_or(|s| !s.id().is_null())
            && self.popups.press.is_none_or(|(id, _)| {
                self.windows
                    .get(&id)
                    .is_some_and(|w| !w.surface_id.is_null())
            })
    }

    /// 仅遗忘属于已核实离表连接代的按压，不释放其他客户端的弹窗抓取。
    pub(super) fn revoke_generation_press(&mut self, anchor: &ObjectId) {
        let owns = |s: &ObjectId| !s.is_null() && s.same_client_as(anchor);
        let root = self.popups.press.and_then(|(id, _)| self.windows.get(&id));
        if root.is_some_and(|w| owns(&w.surface_id))
            || self
                .popups
                .pressed_surface
                .as_ref()
                .is_some_and(|s| owns(&s.id()))
        {
            self.forget_press();
        }
    }

    pub(super) fn forget_press(&mut self) {
        self.popups.press = None;
        self.popups.pressed_surface = None;
    }

    pub(super) fn owns_popup_pointer(&self, pointer: &PointerHandle<Self>) -> bool {
        self.popups.active.as_ref().is_some_and(|menu| {
            let serial = menu.grab.serial();
            pointer.with_grab(|s, g| s == serial && g.is::<PopupPointerGrab<Self>>()) == Some(true)
        })
    }

    /// 在真实左按交给 Smithay 前核对两把抓。回调返回后再确认是本次按下撤了菜单。
    pub(super) fn popup_left_press(&self, pointer: &PointerHandle<Self>) -> Option<Serial> {
        let serial = self.popups.active.as_ref()?.grab.serial();
        let keyboard = self.seat.get_keyboard()?;
        (self.owns_popup_pointer(pointer)
            && keyboard.with_grab(|s, g| s == serial && g.is::<PopupKeyboardGrab<Self>>())
                == Some(true))
        .then_some(serial)
    }

    /// 已 dismiss 的角色在销毁前仍可能让 has_ended 返回假。与 cleanup_popups 一样
    /// 核对回根，且只接受键焦已还给同一活根、指针无目标、两把抓都已退出的情形。
    fn popup_returned_to_root(&self, pointer: &PointerHandle<Self>) -> bool {
        let Some(id) = self.popup_owner() else {
            return false;
        };
        let Some(window) = self.pointer_window(id) else {
            return false;
        };
        let root = window.toplevel.wl_surface();
        self.host_focused
            && self.core.compositor.focus.window == Some(id)
            && self.pointer_drag.is_none()
            && !pointer.is_grabbed()
            && pointer.current_focus().is_none()
            && self.popup_focus().as_ref() == Some(root)
            && self
                .seat
                .get_keyboard()
                .is_some_and(|k| !k.is_grabbed() && k.current_focus().as_ref() == Some(root))
    }

    pub(super) fn observe_popup_dismissal(
        &mut self,
        pointer: &PointerHandle<Self>,
        serial: Serial,
    ) {
        if self.popup_returned_to_root(pointer)
            && let Some(menu) = &mut self.popups.active
            && menu.grab.serial() == serial
        {
            menu.left = Some(LeftDismissal::AwaitRelease);
        }
    }

    /// 首次宿主左放即结束等待。别键仍在握时直接作废，后续孤立左放不能补领。
    /// Cancel 在内部配平时不会经过这里。
    pub(super) fn observe_popup_left_release(&mut self) {
        if let Some(menu) = &mut self.popups.active
            && matches!(menu.left, Some(LeftDismissal::AwaitRelease))
        {
            menu.left = (self.host_focused
                && self.seat_buttons.is_empty()
                && self.divider_drag_button.is_none()
                && self.pointer_drag.is_none()
                && self.seat.get_pointer().is_some_and(|p| !p.is_grabbed()))
            .then_some(LeftDismissal::Released);
        }
    }

    /// 下一次左按即消费，未命中分隔条也不能留给以后的点击。
    pub(super) fn take_popup_left_release(&mut self) -> bool {
        matches!(
            self.popups
                .active
                .as_mut()
                .and_then(|menu| menu.left.take()),
            Some(LeftDismissal::Released)
        )
    }

    pub(super) fn finish_popup_for_divider(&mut self, pointer: &PointerHandle<Self>) -> bool {
        if !self.seat_buttons.is_empty()
            || self.popups.press.is_some()
            || self.popups.pressed_surface.is_some()
            || self.retarget_after_dispatch
            || !self.popup_returned_to_root(pointer)
        {
            return false;
        }
        self.finish_popup_grab();
        true
    }

    /// GTK 可在按钮释放后才发出 grab，请求中仍携带按下时的 serial。
    pub(super) fn remember_press(&mut self, serial: Serial, target: Option<WlSurface>) {
        self.popups.pressed_surface = target.clone();
        self.popups.press = target.and_then(|surface| {
            let id = self.click_owner(&surface)?;
            (self.host_focused && self.core.compositor.focus.window == Some(id))
                .then_some((id, serial))
        });
    }

    /// xdg_positioner 坐标以父窗口的 window_geometry 原点为准。
    /// 使用整个输出作为可调整区域，菜单可以越过分屏边界。
    pub(super) fn position_popup(&self, surface: &PopupSurface, positioner: PositionerState) {
        let kind = PopupKind::Xdg(surface.clone());
        let Ok(root) = find_popup_root_surface(&kind) else {
            return;
        };
        let Some(&id) = self.surface_to_window.get(&root.id()) else {
            return;
        };
        let Some((_, _, rect)) = self
            .current_placements()
            .into_iter()
            .find(|(_, w, _)| *w == id)
        else {
            return;
        };
        let parent = window_origin(&root, rect) + get_popup_toplevel_coords(&kind);
        let bounds = Rectangle::new(
            (-parent.x, -parent.y).into(),
            (
                self.output_size.width as i32,
                self.output_size.height as i32,
            )
                .into(),
        );
        surface.with_pending_state(|pending| {
            pending.positioner = positioner;
            pending.geometry = positioner.get_unconstrained_geometry(bounds);
        });
    }

    pub(super) fn track_popup(&mut self, surface: PopupSurface, positioner: PositionerState) {
        self.position_popup(&surface, positioner);
        if self
            .popups
            .manager
            .track_popup(PopupKind::Xdg(surface.clone()))
            .is_err()
        {
            surface.send_popup_done();
        } else if let Some(origin) = DirectPopup::capture(self, &surface) {
            if let Some(w) = self.windows.get_mut(&origin.owner) {
                w.direct_popups.insert(surface.xdg_popup().id(), origin);
            }
        }
    }

    /// 只接受当前窗口和本 seat 的输入序号，不能夺取别的客户端或 DnD 的抓取。
    pub(super) fn grab_popup(&mut self, surface: PopupSurface, seat: WlSeat, serial: Serial) {
        // 发起过抓取即失去延期资格，即使这次请求未被接受。
        self.take_direct_popup(&surface);
        if self.cut_gate.is_some() {
            self.stop_interleaving();
            return;
        }
        let kind = PopupKind::Xdg(surface.clone());
        let Ok(root) = find_popup_root_surface(&kind) else {
            surface.send_popup_done();
            return;
        };
        let Some(&id) = self.surface_to_window.get(&root.id()) else {
            let _ = PopupManager::dismiss_popup(&root, &kind);
            return;
        };
        let current = self.popups.active.as_ref().map(|menu| menu.grab.serial());
        let keyboard = self.seat.get_keyboard();
        let pointer = self.seat.get_pointer();
        let trusted = self.host_focused
            && self.core.compositor.focus.window == Some(id)
            && (self.popups.press == Some((id, serial))
                || (self.popup_owner() == Some(id) && current == Some(serial)));
        // 同一按下序号也可能启动拖放。检查具体抓取类型，不能只凭序号替换。
        // with_grab 回调持有 handle 的锁，回调内不可重入该 handle。
        let keyboard_busy = keyboard
            .as_ref()
            .and_then(|k| {
                k.with_grab(|s, g| Some(s) != current || !g.is::<PopupKeyboardGrab<Self>>())
            })
            .unwrap_or(false);
        let pointer_busy = pointer
            .as_ref()
            .and_then(|p| {
                p.with_grab(|s, g| {
                    !((s == serial && g.is::<ClickGrab<Self>>())
                        || (Some(s) == current && g.is::<PopupPointerGrab<Self>>()))
                })
            })
            .unwrap_or(false);
        if !trusted || !self.seat.owns(&seat) || keyboard_busy || pointer_busy {
            let _ = PopupManager::dismiss_popup(&root, &kind);
            return;
        }
        let Ok(grab) = self
            .popups
            .manager
            .grab_popup::<Self>(root, kind, &self.seat, serial)
        else {
            return;
        };
        self.forget_press();
        // 旧指针抓取的 unset 会连带释放旧键盘抓取，必须先换指针再装子菜单键盘。
        if let Some(p) = pointer {
            p.set_grab(self, PopupPointerGrab::new(&grab), serial, Focus::Keep);
        }
        if let Some(k) = keyboard {
            k.set_focus(self, grab.current_grab(), serial);
            k.set_grab(self, PopupKeyboardGrab::new(&grab), serial);
        }
        self.popups.active = Some(ActivePopup {
            owner: id,
            grab,
            left: None,
        });
    }

    /// 切换根窗口前中止该菜单链。不能清除随后由其他协议设置的抓取。
    fn finish_popup_grab(&mut self) {
        let Some(ActivePopup { mut grab, .. }) = self.popups.active.take() else {
            return;
        };
        let serial = grab.serial();
        self.forget_press();
        if !grab.has_ended() {
            grab.ungrab(PopupUngrabStrategy::All);
        }
        if let Some(k) = self.seat.get_keyboard().filter(|k| {
            k.with_grab(|s, g| s == serial && g.is::<PopupKeyboardGrab<Self>>()) == Some(true)
        }) {
            k.unset_grab(self);
        }
        if let Some(p) = self.seat.get_pointer().filter(|p| {
            p.with_grab(|s, g| s == serial && g.is::<PopupPointerGrab<Self>>()) == Some(true)
        }) {
            self.cancel_pointer_buttons(&p);
        }
        self.needs_redraw = true;
    }

    /// 宿主失焦或窗口隐藏时，不能让 PopupKeyboardGrab 阻止焦点撤销。
    pub(super) fn reconcile_popups(&mut self) {
        let focused = self
            .core
            .compositor
            .focus
            .window
            .filter(|id| self.host_focused && self.pointer_window(*id).is_some());
        if self.popups.press.is_some_and(|(id, _)| focused != Some(id)) {
            self.forget_press();
        }
        if self.popup_owner().is_some_and(|id| focused != Some(id)) {
            self.finish_popup_grab();
        }
    }

    /// 客户端可直接销毁角色或断连，不能只依赖按钮释放才能恢复父窗口。
    pub(super) fn cleanup_popups(&mut self) {
        self.popups.manager.cleanup();
        if let Some(ActivePopup {
            owner: id, grab, ..
        }) = &self.popups.active
        {
            let target = grab.current_grab();
            let done = grab.has_ended()
                || self
                    .windows
                    .get(id)
                    .is_none_or(|w| target.as_ref() == Some(w.toplevel.wl_surface()));
            if done {
                self.finish_popup_grab();
                self.sync_keyboard_focus();
                self.sync_pointer_focus();
            } else if self
                .seat
                .get_keyboard()
                .is_some_and(|k| k.current_focus() != target)
            {
                self.sync_keyboard_focus();
            }
        }
    }

    pub(super) fn popup_changed(&mut self) {
        self.cleanup_popups();
        self.sync_pointer_focus();
        self.needs_redraw = true;
    }

    /// 弹窗独占 Smithay 的 surface-tree buffer handler。顶层仍由 ManagedWindow
    /// 消费 pending buffer，不能在同一 surface 上同时让两条路径取走 buffer。
    pub(super) fn commit_popup(&mut self, surface: &WlSurface) {
        self.popups.manager.commit(surface);
        let mut parent = surface.clone();
        while let Some(next) = get_parent(&parent) {
            parent = next;
        }
        let Some(PopupKind::Xdg(popup)) = self.popups.manager.find_popup(&parent) else {
            // popup_done 与客户端的最后一次提交可能交错。已撤销但未销毁的角色
            // 仍须接管缓冲区并在后续替换或销毁时释放，不能重新加入可见树。
            if self
                .xdg_shell_state
                .popup_surfaces()
                .iter()
                .any(|p| p.wl_surface() == &parent)
            {
                self.popup_buffers(surface);
            }
            return;
        };
        self.popup_buffers(surface);
        if surface == &parent
            && !popup.is_initial_configure_sent()
            && let Err(error) = popup.send_configure()
        {
            eprintln!("[Sky Mirror] 弹窗首次配置失败: {error}");
        }
        self.needs_redraw = true;
        self.sync_pointer_focus();
    }

    /// Smithay 的树迭代器已累计嵌套偏移，并按子菜单在前的顺序返回。
    /// 绘制与命中共享同一原点，减去客户端阴影造成的 window_geometry 偏移。
    fn popup_surfaces(
        &self,
        placements: Option<&[(u8, WindowId, Rect)]>,
    ) -> Vec<(WlSurface, Origin)> {
        if self.xdg_shell_state.popup_surfaces().is_empty() {
            return Vec::new();
        }
        let mut visible = Vec::new();
        // 绘制和联合命中复用已有布局，仅单查弹窗时按需计算。焦点根优先，组内保序。
        let current;
        let placements = match placements {
            Some(placements) => placements,
            None => {
                current = self.current_placements();
                &current
            }
        };
        let focus = self.core.compositor.focus.window;
        let front = placements.iter().filter(|p| Some(p.1) == focus);
        let rest = placements.iter().filter(|p| Some(p.1) != focus);
        for &(_, id, rect) in front.chain(rest) {
            // 根解映时槽位和弹窗角色仍在，整棵树等根重挂后再参与绘制和帧通知。
            let Some(managed) = self.pointer_window(id) else {
                continue;
            };
            let root = managed.toplevel.wl_surface();
            let origin = window_origin(root, rect);
            for (kind, offset) in PopupManager::popups_for_surface(root) {
                visible.push((
                    kind.wl_surface().clone(),
                    origin + offset - kind.geometry().loc,
                ));
            }
        }
        visible
    }

    pub(super) fn popup_under(&self, pos: Point<f64, Logical>) -> Option<PointerTarget> {
        self.popup_under_in(pos, None)
    }

    pub(super) fn popup_under_in(
        &self,
        pos: Point<f64, Logical>,
        placements: Option<&[(u8, WindowId, Rect)]>,
    ) -> Option<PointerTarget> {
        self.popup_surfaces(placements)
            .into_iter()
            .find_map(|(surface, origin)| {
                under_from_surface_tree(&surface, pos, origin, WindowSurfaceType::ALL)
                    .filter(|(s, _)| self.click_owner(s).is_some())
                    .map(|(s, p)| (s, p.to_f64()))
            })
    }

    pub(super) fn popup_elements<R: ImportAll>(
        &mut self,
        renderer: &mut R,
        placements: &[(u8, WindowId, Rect)],
    ) -> Vec<WaylandSurfaceRenderElement<R>>
    where
        R::TextureId: Clone + 'static,
    {
        let mut elements = Vec::new();
        self.popups.drawn.clear();
        self.popups.visible.clear();
        let output = Rectangle::<i32, Physical>::from_size(
            (
                self.output_size.width as i32,
                self.output_size.height as i32,
            )
                .into(),
        );
        let mut opaque = Vec::new();
        for (surface, origin) in self.popup_surfaces(Some(placements)) {
            let tree: Vec<WaylandSurfaceRenderElement<R>> = render_elements_from_surface_tree(
                renderer,
                &surface,
                origin.to_physical_precise_round(1.),
                1.,
                1.,
                Kind::Unspecified,
            );
            if !tree.is_empty() {
                // 与 draw_render_elements 一样以前景到背景的顺序排除完全遮挡的元素。
                // 同棵树里可能还有未映射、未导入或输出外的子表面。
                for element in &tree {
                    let geometry = element.geometry(1.0.into());
                    if let Some(clip) = geometry.intersection(output)
                        && !clip.subtract_rects(opaque.iter().copied()).is_empty()
                    {
                        self.popups.visible.insert(element.id().clone());
                        opaque.extend(element.opaque_regions(1.0.into()).into_iter().map(
                            |mut r| {
                                r.loc += geometry.loc;
                                r
                            },
                        ));
                    }
                }
                self.popups.drawn.push(surface);
                elements.extend(tree);
            }
        }
        elements
    }

    /// 只在这一帧实际提交后通知参加绘制的弹窗。
    pub(super) fn send_popup_frames(&mut self) {
        for surface in self.popups.drawn.drain(..) {
            send_frames_surface_tree(
                &surface,
                &self.output,
                self.start_time.elapsed(),
                None,
                |s, _| {
                    self.popups
                        .visible
                        .contains(&Id::from_wayland_resource(s))
                        .then(|| self.output.clone())
                },
            );
        }
        self.popups.visible.clear();
    }
}

fn window_origin(root: &WlSurface, rect: Rect) -> Origin {
    with_states(root, |states| {
        let geometry = states
            .cached_state
            .get::<SurfaceCachedState>()
            .current()
            .geometry;
        Point::from((rect.x, rect.y)) + geometry.unwrap_or_default().loc
    })
}
