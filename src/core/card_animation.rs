//! 手机卡片叠层的纯 Rust 帧率无关动画引擎。
//!
//! 本模块只保存动画状态与采样结果，不依赖 GLES、Wayland 或 Smithay。
//! 渲染层可以在每帧调用 [`CardAnimationEngine::tick`]，再按 `z_order`
//! 从低到高绘制 [`CardLayerTransform`]。

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use super::workspace::{SlotContent, Workspace};

const DEFAULT_FLIP_DURATION_MS: u64 = 240;
const MIN_FLIP_DURATION_MS: u64 = 60;
const MAX_FLIP_DURATION_MS: u64 = 800;
const LAYOUT_DURATION_SECS: f32 = 0.20;
const MAX_DT_SECS: f32 = 0.10;
const SLIDE_RATIO_OF_HEIGHT: f32 = 0.12;
const EPSILON: f32 = 0.000_1;

/// Maximum number of page dots rendered by [`compute_stack_dots`].
///
/// When a stack has more pages than this limit, only the first dots are
/// rendered and active indices beyond the visible range select the last dot.
pub const MAX_STACK_DOTS: usize = 32;

/// 以浮点数表示的动画矩形。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct AnimRect {
    /// 矩形左上角的水平坐标。
    pub x: f32,
    /// 矩形左上角的垂直坐标。
    pub y: f32,
    /// 矩形宽度。
    pub width: f32,
    /// 矩形高度。
    pub height: f32,
}

/// 卡片向前或向后翻页的方向。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CardFlipDirection {
    /// 向下一张卡片翻页。
    Next,
    /// 向上一张卡片翻页。
    Prev,
}

/// 卡片翻页使用的进度缓动曲线。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EaseCurve {
    /// 快速出场后平滑减速。
    #[default]
    CubicOut,
    /// 带轻微回弹的弹簧曲线。
    Spring,
    /// 末段略微越过目标后回到终点。
    Overshoot,
    /// 前半段加速、后半段减速。
    EaseInOut,
}

impl EaseCurve {
    /// 对 `0.0..=1.0` 的归一化进度应用曲线，并保证结果为有限值。
    ///
    /// 非有限输入会先收敛到安全端点。`Spring` 和 `Overshoot` 可以在
    /// 动画中段略微超过 `1.0`，但进度到达终点时始终精确返回 `1.0`。
    pub fn apply(self, progress: f32) -> f32 {
        let progress = sanitize_curve_input(progress);
        if progress <= 0.0 {
            return 0.0;
        }
        if progress >= 1.0 {
            return 1.0;
        }

        let value = match self {
            Self::CubicOut => {
                let inverse = 1.0 - progress;
                1.0 - inverse * inverse * inverse
            }
            Self::Spring => {
                let oscillation = std::f32::consts::PI * 8.0 * progress;
                1.0 - (-14.0 * progress).exp() * (oscillation.cos() + 0.05 * oscillation.sin())
            }
            Self::Overshoot => {
                let tension = 1.70158;
                let shifted = progress - 1.0;
                shifted * shifted * ((tension + 1.0) * shifted + tension) + 1.0
            }
            Self::EaseInOut => {
                if progress < 0.5 {
                    4.0 * progress * progress * progress
                } else {
                    let shifted = -2.0 * progress + 2.0;
                    1.0 - shifted * shifted * shifted / 2.0
                }
            }
        };

        if !value.is_finite() {
            return progress;
        }

        match self {
            Self::Spring | Self::Overshoot => value.clamp(-0.2, 1.2),
            Self::CubicOut | Self::EaseInOut => value.clamp(0.0, 1.0),
        }
    }

    /// 返回该曲线对应的毫秒时长钳制结果。
    fn clamp_duration_ms(duration_ms: u64) -> u64 {
        duration_ms.clamp(MIN_FLIP_DURATION_MS, MAX_FLIP_DURATION_MS)
    }
}

/// 可自由切换的手机卡片叠翻页特效风格。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CardFlipStyle {
    /// 景深卡片叠（默认）：旧卡向侧方轻滑缩小淡出，新卡从对面顺滑浮现放大。
    #[default]
    DepthStack,
    /// 手机上下滑页：模拟手机端卡片叠上下循环滑动切换。
    VerticalSwipe,
    /// 无缝横向轮播：旧卡整张平滑滑出，新卡紧贴着从对面无缝滑入。
    CarouselSlide,
    /// 扑克抽卡叠层：旧卡留在原地轻微下沉变暗，新卡像抽牌一样从侧方滑入覆盖。
    CardDeck,
    /// 灵动缩放弹出：旧卡轻柔收缩淡出，新卡从深处放大浮现。
    ZoomPop,
    /// 极简呼吸淡入淡出：无大幅位移，极克制的微缩放平滑过渡。
    CrossFade,
    /// 倾斜飞出：旧卡大幅横向飞出并缩小，新卡从对侧回正。
    TiltFly,
    /// 波浪滑动：旧卡与新卡沿垂直方向反向错位后交接。
    WaveSlide,
    /// 翻书缩放：旧卡横向挤压收缩，新卡从缩小状态展开。
    BookFlip,
}

impl CardFlipStyle {
    /// 按固定顺序循环切换到下一种翻页特效。
    pub fn next(self) -> Self {
        match self {
            Self::DepthStack => Self::VerticalSwipe,
            Self::VerticalSwipe => Self::CarouselSlide,
            Self::CarouselSlide => Self::CardDeck,
            Self::CardDeck => Self::ZoomPop,
            Self::ZoomPop => Self::CrossFade,
            Self::CrossFade => Self::TiltFly,
            Self::TiltFly => Self::WaveSlide,
            Self::WaveSlide => Self::BookFlip,
            Self::BookFlip => Self::DepthStack,
        }
    }

    /// 返回面向用户的中英文可读名称。
    pub fn display_name(self) -> &'static str {
        match self {
            Self::DepthStack => "DepthStack (景深卡片叠)",
            Self::VerticalSwipe => "VerticalSwipe (手机上下滑页)",
            Self::CarouselSlide => "CarouselSlide (无缝横向轮播)",
            Self::CardDeck => "CardDeck (扑克抽卡叠层)",
            Self::ZoomPop => "ZoomPop (灵动缩放弹出)",
            Self::CrossFade => "CrossFade (极简呼吸淡入)",
            Self::TiltFly => "TiltFly (倾斜飞出)",
            Self::WaveSlide => "WaveSlide (波浪滑动)",
            Self::BookFlip => "BookFlip (翻书缩放)",
        }
    }

    /// 返回该翻页特效的默认缓动曲线。
    pub fn default_curve(self) -> EaseCurve {
        match self {
            Self::DepthStack => EaseCurve::CubicOut,
            Self::VerticalSwipe => EaseCurve::Spring,
            Self::CarouselSlide => EaseCurve::EaseInOut,
            Self::CardDeck => EaseCurve::CubicOut,
            Self::ZoomPop => EaseCurve::Overshoot,
            Self::CrossFade => EaseCurve::EaseInOut,
            Self::TiltFly => EaseCurve::CubicOut,
            Self::WaveSlide => EaseCurve::Spring,
            Self::BookFlip => EaseCurve::Overshoot,
        }
    }
}

impl CardFlipDirection {
    fn sign(self) -> f32 {
        match self {
            Self::Next => 1.0,
            Self::Prev => -1.0,
        }
    }
}

/// 单张卡片在当前帧的绘制变换。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CardLayerTransform {
    /// 逻辑窗口 ID。
    pub window_id: u64,
    /// 卡片当前使用的矩形。
    pub rect: AnimRect,
    /// 相对于矩形的水平位移。
    pub offset_x: f32,
    /// 相对于矩形的垂直位移。
    pub offset_y: f32,
    /// 卡片缩放比例。
    pub scale: f32,
    /// 卡片不透明度，范围为 `0.0..=1.0`。
    pub opacity: f32,
    /// 绘制层级，数值越大越靠上。
    pub z_order: i32,
}

/// 一个卡片层的几何与透明度插值端点。
#[derive(Debug, Clone, Copy)]
struct LayerValues {
    offset_x: f32,
    offset_y: f32,
    scale: f32,
    opacity: f32,
    z_order: i32,
}

impl LayerValues {
    fn visible(z_order: i32) -> Self {
        Self {
            offset_x: 0.0,
            offset_y: 0.0,
            scale: 1.0,
            opacity: 1.0,
            z_order,
        }
    }

    fn with_z_order(self, z_order: i32) -> Self {
        Self { z_order, ..self }
    }

    fn sample(self, end: Self, progress: f32) -> Self {
        let progress = if progress.is_finite() {
            progress.clamp(-0.2, 1.2)
        } else {
            0.0
        };
        Self {
            offset_x: lerp_unbounded(self.offset_x, end.offset_x, progress),
            offset_y: lerp_unbounded(self.offset_y, end.offset_y, progress),
            scale: lerp_unbounded(self.scale, end.scale, progress).max(0.0),
            opacity: lerp_unbounded(self.opacity, end.opacity, progress).clamp(0.0, 1.0),
            z_order: self.z_order,
        }
    }
}

/// 一张卡片从当前状态到目标状态的时间段。
#[derive(Debug, Clone, Copy)]
struct LayerMotion {
    start: LayerValues,
    end: LayerValues,
    curve: EaseCurve,
}

impl LayerMotion {
    fn sample(self, progress: f32) -> LayerValues {
        self.start.sample(self.end, self.curve.apply(progress))
    }
}

/// 某个 slot 的一次卡片翻页动画。
#[derive(Debug, Clone, Copy)]
struct SlotAnimation {
    from_window: u64,
    to_window: u64,
    from: LayerMotion,
    to: LayerMotion,
    elapsed_secs: f32,
    duration_secs: f32,
}

impl SlotAnimation {
    fn progress(self) -> f32 {
        clamp01(self.elapsed_secs / self.duration_secs)
    }

    fn sample_layers(self) -> [LayerSnapshot; 2] {
        let progress = self.progress();
        [
            LayerSnapshot {
                window_id: self.from_window,
                values: self.from.sample(progress),
            },
            LayerSnapshot {
                window_id: self.to_window,
                values: self.to.sample(progress),
            },
        ]
    }

    fn advance(&mut self, dt_secs: f32) {
        self.elapsed_secs = (self.elapsed_secs + dt_secs).min(self.duration_secs);
    }

    fn is_finished(self) -> bool {
        self.elapsed_secs + EPSILON >= self.duration_secs
    }
}

/// 采样得到的内部卡片状态，用于快速连翻时保留当前画面。
#[derive(Debug, Clone, Copy)]
struct LayerSnapshot {
    window_id: u64,
    values: LayerValues,
}

/// 一个窗口矩形从旧布局到新布局的插值状态。
#[derive(Debug, Clone, Copy)]
struct LayoutAnimation {
    start: AnimRect,
    target: AnimRect,
    elapsed_secs: f32,
}

impl LayoutAnimation {
    fn progress(self) -> f32 {
        clamp01(self.elapsed_secs / LAYOUT_DURATION_SECS)
    }

    fn sample(self) -> AnimRect {
        interpolate_rect(self.start, self.target, ease_out_cubic(self.progress()))
    }

    fn advance(&mut self, dt_secs: f32) {
        self.elapsed_secs = (self.elapsed_secs + dt_secs).min(LAYOUT_DURATION_SECS);
    }

    fn is_finished(self) -> bool {
        self.elapsed_secs + EPSILON >= LAYOUT_DURATION_SECS
    }
}

/// 手机卡片叠层的帧率无关动画状态机。
///
/// 引擎把每个 slot 的翻页动画和每个窗口的布局动画分开管理，调用方只需
/// 以真实帧间隔调用 [`Self::tick`]，即可在任意刷新率下得到一致的时间进度。
#[derive(Debug, Default)]
pub struct CardAnimationEngine {
    slot_animations: HashMap<u8, SlotAnimation>,
    layout_animations: HashMap<u64, LayoutAnimation>,
    settled_layouts: HashMap<u64, AnimRect>,
}

impl CardAnimationEngine {
    /// 创建一个没有活跃动画的引擎。
    pub fn new() -> Self {
        Self::default()
    }

    /// 触发某个 slot 的手机卡片叠式翻页动画。
    ///
    /// 退场卡片会沿翻页反方向移动约目标高度的 `12%`、缩小到 `0.92`
    /// 并淡出；入场卡片从翻页方向进入、从 `0.94` 放大到 `1.0` 并显现。
    /// 同一 slot 在动画中再次触发时，会以当前采样状态作为新动画起点，
    /// 因此快速连翻不会重置卡片位置，也不会留下旧的第三张卡片。
    pub fn trigger_card_flip(
        &mut self,
        slot: u8,
        from_window: u64,
        to_window: u64,
        direction: CardFlipDirection,
        target_rect: AnimRect,
    ) {
        self.trigger_card_flip_with_style(
            slot,
            from_window,
            to_window,
            direction,
            target_rect,
            CardFlipStyle::DepthStack,
        );
    }

    /// 使用指定的 [`CardFlipStyle`] 触发某个 slot 的卡片叠翻页动画。
    ///
    /// 同一 slot 在动画中再次触发时，会以当前采样状态作为新动画起点，
    /// 因此快速连翻不会重置卡片位置，也不会留下旧的第三张卡片。
    pub fn trigger_card_flip_with_style(
        &mut self,
        slot: u8,
        from_window: u64,
        to_window: u64,
        direction: CardFlipDirection,
        target_rect: AnimRect,
        style: CardFlipStyle,
    ) {
        self.trigger_card_flip_with_style_and_curve(
            slot,
            from_window,
            to_window,
            direction,
            target_rect,
            style,
            style.default_curve(),
            DEFAULT_FLIP_DURATION_MS,
        );
    }

    /// 使用指定风格、曲线和时长触发某个 slot 的卡片翻页动画。
    ///
    /// `duration_ms` 会钳制在 `60..=800` 毫秒，避免过短时跳变或过长时
    /// 阻塞交互。重复触发仍会从当前采样画面继续，保留快速连翻的连续性。
    pub fn trigger_card_flip_with_style_and_curve(
        &mut self,
        slot: u8,
        from_window: u64,
        to_window: u64,
        direction: CardFlipDirection,
        target_rect: AnimRect,
        style: CardFlipStyle,
        curve: EaseCurve,
        duration_ms: u64,
    ) {
        if from_window == to_window {
            self.slot_animations.remove(&slot);
            return;
        }

        let target_rect = sanitize_rect(target_rect);
        let duration_secs = EaseCurve::clamp_duration_ms(duration_ms) as f32 / 1000.0;
        let previous_layers = self
            .slot_animations
            .get(&slot)
            .copied()
            .map(SlotAnimation::sample_layers);
        let direction_sign = direction.sign();

        let (default_to_start, from_end) = match style {
            CardFlipStyle::DepthStack => {
                let d = target_rect.height * SLIDE_RATIO_OF_HEIGHT;
                (
                    LayerValues {
                        offset_x: direction_sign * d,
                        offset_y: 0.0,
                        scale: 0.94,
                        opacity: 0.25,
                        z_order: 1,
                    },
                    LayerValues {
                        offset_x: -direction_sign * d,
                        offset_y: 0.0,
                        scale: 0.92,
                        opacity: 0.0,
                        z_order: 0,
                    },
                )
            }
            CardFlipStyle::VerticalSwipe => {
                let d = target_rect.height * 0.28;
                (
                    LayerValues {
                        offset_x: 0.0,
                        offset_y: direction_sign * d,
                        scale: 0.95,
                        opacity: 0.30,
                        z_order: 1,
                    },
                    LayerValues {
                        offset_x: 0.0,
                        offset_y: -direction_sign * d,
                        scale: 0.92,
                        opacity: 0.0,
                        z_order: 0,
                    },
                )
            }
            CardFlipStyle::CarouselSlide => {
                let d = target_rect.width * 0.45;
                (
                    LayerValues {
                        offset_x: direction_sign * d,
                        offset_y: 0.0,
                        scale: 1.0,
                        opacity: 0.60,
                        z_order: 1,
                    },
                    LayerValues {
                        offset_x: -direction_sign * d,
                        offset_y: 0.0,
                        scale: 1.0,
                        opacity: 0.0,
                        z_order: 0,
                    },
                )
            }
            CardFlipStyle::CardDeck => {
                let d = target_rect.height * 0.22;
                (
                    LayerValues {
                        offset_x: direction_sign * (target_rect.width * 0.14),
                        offset_y: direction_sign * d,
                        scale: 1.02,
                        opacity: 0.35,
                        z_order: 1,
                    },
                    LayerValues {
                        offset_x: 0.0,
                        offset_y: 0.0,
                        scale: 0.88,
                        opacity: 0.0,
                        z_order: 0,
                    },
                )
            }
            CardFlipStyle::ZoomPop => (
                LayerValues {
                    offset_x: 0.0,
                    offset_y: 0.0,
                    scale: 0.84,
                    opacity: 0.15,
                    z_order: 1,
                },
                LayerValues {
                    offset_x: 0.0,
                    offset_y: 0.0,
                    scale: 1.08,
                    opacity: 0.0,
                    z_order: 0,
                },
            ),
            CardFlipStyle::CrossFade => (
                LayerValues {
                    offset_x: 0.0,
                    offset_y: 0.0,
                    scale: 0.985,
                    opacity: 0.0,
                    z_order: 1,
                },
                LayerValues {
                    offset_x: 0.0,
                    offset_y: 0.0,
                    scale: 0.985,
                    opacity: 0.0,
                    z_order: 0,
                },
            ),
            CardFlipStyle::TiltFly => (
                LayerValues {
                    offset_x: direction_sign * target_rect.width * 0.28,
                    offset_y: 0.0,
                    scale: 0.82,
                    opacity: 0.18,
                    z_order: 1,
                },
                LayerValues {
                    offset_x: -direction_sign * target_rect.width * 0.65,
                    offset_y: 0.0,
                    scale: 0.78,
                    opacity: 0.0,
                    z_order: 0,
                },
            ),
            CardFlipStyle::WaveSlide => (
                LayerValues {
                    offset_x: 0.0,
                    offset_y: direction_sign * target_rect.height * 0.10,
                    scale: 0.98,
                    opacity: 0.35,
                    z_order: 1,
                },
                LayerValues {
                    offset_x: 0.0,
                    offset_y: -direction_sign * target_rect.height * 0.10,
                    scale: 0.98,
                    opacity: 0.0,
                    z_order: 0,
                },
            ),
            CardFlipStyle::BookFlip => (
                LayerValues {
                    offset_x: direction_sign * target_rect.width * 0.12,
                    offset_y: 0.0,
                    scale: 0.70,
                    opacity: 0.20,
                    z_order: 1,
                },
                LayerValues {
                    offset_x: -direction_sign * target_rect.width * 0.16,
                    offset_y: 0.0,
                    scale: 0.70,
                    opacity: 0.0,
                    z_order: 0,
                },
            ),
        };

        let from_start = find_layer_values(previous_layers.as_ref(), from_window)
            .unwrap_or_else(|| LayerValues::visible(0))
            .with_z_order(0);
        let to_start = find_layer_values(previous_layers.as_ref(), to_window)
            .unwrap_or(default_to_start)
            .with_z_order(1);

        self.slot_animations.insert(
            slot,
            SlotAnimation {
                from_window,
                to_window,
                from: LayerMotion {
                    start: from_start,
                    end: from_end,
                    curve,
                },
                to: LayerMotion {
                    start: to_start,
                    end: LayerValues::visible(1),
                    curve,
                },
                elapsed_secs: 0.0,
                duration_secs,
            },
        );
    }

    /// 只按真实栈关系清退翻卡。全屏遮挡不会改变槽身份或活动卡。
    pub(crate) fn retain_workspace_flips(&mut self, workspace: Option<&Workspace>) {
        self.slot_animations.retain(|slot, flip| {
            let Some(SlotContent::Stack(stack)) = workspace
                .and_then(|ws| ws.slots.iter().find(|s| s.id == *slot))
                .map(|s| &s.content)
            else {
                return false;
            };
            stack.active_window() == Some(flip.to_window)
                && stack.windows.contains(&flip.from_window)
        });
    }

    /// 显式解除映射不会改变业务栈，但该窗口不能再参与当前过渡。
    pub(crate) fn cancel_flips_for_window(&mut self, window: u64) {
        self.slot_animations
            .retain(|_, flip| flip.from_window != window && flip.to_window != window);
    }

    /// 仅在窗口移除时清退布局。插值和旧矩形可能并存，保留插值会让 tick 写回已失效的 ID。
    pub(crate) fn forget_window_layout(&mut self, window_id: u64) {
        self.layout_animations.remove(&window_id);
        self.settled_layouts.remove(&window_id);
    }

    /// 为窗口设置新的布局矩形，并以约 `200ms` 平滑过渡到该矩形。
    ///
    /// 首次设置直接落到目标。重报相同终点时保留原进度，改向时从当前插值
    /// 位置或上次稳定布局开始，避免布局同步反复推迟动画结束。
    pub fn set_layout_target(&mut self, window_id: u64, target: AnimRect) {
        let target = sanitize_rect(target);
        // 只有当前位置的收敛判断允许容差，比较两个终点时不能吞掉微小改向。
        let start = match self.layout_animations.get(&window_id) {
            Some(animation) if animation.target == target => return,
            Some(animation) => animation.sample(),
            None => self
                .settled_layouts
                .get(&window_id)
                .copied()
                .unwrap_or(target),
        };

        if rects_close(start, target) {
            self.layout_animations.remove(&window_id);
            self.settled_layouts.insert(window_id, target);
            return;
        }

        self.layout_animations.insert(
            window_id,
            LayoutAnimation {
                start,
                target,
                elapsed_secs: 0.0,
            },
        );
    }

    /// 以帧间隔推进所有活跃动画，并清理已经收敛的状态。
    ///
    /// `dt_secs` 会被安全限制在 `0.0..=0.1`。负数和 `NaN` 不推进动画，
    /// 正无穷按最大步长处理，从而不会把异常输入传播成 `NaN` 变换。
    pub fn tick(&mut self, dt_secs: f32) {
        let dt_secs = sanitize_dt(dt_secs);

        for animation in self.slot_animations.values_mut() {
            animation.advance(dt_secs);
        }
        self.slot_animations
            .retain(|_, animation| !animation.is_finished());

        for animation in self.layout_animations.values_mut() {
            animation.advance(dt_secs);
        }

        let finished_windows: Vec<u64> = self
            .layout_animations
            .iter()
            .filter_map(|(window_id, animation)| animation.is_finished().then_some(*window_id))
            .collect();

        for window_id in finished_windows {
            if let Some(animation) = self.layout_animations.remove(&window_id) {
                self.settled_layouts.insert(window_id, animation.target);
            }
        }
    }

    /// 返回渲染循环是否仍需继续高频重绘。
    pub fn is_animating(&self) -> bool {
        !self.slot_animations.is_empty() || !self.layout_animations.is_empty()
    }

    /// 返回某个 slot 当前应绘制的卡片，结果按 `z_order` 从低到高排列。
    ///
    /// 有翻页动画时返回退场和入场两张卡片；动画收敛后只返回
    /// `fallback_window` 的稳定卡片。`target_rect` 同时作为未知窗口的矩形
    /// 回退值，并作为当前帧的布局采样输入。
    pub fn sample_slot_cards(
        &self,
        slot: u8,
        fallback_window: u64,
        target_rect: AnimRect,
    ) -> Vec<CardLayerTransform> {
        let (first, second) = self.slot_layers(slot, fallback_window, |id| {
            self.sample_window_rect(id, target_rect)
        });
        match second {
            Some(second) => vec![first, second],
            None => vec![first],
        }
    }

    /// 帧内按槽采样，直接迭代一或两层。未知离场窗跟随活动窗的当前矩形。
    pub(crate) fn sample_frame_slot(
        &self,
        slot: u8,
        active: u64,
        target_rect: AnimRect,
    ) -> impl Iterator<Item = CardLayerTransform> {
        let active_rect = self.sample_window_rect(active, target_rect);
        let (first, second) = self.slot_layers(slot, active, |id| {
            if id == active {
                active_rect
            } else {
                self.sample_window_rect(id, active_rect)
            }
        });
        std::iter::once(first).chain(second)
    }

    // 两个入口共享变换与层序，分别决定没有布局记录时使用哪个回退矩形。
    fn slot_layers(
        &self,
        slot: u8,
        fallback_window: u64,
        rect_for: impl Fn(u64) -> AnimRect,
    ) -> (CardLayerTransform, Option<CardLayerTransform>) {
        let Some(animation) = self.slot_animations.get(&slot).copied() else {
            let card = CardLayerTransform {
                window_id: fallback_window,
                rect: rect_for(fallback_window),
                offset_x: 0.0,
                offset_y: 0.0,
                scale: 1.0,
                opacity: 1.0,
                z_order: 0,
            };
            return (card, None);
        };

        let [a, b] = animation.sample_layers().map(|layer| CardLayerTransform {
            window_id: layer.window_id,
            rect: rect_for(layer.window_id),
            offset_x: layer.values.offset_x,
            offset_y: layer.values.offset_y,
            scale: layer.values.scale,
            opacity: layer.values.opacity,
            z_order: layer.values.z_order,
        });
        if a.z_order > b.z_order {
            (b, Some(a))
        } else {
            (a, Some(b))
        }
    }

    /// 返回窗口当前帧的布局矩形。
    ///
    /// 如果窗口有布局动画，返回插值结果；如果窗口已经有稳定布局，返回该
    /// 布局；否则返回调用方提供的 `target_rect`。所有路径都会过滤非有限值。
    pub fn sample_window_rect(&self, window_id: u64, target_rect: AnimRect) -> AnimRect {
        let target_rect = sanitize_rect(target_rect);
        self.layout_animations
            .get(&window_id)
            .copied()
            .map(LayoutAnimation::sample)
            .or_else(|| self.settled_layouts.get(&window_id).copied())
            .unwrap_or(target_rect)
    }
}

/// 叠层页码指示圆点的几何与激活状态。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DotIndicator {
    /// 圆点中心的水平坐标。
    pub cx: f32,
    /// 圆点中心的垂直坐标。
    pub cy: f32,
    /// 圆点半径。
    pub radius: f32,
    /// 是否表示当前活动页。
    pub is_active: bool,
}

/// 在槽位底部居中计算叠层页码指示圆点。
///
/// 单页不显示圆点；多页时返回每一页一个圆点，最多返回
/// [`MAX_STACK_DOTS`] 个。超过该上限时只显示前 `MAX_STACK_DOTS` 个圆点，
/// 超出可见范围的活动索引会收敛到最后一个点。点列会被限制在槽位宽度内，
/// 页数超过 8 页时优先压缩间距而不是让圆点溢出边界。非法的活动索引会收敛到
/// 最后一个可见点，保证始终只有一个活动点且不会越界。
pub fn compute_stack_dots(
    slot_rect: AnimRect,
    active_index: usize,
    total_windows: usize,
) -> Vec<DotIndicator> {
    if total_windows <= 1 {
        return Vec::new();
    }

    let visible_windows = total_windows.min(MAX_STACK_DOTS);
    let slot_rect = sanitize_rect(slot_rect);
    let active_index = active_index.min(visible_windows - 1);
    let min_dimension = slot_rect.width.min(slot_rect.height);
    let radius = (min_dimension * 0.018)
        .clamp(1.5, 4.0)
        .min(slot_rect.width * 0.45)
        .min(slot_rect.height * 0.45)
        .max(0.0);
    let left = slot_rect.x + radius;
    let right = (slot_rect.x + slot_rect.width - radius).max(left);
    let max_span = (right - left).max(0.0);
    let intervals = (visible_windows - 1) as f32;
    let preferred_spacing = if visible_windows > 8 {
        radius * 2.4
    } else {
        radius * 3.0
    };
    let spacing = preferred_spacing.min(max_span / intervals).max(0.0);
    let span = spacing * intervals;
    let first_cx = slot_rect.x + slot_rect.width * 0.5 - span * 0.5;

    let bottom_margin = (slot_rect.height * 0.06).clamp(radius, 16.0);
    let min_cy = slot_rect.y + radius;
    let max_cy = (slot_rect.y + slot_rect.height - radius).max(min_cy);
    let cy = (slot_rect.y + slot_rect.height - bottom_margin).clamp(min_cy, max_cy);

    (0..visible_windows)
        .map(|index| DotIndicator {
            cx: first_cx + spacing * index as f32,
            cy,
            radius,
            is_active: index == active_index,
        })
        .collect()
}

fn find_layer_values(layers: Option<&[LayerSnapshot; 2]>, window_id: u64) -> Option<LayerValues> {
    let layers = layers?;
    layers
        .iter()
        .find(|layer| layer.window_id == window_id)
        .map(|layer| layer.values)
}

fn sanitize_dt(dt_secs: f32) -> f32 {
    if dt_secs.is_nan() || dt_secs.is_sign_negative() {
        0.0
    } else if dt_secs.is_infinite() {
        MAX_DT_SECS
    } else {
        dt_secs.min(MAX_DT_SECS)
    }
}

fn sanitize_rect(rect: AnimRect) -> AnimRect {
    AnimRect {
        x: finite_or_zero(rect.x),
        y: finite_or_zero(rect.y),
        width: finite_or_zero(rect.width).max(0.0),
        height: finite_or_zero(rect.height).max(0.0),
    }
}

fn finite_or_zero(value: f32) -> f32 {
    if value.is_finite() { value } else { 0.0 }
}

fn sanitize_curve_input(value: f32) -> f32 {
    if value.is_nan() || value.is_sign_negative() {
        0.0
    } else if value.is_infinite() {
        1.0
    } else {
        value.clamp(0.0, 1.0)
    }
}

fn clamp01(value: f32) -> f32 {
    if value.is_nan() {
        0.0
    } else {
        value.clamp(0.0, 1.0)
    }
}

fn ease_out_cubic(progress: f32) -> f32 {
    let progress = clamp01(progress);
    let inverse = 1.0 - progress;
    1.0 - inverse * inverse * inverse
}

fn lerp(start: f32, end: f32, progress: f32) -> f32 {
    let progress = clamp01(progress);
    if progress <= 0.0 {
        start
    } else if progress >= 1.0 {
        end
    } else {
        start + (end - start) * progress
    }
}

fn lerp_unbounded(start: f32, end: f32, progress: f32) -> f32 {
    if progress <= 0.0 {
        start
    } else if progress >= 1.0 {
        if progress == 1.0 {
            end
        } else {
            start + (end - start) * progress
        }
    } else {
        start + (end - start) * progress
    }
}

fn interpolate_rect(start: AnimRect, target: AnimRect, progress: f32) -> AnimRect {
    let start = sanitize_rect(start);
    let target = sanitize_rect(target);
    AnimRect {
        x: lerp(start.x, target.x, progress),
        y: lerp(start.y, target.y, progress),
        width: lerp(start.width, target.width, progress),
        height: lerp(start.height, target.height, progress),
    }
}

fn rects_close(left: AnimRect, right: AnimRect) -> bool {
    (left.x - right.x).abs() <= EPSILON
        && (left.y - right.y).abs() <= EPSILON
        && (left.width - right.width).abs() <= EPSILON
        && (left.height - right.height).abs() <= EPSILON
}

#[cfg(test)]
mod tests {
    use super::{
        AnimRect, CardAnimationEngine, CardFlipDirection, CardFlipStyle, DotIndicator, EaseCurve,
        MAX_STACK_DOTS, compute_stack_dots,
    };

    const TARGET_RECT: AnimRect = AnimRect {
        x: 20.0,
        y: 30.0,
        width: 360.0,
        height: 640.0,
    };

    #[test]
    fn removed_window_layout_does_not_accumulate_or_interrupt_other_cards() {
        let mut engine = CardAnimationEngine::new();
        let goal = AnimRect {
            x: 420.0,
            ..TARGET_RECT
        };
        engine.set_layout_target(1, TARGET_RECT);
        engine.set_layout_target(1, goal);
        engine.trigger_card_flip(0, 1, 2, CardFlipDirection::Next, goal);
        engine.tick(0.05);
        let before = engine.sample_slot_cards(0, 2, goal);
        assert_eq!(before.len(), 2);

        // 连续销毁时只应留下存活窗口的布局，重复清退不能重置其它插值或翻卡。
        for id in 3..4099 {
            engine.set_layout_target(id, TARGET_RECT);
            engine.set_layout_target(id, goal);
            engine.forget_window_layout(id);
            engine.forget_window_layout(id);
        }
        assert_eq!(engine.layout_animations.len(), 1);
        assert_eq!(engine.settled_layouts.len(), 1);
        assert_eq!(engine.sample_slot_cards(0, 2, goal), before);
        engine.tick(0.05);
        assert!(engine.sample_window_rect(1, TARGET_RECT).x > before[0].rect.x);
    }

    #[test]
    fn prune_flips_by_slot_identity_without_resetting_layout() {
        use crate::core::workspace::{SlotContent, Stack, Workspace};

        let mut ws = Workspace::new(1);
        ws.slots[0].content = SlotContent::Stack(Stack::new(10, 20));
        ws.slots[1].content = SlotContent::Stack(Stack::new(31, 40));
        ws.slots[2].content = SlotContent::Stack(Stack::new(60, 50));
        ws.slots.swap(0, 3);
        let mut engine = CardAnimationEngine::new();
        let goal = AnimRect {
            x: 420.0,
            ..TARGET_RECT
        };
        engine.set_layout_target(20, TARGET_RECT);
        engine.set_layout_target(20, goal);
        // 有效、来源离栈、目标不再活动、缺槽。
        for (slot, from, to) in [(0, 10, 20), (1, 30, 40), (2, 50, 60), (9, 10, 20)] {
            engine.trigger_card_flip(slot, from, to, CardFlipDirection::Next, goal);
        }
        engine.tick(0.05);
        let before = engine.sample_slot_cards(0, 20, goal);
        assert_eq!(before.len(), 2);
        for _ in 0..2 {
            engine.retain_workspace_flips(Some(&ws));
            assert_eq!(engine.slot_animations.len(), 1);
            assert_eq!(engine.sample_slot_cards(0, 20, goal), before);
        }
        let current = engine.sample_window_rect(20, goal);
        engine.retain_workspace_flips(None);
        engine.retain_workspace_flips(Some(&ws));
        assert!(engine.slot_animations.is_empty());
        assert_rect_close(engine.sample_window_rect(20, goal), current);
        engine.tick(0.05);
        assert!(engine.sample_window_rect(20, goal).x > current.x);
    }

    fn assert_close(actual: f32, expected: f32) {
        assert!(
            (actual - expected).abs() < 0.001,
            "expected {expected}, got {actual}"
        );
    }

    fn assert_rect_close(actual: AnimRect, expected: AnimRect) {
        assert_close(actual.x, expected.x);
        assert_close(actual.y, expected.y);
        assert_close(actual.width, expected.width);
        assert_close(actual.height, expected.height);
    }

    fn assert_finite_transform(transform: &super::CardLayerTransform) {
        assert!(transform.rect.x.is_finite());
        assert!(transform.rect.y.is_finite());
        assert!(transform.rect.width.is_finite());
        assert!(transform.rect.height.is_finite());
        assert!(transform.offset_x.is_finite());
        assert!(transform.offset_y.is_finite());
        assert!(transform.scale.is_finite());
        assert!(transform.opacity.is_finite());
    }

    #[test]
    fn frame_sampling_resolves_both_flip_ids_and_keeps_equal_z_order() {
        let mut engine = CardAnimationEngine::new();
        for id in [1, 2, 9] {
            let x = id as f32;
            engine.set_layout_target(id, AnimRect { x, ..TARGET_RECT });
        }
        engine.trigger_card_flip(0, 1, 2, CardFlipDirection::Next, TARGET_RECT);

        // 活动窗不属于翻卡的任一端。两端都应沿用自己的矩形，等高时保留原序。
        for (z, expected) in [(1, [(1, 1.0), (2, 2.0)]), (2, [(2, 2.0), (1, 1.0)])] {
            let flip = engine.slot_animations.get_mut(&0).unwrap();
            flip.from.start.z_order = z;
            let layers = engine.sample_frame_slot(0, 9, TARGET_RECT);
            let positions = layers.map(|card| (card.window_id, card.rect.x));
            assert!(positions.eq(expected));
        }
    }

    #[test]
    fn idle_slot_samples_one_stable_fallback_card() {
        let engine = CardAnimationEngine::new();
        let cards = engine.sample_slot_cards(0, 42, TARGET_RECT);

        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].window_id, 42);
        assert_eq!(cards[0].z_order, 0);
        assert_eq!(cards[0].scale, 1.0);
        assert_eq!(cards[0].opacity, 1.0);
        assert_rect_close(cards[0].rect, TARGET_RECT);
        assert!(!engine.is_animating());
    }

    #[test]
    fn next_flip_has_expected_start_end_values_and_layer_order() {
        let mut engine = CardAnimationEngine::new();
        engine.trigger_card_flip(1, 10, 20, CardFlipDirection::Next, TARGET_RECT);

        let start = engine.sample_slot_cards(1, 20, TARGET_RECT);
        assert_eq!(start.len(), 2);
        assert_eq!(start[0].window_id, 10);
        assert_eq!(start[1].window_id, 20);
        assert_eq!(start[0].z_order, 0);
        assert_eq!(start[1].z_order, 1);
        assert_eq!(start[0].offset_x, 0.0);
        assert_eq!(start[0].scale, 1.0);
        assert_eq!(start[0].opacity, 1.0);
        assert_close(start[1].offset_x, TARGET_RECT.height * 0.12);
        assert_eq!(start[1].scale, 0.94);
        assert_eq!(start[1].opacity, 0.25);

        engine.tick(0.1);
        let middle = engine.sample_slot_cards(1, 20, TARGET_RECT);
        assert!(middle[0].offset_x < 0.0);
        assert!(middle[1].offset_x > 0.0);
        assert!(middle[0].scale < 1.0);
        assert!(middle[1].scale > 0.94);
        assert!(middle[0].opacity < 1.0);
        assert!(middle[1].opacity > 0.25);

        engine.tick(0.1);
        engine.tick(0.1);
        assert!(!engine.is_animating());
        let end = engine.sample_slot_cards(1, 20, TARGET_RECT);
        assert_eq!(end.len(), 1);
        assert_eq!(end[0].window_id, 20);
        assert_eq!(end[0].offset_x, 0.0);
        assert_eq!(end[0].scale, 1.0);
        assert_eq!(end[0].opacity, 1.0);
    }

    #[test]
    fn zero_tick_keeps_both_flip_endpoints_unchanged() {
        let mut engine = CardAnimationEngine::new();
        engine.trigger_card_flip(0, 1, 2, CardFlipDirection::Prev, TARGET_RECT);
        let before = engine.sample_slot_cards(0, 2, TARGET_RECT);

        engine.tick(0.0);
        let after = engine.sample_slot_cards(0, 2, TARGET_RECT);

        assert_eq!(before, after);
    }

    #[test]
    fn next_and_prev_flip_offsets_are_mirrored() {
        let mut next = CardAnimationEngine::new();
        let mut prev = CardAnimationEngine::new();
        next.trigger_card_flip(0, 1, 2, CardFlipDirection::Next, TARGET_RECT);
        prev.trigger_card_flip(0, 1, 2, CardFlipDirection::Prev, TARGET_RECT);

        next.tick(0.08);
        prev.tick(0.08);
        let next_layers = next.sample_slot_cards(0, 2, TARGET_RECT);
        let prev_layers = prev.sample_slot_cards(0, 2, TARGET_RECT);

        assert_close(next_layers[0].offset_x, -prev_layers[0].offset_x);
        assert_close(next_layers[1].offset_x, -prev_layers[1].offset_x);
        assert_close(next_layers[0].scale, prev_layers[0].scale);
        assert_close(next_layers[1].scale, prev_layers[1].scale);
        assert_close(next_layers[0].opacity, prev_layers[0].opacity);
        assert_close(next_layers[1].opacity, prev_layers[1].opacity);
    }

    #[test]
    fn ease_curves_are_finite_and_converge_at_both_endpoints() {
        let curves = [
            EaseCurve::CubicOut,
            EaseCurve::Spring,
            EaseCurve::Overshoot,
            EaseCurve::EaseInOut,
        ];

        for curve in curves {
            assert_eq!(curve.apply(0.0), 0.0);
            assert_eq!(curve.apply(1.0), 1.0);
            assert_eq!(curve.apply(f32::INFINITY), 1.0);
            assert_eq!(curve.apply(f32::NEG_INFINITY), 0.0);
            assert_eq!(curve.apply(f32::NAN), 0.0);
            for step in 0..=100 {
                let value = curve.apply(step as f32 / 100.0);
                assert!(value.is_finite());
                assert!((-0.2..=1.2).contains(&value));
            }
        }

        assert!(EaseCurve::Overshoot.apply(0.6) > 1.0);
    }

    #[test]
    fn new_styles_keep_directional_offsets_symmetric() {
        for style in [
            CardFlipStyle::TiltFly,
            CardFlipStyle::WaveSlide,
            CardFlipStyle::BookFlip,
        ] {
            let mut next = CardAnimationEngine::new();
            let mut prev = CardAnimationEngine::new();
            next.trigger_card_flip_with_style(0, 1, 2, CardFlipDirection::Next, TARGET_RECT, style);
            prev.trigger_card_flip_with_style(0, 1, 2, CardFlipDirection::Prev, TARGET_RECT, style);
            next.tick(0.08);
            prev.tick(0.08);
            let next_layers = next.sample_slot_cards(0, 2, TARGET_RECT);
            let prev_layers = prev.sample_slot_cards(0, 2, TARGET_RECT);
            for (next_layer, prev_layer) in next_layers.iter().zip(prev_layers.iter()) {
                assert_close(next_layer.offset_x, -prev_layer.offset_x);
                assert_close(next_layer.offset_y, -prev_layer.offset_y);
                assert_close(next_layer.scale, prev_layer.scale);
                assert_close(next_layer.opacity, prev_layer.opacity);
            }
        }
    }

    #[test]
    fn custom_duration_is_clamped_to_supported_range() {
        let mut minimum = CardAnimationEngine::new();
        minimum.trigger_card_flip_with_style_and_curve(
            0,
            1,
            2,
            CardFlipDirection::Next,
            TARGET_RECT,
            CardFlipStyle::TiltFly,
            EaseCurve::Spring,
            1,
        );
        minimum.tick(0.059);
        assert!(minimum.is_animating());
        minimum.tick(0.001);
        assert!(!minimum.is_animating());

        let mut maximum = CardAnimationEngine::new();
        maximum.trigger_card_flip_with_style_and_curve(
            0,
            1,
            2,
            CardFlipDirection::Next,
            TARGET_RECT,
            CardFlipStyle::BookFlip,
            EaseCurve::Overshoot,
            9_000,
        );
        for _ in 0..7 {
            maximum.tick(0.1);
        }
        assert!(maximum.is_animating());
        maximum.tick(0.1);
        assert!(!maximum.is_animating());
    }

    #[test]
    fn custom_curve_quick_flips_remain_finite() {
        let mut engine = CardAnimationEngine::new();
        engine.trigger_card_flip_with_style_and_curve(
            0,
            1,
            2,
            CardFlipDirection::Next,
            TARGET_RECT,
            CardFlipStyle::BookFlip,
            EaseCurve::Spring,
            60,
        );
        engine.tick(0.02);
        engine.trigger_card_flip_with_style_and_curve(
            0,
            2,
            3,
            CardFlipDirection::Prev,
            TARGET_RECT,
            CardFlipStyle::TiltFly,
            EaseCurve::Overshoot,
            800,
        );
        for _ in 0..20 {
            engine.tick(0.1);
            for layer in engine.sample_slot_cards(0, 3, TARGET_RECT) {
                assert_finite_transform(&layer);
            }
        }
        assert!(!engine.is_animating());
    }

    #[test]
    fn quick_flip_reuses_current_layers_without_a_jump_or_zombie() {
        let mut engine = CardAnimationEngine::new();
        engine.trigger_card_flip(2, 10, 20, CardFlipDirection::Next, TARGET_RECT);
        engine.tick(0.05);
        let before_interrupt = engine.sample_slot_cards(2, 20, TARGET_RECT);
        let incoming_before = before_interrupt
            .iter()
            .find(|layer| layer.window_id == 20)
            .copied()
            .expect("incoming card should be present");

        engine.trigger_card_flip(2, 20, 30, CardFlipDirection::Next, TARGET_RECT);
        let after_interrupt = engine.sample_slot_cards(2, 30, TARGET_RECT);
        assert_eq!(after_interrupt.len(), 2);
        assert_eq!(after_interrupt[0].window_id, 20);
        assert_eq!(after_interrupt[1].window_id, 30);
        assert_close(after_interrupt[0].offset_x, incoming_before.offset_x);
        assert_close(after_interrupt[0].scale, incoming_before.scale);
        assert_close(after_interrupt[0].opacity, incoming_before.opacity);
        assert!(after_interrupt.iter().all(|layer| layer.window_id != 10));
        assert!(after_interrupt.iter().all(|layer| {
            layer.offset_x.is_finite() && layer.scale.is_finite() && layer.opacity.is_finite()
        }));

        engine.tick(0.1);
        engine.tick(0.1);
        engine.tick(0.1);
        assert!(!engine.is_animating());
    }

    #[test]
    fn quick_reverse_flip_reuses_both_visible_layers() {
        let mut engine = CardAnimationEngine::new();
        engine.trigger_card_flip(0, 1, 2, CardFlipDirection::Next, TARGET_RECT);
        engine.tick(0.06);
        let before = engine.sample_slot_cards(0, 2, TARGET_RECT);

        engine.trigger_card_flip(0, 2, 1, CardFlipDirection::Prev, TARGET_RECT);
        let after = engine.sample_slot_cards(0, 1, TARGET_RECT);
        for window_id in [1_u64, 2_u64] {
            let old = before
                .iter()
                .find(|layer| layer.window_id == window_id)
                .copied()
                .expect("both cards should be visible before reverse");
            let new = after
                .iter()
                .find(|layer| layer.window_id == window_id)
                .copied()
                .expect("both cards should be visible after reverse");
            assert_close(old.offset_x, new.offset_x);
            assert_close(old.scale, new.scale);
            assert_close(old.opacity, new.opacity);
        }
    }

    #[test]
    fn layout_retarget_same_goal_keeps_the_original_deadline() {
        let mut engine = CardAnimationEngine::new();
        let start = AnimRect {
            x: 0.0,
            y: 0.0,
            ..TARGET_RECT
        };
        let goal = AnimRect { x: 128.0, ..start };
        for id in [1, 2] {
            engine.set_layout_target(id, start);
            engine.set_layout_target(id, goal);
        }

        // 窗口 1 不重报。窗口 2 每 50 ms 重报，包含清洗后才相等的矩形。
        for y in [0.0, f32::NAN, f32::INFINITY, 0.0] {
            engine.tick(0.05);
            engine.set_layout_target(2, AnimRect { y, ..goal });
            assert_eq!(
                engine.sample_window_rect(2, start),
                engine.sample_window_rect(1, start)
            );
        }
        assert_eq!(engine.sample_window_rect(2, start), goal);
        assert!(!engine.is_animating());
    }

    #[test]
    fn layout_retarget_small_change_and_return_use_the_current_sample() {
        let mut engine = CardAnimationEngine::new();
        let start = TARGET_RECT;
        let goal = AnimRect { x: 128.0, ..start };
        engine.set_layout_target(7, start);
        engine.set_layout_target(7, goal);
        engine.tick(0.1);

        // 与旧终点只差一个浮点步长，仍是新目标。改回原目标也不能沿用旧时轴。
        let nearby = AnimRect {
            x: goal.x.next_up(),
            ..goal
        };
        for target in [nearby, goal] {
            let current = engine.sample_window_rect(7, start);
            engine.set_layout_target(7, target);
            let animation = engine.layout_animations[&7];
            assert_eq!(animation.start, current);
            assert_eq!(animation.target, target);
            assert_eq!(animation.elapsed_secs, 0.0);
            engine.tick(0.1);
        }
        engine.tick(0.1);
        assert_eq!(engine.sample_window_rect(7, start), goal);
        assert!(!engine.is_animating());

        // 已经到达目标时仍按原收敛规则落到新值，不应丢掉微小的位置变化。
        engine.set_layout_target(7, nearby);
        assert_eq!(engine.sample_window_rect(7, start), nearby);
        assert!(!engine.is_animating());
    }

    #[test]
    fn layout_target_interpolates_and_converges() {
        let mut engine = CardAnimationEngine::new();
        let start = AnimRect {
            x: 0.0,
            y: 0.0,
            width: 100.0,
            height: 200.0,
        };
        let target = AnimRect {
            x: 100.0,
            y: 80.0,
            width: 500.0,
            height: 700.0,
        };

        engine.set_layout_target(7, start);
        engine.set_layout_target(7, target);
        assert_rect_close(engine.sample_window_rect(7, start), start);
        assert!(engine.is_animating());

        engine.tick(0.1);
        let middle = engine.sample_window_rect(7, start);
        assert!(middle.x > start.x && middle.x < target.x);
        assert!(middle.width > start.width && middle.width < target.width);

        engine.tick(0.1);
        assert_rect_close(engine.sample_window_rect(7, start), target);
        assert!(!engine.is_animating());
    }

    #[test]
    fn layout_target_equal_to_current_is_not_marked_active() {
        let mut engine = CardAnimationEngine::new();
        engine.set_layout_target(3, TARGET_RECT);
        engine.set_layout_target(3, TARGET_RECT);

        assert!(!engine.is_animating());
        assert_rect_close(
            engine.sample_window_rect(3, AnimRect::default()),
            TARGET_RECT,
        );
    }

    #[test]
    fn abnormal_dt_is_clamped_and_does_not_create_non_finite_values() {
        let mut engine = CardAnimationEngine::new();
        engine.trigger_card_flip(0, 1, 2, CardFlipDirection::Next, TARGET_RECT);
        engine.tick(f32::NAN);
        engine.tick(-1.0);
        let initial = engine.sample_slot_cards(0, 2, TARGET_RECT);
        assert_eq!(initial[0].offset_x, 0.0);
        assert!(engine.is_animating());

        engine.tick(f32::INFINITY);
        let after_infinity = engine.sample_slot_cards(0, 2, TARGET_RECT);
        assert!(engine.is_animating());
        after_infinity.iter().for_each(assert_finite_transform);

        engine.tick(10.0);
        engine.tick(10.0);
        assert!(!engine.is_animating());
        let settled = engine.sample_slot_cards(0, 2, TARGET_RECT);
        settled.iter().for_each(assert_finite_transform);
    }

    #[test]
    fn invalid_rect_values_are_sanitized_before_sampling() {
        let invalid = AnimRect {
            x: f32::NAN,
            y: f32::INFINITY,
            width: -10.0,
            height: f32::NEG_INFINITY,
        };
        let mut engine = CardAnimationEngine::new();
        engine.trigger_card_flip(0, 1, 2, CardFlipDirection::Next, invalid);
        engine.tick(0.1);
        let cards = engine.sample_slot_cards(0, 2, invalid);

        assert_eq!(cards.len(), 2);
        cards.iter().for_each(assert_finite_transform);
        assert_eq!(cards[0].rect, AnimRect::default());
    }

    #[test]
    fn dots_are_empty_for_a_single_page() {
        let dots = compute_stack_dots(TARGET_RECT, 0, 1);
        assert!(dots.is_empty());
    }

    #[test]
    fn dots_have_one_active_point_and_stay_inside_a_normal_slot() {
        let dots = compute_stack_dots(TARGET_RECT, 2, 5);
        assert_eq!(dots.len(), 5);
        assert_eq!(dots.iter().filter(|dot| dot.is_active).count(), 1);
        assert!(dots[2].is_active);
        for dot in &dots {
            assert!(dot.cx - dot.radius >= TARGET_RECT.x - 0.001);
            assert!(dot.cx + dot.radius <= TARGET_RECT.x + TARGET_RECT.width + 0.001);
            assert!(dot.cy - dot.radius >= TARGET_RECT.y - 0.001);
            assert!(dot.cy + dot.radius <= TARGET_RECT.y + TARGET_RECT.height + 0.001);
            assert!(dot.radius.is_finite());
        }
    }

    #[test]
    fn many_page_dots_compress_spacing_without_overflow() {
        let rect = AnimRect {
            x: 12.0,
            y: 20.0,
            width: 180.0,
            height: 240.0,
        };
        let dots = compute_stack_dots(rect, 31, 32);
        assert_eq!(dots.len(), 32);
        assert_eq!(dots.iter().filter(|dot| dot.is_active).count(), 1);
        assert!(dots.windows(2).all(|pair| pair[1].cx >= pair[0].cx));
        for dot in &dots {
            assert!(dot.cx - dot.radius >= rect.x - 0.001);
            assert!(dot.cx + dot.radius <= rect.x + rect.width + 0.001);
            assert!(dot.cy - dot.radius >= rect.y - 0.001);
            assert!(dot.cy + dot.radius <= rect.y + rect.height + 0.001);
        }
    }

    #[test]
    fn invalid_active_index_is_clamped_to_the_last_page() {
        let dots: Vec<DotIndicator> = compute_stack_dots(TARGET_RECT, usize::MAX, 3);
        assert_eq!(dots.iter().filter(|dot| dot.is_active).count(), 1);
        assert!(dots[2].is_active);
    }

    #[test]
    fn extreme_window_count_is_bounded_and_keeps_one_visible_active_dot() {
        let dots = compute_stack_dots(TARGET_RECT, usize::MAX, MAX_STACK_DOTS + 1);

        assert_eq!(dots.len(), MAX_STACK_DOTS);
        assert_eq!(dots.iter().filter(|dot| dot.is_active).count(), 1);
        assert!(dots[MAX_STACK_DOTS - 1].is_active);
    }

    #[test]
    fn tiny_nonfinite_and_negative_rectangles_stay_finite() {
        for rect in [
            AnimRect {
                x: f32::NAN,
                y: f32::INFINITY,
                width: f32::NEG_INFINITY,
                height: -1.0,
            },
            AnimRect {
                x: -10.0,
                y: 20.0,
                width: 0.001,
                height: 0.001,
            },
        ] {
            let dots = compute_stack_dots(rect, usize::MAX, 4);
            assert_eq!(dots.len(), 4);
            assert_eq!(dots.iter().filter(|dot| dot.is_active).count(), 1);
            assert!(dots.iter().all(|dot| {
                dot.cx.is_finite()
                    && dot.cy.is_finite()
                    && dot.radius.is_finite()
                    && dot.radius >= 0.0
            }));
        }
    }
}
