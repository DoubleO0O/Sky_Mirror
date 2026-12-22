//! 独立会话没有宿主窗口提供的光标。面板和光标在输出坐标绘制，不加入 Core 布局。

use super::{clients::SessionClients, *};
use crate::{
    core::workspace::SlotStackSummary,
    direct::{Control, LaunchAction, Launcher, StatusBar},
};
use smithay::backend::{allocator::Fourcc, renderer::ImportMem};
use smithay::input::pointer::{CursorIcon, CursorImageStatus};
use smithay::wayland::cursor_shape::CursorShapeManagerState;

mod cursor;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
type Element = TextureRenderElement<GlesTexture>;

/// 同一动作可同时出现在两个位置，必须在同一个控件按下并释放。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Target {
    /// 顶栏按钮及其空白区。
    Bar(Control),
    /// 居中面板的应用按钮。
    Panel(LaunchAction),
    /// 面板外的遮罩，只用于收起帮助。
    Backdrop,
}

/// 鼠标按下到释放期间始终归同一方。即使窗口中途出现也不能把孤立的释放送给它。
#[derive(Default)]
enum Press {
    #[default]
    None,
    Cancelled,
    Button(Target),
}

impl Press {
    fn update(&mut self, state: ButtonState, target: Option<Target>) -> (bool, Option<Target>) {
        match state {
            ButtonState::Pressed => {
                if matches!(self, Self::None)
                    && let Some(action) = target
                {
                    *self = Self::Button(action);
                }
                (!matches!(self, Self::None), None)
            }
            ButtonState::Released => match std::mem::take(self) {
                Self::None => (false, None),
                Self::Cancelled => (true, None),
                Self::Button(action) => (true, target.filter(|&hit| hit == action)),
            },
        }
    }
}

/// 该输出仅在收到形状请求后创建对应纹理。客户端可以隐藏指针，
/// 但不能让合成器自己的面板继承隐藏状态。光标纹理随本次上下文释放。
struct Cursor {
    icon: Option<CursorIcon>,
    textures: HashMap<CursorIcon, GlesTexture>,
}

impl Default for Cursor {
    fn default() -> Self {
        Self {
            icon: Some(CursorIcon::Default),
            textures: HashMap::new(),
        }
    }
}

impl Cursor {
    fn texture(&mut self, renderer: &mut GlesRenderer, icon: CursorIcon) -> Result<GlesTexture> {
        let slot = match self.textures.entry(icon) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(renderer.import_memory(
                    &cursor::pixels(icon)?,
                    Fourcc::Argb8888,
                    (CURSOR_W, CURSOR_H).into(),
                    false,
                )?)
            }
        };
        Ok(slot.clone())
    }

    /// 新图案栅格化或导入失败时仍复用默认箭头，热点必须与实际纹理一致。
    /// 只有默认箭头本身也无法创建才向原有绘制路径传播错误。
    fn element(
        &mut self,
        renderer: &mut GlesRenderer,
        pos: Point<f64, Logical>,
        show_panel: bool,
    ) -> Result<Option<Element>> {
        let icon = if show_panel {
            Some(CursorIcon::Default)
        } else {
            self.icon
        };
        let Some(icon) = icon else { return Ok(None) };
        let (texture, actual) = match self.texture(renderer, icon) {
            Ok(texture) => (texture, icon),
            Err(error) if icon == CursorIcon::Default => return Err(error),
            Err(_) => (
                self.texture(renderer, CursorIcon::Default)?,
                CursorIcon::Default,
            ),
        };
        let (hot_x, hot_y) = cursor::hotspot(actual);
        Ok(Some(TextureRenderElement::from_static_texture(
            Id::new(),
            renderer.context_id(),
            (pos.x.floor() - hot_x, pos.y.floor() - hot_y),
            texture,
            1,
            Transform::Normal,
            None,
            None,
            None,
            None,
            Kind::Cursor,
        )))
    }
}

/// 只有直接登录会话持有此对象。纹理始终留在创建它们的 GLES 上下文内。
#[derive(Default)]
pub(super) struct Desktop {
    pub(super) clients: SessionClients,
    panels: HashMap<Option<LaunchAction>, GlesTexture>,
    bar: Option<(StatusBar, GlesTexture)>,
    _cursor_shapes: Option<CursorShapeManagerState>,
    cursor: Cursor,
    press: Press,
    // 面板期间按下的其它按钮在面板关闭后也要配对吞掉释放。
    held_buttons: HashSet<u32>,
}

impl Desktop {
    /// 每个独立会话的 Display 只注册一次，随 Display 销毁。普通嵌套输出不注册。
    pub(super) fn on_display(display: &DisplayHandle) -> Self {
        Self {
            _cursor_shapes: Some(CursorShapeManagerState::new::<NestedCompositor>(display)),
            ..Self::default()
        }
    }

    /// 请求已由分发入口校验。这里只变更绘制状态，不能从回调重入指针锁。
    /// 位图内容仍走原有箭头回退，不能沿用上一个命名形状或隐藏状态。
    pub(super) fn set_cursor(&mut self, image: CursorImageStatus) -> bool {
        let next = match image {
            CursorImageStatus::Named(icon) => Some(icon),
            CursorImageStatus::Hidden => None,
            CursorImageStatus::Surface(_) => Some(CursorIcon::Default),
        };
        if self.cursor.icon == next {
            return false;
        }
        self.cursor.icon = next;
        true
    }

    /// 未配对的按压或已取消但仍应接收释放的按钮都要求原帧正常读回。
    pub(super) fn pointer_idle(&self) -> bool {
        matches!(self.press, Press::None) && self.held_buttons.is_empty()
    }

    /// 取消操作但保留释放事件的归属。
    pub(super) fn cancel_press(&mut self) {
        if matches!(self.press, Press::Button(_)) {
            self.press = Press::Cancelled;
        }
    }

    /// 宿主失焦时清除按下状态和客户端光标。重新进入窗口后由该客户端重新指定图案。
    pub(super) fn reset_input(&mut self) {
        self.press = Press::None;
        self.cursor.icon = Some(CursorIcon::Default);
        self.held_buttons.clear();
    }

    /// 光标单独返回，始终绘制在弹窗上方。状态栏与空桌面面板在弹窗下方。
    pub(super) fn elements(
        &mut self,
        renderer: &mut GlesRenderer,
        size: Size<i32, Physical>,
        pos: Point<f64, Logical>,
        show_panel: bool,
        status: Option<StatusBar>,
    ) -> Result<(Option<Element>, Vec<Element>)> {
        let mut result = Vec::with_capacity(2);
        let cursor = self.cursor.element(renderer, pos, show_panel)?;
        if let Some(status) = status {
            // 单项缓存。普通移动和应用重绘复用 GPU 纹理，标题、焦点或悬停变化时替换。
            if self.bar.as_ref().is_none_or(|(old, _)| *old != status) {
                let texture = renderer.import_memory(
                    &status.rasterize()?,
                    Fourcc::Argb8888,
                    (status.width, StatusBar::HEIGHT).into(),
                    false,
                )?;
                self.bar = Some((status, texture));
            }
            if let Some((_, texture)) = &self.bar {
                result.push(TextureRenderElement::from_static_texture(
                    Id::new(),
                    renderer.context_id(),
                    (0., 0.),
                    texture.clone(),
                    1,
                    Transform::Normal,
                    None,
                    None,
                    None,
                    None,
                    Kind::Unspecified,
                ));
            }
        } else {
            self.bar = None;
        }
        if show_panel {
            let rect = Launcher::bounds(size, self.bar.is_some());
            let hover = Launcher::hit_test(rect, pos.x, pos.y);
            let panel = match self.panels.entry(hover) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(renderer.import_memory(
                        &Launcher::rasterize(hover)?,
                        Fourcc::Argb8888,
                        (Launcher::WIDTH, Launcher::HEIGHT).into(),
                        false,
                    )?)
                }
            };
            result.push(TextureRenderElement::from_static_texture(
                Id::new(),
                renderer.context_id(),
                (f64::from(rect.loc.x), f64::from(rect.loc.y)),
                panel.clone(),
                1,
                Transform::Normal,
                None,
                Some(Rectangle::from_size(
                    (f64::from(Launcher::WIDTH), f64::from(Launcher::HEIGHT)).into(),
                )),
                Some((rect.size.w, rect.size.h).into()),
                None,
                Kind::Unspecified,
            ));
        }
        Ok((cursor, result))
    }
}

impl NestedCompositor {
    /// 复用已显示快捷键的启动面板。现有客户抓取或分隔线拖动不能被面板打断。
    pub(super) fn set_direct_help(&mut self, visible: bool) {
        if self.help_visible == visible
            || (visible
                && (!self.host_focused
                    || self.dragging_divider
                    || !self.forwarded_buttons.is_empty()
                    || self.popup_owner().is_some()
                    || self.seat.get_pointer().is_some_and(|p| p.is_grabbed())))
        {
            return;
        }
        if let Some(desktop) = &mut self.desktop {
            desktop.cancel_press();
            self.help_visible = visible;
            self.refresh_text_focus();
            // 面板切换截断之前的点击授权，不能在收起后凭旧序号弹出菜单。
            self.forget_popup_press();
            self.needs_redraw = true;
            self.sync_pointer_focus();
        }
    }

    /// 焦点标题只从当前可见布局对应的记录获取，隐藏的非空格另行计数。
    pub(super) fn status_bar(
        &self,
        placements: &[(u8, WindowId, Rect)],
        summaries: &[SlotStackSummary],
    ) -> Option<StatusBar> {
        if self.bar_height() == 0 || !self.host_focused {
            return None;
        }
        let occupied = summaries
            .iter()
            .filter(|s| s.active_window.is_some())
            .count();
        if occupied == 0 {
            return None;
        }
        let focused = placements
            .iter()
            .find(|(_, id, _)| Some(*id) == self.core.compositor.focus.window);
        let title = focused
            .and_then(|(_, id, _)| self.core.registry.get(*id))
            .map(|record| {
                if record.title.is_empty() {
                    record.app_id.as_deref().unwrap_or("Untitled")
                } else {
                    record.title.as_str()
                }
            })
            .unwrap_or("No visible window");
        let width = self.output_size.width as i32;
        Some(StatusBar {
            width,
            title: title.to_owned(),
            layout: self.core.compositor.current_workspace()?.layout,
            slot: focused.map(|(slot, _, _)| *slot),
            hidden: occupied.saturating_sub(placements.len()),
            hover: StatusBar::hit(width, self.pointer_location.x, self.pointer_location.y),
        })
    }

    pub(super) fn launch(&mut self, action: LaunchAction, slot: Option<u8>) {
        let Some(desktop) = &mut self.desktop else {
            return;
        };
        let result = match action {
            LaunchAction::Terminal => desktop.clients.start_terminal(
                &self.config.terminal_command,
                &self.socket_name,
                slot,
            ),
            LaunchAction::Files => desktop.clients.start_files(&self.socket_name),
        };
        if let Err(error) = result {
            eprintln!("[Sky Mirror] 启动 {action:?} 失败: {error}");
        }
    }

    /// 有菜单或已在客户端按下时，释放仍归原目标。状态栏不接管在途抓取。
    pub(super) fn desktop_target(&self) -> Option<Target> {
        let pos = self.pointer_location;
        if !self.host_focused
            || self.dragging_divider
            || !self.forwarded_buttons.is_empty()
            || self.popup_owner().is_some()
            || self.seat.get_pointer().is_some_and(|p| p.is_grabbed())
            || self.popup_under(pos).is_some()
        {
            return None;
        }
        let width = self.output_size.width as i32;
        let workspace = self.core.compositor.current_workspace()?;
        let has_bar = self.bar_height() > 0
            && workspace
                .slots
                .iter()
                .any(|slot| workspace.slot_window(slot.id).is_some());
        if has_bar && let Some(control) = StatusBar::hit(width, pos.x, pos.y) {
            return Some(Target::Bar(control));
        }
        if self.help_visible || self.current_placements().is_empty() {
            let size = (width, self.output_size.height as i32).into();
            return Launcher::hit_test(Launcher::bounds(size, has_bar), pos.x, pos.y)
                .map(Target::Panel)
                .or(self.help_visible.then_some(Target::Backdrop));
        }
        None
    }

    /// 只接管左键在可见按钮上的完整点击，不干扰真实客户端的按键或分隔线拖动。
    pub(super) fn launcher_button(&mut self, code: u32, state: ButtonState) -> bool {
        if self.desktop.is_none() {
            return false;
        }
        if code != 0x110 {
            let Some(desktop) = &mut self.desktop else {
                return false;
            };
            return match state {
                ButtonState::Pressed if self.help_visible => {
                    desktop.held_buttons.insert(code);
                    true
                }
                ButtonState::Released => desktop.held_buttons.remove(&code),
                _ => false,
            };
        }
        let target = self.desktop_target();
        let Some(desktop) = &mut self.desktop else {
            return false;
        };
        let (owned, action) = desktop.press.update(state, target);
        if action.is_some() && self.help_visible {
            self.set_direct_help(false);
        }
        match action {
            Some(Target::Bar(Control::Launch(action)) | Target::Panel(action)) => {
                self.launch(action, None)
            }
            Some(Target::Bar(Control::Layout(mode))) => {
                self.core.dispatch_action(match mode {
                    LayoutMode::Grid => Action::SetLayoutGrid,
                    LayoutMode::Split => Action::SetLayoutSplit,
                    LayoutMode::Fullscreen => Action::SetLayoutFullscreen,
                });
                self.sync_layout_for(LayoutChange::Navigation);
            }
            Some(Target::Bar(Control::Background) | Target::Backdrop) | None => {}
        }
        owned
    }
}

const CURSOR_W: i32 = 24;
const CURSOR_H: i32 = 28;

#[cfg(test)]
mod tests {
    use super::*;
    use ButtonState::{Pressed, Released};
    use Target::Panel;

    #[test]
    fn launcher_captures_only_a_matching_press_and_release() {
        let mut desktop = Desktop::default();
        let files = Some(Panel(LaunchAction::Files));
        let terminal = Some(Panel(LaunchAction::Terminal));
        assert_eq!(desktop.press.update(Pressed, None), (false, None));
        assert_eq!(desktop.press.update(Released, files), (false, None));
        assert_eq!(desktop.press.update(Pressed, terminal), (true, None));
        assert_eq!(desktop.press.update(Released, files), (true, None));
        assert!(desktop.pointer_idle());
        desktop.press.update(Pressed, terminal);
        assert!(!desktop.pointer_idle());
        desktop.cancel_press();
        // 取消启动操作后仍欠一次释放，不能让检查点越过它。
        assert!(!desktop.pointer_idle());
        assert_eq!(desktop.press.update(Released, terminal), (true, None));
        assert!(desktop.pointer_idle());
        desktop.press.update(Pressed, files);
        assert_eq!(desktop.press.update(Released, files), (true, files));
        assert_eq!(desktop.press.update(Released, files), (false, None));
    }

    #[test]
    fn named_cursor_state_resets_without_allocating_for_unused_shapes() {
        // 请求只改变绘制选择。未绘制的形状不能留下纹理或在失焦后复活。
        let mut desktop = Desktop::default();
        assert!(!desktop.set_cursor(CursorImageStatus::Named(CursorIcon::Default)));
        assert!(desktop.set_cursor(CursorImageStatus::Named(CursorIcon::Wait)));
        assert!(desktop.set_cursor(CursorImageStatus::Hidden));
        assert!(!desktop.set_cursor(CursorImageStatus::Hidden));
        desktop.reset_input();
        assert_eq!(desktop.cursor.icon, Some(CursorIcon::Default));
        assert!(desktop.cursor.textures.is_empty());
    }

    #[test]
    fn cursor_has_clear_background_and_a_visible_tip() {
        let pixels = cursor::pixels(CursorIcon::Default).unwrap();
        assert_eq!(pixels.len(), (CURSOR_W * CURSOR_H * 4) as usize);
        assert_eq!(pixels[3], 0);
        assert_eq!(pixels[((2 * CURSOR_W + 2) * 4 + 3) as usize], 255);
    }
}
