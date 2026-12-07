//! 鼠标指针与布局几何之间的纯函数。
//!
//! 本模块只处理输出坐标、Split 分割线和窗口 placement 的几何关系，不持有
//! 平台资源，也不修改布局或状态。

use crate::core::layout::{OutputSize, Rect};

const DEFAULT_SPLIT_RATIO: f32 = 0.5;
const MIN_SPLIT_RATIO: f64 = 0.25;
const MAX_SPLIT_RATIO: f64 = 0.75;

/// 计算 Split 模式垂直分割线的可抓取矩形。
///
/// 分割线位置与布局使用的左侧宽度保持一致：以 `output.width * ratio` 的
/// 向下取整结果作为分割边界，并让可抓取区域从该边界向左右展开。区域不强制
/// 裁剪到输出内部，因此即使抓取宽度超过输出宽度，返回值仍保持请求的宽度。
pub fn split_divider_rect(output: OutputSize, ratio: f32, grab_width: u32) -> Rect {
    let divider_x = divider_x(output, ratio);
    let half_grab_width = (grab_width / 2) as i64;
    let x = (divider_x as i64 - half_grab_width).clamp(i32::MIN as i64, i32::MAX as i64) as i32;

    Rect {
        x,
        y: 0,
        width: grab_width,
        height: output.height,
    }
}

/// 判断指针是否位于 Split 分割线的可抓取区域内。
///
/// 命中采用左上包含、右下不包含的半开区间；非有限坐标自然不会命中任何
/// 有限矩形。
pub fn hit_divider(
    point_x: f64,
    point_y: f64,
    output: OutputSize,
    ratio: f32,
    grab_width: u32,
) -> bool {
    let rect = split_divider_rect(output, ratio, grab_width);
    point_in_rect(point_x, point_y, rect)
}

/// 将拖拽指针的水平坐标换算为 Split 比例。
///
/// 结果会钳制到 `0.25..=0.75`。输出宽度为零或坐标不是有限值时，返回默认
/// 比例 `0.5`，避免产生不可用的比例或除零结果。
pub fn ratio_from_drag_x(point_x: f64, output: OutputSize) -> f32 {
    if output.width == 0 || !point_x.is_finite() {
        return DEFAULT_SPLIT_RATIO;
    }

    ((point_x / output.width as f64).clamp(MIN_SPLIT_RATIO, MAX_SPLIT_RATIO)) as f32
}

/// 返回指针命中的最后一个 placement 槽位。
///
/// 每个矩形采用左上包含、右下不包含的半开区间；当矩形重叠时，后出现的
/// placement 具有更高的命中优先级，因此从切片末尾向前查找。
pub fn slot_at_point(point_x: f64, point_y: f64, placements: &[(u8, Rect)]) -> Option<u8> {
    placements
        .iter()
        .rev()
        .find(|(_, rect)| point_in_rect(point_x, point_y, *rect))
        .map(|(slot, _)| *slot)
}

fn divider_x(output: OutputSize, ratio: f32) -> i32 {
    let ratio = if ratio.is_finite() {
        ratio as f64
    } else {
        DEFAULT_SPLIT_RATIO as f64
    };

    (output.width as f64 * ratio).floor() as i32
}

fn point_in_rect(point_x: f64, point_y: f64, rect: Rect) -> bool {
    point_x.is_finite()
        && point_y.is_finite()
        && point_x >= rect.x as f64
        && point_y >= rect.y as f64
        && point_x < rect.x as f64 + rect.width as f64
        && point_y < rect.y as f64 + rect.height as f64
}

#[cfg(test)]
mod tests {
    use super::{hit_divider, ratio_from_drag_x, slot_at_point, split_divider_rect};
    use crate::core::layout::{OutputSize, Rect};

    fn output(width: u32, height: u32) -> OutputSize {
        OutputSize { width, height }
    }

    #[test]
    fn divider_rect_is_centered_on_floor_split_boundary() {
        assert_eq!(
            split_divider_rect(output(101, 60), 0.5, 9),
            Rect {
                x: 46,
                y: 0,
                width: 9,
                height: 60,
            }
        );
    }

    #[test]
    fn divider_hit_uses_left_top_inclusive_right_bottom_exclusive_bounds() {
        let rect = split_divider_rect(output(100, 40), 0.5, 10);

        assert!(hit_divider(rect.x as f64, 0.0, output(100, 40), 0.5, 10));
        assert!(hit_divider(
            (rect.x + rect.width as i32 - 1) as f64,
            39.0,
            output(100, 40),
            0.5,
            10,
        ));
        assert!(!hit_divider(
            (rect.x + rect.width as i32) as f64,
            20.0,
            output(100, 40),
            0.5,
            10,
        ));
        assert!(!hit_divider(50.0, 40.0, output(100, 40), 0.5, 10,));
    }

    #[test]
    fn ratio_from_drag_clamps_both_sides() {
        let output = output(1000, 800);

        assert_eq!(ratio_from_drag_x(-100.0, output), 0.25);
        assert_eq!(ratio_from_drag_x(100.0, output), 0.25);
        assert_eq!(ratio_from_drag_x(500.0, output), 0.5);
        assert_eq!(ratio_from_drag_x(900.0, output), 0.75);
        assert_eq!(ratio_from_drag_x(1200.0, output), 0.75);
    }

    #[test]
    fn ratio_from_drag_handles_zero_width_and_non_finite_coordinates() {
        let zero_width = output(0, 800);
        assert_eq!(ratio_from_drag_x(100.0, zero_width), 0.5);
        assert_eq!(ratio_from_drag_x(f64::NAN, output(1000, 800)), 0.5);
        assert_eq!(ratio_from_drag_x(f64::INFINITY, output(1000, 800)), 0.5);
        assert_eq!(ratio_from_drag_x(f64::NEG_INFINITY, output(1000, 800)), 0.5);
    }

    #[test]
    fn slot_hit_has_inclusive_left_top_and_exclusive_right_bottom_edges() {
        let placements = [(
            3,
            Rect {
                x: 10,
                y: 20,
                width: 30,
                height: 40,
            },
        )];

        assert_eq!(slot_at_point(10.0, 20.0, &placements), Some(3));
        assert_eq!(slot_at_point(39.999, 59.999, &placements), Some(3));
        assert_eq!(slot_at_point(40.0, 30.0, &placements), None);
        assert_eq!(slot_at_point(20.0, 60.0, &placements), None);
    }

    #[test]
    fn slot_hit_prefers_later_overlapping_placement() {
        let placements = [
            (
                1,
                Rect {
                    x: 0,
                    y: 0,
                    width: 100,
                    height: 100,
                },
            ),
            (
                2,
                Rect {
                    x: 25,
                    y: 25,
                    width: 50,
                    height: 50,
                },
            ),
        ];

        assert_eq!(slot_at_point(50.0, 50.0, &placements), Some(2));
        assert_eq!(slot_at_point(10.0, 10.0, &placements), Some(1));
    }

    #[test]
    fn zero_sized_rectangles_and_non_finite_points_do_not_hit() {
        let placements = [
            (
                1,
                Rect {
                    x: 0,
                    y: 0,
                    width: 0,
                    height: 100,
                },
            ),
            (
                2,
                Rect {
                    x: 10,
                    y: 10,
                    width: 20,
                    height: 20,
                },
            ),
        ];

        assert_eq!(slot_at_point(0.0, 0.0, &placements), None);
        assert_eq!(slot_at_point(f64::NAN, 15.0, &placements), None);
        assert_eq!(slot_at_point(15.0, f64::INFINITY, &placements), None);
        assert!(!hit_divider(f64::NAN, 10.0, output(100, 100), 0.5, 10,));
    }

    #[test]
    fn zero_sized_output_keeps_requested_grab_width_and_height() {
        assert_eq!(
            split_divider_rect(output(0, 0), 0.5, 7),
            Rect {
                x: -3,
                y: 0,
                width: 7,
                height: 0,
            }
        );
        assert!(!hit_divider(0.0, 0.0, output(0, 0), 0.5, 7));
    }
}
