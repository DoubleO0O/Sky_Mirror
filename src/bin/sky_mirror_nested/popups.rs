//! XDG 弹窗属于父窗口的 surface 树，不分配 Core 窗口、槽位或独立焦点记录。
use super::*;
use smithay::{
    backend::renderer::{
        element::{
            Element,
            surface::{WaylandSurfaceRenderElement, render_elements_from_surface_tree},
        },
        utils::on_commit_buffer_handler,
    },
    desktop::{
        PopupGrab, PopupKeyboardGrab, PopupKind, PopupManager, PopupPointerGrab,
        PopupUngrabStrategy, WindowSurfaceType, find_popup_root_surface, get_popup_toplevel_coords,
        utils::under_from_surface_tree,
    },
    input::pointer::{ClickGrab, Focus},
    wayland::compositor::{TraversalAction, get_parent, with_surface_tree_downward},
};

type Origin = Point<i32, Logical>;

/// Smithay 管理树与抓取链。记录在此的序号只对应已经转发的用户输入。
#[derive(Default)]
pub(super) struct Popups {
    manager: PopupManager,
    active: Option<(WindowId, PopupGrab<NestedCompositor>)>,
    press: Option<(WindowId, Serial)>,
    drawn: Vec<WlSurface>,
    visible: HashSet<Id>,
    /// 父窗口和菜单可能在同一轮提交。首次 configure 需要本轮最终的客户区和布局。
    waiting: Vec<PopupSurface>,
}

impl NestedCompositor {
    /// 将处于弹窗上的键盘目标映射回其 Core 窗口，供可见性判断使用。
    pub(super) fn popup_owner(&self) -> Option<WindowId> {
        self.popups.active.as_ref().map(|(id, _)| *id)
    }

    pub(super) fn popup_focus(&self) -> Option<WlSurface> {
        self.popups.active.as_ref()?.1.current_grab()
    }

    /// 打开或收起会话面板都使之前转发的输入序号失效。
    #[cfg(feature = "smithay-session")]
    pub(super) fn forget_popup_press(&mut self) {
        self.popups.press = None;
    }

    /// GTK 可在按钮释放后才发出 grab，请求中仍携带按下时的 serial。
    pub(super) fn remember_press(&mut self, serial: Serial, target: Option<WlSurface>) {
        #[cfg(feature = "smithay-session")]
        if self.desktop.is_some() && self.help_visible {
            return;
        }
        self.popups.press = target.and_then(|surface| {
            let id = self
                .surface_to_window
                .get(&surface.id())
                .copied()
                .or_else(|| {
                    let popup = self.popups.manager.find_popup(&surface)?;
                    let root = find_popup_root_surface(&popup).ok()?;
                    self.surface_to_window.get(&root.id()).copied()
                })?;
            (self.host_focused && self.core.compositor.focus.window == Some(id))
                .then_some((id, serial))
        });
    }

    /// xdg_positioner 坐标以父窗口的 window_geometry 原点为准。
    /// 使用去除状态栏的工作区作为可调整区域，菜单可以越过分屏边界。
    pub(super) fn position_popup(
        &self,
        surface: &PopupSurface,
        positioner: PositionerState,
    ) -> bool {
        let kind = PopupKind::Xdg(surface.clone());
        let Ok(root) = find_popup_root_surface(&kind) else {
            return false;
        };
        let Some(&id) = self.surface_to_window.get(&root.id()) else {
            return false;
        };
        let Some((_, _, rect)) = self
            .current_placements()
            .into_iter()
            .find(|(_, w, _)| *w == id)
        else {
            return false;
        };
        let mut placed = positioner;
        if surface.get_parent_surface().as_ref() == Some(&root)
            && let Some(view) = self.windows.get(&id).and_then(|w| w.views.current)
        {
            placed.anchor_rect = view.popup_anchor(rect, positioner.anchor_rect);
        }
        let parent = window_origin(rect) + get_popup_toplevel_coords(&kind);
        let bounds = Rectangle::new(
            (-parent.x, self.bar_height() as i32 - parent.y).into(),
            (
                self.output_size.width as i32,
                self.layout_size().height as i32,
            )
                .into(),
        );
        surface.with_pending_state(|pending| {
            pending.positioner = positioner;
            pending.geometry = placed.get_unconstrained_geometry(bounds);
        });
        true
    }

    pub(super) fn track_popup(&mut self, surface: PopupSurface, positioner: PositionerState) {
        surface.with_pending_state(|pending| pending.positioner = positioner);
        if self
            .popups
            .manager
            .track_popup(PopupKind::Xdg(surface.clone()))
            .is_err()
        {
            surface.send_popup_done();
        }
    }

    /// 只接受当前窗口和本 seat 的输入序号，不能夺取别的客户端或 DnD 的抓取。
    pub(super) fn grab_popup(&mut self, surface: PopupSurface, seat: WlSeat, serial: Serial) {
        let kind = PopupKind::Xdg(surface.clone());
        let Ok(root) = find_popup_root_surface(&kind) else {
            surface.send_popup_done();
            return;
        };
        let Some(&id) = self.surface_to_window.get(&root.id()) else {
            let _ = PopupManager::dismiss_popup(&root, &kind);
            return;
        };
        let current = self.popups.active.as_ref().map(|(_, g)| g.serial());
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
        self.popups.press = None;
        // 旧指针抓取的 unset 会连带释放旧键盘抓取，必须先换指针再装子菜单键盘。
        if let Some(p) = pointer {
            p.set_grab(self, PopupPointerGrab::new(&grab), serial, Focus::Keep);
        }
        if let Some(k) = keyboard {
            k.set_focus(self, grab.current_grab(), serial);
            k.set_grab(self, PopupKeyboardGrab::new(&grab), serial);
        }
        self.popups.active = Some((id, grab));
    }

    /// 切换根窗口前中止该菜单链。不能清除随后由其他协议设置的抓取。
    fn finish_popup_grab(&mut self) {
        let Some((_, mut grab)) = self.popups.active.take() else {
            return;
        };
        let serial = grab.serial();
        self.popups.press = None;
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
            p.unset_grab(
                self,
                SERIAL_COUNTER.next_serial(),
                self.start_time.elapsed().as_millis() as u32,
            );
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
            .filter(|_| self.host_focused);
        if self.popups.press.is_some_and(|(id, _)| focused != Some(id)) {
            self.popups.press = None;
        }
        if self.popup_owner().is_some_and(|id| focused != Some(id)) {
            self.finish_popup_grab();
        }
    }

    /// 客户端可直接销毁角色或断连，不能只依赖按钮释放才能恢复父窗口。
    pub(super) fn cleanup_popups(&mut self) {
        self.popups.manager.cleanup();
        self.popups.waiting.retain(PopupSurface::alive);
        if let Some((id, grab)) = &self.popups.active {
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
                on_commit_buffer_handler::<Self>(surface);
            }
            return;
        };
        on_commit_buffer_handler::<Self>(surface);
        if surface == &parent && !popup.is_initial_configure_sent() {
            let kind = PopupKind::Xdg(popup.clone());
            let pending = find_popup_root_surface(&kind)
                .ok()
                .and_then(|root| self.surface_to_window.get(&root.id()))
                .and_then(|id| self.windows.get(id))
                .is_some_and(|window| window.pending_buffer.is_some());
            if pending {
                if !self.popups.waiting.contains(&popup) {
                    self.popups.waiting.push(popup);
                }
            } else {
                self.configure_initial_popup(&popup);
            }
        }
        self.needs_redraw = true;
        self.sync_pointer_focus();
    }

    /// 根窗口不可见时结束菜单。已销毁或已结束的菜单不能因延后配置而重新进入树。
    fn configure_initial_popup(&self, popup: &PopupSurface) {
        if !popup.alive() || popup.is_initial_configure_sent() {
            return;
        }
        let kind = PopupKind::Xdg(popup.clone());
        let positioner = popup.with_pending_state(|pending| pending.positioner);
        if self.position_popup(popup, positioner) {
            if let Err(error) = popup.send_configure() {
                eprintln!("[Sky Mirror] 弹窗首次配置失败: {error}");
            }
        } else if let Ok(root) = find_popup_root_surface(&kind) {
            let _ = PopupManager::dismiss_popup(&root, &kind);
        } else {
            popup.send_popup_done();
        }
    }

    /// 顶层缓冲区已按顺序消费完毕，菜单现在能按最终布局完成首次握手。
    pub(super) fn configure_waiting_popups(&mut self) {
        for popup in std::mem::take(&mut self.popups.waiting) {
            if self.popups.manager.find_popup(popup.wl_surface()).is_some() {
                self.configure_initial_popup(&popup);
            }
        }
    }

    /// Smithay 的树迭代器已累计嵌套偏移，并按子菜单在前的顺序返回。
    /// 绘制与命中共享同一原点，减去客户端阴影造成的 window_geometry 偏移。
    fn popup_surfaces(&self) -> Vec<(WlSurface, Origin)> {
        // 非抓取弹窗可以与帮助共存。面板在前时统一暂停绘制、命中和帧回调，
        // 收起后仅恢复仍然存活且父窗口可见的弹窗。
        #[cfg(feature = "smithay-session")]
        if self.desktop.is_some() && self.help_visible {
            return Vec::new();
        }
        // 候选框在前景，命中后不点穿到另一槽。复用原有绘制与回调批次，
        // 不进入 PopupManager 的 XDG 父子树或抓取链。
        let mut visible: Vec<_> = self.candidate_surface().into_iter().collect();
        if self.xdg_shell_state.popup_surfaces().is_empty() {
            return visible;
        }
        let mut placements = self.current_placements();
        placements.sort_by_key(|(_, id, _)| Some(*id) != self.core.compositor.focus.window);
        for (_, id, rect) in placements {
            let Some(managed) = self.windows.get(&id) else {
                continue;
            };
            let root = managed.toplevel.wl_surface();
            let origin = window_origin(rect);
            for (kind, offset) in PopupManager::popups_for_surface(root) {
                visible.push((
                    kind.wl_surface().clone(),
                    origin + offset - kind.geometry().loc,
                ));
            }
        }
        visible
    }

    /// 按下后即使指针滑出原表面，隐式抓取仍然有效。核对起点是否还在
    /// 可见布局或弹窗树中，不能仅按当前指针位置判定，也不能把子表面当作顶层。
    pub(super) fn click_owner_visible(&self, owner: &WlSurface) -> bool {
        #[cfg(feature = "smithay-session")]
        if self.desktop.is_some() && self.help_visible {
            return false;
        }
        if let Some(id) = self.surface_to_window.get(&owner.id()) {
            return self
                .current_placements()
                .iter()
                .any(|(_, win, _)| win == id);
        }
        // 弹窗可以只提交空缓冲区而保留角色。起点到弹窗根之间每一级
        // 都必须仍有已映射的内容，不能只检查角色是否存活。
        use smithay::backend::renderer::utils::with_renderer_surface_state;
        let mut root = owner.clone();
        loop {
            if with_renderer_surface_state(&root, |state| state.view().is_some()) != Some(true) {
                return false;
            }
            let Some(parent) = get_parent(&root) else {
                break;
            };
            root = parent;
        }
        self.popup_surfaces()
            .into_iter()
            .any(|(surface, _)| surface == root)
    }

    pub(super) fn popup_under(
        &self,
        pos: Point<f64, Logical>,
    ) -> Option<(WlSurface, Point<f64, Logical>)> {
        self.popup_surfaces()
            .into_iter()
            .find_map(|(surface, origin)| {
                under_from_surface_tree(&surface, pos, origin, WindowSurfaceType::ALL)
                    .map(|(s, p)| (s, p.to_f64()))
            })
    }

    pub(super) fn popup_elements(
        &mut self,
        renderer: &mut GlesRenderer,
    ) -> Vec<WaylandSurfaceRenderElement<GlesRenderer>> {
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
        for (surface, origin) in self.popup_surfaces() {
            let tree: Vec<WaylandSurfaceRenderElement<GlesRenderer>> =
                render_elements_from_surface_tree(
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

    /// 弹窗和子表面只取参加本次合成的回调，与顶层窗口共用同一次提交与完成通知。
    pub(super) fn collect_popup_frames(&mut self, batch: &mut FrameBatch) {
        for surface in self.popups.drawn.drain(..) {
            with_surface_tree_downward(
                &surface,
                (),
                |_, _, _| TraversalAction::DoChildren(()),
                |s, states, _| {
                    if self.popups.visible.contains(&Id::from_wayland_resource(s)) {
                        batch.0.extend(
                            states
                                .cached_state
                                .get::<SurfaceAttributes>()
                                .current()
                                .frame_callbacks
                                .drain(..)
                                .map(|cb| (None, cb)),
                        );
                    }
                },
                |_, _, _| true,
            );
        }
        self.popups.visible.clear();
    }
}

/// 布局原点已经是裁去顶层阴影的客户区原点，弹窗不能再累加一次顶层偏移。
fn window_origin(rect: Rect) -> Origin {
    Point::from((rect.x, rect.y))
}
