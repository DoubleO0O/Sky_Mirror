//! Nested 会话的路径、恢复与保存策略。运行资源和清理次序由调用方管理。

use std::{
    ffi::OsStr,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use crate::core::{
    session::{SessionState, workspace_to_session},
    state::State,
    workspace::WindowId,
};

/// 按 HOME/XDG 规范解析会话文件路径（默认 `~/.config/sky-mirror/session.json`）。
pub(super) fn default_session_path_from_env(
    xdg_config_home: Option<&OsStr>,
    home: Option<&OsStr>,
    userprofile: Option<&OsStr>,
) -> PathBuf {
    if let Some(config_home) = xdg_config_home.filter(|v| !v.is_empty()) {
        return PathBuf::from(config_home).join("sky-mirror/session.json");
    }
    if let Some(home) = home.filter(|v| !v.is_empty()) {
        return PathBuf::from(home).join(".config/sky-mirror/session.json");
    }
    if let Some(home) = userprofile.filter(|v| !v.is_empty()) {
        return PathBuf::from(home).join(".config/sky-mirror/session.json");
    }
    PathBuf::from(".config/sky-mirror/session.json")
}

/// 仅在已应用历史会话时返回 true，首次启动不触发布局同步。
pub(super) fn restore(
    path: &Path,
    core: &mut State,
    is_live: impl Fn(WindowId) -> bool,
) -> Result<bool, Box<dyn std::error::Error>> {
    let session = match SessionState::load_from_path(path) {
        Ok(session) => session,
        Err(err) => {
            // 悬空链接也会读到 NotFound，只有目录项本身缺失才按首次启动处理。
            if err.kind() == ErrorKind::NotFound
                && matches!(path.symlink_metadata(), Err(e) if e.kind() == ErrorKind::NotFound)
            {
                println!(
                    "[Session] 未找到历史会话 {}，保留空布局与默认焦点",
                    path.display()
                );
                return Ok(false);
            }
            let message = format!("读取历史会话 {} 失败: {err}，停止保存会话", path.display());
            eprintln!("[Session] {message}，保留空布局与默认焦点");
            return Err(message.into());
        }
    };

    let Some(sanitized) = core.restore_live_session(&session, is_live) else {
        let message = format!("历史会话 {} 不包含有效工作区，停止保存会话", path.display());
        eprintln!("[Session] {message}，保留空布局与默认焦点");
        return Err(message.into());
    };

    if sanitized.dropped_windows > 0 {
        println!(
            "[Session] 已恢复会话 {} (workspace={}, 保留活动窗口={}, 跳过 {} 个无法跨进程恢复的历史窗口并保留空布局/焦点)",
            path.display(),
            sanitized.current_workspace,
            sanitized.kept_windows,
            sanitized.dropped_windows
        );
    } else {
        println!(
            "[Session] 已恢复会话 {} (workspace={}, 保留活动窗口={})",
            path.display(),
            sanitized.current_workspace,
            sanitized.kept_windows
        );
    }
    Ok(true)
}

pub(super) fn save(path: &Path, core: &State) -> std::io::Result<()> {
    let session = SessionState {
        current_workspace: core.compositor.current_workspace,
        focus: core.compositor.focus.into(),
        workspaces: core
            .compositor
            .workspaces
            .iter()
            .map(workspace_to_session)
            .collect(),
        next_window_id: core.registry.next_id(),
    };
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    session.save_to_path(path)
}

/// 恢复或运行失败时，不得开始保存前的清理与快照。
pub(super) fn finish(
    path: &Path,
    outcome: Result<(), Box<dyn std::error::Error>>,
    save: impl FnOnce(&Path) -> std::io::Result<()>,
) -> Result<(), Box<dyn std::error::Error>> {
    outcome?;
    save(path).map_err(|error| format!("保存会话 {} 失败: {error}", path.display()))?;
    println!("[Session] 已保存会话到 {}", path.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{
        session::{
            SessionFocus, SessionLayoutMode, SessionSlot, SessionSlotContent, SessionWorkspace,
        },
        workspace::LayoutMode,
    };

    #[test]
    fn default_session_path_prefers_xdg_then_home() {
        assert_eq!(
            default_session_path_from_env(
                Some(OsStr::new("/tmp/xdg")),
                Some(OsStr::new("/home/alice")),
                None,
            ),
            PathBuf::from("/tmp/xdg/sky-mirror/session.json")
        );
        assert_eq!(
            default_session_path_from_env(
                Some(OsStr::new("")),
                Some(OsStr::new("/home/alice")),
                None,
            ),
            PathBuf::from("/home/alice/.config/sky-mirror/session.json")
        );
        assert_eq!(
            default_session_path_from_env(None, None, None),
            PathBuf::from(".config/sky-mirror/session.json")
        );
    }

    #[test]
    fn cold_start_preserves_layout_without_restoring_historical_window_ids() {
        use super::super::tests::TempFileGuard;
        use crate::core::layout::OutputSize;

        // 用独立文件走启动和保存两条路径。冷启动没有存活窗口，旧栈不能占槽。
        let file = TempFileGuard::new("cold-start");
        let mut state = State::new_empty(OutputSize {
            width: 800,
            height: 600,
        });
        assert!(!restore(&file.0, &mut state, |_| panic!("首次启动不查窗口")).unwrap());
        std::fs::write(
            &file.0,
            r#"{
                "current_workspace": 5,
                "focus": {"workspace": 5, "slot": 2, "window": 19},
                "workspaces": [{"id": 5, "layout": "Split", "split_ratio": 0.625,
                    "slots": [{"id": 2, "content": {"Stack": {"windows": [17, 19], "active": 1}}}]
                }],
                "next_window_id": 20
            }"#,
        )
        .unwrap();
        assert!(restore(&file.0, &mut state, |_| false).unwrap());
        assert!(state.registry.records().is_empty());
        save(&file.0, &state).unwrap();

        let saved = SessionState::load_from_path(&file.0).unwrap();
        assert_eq!(saved.next_window_id, 20);
        assert_eq!(saved.current_workspace, 5);
        assert_eq!(
            (saved.focus.workspace, saved.focus.slot, saved.focus.window),
            (5, 0, None)
        );
        assert_eq!(saved.workspaces.len(), 1);
        let workspace = &saved.workspaces[0];
        assert_eq!(workspace.id, 5);
        assert!(matches!(workspace.layout, SessionLayoutMode::Split));
        assert_eq!(workspace.split_ratio, 0.625);
        assert_eq!(workspace.slots.len(), 4);
        assert!(
            workspace
                .slots
                .iter()
                .all(|slot| matches!(slot.content, SessionSlotContent::Empty))
        );
    }

    #[test]
    fn sanitize_session_drops_non_live_windows_and_preserves_layouts() {
        let session = SessionState {
            current_workspace: 1,
            focus: SessionFocus {
                workspace: 1,
                slot: 2,
                window: Some(99),
            },
            workspaces: vec![
                SessionWorkspace {
                    id: 0,
                    layout: SessionLayoutMode::Split,
                    split_ratio: 0.65,
                    slots: vec![
                        SessionSlot {
                            id: 0,
                            content: SessionSlotContent::Single(10),
                        },
                        SessionSlot {
                            id: 1,
                            content: SessionSlotContent::Stack {
                                windows: vec![11, 12, 13],
                                active: 1,
                            },
                        },
                    ],
                },
                SessionWorkspace {
                    id: 1,
                    layout: SessionLayoutMode::Grid,
                    split_ratio: 0.4,
                    slots: vec![SessionSlot {
                        id: 2,
                        content: SessionSlotContent::Single(99),
                    }],
                },
            ],
            next_window_id: 100,
        };

        let mut state = State::new();
        let sanitized = state
            .restore_live_session(&session, |_| false)
            .expect("non-empty workspaces should sanitize");
        assert_eq!(sanitized.current_workspace, 1);
        assert_eq!(state.compositor.focus.window, None);
        assert_eq!(sanitized.kept_windows, 0);
        assert_eq!(sanitized.dropped_windows, 5);
        assert_eq!(state.compositor.workspaces.len(), 2);
        assert_eq!(state.compositor.workspaces[0].layout, LayoutMode::Split);
        assert!((state.compositor.workspaces[0].effective_split_ratio() - 0.65).abs() < 1e-6);
        assert_eq!(state.compositor.workspaces[1].layout, LayoutMode::Grid);
        assert!(state.compositor.workspaces[0].window_ids().is_empty());
        assert!(state.compositor.workspaces[1].window_ids().is_empty());

        // Verify partial live window filtering preserves live stack members cleanly.
        let partial = state
            .restore_live_session(&session, |id| id == 11 || id == 13)
            .expect("partial live windows");
        assert_eq!(partial.kept_windows, 2);
        assert_eq!(partial.dropped_windows, 3);
        assert_eq!(state.compositor.workspaces[0].window_ids(), vec![11, 13]);
    }

    #[test]
    fn sanitize_session_clamps_near_max_next_window_id_for_consecutive_allocations() {
        for near_max in [WindowId::MAX, WindowId::MAX - 1] {
            let session = SessionState {
                current_workspace: 0,
                focus: SessionFocus {
                    workspace: 0,
                    slot: 0,
                    window: None,
                },
                workspaces: vec![SessionWorkspace {
                    id: 0,
                    layout: SessionLayoutMode::Fullscreen,
                    split_ratio: 0.5,
                    slots: vec![],
                }],
                next_window_id: near_max,
            };

            let mut state = State::new();
            state
                .restore_live_session(&session, |_| false)
                .expect("valid workspace should sanitize");
            assert!(
                state.registry.next_id() <= WindowId::MAX - 2,
                "restored next_window_id {} must leave room for multiple allocations",
                state.registry.next_id()
            );

            // Two consecutive real allocations (both try_create_mock and create_mock)
            // must succeed without overflow or panic.
            let first = state
                .registry
                .try_create_mock()
                .expect("first allocation after clamp must succeed");
            let second = state.registry.create_mock();
            assert_ne!(first, second);
        }

        // Restoring a smaller next_window_id must not lower existing registry.next_id().
        let smaller_session = SessionState {
            current_workspace: 0,
            focus: SessionFocus {
                workspace: 0,
                slot: 0,
                window: None,
            },
            workspaces: vec![SessionWorkspace {
                id: 0,
                layout: SessionLayoutMode::Fullscreen,
                split_ratio: 0.5,
                slots: vec![],
            }],
            next_window_id: 2,
        };
        let mut high_state = State::new();
        high_state.registry.set_next_id(50);
        high_state
            .restore_live_session(&smaller_session, |_| false)
            .expect("valid workspace should sanitize");
        let preserved_next = high_state.registry.next_id();
        assert_eq!(preserved_next, 50);
    }

    #[test]
    fn sanitize_session_deduplicates_live_window_ids_across_slots_and_updates_focus() {
        let session = SessionState {
            current_workspace: 1,
            focus: SessionFocus {
                workspace: 1,
                slot: 1,
                window: Some(10),
            },
            workspaces: vec![
                SessionWorkspace {
                    id: 0,
                    layout: SessionLayoutMode::Split,
                    split_ratio: 0.5,
                    slots: vec![
                        SessionSlot {
                            id: 0,
                            content: SessionSlotContent::Single(10),
                        },
                        SessionSlot {
                            id: 1,
                            content: SessionSlotContent::Stack {
                                windows: vec![10, 11, 10],
                                active: 0,
                            },
                        },
                    ],
                },
                SessionWorkspace {
                    id: 1,
                    layout: SessionLayoutMode::Fullscreen,
                    split_ratio: 0.5,
                    slots: vec![
                        SessionSlot {
                            id: 0,
                            content: SessionSlotContent::Single(11),
                        },
                        SessionSlot {
                            id: 1,
                            content: SessionSlotContent::Single(10),
                        },
                    ],
                },
            ],
            next_window_id: 20,
        };

        let mut state = State::new();
        let sanitized = state
            .restore_live_session(&session, |id| id == 10 || id == 11)
            .expect("non-empty workspaces should sanitize");
        assert_eq!(sanitized.kept_windows, 2);
        assert_eq!(sanitized.dropped_windows, 4);
        assert_eq!(state.compositor.workspaces[0].window_ids(), vec![10, 11]);
        assert!(state.compositor.workspaces[1].window_ids().is_empty());
        assert_eq!(state.compositor.focus.window, None);
    }
}
