//! 独立会话没有宿主窗口提供的光标。面板和光标在输出坐标绘制，不加入 Core 布局。

use super::{clients::SessionClients, *};
use crate::{
    core::workspace::SlotStackSummary,
    direct::{Control, LaunchAction, Launcher, StatusBar},
};
use smithay::backend::{allocator::Fourcc, renderer::ImportMem};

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

/// 只有直接登录会话持有此对象。纹理始终留在创建它们的 GLES 上下文内。
#[derive(Default)]
pub(super) struct Desktop {
    pub(super) clients: SessionClients,
    panels: HashMap<Option<LaunchAction>, GlesTexture>,
    bar: Option<(StatusBar, GlesTexture)>,
    cursor: Option<GlesTexture>,
    press: Press,
    // 面板期间按下的其它按钮在面板关闭后也要配对吞掉释放。
    held_buttons: HashSet<u32>,
}

impl Desktop {
    /// 取消操作但保留释放事件的归属。
    pub(super) fn cancel_press(&mut self) {
        if matches!(self.press, Press::Button(_)) {
            self.press = Press::Cancelled;
        }
    }

    pub(super) fn reset_press(&mut self) {
        self.press = Press::None;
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
    ) -> Result<(Element, Vec<Element>)> {
        let mut result = Vec::with_capacity(2);
        if self.cursor.is_none() {
            self.cursor = Some(renderer.import_memory(
                &cursor_pixels()?,
                Fourcc::Argb8888,
                (CURSOR_W, CURSOR_H).into(),
                false,
            )?);
        }
        let cursor = self.cursor.as_ref().ok_or("未能创建光标纹理")?;
        let cursor = TextureRenderElement::from_static_texture(
            Id::new(),
            renderer.context_id(),
            (pos.x.floor() - 2., pos.y.floor() - 2.),
            cursor.clone(),
            1,
            Transform::Normal,
            None,
            None,
            None,
            None,
            Kind::Cursor,
        );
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
                self.sync_layout_and_configure();
            }
            Some(Target::Bar(Control::Background) | Target::Backdrop) | None => {}
        }
        owned
    }
}

const CURSOR_W: i32 = 24;
const CURSOR_H: i32 = 28;

/// 与面板相同的预乘 BGRA8 纹理。深色轮廓在浅色文件管理器上仍可见。
fn cursor_pixels() -> Result<Vec<u8>> {
    let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, CURSOR_W, CURSOR_H)?;
    {
        let ctx = cairo::Context::new(&surface)?;
        ctx.move_to(2., 2.);
        for (x, y) in [
            (2., 22.),
            (7.4, 16.8),
            (12., 26.),
            (16.1, 24.),
            (11.5, 15.),
            (19.3, 15.),
        ] {
            ctx.line_to(x, y);
        }
        ctx.close_path();
        ctx.set_line_join(cairo::LineJoin::Round);
        ctx.set_line_width(2.2);
        ctx.set_source_rgb(0.04, 0.07, 0.12);
        ctx.stroke_preserve()?;
        ctx.set_source_rgb(0.96, 0.99, 1.);
        ctx.fill()?;
    }
    let mut bytes = surface.take_data()?.to_vec();
    if cfg!(target_endian = "big") {
        for px in bytes.as_chunks_mut::<4>().0 {
            px.reverse();
        }
    }
    Ok(bytes)
}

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
        desktop.press.update(Pressed, terminal);
        desktop.cancel_press();
        assert_eq!(desktop.press.update(Released, terminal), (true, None));
        desktop.press.update(Pressed, files);
        assert_eq!(desktop.press.update(Released, files), (true, files));
        assert_eq!(desktop.press.update(Released, files), (false, None));
    }
    #[test]
    fn cursor_has_clear_background_and_a_visible_tip() {
        let pixels = cursor_pixels().unwrap();
        assert_eq!(pixels.len(), (CURSOR_W * CURSOR_H * 4) as usize);
        assert_eq!(pixels[3], 0);
        assert_eq!(pixels[((2 * CURSOR_W + 2) * 4 + 3) as usize], 255);
    }
}
