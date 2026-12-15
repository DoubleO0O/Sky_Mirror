//! 宿主只负责唤醒与 Winit 事件。退出后不能再次泵送窗口或提交帧。
use smithay::{
    backend::winit::{WinitEvent, WinitEventLoop},
    reexports::{
        calloop::{self, EventSource, Poll, PostAction, Readiness, Token, TokenFactory},
        winit::platform::pump_events::PumpStatus,
    },
};

/// Smithay 0.7 的默认事件源不会上报 PumpStatus::Exit。
/// 只委托它注册底层描述符，所有泵送都在这里检查返回值。
pub(super) struct HostEvents {
    inner: WinitEventLoop,
    pending: Vec<WinitEvent>,
    wake: Option<Token>,
    exit: Option<i32>,
}

impl HostEvents {
    pub(super) fn new(inner: WinitEventLoop) -> Self {
        Self {
            inner,
            pending: Vec::new(),
            wake: None,
            exit: None,
        }
    }

    fn pump(&mut self) {
        if self.exit.is_some() {
            return;
        }
        let status = self.inner.dispatch_new_events(|event| {
            if matches!(event, WinitEvent::CloseRequested) {
                self.exit = Some(0);
            } else {
                // Wayland 下 Winit 可能先发 CloseRequested，再发同批已排队的输入。
                // 正常关闭以本批结束为界。exit 标志禁止下一次泵送。
                self.pending.push(event);
            }
        });
        if let PumpStatus::Exit(code) = status {
            self.exit = Some(code);
        }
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
        self.pump();
        Ok(self
            .wake
            .filter(|_| !self.pending.is_empty() || self.exit.is_some())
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
        if Some(token) != self.wake {
            self.pump();
        }
        if let Some(code) = self.exit.filter(|&code| code != 0) {
            return Err(std::io::Error::other(format!(
                "宿主事件循环异常退出，状态码 {code}"
            )));
        }
        for event in self.pending.drain(..) {
            callback(event, &mut ());
        }
        // 正常关闭要先应用之前的命令，保证会话快照记录最后一次布局选择。
        if self.exit.is_some() {
            callback(WinitEvent::CloseRequested, &mut ());
            return Ok(PostAction::Remove);
        }
        Ok(PostAction::Continue)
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
        self.inner.unregister(poll)
    }
}
