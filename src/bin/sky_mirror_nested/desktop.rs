//! 独立会话没有宿主窗口提供的光标。面板和光标在输出坐标绘制，不加入 Core 布局。

use super::{clients::SessionClients, *};
use crate::direct::{LaunchAction, Launcher};
use smithay::backend::{allocator::Fourcc, renderer::ImportMem};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
type Element = TextureRenderElement<GlesTexture>;

/// 鼠标按下到释放期间始终归同一方。即使窗口中途出现也不能把孤立的释放送给它。
#[derive(Default)]
enum Press {
    #[default]
    None,
    Cancelled,
    Button(LaunchAction),
}

impl Press {
    fn update(
        &mut self,
        state: ButtonState,
        target: Option<LaunchAction>,
    ) -> (bool, Option<LaunchAction>) {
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
    cursor: Option<GlesTexture>,
    press: Press,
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
    }

    /// 列表先放前景光标。面板只在没有可见窗口时出现，命中与绘制共用同一几何。
    pub(super) fn elements(
        &mut self,
        renderer: &mut GlesRenderer,
        size: Size<i32, Physical>,
        pos: Point<f64, Logical>,
        empty: bool,
    ) -> Result<Vec<Element>> {
        let mut result = Vec::with_capacity(2);
        if self.cursor.is_none() {
            self.cursor = Some(renderer.import_memory(
                &cursor_pixels()?,
                Fourcc::Argb8888,
                (CURSOR_W, CURSOR_H).into(),
                false,
            )?);
        }
        if let Some(cursor) = self.cursor.as_ref() {
            result.push(TextureRenderElement::from_static_texture(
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
            ));
        }
        if empty {
            let hover = Launcher::hit_test(size, pos.x, pos.y);
            let rect = Launcher::bounds(size);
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
        Ok(result)
    }
}

impl NestedCompositor {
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

    /// 只接管左键在可见按钮上的完整点击，不干扰真实客户端的按键或分隔线拖动。
    pub(super) fn launcher_button(&mut self, code: u32, state: ButtonState) -> bool {
        if code != 0x110 || self.desktop.is_none() {
            return false;
        }
        let pos = self.pointer_location;
        let target =
            if self.host_focused && !self.help_visible && self.current_placements().is_empty() {
                let size = (
                    self.output_size.width as i32,
                    self.output_size.height as i32,
                )
                    .into();
                Launcher::hit_test(size, pos.x, pos.y)
            } else {
                None
            };
        let Some(desktop) = &mut self.desktop else {
            return false;
        };
        let (owned, action) = desktop.press.update(state, target);
        if let Some(action) = action {
            self.launch(action, None);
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
    use LaunchAction::{Files, Terminal};

    #[test]
    fn launcher_captures_only_a_matching_press_and_release() {
        let mut desktop = Desktop::default();
        assert_eq!(desktop.press.update(Pressed, None), (false, None));
        assert_eq!(desktop.press.update(Released, Some(Files)), (false, None));
        assert_eq!(desktop.press.update(Pressed, Some(Terminal)), (true, None));
        assert_eq!(desktop.press.update(Released, Some(Files)), (true, None));
        desktop.press.update(Pressed, Some(Terminal));
        desktop.cancel_press();
        assert_eq!(desktop.press.update(Released, Some(Terminal)), (true, None));
        desktop.press.update(Pressed, Some(Files));
        assert_eq!(
            desktop.press.update(Released, Some(Files)),
            (true, Some(Files))
        );
        assert_eq!(desktop.press.update(Released, Some(Files)), (false, None));
    }

    #[test]
    fn cursor_has_clear_background_and_a_visible_tip() {
        let pixels = cursor_pixels().unwrap();
        assert_eq!(pixels.len(), (CURSOR_W * CURSOR_H * 4) as usize);
        assert_eq!(pixels[3], 0);
        assert_eq!(pixels[((2 * CURSOR_W + 2) * 4 + 3) as usize], 255);
    }
}
