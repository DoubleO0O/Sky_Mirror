//! 启动时只恢复能与本次运行中的窗口对应的布局，不创建窗口或平台资源。

use std::collections::HashSet;

use crate::core::{
    focus::FocusState,
    session::{SessionState, workspace_from_session},
    state::State,
    workspace::{SlotContent, WindowId},
};

/// 供启动日志使用。工作区和焦点由 State 持有，调用方不再提交中间状态。
pub(crate) struct RestoredSession {
    pub(crate) current_workspace: u32,
    pub(crate) kept_windows: usize,
    pub(crate) dropped_windows: usize,
}

impl State {
    /// 仅用于启动初始化。同步查询本次运行的窗口，不把历史 ID 当作注册凭据。
    /// 没有工作区时不修改任何状态。与加载模拟会话不同，这里不重建注册表。
    pub(crate) fn restore_live_session(
        &mut self,
        session: &SessionState,
        is_live: impl Fn(WindowId) -> bool,
    ) -> Option<RestoredSession> {
        let mut seen_workspaces = HashSet::new();
        let mut seen_windows = HashSet::new();
        let mut dropped_windows = 0;
        let mut keep = |id: &WindowId| {
            // 每次出现都先查存活，再跨槽、跨工作区去重，保留首次存活的引用。
            let retained = is_live(*id) && seen_windows.insert(*id);
            if !retained {
                dropped_windows += 1;
            }
            retained
        };

        let mut workspaces = Vec::with_capacity(session.workspaces.len());
        for saved in &session.workspaces {
            if !seen_workspaces.insert(saved.id) {
                continue;
            }
            // 先恢复四个固定槽，再按槽序查询，跳过越界和已被覆盖的条目。
            let mut workspace = workspace_from_session(saved);
            for slot in &mut workspace.slots {
                match &mut slot.content {
                    SlotContent::Empty => {}
                    SlotContent::Single(id) => {
                        if !keep(id) {
                            slot.content = SlotContent::Empty;
                        }
                    }
                    SlotContent::Stack(stack) => {
                        // 过滤会使索引前移，活动项须按原窗口身份重新定位。
                        let active = stack.active_window();
                        stack.windows.retain(&mut keep);
                        match stack.windows.as_slice() {
                            [] => slot.content = SlotContent::Empty,
                            &[id] => slot.content = SlotContent::Single(id),
                            windows => {
                                stack.active = active
                                    .and_then(|id| windows.iter().position(|&w| w == id))
                                    .unwrap_or(0);
                            }
                        }
                    }
                }
            }
            workspaces.push(workspace);
        }

        let current_workspace = if seen_workspaces.contains(&session.current_workspace) {
            session.current_workspace
        } else {
            workspaces.first()?.id
        };
        // 先对齐工作区并夹紧槽号。由 replace_session_state 清除旧翻卡结果，
        // 再统一按活动窗口、下一非空槽、空焦点的顺序刷新，不沿用历史窗口焦点。
        let focus = FocusState {
            workspace: current_workspace,
            slot: session.focus.slot.min(3),
            window: None,
        };
        self.compositor
            .replace_session_state(current_workspace, focus, workspaces);

        // 只限制历史计数器，给新窗口留下分配空间，不回退当前注册表的进度。
        let restored = session.next_window_id.min(WindowId::MAX / 2);
        self.registry
            .set_next_id(restored.max(self.registry.next_id()));
        Some(RestoredSession {
            current_workspace,
            kept_windows: seen_windows.len(),
            dropped_windows,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::core::{
        layout::OutputSize,
        session::{
            SessionFocus, SessionLayoutMode, SessionSlot, SessionSlotContent, SessionWorkspace,
        },
        window::WindowKind,
        workspace::StackCycleDirection,
    };

    fn session(slots: Vec<SessionSlot>) -> SessionState {
        SessionState {
            current_workspace: 7,
            focus: SessionFocus {
                workspace: 99,
                slot: 3,
                window: Some(90),
            },
            workspaces: vec![SessionWorkspace {
                id: 7,
                layout: SessionLayoutMode::Split,
                split_ratio: 0.6,
                slots,
            }],
            next_window_id: 42,
        }
    }

    fn single(id: u8, window: WindowId) -> SessionSlot {
        SessionSlot {
            id,
            content: SessionSlotContent::Single(window),
        }
    }

    fn stack(id: u8, windows: Vec<WindowId>, active: usize) -> SessionSlot {
        SessionSlot {
            id,
            content: SessionSlotContent::Stack { windows, active },
        }
    }

    #[test]
    fn empty_session_leaves_the_running_state_untouched() {
        // 空工作区列表不可提交，已有布局、翻卡结果和分配进度都要保留。
        let mut state = State::new();
        let mut snapshot = session(vec![stack(3, vec![1, 2], 0)]);
        state.restore_live_session(&snapshot, |_| true).unwrap();
        let cycle = state
            .compositor
            .cycle_stack(3, StackCycleDirection::Next)
            .unwrap();
        let focus = state.compositor.focus;
        let records = state.registry.records().to_vec();

        snapshot.workspaces.clear();
        snapshot.next_window_id = 99;
        assert!(
            state
                .restore_live_session(&snapshot, |_| panic!("空会话不应查询窗口"))
                .is_none()
        );
        assert_eq!(state.compositor.current_workspace, 7);
        assert_eq!(state.compositor.focus, focus);
        assert_eq!(state.compositor.workspaces.len(), 1);
        assert_eq!(state.compositor.workspaces[0].window_ids(), vec![1, 2]);
        assert_eq!(state.compositor.workspaces[0].slot_window(3), Some(2));
        assert_eq!(state.last_stack_cycle(), Some(cycle));
        assert_eq!(state.registry.next_id(), 42);
        assert_eq!(state.registry.records(), records);
    }

    #[test]
    fn normalized_slots_define_liveness_order_before_global_deduplication() {
        // 同号工作区保留首份，同槽后写覆盖，越界槽、被覆盖项不查询也不计丢弃。
        let mut snapshot = session(vec![
            single(2, 8),
            single(1, 9),
            single(4, 10),
            stack(1, vec![2, 3, 1, 2], 6),
            single(0, 3),
        ]);
        snapshot.current_workspace = 99;
        snapshot.workspaces.push(snapshot.workspaces[0].clone());
        snapshot.workspaces.push(SessionWorkspace {
            id: 4,
            slots: vec![single(0, 1), stack(2, vec![8, 4], 0)],
            ..snapshot.workspaces[0].clone()
        });
        let mut state = State::new();
        let calls = RefCell::new(Vec::new());
        let result = state
            .restore_live_session(&snapshot, |id| {
                calls.borrow_mut().push(id);
                id != 8
            })
            .unwrap();

        assert_eq!(calls.into_inner(), [3, 2, 3, 1, 2, 8, 1, 8, 4]);
        assert_eq!((result.kept_windows, result.dropped_windows), (4, 5));
        assert_eq!(result.current_workspace, 7);
        let workspaces = &state.compositor.workspaces;
        assert_eq!(workspaces.len(), 2);
        assert_eq!(workspaces[0].window_ids(), vec![3, 2, 1]);
        assert_eq!(workspaces[0].slot_window(1), Some(1));
        assert_eq!(workspaces[1].id, 4);
        assert!(matches!(
            workspaces[1].slots[2].content,
            SlotContent::Single(4)
        ));
        assert_eq!(
            state.compositor.focus,
            FocusState {
                workspace: 7,
                slot: 0,
                window: Some(3)
            }
        );
    }

    #[test]
    fn focus_tracks_the_surviving_active_window_or_the_first_remaining_member() {
        // 夹紧到槽 3，先按窗口身份找旧活动项。它被过滤时须回首项，不能沿用旧索引。
        let mut state = State::new();
        let mut snapshot = session(vec![single(0, 1), stack(3, vec![7, 2, 3, 4], 2)]);
        snapshot.focus.slot = u8::MAX;
        state.restore_live_session(&snapshot, |id| id != 7).unwrap();
        assert_eq!(
            state.compositor.focus,
            FocusState {
                workspace: 7,
                slot: 3,
                window: Some(3)
            }
        );
        assert!(
            state
                .compositor
                .cycle_stack(3, StackCycleDirection::Next)
                .is_some()
        );

        state.restore_live_session(&snapshot, |id| id != 3).unwrap();
        assert_eq!(state.compositor.focus.window, Some(7));
        assert_eq!(state.last_stack_cycle(), None);
        state.restore_live_session(&snapshot, |id| id == 1).unwrap();
        assert!(matches!(
            state.compositor.workspaces[0].slots[3].content,
            SlotContent::Empty
        ));
        assert_eq!(state.compositor.focus.slot, 0);
        assert_eq!(state.compositor.focus.window, Some(1));
        state.restore_live_session(&snapshot, |_| false).unwrap();
        assert_eq!(
            state.compositor.focus,
            FocusState {
                workspace: 7,
                slot: 0,
                window: None
            }
        );
    }

    #[test]
    fn restored_id_limit_does_not_cap_a_higher_registry_or_rebuild_metadata() {
        let size = OutputSize {
            width: 971,
            height: 553,
        };
        let mut state = State::new_empty(size);
        let id = state.registry.create_with_metadata(
            "owner",
            Some("demo".into()),
            WindowKind::WaylandPlaceholder,
        );
        let records = state.registry.records().to_vec();
        let mut snapshot = session(vec![single(0, id), single(1, 90)]);
        snapshot.next_window_id = WindowId::MAX;
        for (before, expected) in [
            (2, WindowId::MAX / 2),
            (WindowId::MAX - 2, WindowId::MAX - 2),
        ] {
            state.registry.set_next_id(before);
            state
                .restore_live_session(&snapshot, |window| window == id)
                .unwrap();
            assert_eq!(state.registry.next_id(), expected);
            assert_eq!(state.registry.records(), records);
            assert_eq!(state.compositor.current_output_size(), size);
            assert_eq!(state.compositor.workspaces[0].window_ids(), vec![id]);
        }
    }
}
