//! 顶层客户区的坐标变换。提交、绘制、指针命中都使用同一份逻辑矩形。
use super::*;
use smithay::{
    backend::renderer::{Texture, buffer_dimensions},
    utils::Buffer,
    wayland::shell::xdg::SurfaceCachedState,
};

/// 源区域以 wl_surface 的逻辑坐标表示。阴影在缓冲区内，但不占布局分配的客户区。
#[derive(Debug, PartialEq, Clone, Copy)]
pub(super) struct SurfaceView {
    pub(super) scale: i32,
    pub(super) transform: Transform,
    full: Size<i32, Logical>,
    src: Rectangle<i32, Logical>,
}

/// 当前提交与最后一次导入成功的纹理可能属于不同的几何。失去缓冲区后，
/// 在下一次 attach 前，不能把后续空提交的几何套到保留下来的旧像素上。
#[derive(Default)]
pub(super) struct Views {
    pub(super) current: Option<SurfaceView>,
    imported: Option<SurfaceView>,
    lost: bool,
}

impl Views {
    pub(super) fn imported(&mut self) {
        self.imported = self.current;
    }

    pub(super) fn lost(&mut self) {
        self.lost = true;
        self.current = self.imported;
    }
}

impl ManagedWindow {
    /// 先于 GLES 导入即可按本次提交命中。只更新几何时，当前纹理与几何一起生效。
    pub(super) fn update_view(&mut self) {
        if !self.mapped {
            self.views = Views::default();
            return;
        }
        if self.pending_buffer.is_some() {
            self.views.lost = false;
        } else if self.views.lost {
            return;
        }
        let size = self
            .pending_buffer
            .as_ref()
            .and_then(buffer_dimensions)
            .or_else(|| self.texture.as_ref().map(Texture::size));
        let next = size.and_then(|size| {
            with_states(self.toplevel.wl_surface(), |states| {
                let geometry = states
                    .cached_state
                    .get::<SurfaceCachedState>()
                    .current()
                    .geometry;
                let mut attrs = states.cached_state.get::<SurfaceAttributes>();
                let current = attrs.current();
                SurfaceView::new(
                    size,
                    current.buffer_scale,
                    current.buffer_transform.into(),
                    geometry,
                )
            })
        });
        self.views.current = next;
        if self.pending_buffer.is_none() {
            self.views.imported();
        }
    }
}

impl SurfaceView {
    fn new(
        size: Size<i32, Buffer>,
        scale: i32,
        transform: Transform,
        geometry: Option<Rectangle<i32, Logical>>,
    ) -> Option<Self> {
        if scale < 1 {
            return None;
        }
        let full = size.to_logical(scale, transform);
        if full.w <= 0 || full.h <= 0 {
            return None;
        }
        // 客户端可能提交超出缓冲区的坐标。使用饱和运算，禁止从溢出的矩形采样。
        let mut src = Rectangle::from_size(full);
        if let Some(g) = geometry {
            let x = g.loc.x.max(0);
            let y = g.loc.y.max(0);
            let right = g.loc.x.saturating_add(g.size.w).min(full.w);
            let bottom = g.loc.y.saturating_add(g.size.h).min(full.h);
            if right <= x || bottom <= y {
                return None;
            }
            src = Rectangle::new((x, y).into(), (right - x, bottom - y).into());
        }
        Some(Self {
            scale,
            transform,
            full,
            src,
        })
    }

    /// 顶层位置器以客户区原点为基准。只缩放锚框，不缩放菜单纹理及其子菜单。
    /// 分别换算两条边，避免非整倍缩放时右边缘出现额外的舍入偏差。
    pub(super) fn popup_anchor(
        self,
        rect: Rect,
        anchor: Rectangle<i32, Logical>,
    ) -> Rectangle<i32, Logical> {
        let axis = |start: i32, span: i32, source: i32, target: u32| {
            let convert = |edge: i32| {
                (f64::from(edge.clamp(0, source)) * f64::from(target) / f64::from(source)).round()
                    as i32
            };
            let left = convert(start);
            let right = convert(start.saturating_add(span));
            (left, (right - left).max(1))
        };
        let (x, w) = axis(anchor.loc.x, anchor.size.w, self.src.size.w, rect.width);
        let (y, h) = axis(anchor.loc.y, anchor.size.h, self.src.size.h, rect.height);
        Rectangle::new((x, y).into(), (w, h).into())
    }

    /// Smithay 0.7 的静态纹理元素以目标大小为变换支点。先在完整源图内旋转，
    /// 再换算到该元素的支点，避免非正向缓冲区在卡片缩放时采到纹理之外。
    pub(super) fn element_src(self, dst: Size<i32, Logical>) -> Rectangle<f64, Logical> {
        let src = self.src.to_f64();
        if self.transform == Transform::Normal || self.full == dst {
            return src;
        }
        let oriented = self.transform.transform_rect_in(src, &self.full.to_f64());
        // 镜像加旋转仍是反射，逆变换为自身。
        let inverse = if self.transform.flipped() {
            self.transform
        } else {
            self.transform.invert()
        };
        inverse.transform_rect_in(oriented, &self.transform.transform_size(dst.to_f64()))
    }

    /// Smithay 的 motion 向客户端发送“事件位置减去原点”。按当前点反算原点，
    /// 使未跟上 configure 的旧帧、非等比缩放和阴影偏移与实际绘制一致。
    pub(super) fn origin(self, pos: Point<f64, Logical>, rect: Rect) -> Point<f64, Logical> {
        let src = self.src.to_f64();
        let local = Point::from((
            src.loc.x + (pos.x - rect.x as f64) * src.size.w / rect.width.max(1) as f64,
            src.loc.y + (pos.y - rect.y as f64) * src.size.h / rect.height.max(1) as f64,
        ));
        pos - local
    }
}

impl NestedCompositor {
    /// ClickGrab 在按下时固定了原点。拖动期间按抓取窗口的实时几何修正事件坐标，
    /// 包括指针已移出窗口的情况。弹窗、拖放与真实输出位置不受此补偿影响。
    pub(super) fn click_offset(&self, pos: Point<f64, Logical>) -> Point<f64, Logical> {
        let offset = || {
            let pointer = self.seat.get_pointer()?;
            if pointer.with_grab(|_, grab| grab.is::<ClickGrab<Self>>()) != Some(true) {
                return None;
            }
            let (owner, origin) = pointer.grab_start_data()?.focus?;
            let id = self.surface_to_window.get(&owner.id())?;
            let view = self.windows.get(id)?.views.current?;
            let (_, _, rect) = self
                .current_placements()
                .into_iter()
                .find(|(_, win, _)| win == id)?;
            Some(origin - view.origin(pos, rect))
        };
        offset().unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_import_retains_the_last_uploaded_transform_and_geometry() {
        let mut views = Views::default();
        let old = SurfaceView::new((480, 360).into(), 2, Transform::Normal, None);
        views.current = old;
        views.imported();
        views.current = SurfaceView::new((360, 480).into(), 1, Transform::_90, None);
        views.lost();
        assert_eq!(views.current, old);
        views.lost();
        assert_eq!(views.current, old);
    }

    #[test]
    fn surface_view_clips_geometry_before_sampling_even_at_integer_limits() {
        let size = (480, 360).into();
        let geometry = Rectangle::new((-10, 6).into(), (100, i32::MAX).into());
        let view = SurfaceView::new(size, 2, Transform::Normal, Some(geometry)).unwrap();
        assert_eq!(view.src, Rectangle::new((0, 6).into(), (90, 174).into()));
        let outside = Rectangle::new((i32::MAX, 0).into(), (15, 10).into());
        assert!(SurfaceView::new(size, 1, Transform::Normal, Some(outside)).is_none());
        assert!(SurfaceView::new(size, 0, Transform::Normal, None).is_none());
        assert_eq!(
            SurfaceView::new(size, 2, Transform::_90, None).unwrap().src,
            Rectangle::from_size((180, 240).into())
        );
    }

    #[test]
    fn transformed_element_samples_only_the_committed_source_for_every_orientation() {
        let geometry = Rectangle::new((12, 8).into(), (140, 101).into());
        let dst = Size::from((311, 72));
        for transform in [
            Transform::Normal,
            Transform::_90,
            Transform::_180,
            Transform::_270,
            Transform::Flipped,
            Transform::Flipped90,
            Transform::Flipped180,
            Transform::Flipped270,
        ] {
            let view = SurfaceView::new((640, 480).into(), 2, transform, Some(geometry)).unwrap();
            // 与 TextureRenderElement::src 的换算相同，最终采样必须来自原纹理的目标像素。
            assert_eq!(
                view.element_src(dst)
                    .to_buffer(2., transform, &dst.to_f64()),
                geometry
                    .to_f64()
                    .to_buffer(2., transform, &view.full.to_f64())
            );
        }
    }
}
