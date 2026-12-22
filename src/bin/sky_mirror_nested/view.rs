//! 顶层客户区的坐标变换。提交、绘制、指针命中都使用同一份逻辑矩形。
use super::*;
use smithay::{utils::Buffer, wayland::shell::xdg::SurfaceCachedState};

/// 源区域以 wl_surface 的逻辑坐标表示。阴影在缓冲区内，但不占布局分配的客户区。
#[derive(Debug, PartialEq, Clone, Copy)]
pub(super) struct SurfaceView {
    pub(super) scale: i32,
    pub(super) transform: Transform,
    full: Size<i32, Logical>,
    /// 子表面与根共用已被接受的逻辑客户区，不能重复计算窗口阴影。
    pub(super) src: Rectangle<i32, Logical>,
}

/// 只公开已经导入的像素及其几何。若新缓冲失效，冻结旧视图，
/// 直到下一张图导入，避免把失败提交的几何套到旧像素上。
#[derive(Default)]
pub(super) struct Views {
    pub(super) current: Option<SurfaceView>,
    pub(super) accepted_size: Option<Size<i32, Buffer>>,
}

impl Views {
    pub(super) fn lost(&mut self) {
        self.accepted_size = None;
    }
}

impl ManagedWindow {
    /// 新图和它的几何在导入成功后一起生效。只更新几何时沿用已接受的尺寸。
    pub(super) fn update_view(&mut self) {
        if !self.mapped {
            self.views = Views::default();
            return;
        }
        if self.pending_buffer.is_some() {
            return;
        }
        let Some(size) = self.views.accepted_size else {
            return;
        };
        self.views.current = with_states(self.toplevel.wl_surface(), |states| {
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
        });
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

    /// 把输入法光标的 surface 局部矩形映射到当前顶层在屏幕上的逻辑坐标。
    /// 光标包含阴影偏移，已处于逻辑空间，不再按缓冲区的旋转或像素倍率变换。
    pub(super) fn ime_anchor(
        self,
        rect: Rect,
        (x, y, width, height): (i32, i32, i32, i32),
    ) -> Rectangle<i32, Logical> {
        fn axis(
            start: i32,
            span: i32,
            src: i32,
            length: i32,
            origin: i32,
            target: u32,
        ) -> (i32, i32) {
            // 已接受的源区长度为正。先裁剪再用 i64 换算，最大 i32 × u32 加半个源长仍可表示。
            let project = |edge: i32| {
                let local = i64::from(edge.saturating_sub(src).clamp(0, length));
                let len = i64::from(length);
                let offset = (local * i64::from(target) + len / 2) / len;
                (i64::from(origin) + offset).min(i64::from(i32::MAX)) as i32
            };
            // RTL 允许反向跨度。先算两端再构造非负 Size，保留插入点的零宽度。
            let a = project(start);
            let b = project(start.saturating_add(span));
            (a.min(b), a.max(b).saturating_sub(a.min(b)))
        }
        let (x, w) = axis(
            x,
            width,
            self.src.loc.x,
            self.src.size.w,
            rect.x,
            rect.width,
        );
        let (y, h) = axis(
            y,
            height,
            self.src.loc.y,
            self.src.size.h,
            rect.y,
            rect.height,
        );
        Rectangle::new((x, y).into(), (w, h).into())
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

/// 输入法候选窗口优先在光标下方，溢出时改放上方并限制在可见范围内。
pub(super) fn ime_origin(
    anchor: Rectangle<i32, Logical>,
    popup: Size<i32, Logical>,
    bounds: Rectangle<i32, Logical>,
) -> Point<i32, Logical> {
    // 先扣除候选窗大小，再叠加屏幕原点。超大候选窗贴左上边界，不反转夹取区间。
    let last = |origin: i32, extent: i32, size: i32| {
        origin.saturating_add(extent.saturating_sub(size.max(0)).max(0))
    };
    let right = last(bounds.loc.x, bounds.size.w, popup.w);
    let bottom = last(bounds.loc.y, bounds.size.h, popup.h);
    let y = anchor
        .loc
        .y
        .checked_add(anchor.size.h)
        .filter(|&below| below <= bottom)
        .unwrap_or_else(|| anchor.loc.y.saturating_sub(popup.h.max(0)));
    (
        anchor.loc.x.clamp(bounds.loc.x, right),
        y.clamp(bounds.loc.y, bottom),
    )
        .into()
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

    // 以下只构造内存几何，无平台资源需要回收。直接沿用局部坐标或 XDG 锚框都会错位。
    #[test]
    fn ime_anchor_maps_zero_width_caret_from_the_visible_surface() {
        let src = Rectangle::new((12, 8).into(), (140, 100).into());
        let view = SurfaceView::new((640, 480).into(), 2, Transform::_90, Some(src)).unwrap();
        let rect = Rect {
            x: -50,
            y: 40,
            width: 210,
            height: 250,
        };
        let cursor = (26, 18, 0, 20);
        assert_eq!(
            view.ime_anchor(rect, cursor),
            Rectangle::new((-29, 65).into(), (0, 50).into())
        );
    }

    #[test]
    fn ime_anchor_normalizes_rtl_and_rounds_each_edge() {
        let src = Rectangle::new((12, 8).into(), (140, 100).into());
        let view = SurfaceView::new((640, 480).into(), 2, Transform::Normal, Some(src)).unwrap();
        let rect = Rect {
            x: 120,
            y: 40,
            width: 350,
            height: 150,
        };
        // 负宽光标横跨两个不同舍入方向的端点，不能直接缩放宽度。
        let cursor = (88, 22, -9, 17);
        assert_eq!(
            view.ime_anchor(rect, cursor),
            Rectangle::new((288, 61).into(), (22, 26).into())
        );
    }

    #[test]
    fn ime_anchor_clips_extreme_cursor_to_the_imported_crop() {
        let src = Rectangle::new((-10, 6).into(), (100, i32::MAX).into());
        let view = SurfaceView::new((480, 360).into(), 2, Transform::Normal, Some(src)).unwrap();
        let rect = Rect {
            x: -200,
            y: 17,
            width: 180,
            height: 87,
        };
        let cursor = (i32::MAX, -20, i32::MIN, i32::MAX);
        assert_eq!(
            view.ime_anchor(rect, cursor),
            Rectangle::new((-200, 17).into(), (180, 87).into())
        );
    }

    #[test]
    fn ime_origin_prefers_below_when_popup_fits_exactly() {
        let bounds = Rectangle::new((-100, 40).into(), (800, 600).into());
        let anchor = Rectangle::new((130, 520).into(), (0, 20).into());
        assert_eq!(
            ime_origin(anchor, (200, 100).into(), bounds),
            (130, 540).into()
        );
    }

    #[test]
    fn ime_origin_flips_above_and_clamps_to_the_output_edge() {
        let bounds = Rectangle::new((-100, 40).into(), (800, 600).into());
        let anchor = Rectangle::new((690, 521).into(), (0, 20).into());
        assert_eq!(
            ime_origin(anchor, (200, 100).into(), bounds),
            (500, 421).into()
        );
    }

    #[test]
    fn ime_origin_pins_oversized_popup_even_for_extreme_coordinates() {
        // 两轴都放不下，直接固定在可见起点，不能让极端端点相加或相减溢出。
        let bounds = Rectangle::new((-100, 40).into(), (800, 600).into());
        let anchor = Rectangle::new((i32::MIN, i32::MAX).into(), (0, i32::MAX).into());
        assert_eq!(
            ime_origin(anchor, (i32::MAX, i32::MAX).into(), bounds),
            bounds.loc
        );
    }

    #[test]
    fn failed_import_retains_the_last_uploaded_transform_and_geometry() {
        let old = SurfaceView::new((480, 360).into(), 2, Transform::Normal, None);
        let mut views = Views {
            current: old,
            accepted_size: Some((480, 360).into()),
        };
        views.lost();
        assert!(views.accepted_size.is_none());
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
