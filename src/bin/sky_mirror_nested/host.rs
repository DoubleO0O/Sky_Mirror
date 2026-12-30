//! 宿主只负责唤醒与 Winit 事件。退出后不能再次泵送窗口或提交帧。
use smithay::{
    backend::{
        input::{Event as _, InputEvent},
        winit::{WinitEvent, WinitEventLoop},
    },
    reexports::{
        calloop::{self, EventSource, Poll, PostAction, Readiness, Token, TokenFactory},
        winit::platform::pump_events::PumpStatus,
    },
    utils::{Clock, Monotonic},
};
use std::{cell::Cell, rc::Rc};

/// 仅供静止指针重命中。队列发布首项，回调期间改为当前项，空闲才读宿主同源钟。
#[derive(Clone)]
pub(super) struct RetargetTime {
    active: Rc<Cell<Option<u32>>>,
    now: fn() -> u32,
}

impl Default for RetargetTime {
    fn default() -> Self {
        Self::new(|| Clock::<Monotonic>::new().now().as_millis())
    }
}

impl RetargetTime {
    pub(super) fn new(now: fn() -> u32) -> Self {
        Self {
            active: Rc::default(),
            now,
        }
    }

    pub(super) fn millis(&self) -> u32 {
        self.active.get().unwrap_or_else(self.now)
    }

    pub(super) fn queue(&self) -> HostQueue {
        HostQueue {
            time: self.clone(),
            pending: Vec::new(),
            exit: None,
        }
    }
}

// Winit 在 pump 内已给这些输入打戳。其他事件在各自入队时采样，不能借用旧队首。
fn input_time(event: &WinitEvent) -> Option<u32> {
    let WinitEvent::Input(input) = event else {
        return None;
    };
    Some(match input {
        InputEvent::Keyboard { event } => event.time_msec(),
        InputEvent::PointerMotionAbsolute { event } => event.time_msec(),
        InputEvent::PointerButton { event } => event.time_msec(),
        InputEvent::PointerAxis { event } => event.time_msec(),
        InputEvent::TouchDown { event } => event.time_msec(),
        InputEvent::TouchMotion { event } => event.time_msec(),
        InputEvent::TouchUp { event } => event.time_msec(),
        InputEvent::TouchCancel { event } => event.time_msec(),
        _ => return None,
    })
}

/// Smithay 0.7 的默认事件源不会上报 PumpStatus::Exit。
/// 只委托它注册底层描述符，所有泵送都在这里检查返回值。
pub(super) struct HostEvents {
    inner: WinitEventLoop,
    queue: HostQueue,
    wake: Option<Token>,
}

pub(super) struct HostQueue {
    pending: Vec<(WinitEvent, u32)>,
    time: RetargetTime,
    exit: Option<i32>,
}

impl HostEvents {
    pub(super) fn new(inner: WinitEventLoop, time: &RetargetTime) -> Self {
        Self {
            inner,
            queue: time.queue(),
            wake: None,
        }
    }
}

fn winit_pump(inner: &mut WinitEventLoop) -> impl FnOnce(&mut HostQueue) -> PumpStatus {
    move |queue| inner.dispatch_new_events(|event| queue.push(event))
}

impl HostQueue {
    fn discard(&mut self) {
        self.time.active.set(None);
        self.pending.clear();
    }

    pub(super) fn push(&mut self, event: WinitEvent) {
        if matches!(event, WinitEvent::CloseRequested) {
            self.exit = Some(0);
        } else {
            // Wayland 下 Winit 可能先发 CloseRequested，再发同批已排队的输入。
            // 正常关闭以本批结束为界。exit 标志禁止下一次泵送。
            let stamp = input_time(&event);
            self.enqueue(event, stamp);
        }
    }

    fn enqueue(&mut self, event: WinitEvent, stamp: Option<u32>) {
        let stamp = stamp.unwrap_or_else(self.time.now);
        if self.pending.is_empty() {
            self.time.active.set(Some(stamp));
        }
        self.pending.push((event, stamp));
    }

    /// 仅在尚未退出时泵送，返回是否需要唤醒派发。
    pub(super) fn pump(&mut self, source: impl FnOnce(&mut Self) -> PumpStatus) -> bool {
        if self.exit.is_none() {
            let batch = Batch(self);
            if let PumpStatus::Exit(code) = source(batch.0) {
                batch.0.exit = Some(code);
                if code != 0 {
                    // before_sleep 后可能先处理另一事件源，不得再借用作废的队首。
                    batch.0.discard();
                }
            }
        }
        !self.pending.is_empty() || self.exit.is_some()
    }

    pub(super) fn dispatch(
        &mut self,
        wake: bool,
        source: impl FnOnce(&mut Self) -> PumpStatus,
        mut callback: impl FnMut(WinitEvent),
    ) -> std::io::Result<PostAction> {
        if !wake {
            self.pump(source);
        }
        if let Some(code) = self.exit.filter(|&code| code != 0) {
            return Err(std::io::Error::other(format!(
                "宿主事件循环异常退出，状态码 {code}"
            )));
        }
        {
            let batch = Batch(self);
            for (event, stamp) in batch.0.pending.drain(..) {
                batch.0.time.active.set(Some(stamp));
                callback(event);
            }
        }
        self.time.active.set(None);
        // 正常关闭要先应用之前的命令，保证会话快照记录最后一次布局选择。
        if self.exit.is_some() {
            callback(WinitEvent::CloseRequested);
            return Ok(PostAction::Remove);
        }
        Ok(PostAction::Continue)
    }
}

// 泵送或回调展开时，外部仍持有时间读端。不能等到事件源销毁才清理。
struct Batch<'a>(&'a mut HostQueue);

impl Drop for Batch<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.discard();
        }
    }
}

impl Drop for HostQueue {
    fn drop(&mut self) {
        self.time.active.set(None);
    }
}

impl EventSource for HostEvents {
    type Event = WinitEvent;
    type Metadata = ();
    type Ret = ();
    type Error = std::io::Error;

    const NEEDS_EXTRA_LIFECYCLE_EVENTS: bool = true;

    fn before_sleep(&mut self) -> calloop::Result<Option<(Readiness, Token)>> {
        // EGL 也可能已读走宿主连接的数据；先排空 Winit 内部队列再阻塞。
        let ready = self.queue.pump(winit_pump(&mut self.inner));
        Ok(self
            .wake
            .filter(|_| ready)
            .map(|token| (Readiness::EMPTY, token)))
    }

    fn process_events<F>(
        &mut self,
        _: Readiness,
        token: Token,
        mut callback: F,
    ) -> std::io::Result<PostAction>
    where
        F: FnMut(WinitEvent, &mut ()),
    {
        self.queue.dispatch(
            Some(token) == self.wake,
            winit_pump(&mut self.inner),
            |event| callback(event, &mut ()),
        )
    }

    fn register(&mut self, poll: &mut Poll, tokens: &mut TokenFactory) -> calloop::Result<()> {
        self.wake = Some(tokens.token());
        self.inner.register(poll, tokens)
    }

    fn reregister(&mut self, poll: &mut Poll, tokens: &mut TokenFactory) -> calloop::Result<()> {
        self.inner.unregister(poll)?;
        self.register(poll, tokens)
    }

    fn unregister(&mut self, poll: &mut Poll) -> calloop::Result<()> {
        self.wake = None;
        self.queue.discard();
        self.inner.unregister(poll)
    }
}

#[cfg(test)]
#[path = "host_tests.rs"]
pub(super) mod tests;
