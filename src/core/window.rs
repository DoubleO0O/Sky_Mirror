//! 逻辑窗口注册表与轻量元数据。
//!
//! `WindowRegistry` 独立于 `CompositorState`，因为窗口 ID 与 metadata 的生命周期
//! 不属于 workspace、focus 或 output 状态。Registry 只负责创建、查询和标记窗口，
//! 不直接修改 Workspace；跨模块状态同步仍由全局 `State` 协调。
//!
//! 当前 metadata 不写入 session JSON。session 继续只保存窗口 ID 和布局结构，
//! 恢复后由 workspace 中的窗口引用补齐 mock 记录，避免改变既有持久化格式。

use crate::core::workspace::WindowId;

/// 窗口来源类型。
///
/// 真实应用、模拟窗口和纯数据协议占位各有独立的生命周期。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowKind {
    /// 当前 MVP 中由 State::spawn_window 创建的测试窗口。
    Mock,

    /// 纯数据 surface 绑定路径使用的占位类型。
    WaylandPlaceholder,

    /// 活动应用角色。取得 ID 不代表已经有可显示的图像。
    Application,
}

/// 应用自报的单行文本，仅供界面显示，不能用作身份、权限或启动命令。
/// 标题可能包含文档名和网址，事件与命令的调试输出不展开原文。
#[derive(Clone, PartialEq, Eq)]
pub struct ApplicationLabels {
    pub(super) title: String,
    pub(super) app_id: Option<String>,
}

impl std::fmt::Debug for ApplicationLabels {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ApplicationLabels(..)")
    }
}

impl ApplicationLabels {
    /// 按 Unicode 标量限制长度，去掉控制字符、换行分隔符与双向覆盖指令。
    pub fn new(title: Option<&str>, app_id: Option<&str>) -> Self {
        fn single_line(text: &str) -> String {
            text.chars()
                .filter(|&c| !c.is_control() && !matches!(
                    c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
                ))
                .take(256)
                .collect::<String>()
                .trim()
                .to_owned()
        }
        Self {
            title: title.map(single_line).unwrap_or_default(),
            app_id: app_id.map(single_line).filter(|s| !s.is_empty()),
        }
    }
}

/// 一个逻辑窗口的元数据记录。
///
/// WindowRecord 当前不保存真实 surface，只保存 compositor 需要追踪的最小窗口信息。
/// 这样后续把 WindowId 绑定到 Smithay surface 时，不需要重写 workspace、layout 或 focus。
#[derive(Clone, PartialEq, Eq)]
pub struct WindowRecord {
    /// 稳定逻辑窗口 ID。
    pub id: WindowId,

    /// 窗口标题。
    ///
    /// 应用可独立于图像提交更新标题，空字符串表示暂无标题。
    pub title: String,

    /// 应用 ID。
    ///
    /// 仅用于显示，不作为资源归属依据。
    pub app_id: Option<String>,

    /// 窗口来源类型。
    pub kind: WindowKind,

    /// 窗口是否仍然存活。
    ///
    /// 关闭窗口时先标记为 false，workspace 则负责移除可见引用。
    pub alive: bool,
}

impl WindowRecord {
    /// 调试快照和模拟渲染命令可能写入终端，不复制真实应用的显示文本。
    pub(super) fn diagnostic_labels(&self) -> (String, Option<String>) {
        if self.kind == WindowKind::Application {
            (String::new(), None)
        } else {
            (self.title.clone(), self.app_id.clone())
        }
    }
}

impl std::fmt::Debug for WindowRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut debug = f.debug_struct("WindowRecord");
        debug.field("id", &self.id);
        if self.kind != WindowKind::Application {
            debug
                .field("title", &self.title)
                .field("app_id", &self.app_id);
        }
        debug
            .field("kind", &self.kind)
            .field("alive", &self.alive)
            .finish()
    }
}

/// 全局窗口注册表。
///
/// Registry 是 WindowId 的唯一分配者，同时保存每个窗口的轻量元数据。
/// 它不直接修改 Workspace、FocusState 或 RenderFrame；这些状态仍由
/// State 和 CompositorState 维护。
#[derive(Debug, Clone)]
pub struct WindowRegistry {
    /// 下一次创建窗口时应分配的稳定 ID。
    next_id: WindowId,

    /// 所有已注册窗口的轻量元数据。
    ///
    /// 已关闭窗口仍保留记录，并通过 `alive = false` 表达生命周期状态。
    windows: Vec<WindowRecord>,
}

impl WindowRegistry {
    /// 创建空注册表，并从窗口 ID 1 开始分配。
    pub fn new() -> Self {
        Self {
            next_id: 1,
            windows: Vec::new(),
        }
    }

    /// 清空当前 registry，并恢复为初始状态。
    ///
    /// 该方法用于 session load 成功后的 registry 重建。
    /// 因为 `State::new()` 会先创建默认 mock 窗口，如果随后加载 session 成功，
    /// 这些默认窗口 metadata 已经不再对应当前 workspace，必须清空后根据 session 内容重建。
    pub fn reset(&mut self) {
        // ID 分配器与 metadata 必须同时重置，避免旧窗口记录或计数器泄漏到恢复状态。
        self.next_id = 1;
        self.windows.clear();
    }

    /// 以无溢出、不重复的方式分配下一个可用 WindowId；耗尽时返回 None。
    fn allocate_next_id(&mut self) -> Option<WindowId> {
        let mut candidate = self.next_id.max(1);
        while self.windows.iter().any(|record| record.id == candidate) {
            candidate = candidate.checked_add(1)?;
        }
        let next = candidate.checked_add(1)?;
        self.next_id = next;
        Some(candidate)
    }

    /// 尝试创建一个带默认 metadata 的 mock 窗口；若 ID 空间耗尽则返回 None，不发生溢出 panic。
    pub fn try_create_mock(&mut self) -> Option<WindowId> {
        let id = self.allocate_next_id()?;

        // mock metadata 只存在于运行时 registry，不改变 session JSON。
        self.windows.push(WindowRecord {
            id,
            title: format!("Mock Window {}", id),
            app_id: Some("sky-mirror.mock".to_string()),
            kind: WindowKind::Mock,
            alive: true,
        });

        println!("[WindowRegistry] Created mock window {}", id);
        Some(id)
    }

    /// 创建一个带默认 metadata 的 mock 窗口。
    ///
    /// 该方法是当前 `State::spawn_window()` 使用的唯一创建入口。
    pub fn create_mock(&mut self) -> WindowId {
        self.try_create_mock()
            .expect("WindowRegistry WindowId space exhausted")
    }

    /// 尝试使用调用方提供的 metadata 创建逻辑窗口；若 ID 空间耗尽则返回 None，不发生溢出 panic。
    pub fn try_create_with_metadata(
        &mut self,
        title: impl Into<String>,
        app_id: Option<String>,
        kind: WindowKind,
    ) -> Option<WindowId> {
        // WindowRegistry 始终是 WindowId 的唯一分配者。
        let id = self.allocate_next_id()?;

        self.windows.push(WindowRecord {
            id,
            title: title.into(),
            app_id,
            kind,
            alive: true,
        });

        println!("[WindowRegistry] Created window {}", id);
        Some(id)
    }

    /// 使用调用方提供的 metadata 创建逻辑窗口。
    ///
    /// 该入口为未来 Wayland surface 接入保留，但仍只建立逻辑记录，
    /// 不会把窗口分配到 workspace。
    pub fn create_with_metadata(
        &mut self,
        title: impl Into<String>,
        app_id: Option<String>,
        kind: WindowKind,
    ) -> WindowId {
        self.try_create_with_metadata(title, app_id, kind)
            .expect("WindowRegistry WindowId space exhausted")
    }

    /// 确保恢复出来的窗口 ID 具有一条 mock metadata 记录。
    ///
    /// 已存在的记录不会重复插入，也不会把 dead 窗口强制复活。
    /// 无记录时创建恢复占位 metadata，并把 next_id 推进到该 ID 之后。
    pub fn ensure_mock(&mut self, id: WindowId) {
        // 无论记录是否已存在，后续新窗口 ID 都不能与恢复 ID 冲突。
        self.next_id = self.next_id.max(id.saturating_add(1));

        // 已存在的 metadata 保持原样，包括 alive=false 的生命周期状态。
        if self.windows.iter().any(|record| record.id == id) {
            return;
        }

        // session 不保存 metadata，因此为恢复引用创建可识别的 mock 占位记录。
        self.windows.push(WindowRecord {
            id,
            title: format!("Restored Window {}", id),
            app_id: Some("sky-mirror.restored".to_string()),
            kind: WindowKind::Mock,
            alive: true,
        });
    }

    /// 只读获取指定窗口的 metadata。
    pub fn get(&self, id: WindowId) -> Option<&WindowRecord> {
        self.windows.iter().find(|record| record.id == id)
    }

    /// 可变获取指定窗口的 metadata。
    ///
    /// Registry 只提供记录访问，不会根据 metadata 反向修改 workspace。
    pub fn get_mut(&mut self, id: WindowId) -> Option<&mut WindowRecord> {
        self.windows.iter_mut().find(|record| record.id == id)
    }

    /// 返回所有窗口 metadata 的只读切片。
    ///
    /// 该方法用于 Inspector 生成调试快照，不允许调用方修改 registry。
    pub fn records(&self) -> &[WindowRecord] {
        &self.windows
    }

    /// 将指定窗口标记为不再存活。
    ///
    /// 保留 ID 和来源供生命周期诊断，释放真实应用的私有文本。可见引用由 Workspace 删除。
    pub fn mark_dead(&mut self, id: WindowId) -> bool {
        let Some(record) = self.get_mut(id) else {
            return false;
        };

        // 生命周期状态只在 registry 中修改，不直接操作 slot 或 focus。
        record.alive = false;
        if record.kind == WindowKind::Application {
            record.title = String::new();
            record.app_id = None;
        }
        println!("[WindowRegistry] Marked window {} dead", id);
        true
    }

    /// 判断指定窗口是否存在且仍然存活。
    pub fn is_alive(&self, id: WindowId) -> bool {
        self.get(id).is_some_and(|record| record.alive)
    }

    /// 返回下一次将分配的 WindowId，用于 session 保存。
    pub fn next_id(&self) -> WindowId {
        self.next_id
    }

    /// 恢复下一次分配的 WindowId。
    ///
    /// 至少规范化为 1，避免无效 session 将注册表退回保留值 0。
    pub fn set_next_id(&mut self, next_id: WindowId) {
        self.next_id = next_id.max(1);
    }
}

#[cfg(test)]
mod tests {
    use super::{WindowKind, WindowRegistry};

    /// 验证 create_mock 会分配 ID 并注册完整的存活 metadata。
    #[test]
    fn create_mock_registers_alive_window_record() {
        let mut registry = WindowRegistry::new();

        let id = registry.create_mock();

        // 首个逻辑窗口必须使用约定的起始 ID 1。
        assert_eq!(id, 1);

        // 创建后 next_id 必须推进到 2，避免下一次分配重复。
        assert_eq!(registry.next_id(), 2);

        let record = registry.get(id).expect("新建窗口必须存在 metadata");

        // mock 窗口标题必须包含其稳定 ID。
        assert_eq!(record.title, "Mock Window 1");

        // mock app_id 必须使用当前 MVP 的固定标识。
        assert_eq!(record.app_id.as_deref(), Some("sky-mirror.mock"));

        // 默认创建来源必须标记为 Mock。
        assert_eq!(record.kind, WindowKind::Mock);

        // 新建窗口必须处于存活状态。
        assert!(record.alive);
        assert!(registry.is_alive(id));
    }

    /// 验证 mark_dead 只更新已有窗口的 alive 状态。
    #[test]
    fn mark_dead_updates_alive_flag() {
        let mut registry = WindowRegistry::new();
        let id = registry.create_mock();

        // 已注册窗口必须能够成功标记为 dead。
        assert!(registry.mark_dead(id));

        // dead 窗口不得继续被 is_alive 视为存活。
        assert!(!registry.is_alive(id));

        // 不存在的窗口不能产生虚假成功结果。
        assert!(!registry.mark_dead(999));
    }

    /// 验证 ensure_mock 会补齐恢复 metadata，并推进 next_id。
    #[test]
    fn ensure_mock_creates_restored_record_and_advances_next_id() {
        let mut registry = WindowRegistry::new();

        registry.ensure_mock(42);

        let record = registry.get(42).expect("恢复窗口必须补齐 metadata");

        // 恢复记录使用可区分于新建窗口的标题。
        assert_eq!(record.title, "Restored Window 42");

        // 补齐的恢复窗口默认视为存活。
        assert!(record.alive);

        // 后续新窗口 ID 必须位于恢复窗口 42 之后。
        assert!(registry.next_id() >= 43);
    }

    /// 验证 ID 空间触顶时 checked 分配入口返回 None 而不发生溢出 panic。
    #[test]
    fn try_create_returns_none_at_window_id_max_without_panic() {
        let mut registry = WindowRegistry::new();
        registry.set_next_id(super::WindowId::MAX);

        assert_eq!(registry.try_create_mock(), None);
        assert_eq!(
            registry.try_create_with_metadata("Overflow", None, WindowKind::WaylandPlaceholder),
            None
        );
        assert!(registry.records().is_empty());
        assert_eq!(registry.next_id(), super::WindowId::MAX);
    }

    /// 验证分配器在遇到已注册 ID 时会跳过并保持唯一性。
    #[test]
    fn try_create_skips_existing_ids_and_maintains_uniqueness() {
        let mut registry = WindowRegistry::new();
        registry.ensure_mock(10);
        registry.set_next_id(10);

        let first = registry
            .try_create_mock()
            .expect("must skip 10 and allocate 11");
        let second = registry
            .try_create_with_metadata("Second", None, WindowKind::WaylandPlaceholder)
            .expect("must allocate 12");

        assert_eq!(first, 11);
        assert_eq!(second, 12);
        assert_eq!(registry.next_id(), 13);
    }
}
