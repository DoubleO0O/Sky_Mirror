//! 独立会话的 libinput 注册入口。在交付输入前，单独分发可能随读取到达的席位通知。
//! 不复制设备、不保留子 token、不在 calloop 之外额外读取。
use super::{Batch, DirectEvent, Duration, EventLoop, LoopHandle, RegistrationToken, io};
use smithay::reexports::calloop::{
    self, EventSource, Poll, PostAction, Readiness, Token, TokenFactory,
};

/// 一次 settle 内的短期状态。控制源失败和正常返回都要复位，不跨越租约。
#[derive(Default)]
pub(super) enum Intake {
    #[default]
    Idle,
    Read,
    Failed(io::Error),
    ControlOnly,
}

impl Batch {
    /// 先按原有等待预算分发两轮。输入处理期间 seat fd 也可能变为就绪，
    /// 需要在最后一次读取之后，另给 fd 和通知 channel 各一次零超时分发。
    pub(super) fn settle(
        &mut self,
        events: &mut EventLoop<'_, Self>,
        timeout: Duration,
    ) -> io::Result<()> {
        let result = self.pump_pair(events, timeout);
        let intake = std::mem::take(&mut self.intake);
        result?;
        // 上轮留下的待交付输入也受本轮席位通知约束。DRM 拒绝访问只表示
        // 需要冻结并等待确认，不能据此认定输入的旧租约已经撤销。
        if self.paused || self.removed || (matches!(intake, Intake::Idle) && self.events.is_empty())
        {
            return Ok(());
        }

        // 只在这两轮跳过输入读取，控制源仍可报告失权和错误。
        // 这只复核已就绪的两跳通知，不能预测随后到达的撤权。
        self.intake = Intake::ControlOnly;
        let checked = self.pump_pair(events, Duration::ZERO);
        self.intake = Intake::Idle;
        checked?;
        if !self.paused
            && !self.removed
            && let Intake::Failed(error) = intake
        {
            return Err(error);
        }
        Ok(())
    }
}

/// 只用于单一、水平触发、无需额外生命周期回调的 Smithay 输入源。
/// ActiveSeat 持有注册令牌，停止时仍先注销该源，再挂起 libinput。
/// 内部注册关系始终由原源持有，原样传回本次 readiness 与 token。
pub(super) fn register<'l, S, F>(
    handle: &LoopHandle<'l, Batch>,
    source: S,
    mut collect: F,
) -> calloop::Result<RegistrationToken>
where
    S: EventSource<Error = io::Error> + 'l,
    F: FnMut(S::Event, &mut S::Metadata, &mut Vec<DirectEvent>) -> S::Ret + 'l,
{
    // 此适配器只转发注册和实际分发。上游若增加睡眠前后回调，必须先适配再注册。
    const {
        assert!(!S::NEEDS_EXTRA_LIFECYCLE_EVENTS);
    }
    // 错误属于这次注册。换一个 Batch 不得重新读取同一代故障设备。
    let mut failed: Option<(io::ErrorKind, Option<i32>)> = None;
    handle
        .insert_source(LevelInput(source), move |(ready, token), input, batch| {
            if matches!(batch.intake, Intake::ControlOnly | Intake::Failed(_))
                || batch.lease_invalidated()
            {
                // 不消费新数据，水平触发会在下次正常轮询时再次就绪。
                return PostAction::Continue;
            }
            if let Some((kind, errno)) = failed {
                let error = match errno {
                    Some(code) => io::Error::from_raw_os_error(code),
                    None => io::Error::from(kind),
                };
                batch.intake = Intake::Failed(error);
                return PostAction::Continue;
            }
            batch.intake = Intake::Read;
            match input.process_events(ready, token, |event, meta| {
                collect(event, meta, &mut batch.events)
            }) {
                Ok(action) => action,
                Err(error) => {
                    // 仅暂存这个输入源的第一次错误。其它源的错误由 calloop 原样上报。
                    failed = Some((error.kind(), error.raw_os_error()));
                    batch.intake = Intake::Failed(error);
                    PostAction::Continue
                }
            }
        })
        .map_err(|e| e.error)
}

/// calloop 只把 Batch 交给注册回调。这里让唯一的私有回调先检查是否允许
/// 读取，再就地分发。回调不能替换已注册的源，也不能把借用带出本次调用。
struct LevelInput<S>(S);

impl<S: EventSource<Error = io::Error>> EventSource for LevelInput<S> {
    type Event = (Readiness, Token);
    type Metadata = S;
    type Ret = PostAction;
    type Error = io::Error;

    fn process_events<F>(
        &mut self,
        ready: Readiness,
        token: Token,
        mut callback: F,
    ) -> io::Result<PostAction>
    where
        F: FnMut(Self::Event, &mut S) -> PostAction,
    {
        Ok(callback((ready, token), &mut self.0))
    }

    fn register(&mut self, poll: &mut Poll, factory: &mut TokenFactory) -> calloop::Result<()> {
        self.0.register(poll, factory)
    }

    fn reregister(&mut self, poll: &mut Poll, factory: &mut TokenFactory) -> calloop::Result<()> {
        self.0.reregister(poll, factory)
    }

    fn unregister(&mut self, poll: &mut Poll) -> calloop::Result<()> {
        self.0.unregister(poll)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::reexports::calloop::{Interest, Mode, generic::Generic, ping::make_ping};
    use std::{
        cell::Cell,
        io::{Read, Write},
        os::unix::net::UnixStream,
        rc::Rc,
    };

    fn socket() -> (UnixStream, UnixStream) {
        let (rx, tx) = UnixStream::pair().unwrap();
        rx.set_nonblocking(true).unwrap();
        tx.set_nonblocking(true).unwrap();
        (rx, tx)
    }

    fn read_byte(mut wire: &UnixStream) -> io::Result<u8> {
        let mut data = [0];
        wire.read_exact(&mut data)?;
        Ok(data[0])
    }

    #[derive(Debug, Copy, Clone)]
    enum Entry {
        Paint,
        Copy,
        Finish,
    }

    /// 真实 calloop，非阻塞字节流代替水平触发输入。两个独立 fd 模拟席位通知的两跳。
    /// trigger 为零时已有暂存标记，第一轮其他事件才触发通知，本轮没有新键。
    fn deliver(entry: Entry, trigger: usize, revoke: bool) {
        let mut ev = EventLoop::<Batch>::try_new().unwrap();
        let h = ev.handle();
        let (notify, seat) = make_ping().unwrap();
        let (relay, pause) = make_ping().unwrap();
        let hops = Rc::new(Cell::new(0));
        let observer = hops.clone();
        let first = h
            .insert_source(seat, move |_, _, _| {
                assert_eq!(observer.replace(1), 0);
                relay.ping();
            })
            .unwrap();
        let observer = hops.clone();
        let second = h
            .insert_source(pause, move |_, _, batch| {
                assert_eq!(observer.replace(2), 1);
                batch.paused |= revoke;
            })
            .unwrap();

        let mut pending = Batch::default();
        let (rx, mut tx) = socket();
        let reads = Rc::new(Cell::new(0));
        let source = if trigger == 0 {
            pending.events.push(DirectEvent::Redraw);
            let (start, control) = make_ping().unwrap();
            let token = h
                .insert_source(control, move |_, _, _| notify.ping())
                .unwrap();
            start.ping();
            token
        } else {
            tx.write_all(&b"ab"[..trigger]).unwrap();
            let count = reads.clone();
            register(
                &h,
                Generic::new(rx, Interest::READ, Mode::Level),
                move |_, wire, queue| {
                    let n = count.get();
                    assert_eq!(read_byte(wire)?, b"ab"[n]);
                    count.set(n + 1);
                    queue.push(DirectEvent::Redraw);
                    if n + 1 == trigger {
                        notify.ping();
                    }
                    Ok(PostAction::Continue)
                },
            )
            .unwrap()
        };
        let mut offered = 0;
        match entry {
            Entry::Paint => {
                pending.settle(&mut ev, Duration::ZERO).unwrap();
                if pending.may_submit() {
                    offered = pending.events.len();
                }
            }
            Entry::Copy => {
                let accepted = pending
                    .copy_checkpoint(&mut ev, || true, true, &mut |events| {
                        offered += events.len();
                        events.clear();
                        Ok(())
                    })
                    .unwrap();
                assert_eq!(accepted, !revoke);
            }
            Entry::Finish => {
                pending = pending.finish(&mut ev, Duration::ZERO).unwrap();
                offered = pending.events.len();
            }
        }
        for token in [source, first, second] {
            h.remove(token);
        }
        // 旧逻辑只分发两轮，生产者在读取期间通知会来不及撤销本批输入。
        assert_eq!(reads.get(), trigger);
        assert_eq!(
            (hops.get(), pending.paused, offered),
            (2, revoke, if revoke { 0 } else { trigger.max(1) }),
            "{entry:?}, trigger={trigger}"
        );
    }

    #[test]
    fn pause_during_either_read_precedes_delivery() {
        for entry in [Entry::Paint, Entry::Copy, Entry::Finish] {
            for trigger in [1, 2] {
                deliver(entry, trigger, true);
            }
        }
    }

    #[test]
    fn pending_events_also_require_a_current_lease() {
        for entry in [Entry::Paint, Entry::Copy, Entry::Finish] {
            deliver(entry, 0, true);
        }
    }

    #[test]
    fn live_batches_are_delivered_once() {
        for entry in [Entry::Paint, Entry::Copy, Entry::Finish] {
            for trigger in 0..=2 {
                deliver(entry, trigger, false);
            }
        }
    }

    #[test]
    fn control_pass_leaves_later_input_readable() {
        // 每轮只读一条。复核不能消费 c、d，也不能使它们失去下次唤醒。
        let mut ev = EventLoop::<Batch>::try_new().unwrap();
        let (rx, mut tx) = socket();
        tx.write_all(b"abcd").unwrap();
        let mut iter = b"abcd".iter();
        let token = register(
            &ev.handle(),
            Generic::new(rx, Interest::READ, Mode::Level),
            move |_, wire, queue| {
                assert_eq!(read_byte(wire)?, *iter.next().unwrap());
                queue.push(DirectEvent::Redraw);
                Ok(PostAction::Continue)
            },
        )
        .unwrap();
        for n in [2, 2, 0] {
            assert_eq!(
                Batch::dispatch(&mut ev, Duration::ZERO)
                    .unwrap()
                    .events
                    .len(),
                n
            );
        }
        ev.handle().remove(token);
    }

    // 输入源没有生成窗口事件。第二次读取期间才触发 DRM 拒绝和可选的暂停。
    // 回调出错后仍要处理控制源，但不允许用同一注册继续读取或吞掉活动设备的错误。
    fn failure(deny: bool, revoke: bool, control_error: bool, input_error: bool) {
        let mut ev = EventLoop::<Batch>::try_new().unwrap();
        let h = ev.handle();
        let (notify, seat) = make_ping().unwrap();
        let (ctrl, mut relay) = socket();
        let first = h
            .insert_source(seat, move |_, _, batch| {
                if deny {
                    batch.output_error = Some(io::Error::from_raw_os_error(libc::EACCES));
                }
                relay.write_all(b"!").unwrap();
            })
            .unwrap();
        let second = h
            .insert_source(
                Generic::new(ctrl, Interest::READ, Mode::Level),
                move |_, wire, batch| {
                    assert_eq!(read_byte(wire)?, b'!');
                    batch.paused |= revoke;
                    if control_error {
                        return Err(io::Error::other("control failure"));
                    }
                    Ok(PostAction::Continue)
                },
            )
            .unwrap();
        let (rx, mut tx) = socket();
        let remaining = rx.try_clone().unwrap();
        tx.write_all(b"abc").unwrap();
        let token = register(
            &h,
            Generic::new(rx, Interest::READ, Mode::Level),
            move |_, wire, _| {
                match read_byte(wire)? {
                    b'a' => {}
                    b'b' => {
                        notify.ping();
                        if input_error {
                            return Err(io::Error::from_raw_os_error(libc::EIO));
                        }
                    }
                    _ => panic!("复核或故障注册不应继续读取"),
                }
                Ok(PostAction::Continue)
            },
        )
        .unwrap();
        let mut batch = Batch::default();
        let result = batch.settle(&mut ev, Duration::ZERO);
        assert_eq!(batch.paused, revoke);
        assert_eq!(
            batch
                .output_error
                .as_ref()
                .and_then(io::Error::raw_os_error),
            deny.then_some(libc::EACCES)
        );
        if control_error {
            assert!(format!("{:?}", result.unwrap_err()).contains("control failure"));
        } else if input_error && !revoke {
            assert_eq!(result.unwrap_err().raw_os_error(), Some(libc::EIO));
            let err = Batch::default()
                .settle(&mut ev, Duration::ZERO)
                .unwrap_err();
            assert_eq!(err.raw_os_error(), Some(libc::EIO));
        } else {
            result.unwrap();
        }
        for t in [token, first, second] {
            h.remove(t);
        }
        assert_eq!(read_byte(&remaining).unwrap(), b'c');
    }

    #[test]
    fn input_errors_need_confirmed_revocation_to_be_retired() {
        for deny in [false, true] {
            failure(deny, false, false, true);
            failure(deny, true, false, true);
        }
    }

    #[test]
    fn control_errors_survive_input_failure_and_revocation() {
        failure(false, true, true, true);
        failure(false, true, true, false);
    }

    #[test]
    fn a_read_without_window_events_still_checks_the_seat() {
        failure(false, true, false, false);
    }
}
