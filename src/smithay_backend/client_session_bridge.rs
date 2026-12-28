//! 将后端会话记录映射为核心 client 生命周期事件。
//!
//! 这里只维护 adapter session 与 Core client 之间的活动映射。
//! 平台连接和回调由各自的调用方管理，核心事件统一经运行时桥接器提交。

use super::client_session::{
    NestedClientSessionEventKind, NestedClientSessionEventRecord, NestedClientSessionId,
    NestedClientSessionRegistry, NestedClientSessionRejectionReason,
};
use crate::core::{
    backend_event::BackendEvent,
    client::{ClientId, ClientKind},
    command::CommandResult,
    runtime_bridge::{CoreRuntimeBridge, RuntimeEventResult},
    state::State,
};

/// nested session record 进入核心生命周期 seam 后的结构化结果。
///
/// 连接、断连和注册失败保留实际的核心执行与验证结果。其余分支不提交核心事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NestedClientSessionBridgeOutcome {
    /// session 已注册核心 client，并保存 active mapping。
    Connected {
        /// adapter session 身份。
        session: NestedClientSessionId,

        /// 核心分配的 client ID。
        client: ClientId,

        /// 完整的核心运行时处理结果。
        runtime: RuntimeEventResult,
    },

    /// 已向核心提交关闭命令并解绑会话，是否标记为 dead 由实际命令结果说明。
    Disconnected {
        /// adapter session 身份。
        session: NestedClientSessionId,

        /// 被关闭的核心 client ID。
        client: ClientId,

        /// 完整的核心运行时处理结果。
        runtime: RuntimeEventResult,
    },

    /// adapter 已拒绝 session；核心状态保持不变。
    Rejected {
        /// 拒绝发生前已经存在时保留 session 身份。
        session: Option<NestedClientSessionId>,

        /// adapter 提供的结构化拒绝原因。
        reason: NestedClientSessionRejectionReason,
    },

    /// session 已有 active mapping，重复连接未提交核心注册事件。
    DuplicateConnected {
        /// 重复连接引用的 adapter session。
        session: NestedClientSessionId,

        /// 首次连接已经绑定的核心 client。
        client: ClientId,
    },

    /// 断开事件引用未知 session，未提交伪造的核心关闭事件。
    UnknownDisconnected {
        /// 未知 adapter session。
        session: NestedClientSessionId,
    },

    /// record 字段组合不符合对应 event kind 的纯数据契约。
    InvalidRecord {
        /// 无效 record 的观察顺序，便于诊断来源。
        sequence: u64,

        /// 无效 record 声明的事件类别。
        kind: NestedClientSessionEventKind,
    },

    /// 核心注册未成功或会话绑定失败，保留已执行的结果，不回滚核心状态。
    RegistrationFailed {
        /// 注册失败的 adapter session。
        session: NestedClientSessionId,

        /// 核心返回的完整结果，供调用方诊断而不是 panic。
        runtime: RuntimeEventResult,
    },
}

/// Phase 51E 的 nested session 到核心 client 生命周期协调器。
///
/// Bridge 只持有纯数据 active mapping，不持有真实 socket、平台 display 或 client
/// 对象。它不会直接修改核心 registry；所有状态变化都委托给 [`CoreRuntimeBridge`]。
/// 映射在注册成功后建立，在已知会话提交关闭命令后移除。校验报告不参与回滚。
#[derive(Debug, Clone, Default)]
pub struct NestedClientSessionCoreBridge {
    sessions: NestedClientSessionRegistry,
}

impl NestedClientSessionCoreBridge {
    /// 创建没有 active session mapping 的 bridge。
    pub fn new() -> Self {
        Self::default()
    }

    /// 处理一条 Phase 51D 纯数据 session event record。
    ///
    /// Connected/Disconnected 通过既有 client lifecycle seam 修改核心状态；
    /// Rejected、duplicate 和 unknown 输入只返回结构化结果，不提交核心事件。
    pub fn handle_record(
        &mut self,
        state: &mut State,
        record: &NestedClientSessionEventRecord,
    ) -> NestedClientSessionBridgeOutcome {
        match record.kind {
            NestedClientSessionEventKind::Connected => self.handle_connected(state, record),
            NestedClientSessionEventKind::Disconnected => self.handle_disconnected(state, record),
            NestedClientSessionEventKind::Rejected => self.handle_rejected(record),
        }
    }

    /// 查询 session 当前绑定的核心 client ID。
    pub fn lookup_client(&self, session: NestedClientSessionId) -> Option<ClientId> {
        self.sessions.lookup(session)
    }

    /// 返回当前 active session mapping 数量。
    pub fn active_session_count(&self) -> usize {
        self.sessions.len()
    }

    /// 处理 connected record，并在核心注册成功后写入 active mapping。
    fn handle_connected(
        &mut self,
        state: &mut State,
        record: &NestedClientSessionEventRecord,
    ) -> NestedClientSessionBridgeOutcome {
        let Some(session) = record.session else {
            return NestedClientSessionBridgeOutcome::InvalidRecord {
                sequence: record.sequence,
                kind: record.kind,
            };
        };

        if record.rejection_reason.is_some() {
            return NestedClientSessionBridgeOutcome::InvalidRecord {
                sequence: record.sequence,
                kind: record.kind,
            };
        }

        // 重复 session 必须在提交核心事件前被截断，避免创建第二个核心 client。
        if let Some(client) = self.sessions.lookup(session) {
            return NestedClientSessionBridgeOutcome::DuplicateConnected { session, client };
        }

        let runtime = CoreRuntimeBridge::handle_backend_event(
            state,
            BackendEvent::ClientConnected {
                client: None,
                kind: ClientKind::WaylandPlaceholder,
                name: record.label.clone(),
            },
        );

        let CommandResult::ClientRegistered { client, registered } = &runtime.result else {
            return NestedClientSessionBridgeOutcome::RegistrationFailed { session, runtime };
        };
        let client = *client;

        if !registered {
            return NestedClientSessionBridgeOutcome::RegistrationFailed { session, runtime };
        }

        // sessions 是 bridge 私有状态；前置 lookup 后 bind 在同一 &mut self 调用中完成。
        if self.sessions.bind(session, client).is_err() {
            return NestedClientSessionBridgeOutcome::RegistrationFailed { session, runtime };
        }

        NestedClientSessionBridgeOutcome::Connected {
            session,
            client,
            runtime,
        }
    }

    /// 处理 disconnected record；只有 known session 才能生成核心关闭事件。
    fn handle_disconnected(
        &mut self,
        state: &mut State,
        record: &NestedClientSessionEventRecord,
    ) -> NestedClientSessionBridgeOutcome {
        let Some(session) = record.session else {
            return NestedClientSessionBridgeOutcome::InvalidRecord {
                sequence: record.sequence,
                kind: record.kind,
            };
        };

        if record.rejection_reason.is_some() {
            return NestedClientSessionBridgeOutcome::InvalidRecord {
                sequence: record.sequence,
                kind: record.kind,
            };
        }

        // 未知 session 没有可信 ClientId，必须明确忽略，不能猜测或伪造关闭目标。
        let Some(client) = self.sessions.lookup(session) else {
            return NestedClientSessionBridgeOutcome::UnknownDisconnected { session };
        };

        let runtime = CoreRuntimeBridge::handle_backend_event(
            state,
            BackendEvent::ClientDisconnected { client },
        );

        // Active mapping 随 adapter session 结束而移除；core 继续保留 dead tombstone。
        self.sessions.remove(session);

        NestedClientSessionBridgeOutcome::Disconnected {
            session,
            client,
            runtime,
        }
    }

    /// 处理 rejected record，不向核心提交任何 client lifecycle event。
    fn handle_rejected(
        &self,
        record: &NestedClientSessionEventRecord,
    ) -> NestedClientSessionBridgeOutcome {
        let Some(reason) = record.rejection_reason else {
            return NestedClientSessionBridgeOutcome::InvalidRecord {
                sequence: record.sequence,
                kind: record.kind,
            };
        };

        // Rejected 表示 adapter 未建立 session，不得注册核心 client 或写入 mapping。
        NestedClientSessionBridgeOutcome::Rejected {
            session: record.session,
            reason,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{NestedClientSessionBridgeOutcome, NestedClientSessionCoreBridge};
    use crate::{
        core::{
            backend_event::BackendEvent,
            client::{ClientId, ClientKind},
            command::{CommandResult, CoreCommand},
            runtime_bridge::CoreRuntimeBridge,
            state::State,
            surface::SurfaceRole,
            validator::ValidationIssueKind,
            window::WindowKind,
        },
        smithay_backend::client_session::{
            NestedClientSessionEvent, NestedClientSessionEventKind, NestedClientSessionEventLog,
            NestedClientSessionEventRecord, NestedClientSessionId,
            NestedClientSessionRejectionReason,
        },
    };

    /// 验证 connected session record 通过既有 event/command/state seam 注册核心 client。
    #[test]
    fn nested_session_bridge_connected_registers_client_and_saves_mapping() {
        let mut state = State::new();
        let mut bridge = NestedClientSessionCoreBridge::new();
        let session = NestedClientSessionId::new(7).expect("非零 session ID 必须有效");
        let mut log = NestedClientSessionEventLog::new();
        let record = log
            .record(
                NestedClientSessionEvent::Connected { session },
                Some("nested-terminal".to_string()),
                None,
            )
            .clone();

        let outcome = bridge.handle_record(&mut state, &record);

        let NestedClientSessionBridgeOutcome::Connected {
            session: outcome_session,
            client,
            runtime,
        } = outcome
        else {
            panic!("connected record 必须生成 Connected outcome");
        };
        assert_eq!(outcome_session, session);
        assert_eq!(bridge.lookup_client(session), Some(client));
        assert!(state.clients.is_alive(client));
        assert_eq!(
            runtime.event,
            BackendEvent::ClientConnected {
                client: None,
                kind: ClientKind::WaylandPlaceholder,
                name: Some("nested-terminal".to_string()),
            }
        );
        assert_eq!(
            runtime.command,
            CoreCommand::RegisterClient {
                client: None,
                kind: ClientKind::WaylandPlaceholder,
                name: Some("nested-terminal".to_string()),
            }
        );
        assert_eq!(
            runtime.result,
            CommandResult::ClientRegistered {
                client,
                registered: true,
            }
        );
        assert!(runtime.validation.is_clean());
    }

    /// 验证 disconnected session 通过既有关闭命令生成核心 tombstone 并移除 active mapping。
    #[test]
    fn nested_session_bridge_disconnected_closes_client_through_core_path() {
        let mut state = State::new();
        let mut bridge = NestedClientSessionCoreBridge::new();
        let session = NestedClientSessionId::new(7).expect("非零 session ID 必须有效");
        let mut log = NestedClientSessionEventLog::new();
        let connected = log
            .record(NestedClientSessionEvent::Connected { session }, None, None)
            .clone();
        let _ = bridge.handle_record(&mut state, &connected);
        let client = bridge
            .lookup_client(session)
            .expect("连接后必须保存 mapping");
        let disconnected = log
            .record(
                NestedClientSessionEvent::Disconnected { session },
                None,
                Some("peer closed".to_string()),
            )
            .clone();

        let outcome = bridge.handle_record(&mut state, &disconnected);

        let NestedClientSessionBridgeOutcome::Disconnected {
            session: outcome_session,
            client: outcome_client,
            runtime,
        } = outcome
        else {
            panic!("known disconnected record 必须生成 Disconnected outcome");
        };
        assert_eq!(outcome_session, session);
        assert_eq!(outcome_client, client);
        assert_eq!(runtime.event, BackendEvent::ClientDisconnected { client });
        assert_eq!(runtime.command, CoreCommand::CloseClient(client));
        assert!(matches!(
            runtime.result,
            CommandResult::ClientClosed {
                client: closed_client,
                marked_dead: true,
                ..
            } if closed_client == client
        ));
        assert!(runtime.validation.is_clean());
        assert_eq!(bridge.lookup_client(session), None);
        assert_eq!(bridge.active_session_count(), 0);
        assert!(!state.clients.is_alive(client));
        assert!(state.clients.get(client).is_some());
    }

    /// 验证 controlled disconnected record 会复用既有 seam 完成完整级联清理。
    ///
    /// 该测试只封板纯数据 record 行为，不代表真实 Smithay `ClientData` callback 已触发。
    #[test]
    fn controlled_disconnected_record_closes_bound_core_client() {
        let mut state = State::new();
        let mut bridge = NestedClientSessionCoreBridge::new();
        let session = NestedClientSessionId::new(51).expect("非零 session ID 必须有效");
        let mut log = NestedClientSessionEventLog::new();

        // Arrange：先经 session bridge 注册核心 client，再经 public runtime seam 创建
        // 该 client 拥有的 surface/window，禁止测试直接写任一 registry。
        let connected = log
            .record(
                NestedClientSessionEvent::Connected { session },
                Some("controlled-phase-51j".to_string()),
                None,
            )
            .clone();
        let _ = bridge.handle_record(&mut state, &connected);
        let client = bridge
            .lookup_client(session)
            .expect("controlled connect 后必须存在 session mapping");

        let created = CoreRuntimeBridge::handle_backend_event(
            &mut state,
            BackendEvent::SurfaceCreated {
                surface: 510,
                client: Some(client),
                role: SurfaceRole::XdgToplevel,
            },
        );
        assert!(created.validation.is_clean());
        let mapped = CoreRuntimeBridge::handle_backend_event(
            &mut state,
            BackendEvent::ToplevelMapped {
                surface: 510,
                title: "controlled-window".to_string(),
                app_id: Some("sky-mirror.phase-51j".to_string()),
                kind: WindowKind::WaylandPlaceholder,
            },
        );
        let CommandResult::WindowRegisteredForSurface { window, bound, .. } = mapped.result else {
            panic!("controlled map 必须返回 WindowRegisteredForSurface");
        };
        assert!(bound);

        // Act：用 controlled record 驱动既有 bridge；这里不是 runtime callback。
        let disconnected = log
            .record(
                NestedClientSessionEvent::Disconnected { session },
                None,
                Some("controlled disconnected record".to_string()),
            )
            .clone();
        let outcome = bridge.handle_record(&mut state, &disconnected);

        // Assert：event/command/state 路径、mapping remove、tombstone 与级联清理必须同时成立。
        let NestedClientSessionBridgeOutcome::Disconnected {
            client: outcome_client,
            runtime,
            ..
        } = outcome
        else {
            panic!("known controlled disconnected record 必须生成 Disconnected outcome");
        };
        assert_eq!(outcome_client, client);
        assert_eq!(runtime.event, BackendEvent::ClientDisconnected { client });
        assert_eq!(runtime.command, CoreCommand::CloseClient(client));
        assert!(runtime.validation.is_clean());
        assert_eq!(bridge.lookup_client(session), None);
        assert_eq!(bridge.active_session_count(), 0);

        // core 保留诊断 tombstone，但 client、surface 与 window 都必须结束生命周期。
        let client_record = state
            .clients
            .get(client)
            .expect("disconnect 后必须保留 client tombstone");
        assert!(!client_record.alive);
        assert!(!state.surfaces.is_alive(510));
        assert!(!state.registry.is_alive(window));
        assert!(
            state
                .compositor
                .workspaces
                .iter()
                .all(|workspace| !workspace.window_ids().contains(&window))
        );
        assert!(state.debug_bundle().is_clean());
    }

    /// 验证 duplicate controlled disconnect 不会重复关闭或制造验证错误。
    #[test]
    fn duplicate_disconnected_session_does_not_close_twice() {
        let mut state = State::new();
        let mut bridge = NestedClientSessionCoreBridge::new();
        let session = NestedClientSessionId::new(52).expect("非零 session ID 必须有效");
        let mut log = NestedClientSessionEventLog::new();

        // Arrange：首次连接建立唯一 mapping；disconnect record 随后会移除它。
        let connected = log
            .record(NestedClientSessionEvent::Connected { session }, None, None)
            .clone();
        let _ = bridge.handle_record(&mut state, &connected);
        let client = bridge
            .lookup_client(session)
            .expect("controlled connect 后必须存在 mapping");
        let disconnected = log
            .record(
                NestedClientSessionEvent::Disconnected { session },
                None,
                None,
            )
            .clone();
        let first = bridge.handle_record(&mut state, &disconnected);
        assert!(matches!(
            first,
            NestedClientSessionBridgeOutcome::Disconnected {
                client: closed_client,
                ..
            } if closed_client == client
        ));
        let client_count_after_first = state.clients.records().len();

        // Act：同一 controlled record 重放时，session 已不再有可信 mapping。
        let duplicate = bridge.handle_record(&mut state, &disconnected);

        // Assert：第二次必须退化为 unknown，不产生第二次 core close 或新记录。
        assert_eq!(
            duplicate,
            NestedClientSessionBridgeOutcome::UnknownDisconnected { session }
        );
        assert_eq!(state.clients.records().len(), client_count_after_first);
        assert_eq!(bridge.lookup_client(session), None);
        assert!(!state.clients.is_alive(client));
        assert!(state.clients.get(client).is_some());
        assert!(state.validate().is_clean());
    }

    /// 验证缺少 session 的 invalid disconnected record 返回结构化结果且不 panic。
    #[test]
    fn invalid_disconnected_record_does_not_panic_or_mutate_core() {
        let mut state = State::new();
        let initial_client_count = state.clients.records().len();
        let mut bridge = NestedClientSessionCoreBridge::new();

        // Arrange：手工构造字段不完整的纯数据 record，模拟 adapter 边界输入错误。
        let invalid = NestedClientSessionEventRecord {
            sequence: 51,
            kind: NestedClientSessionEventKind::Disconnected,
            session: None,
            rejection_reason: None,
            label: None,
            diagnostic: Some("missing session".to_string()),
        };

        // Act：现有 bridge 必须返回 outcome，而不是 panic 或猜测核心 ClientId。
        let outcome = bridge.handle_record(&mut state, &invalid);

        // Assert：无效输入不产生 mapping、client mutation 或 validation issue。
        assert_eq!(
            outcome,
            NestedClientSessionBridgeOutcome::InvalidRecord {
                sequence: 51,
                kind: NestedClientSessionEventKind::Disconnected,
            }
        );
        assert_eq!(bridge.active_session_count(), 0);
        assert_eq!(state.clients.records().len(), initial_client_count);
        assert!(state.validate().is_clean());
    }

    /// 验证 rejected record 只返回拒绝结果，不注册核心 client 或 mapping。
    #[test]
    fn nested_session_bridge_rejected_does_not_register_client() {
        let mut state = State::new();
        let initial_client_count = state.clients.records().len();
        let mut bridge = NestedClientSessionCoreBridge::new();
        let mut log = NestedClientSessionEventLog::new();
        let reason = NestedClientSessionRejectionReason::Unsupported;
        let rejected = log
            .record_rejected(
                None,
                reason,
                Some("unsupported-client".to_string()),
                Some("runtime unavailable".to_string()),
            )
            .clone();

        let outcome = bridge.handle_record(&mut state, &rejected);

        assert_eq!(
            outcome,
            NestedClientSessionBridgeOutcome::Rejected {
                session: None,
                reason,
            }
        );
        assert_eq!(state.clients.records().len(), initial_client_count);
        assert_eq!(bridge.active_session_count(), 0);
        assert!(state.validate().is_clean());
    }

    /// 验证 unknown disconnect 返回明确结果，不 panic、不提交虚假核心关闭命令。
    #[test]
    fn nested_session_bridge_unknown_disconnect_is_ignored() {
        let mut state = State::new();
        let initial_client_count = state.clients.records().len();
        let mut bridge = NestedClientSessionCoreBridge::new();
        let session = NestedClientSessionId::new(99).expect("非零 session ID 必须有效");
        let mut log = NestedClientSessionEventLog::new();
        let disconnected = log
            .record(
                NestedClientSessionEvent::Disconnected { session },
                None,
                None,
            )
            .clone();

        let outcome = bridge.handle_record(&mut state, &disconnected);

        assert_eq!(
            outcome,
            NestedClientSessionBridgeOutcome::UnknownDisconnected { session }
        );
        assert_eq!(state.clients.records().len(), initial_client_count);
        assert_eq!(bridge.active_session_count(), 0);
        assert!(state.validate().is_clean());
    }

    /// 验证不同 session 分别映射到不同核心 client，互不覆盖。
    #[test]
    fn nested_session_bridge_keeps_multiple_session_mappings_distinct() {
        let mut state = State::new();
        let mut bridge = NestedClientSessionCoreBridge::new();
        let first_session = NestedClientSessionId::new(7).expect("非零 session ID 必须有效");
        let second_session = NestedClientSessionId::new(8).expect("非零 session ID 必须有效");
        let mut log = NestedClientSessionEventLog::new();
        let first = log
            .record(
                NestedClientSessionEvent::Connected {
                    session: first_session,
                },
                Some("first".to_string()),
                None,
            )
            .clone();
        let second = log
            .record(
                NestedClientSessionEvent::Connected {
                    session: second_session,
                },
                Some("second".to_string()),
                None,
            )
            .clone();

        let _ = bridge.handle_record(&mut state, &first);
        let _ = bridge.handle_record(&mut state, &second);

        let first_client = bridge
            .lookup_client(first_session)
            .expect("first session 必须存在 mapping");
        let second_client = bridge
            .lookup_client(second_session)
            .expect("second session 必须存在 mapping");
        assert_ne!(first_client, second_client);
        assert!(state.clients.is_alive(first_client));
        assert!(state.clients.is_alive(second_client));
        assert_eq!(bridge.active_session_count(), 2);
        assert!(state.validate().is_clean());
    }

    /// 验证 duplicate connected session 不产生第二个核心 client。
    #[test]
    fn nested_session_bridge_duplicate_connected_returns_existing_mapping() {
        let mut state = State::new();
        let mut bridge = NestedClientSessionCoreBridge::new();
        let session = NestedClientSessionId::new(7).expect("非零 session ID 必须有效");
        let mut log = NestedClientSessionEventLog::new();
        let first = log
            .record(NestedClientSessionEvent::Connected { session }, None, None)
            .clone();
        let duplicate = log
            .record(
                NestedClientSessionEvent::Connected { session },
                Some("duplicate".to_string()),
                None,
            )
            .clone();
        let _ = bridge.handle_record(&mut state, &first);
        let client = bridge
            .lookup_client(session)
            .expect("首次连接必须保存 mapping");
        let client_count = state.clients.records().len();

        let outcome = bridge.handle_record(&mut state, &duplicate);

        assert_eq!(
            outcome,
            NestedClientSessionBridgeOutcome::DuplicateConnected { session, client }
        );
        assert_eq!(state.clients.records().len(), client_count);
        assert_eq!(bridge.lookup_client(session), Some(client));
        assert_eq!(bridge.active_session_count(), 1);
        assert!(state.validate().is_clean());
    }

    /// 通过正常连接路径取得 Core 实际分配的身份，测试不直接写入映射表。
    fn connect(
        state: &mut State,
        bridge: &mut NestedClientSessionCoreBridge,
        log: &mut NestedClientSessionEventLog,
        session: NestedClientSessionId,
    ) -> ClientId {
        let record = log.record(NestedClientSessionEvent::Connected { session }, None, None);
        let NestedClientSessionBridgeOutcome::Connected {
            session: actual,
            client,
            runtime,
        } = bridge.handle_record(state, record)
        else {
            panic!("有效连接必须建立新的映射");
        };
        assert_eq!(actual, session);
        assert_eq!(bridge.lookup_client(session), Some(client));
        assert_eq!(
            runtime.result,
            CommandResult::ClientRegistered {
                client,
                registered: true,
            }
        );
        assert!(runtime.validation.is_clean());
        assert!(state.clients.is_alive(client));
        client
    }

    /// 畸形字段必须先于重复连接、已知或未知断连判定，不能借此改写有效映射。
    #[test]
    fn invalid_record_precedes_duplicate_or_unknown_session() {
        use NestedClientSessionEventKind::{Connected, Disconnected, Rejected};

        let mut state = State::new();
        let mut bridge = NestedClientSessionCoreBridge::new();
        let mut log = NestedClientSessionEventLog::new();
        let active = NestedClientSessionId::new(71).unwrap();
        let unknown = NestedClientSessionId::new(72).unwrap();
        let client = connect(&mut state, &mut bridge, &mut log, active);
        let clients = state.clients.records().to_vec();
        let next = state.clients.next_id();
        let reason = NestedClientSessionRejectionReason::Unsupported;

        // 正常日志不会生成这些组合。逐条检查原序号、类别、分配器与已绑定身份。
        for (sequence, kind, session, rejection_reason) in [
            (11, Connected, Some(active), Some(reason)),
            (12, Disconnected, Some(active), Some(reason)),
            (13, Disconnected, Some(unknown), Some(reason)),
            (14, Connected, None, None),
            (15, Disconnected, None, None),
            (16, Rejected, Some(active), None),
            (17, Rejected, None, None),
            (18, Connected, Some(unknown), Some(reason)),
        ] {
            let record = NestedClientSessionEventRecord {
                sequence,
                kind,
                session,
                rejection_reason,
                label: None,
                diagnostic: None,
            };
            assert_eq!(
                bridge.handle_record(&mut state, &record),
                NestedClientSessionBridgeOutcome::InvalidRecord { sequence, kind }
            );
            assert_eq!(bridge.lookup_client(active), Some(client));
            assert_eq!(bridge.lookup_client(unknown), None);
            assert_eq!(bridge.active_session_count(), 1);
            assert_eq!(state.clients.records(), clients.as_slice());
            assert_eq!(state.clients.next_id(), next);
        }

        // 合法拒绝可带已知身份，不能关闭它；合法重复和未知记录各有独立结果。
        for session in [Some(active), None] {
            let record = log.record_rejected(session, reason, None, None);
            assert_eq!(
                bridge.handle_record(&mut state, record),
                NestedClientSessionBridgeOutcome::Rejected { session, reason }
            );
        }
        let duplicate = log.record(
            NestedClientSessionEvent::Connected { session: active },
            None,
            None,
        );
        assert_eq!(
            bridge.handle_record(&mut state, duplicate),
            NestedClientSessionBridgeOutcome::DuplicateConnected {
                session: active,
                client
            }
        );
        let missing = log.record(
            NestedClientSessionEvent::Disconnected { session: unknown },
            None,
            None,
        );
        assert_eq!(
            bridge.handle_record(&mut state, missing),
            NestedClientSessionBridgeOutcome::UnknownDisconnected { session: unknown }
        );
        assert_eq!(bridge.lookup_client(active), Some(client));
        assert_eq!(bridge.active_session_count(), 1);
        assert_eq!(state.clients.records(), clients.as_slice());
        assert_eq!(state.clients.next_id(), next);
        assert!(state.validate().is_clean());
    }

    /// 命令后验证只报告独立的坏绑定，不能回滚成功注册或阻止断连解绑。
    #[test]
    fn dirty_validation_does_not_roll_back_connection_or_disconnect() {
        let mut state = State::new();
        let mut bridge = NestedClientSessionCoreBridge::new();
        let mut log = NestedClientSessionEventLog::new();
        let session = NestedClientSessionId::new(73).unwrap();
        // 无主 surface 不属于待关闭的 client，断连不应修复它。
        let surface = state.register_surface(SurfaceRole::XdgToplevel);
        assert!(state.surfaces.bind_window(surface, 999));
        let dirty = state.validate();
        assert!(!dirty.is_valid());
        assert!(
            dirty
                .issues
                .iter()
                .any(|issue| issue.kind == ValidationIssueKind::SurfaceReferencesMissingWindow)
        );

        let record = log.record(NestedClientSessionEvent::Connected { session }, None, None);
        let NestedClientSessionBridgeOutcome::Connected {
            client, runtime, ..
        } = bridge.handle_record(&mut state, record)
        else {
            panic!("校验问题不能改写注册结果");
        };
        assert_eq!(runtime.validation, dirty);
        assert!(state.clients.is_alive(client));
        assert_eq!(bridge.lookup_client(session), Some(client));

        let record = log.record(
            NestedClientSessionEvent::Disconnected { session },
            None,
            None,
        );
        let NestedClientSessionBridgeOutcome::Disconnected {
            client: closed,
            runtime,
            ..
        } = bridge.handle_record(&mut state, record)
        else {
            panic!("校验问题不能阻止断连");
        };
        assert_eq!(closed, client);
        assert_eq!(runtime.command, CoreCommand::CloseClient(client));
        assert_eq!(runtime.validation, dirty);
        assert!(!state.clients.get(client).unwrap().alive);
        assert_eq!(bridge.lookup_client(session), None);
        assert_eq!(bridge.active_session_count(), 0);
        assert_eq!(
            bridge.handle_record(&mut state, record),
            NestedClientSessionBridgeOutcome::UnknownDisconnected { session }
        );
        assert_eq!(state.surfaces.get(surface).unwrap().window, Some(999));
        assert_eq!(state.validate(), dirty);
    }

    /// 用另一份未登记该 client 的 State 验证关闭返回 false 时仍须解绑。
    #[test]
    fn disconnect_unbinds_even_when_core_client_is_missing() {
        let mut original = State::new();
        let mut bridge = NestedClientSessionCoreBridge::new();
        let mut log = NestedClientSessionEventLog::new();
        let session = NestedClientSessionId::new(74).unwrap();
        let client = connect(&mut original, &mut bridge, &mut log, session);
        let mut empty = State::new();
        assert!(empty.clients.get(client).is_none());

        let record = log.record(
            NestedClientSessionEvent::Disconnected { session },
            None,
            None,
        );
        let NestedClientSessionBridgeOutcome::Disconnected {
            client: closed,
            runtime,
            ..
        } = bridge.handle_record(&mut empty, record)
        else {
            panic!("映射已知时必须保留实际关闭结果");
        };
        assert_eq!(closed, client);
        assert_eq!(runtime.event, BackendEvent::ClientDisconnected { client });
        assert_eq!(runtime.command, CoreCommand::CloseClient(client));
        assert!(matches!(runtime.result, CommandResult::ClientClosed {
            client: id, marked_dead: false, ..
        } if id == client));
        assert!(runtime.validation.is_clean());
        assert_eq!(bridge.lookup_client(session), None);
        assert_eq!(bridge.active_session_count(), 0);
        assert!(empty.clients.get(client).is_none());
        // 重放不能再向原 State 发送关闭命令。
        assert_eq!(
            bridge.handle_record(&mut original, record),
            NestedClientSessionBridgeOutcome::UnknownDisconnected { session }
        );
        assert!(original.clients.is_alive(client));
    }

    /// 同一 adapter 身份重连须另取 Core ID，旧墓碑和并存会话保持原样。
    #[test]
    fn reconnect_reuses_session_but_not_client_or_peer_identity() {
        let mut state = State::new();
        let mut bridge = NestedClientSessionCoreBridge::new();
        let mut log = NestedClientSessionEventLog::new();
        let session = NestedClientSessionId::new(75).unwrap();
        let other = NestedClientSessionId::new(76).unwrap();
        let old = connect(&mut state, &mut bridge, &mut log, session);
        let peer = connect(&mut state, &mut bridge, &mut log, other);
        let peer_record = state.clients.get(peer).unwrap().clone();

        let record = log.record(
            NestedClientSessionEvent::Disconnected { session },
            None,
            None,
        );
        assert!(matches!(bridge.handle_record(&mut state, record),
            NestedClientSessionBridgeOutcome::Disconnected { client, .. } if client == old));
        let tombstone = state.clients.get(old).unwrap().clone();
        assert!(!tombstone.alive);
        assert_eq!(bridge.lookup_client(session), None);
        assert_eq!(bridge.lookup_client(other), Some(peer));
        assert_eq!(bridge.active_session_count(), 1);

        let new = connect(&mut state, &mut bridge, &mut log, session);
        assert_ne!(new, old);
        assert_ne!(new, peer);
        assert_eq!(bridge.lookup_client(other), Some(peer));
        assert_eq!(bridge.active_session_count(), 2);
        assert_eq!(state.clients.get(old), Some(&tombstone));
        assert_eq!(state.clients.get(peer), Some(&peer_record));
        assert!(state.validate().is_clean());
    }
}
