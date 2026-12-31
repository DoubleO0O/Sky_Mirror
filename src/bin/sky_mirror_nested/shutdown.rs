//! Nested 退出时先停接入，再保存仍在线的布局，最后让原 Display 执行对象销毁。
use super::{
    DisconnectReason, Display, DisplayHandle, Generic, Interest, NestedCompositor, PollMode,
    PostAction, WlClientId,
};
use smithay::reexports::calloop::{
    self, Dispatcher, EventLoop, LoopHandle, RegistrationToken, generic::NoIoDrop,
};
use std::{
    collections::HashSet,
    io::{self, Write},
    os::fd::AsFd,
    path::Path,
    sync::{Arc, Mutex},
};

type Wire = Display<NestedCompositor>;
type Outcome = Result<(), Box<dyn std::error::Error>>;

/// 已被后端标记的连接不再出现在活客枚举中，但其对象可能还未析构。
/// 回调可能持后端锁，只记录完整身份。绝不在持有本锁时访问 Display。
#[derive(Clone, Default)]
pub(super) struct Departures {
    pending: Arc<Mutex<HashSet<WlClientId>>>,
    #[cfg(test)]
    pub(super) observed: Arc<Mutex<Vec<WlClientId>>>,
}

// 每个测试 compositor 独立记录请求发起次数，区分通知、实际调用和最终状态。
#[cfg(test)]
#[derive(Default)]
pub(super) struct Trace {
    pub(super) kills: Vec<WlClientId>,
    pub(super) targeted: Vec<WlClientId>,
    pub(super) saves: usize,
}

impl Departures {
    pub(super) fn record(&self, id: WlClientId) {
        #[cfg(test)]
        self.observed.lock().unwrap().push(id.clone());
        self.pending.lock().unwrap().insert(id);
    }

    fn take(&self) -> HashSet<WlClientId> {
        std::mem::take(&mut *self.pending.lock().unwrap())
    }

    // 每轮（含派发错误）仅核销当批。保留仍占槽的代，合并核对期间新增的通知。
    pub(super) fn after_dispatch(&self, display: &DisplayHandle) {
        let mut batch = self.take();
        if batch.is_empty() {
            return;
        }
        let handle = display.backend_handle();
        batch.retain(|id| handle.get_client_data(id.clone()).is_ok());
        if !batch.is_empty() {
            self.pending.lock().unwrap().extend(batch);
        }
    }

    #[cfg(test)]
    pub(super) fn pending(&self) -> HashSet<WlClientId> {
        self.pending.lock().unwrap().clone()
    }
}

/// Dispatcher 不外借、不派生 Clone。唯一副本只移给本环的注册表。
/// S 仅为保留真实的不可注册文件负控，退出只接受原 Wayland Display。
pub(super) struct Sources<Data: 'static, S: AsFd + 'static = Wire> {
    listener: RegistrationToken,
    wire: RegistrationToken,
    dispatcher: Dispatcher<'static, Generic<S>, Data>,
}

impl<Data: 'static, S: AsFd + 'static> Sources<Data, S> {
    pub(super) fn register(
        events: EventLoop<'static, Data>,
        socket: super::ListeningSocket,
        source: S,
        state: fn(&mut Data) -> &mut NestedCompositor,
        mut dispatch: impl FnMut(&mut NoIoDrop<S>, &mut Data) -> io::Result<PostAction> + 'static,
    ) -> calloop::Result<(EventLoop<'static, Data>, Self)> {
        let listener = events
            .handle()
            .insert_source(
                Generic::new(socket, Interest::READ, PollMode::Level),
                move |_, listener, data| {
                    super::accept_clients(listener, state(data))?;
                    Ok(PostAction::Continue)
                },
            )
            .map_err(|error| error.error)?;
        let dispatcher = Dispatcher::new(
            Generic::new(source, Interest::READ, PollMode::Level),
            move |_, wire, data: &mut Data| dispatch(wire, data),
        );
        let registration = events.handle().register_dispatcher(dispatcher.clone());
        match registration {
            Ok(wire) => Ok((
                events,
                Self {
                    listener,
                    wire,
                    dispatcher,
                },
            )),
            Err(error) => {
                // 失败不携带源逃逸。先退已注册的监听器，目录守卫仍归外层。
                drop(events);
                drop(dispatcher);
                Err(error)
            }
        }
    }
}

// 后续错误也要显报，但不得替换原运行、恢复或保存错误，也不让诊断失败截断清退。
fn record(result: &mut Outcome, next: Outcome) {
    if let Err(error) = next {
        if result.is_ok() {
            *result = Err(error);
        } else {
            let _ = writeln!(io::stderr(), "[Sky Mirror] 退出时另有错误: {error}");
        }
    }
}

pub(super) fn finish_nested<Data: 'static>(
    handle: LoopHandle<'static, Data>,
    events: EventLoop<'static, Data>,
    sources: Sources<Data>,
    state: &mut NestedCompositor,
    path: &Path,
    outcome: Outcome,
    restored: Outcome,
) -> Outcome {
    let mut ready = outcome.and(restored);
    let weak = handle.downgrade();
    for (name, token) in [("监听", &sources.listener), ("Display", &sources.wire)] {
        record(
            &mut ready,
            handle
                .disable(token)
                .map_err(|e| format!("停止 {name} 失败: {e}").into()),
        );
    }
    // disable 取消 poll 注册但不释放注册表引用。不能再次 remove 或在回调内解包。
    drop(handle);
    drop(events);
    if !weak.expired() {
        record(
            &mut ready,
            Err("退出时事件循环仍被持有，无法取回 Display".into()),
        );
        return state.finish_session(path, ready);
    }
    // 唯一副本已随环消失。Generic::unwrap 取回原件，未重建 Display。
    let mut display = sources.dispatcher.into_source_inner().unwrap();
    let mut result = state.finish_session(path, ready);
    record(&mut result, retire(&mut display, state));
    result
}

fn check_dispatch(result: io::Result<usize>) -> Outcome {
    match result {
        Err(error)
            if error.kind() == io::ErrorKind::BrokenPipe && error.raw_os_error() == Some(32) =>
        {
            Ok(())
        }
        Err(error) => Err(error.into()),
        Ok(n) => Err(format!("清退已标记连接时意外派发了 {n} 个请求").into()),
    }
}

fn retire(display: &mut Wire, state: &mut NestedCompositor) -> Outcome {
    let handle = display.backend().handle();
    let mut result = Ok(());
    let mut live = Vec::new();
    handle.with_all_clients(|id| live.push(id));
    let mut marked = state.departures.take();
    let mut all = marked.clone();
    // 先在后端锁外标记全部活客，包括尚无任何窗口的连接，禁止重复通知。
    for id in &live {
        if !all.insert(id.clone()) || handle.get_client_data(id.clone()).is_err() {
            record(
                &mut result,
                Err(format!("退出时客户身份重复或失效: {id:?}").into()),
            );
            continue;
        }
        #[cfg(test)]
        state.exit_trace.kills.push(id.clone());
        handle.kill_client(id.clone(), DisconnectReason::ConnectionClosed);
    }
    marked.extend(state.departures.take());
    let mut remaining = HashSet::new();
    handle.with_all_clients(|id| {
        remaining.insert(id);
    });
    if !remaining.is_empty() || !all.is_subset(&marked) {
        record(&mut result, Err("退出时客户未完全标记".into()));
    }
    // 锁版 Rust 后端对已标记者在读请求前报 PIPE，并在返回前全局清理。
    // 优先点名本轮活客；若只剩隐藏客户，仍须从实际占槽的完整身份中选择。
    let target = live.iter().chain(marked.iter()).find(|id| {
        marked.contains(*id)
            && !remaining.contains(*id)
            && handle.get_client_data((*id).clone()).is_ok()
    });
    if let Some(id) = target {
        #[cfg(test)]
        state.exit_trace.targeted.push(id.clone());
        let dispatch = display.backend().dispatch_single_client(state, id.clone());
        record(&mut result, check_dispatch(dispatch));
    }
    // 即使定向派发报错也核对真实 destroyed 链，不用 prune 修补缺失的销毁回调。
    record(&mut result, state.finish_removals().map_err(Into::into));
    state.flush_content_pointer();
    all.extend(marked);
    all.extend(state.departures.take());
    let mut listed = false;
    handle.with_all_clients(|_| listed = true);
    if listed {
        record(&mut result, Err("退出时 Wayland 客户仍可枚举".into()));
    }
    for id in all {
        if handle.get_client_data(id.clone()).is_ok() {
            record(
                &mut result,
                Err(format!("退出时 Wayland 客户仍在表: {id:?}").into()),
            );
        }
    }
    if !state.windows.is_empty()
        || !state.surface_to_window.is_empty()
        || !state.toplevel_to_window.is_empty()
        || state.cut_gate.is_some()
        || state.tail.is_some()
        || state.retarget_after_dispatch
        || state.core.registry.records().iter().any(|w| w.alive)
        || state.core.compositor.focus.window.is_some()
        || state
            .core
            .compositor
            .workspaces
            .iter()
            .any(|ws| !ws.window_ids().is_empty())
        || state
            .seat
            .get_keyboard()
            .and_then(|k| k.current_focus())
            .is_some()
        || state
            .seat
            .get_pointer()
            .and_then(|p| p.current_focus())
            .is_some()
    {
        record(&mut result, Err("退出时窗口、焦点或清退批次未结清".into()));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_marked_pipe_is_expected() {
        assert!(check_dispatch(Err(io::Error::from_raw_os_error(32))).is_ok());
        assert!(check_dispatch(Err(io::ErrorKind::BrokenPipe.into())).is_err());
        assert!(check_dispatch(Err(io::Error::from_raw_os_error(104))).is_err());
        assert!(check_dispatch(Ok(0)).is_err());
        assert!(check_dispatch(Ok(1)).is_err());
    }
}
