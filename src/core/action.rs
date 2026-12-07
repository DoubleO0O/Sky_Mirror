//! compositor 的语义动作层。
//!
//! `Action` 表达“用户希望 compositor 做什么”，而不是具体键盘按键或设备事件。
//! 输入层先产生 `InputEvent`，EventLoop 再将其转换为 `Action`，最后统一交给
//! `State::dispatch_action()` 修改集中状态。

/// 复用 workspace 定义的 Z 轴循环方向，使输入动作与纯数据结果使用同一语义。
pub use crate::core::workspace::StackCycleDirection;

/// 所有可由输入触发的 compositor 语义动作。
///
/// 该枚举是输入意图与状态修改之间的稳定边界。新增真实键盘、触摸或 IPC 输入时，
/// 都应先转换为这里的动作，而不是绕过 `State` 直接修改 workspace 或 focus。
#[derive(Debug, Clone, Copy)]
pub enum Action {
    /// 循环切换到下一个工作区。
    NextWorkspace,

    /// 循环切换到上一个工作区。
    PrevWorkspace,

    /// 切换到指定稳定 ID 的工作区。
    ///
    /// 参数是目标 workspace 的稳定 ID，而不是 Vec 下标。
    SwitchWorkspace(u32),

    /// 创建一个新的逻辑窗口并分配到当前工作区。
    SpawnWindow,

    /// 关闭当前焦点窗口。
    ///
    /// 如果当前没有焦点窗口，该动作不会修改 workspace。
    CloseFocusedWindow,

    /// 将焦点移动到下一个包含可见窗口的 slot。
    FocusNextSlot,

    /// 将焦点移动到上一个包含可见窗口的 slot。
    FocusPrevSlot,

    /// 尝试直接聚焦指定 slot。
    ///
    /// 参数是固定 slot ID，当前合法范围为 0..=3。
    FocusSlot(u8),

    /// 在当前 slot 的 stack 中循环切换到下一个 active window。
    NextInStack,

    /// 在当前 slot 的 stack 中循环切换到上一个 active window。
    PrevInStack,

    /// 在当前 slot 的 stack 中按明确方向循环切换。
    CycleStack(StackCycleDirection),

    /// 将当前工作区的 Split 比例调整为给定目标值。
    ///
    /// State 会把目标值安全钳制到 `0.25..=0.75`；该动作是绝对目标值而不是
    /// 隐含的步长，调用方可以直接把滑块或布局策略的比例传入。
    AdjustSplitRatio(f32),

    /// 将当前工作区的 Split 比例恢复为默认值 0.5。
    ResetSplitRatio,

    /// 将当前焦点窗口移动到指定固定 slot，并使其成为目标 slot 的 active window。
    MoveFocusedWindowToSlot(u8),

    /// 按 Fullscreen、Split、Grid 的顺序循环布局模式。
    CycleLayout,

    /// 将当前工作区布局直接设为 Fullscreen。
    SetLayoutFullscreen,

    /// 将当前工作区布局直接设为 Split。
    SetLayoutSplit,

    /// 将当前工作区布局直接设为 Grid。
    SetLayoutGrid,

    /// 更新当前虚拟输出尺寸。
    ///
    /// 该动作模拟未来由真实 output hotplug 或 mode change 产生的尺寸变化。
    ResizeOutput {
        /// 新的逻辑输出宽度。
        width: u32,

        /// 新的逻辑输出高度。
        height: u32,
    },
}

impl PartialEq for Action {
    fn eq(&self, other: &Self) -> bool {
        use Action::*;

        match (self, other) {
            (NextWorkspace, NextWorkspace)
            | (PrevWorkspace, PrevWorkspace)
            | (SpawnWindow, SpawnWindow)
            | (CloseFocusedWindow, CloseFocusedWindow)
            | (FocusNextSlot, FocusNextSlot)
            | (FocusPrevSlot, FocusPrevSlot)
            | (NextInStack, NextInStack)
            | (PrevInStack, PrevInStack)
            | (ResetSplitRatio, ResetSplitRatio)
            | (CycleLayout, CycleLayout)
            | (SetLayoutFullscreen, SetLayoutFullscreen)
            | (SetLayoutSplit, SetLayoutSplit)
            | (SetLayoutGrid, SetLayoutGrid) => true,
            (SwitchWorkspace(left), SwitchWorkspace(right)) => left == right,
            (FocusSlot(left), FocusSlot(right)) => left == right,
            (CycleStack(left), CycleStack(right)) => left == right,
            (AdjustSplitRatio(left), AdjustSplitRatio(right)) => left.to_bits() == right.to_bits(),
            (MoveFocusedWindowToSlot(left), MoveFocusedWindowToSlot(right)) => left == right,
            (
                ResizeOutput {
                    width: left_width,
                    height: left_height,
                },
                ResizeOutput {
                    width: right_width,
                    height: right_height,
                },
            ) => left_width == right_width && left_height == right_height,
            _ => false,
        }
    }
}

// `Action` 仍作为 CoreCommand 的 Eq 字段使用；浮点动作按位比较，保证包括 NaN 在内
// 的每一个动作值都具备稳定的等价关系。
impl Eq for Action {}
