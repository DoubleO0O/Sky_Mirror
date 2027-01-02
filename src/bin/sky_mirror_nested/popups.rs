//! XDG 弹窗属于父窗口的 surface 树，不分配 Core 窗口、槽位或独立焦点记录。
use super::*;
use smithay::{
    backend::input::ButtonState,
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
    input::pointer::{ClickGrab, Focus, GrabStartData},
    wayland::{
        compositor::{SurfaceData, get_parent},
        shell::xdg::{
            SurfaceCachedState, XDG_POPUP_ROLE, XdgPopupSurfaceData, XdgPopupSurfaceRoleAttributes,
        },
    },
};

type Origin = Point<i32, Logical>;
const BTN_RIGHT: u32 = 273;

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
    // 开菜单键与此后实投的按下分开记录，不能用旧菜单号重建 Click。
    opener: Option<(u32, WlSurface)>,
    presses: Vec<MenuPress>,
    held_over_popup: bool,
}

impl ActivePopup {
    fn release(&mut self, button: u32) {
        if self.opener.as_ref().is_some_and(|(b, _)| *b == button) {
            self.opener = None;
        }
        self.presses.retain(|p| p.start.button != button);
    }
}

struct MenuPress {
    owner: WindowId,
    revoked: bool,
    popup: Option<PopupSurface>,
    serial: Serial,
    start: GrabStartData<NestedCompositor>,
    map: Option<content::Mapping>,
}

impl MenuPress {
    fn surface(&self) -> &WlSurface {
        &self.start.focus.as_ref().expect("仅登记有目标的按下").0
    }

    fn valid(&self, state: &NestedCompositor) -> bool {
        let surface = self.surface();
        !self.revoked
            && state.click_owner(surface) == Some(self.owner)
            && match &self.popup {
                None => state.content_root(surface) == Some(self.owner),
                Some(role) => {
                    role.alive() && same_object(role.wl_surface(), &content::root_of(surface))
                }
            }
    }
}

pub(super) enum PopupPress {
    Forward,
    Enter,
    Blocked,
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
            self.expire_menu_presses(None);
            self.resume_menu_click(popup);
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
        self.expire_menu_presses(Some(id));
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

    // 在映射或角色失效的当次撤销。即便下一次提交重新挂图，也不能找回旧按下。
    // 普通 Leave 不会使原面失效。
    fn expire_menu_presses(&mut self, removed: Option<&ObjectId>) {
        if self.cut_gate.is_some()
            || self
                .popups
                .active
                .as_ref()
                .is_none_or(|m| m.presses.is_empty())
        {
            return;
        }
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let Some(serial) = self.popup_grab_serial(&pointer) else {
            return;
        };
        while let Some(press) = self.popups.active.as_ref().and_then(|menu| {
            menu.presses.iter().find(|p| {
                removed.is_some_and(|id| content::descends_from(p.surface(), id)) || !p.valid(self)
            })
        }) {
            let button = press.start.button;
            // 拒绝退账也不允许同对象重挂后复活。保留来源，便于再次核对原抓。
            if let Some(menu) = &mut self.popups.active {
                for p in &mut menu.presses {
                    if p.start.button == button {
                        p.revoked = true;
                    }
                }
            }
            let Some(i) = self.seat_buttons.iter().position(|&b| b == button) else {
                break;
            };
            if !pointer.discard_revoked_popup_button(serial, &self.seat_buttons, button) {
                break;
            }
            self.seat_buttons.remove(i);
            if let Some(menu) = &mut self.popups.active {
                menu.presses.retain(|p| p.start.button != button);
            }
        }
    }

    // 同客另一窗口的无抓弹窗不能切开持续按住的交互。必须仍在原面，
    // 才能按原始缩放和偏移送运动。移过空白、菜单自身或其他连接照常重判。
    pub(super) fn menu_motion_target(
        &mut self,
        under: Option<&PointerTarget>,
    ) -> Option<(PointerTarget, Point<f64, Logical>)> {
        let menu = self.popups.active.as_mut()?;
        menu.held_over_popup = false;
        let (target, _) = under?;
        let menu = self.popups.active.as_ref()?;
        let press = menu.presses.first()?;
        let pointer = self.seat.get_pointer()?;
        if press.owner != menu.owner
            || self.pointer_drag.is_some()
            || self.dragging_divider
            || !target.id().same_client_as(&press.surface().id())
            || self.content_root(target).is_some()
            || self.click_owner(target)? == menu.owner
            || self.popup_grab_serial(&pointer).is_none()
            || !same_object(&pointer.current_focus()?, press.surface())
            || !menu.presses.iter().all(|p| {
                self.seat_buttons.contains(&p.start.button)
                    && p.valid(self)
                    && same_object(p.surface(), press.surface())
            })
        {
            return None;
        }
        let location = press.map.map_or(self.pointer_location, |map| {
            press.start.location + map.displacement(self.pointer_location - press.start.location)
        });
        let focus = press.start.focus.clone()?;
        self.popups.active.as_mut()?.held_over_popup = true;
        Some((focus, location))
    }

    // 宿主已实放，但同客另一窗口的弹窗无权接收原面开头的后半段。
    // 撤权时若曾拒绝退账，重挂也不得把旧放投给新映射。
    pub(super) fn finish_unroutable_release(
        &mut self,
        pointer: &PointerHandle<Self>,
        button: u32,
        index: usize,
    ) -> bool {
        let Some(menu) = &self.popups.active else {
            return false;
        };
        let Some(serial) = self.popup_grab_serial(pointer) else {
            return false;
        };
        let (original, owner, revoked) =
            if let Some((_, s)) = menu.opener.as_ref().filter(|(b, _)| *b == button) {
                (s, menu.owner, false)
            } else if let Some(press) = menu.presses.iter().find(|p| p.start.button == button) {
                (press.surface(), press.owner, press.revoked)
            } else {
                return false;
            };
        if !revoked {
            let Some(focus) = pointer.current_focus() else {
                return false;
            };
            if owner != menu.owner
                || menu.grab.has_ended()
                || same_object(original, &focus)
                || !original.id().same_client_as(&focus.id())
                || self.content_root(&focus).is_some()
                || !self.click_owner(&focus).is_some_and(|id| id != owner)
            {
                return false;
            }
        }
        if pointer.discard_revoked_popup_button(serial, &self.seat_buttons, button) {
            self.seat_buttons.remove(index);
        } else {
            // 仅实放时可按原始收件先后重验一次。来源不全、重复或差集均不猜测。
            let mut original_order: SmallVec<[u32; 4]> = menu
                .opener
                .iter()
                .map(|(code, _)| *code)
                .chain(menu.presses.iter().map(|p| p.start.button))
                .collect();
            if original_order.len() != self.seat_buttons.len()
                || original_order == self.seat_buttons
                || original_order
                    .iter()
                    .enumerate()
                    .any(|(i, b)| original_order[..i].contains(b) || !self.seat_buttons.contains(b))
                || self
                    .seat_buttons
                    .iter()
                    .enumerate()
                    .any(|(i, b)| self.seat_buttons[..i].contains(b) || !original_order.contains(b))
                || self.popup_grab_serial(pointer) != Some(serial)
                || !pointer.discard_revoked_popup_button(serial, &original_order, button)
            {
                return true;
            }
            original_order.retain(|b| *b != button);
            self.seat_buttons = original_order;
        }
        if let Some(menu) = &mut self.popups.active {
            menu.release(button);
        }
        true
    }

    // 仅在同号菜单仍掌握指针时登记。last_under 保留该次指针命中的全局原点，
    // 按下之后的移动、布局变化或键盘输入不能覆盖这个起点。
    pub(super) fn track_menu_button(
        &mut self,
        pointer: &PointerHandle<Self>,
        button: u32,
        state: ButtonState,
        serial: Serial,
        time: u32,
    ) {
        if !self.owns_popup_pointer(pointer) {
            return;
        }
        if state == ButtonState::Released {
            if let Some(menu) = &mut self.popups.active {
                menu.release(button);
                if menu.presses.is_empty() && menu.held_over_popup {
                    self.send_pointer_motion(self.surface_under(self.pointer_location), time);
                }
            }
        } else if let Some((surface, origin)) = &self.last_under
            && pointer
                .current_focus()
                .is_some_and(|f| same_object(&f, surface))
            && let Some(owner) = self.click_owner(surface)
        {
            let popup = if self.content_root(surface).is_some() {
                None
            } else {
                let Some(PopupKind::Xdg(role)) =
                    self.popups.manager.find_popup(&content::root_of(surface))
                else {
                    return;
                };
                Some(role)
            };
            let Some(menu) = &mut self.popups.active else {
                return;
            };
            menu.presses.push(MenuPress {
                owner,
                revoked: false,
                popup,
                serial,
                start: GrabStartData {
                    focus: Some((surface.clone(), *origin)),
                    button,
                    location: pointer.current_location(),
                },
                map: self.click_map,
            });
        }
    }

    // 仅末级角色退出、实收面仍是实际指焦时，原按下才能接续。旧双抓必须完整，
    // 键盘由原菜单的 unset 还给根，随后 cleanup_popups 只收尾旧菜单登记。
    fn resume_menu_click(&mut self, popup: &PopupSurface) {
        let Some(menu) = &self.popups.active else {
            return;
        };
        let Some(press) = menu.presses.first() else {
            return;
        };
        let Some(window) = self.pointer_window(menu.owner) else {
            return;
        };
        let root = window.toplevel.wl_surface();
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        if !self.host_focused
            || self.core.compositor.focus.window != Some(menu.owner)
            || self.pointer_drag.is_some()
            || self.dragging_divider
            || !menu
                .grab
                .current_grab()
                .is_some_and(|s| same_object(&s, root))
            || !press.valid(self)
            || !pointer
                .current_focus()
                .is_some_and(|s| same_object(&s, press.surface()))
            || self.popup_grab_serial(&pointer) != Some(menu.grab.serial())
            || !self
                .seat
                .get_keyboard()
                .and_then(|k| k.current_focus())
                .is_some_and(|s| same_object(&s, popup.wl_surface()))
        {
            return;
        }
        // 一个 Click 只能绑定一个实收面。同连接的其他窗口也可以拥有自己的按下。
        let retire = menu.opener.as_ref().is_some_and(|(b, original)| {
            *b == BTN_RIGHT
                && same_object(original, root)
                && !same_object(original, press.surface())
        });
        if !self.seat_buttons.contains(&press.start.button)
            || !self.seat_buttons.iter().all(|&b| {
                menu.opener.as_ref().is_some_and(|(code, surface)| {
                    *code == b && (retire || same_object(surface, press.surface()))
                }) || menu.presses.iter().any(|p| {
                    p.start.button == b
                        && p.valid(self)
                        && same_object(p.surface(), press.surface())
                })
            })
        {
            return;
        }
        if retire {
            let Some(i) = self.seat_buttons.iter().position(|&b| b == BTN_RIGHT) else {
                return;
            };
            if self.seat_buttons.len() < 2 {
                return;
            }
            if !pointer.discard_pressed_button::<PopupPointerGrab<Self>>(
                menu.grab.serial(),
                &self.seat_buttons,
                BTN_RIGHT,
            ) {
                // 所有前提已成立且当前抓仍是同一把，拒绝意味着按键表不一致。
                // 保留原账，只接已知按下的真实放，不进入普通菜单的整表清理。
                if pointer.try_matches_grab::<PopupPointerGrab<Self>>(menu.grab.serial())
                    == Ok(true)
                {
                    self.click_map = press.map;
                    self.recover_menu_releases(&pointer, press.start.clone(), BTN_RIGHT);
                }
                return;
            }
            self.seat_buttons.remove(i);
        }
        self.click_map = press.map;
        pointer.set_grab(
            self,
            ClickGrab::new(press.start.clone()),
            press.serial,
            Focus::Keep,
        );
    }

    /// 核实登记的菜单仍同时持有原号的键盘抓取和指针抓取。
    pub(super) fn popup_grab_serial(&self, pointer: &PointerHandle<Self>) -> Option<Serial> {
        let serial = self.popups.active.as_ref()?.grab.serial();
        let keyboard = self.seat.get_keyboard()?;
        (self.owns_popup_pointer(pointer)
            && keyboard.with_grab(|s, g| s == serial && g.is::<PopupKeyboardGrab<Self>>())
                == Some(true))
        .then_some(serial)
    }

    /// 跨连接命中未抓取弹窗时，先退出旧菜单，再把真实按下交给默认抓。
    /// 普通根走原有切槽路径。其他仍在握的键不能混入开菜单键的撤销。
    pub(super) fn prepare_popup_press(
        &mut self,
        pointer: &PointerHandle<Self>,
        target: &WlSurface,
    ) -> PopupPress {
        let Some(menu) = &self.popups.active else {
            return PopupPress::Forward;
        };
        let Some(window) = self.pointer_window(menu.owner) else {
            return PopupPress::Forward;
        };
        if target.id().same_client_as(&window.surface_id)
            || pointer.current_focus().is_some()
            || self.core.compositor.focus.window != Some(menu.owner)
            || self.pointer_drag.is_some()
            || self.dragging_divider
            || menu.grab.has_ended()
            || self.popup_grab_serial(pointer).is_none()
        {
            return PopupPress::Forward;
        }
        // 另有实投按下，不能移交。无焦点的新按不入账，对应孤放也不投递。
        if menu
            .presses
            .iter()
            .any(|p| self.seat_buttons.contains(&p.start.button) && p.valid(self))
        {
            return PopupPress::Blocked;
        }
        if !self.seat_buttons.iter().all(|&b| {
            b == BTN_RIGHT
                && menu.opener.as_ref().is_some_and(|(code, s)| {
                    *code == b && same_object(s, window.toplevel.wl_surface())
                })
        }) {
            return PopupPress::Forward;
        }
        self.finish_popup_grab();
        self.sync_keyboard_focus();
        PopupPress::Enter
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

    // 栈下的根必须在当前区唯一归属，且同一槽的另一栈顶确在本轮布局中。
    fn behind_placed_top(ws: &Workspace, id: WindowId, placed: &[(u8, WindowId, Rect)]) -> bool {
        use crate::core::workspace::SlotContent;
        let mut owner = None;
        for slot in &ws.slots {
            let members = match &slot.content {
                SlotContent::Empty => continue,
                SlotContent::Single(one) => std::slice::from_ref(one),
                SlotContent::Stack(stack) => stack.windows.as_slice(),
            };
            for &member in members {
                if member == id && owner.replace(slot).is_some() {
                    return false;
                }
            }
        }
        let Some(slot) = owner else {
            return false;
        };
        let SlotContent::Stack(stack) = &slot.content else {
            return false;
        };
        if ws.slots.iter().filter(|other| other.id == slot.id).count() != 1 {
            return false;
        }
        stack
            .active_window()
            .is_some_and(|top| top != id && placed.iter().any(|p| p.0 == slot.id && p.1 == top))
    }

    // 直接弹窗在初次定位后才登记，申请过抓取即移除。
    fn mapped_hidden_popup(
        &self,
        id: WindowId,
        surface: &PopupSurface,
        placed: &[(u8, WindowId, Rect)],
    ) -> bool {
        let Some(w) = self.windows.get(&id) else {
            return false;
        };
        let Some(origin) = w.direct_popups.get(&surface.xdg_popup().id()) else {
            return false;
        };
        // 根由本端接管缓冲，导入后只留纹理。弹窗由 Smithay 管理，click_owner
        // 同时检查其缓冲视图、管理树和可发布的未解映父根，不要求父根持有焦点。
        surface.alive()
            && origin.owner == id
            && w.window_id == id
            && self.toplevel_to_window.get(&w.toplevel.xdg_toplevel().id()) == Some(&id)
            && origin.matches(surface)
            && same_object(origin.parent.xdg_toplevel(), w.toplevel.xdg_toplevel())
            && w.initial.is_none()
            && w.remap_armed
            && w.last_buffer_error.is_none()
            && (w.pending_buffer.as_ref().is_some_and(|b| b.is_alive()) || w.texture.is_some())
            && self.core.registry.is_alive(id)
            && self.core.compositor.current_workspace().is_some_and(|ws| {
                ws.slots
                    .iter()
                    .any(|slot| ws.slot_window(slot.id) == Some(id))
                    || Self::behind_placed_top(ws, id, placed)
            })
            && self.click_owner(surface.wl_surface()) == Some(id)
            && with_states(surface.wl_surface(), |states| {
                states
                    .data_map
                    .get::<XdgPopupSurfaceData>()
                    .and_then(|data| data.lock().ok())
                    .is_some_and(|role| {
                        role.initial_configure_sent && role.current_serial.is_some()
                    })
            })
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
        let placed = self.current_placements();
        let Some((_, _, rect)) = placed.iter().copied().find(|(_, w, _)| *w == id) else {
            // 无调整且不随父窗变化时只需父窗局部坐标，隐藏时没有可用的输出边界。
            if positioner.constraint_adjustment.is_empty()
                && !positioner.reactive
                && self.mapped_hidden_popup(id, surface, &placed)
            {
                surface.with_pending_state(|pending| {
                    pending.positioner = positioner;
                    pending.geometry = positioner.get_geometry();
                });
            }
            return;
        };
        let parent = window_origin(&root, rect) + get_popup_toplevel_coords(&kind);
        let geometry = self.popup_geometry(parent, positioner);
        surface.with_pending_state(|pending| {
            pending.positioner = positioner;
            pending.geometry = geometry;
        });
    }

    fn popup_geometry(
        &self,
        parent: Origin,
        positioner: PositionerState,
    ) -> Rectangle<i32, Logical> {
        let bounds = Rectangle::new(
            (-parent.x, -parent.y).into(),
            (
                self.output_size.width as i32,
                self.output_size.height as i32,
            )
                .into(),
        );
        positioner.get_unconstrained_geometry(bounds)
    }

    // 布局同步直接给出已内缩矩形。单面提交只查当前根所在的可见槽，
    // 避免为每帧构造全布局，也不能把栈下窗口或隐藏槽当作可见根。
    fn reactive_root(&self, id: WindowId, inset: Option<Rect>) -> Option<(&ManagedWindow, Rect)> {
        let w = self.windows.get(&id)?;
        if w.direct_popups.is_empty()
            || w.window_id != id
            || w.initial.is_some()
            || !w.remap_armed
            || w.last_buffer_error.is_some()
            || !(w.pending_buffer.as_ref().is_some_and(|b| b.is_alive()) || w.texture.is_some())
            || self.surface_to_window.get(&w.surface_id) != Some(&id)
            || self.toplevel_to_window.get(&w.toplevel.xdg_toplevel().id()) != Some(&id)
            || !self.core.registry.is_alive(id)
            || self.pointer_window(id).is_none()
        {
            return None;
        }
        let rect = inset.or_else(|| {
            let ws = self.core.compositor.current_workspace()?;
            let slot = ws.slots.iter().find(|s| ws.slot_window(s.id) == Some(id))?;
            let placed = self
                .core
                .compositor
                .visible_slot_placement(slot.id, self.output_size)?;
            (placed.window == id).then(|| self.inset_rect(placed.rect))
        })?;
        Some((w, rect))
    }

    /// 父窗移动或提交后，仅复查仍在该根的 Smithay 弹窗树中的直系角色。
    /// 返回是否存在有效的已映射弹窗，与是否需要发送配置无关。
    pub(super) fn reconstrain_popups(&self, id: WindowId, inset: Option<Rect>) -> bool {
        let Some((w, rect)) = self.reactive_root(id, inset) else {
            return false;
        };
        let mut mapped = false;
        for (kind, _) in PopupManager::popups_for_surface(w.toplevel.wl_surface()) {
            if let PopupKind::Xdg(popup) = kind {
                // 不短路，仍要逐个处理同根的其他角色。
                mapped |= self.reconstrain_popup(w, &popup, rect);
            }
        }
        mapped
    }

    // 重定位和静止命中共用直属登记及渲染视图检查，均在角色锁外完成。
    fn direct_popup_origin<'a>(
        &self,
        w: &'a ManagedWindow,
        popup: &PopupSurface,
    ) -> Option<&'a DirectPopup> {
        use smithay::backend::renderer::utils::with_renderer_surface_state;

        // 申请过 grab（包括被拒）即失去登记。角色和父面均按原对象核对。
        let origin = w.direct_popups.get(&popup.xdg_popup().id())?;
        let root = w.toplevel.wl_surface();
        if !popup.alive()
            || origin.owner != w.window_id
            || w._client_id.as_ref() != Some(&origin.client)
            || !origin.matches(popup)
            || !same_object(origin.parent.wl_surface(), root)
            || !same_object(origin.parent.xdg_toplevel(), w.toplevel.xdg_toplevel())
            || !self.local_role(popup.wl_surface(), popup.xdg_popup(), &origin.client)
            || with_renderer_surface_state(popup.wl_surface(), |s| s.view().is_some()) != Some(true)
        {
            return None;
        }
        Some(origin)
    }

    fn current_popup_parent<'a>(
        states: &SurfaceData,
        role: &'a XdgPopupSurfaceRoleAttributes,
    ) -> Option<&'a WlSurface> {
        if states.role != Some(XDG_POPUP_ROLE)
            || !role.initial_configure_sent
            || role.current_serial.is_none()
        {
            return None;
        }
        role.parent.as_ref()
    }

    fn reconstrain_popup(&self, w: &ManagedWindow, popup: &PopupSurface, rect: Rect) -> bool {
        let Some(origin) = self.direct_popup_origin(w, popup) else {
            return false;
        };
        let root = w.toplevel.wl_surface();
        // 父原点必须在弹窗角色锁外读取。
        let parent = window_origin(root, rect);
        let supports_reactive = popup.xdg_popup().version() >= 3;
        let mut mapped = false;
        let Some(draft) = with_states(popup.wl_surface(), |states| {
            let mut role = states.data_map.get::<XdgPopupSurfaceData>()?.lock().ok()?;
            if !same_object(Self::current_popup_parent(states, &role)?, root) {
                return None;
            }
            // 当前图已经随父原点移动，草稿与响应性只决定能否再发配置。
            mapped = true;
            if !supports_reactive
                || !role.current.positioner.reactive
                || role.server_pending.is_some()
            {
                return None;
            }
            // 已发队尾优先于已 ACK 未提交项及 current。快移反转时，即使回到
            // current 也可能需要新配置；显式 reposition 的位置器必须原样延续。
            let mut next = *role.current_server_state();
            if !next.positioner.reactive {
                return None;
            }
            let geometry = self.popup_geometry(parent, next.positioner);
            if geometry == next.geometry {
                return None;
            }
            next.geometry = geometry;
            role.server_pending = Some(next);
            Some(next)
        }) else {
            return mapped;
        };

        // 单线程派发中从空槽新建，解锁后直接同步发送，中间不派发其他请求。
        // Smithay 仅在实发时取走草稿。未发时只撤同代角色上仍等于本次的草稿。
        match popup.send_pending_configure() {
            Ok(Some(_)) => return true,
            Ok(None) => {}
            Err(error) => eprintln!("[Sky Mirror] 弹窗自动定位配置失败: {error}"),
        }
        if popup.alive()
            && self
                .xdg_shell_state
                .get_popup(popup.xdg_popup())
                .is_some_and(|p| origin.matches(&p))
        {
            with_states(popup.wl_surface(), |states| {
                if states.role == Some(XDG_POPUP_ROLE)
                    && let Some(data) = states.data_map.get::<XdgPopupSurfaceData>()
                    && let Ok(mut role) = data.lock()
                    && role.parent.as_ref().is_some_and(|p| same_object(p, root))
                    && role.server_pending == Some(draft)
                {
                    role.server_pending = None;
                }
            });
        }
        true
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
        // 只有真实原号 Click 的同根起点能证明仍在握的开菜单键。允许释放后
        // 才请求菜单，但这种请求不携带任何仍在握的开菜单键。
        let opener = self.click_start().and_then(|start| {
            (self.seat_buttons.contains(&start.button)
                && start
                    .focus
                    .as_ref()
                    .is_some_and(|(s, _)| same_object(s, &root)))
            .then(|| (start.button, root.clone()))
        });
        let parent = pointer.as_ref().and_then(|p| self.popup_grab_serial(p));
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
        // 同一根的子菜单接续父级双抓，已经实投的按下也随之保留。
        if let Some(menu) = &mut self.popups.active
            && menu.owner == id
            && parent == Some(menu.grab.serial())
            && grab.previous_serial() == parent
        {
            menu.grab = grab;
            menu.left = None;
            return;
        }
        self.popups.active = Some(ActivePopup {
            owner: id,
            grab,
            left: None,
            opener,
            presses: Vec::new(),
            held_over_popup: false,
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
        self.expire_menu_presses(None);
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
        if self.cleanup_popup_state() {
            self.sync_pointer_focus();
        }
    }

    /// 清理弹窗并同步键焦。返回本次是否结束了菜单抓取，指焦由调用方统一重判。
    fn cleanup_popup_state(&mut self) -> bool {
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
                return true;
            }
            if self
                .seat
                .get_keyboard()
                .is_some_and(|k| k.current_focus() != target)
            {
                self.sync_keyboard_focus();
            }
        }
        false
    }

    pub(super) fn popup_changed(&mut self) {
        // 无抓弹窗消失也会改变命中。与菜单收尾共用这一次同步。
        self.cleanup_popup_state();
        self.sync_pointer_focus();
        self.needs_redraw = true;
    }

    // 提交连接只允许当前弹窗。异客有角色就必须由唯一的持焦菜单通过检查，
    // 即使未映射的角色也不能退回简单根判据。
    fn popup_roles_allow_dedup(&self, surface: &WlSurface, last: &WlSurface) -> bool {
        let id = surface.id();
        let focus = last.id();
        if id.is_null() || focus.is_null() {
            return false;
        }
        let mut found = false;
        let mut peer = None;
        for popup in self.xdg_shell_state.popup_surfaces() {
            let sid = popup.wl_surface().id();
            let role = popup.xdg_popup().id();
            if sid.is_null() || role.is_null() || !sid.same_client_as(&role) || !popup.alive() {
                return false;
            }
            if sid.same_client_as(&id) {
                if found || !same_object(popup.wl_surface(), surface) {
                    return false;
                }
                found = true;
            } else if sid.same_client_as(&focus) {
                if peer.is_some() || !same_object(popup.wl_surface(), last) {
                    return false;
                }
                peer = Some(popup);
            }
        }
        found
            && match peer {
                Some(popup) => self.is_simple_peer_popup(popup),
                None => same_object(last, surface) || self.is_simple_peer_root(surface, last),
            }
    }

    fn is_simple_peer_popup(&self, popup: &PopupSurface) -> bool {
        let surface = popup.wl_surface();
        if !smithay::wayland::compositor::get_children(surface).is_empty() {
            return false;
        }
        // 遍历管理树会读取弹窗位置，必须先释放角色锁。持焦方只读，不触发重定位。
        let Some(parent) = with_states(surface, |states| {
            let role = states.data_map.get::<XdgPopupSurfaceData>()?.lock().ok()?;
            Self::current_popup_parent(states, &role).cloned()
        }) else {
            return false;
        };
        let Some(&id) = self.surface_to_window.get(&parent.id()) else {
            return false;
        };
        let Some((w, _)) = self.reactive_root(id, None) else {
            return false;
        };
        if !same_object(w.toplevel.wl_surface(), &parent) || w.direct_popups.len() != 1 {
            return false;
        }
        let Some(origin) = self.direct_popup_origin(w, popup) else {
            return false;
        };
        // find_popup 也会命中尚未映射的角色，须在当前父窗的实际树中核对面和角色。
        PopupManager::popups_for_surface(&parent)
            .any(|(kind, _)| matches!(kind, PopupKind::Xdg(current) if origin.matches(&current)))
    }

    // 只放行另一连接的简单顶层根。弹窗可能跨槽覆盖它，仍须全局重判面和原点。
    fn is_simple_peer_root(&self, surface: &WlSurface, root: &WlSurface) -> bool {
        let rid = root.id();
        if rid.same_client_as(&surface.id()) {
            return false;
        }
        let Some(&id) = self.surface_to_window.get(&rid) else {
            return false;
        };
        let Some(w) = self.pointer_window(id) else {
            return false;
        };
        w.window_id == id
            && same_object(root, w.toplevel.wl_surface())
            && self.toplevel_to_window.get(&w.toplevel.xdg_toplevel().id()) == Some(&id)
            && self.core.registry.is_alive(id)
            && w.initial.is_none()
            && w.remap_armed
            && w.last_buffer_error.is_none()
            && (w.pending_buffer.as_ref().is_some_and(|b| b.is_alive()) || w.texture.is_some())
            && w.direct_popups.is_empty()
            && !w.content.custom_input()
            && smithay::wayland::compositor::get_children(root).is_empty()
    }

    // 按住、拖放或抓取时，命中缓存未必是实际投递目标。
    fn can_dedup_popup_motion(&self, surface: &WlSurface) -> bool {
        let Some((last, _)) = self.last_under.as_ref() else {
            return false;
        };
        self.host_focused
            && self.cut_gate.is_none()
            && !self.retarget_after_dispatch
            && !self.dragging_divider
            && self.divider_drag_button.is_none()
            && self.pointer_drag.is_none()
            && self.started_source.is_none()
            && self.popups.active.is_none()
            && self.seat_buttons.is_empty()
            && self.click_map.is_none()
            && self.popup_roles_allow_dedup(surface, last)
            && smithay::wayland::compositor::get_children(surface).is_empty()
            && self.seat.get_keyboard().is_some_and(|k| !k.is_grabbed())
            && self.seat.get_pointer().is_some_and(|pointer| {
                !pointer.is_grabbed()
                    && pointer.current_location() == self.pointer_location
                    && pointer
                        .current_focus()
                        .is_some_and(|focus| same_object(&focus, last))
            })
    }

    /// 弹窗独占 Smithay 的 surface-tree buffer handler。顶层仍由 ManagedWindow
    /// 消费 pending buffer，不能在同一 surface 上同时让两条路径取走 buffer。
    pub(super) fn commit_popup(&mut self, surface: &WlSurface) {
        self.popups.manager.commit(surface);
        // Smithay 逐面回调时，同步子树的视图仍可能是旧图或换图时的临时空值。
        // 等实际发布者更新整支视图后，再核对按键归属并重判指焦。
        if smithay::wayland::compositor::is_sync_subsurface(surface) {
            return;
        }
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
                self.expire_menu_presses(None);
            }
            return;
        };
        // popup_buffers 会取走本次赋值，重挂同图和解映也必须走原同步路径。
        let no_assignment = surface == &parent
            && with_states(surface, |st| {
                st.cached_state
                    .get::<SurfaceAttributes>()
                    .current()
                    .buffer
                    .is_none()
            });
        self.popup_buffers(surface);
        self.expire_menu_presses(None);
        let mut mapped = false;
        if surface == &parent {
            if !popup.is_initial_configure_sent() {
                if let Err(error) = popup.send_configure() {
                    eprintln!("[Sky Mirror] 弹窗首次配置失败: {error}");
                }
            } else if let Some(root) = popup.get_parent_surface()
                && let Some(&id) = self.surface_to_window.get(&root.id())
                && let Some((w, rect)) = self.reactive_root(id, None)
            {
                // 首次映射或显式切换到 reactive 要等提交生效，只补判本弹窗。
                mapped = self.reconstrain_popup(w, &popup, rect);
            }
        }
        self.needs_redraw = true;
        if mapped && no_assignment && self.can_dedup_popup_motion(surface) {
            // 无新缓冲也可能改变窗口几何或输入区。按生效视图重算面和原点。
            self.content_changed(&[]);
        } else {
            self.sync_pointer_focus();
        }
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

/// 复用调用方已持有的表面状态，不重复锁根面。
pub(super) fn window_offset(states: &smithay::wayland::compositor::SurfaceData) -> Origin {
    if !states.cached_state.has::<SurfaceCachedState>() {
        return Point::default();
    }
    states
        .cached_state
        .get::<SurfaceCachedState>()
        .current()
        .geometry
        .unwrap_or_default()
        .loc
}

fn window_origin(root: &WlSurface, rect: Rect) -> Origin {
    Point::from((rect.x, rect.y)) + with_states(root, window_offset)
}
