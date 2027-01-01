//! compositor 的集中式全局状态与唯一状态修改入口。
//!
//! `State` 是事件循环持有的根状态，包含 compositor-owned 状态和 WindowRegistry。
//! `CompositorState` 集中管理 workspace、focus、output 和运行标志。
//! 输入必须先转换为 Action，再通过 `State::dispatch_action()` 修改这些状态。
//!
//! 从状态到绘制的路径保持只读：
//! Workspace -> LayoutEngine -> SceneBuilder -> RenderPlanner -> RenderFrame。
//! 输出与运行标志不参与会话恢复，平台资源由各入口自行管理。

use std::{fs, io};

pub use crate::core::workspace::{SlotStackSummary, StackCycleDirection, StackCycleOutcome};

use crate::core::{
    action::Action,
    client::{ClientId, ClientKind, ClientRegistry},
    command::{CommandHandler, CommandResult, CoreCommand},
    diagnostics::DebugBundle,
    focus::FocusState,
    inspector::{Inspector, SystemDebugSnapshot},
    layout::{LayoutEngine, OutputSize, WindowPlacement},
    output::OutputState,
    render::{RenderFrame, RenderPlanner},
    scene::{SceneBuilder, SceneFrame},
    session::{SessionState, workspace_from_session, workspace_to_session},
    surface::{SurfaceId, SurfaceRegistry, SurfaceRole},
    validator::{StateValidator, ValidationReport},
    window::{WindowKind, WindowRegistry},
    workspace::{DEFAULT_SPLIT_RATIO, LayoutMode, WindowId, Workspace, clamp_split_ratio},
};

/// compositor 自身拥有的集中状态。
///
/// 将工作区、焦点、输出和主循环运行位集中到同一处，
/// 避免多个模块分别持有可变副本而产生不一致。
pub struct CompositorState {
    /// compositor 管理的全部 workspace。
    pub workspaces: Vec<Workspace>,
    /// 当前活动 workspace 的稳定 ID。
    pub current_workspace: u32,
    /// 当前 workspace/slot/window 的显式焦点状态。
    pub focus: FocusState,
    /// 当前输出尺寸。
    ///
    /// 该状态影响布局和渲染帧，但不会写入 session。
    pub output: OutputState,
    /// 主事件循环是否继续运行。
    pub running: bool,
    /// 最近一次成功的 Z 轴卡片叠切换结果。
    ///
    /// 该结果只保留纯数据，渲染层可以读取它触发翻页动画；长度不超过 1 的
    /// stack 切换不会覆盖已有结果，也不会制造伪事件。
    pub last_stack_cycle: Option<StackCycleOutcome>,
}

impl CompositorState {
    /// 创建默认 compositor 状态。
    ///
    /// 初始化三个固定 workspace、空焦点和 1920x1080 虚拟输出，主循环尚未启动。
    pub fn new() -> Self {
        Self::with_output(OutputState::default_virtual())
    }

    fn with_output(output: OutputState) -> Self {
        Self {
            workspaces: vec![Workspace::new(0), Workspace::new(1), Workspace::new(2)],
            current_workspace: 0,
            focus: FocusState::new(),
            output,
            running: false,
            last_stack_cycle: None,
        }
    }

    /// 打开主循环的运行位。入口在此之前完成自身的资源初始化。
    pub fn start(&mut self) {
        self.running = true;
    }

    /// 可变获取当前 workspace。
    ///
    /// 根据稳定 ID 查找而不是直接把 ID 当作 Vec 下标，因此 workspace 重排后仍安全。
    /// 当前 ID 无效时返回 None，不会 panic。
    pub fn current_workspace_mut(&mut self) -> Option<&mut Workspace> {
        self.workspaces
            .iter_mut()
            .find(|workspace| workspace.id == self.current_workspace)
    }

    /// 只读获取当前 workspace。
    ///
    /// layout、scene 和 render frame 计算通过该入口读取状态，不会修改 workspace。
    pub fn current_workspace(&self) -> Option<&Workspace> {
        self.workspaces
            .iter()
            .find(|workspace| workspace.id == self.current_workspace)
    }

    /// 返回当前 workspace 的稳定 ID。
    pub fn current_workspace_id(&self) -> u32 {
        self.current_workspace
    }

    /// 返回当前 workspace 的全部叠层视觉提示摘要。
    pub fn slot_stack_summaries(&self) -> Vec<SlotStackSummary> {
        self.fixed_slot_stack_summaries()
            .map(Vec::from)
            .unwrap_or_default()
    }

    /// 区分当前工作区缺失与存在但四槽全空，仅在焦点记录含窗口 ID 时标记槽位。
    fn fixed_slot_stack_summaries(&self) -> Option<[SlotStackSummary; 4]> {
        self.current_workspace()
            .map(|workspace| self.summaries_for_workspace(workspace))
    }

    fn summaries_for_workspace(&self, workspace: &Workspace) -> [SlotStackSummary; 4] {
        let focused_slot = self.focus.window.is_some().then_some(self.focus.slot);
        workspace.fixed_slot_stack_summaries(focused_slot)
    }

    /// 读取最近一次成功的 stack 循环切换结果。
    pub fn last_stack_cycle_outcome(&self) -> Option<StackCycleOutcome> {
        self.last_stack_cycle
    }

    /// `last_stack_cycle_outcome()` 的简短别名，便于渲染层轮询最近一次结果。
    pub fn last_stack_cycle(&self) -> Option<StackCycleOutcome> {
        self.last_stack_cycle_outcome()
    }

    /// 取出最近一次 stack 循环切换结果，供一次性动画消费。
    pub fn take_last_stack_cycle_outcome(&mut self) -> Option<StackCycleOutcome> {
        self.last_stack_cycle.take()
    }

    /// 返回当前 OutputState 中的逻辑输出尺寸。
    pub fn current_output_size(&self) -> OutputSize {
        self.output.size()
    }

    /// 更新当前输出尺寸。
    ///
    /// 该操作只修改 OutputState，不切换 workspace、不改变 focus，也不触发 session restore。
    pub fn resize_output(&mut self, size: OutputSize) {
        self.output.resize(size);
    }

    /// 为当前 workspace 计算窗口 placement。
    ///
    /// 当前 `FocusState.slot` 会作为 Fullscreen 的优先可见 slot；如果该 slot 为空，
    /// LayoutEngine 会回退到第一个 occupied slot。current_workspace ID 无效时返回空列表。
    pub fn current_layout(&self, output: OutputSize) -> Vec<WindowPlacement> {
        self.current_workspace()
            .map(|workspace| self.layout_for_workspace(workspace, output))
            .unwrap_or_default()
    }

    fn layout_for_workspace(
        &self,
        workspace: &Workspace,
        output: OutputSize,
    ) -> Vec<WindowPlacement> {
        // 即使焦点窗口为空，全屏布局仍优先尝试焦点槽。
        LayoutEngine::compute_workspace_with_focus(workspace, Some(self.focus.slot), output)
    }

    /// 按当前布局的可见顺序查找指定槽，只为命中项计算矩形，不校准焦点。
    pub(crate) fn visible_slot_placement(
        &self,
        slot: u8,
        output: OutputSize,
    ) -> Option<WindowPlacement> {
        let ws = self.current_workspace()?;
        let target = LayoutEngine::visible_windows(ws, Some(self.focus.slot))
            .find(|&(visible_slot, _)| visible_slot == slot)?;
        Some(LayoutEngine::placement(ws, output, target))
    }

    /// 在向客户端同步布局前，以本次实际显示的窗口校准焦点。
    ///
    /// 普通槽位导航只关心是否有窗口，分屏却可能隐藏整个非空槽位。
    /// 优先采用可见的请求目标。请求落在隐藏槽位时保留仍可见的旧目标，
    /// 两者都不可见时按布局顺序选第一个。没有可见窗口
    /// 时清空键盘目标，不能再走会选中隐藏窗口的 `refresh_focus`。
    pub(crate) fn layout_with_visible_focus(
        &mut self,
        output: OutputSize,
        previous: Option<WindowId>,
    ) -> Vec<WindowPlacement> {
        let placements = self.current_layout(output);
        let target = self.visible_target(placements.iter().map(|p| (p.slot, p.window)), previous);
        self.focus = FocusState {
            workspace: self.current_workspace,
            slot: target.map_or(0, |(slot, _)| slot),
            window: target.map(|(_, id)| id),
        };
        placements
    }

    // 完整布局与删除中的可见后继共用同一优先级，不依赖后端的窗口表。
    fn visible_target(
        &self,
        visible: impl Iterator<Item = (u8, WindowId)> + Clone,
        previous: Option<WindowId>,
    ) -> Option<(u8, WindowId)> {
        let mut visible = visible;
        visible
            .clone()
            .find(|&(_, id)| Some(id) == self.focus.window)
            .or_else(|| visible.clone().find(|&(_, id)| Some(id) == previous))
            .or_else(|| visible.next())
    }

    /// 键焦已撤空时按正式布局的优先级只读解析后继，只为命中槽计算几何。
    /// 不改焦点，也不能跳过仍占据可见槽的待删窗口。
    pub(crate) fn visible_successor(&self) -> Option<WindowPlacement> {
        let ws = self.current_workspace()?;
        let visible = LayoutEngine::visible_windows(ws, Some(self.focus.slot));
        let target = self.visible_target(visible, None)?;
        Some(LayoutEngine::placement(
            ws,
            self.current_output_size(),
            target,
        ))
    }

    /// 为当前 workspace 构建 SceneFrame。
    ///
    /// LayoutEngine 提供可见窗口与几何位置，FocusState 提供 focused window，
    /// SceneBuilder 将二者合并并计算简化 z-index。
    pub fn current_scene(&self, output: OutputSize) -> SceneFrame {
        // placement 是当前 workspace 的只读布局快照。
        let placements = self.current_layout(output);

        SceneBuilder::build(self.current_workspace, self.focus.window, placements)
    }

    /// 使用明确输出尺寸构建 RenderFrame。
    ///
    /// 该方法保留给测试或未来多输出调用方；它不会读取或修改 OutputState。
    pub fn current_render_frame(&self, output: OutputSize) -> RenderFrame {
        // 先构建场景快照，再规划为 renderer 边界使用的命令列表。
        let scene = self.current_scene(output);

        RenderPlanner::from_scene(&scene)
    }

    /// 使用当前 OutputState 尺寸构建 RenderFrame。
    ///
    /// EventLoop 调用该方法，因此无需知道或硬编码具体输出大小。
    pub fn current_render_frame_for_current_output(&self) -> RenderFrame {
        self.current_render_frame(self.current_output_size())
    }

    /// 将窗口分配到当前 workspace，并在成功后刷新焦点。
    ///
    /// Workspace 自己维护固定 slot 与 stack 不变量；CompositorState 只负责在容器
    /// 变化后重新推导 focus.window，确保焦点指向 Single 或 Stack 的 active window。
    pub fn assign_window_to_current_workspace(&mut self, window: WindowId) -> bool {
        // 可变 workspace 借用限制在该表达式中，结束后才能再次可变借用 self 刷新焦点。
        let assigned = if let Some(workspace) = self.current_workspace_mut() {
            workspace.assign_window(window);
            true
        } else {
            false
        };

        // 只有实际完成分配后才刷新，避免无效 current_workspace 改写原焦点。
        if assigned {
            self.refresh_focus();
        }

        assigned
    }

    /// 将当前焦点窗口移动到指定 slot，并让目标 slot 成为新的焦点位置。
    ///
    /// Workspace 负责更新源 slot 的 Stack active 索引以及目标 slot 的内容形态；
    /// CompositorState 只在移动成功后统一刷新焦点，避免 State 与容器出现分叉。
    pub fn move_focused_window_to_slot(&mut self, target_slot: u8) -> bool {
        let Some(window) = self.focus.window else {
            return false;
        };
        let source_slot = self.focus.slot;
        let moved = self
            .current_workspace_mut()
            .map(|workspace| workspace.move_window_to_slot(window, source_slot, target_slot))
            .unwrap_or(false);

        if moved {
            self.focus.set_slot(target_slot);
            self.refresh_focus();
        }

        moved
    }

    /// 关闭当前焦点窗口，并修复 workspace 容器与焦点状态。
    ///
    /// 输入来自 `FocusState.window`。删除只发生在当前 workspace 中：
    /// Workspace 负责维护 Empty、Single 与 Stack 的结构不变量，删除结束后本方法
    /// 调用 `refresh_focus()`，确保焦点重新指向当前 slot 的 active window 或下一个
    /// occupied slot。
    pub fn close_focused_window(&mut self) -> bool {
        // 先复制焦点 WindowId，避免后续可变借用 workspace 时同时借用 focus。
        let Some(window) = self.focus.window else {
            println!("[Compositor] No focused window to close");
            return false;
        };

        // 将 workspace 的可变借用限制在该表达式内，借用结束后才能刷新整个状态。
        let removed = self
            .current_workspace_mut()
            .map(|workspace| workspace.remove_window(window))
            .unwrap_or(false);

        if removed {
            println!("[Compositor] Closed focused window {}", window);

            // 删除可能使 slot 变空或使 Stack active window 改变，必须统一重新推导焦点。
            self.refresh_focus();
            true
        } else {
            println!("[Compositor] Focused window {window} not found in current workspace");

            // 焦点指向不存在的窗口说明状态可能不一致，即使删除失败也需要修复。
            self.refresh_focus();
            false
        }
    }

    /// 从所有 workspace 中移除指定窗口，并在必要时刷新焦点。
    ///
    /// 该方法用于外部 client unmap / destroy 场景：外部系统给出具体 WindowId，
    /// compositor 删除所有可见引用，但不会操作 WindowRegistry。
    pub fn remove_window(&mut self, window: WindowId) -> bool {
        let mut removed = false;
        let mut removed_from_current_workspace = false;

        // 遍历全部 workspace，确保异常重复引用也不会残留在其他工作区。
        for workspace in &mut self.workspaces {
            if workspace.remove_window(window) {
                removed = true;

                // 当前 workspace 内容变化后需要重新推导焦点窗口。
                if workspace.id == self.current_workspace {
                    removed_from_current_workspace = true;
                }
            }
        }

        // 只有实际删除引用后才刷新，避免无效命令改变原焦点状态。
        if removed && (removed_from_current_workspace || self.focus.window == Some(window)) {
            self.refresh_focus();
        }

        removed
    }

    /// 切换到指定 workspace ID。
    ///
    /// 成功时同步更新 current_workspace、重置 FocusState 并重新解析焦点；
    /// 目标不存在时保持全部状态不变并返回 false。
    pub fn switch_workspace(&mut self, id: u32) -> bool {
        // 先验证稳定 ID 存在，避免保存一个无法解析的 current_workspace。
        if self.workspaces.iter().any(|workspace| workspace.id == id) {
            self.current_workspace = id;
            println!("[Compositor] Switched to workspace {}", id);

            // workspace 变化后旧 slot/window 组合失效，先重置再统一刷新。
            self.focus.set_workspace(id);
            self.refresh_focus();
            return true;
        }

        // 无效 ID 不 panic，也不修改原 workspace/focus。
        println!("[Compositor] Workspace {} not found", id);
        false
    }

    /// 循环切换到下一个 workspace。
    ///
    /// 使用 Vec 中的顺序导航，并在末尾 wrap 到第一个 workspace。
    pub fn next_workspace(&mut self) {
        let len = self.workspaces.len();

        // 空 workspace 列表没有可导航目标，直接保持状态。
        if len == 0 {
            return;
        }

        // 当前 ID 无效时从第一个 workspace 恢复，避免 panic。
        let next = self
            .workspaces
            .iter()
            .position(|workspace| workspace.id == self.current_workspace)
            .map(|index| (index + 1) % len)
            .unwrap_or(0);
        let id = self.workspaces[next].id;
        self.switch_workspace(id);
    }

    /// 循环切换到上一个 workspace。
    ///
    /// 位于第一个 workspace 时 wrap 到最后一个 workspace。
    pub fn prev_workspace(&mut self) {
        let len = self.workspaces.len();

        // 防御性处理 session 恢复产生的空列表。
        if len == 0 {
            return;
        }

        // 找到当前位置并安全计算前一个索引；无效 ID 回退到索引 0。
        let prev = self
            .workspaces
            .iter()
            .position(|workspace| workspace.id == self.current_workspace)
            .map(|index| if index == 0 { len - 1 } else { index - 1 })
            .unwrap_or(0);
        let id = self.workspaces[prev].id;
        self.switch_workspace(id);
    }

    /// 根据当前 workspace 和 slot 内容重新建立焦点一致性。
    ///
    /// 该方法按槽位的占用情况推导焦点，不判断布局可见性。
    /// 先尝试当前 slot，再寻找下一个 occupied slot，最后回退到 slot 0 / None。
    /// Stack 的焦点窗口始终通过 `Workspace::slot_window()` 解析 active window。
    pub fn refresh_focus(&mut self) {
        // 如果恢复数据或外部状态导致 workspace ID 不一致，先重置焦点层级。
        if self.focus.workspace != self.current_workspace {
            self.focus.set_workspace(self.current_workspace);
        }

        // 复制 slot 值，避免只读借用 current workspace 时同时借用 self.focus。
        let current_slot = self.focus.slot;

        // 在只读 workspace 借用范围内计算最终 slot/window，随后统一写回 FocusState。
        let (slot, window) = if let Some(workspace) = self.current_workspace() {
            // 当前 slot 有窗口时保持 slot，并读取 Single 或 Stack active window。
            if let Some(window) = workspace.slot_window(current_slot) {
                (current_slot, Some(window))
            // 当前 slot 为空时，循环查找下一个包含窗口的 slot。
            } else if let Some(slot) = workspace.next_occupied_slot(current_slot) {
                (slot, workspace.slot_window(slot))
            } else {
                // 整个 workspace 为空时使用确定的无焦点状态。
                (0, None)
            }
        } else {
            // current_workspace ID 无效时同样回退到安全空焦点。
            (0, None)
        };

        // set_slot 会先清除旧 window，再写入刚刚推导出的最终窗口。
        self.focus.set_slot(slot);
        self.focus.set_window(window);

        println!(
            "[Focus] workspace={}, slot={}, window={:?}",
            self.focus.workspace, self.focus.slot, self.focus.window
        );
    }

    /// 聚焦当前 workspace 中下一个包含窗口的 slot。
    ///
    /// Workspace 负责 wrap around 搜索；找到目标后再调用 refresh_focus，
    /// 以确保 focus.window 与目标 slot 的 active window 一致。
    pub fn focus_next_slot(&mut self) {
        // 先复制当前 slot，避免后续只读借用 workspace 时借用冲突。
        let current_slot = self.focus.slot;
        let next_slot = self
            .current_workspace()
            .and_then(|workspace| workspace.next_occupied_slot(current_slot));

        // 没有任何 occupied slot 时保持原焦点，不制造无效 slot。
        if let Some(slot) = next_slot {
            self.focus.set_slot(slot);
            self.refresh_focus();
        }
    }

    /// 聚焦当前 workspace 中上一个包含窗口的 slot。
    ///
    /// 行为与 `focus_next_slot()` 对称，并支持从 slot 0 wrap 到末尾。
    pub fn focus_prev_slot(&mut self) {
        let current_slot = self.focus.slot;
        let prev_slot = self
            .current_workspace()
            .and_then(|workspace| workspace.prev_occupied_slot(current_slot));

        // 只有找到可见窗口时才更新 FocusState。
        if let Some(slot) = prev_slot {
            self.focus.set_slot(slot);
            self.refresh_focus();
        }
    }

    /// 尝试直接聚焦指定 slot。
    ///
    /// 只接受固定范围 0..4 且包含 active window 的 slot；
    /// 无效或空 slot 只记录日志，不破坏现有焦点。
    pub fn focus_slot(&mut self, slot: u8) {
        // 固定 slot 模型只允许 0、1、2、3。
        let window = if slot < 4 {
            self.current_workspace()
                .and_then(|workspace| workspace.slot_window(slot))
        } else {
            None
        };

        // 存在可见窗口时才切换 slot，并通过统一刷新写入 window。
        if window.is_some() {
            self.focus.set_slot(slot);
            self.refresh_focus();
        } else {
            println!("[Focus] Slot {} is empty", slot);
        }
    }

    /// 在指定 slot 中按方向循环切换 stack，并返回动画所需的纯数据结果。
    ///
    /// 指定 slot 不等于当前焦点 slot 时只改变该 stack；只有当前焦点正落在目标
    /// slot 时才同步 `focus.window`，避免后台 slot 的切换抢走键盘焦点。
    pub fn cycle_stack(
        &mut self,
        slot: u8,
        direction: StackCycleDirection,
    ) -> Option<StackCycleOutcome> {
        let outcome = self
            .current_workspace_mut()
            .and_then(|workspace| workspace.cycle_stack(slot, direction));

        let Some(outcome) = outcome else {
            return None;
        };

        if self.focus.window.is_some() && self.focus.slot == slot {
            self.focus.set_window(Some(outcome.to_window));
        }
        self.last_stack_cycle = Some(outcome);
        println!(
            "[Stack] workspace={}, slot={}, {:?}: {} -> {}, index={}/{}",
            outcome.workspace_id,
            outcome.slot,
            outcome.direction,
            outcome.from_window,
            outcome.to_window,
            outcome.new_index,
            outcome.stack_len
        );
        Some(outcome)
    }

    /// 在当前焦点 slot 中循环切换 stack。
    pub fn cycle_focused_stack(
        &mut self,
        direction: StackCycleDirection,
    ) -> Option<StackCycleOutcome> {
        let slot = self.focus.slot;
        self.cycle_stack(slot, direction)
    }

    /// 在当前焦点 slot 的 stack 中切换到下一个 active window。
    pub fn next_in_stack(&mut self) {
        if self
            .cycle_focused_stack(StackCycleDirection::Next)
            .is_none()
        {
            println!(
                "[Compositor] No stack/window in focused slot {}",
                self.focus.slot
            );
        }
    }

    /// 在当前焦点 slot 的 stack 中切换到上一个 active window。
    pub fn prev_in_stack(&mut self) {
        if self
            .cycle_focused_stack(StackCycleDirection::Prev)
            .is_none()
        {
            println!(
                "[Compositor] No stack/window in focused slot {}",
                self.focus.slot
            );
        }
    }

    /// 按 Fullscreen -> Split -> Grid -> Fullscreen 循环当前布局。
    pub fn cycle_layout(&mut self) {
        // 只读取当前 workspace 的布局值，不在借用期间修改 self。
        let layout = match self.current_workspace().map(|workspace| workspace.layout) {
            // Fullscreen 的下一个模式固定为左右 Split。
            Some(LayoutMode::Fullscreen) => LayoutMode::Split,
            // Split 的下一个模式固定为四宫格 Grid。
            Some(LayoutMode::Split) => LayoutMode::Grid,
            // Grid 到达循环末尾后回到 Fullscreen。
            Some(LayoutMode::Grid) => LayoutMode::Fullscreen,
            // 当前 workspace 不存在时无法切换布局，保持原状态。
            None => return,
        };

        // 复用统一设置入口，确保日志和 focus 刷新行为一致。
        self.set_current_layout(layout);
    }

    /// 设置当前 workspace 的布局模式。
    ///
    /// 只修改 workspace.layout；固定 slot、stack 内容和窗口 ID 均保持不变。
    /// 设置后按槽位刷新焦点。向客户端同步前还需按本次布局校准可见焦点。
    pub fn set_current_layout(&mut self, layout: LayoutMode) {
        // current workspace 无效时安全返回，不修改其他状态。
        let Some(workspace) = self.current_workspace_mut() else {
            return;
        };

        // 可变借用仅用于写入布局并复制日志所需 ID。
        workspace.layout = layout;
        let workspace_id = workspace.id;

        println!(
            "[Layout] Workspace {} layout set to {:?}",
            workspace_id, layout
        );
        self.refresh_focus();
    }

    /// 将当前 workspace 的 Split 比例设为目标值，并执行安全钳制。
    pub fn adjust_split_ratio(&mut self, ratio: f32) {
        self.apply_split_ratio(ratio, None);
    }

    /// 在同一次定位中判断最小差值并写入。绝对设置不比较旧值，仍会规范化存储。
    /// 返回调用方是否应同步布局。缺区时用默认比例判断，但不创建工作区。
    fn apply_split_ratio(&mut self, next: f32, min_delta: Option<f32>) -> bool {
        let workspace = self.current_workspace_mut();
        if let Some(threshold) = min_delta {
            let current = workspace
                .as_deref()
                .map_or(DEFAULT_SPLIT_RATIO, |ws| ws.effective_split_ratio());
            if (next - current).abs() < threshold {
                return false;
            }
        }
        if let Some(ws) = workspace {
            ws.set_split_ratio(next);
        }
        true
    }

    /// 将当前 workspace 的 Split 比例恢复为默认值 0.5。
    pub fn reset_split_ratio(&mut self) {
        self.adjust_split_ratio(DEFAULT_SPLIT_RATIO);
    }

    /// 用 session 中的纯数据替换可恢复状态。
    ///
    /// 输出和运行位不在参数中，恢复会话不会改动它们。
    /// 替换完成后统一刷新 focus，修正可能不再指向 active window 的恢复数据。
    pub fn replace_session_state(
        &mut self,
        current_workspace: u32,
        focus: FocusState,
        workspaces: Vec<Workspace>,
    ) {
        // session 中的活动 workspace ID 替换对应的纯数据状态。
        self.current_workspace = current_workspace;

        // 焦点先按 session 快照恢复，随后由 refresh_focus 做一致性校验。
        self.focus = focus;

        // 整体替换 workspace 集合，保留当前输出和运行位。
        self.workspaces = workspaces;

        // 恢复不是一次新的 stack 动画，不能把旧运行期结果泄漏到新 session。
        self.last_stack_cycle = None;

        // 最后统一修正无效 slot、空窗口或 stack active window 对应关系。
        self.refresh_focus();
    }
}

/// EventLoop 使用的全局根状态。
///
/// `compositor` 包含 compositor-owned 运行状态，`registry` 独立负责 WindowId 分配。
/// 该分层确保 registry 只有一个生命周期，不会在 CompositorState 初始化时临时创建。
pub struct State {
    /// 工作区、焦点、输出和运行位。
    pub compositor: CompositorState,
    /// 全局唯一窗口 ID 注册表。
    pub registry: WindowRegistry,
    /// 未来 Wayland/Smithay surface 与 WindowId 的占位绑定注册表。
    pub surfaces: SurfaceRegistry,
    /// Wayland client 的纯数据占位注册表。
    pub clients: ClientRegistry,
}

/// 关闭指定窗口后的状态修改结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CloseWindowResult {
    /// 是否从任意 workspace 中移除了窗口引用。
    pub removed_from_workspace: bool,

    /// 是否在 registry 中成功标记为 dead。
    pub marked_dead: bool,

    /// 被标记为 dead 的 surface 数量。
    pub dead_surfaces: usize,
}

/// 从存活 surface detach 逻辑窗口后的核心状态修改结果。
///
/// WindowRegistry 继续保留 dead tombstone 供诊断；“移除窗口”表示 workspace/focus
/// 不再引用该 ID，且窗口不再 active。surface 记录与 `alive` 状态保持不变。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DetachWindowFromSurfaceResult {
    /// 是否从任意 workspace 中移除了窗口引用。
    pub removed_from_workspace: bool,

    /// 是否在 WindowRegistry 中成功将窗口标记为 dead。
    pub marked_window_dead: bool,
}

/// Toplevel detach 在修改核心状态前发现的结构化拒绝原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetachWindowFromSurfaceError {
    /// 请求的 SurfaceId 不存在。
    UnknownSurface {
        /// 未找到的 surface identity。
        surface: SurfaceId,
    },
    /// SurfaceId 存在但已经结束生命周期。
    SurfaceNotAlive {
        /// 已经 dead 的 surface identity。
        surface: SurfaceId,
    },
    /// 请求的 WindowId 不存在。
    UnknownWindow {
        /// 未找到的 window identity。
        window: WindowId,
    },
    /// WindowId 存在但已经结束生命周期，例如重复 detach。
    WindowNotAlive {
        /// 已经 dead 的 window identity。
        window: WindowId,
    },
    /// SurfaceId 当前没有绑定到请求的 WindowId。
    SurfaceWindowMismatch {
        /// 请求 detach 的 surface identity。
        surface: SurfaceId,
        /// 请求 detach 的 window identity。
        requested_window: WindowId,
        /// surface 当前实际绑定的窗口；未绑定时为 None。
        bound_window: Option<WindowId>,
    },
    /// 另一个存活 surface 也绑定了目标 WindowId，无法安全结束窗口。
    WindowBoundToOtherSurface {
        /// 被多个 surface 引用的 window identity。
        window: WindowId,
        /// 阻止本次 detach 的另一个存活 surface identity。
        other_surface: SurfaceId,
    },
}

/// 关闭 client 后的纯数据级联结果。
///
/// 该结果不代表真实 Wayland client 已经被 display 移除，只表示核心占位模型
/// 已经完成 client -> surface -> window 的生命周期收束。所有记录都会继续保留，
/// 并通过 alive=false 供后续诊断。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloseClientResult {
    /// client 是否成功标记为 dead。
    pub marked_dead: bool,

    /// 本次被标记为 dead 的 surface 列表。
    pub dead_surfaces: Vec<SurfaceId>,

    /// 因 client 断开而同步关闭的 window 列表。
    ///
    /// 即使多个 surface 指向同一窗口，每个 WindowId 也最多出现一次。
    pub closed_windows: Vec<WindowId>,

    /// 成功从 workspace 移除引用的 window 数量。
    pub removed_from_workspace_count: usize,

    /// 成功在 WindowRegistry 中标记为 dead 的 window 数量。
    pub marked_window_dead_count: usize,
}

/// 已有 surface 注册为窗口后的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegisterWindowForSurfaceResult {
    /// 新创建的窗口 ID。
    pub window: WindowId,

    /// surface 是否成功绑定到该窗口。
    pub bound: bool,
}

/// 关闭 surface 后的状态修改结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CloseSurfaceResult {
    /// surface 是否成功标记为 dead。
    pub surface_marked_dead: bool,

    /// 如果 surface 绑定了窗口，这里记录被同步关闭的窗口。
    pub closed_window: Option<WindowId>,

    /// 如果同步关闭了窗口，是否从 workspace 移除了窗口引用。
    pub removed_from_workspace: bool,

    /// 如果同步关闭了窗口，是否在 registry 中标记窗口为 dead。
    pub marked_window_dead: bool,
}

impl State {
    /// 创建默认全局状态并生成三个测试窗口。
    ///
    /// 测试窗口用于当前无真实 Wayland client 阶段验证布局和焦点；
    /// 程序入口随后可用 session 数据替换这些默认纯数据状态。
    pub fn new() -> Self {
        let mut state = Self::with_compositor(CompositorState::new());

        // 通过统一 spawn 入口创建窗口，确保 registry 与 workspace 分配保持同步。
        for _ in 0..3 {
            state.spawn_window();
        }

        state
    }

    /// 为持有自身后端的入口建立空工作区和注册表，首个真实窗口到达时才分配 ID。
    pub(crate) fn new_empty(size: OutputSize) -> Self {
        Self::with_compositor(CompositorState::with_output(OutputState::new(size)))
    }

    fn with_compositor(compositor: CompositorState) -> Self {
        Self {
            compositor,
            registry: WindowRegistry::new(),
            surfaces: SurfaceRegistry::new(),
            clients: ClientRegistry::new(),
        }
    }

    /// 注册一个自动分配 ID 的 client 占位记录。
    ///
    /// 该方法不接真实 Smithay client，也不会把真实连接注册到 Wayland display。
    /// client socket 连接不等于 surface 或 window，本阶段只创建独立 metadata。
    pub fn register_client(&mut self, kind: ClientKind, name: Option<String>) -> ClientId {
        self.clients.register_client(kind, name)
    }

    /// 使用指定 ID 注册 client 占位记录。
    ///
    /// 该方法用于未来 backend 或 Wayland display 已经持有稳定 client identity
    /// 的场景；当前仍然只写入纯数据注册表。
    pub fn register_client_with_id(
        &mut self,
        client: ClientId,
        kind: ClientKind,
        name: Option<String>,
    ) -> bool {
        self.clients.register_client_with_id(client, kind, name)
    }

    /// 关闭 client 占位记录，并级联关闭它拥有的 surface 和 window。
    ///
    /// Wayland client 断开后，它创建的 surface 不再有效；已经映射成逻辑窗口的
    /// surface 还必须同步从 workspace 移除窗口，并把窗口 metadata 标记为 dead。
    /// 本方法只修改纯数据 registry，不接触真实 Smithay client，也不会删除记录。
    pub fn close_client(&mut self, client: ClientId) -> CloseClientResult {
        let marked_dead = self.clients.mark_dead(client);

        // 不存在的 client 不触发基于悬空 owner 的级联，返回明确空结果。
        if !marked_dead {
            return CloseClientResult {
                marked_dead: false,
                dead_surfaces: Vec::new(),
                closed_windows: Vec::new(),
                removed_from_workspace_count: 0,
                marked_window_dead_count: 0,
            };
        }

        // 必须在修改 surface 生命周期前收集窗口；同一窗口在 registry 内部已去重。
        let windows = self.surfaces.windows_for_client(client);
        let dead_surfaces = self.surfaces.mark_dead_for_client(client);
        let mut closed_windows = Vec::new();
        let mut removed_from_workspace_count = 0;
        let mut marked_window_dead_count = 0;

        for window in windows {
            // 防御性去重保证异常数据下每个窗口在单次级联中也只关闭一次。
            if closed_windows.contains(&window) {
                continue;
            }

            let result = self.close_window(window);

            if result.removed_from_workspace {
                removed_from_workspace_count += 1;
            }

            if result.marked_dead {
                marked_window_dead_count += 1;
            }

            closed_windows.push(window);
        }

        CloseClientResult {
            marked_dead,
            dead_surfaces,
            closed_windows,
            removed_from_workspace_count,
            marked_window_dead_count,
        }
    }

    /// 创建窗口 ID，并把窗口分配到当前 workspace。
    ///
    /// WindowRegistry 是唯一 ID 来源；分配失败时仍保留已创建 ID，
    /// 但记录日志以暴露无效 current_workspace 状态。
    pub fn spawn_window(&mut self) -> WindowId {
        // 当前无真实 client，先创建带默认 metadata 的 mock 窗口记录。
        let window = self.registry.create_mock();
        if !self.compositor.assign_window_to_current_workspace(window) {
            println!("[State] No current workspace for window {}", window);
        }
        return window;
    }

    /// 取号即登记，之后才采样现场的槽位提示。未找到自然槽或移槽失败均保留登记。
    pub(super) fn admit_toplevel(&mut self, resolve: impl FnOnce() -> Option<u8>) -> CommandResult {
        let Some(window) = self.registry.try_create_mock() else {
            return CommandResult::ToplevelIdExhausted;
        };
        let target = resolve();
        let natural_slot = self.compositor.current_workspace_mut().and_then(|ws| {
            ws.assign_window(window);
            (0..ws.slots.len() as u8).find(|&slot| ws.slot_window(slot) == Some(window))
        });
        if let Some(slot) = natural_slot {
            // 只更新槽和窗口，工作区仍由成功移槽或后续可见布局校准。
            self.compositor.focus.slot = slot;
            self.compositor.focus.window = Some(window);
        }
        let move_result = target
            .filter(|&slot| self.compositor.focus.slot != slot)
            .map(|slot| self.move_focused_window_to_slot(slot));
        CommandResult::ToplevelAdmitted {
            window,
            natural_slot,
            move_result,
        }
    }

    /// 使用指定 metadata 注册窗口，并分配到当前 workspace。
    ///
    /// 该方法为未来真实 Wayland surface map 事件准备。
    /// 当前只创建逻辑窗口记录，不持有真实 surface。
    pub fn register_window(
        &mut self,
        title: impl Into<String>,
        app_id: Option<String>,
        kind: WindowKind,
    ) -> WindowId {
        self.register_window_internal(title, app_id, kind, true)
    }

    /// 使用指定 metadata 注册窗口，并可选择是否自动创建 surface 占位记录。
    ///
    /// 普通 RegisterWindow 保留自动创建行为；已有 surface map 成窗口时关闭自动创建，
    /// 避免同一个 xdg_toplevel 被重复表示为两条 surface 记录。
    fn register_window_internal(
        &mut self,
        title: impl Into<String>,
        app_id: Option<String>,
        kind: WindowKind,
        create_surface_placeholder: bool,
    ) -> WindowId {
        // metadata 移入 WindowRegistry 前先记录是否需要自动创建 surface。
        let needs_surface = create_surface_placeholder && kind == WindowKind::WaylandPlaceholder;

        // WindowRegistry 仍然是 WindowId 和 metadata 的唯一创建入口。
        let window = self.registry.create_with_metadata(title, app_id, kind);

        // workspace 分配继续由 CompositorState 维护 slot、stack 和焦点不变量。
        if !self.compositor.assign_window_to_current_workspace(window) {
            println!("[State] No current workspace for registered window {window}");
        }

        // WaylandPlaceholder 模拟未来 xdg_toplevel map，并建立纯数据 surface 绑定。
        if needs_surface {
            self.surfaces
                .register_for_window(window, SurfaceRole::XdgToplevel);
        }

        return window;
    }

    /// 注册一个尚未绑定窗口的 surface 占位记录。
    ///
    /// 该方法为未来 Smithay new surface 事件准备，只创建纯数据 SurfaceRecord，
    /// 不创建 WindowRecord，也不持有真实 Smithay surface。
    pub fn register_surface(&mut self, role: SurfaceRole) -> SurfaceId {
        self.surfaces.register_surface(role)
    }

    /// 注册一个可选绑定 client 的 surface。
    ///
    /// 该方法仍然只创建纯数据占位记录，不接真实 Smithay surface 或 client。
    /// ClientId 表示连接归属，SurfaceId 表示协议对象，WindowId 表示逻辑窗口。
    pub fn register_surface_for_client(
        &mut self,
        client: Option<ClientId>,
        role: SurfaceRole,
    ) -> SurfaceId {
        self.surfaces.register_surface_for_client(client, role)
    }

    /// 使用指定 ID 注册一个 surface 占位记录。
    ///
    /// 该方法用于未来 backend 已经持有稳定 surface identity 的场景。
    /// 重复 ID 不会覆盖已有记录，并通过 false 报告注册失败。
    pub fn register_surface_with_id(&mut self, surface: SurfaceId, role: SurfaceRole) -> bool {
        self.surfaces.register_surface_with_id(surface, role)
    }

    /// 使用指定 ID 注册一个可选绑定 client 的 surface。
    ///
    /// 如果 client 不存在，本方法仍允许创建纯数据记录，Validator 会报告问题。
    /// 这样后端事件顺序异常时不会丢失原始 surface 事实。
    pub fn register_surface_with_id_for_client(
        &mut self,
        surface: SurfaceId,
        client: Option<ClientId>,
        role: SurfaceRole,
    ) -> bool {
        self.surfaces
            .register_surface_with_id_for_client(surface, client, role)
    }

    /// 将已有 surface 绑定到已有 client。
    ///
    /// 该方法只建立纯数据归属关系，不创建 window。client 不存在时返回 false，
    /// 避免通过公开命令入口制造无效引用。
    pub fn bind_surface_to_client(&mut self, surface: SurfaceId, client: ClientId) -> bool {
        if self.clients.get(client).is_none() {
            return false;
        }

        self.surfaces.bind_client(surface, client)
    }

    /// 将已有 surface 绑定到已有窗口。
    ///
    /// 该方法只建立 SurfaceId 到 WindowId 的纯数据关系，不修改 workspace。
    /// surface 或窗口不存在时返回 false，不自动创建缺失记录。
    pub fn bind_surface_to_window(&mut self, surface: SurfaceId, window: WindowId) -> bool {
        if self.registry.get(window).is_none() {
            return false;
        }

        self.surfaces.bind_window(surface, window)
    }

    /// 为已有 surface 创建逻辑窗口，并建立绑定。
    ///
    /// 该方法模拟未来 xdg_toplevel map：surface 已经由 protocol/backend 发现，
    /// map 时创建 WindowRecord，再绑定到 WindowId，并分配到当前 workspace。
    /// surface 不存在时仍创建窗口，但通过 bound=false 明确报告绑定失败。
    pub fn register_window_for_surface(
        &mut self,
        surface: SurfaceId,
        title: impl Into<String>,
        app_id: Option<String>,
        kind: WindowKind,
    ) -> RegisterWindowForSurfaceResult {
        // 已有 surface 路径关闭自动占位创建，避免生成第二条重复 surface。
        let window = self.register_window_internal(title, app_id, kind, false);
        let bound = self.surfaces.bind_window(surface, window);

        RegisterWindowForSurfaceResult { window, bound }
    }

    /// 关闭当前焦点窗口，并同步 WindowRegistry 生命周期 metadata。
    ///
    /// CompositorState 负责从 workspace 的 Slot/Stack 中移除窗口并刷新焦点；
    /// State 负责把同一个 WindowId 在 registry 中标记为 dead。
    pub fn close_focused_window(&mut self) -> bool {
        // 在 CompositorState 修改焦点前保存原 WindowId，供 registry 同步生命周期。
        let focused = self.compositor.focus.window;
        let closed = self.compositor.close_focused_window();

        // 只有 workspace 确认删除成功后，才把对应 metadata 标记为 dead。
        if closed {
            if let Some(window) = focused {
                self.registry.mark_dead(window);

                // 焦点关闭同样必须结束该窗口绑定的 surface 生命周期。
                self.surfaces.mark_dead_for_window(window);
            }
        }

        return closed;
    }

    /// 将逻辑窗口从存活 surface 上 detach，并清理窗口的 active core 状态。
    ///
    /// detach 与 [`State::close_window`] 的 terminal close 语义不同：本方法会
    /// 清除 `SurfaceId -> WindowId` link、移除 workspace/focus 引用并结束窗口，
    /// 但必须保持 surface alive。它只表达 core ID 生命周期，不代表真实
    /// `xdg_toplevel` unmap callback 已接入。
    ///
    /// # Errors
    ///
    /// surface/window 不存在、已经 dead，或当前 link 与请求 pair 不匹配时，
    /// 在任何 mutation 之前返回 [`DetachWindowFromSurfaceError`]。
    pub fn detach_window_from_surface(
        &mut self,
        surface: SurfaceId,
        window: WindowId,
    ) -> Result<DetachWindowFromSurfaceResult, DetachWindowFromSurfaceError> {
        let Some(surface_record) = self.surfaces.get(surface) else {
            return Err(DetachWindowFromSurfaceError::UnknownSurface { surface });
        };
        if !surface_record.alive {
            return Err(DetachWindowFromSurfaceError::SurfaceNotAlive { surface });
        }

        let Some(window_record) = self.registry.get(window) else {
            return Err(DetachWindowFromSurfaceError::UnknownWindow { window });
        };
        if !window_record.alive {
            return Err(DetachWindowFromSurfaceError::WindowNotAlive { window });
        }

        let bound_window = surface_record.window;
        if bound_window != Some(window) {
            return Err(DetachWindowFromSurfaceError::SurfaceWindowMismatch {
                surface,
                requested_window: window,
                bound_window,
            });
        }

        if let Some(other_surface) = self
            .surfaces
            .records()
            .iter()
            .find(|record| record.id != surface && record.alive && record.window == Some(window))
            .map(|record| record.id)
        {
            return Err(DetachWindowFromSurfaceError::WindowBoundToOtherSurface {
                window,
                other_surface,
            });
        }

        // 所有可失败预检已完成；先清除精确 link，后续窗口清理不得杀死 surface。
        if !self.surfaces.detach_window(surface, window) {
            return Err(DetachWindowFromSurfaceError::SurfaceWindowMismatch {
                surface,
                requested_window: window,
                bound_window: self.surfaces.window_for_surface(surface),
            });
        }

        // CompositorState 统一修复 workspace/slot/stack/focus；registry 只保存 tombstone。
        let removed_from_workspace = self.compositor.remove_window(window);
        let marked_window_dead = self.registry.mark_dead(window);

        Ok(DetachWindowFromSurfaceResult {
            removed_from_workspace,
            marked_window_dead,
        })
    }

    /// 关闭指定窗口，并同步更新 workspace 与 registry。
    ///
    /// 这是 terminal close seam，会同步结束绑定 surface；toplevel unmap 必须调用
    /// `detach_window_from_surface`。本方法不依赖当前焦点，可关闭任意已知 WindowId。
    pub fn close_window(&mut self, window: WindowId) -> CloseWindowResult {
        // CompositorState 负责移除全部 workspace 引用并按需刷新焦点。
        let removed_from_workspace = self.compositor.remove_window(window);

        // Registry 独立记录逻辑窗口生命周期，不反向修改 workspace。
        let marked_dead = self.registry.mark_dead(window);

        // SurfaceRegistry 同步结束所有绑定到该 WindowId 的存活 surface。
        let dead_surfaces = self.surfaces.mark_dead_for_window(window);

        CloseWindowResult {
            removed_from_workspace,
            marked_dead,
            dead_surfaces,
        }
    }

    /// 关闭指定 surface，并在它绑定窗口时同步关闭窗口。
    ///
    /// 该方法用于未来 Wayland surface terminal close / destroy 事件。
    /// CloseSurface 的输入是 SurfaceId；CloseWindow 的输入是 WindowId。
    /// 本阶段只修改纯数据生命周期，不持有或销毁真实 Smithay surface。
    pub fn close_surface(&mut self, surface: SurfaceId) -> CloseSurfaceResult {
        // 必须在标记 surface dead 前保存绑定关系，供后续同步关闭逻辑使用。
        let closed_window = self.surfaces.window_for_surface(surface);
        let surface_marked_dead = self.surfaces.mark_dead(surface);
        let mut removed_from_workspace = false;
        let mut marked_window_dead = false;

        if let Some(window) = closed_window {
            // close_window 会同时标记同一窗口绑定的其他 surface 为 dead。
            let result = self.close_window(window);
            removed_from_workspace = result.removed_from_workspace;
            marked_window_dead = result.marked_dead;
        }

        CloseSurfaceResult {
            surface_marked_dead,
            closed_window,
            removed_from_workspace,
            marked_window_dead,
        }
    }

    /// 为当前输出构建 RenderFrame，并附加 WindowRegistry metadata。
    ///
    /// CompositorState 只负责生成不含 registry 信息的纯 RenderFrame；
    /// State 同时拥有 compositor 与 registry，因此在这里把 WindowId metadata
    /// 合并进独立渲染快照，避免布局、场景或 compositor 状态依赖窗口注册表。
    pub fn current_render_frame_for_current_output(&self) -> RenderFrame {
        // 先通过纯 compositor 状态生成基础渲染命令。
        let mut frame = self.compositor.current_render_frame_for_current_output();

        // metadata 只复制进本帧快照，不让 renderer 持有 registry 引用。
        frame.attach_metadata(&self.registry);
        return frame;
    }

    /// 生成当前 compositor 状态的调试快照。
    ///
    /// 该方法只读访问 State，并委托 Inspector 合并 workspace、focus、output
    /// 和 registry 信息，不影响渲染、session 或事件循环。
    pub fn debug_snapshot(&self) -> SystemDebugSnapshot {
        Inspector::snapshot(self)
    }

    /// 只读验证当前 compositor 状态是否满足核心不变量。
    ///
    /// 该方法不会修复状态，也不会修改 State，只返回独立验证报告。
    pub fn validate(&self) -> ValidationReport {
        StateValidator::validate(self)
    }

    /// 生成当前 compositor 状态的完整诊断包。
    ///
    /// 诊断包同时包含只读调试快照和只读验证报告。
    /// 该方法不会修改 State，也不会触发自动修复或日志输出。
    pub fn debug_bundle(&self) -> DebugBundle {
        DebugBundle::from_state(self)
    }

    /// 返回当前 workspace 的叠层视觉提示摘要。
    pub fn slot_stack_summaries(&self) -> Vec<SlotStackSummary> {
        self.compositor.slot_stack_summaries()
    }

    /// 为本帧返回独立的四槽摘要，后续导入缓冲时无需继续借用状态。
    pub(crate) fn fixed_slot_stack_summaries(&self) -> Option<[SlotStackSummary; 4]> {
        self.compositor.fixed_slot_stack_summaries()
    }

    /// 绘制前只查找一次当前工作区，返回独立的可见布局和含隐藏槽的摘要。
    pub(crate) fn layout_and_stack_summaries(
        &self,
        output: OutputSize,
    ) -> (Vec<WindowPlacement>, Option<[SlotStackSummary; 4]>) {
        let Some(workspace) = self.compositor.current_workspace() else {
            return (Vec::new(), None);
        };
        let layout = self.compositor.layout_for_workspace(workspace, output);
        let summaries = self.compositor.summaries_for_workspace(workspace);
        (layout, Some(summaries))
    }

    /// 读取最近一次成功的 stack 循环切换结果。
    pub fn last_stack_cycle_outcome(&self) -> Option<StackCycleOutcome> {
        self.compositor.last_stack_cycle_outcome()
    }

    /// `last_stack_cycle_outcome()` 的简短别名。
    pub fn last_stack_cycle(&self) -> Option<StackCycleOutcome> {
        self.last_stack_cycle_outcome()
    }

    /// 取出最近一次 stack 循环切换结果，供渲染动画一次性消费。
    pub fn take_last_stack_cycle_outcome(&mut self) -> Option<StackCycleOutcome> {
        self.compositor.take_last_stack_cycle_outcome()
    }

    /// `take_last_stack_cycle_outcome()` 的简短别名。
    pub fn take_last_stack_cycle(&mut self) -> Option<StackCycleOutcome> {
        self.take_last_stack_cycle_outcome()
    }

    /// 在指定 slot 中循环切换 stack，并返回切换结果。
    pub fn cycle_stack(
        &mut self,
        slot: u8,
        direction: StackCycleDirection,
    ) -> Option<StackCycleOutcome> {
        self.compositor.cycle_stack(slot, direction)
    }

    /// 在当前焦点 slot 中循环切换 stack，并返回切换结果。
    pub fn cycle_focused_stack(
        &mut self,
        direction: StackCycleDirection,
    ) -> Option<StackCycleOutcome> {
        self.compositor.cycle_focused_stack(direction)
    }

    /// 将当前焦点窗口移动到指定 slot。
    pub fn move_focused_window_to_slot(&mut self, target_slot: u8) -> bool {
        self.compositor.move_focused_window_to_slot(target_slot)
    }

    /// 将当前 workspace 的 Split 比例设为目标值并安全钳制。
    pub fn adjust_split_ratio(&mut self, ratio: f32) {
        self.apply_split_ratio(ratio, None);
    }

    /// 统一转发绝对设置和带最小差值的拖动，返回调用方是否应同步布局。
    pub(crate) fn apply_split_ratio(&mut self, next: f32, min_delta: Option<f32>) -> bool {
        self.compositor.apply_split_ratio(next, min_delta)
    }

    /// 从当前工作区的有效比例相对调节，返回用于显示的目标比例。
    /// 工作区缺失时仍从默认比例计算目标，但不创建或修改任何工作区。
    pub(crate) fn adjust_split_ratio_by(&mut self, delta: f32) -> f32 {
        let Some(workspace) = self.compositor.current_workspace_mut() else {
            return clamp_split_ratio(DEFAULT_SPLIT_RATIO + delta);
        };
        workspace.set_split_ratio(workspace.effective_split_ratio() + delta);
        workspace.split_ratio
    }

    /// 将当前 workspace 的 Split 比例恢复为默认值。
    pub fn reset_split_ratio(&mut self) {
        self.compositor.reset_split_ratio();
    }

    /// 生成当前 compositor 状态的完整诊断文本。
    ///
    /// 该方法只是 `debug_bundle().pretty_print()` 的便捷封装。
    /// 它不会修改 State，也不会触发自动修复或日志输出。
    pub fn debug_bundle_text(&self) -> String {
        self.debug_bundle().pretty_print()
    }

    /// 处理外部系统命令。
    ///
    /// 这是未来 Smithay、Wayland protocol 和 backend 进入核心状态的统一入口。
    /// 方法本身委托 CommandHandler，避免 State 中直接堆积命令分发细节。
    pub fn handle_command(&mut self, command: CoreCommand) -> CommandResult {
        CommandHandler::handle(self, command)
    }

    /// 与普通命令共用分发。仅顶层接入会使用解析器，不将其保存到命令或状态。
    pub(crate) fn handle_command_with_toplevel_resolver(
        &mut self,
        command: CoreCommand,
        resolve: impl FnOnce() -> Option<u8>,
    ) -> CommandResult {
        CommandHandler::handle_with_toplevel_resolver(self, command, Some(resolve))
    }

    /// 处理命令并返回执行结果与命令后的状态验证报告。
    ///
    /// validation 只用于观测，不自动修复、拒绝或回滚命令产生的状态。
    pub fn handle_command_with_validation(
        &mut self,
        command: CoreCommand,
    ) -> (CommandResult, ValidationReport) {
        // 旧命令入口继续是唯一状态修改 seam，兼容调用方无需迁移。
        let result = self.handle_command(command);

        // 命令完成后只读观察最终状态；报告不会修复、拒绝或回滚命令结果。
        let validation = self.validate();

        (result, validation)
    }

    /// 暴露 workspace 切换的薄封装。
    ///
    /// 实际状态修改仍由 CompositorState 完成。
    pub fn switch_workspace(&mut self, id: u32) {
        self.compositor.switch_workspace(id);
    }

    /// 按当前顺序复制会话数据，不过滤窗口、修正焦点或分配新 ID。
    /// 调用方在完成各自的退出清理后取快照，并自行决定如何写入。
    pub(crate) fn session_snapshot(&self) -> SessionState {
        SessionState {
            current_workspace: self.compositor.current_workspace,
            focus: self.compositor.focus.into(),
            workspaces: self
                .compositor
                .workspaces
                .iter()
                .map(workspace_to_session)
                .collect(),
            next_window_id: self.registry.next_id(),
        }
    }

    /// 将当前可恢复纯数据写入 pretty JSON。
    ///
    /// backend、output、renderer 和真实 surface 不包含在 SessionState 中。
    pub fn save_session(&self, path: &str) -> io::Result<()> {
        let session = self.session_snapshot();

        // serde_json 错误转换为 io::Error，使调用方使用统一 I/O 错误接口。
        let json = serde_json::to_string_pretty(&session)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;

        // 只有序列化成功后才覆盖目标文件。
        fs::write(path, json)?;
        println!("[Session] Saved session to {}", path);
        Ok(())
    }

    /// 从 JSON 文件恢复 workspace、focus、stack 和 WindowRegistry。
    ///
    /// 读取或反序列化失败时返回错误，调用方可以继续使用当前默认状态。
    /// 当前输出和运行位不参与恢复。
    pub fn load_session(&mut self, path: &str) -> io::Result<()> {
        // 先完整读取文件，避免部分内容直接修改运行中状态。
        let json = fs::read_to_string(path)?;

        // 只有 JSON 完整反序列化成功后才开始构建 workspace。
        let session: SessionState = serde_json::from_str(&json)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;

        // 每个 SessionWorkspace 都规范化回固定 `[Slot; 4]`。
        let workspaces = session
            .workspaces
            .iter()
            .map(workspace_from_session)
            .collect();

        // 替换可恢复 compositor 数据，并由内部 refresh_focus 修正一致性。
        self.compositor.replace_session_state(
            session.current_workspace,
            session.focus.into(),
            workspaces,
        );

        // session 已经成功读取并反序列化，workspace 也已经替换为 session 内容。
        // 此时 State::new() 默认创建的 mock metadata 不再可信，必须清空 registry，
        // 再根据恢复后的 workspace 引用重建窗口 metadata。
        self.registry.reset();

        // WindowRecord 当前不进入 session。
        // 因此恢复 session 后，需要根据 workspace 中实际引用的 WindowId 补齐 mock metadata。
        for workspace in &self.compositor.workspaces {
            for window in workspace.window_ids() {
                self.registry.ensure_mock(window);
            }
        }

        // next_id 同时尊重 session 保存的计数器，以及 ensure_mock
        // 根据最大窗口 ID 推导出的计数器。
        let next_id = session.next_window_id.max(self.registry.next_id());
        self.registry.set_next_id(next_id);

        println!("[Session] Loaded session from {}", path);
        Ok(())
    }

    /// Action 到集中状态修改的唯一语义分发入口。
    ///
    /// EventLoop、输入源和 KeybindingMap 都不直接修改 workspace/focus/output；
    /// 它们只能产生 Action，并由该 match 委托给对应状态方法。
    pub fn dispatch_action(&mut self, action: Action) {
        match action {
            // 下一个 workspace 的顺序与 wrap around 由 CompositorState 维护。
            Action::NextWorkspace => self.compositor.next_workspace(),
            // 上一个 workspace 的顺序与 wrap around 由 CompositorState 维护。
            Action::PrevWorkspace => self.compositor.prev_workspace(),
            // 指定 ID 的存在性检查由 switch_workspace 负责，失败时不修改状态。
            Action::SwitchWorkspace(id) => {
                self.compositor.switch_workspace(id);
            }
            // 窗口创建需要同时访问 registry 和 compositor，因此由根 State 协调。
            Action::SpawnWindow => {
                self.spawn_window();
            }
            // CompositorState 删除 Slot/Stack 引用，State 同步 registry metadata。
            Action::CloseFocusedWindow => {
                self.close_focused_window();
            }
            // 下一个 occupied slot 的查找和焦点刷新都封装在 CompositorState 中。
            Action::FocusNextSlot => self.compositor.focus_next_slot(),
            // 上一个 occupied slot 的查找同样由 CompositorState 维护。
            Action::FocusPrevSlot => self.compositor.focus_prev_slot(),
            // 指定 slot 的范围和窗口占用状态由 focus_slot 校验。
            Action::FocusSlot(slot) => self.compositor.focus_slot(slot),
            // stack active window 切换后由 CompositorState 同步 focus.window。
            Action::NextInStack => self.compositor.next_in_stack(),
            // 上一个 stack window 与下一个方向对称，并保留同一结果查询入口。
            Action::PrevInStack => self.compositor.prev_in_stack(),
            // 显式方向动作可供触摸、IPC 或未来手势输入直接复用。
            Action::CycleStack(direction) => {
                self.compositor.cycle_focused_stack(direction);
            }
            // Split 比例动作使用目标值语义，并由 workspace 统一钳制。
            Action::AdjustSplitRatio(ratio) => self.adjust_split_ratio(ratio),
            // Reset 复用同一状态入口，确保默认值和边界处理一致。
            Action::ResetSplitRatio => self.compositor.reset_split_ratio(),
            // 跨 slot 移动由 CompositorState 同时更新源 stack、目标 stack 与 focus。
            Action::MoveFocusedWindowToSlot(slot) => {
                self.compositor.move_focused_window_to_slot(slot);
            }
            // 循环布局只修改当前 workspace.layout，并保持 slot 内容不变。
            Action::CycleLayout => self.compositor.cycle_layout(),
            // 显式 Fullscreen 设置复用统一布局入口和焦点刷新流程。
            Action::SetLayoutFullscreen => {
                self.compositor.set_current_layout(LayoutMode::Fullscreen)
            }
            // 显式 Split 设置复用统一布局入口和焦点刷新流程。
            Action::SetLayoutSplit => self.compositor.set_current_layout(LayoutMode::Split),
            // 显式 Grid 设置复用统一布局入口和焦点刷新流程。
            Action::SetLayoutGrid => self.compositor.set_current_layout(LayoutMode::Grid),
            // 输出变化构造纯数据 OutputSize，再交给 OutputState 更新。
            Action::ResizeOutput { width, height } => {
                self.compositor.resize_output(OutputSize { width, height });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::{CompositorState, DetachWindowFromSurfaceError, SlotStackSummary, State};
    use crate::core::session::{
        SessionFocus, SessionLayoutMode, SessionSlot, SessionSlotContent, SessionState,
        SessionWorkspace,
    };
    use crate::core::{
        action::Action,
        command::{CommandResult, CoreCommand},
        layout::{OutputSize, WindowPlacement},
        render::RenderCommand,
        surface::SurfaceRole,
        validator::ValidationIssueKind,
        workspace::{LayoutMode, SlotContent, StackCycleDirection},
    };

    mod toplevel_admission {
        use super::*;
        use crate::core::{
            backend_event::{BackendEvent, BackendEventTranslator},
            focus::FocusState,
            window::WindowKind,
            workspace::WindowId,
        };

        const SIZE: OutputSize = OutputSize {
            width: 800,
            height: 600,
        };

        fn request() -> CoreCommand {
            BackendEventTranslator::translate(BackendEvent::ToplevelAdmissionRequested)
        }

        fn admit(state: &mut State, slot: Option<u8>) -> CommandResult {
            state.handle_command_with_toplevel_resolver(request(), || slot)
        }

        fn admitted(
            window: WindowId,
            natural_slot: Option<u8>,
            move_result: Option<bool>,
        ) -> CommandResult {
            CommandResult::ToplevelAdmitted {
                window,
                natural_slot,
                move_result,
            }
        }

        fn focus(workspace: u32, slot: u8, window: WindowId) -> FocusState {
            FocusState {
                workspace,
                slot,
                window: Some(window),
            }
        }

        #[test]
        fn only_a_live_request_with_a_free_id_resolves_once() {
            let mut state = State::new_empty(SIZE);
            assert_eq!(request(), CoreCommand::AdmitToplevel);
            let before = state.compositor.focus;
            assert_eq!(
                state.handle_command(request()),
                CommandResult::ToplevelAdmissionRequiresResolver
            );
            assert_eq!(state.registry.next_id(), 1);
            assert!(state.registry.records().is_empty());
            assert_eq!(state.compositor.focus, before);
            assert!(matches!(
                state.handle_command_with_toplevel_resolver(CoreCommand::DebugText, || panic!(
                    "ordinary command"
                )),
                CommandResult::Text(_)
            ));

            let last = WindowId::MAX - 1;
            state.registry.set_next_id(last);
            let mut calls = 0;
            let result = state.handle_command_with_toplevel_resolver(request(), || {
                calls += 1;
                None
            });
            assert_eq!(calls, 1);
            assert_eq!(result, admitted(last, Some(0), None));
            let records = state.registry.records().to_vec();
            let saved = state.compositor.focus;
            assert_eq!(
                state.handle_command(request()),
                CommandResult::ToplevelAdmissionRequiresResolver
            );
            assert_eq!(
                state.handle_command_with_toplevel_resolver(request(), || panic!("exhausted")),
                CommandResult::ToplevelIdExhausted
            );
            assert_eq!(state.registry.next_id(), WindowId::MAX);
            assert_eq!(state.registry.records(), records);
            assert_eq!(state.compositor.focus, saved);
            assert_eq!(state.compositor.workspaces[0].window_ids(), [last]);
        }

        #[test]
        fn natural_focus_differs_from_generic_registration_and_skips_dead_ids() {
            let mut state = State::new_empty(SIZE);
            state.spawn_window();
            state.spawn_window();
            assert_eq!(state.compositor.focus.window, Some(1));
            state.registry.ensure_mock(3);
            state.registry.mark_dead(3);
            state.registry.set_next_id(1);
            assert_eq!(admit(&mut state, Some(2)), admitted(4, Some(2), None));
            assert_eq!(state.compositor.focus, focus(0, 2, 4));
            assert_eq!(state.compositor.workspaces[0].window_ids(), [1, 2, 4]);
            let record = &state.registry.records()[3];
            assert!(record.alive && !state.registry.is_alive(3));
            assert_eq!(record.kind, WindowKind::Mock);
            assert_eq!(record.title, "Mock Window 4");
            assert_eq!(record.app_id.as_deref(), Some("sky-mirror.mock"));
            assert!(state.surfaces.records().is_empty());
        }

        #[test]
        fn full_source_collapses_before_appending_to_the_target_stack() {
            let mut state = State::new_empty(SIZE);
            for _ in 0..4 {
                admit(&mut state, None);
            }
            for (window, expected) in [(5, &[2, 5][..]), (6, &[2, 5, 6][..])] {
                assert_eq!(
                    admit(&mut state, Some(1)),
                    admitted(window, Some(0), Some(true))
                );
                let ws = &state.compositor.workspaces[0];
                assert!(matches!(ws.slots[0].content, SlotContent::Single(1)));
                let SlotContent::Stack(stack) = &ws.slots[1].content else {
                    panic!("expected target stack")
                };
                assert_eq!(stack.windows, expected);
                assert_eq!(stack.active, stack.windows.len() - 1);
                assert_eq!(state.compositor.focus, focus(0, 1, window));
            }
        }

        #[test]
        fn visible_layout_corrects_workspace_only_after_natural_focus() {
            let mut state = State::new_empty(SIZE);
            admit(&mut state, None);
            state.compositor.current_workspace = 1;
            admit(&mut state, None);
            assert_eq!(state.compositor.focus, focus(0, 0, 2));
            state.compositor.layout_with_visible_focus(SIZE, None);
            assert_eq!(state.compositor.focus, focus(1, 0, 2));
            // 移动成功走旧 refresh_focus，工作区不符时先回槽 0。
            state.compositor.focus.workspace = 0;
            assert_eq!(admit(&mut state, Some(3)), admitted(3, Some(1), Some(true)));
            assert_eq!(state.compositor.workspaces[1].slot_window(3), Some(3));
            assert_eq!(state.compositor.focus, focus(1, 0, 2));
            assert_eq!(state.compositor.workspaces[0].window_ids(), [1]);
        }

        #[test]
        fn a_failed_move_does_not_imply_rollback() {
            for (target, remains) in [(4, true), (3, false)] {
                let mut state = State::new_empty(SIZE);
                // 目标越界在移除前拒绝，目标 ID 缺失则已从源移除。
                state.compositor.workspaces[0].slots[3].id = 9;
                assert_eq!(
                    admit(&mut state, Some(target)),
                    admitted(1, Some(0), Some(false))
                );
                assert_eq!(
                    state.compositor.workspaces[0].slot_window(0),
                    remains.then_some(1)
                );
                assert!(state.registry.is_alive(1));
                assert_eq!(state.compositor.focus, focus(0, 0, 1));
            }
        }

        #[test]
        fn registration_survives_missing_workspace_or_unfindable_slot() {
            for workspace in [99, 0] {
                let mut state = State::new_empty(SIZE);
                state.compositor.current_workspace = workspace;
                state.compositor.workspaces[0].slots[0].id = 9;
                let before = state.compositor.focus;
                assert_eq!(admit(&mut state, Some(1)), admitted(1, None, Some(false)));
                assert!(state.registry.is_alive(1));
                assert_eq!(state.compositor.focus, before);
                assert_eq!(
                    state.compositor.workspaces[0].slot_window(9),
                    (workspace == 0).then_some(1)
                );
            }
        }
    }

    /// 启动只能打开运行位，不能给空入口分配模拟窗口或重置已有输出和焦点。
    #[test]
    fn start_preserves_default_and_empty_state() {
        let virtual_size = OutputSize {
            width: 1920,
            height: 1080,
        };
        let custom_size = OutputSize {
            width: 813,
            height: 619,
        };
        let mut prototype = State::new();
        let mut empty = State::new_empty(custom_size);

        let first = &prototype.compositor.workspaces[0];
        assert_eq!(first.window_ids(), [1, 2, 3]);
        assert_eq!(
            [0, 1, 2, 3].map(|slot| first.slot_window(slot)),
            [Some(1), Some(2), Some(3), None]
        );
        assert_eq!(prototype.registry.next_id(), 4);
        assert_eq!(prototype.compositor.focus.window, Some(1));
        assert!(empty.registry.records().is_empty());
        for workspace in &empty.compositor.workspaces {
            for slot in &workspace.slots {
                assert!(matches!(&slot.content, SlotContent::Empty));
            }
        }
        assert_eq!(empty.registry.next_id(), 1);
        assert_eq!(empty.compositor.focus.window, None);

        for (state, size) in [(&mut prototype, virtual_size), (&mut empty, custom_size)] {
            assert!(!state.compositor.running);
            assert_eq!(state.compositor.current_output_size(), size);
            assert_eq!(state.compositor.workspaces.len(), 3);
            let before = serde_json::to_value(state.session_snapshot()).unwrap();
            let records = state.registry.records().to_vec();

            state.compositor.start();

            assert!(state.compositor.running);
            assert_eq!(state.registry.records(), records.as_slice());
            assert_eq!(state.compositor.current_output_size(), size);
            assert_eq!(
                serde_json::to_value(state.session_snapshot()).unwrap(),
                before
            );
        }
    }

    /// 验证循环切换会更新焦点并在 State 上保留完整 outcome。
    #[test]
    fn stack_cycle_outcome_is_retained_on_state() {
        let mut state = State::new();
        state.compositor.assign_window_to_current_workspace(4);
        state.compositor.assign_window_to_current_workspace(5);

        // 第五个窗口进入 slot 0 stack 后成为当前焦点，Prev 应回到历史窗口 1。
        let outcome = state
            .cycle_focused_stack(StackCycleDirection::Prev)
            .expect("当前焦点 slot 的二元素 stack 必须可循环");
        assert_eq!(outcome.workspace_id, 0);
        assert_eq!(outcome.slot, 0);
        assert_eq!(outcome.from_window, 5);
        assert_eq!(outcome.to_window, 1);
        assert_eq!(outcome.new_index, 0);
        assert_eq!(outcome.stack_len, 2);
        assert_eq!(state.compositor.focus.window, Some(1));
        assert_eq!(state.last_stack_cycle(), Some(outcome));

        // 通过 Action 入口再次 Next，结果仍应替换为最新一次成功切换。
        state.dispatch_action(Action::CycleStack(StackCycleDirection::Next));
        assert_eq!(
            state.last_stack_cycle().map(|result| result.to_window),
            Some(5)
        );
    }

    /// 验证 Split 比例动作会钳制边界，并支持恢复默认值。
    #[test]
    fn split_ratio_actions_clamp_and_reset() {
        let mut state = State::new();

        state.dispatch_action(Action::AdjustSplitRatio(0.7));
        assert_eq!(
            state.compositor.current_workspace().unwrap().split_ratio,
            0.7
        );

        state.dispatch_action(Action::AdjustSplitRatio(0.9));
        assert_eq!(
            state.compositor.current_workspace().unwrap().split_ratio,
            0.75
        );

        state.dispatch_action(Action::AdjustSplitRatio(0.1));
        assert_eq!(
            state.compositor.current_workspace().unwrap().split_ratio,
            0.25
        );

        state.dispatch_action(Action::ResetSplitRatio);
        assert_eq!(
            state.compositor.current_workspace().unwrap().split_ratio,
            0.5
        );
    }

    /// 有效值相同的拖动不动原始位，绝对设置和重置仍须纠正原始存储。
    #[test]
    fn split_ratio_threshold_does_not_filter_absolute_writes() {
        let mut state = State::new();
        for (raw, target) in [
            (0.1_f32, 0.25_f32),
            (0.9, 0.75),
            (f32::from_bits(0x7fc0_1234), 0.5),
            (f32::INFINITY, 0.5),
            (f32::NEG_INFINITY, 0.5),
        ] {
            state.compositor.workspaces[0].split_ratio = raw;
            assert!(!state.apply_split_ratio(target, Some(0.125)));
            assert_eq!(
                state.compositor.workspaces[0].split_ratio.to_bits(),
                raw.to_bits()
            );
            state.adjust_split_ratio(target);
            assert_eq!(
                state.compositor.workspaces[0].split_ratio.to_bits(),
                target.to_bits()
            );
            state.compositor.workspaces[0].split_ratio = raw;
            state.dispatch_action(Action::AdjustSplitRatio(target));
            assert_eq!(
                state.compositor.workspaces[0].split_ratio.to_bits(),
                target.to_bits()
            );
        }
        state.compositor.workspaces[0].split_ratio = f32::NAN;
        state.reset_split_ratio();
        assert_eq!(state.compositor.workspaces[0].split_ratio, 0.5);
    }

    /// 自定义可精确表示的阈值验证等号。缺区仍按默认比例判同步，但不能写入别区。
    #[test]
    fn split_ratio_threshold_reports_sync_even_without_a_workspace() {
        let mut c = CompositorState::new();
        assert!(c.apply_split_ratio(0.375, Some(0.125)));
        assert_eq!(c.workspaces[0].split_ratio, 0.375);
        assert!(c.apply_split_ratio(0.5, Some(0.125)));
        assert!(c.apply_split_ratio(1.0, Some(0.125)));
        assert_eq!(c.workspaces[0].split_ratio, 0.75);
        c.current_workspace = 99;
        assert!(!c.apply_split_ratio(0.5625, Some(0.125)));
        assert!(c.apply_split_ratio(0.375, Some(0.125)));
        assert_eq!(c.current_workspace, 99);
        assert_eq!(
            c.workspaces
                .iter()
                .map(|w| w.split_ratio)
                .collect::<Vec<_>>(),
            [0.75, 0.5, 0.5]
        );
    }

    /// 应先规范化原值，再逐次加减。用手定边界和旧快捷键表达式核对每一步的位值。
    #[test]
    fn relative_split_ratio_normalizes_before_each_step() {
        let mut state = State::new();
        for (raw, delta, expected) in [
            (0.1, 0.05, 0.30_f32),
            (0.9, -0.05, 0.70),
            (0.25, -0.05, 0.25),
            (0.75, 0.05, 0.75),
            (f32::NAN, -0.05, 0.45),
            (f32::NEG_INFINITY, 0.05, 0.55),
            (f32::INFINITY, -0.05, 0.45),
        ] {
            state.compositor.workspaces[0].split_ratio = raw;
            assert_eq!(
                state.adjust_split_ratio_by(delta).to_bits(),
                expected.to_bits()
            );
            assert_eq!(
                state.compositor.workspaces[0].split_ratio.to_bits(),
                expected.to_bits()
            );
        }

        let mut expected = 0.523_f32;
        state.adjust_split_ratio(expected);
        for delta in [-0.05, -0.05, 0.05, 0.05, 0.05] {
            expected = if delta < 0.0 {
                (expected - 0.05).clamp(0.25, 0.75)
            } else {
                (expected + 0.05).clamp(0.25, 0.75)
            };
            assert_eq!(
                state.adjust_split_ratio_by(delta).to_bits(),
                expected.to_bits()
            );
        }
    }

    /// 稳定 ID 与下标无关。只改首个同 ID 工作区，非分屏也保留比例，缺区不写。
    #[test]
    fn relative_split_ratio_isolates_the_current_workspace() {
        let mut state = State::new();
        state.compositor.workspaces[1].id = 17;
        state.compositor.workspaces[2].id = 17;
        state.switch_workspace(17);
        let focus = state.compositor.focus;
        for layout in [LayoutMode::Fullscreen, LayoutMode::Grid, LayoutMode::Split] {
            state.compositor.workspaces[1].layout = layout;
            state.dispatch_action(Action::AdjustSplitRatio(0.5));
            assert_eq!(state.adjust_split_ratio_by(0.05), 0.55);
            assert_eq!(state.compositor.workspaces[1].split_ratio, 0.55);
            assert_eq!(state.compositor.workspaces[1].layout, layout);
            assert_eq!(state.compositor.focus, focus);
        }
        state.switch_workspace(0);
        assert_eq!(state.adjust_split_ratio_by(-0.05), 0.45);
        state.compositor.current_workspace = 99;
        assert_eq!(state.adjust_split_ratio_by(-0.05), 0.45);
        assert_eq!(state.adjust_split_ratio_by(0.05), 0.55);
        assert_eq!(state.compositor.current_workspace, 99);
        assert_eq!(
            state
                .compositor
                .workspaces
                .iter()
                .map(|w| (w.id, w.split_ratio))
                .collect::<Vec<_>>(),
            [(0, 0.45), (17, 0.55), (17, 0.5)]
        );
    }

    fn checked_paint_query(
        state: &State,
        output: OutputSize,
    ) -> (Vec<WindowPlacement>, Option<[SlotStackSummary; 4]>) {
        let result = state.layout_and_stack_summaries(output);
        assert_eq!(result.0, state.compositor.current_layout(output));
        assert_eq!(result.1, state.fixed_slot_stack_summaries());
        for slot in [0, 1, 2, 3, u8::MAX] {
            let expected = result.0.iter().find(|p| p.slot == slot).copied();
            assert_eq!(
                state.compositor.visible_slot_placement(slot, output),
                expected,
                "slot {slot}"
            );
        }
        result
    }

    /// 缺区与空区返回不同摘要，切区和改写原槽不影响已取得的结果。
    #[test]
    fn paint_query_owns_first_matching_workspace_results() {
        let mut state = State::new();
        let output = OutputSize {
            width: 17,
            height: 9,
        };
        state.compositor.current_workspace = 99;
        assert_eq!(checked_paint_query(&state, output), (Vec::new(), None));

        state.switch_workspace(1);
        let (layout, summaries) = checked_paint_query(&state, output);
        assert!(layout.is_empty());
        let empty = summaries.unwrap();
        assert_eq!(empty.map(|s| s.slot), [0, 1, 2, 3]);
        assert!(empty.iter().all(|s| s.total_windows == 0 && !s.is_focused));

        for (index, window) in [(1, 41), (2, 42)] {
            let workspace = &mut state.compositor.workspaces[index];
            workspace.id = 17;
            workspace.slots[0].content = SlotContent::Single(window);
        }
        state.switch_workspace(17);
        let (before, old) = checked_paint_query(&state, output);
        state.compositor.workspaces[1].slots[0].content = SlotContent::Single(43);
        let (after, new) = checked_paint_query(&state, output);
        assert_eq!(after[0].window, 43);
        assert_eq!(new.unwrap()[0].active_window, Some(43));
        state.switch_workspace(0);
        assert_eq!(checked_paint_query(&state, output).0[0].window, 1);
        assert_eq!((before[0].workspace, before[0].window), (17, 41));
        assert_eq!(old.unwrap()[0].active_window, Some(41));
    }

    /// 布局使用槽号，摘要还要求焦点窗口存在。全屏回退不能改写焦点。
    #[test]
    fn paint_query_keeps_fullscreen_slot_and_summary_focus_distinct() {
        let mut state = State::new();
        let output = OutputSize {
            width: 17,
            height: 9,
        };
        let ws = &mut state.compositor.workspaces[0];
        ws.layout = LayoutMode::Fullscreen;
        ws.slots.swap(0, 2);
        state.compositor.focus.slot = 0;
        state.compositor.focus.window = None;
        let (layout, summaries) = checked_paint_query(&state, output);
        assert_eq!(layout.len(), 1);
        assert_eq!((layout[0].slot, layout[0].window), (0, 1));
        let summaries = summaries.unwrap();
        assert_eq!(summaries.map(|s| s.slot), [2, 1, 0, 3]);
        assert!(summaries.iter().all(|s| !s.is_focused));

        assert_ne!(output, state.compositor.current_output_size());
        state.compositor.focus.slot = 1;
        let (focused, _) = checked_paint_query(&state, output);
        assert_eq!((focused[0].slot, focused[0].window), (1, 2));
        assert_eq!(state.compositor.focus.window, None);

        state.compositor.focus.slot = 3;
        let (fallback, _) = checked_paint_query(&state, output);
        assert_eq!((fallback[0].slot, fallback[0].window), (2, 3));
        assert_eq!(state.compositor.focus.slot, 3);
        assert_eq!(state.compositor.focus.window, None);
    }

    /// 隐藏栈仍按有效索引进入摘要。几何使用调用方尺寸，保留奇数余量与零宽。
    #[test]
    fn paint_query_preserves_hidden_stack_and_output_geometry() {
        use crate::core::workspace::Stack;

        let mut state = State::new();
        let output = OutputSize {
            width: 17,
            height: 9,
        };
        let ws = &mut state.compositor.workspaces[0];
        ws.layout = LayoutMode::Split;
        ws.slots[3].content = SlotContent::Stack(Stack {
            windows: vec![10, 11, 12],
            active: 7,
        });
        state.compositor.focus.slot = 3;
        state.compositor.focus.window = Some(11);
        let (split, summaries) = checked_paint_query(&state, output);
        assert_eq!(
            split
                .iter()
                .map(|p| (p.slot, p.rect.width))
                .collect::<Vec<_>>(),
            [(0, 8), (1, 9)]
        );
        assert_eq!(
            summaries.unwrap()[3],
            SlotStackSummary {
                slot: 3,
                active_index: 1,
                total_windows: 3,
                active_window: Some(11),
                is_focused: true,
            }
        );
        let (zero, _) = checked_paint_query(&state, OutputSize { width: 0, ..output });
        assert_eq!(zero.len(), 2);
        assert!(zero.iter().all(|p| p.rect.width == 0));

        state.compositor.workspaces[0].layout = LayoutMode::Grid;
        let (grid, visible) = checked_paint_query(&state, output);
        assert_eq!(visible, summaries);
        assert_eq!(grid.len(), 4);
        assert_eq!((grid[3].slot, grid[3].window), (3, 11));
        let rect = grid[3].rect;
        assert_eq!((rect.x, rect.y, rect.width, rect.height), (8, 4, 9, 5));

        let flip = state
            .cycle_focused_stack(StackCycleDirection::Next)
            .unwrap();
        assert_eq!((flip.slot, flip.from_window, flip.to_window), (3, 11, 12));
        let (after, _) = checked_paint_query(&state, output);
        assert_eq!((after[3].window, after[3].rect), (12, rect));
    }

    /// 验证 State 摘要会标记当前焦点 stack，并暴露 active window 与总数。
    #[test]
    fn state_slot_stack_summaries_mark_focused_stack() {
        let mut state = State::new();
        state.compositor.assign_window_to_current_workspace(4);
        state.compositor.assign_window_to_current_workspace(5);

        let summaries = state.slot_stack_summaries();
        assert_eq!(summaries.len(), 4);
        assert_eq!(summaries[0].active_index, 1);
        assert_eq!(summaries[0].total_windows, 2);
        assert_eq!(summaries[0].active_window, Some(5));
        assert!(summaries[0].is_focused);
        assert!(!summaries[1].is_focused);
    }

    /// 缺区没有摘要，空区保留四项。仅有焦点槽号时，不应把任一槽标成有焦点。
    #[test]
    fn fixed_slot_stack_summaries_distinguish_missing_and_empty_workspace() {
        let mut state = State::new();
        state.compositor.current_workspace = 99;
        assert_eq!(state.fixed_slot_stack_summaries(), None);
        assert!(state.slot_stack_summaries().is_empty());

        state.switch_workspace(1);
        let empty = state.fixed_slot_stack_summaries().unwrap();
        assert_eq!(empty.map(|s| s.slot), [0, 1, 2, 3]);
        for s in &empty {
            assert_eq!(
                (s.active_index, s.total_windows, s.active_window),
                (0, 0, None)
            );
            assert!(!s.is_focused);
        }
        assert_eq!(state.slot_stack_summaries(), empty);
    }

    /// 切区与连续翻卡应只影响新帧，Fullscreen 下未显示的栈也必须进入摘要。
    #[test]
    fn fixed_slot_stack_summaries_survive_switch_and_repeated_cycles() {
        use crate::core::workspace::Stack;

        let mut state = State::new();
        let workspace = &mut state.compositor.workspaces[1];
        workspace.id = 17;
        workspace.slots[0].content = SlotContent::Stack(Stack::new(10, 11));
        workspace.slots[3].content = SlotContent::Stack(Stack {
            windows: vec![30, 31, 32],
            active: 7,
        });
        state.switch_workspace(17);
        let before = state.fixed_slot_stack_summaries().unwrap();
        assert_eq!(before[3].active_index, 1);
        assert_eq!(before[3].active_window, Some(31));
        assert!(!before[3].is_focused);

        // 摘要只读现有焦点记录，不根据窗口内容补焦或校验窗口 ID。
        state.compositor.focus.set_window(None);
        assert!(!state.fixed_slot_stack_summaries().unwrap()[0].is_focused);
        state.compositor.focus.set_window(Some(99));
        assert_eq!(state.fixed_slot_stack_summaries().unwrap(), before);
        state.compositor.refresh_focus();

        for (index, window) in [(0, 10), (1, 11), (0, 10)] {
            state
                .cycle_focused_stack(StackCycleDirection::Next)
                .unwrap();
            let frame = state.fixed_slot_stack_summaries().unwrap();
            assert_eq!(frame[0].active_index, index);
            assert_eq!(frame[0].active_window, Some(window));
            assert!(frame[0].is_focused);
            assert_eq!(frame[3], before[3]);
            assert_eq!(state.slot_stack_summaries(), frame);
        }
        state.switch_workspace(2);
        assert_eq!(
            state.fixed_slot_stack_summaries().unwrap()[0].active_window,
            None
        );
        assert_eq!(before[0].active_window, Some(11));
    }

    /// 验证 Action 跨 slot 移动会更新源内容、目标 active 和焦点。
    #[test]
    fn move_focused_window_to_slot_updates_source_target_and_focus() {
        let mut state = State::new();

        // 初始焦点是 slot 0 的窗口 1，目标 slot 1 已有窗口 2。
        state.dispatch_action(Action::MoveFocusedWindowToSlot(1));

        assert!(matches!(
            state.compositor.current_workspace().unwrap().slots[0].content,
            SlotContent::Empty
        ));
        let SlotContent::Stack(target) =
            &state.compositor.current_workspace().unwrap().slots[1].content
        else {
            panic!("目标已有窗口时必须形成 Stack");
        };
        assert_eq!(target.windows, vec![2, 1]);
        assert_eq!(target.active, 1);
        assert_eq!(state.compositor.focus.slot, 1);
        assert_eq!(state.compositor.focus.window, Some(1));
    }

    /// 验证关闭焦点窗口后，CompositorState 会刷新到下一个已占用 slot。
    #[test]
    fn close_focused_window_refreshes_focus() {
        let mut compositor = CompositorState::new();
        compositor.assign_window_to_current_workspace(1);
        compositor.assign_window_to_current_workspace(2);

        // 初始焦点必须落在第一个窗口所在的 slot 0。
        assert_eq!(compositor.focus.slot, 0);
        assert_eq!(compositor.focus.window, Some(1));

        // 关闭当前焦点窗口必须成功。
        assert!(compositor.close_focused_window());

        // 被关闭窗口必须从原 slot 中移除。
        assert_eq!(
            compositor
                .current_workspace()
                .and_then(|workspace| workspace.slot_window(0)),
            None
        );

        // slot 0 变空后，焦点必须移动到下一个 occupied slot 1 的窗口 2。
        assert_eq!(compositor.focus.slot, 1);
        assert_eq!(compositor.focus.window, Some(2));
    }

    /// 验证通过 State 关闭焦点窗口时，会同步标记 registry metadata 为 dead。
    #[test]
    fn close_focused_window_marks_registry_record_dead() {
        let mut state = State::new();
        let focused = state
            .compositor
            .focus
            .window
            .expect("默认状态必须包含焦点窗口");

        // 默认创建的焦点窗口必须先处于存活状态。
        assert!(state.registry.is_alive(focused));

        // 关闭必须通过 State 协调 Workspace 和 WindowRegistry 两侧状态。
        assert!(state.close_focused_window());

        // workspace 删除成功后，同一 WindowId 的 metadata 必须标记为 dead。
        assert!(!state.registry.is_alive(focused));
    }

    /// 验证关闭非焦点窗口不会错误改变当前焦点。
    #[test]
    fn close_non_focused_window_preserves_focus() {
        let mut state = State::new();
        let focus_before = state.compositor.focus;
        let non_focused = state
            .compositor
            .current_workspace()
            .and_then(|workspace| workspace.slot_window(1))
            .expect("默认 slot 1 必须包含非焦点窗口");

        let result = state.close_window(non_focused);

        assert!(result.removed_from_workspace);
        assert!(result.marked_dead);

        // 非焦点 slot 的生命周期变化不能让当前有效焦点漂移到其他窗口。
        assert_eq!(state.compositor.focus, focus_before);
        assert!(!state.registry.is_alive(non_focused));
    }

    /// 验证关闭焦点窗口后 Fullscreen 不会继续绘制 dead window。
    #[test]
    fn close_window_removes_dead_window_from_fullscreen_render_frame() {
        let mut state = State::new();
        let closed = state
            .compositor
            .focus
            .window
            .expect("默认状态必须包含焦点窗口");

        let result = state.close_window(closed);
        let frame = state.current_render_frame_for_current_output();

        assert!(result.removed_from_workspace);
        assert!(result.marked_dead);
        assert!(!state.registry.is_alive(closed));

        // focus 必须重新解析到合法 slot/window，不能继续指向已经销毁的 WindowId。
        assert!(state.compositor.focus.slot < 4);
        assert_ne!(state.compositor.focus.window, Some(closed));

        // Fullscreen 只能从 workspace 可见引用生成命令，因此 dead window 不得残留。
        assert!(frame.commands.iter().all(|command| {
            let RenderCommand::DrawWindow { window, .. } = command;
            *window != closed
        }));
        assert!(state.validate().is_valid());
    }

    /// 验证 toplevel detach 会清理 WindowId，同时保持 SurfaceId 存活。
    #[test]
    fn detach_toplevel_keeps_surface_alive_and_cleans_window_state() {
        let mut state = State::new();
        let surface = state.register_surface(SurfaceRole::XdgToplevel);
        let mapped = state.register_window_for_surface(
            surface,
            "Detached".to_string(),
            Some("sky-mirror.detach".to_string()),
            crate::core::window::WindowKind::WaylandPlaceholder,
        );
        assert!(mapped.bound);

        state.compositor.focus.set_slot(3);
        state.compositor.refresh_focus();
        assert_eq!(state.compositor.focus.window, Some(mapped.window));

        let result = state
            .detach_window_from_surface(surface, mapped.window)
            .expect("精确 surface/window pair 必须能够 detach");

        assert!(result.removed_from_workspace);
        assert!(result.marked_window_dead);
        assert!(state.surfaces.is_alive(surface));
        assert_eq!(state.surfaces.window_for_surface(surface), None);
        assert!(!state.registry.is_alive(mapped.window));
        assert!(
            state
                .compositor
                .workspaces
                .iter()
                .all(|workspace| { !workspace.window_ids().contains(&mapped.window) })
        );
        assert_ne!(state.compositor.focus.window, Some(mapped.window));
        assert!(state.validate().is_clean());
    }

    /// 验证 mismatched surface/window pair 会在任何 mutation 前结构化拒绝。
    #[test]
    fn detach_toplevel_rejects_mismatched_surface_window() {
        let mut state = State::new();
        let first_surface = state.register_surface(SurfaceRole::XdgToplevel);
        let first = state.register_window_for_surface(
            first_surface,
            "first".to_string(),
            None,
            crate::core::window::WindowKind::WaylandPlaceholder,
        );
        let second_surface = state.register_surface(SurfaceRole::XdgToplevel);
        let second = state.register_window_for_surface(
            second_surface,
            "second".to_string(),
            None,
            crate::core::window::WindowKind::WaylandPlaceholder,
        );

        let error = state
            .detach_window_from_surface(first_surface, second.window)
            .expect_err("不匹配 pair 必须被拒绝");

        assert_eq!(
            error,
            DetachWindowFromSurfaceError::SurfaceWindowMismatch {
                surface: first_surface,
                requested_window: second.window,
                bound_window: Some(first.window),
            }
        );
        assert_eq!(
            state.surfaces.window_for_surface(first_surface),
            Some(first.window)
        );
        assert!(state.registry.is_alive(first.window));
        assert!(state.registry.is_alive(second.window));
        assert!(state.validate().is_clean());
    }

    /// 验证共享 WindowId 的其他 surface 不会被遗留为 dead-window 引用。
    #[test]
    fn detach_toplevel_rejects_window_bound_to_another_surface() {
        let mut state = State::new();
        let surface = state.register_surface(SurfaceRole::XdgToplevel);
        let mapped = state.register_window_for_surface(
            surface,
            "shared".to_string(),
            None,
            crate::core::window::WindowKind::WaylandPlaceholder,
        );
        let other_surface = state.register_surface(SurfaceRole::XdgPopup);
        assert!(state.bind_surface_to_window(other_surface, mapped.window));

        let error = state
            .detach_window_from_surface(surface, mapped.window)
            .expect_err("共享 window link 必须在 mutation 前被拒绝");

        assert_eq!(
            error,
            DetachWindowFromSurfaceError::WindowBoundToOtherSurface {
                window: mapped.window,
                other_surface,
            }
        );
        assert_eq!(
            state.surfaces.window_for_surface(surface),
            Some(mapped.window)
        );
        assert_eq!(
            state.surfaces.window_for_surface(other_surface),
            Some(mapped.window)
        );
        assert!(state.registry.is_alive(mapped.window));
        assert!(state.validate().is_clean());
    }

    /// 验证 unknown surface/window 与 duplicate detach 都安全返回结构化错误。
    #[test]
    fn detach_toplevel_rejects_unknown_and_duplicate_requests() {
        let mut state = State::new();
        let known_window = state.compositor.focus.window.expect("默认窗口必须存在");
        assert_eq!(
            state.detach_window_from_surface(999, known_window),
            Err(DetachWindowFromSurfaceError::UnknownSurface { surface: 999 })
        );

        let surface = state.register_surface(SurfaceRole::XdgToplevel);
        assert_eq!(
            state.detach_window_from_surface(surface, 999),
            Err(DetachWindowFromSurfaceError::UnknownWindow { window: 999 })
        );

        let mapped = state.register_window_for_surface(
            surface,
            "duplicate".to_string(),
            None,
            crate::core::window::WindowKind::WaylandPlaceholder,
        );
        state
            .detach_window_from_surface(surface, mapped.window)
            .expect("首次 detach 必须成功");
        assert_eq!(
            state.detach_window_from_surface(surface, mapped.window),
            Err(DetachWindowFromSurfaceError::WindowNotAlive {
                window: mapped.window,
            })
        );
        assert!(state.surfaces.is_alive(surface));
        assert!(state.validate().is_clean());
    }

    /// 验证旧 CloseWindow 仍保持 terminal window+surface 级联语义。
    #[test]
    fn close_window_still_marks_bound_surface_dead() {
        let mut state = State::new();
        let surface = state.register_surface(SurfaceRole::XdgToplevel);
        let mapped = state.register_window_for_surface(
            surface,
            "terminal".to_string(),
            None,
            crate::core::window::WindowKind::WaylandPlaceholder,
        );

        let result = state.close_window(mapped.window);

        assert_eq!(result.dead_surfaces, 1);
        assert!(!state.surfaces.is_alive(surface));
        assert!(!state.registry.is_alive(mapped.window));
        assert!(state.validate().is_clean());
    }

    /// 验证命令边界可以同时返回执行结果和命令后的结构化 validation report。
    #[test]
    fn handle_command_with_validation_reports_post_command_state() {
        let mut state = State::new();
        let window = state
            .compositor
            .focus
            .window
            .expect("默认状态必须包含焦点窗口");

        let (result, validation) =
            state.handle_command_with_validation(CoreCommand::CloseWindow(window));

        let CommandResult::WindowClosed {
            window: closed,
            removed_from_workspace,
            marked_dead,
            ..
        } = result
        else {
            panic!("CloseWindow 必须保留原有 WindowClosed 结果");
        };

        // validation 必须在命令完成后生成，因此已经关闭的窗口不能残留在 live path。
        assert_eq!(closed, window);
        assert!(removed_from_workspace);
        assert!(marked_dead);
        assert!(validation.is_clean());
        assert_eq!(validation, state.validate());
    }

    /// 验证 command validation 只观察错误，不会自动修复损坏状态。
    #[test]
    fn handle_command_with_validation_does_not_repair_invalid_state() {
        let mut state = State::new();
        let surface = state.register_surface(SurfaceRole::XdgToplevel);
        assert!(state.surfaces.bind_window(surface, 999));

        let before = state
            .surfaces
            .get(surface)
            .expect("损坏 surface 记录必须存在")
            .clone();

        let (_, validation) = state.handle_command_with_validation(CoreCommand::Validate);

        // 结构化报告必须暴露错误，而不是只依赖 Validate 命令返回的文本。
        assert!(
            validation
                .issues
                .iter()
                .any(|issue| { issue.kind == ValidationIssueKind::SurfaceReferencesMissingWindow })
        );

        // validation 是只读观测；非法绑定必须保持原样，交给明确的状态命令处理。
        assert_eq!(
            state
                .surfaces
                .get(surface)
                .expect("validation 后记录必须继续存在"),
            &before
        );
    }

    /// 快照只投影保存字段，不能按恢复策略过滤窗口、修焦或推进编号。
    #[test]
    fn session_snapshot_is_owned_and_preserves_unfiltered_state() {
        use crate::core::{
            focus::FocusState,
            workspace::{Stack, Workspace},
        };

        let mut state = State::new();
        assert!(state.registry.mark_dead(2));
        state.registry.set_next_id(1_u64 << 63);
        let records = state.registry.records().to_vec();
        let focus = FocusState {
            workspace: 41,
            slot: 7,
            window: Some(99),
        };
        let mut first = Workspace::new(9);
        first.layout = LayoutMode::Grid;
        first.split_ratio = f32::NAN;
        first.slots[1].content = SlotContent::Single(2);
        first.slots[3].content = SlotContent::Stack(Stack {
            windows: vec![8, 1, 8],
            active: 17,
        });
        let mut second = Workspace::new(3);
        second.split_ratio = 2.0;
        state.compositor.workspaces = vec![first, second];
        state.compositor.current_workspace = 3;
        state.compositor.focus = focus;

        let snapshot = state.session_snapshot();
        assert_eq!(state.registry.next_id(), 1_u64 << 63);
        assert_eq!(state.registry.records(), records);
        assert_eq!(state.compositor.focus, focus);
        assert_eq!(state.compositor.current_workspace, 3);
        assert!(state.compositor.workspaces[0].split_ratio.is_nan());
        assert_eq!(state.compositor.workspaces[1].split_ratio, 2.0);

        // 丢掉原工作区和注册表后，快照仍须拥有完整栈、原始 active 和取号进度。
        state.compositor.workspaces.clear();
        state.compositor.focus = FocusState::new();
        state.registry.reset();
        assert_eq!(snapshot.current_workspace, 3);
        assert_eq!(
            (
                snapshot.focus.workspace,
                snapshot.focus.slot,
                snapshot.focus.window
            ),
            (41, 7, Some(99))
        );
        assert_eq!(snapshot.next_window_id, 1_u64 << 63);
        assert_eq!(snapshot.workspaces.len(), 2);
        let a = &snapshot.workspaces[0];
        let b = &snapshot.workspaces[1];
        assert_eq!((a.id, b.id), (9, 3));
        assert_eq!((a.split_ratio, b.split_ratio), (0.5, 0.75));
        assert!(matches!(a.layout, SessionLayoutMode::Grid));
        assert_eq!(a.slots.len(), 4);
        assert!(matches!(a.slots[0].content, SessionSlotContent::Empty));
        assert!(matches!(a.slots[1].content, SessionSlotContent::Single(2)));
        assert!(
            matches!(&a.slots[3].content, SessionSlotContent::Stack { windows, active: 17 } if windows == &[8, 1, 8])
        );
    }

    /// 验证成功加载 session 后会重建 registry，不保留默认 mock metadata。
    #[test]
    fn load_session_rebuilds_registry_without_default_mock_residue() {
        // 使用进程 ID 构造测试专用临时路径，避免访问真实 session 文件。
        let path = std::env::temp_dir().join(format!(
            "sky_mirror_test_session_registry_reset_{}.json",
            std::process::id()
        ));
        let session = SessionState {
            current_workspace: 0,
            focus: SessionFocus {
                workspace: 0,
                slot: 0,
                window: Some(42),
            },
            workspaces: vec![SessionWorkspace {
                id: 0,
                layout: SessionLayoutMode::Fullscreen,
                split_ratio: 0.5,
                slots: vec![SessionSlot {
                    id: 0,
                    content: SessionSlotContent::Single(42),
                }],
            }],
            next_window_id: 2,
        };
        let json = serde_json::to_string_pretty(&session).expect("测试 session 必须能够序列化");
        fs::write(&path, json).expect("测试 session 文件必须能够写入");

        let mut state = State::new();

        // 已启动的输出和运行位不属于会话，恢复不能将它们重置为构造默认值。
        let size = OutputSize {
            width: 1024,
            height: 768,
        };
        state.compositor.resize_output(size);
        state.compositor.start();

        // State::new 创建的默认窗口 1 必须先存在，才能验证加载后确实被清理。
        assert!(state.registry.get(1).is_some());

        let load_result = state.load_session(path.to_str().expect("临时路径必须是有效 UTF-8"));

        // load_session 完成文件读取后立即清理测试文件，不污染真实运行环境。
        fs::remove_file(&path).expect("测试 session 文件必须能够删除");
        load_result.expect("测试 session 必须能够成功加载");
        assert!(state.compositor.running);
        assert_eq!(state.compositor.current_output_size(), size);

        // registry 重建后不得残留 State::new 创建的默认窗口 metadata。
        assert!(state.registry.get(1).is_none());

        let restored = state
            .registry
            .get(42)
            .expect("session workspace 引用必须补齐 metadata");

        // 恢复窗口必须使用 ensure_mock 生成的明确标题。
        assert_eq!(restored.title, "Restored Window 42");

        // next_id 必须高于恢复窗口 ID，避免后续创建发生冲突。
        assert!(state.registry.next_id() >= 43);
    }

    /// 验证 State 生成的渲染帧包含 WindowRegistry metadata。
    #[test]
    fn state_render_frame_contains_window_metadata() {
        let state = State::new();

        let frame = state.current_render_frame_for_current_output();
        let first = frame
            .commands
            .first()
            .expect("默认状态必须生成至少一条绘制命令");
        let RenderCommand::DrawWindow { metadata, .. } = first;
        let metadata = metadata.as_ref().expect("State 必须附加窗口 metadata");

        // 默认窗口标题必须来自 WindowRegistry 创建的 mock 记录。
        assert!(metadata.title.starts_with("Mock Window "));

        // 默认 mock 窗口在初始状态下必须处于存活状态。
        assert!(metadata.alive);
    }

    /// 验证 Fullscreen 渲染链路显示当前 focused slot，而不是固定显示 slot 0。
    #[test]
    fn fullscreen_render_frame_uses_focused_slot() {
        let mut compositor = CompositorState::new();
        compositor.assign_window_to_current_workspace(1);
        compositor.assign_window_to_current_workspace(2);
        compositor.set_current_layout(LayoutMode::Fullscreen);
        compositor.focus_slot(1);

        let frame = compositor.current_render_frame(OutputSize {
            width: 1920,
            height: 1080,
        });

        // Fullscreen 渲染帧只能包含当前 focused slot 的一个窗口。
        assert_eq!(frame.commands.len(), 1);
        let RenderCommand::DrawWindow {
            window,
            focused,
            rect,
            ..
        } = &frame.commands[0];

        // focused slot 1 对应窗口 2；该窗口必须既可见又保持 focused 标记。
        assert_eq!(*window, 2);
        assert!(*focused);
        assert_eq!(
            *rect,
            crate::core::layout::Rect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            }
        );
    }
}
