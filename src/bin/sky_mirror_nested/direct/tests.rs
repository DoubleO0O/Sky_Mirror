//! 覆盖内存布局、提交次序和设备边界，不打开 seat、输入设备或图形会话。

use super::super::{
    Batch, DirectEvent, PAUSE_GRACE, SeatAccess, SeatStep, configure_device, retry_acquisition,
    supports_exit, wait_readable,
};
use super::{
    FLIP_TIMEOUT, FrameState, OutputTarget, ScanPages, copy_rows, mode_millihz,
    retain_scan_mapping, scan_span,
};
use smithay::backend::libinput::LibinputSessionInterface;
use smithay::reexports::{
    calloop::{EventLoop, channel},
    drm::control::ModeFlags,
    input::Libinput,
    rustix::{
        event::{PollFd, PollFlags},
        io::{Errno, FdFlags, fcntl_getfd, fcntl_setfd},
    },
    wayland_server::Display,
};
use std::{
    io::{self, Read, Write},
    num::NonZeroU32,
    os::unix::net::UnixStream,
    sync::Arc,
    time::{Duration, Instant},
};

#[test]
fn kms_clock_keeps_fractional_refresh_and_scan_modifiers() {
    // 1080p 时序基线分别为 60Hz 和约 59.94Hz，整数 Hz 字段不能区分两者。
    let hz = |clock, flags, vscan| mode_millihz(clock, 2200, 1125, flags, vscan);
    assert_eq!(hz(148_500, ModeFlags::empty(), 0), Some(60_000));
    assert_eq!(hz(148_352, ModeFlags::empty(), 1), Some(59_940));
    assert_eq!(hz(74_176, ModeFlags::INTERLACE, 1), Some(59_940));
    assert_eq!(hz(148_500, ModeFlags::DBLSCAN, 1), Some(30_000));
    assert_eq!(
        hz(148_500, ModeFlags::INTERLACE | ModeFlags::DBLSCAN, 3),
        Some(20_000)
    );
}

#[test]
fn missing_or_unrepresentable_kms_timings_are_unknown() {
    // 缺失时序、零速率和不可表示的异常模式都不能伪造一个默认刷新率。
    for (clock, htotal, vtotal) in [
        (0, 2200, 1125),
        (148_500, 0, 1125),
        (148_500, 2200, 0),
        (u32::MAX, 1, 1),
    ] {
        assert_eq!(
            mode_millihz(clock, htotal, vtotal, ModeFlags::empty(), 1),
            None
        );
    }
}

#[test]
fn polling_leaves_seat_and_wayland_work_for_their_respective_owners() {
    // calloop 队列和本地 Wayland display 均使用真实 fd。匿名 socket 模拟监听源，
    // 不占用用户桌面的名称、不写文件，也不连接任何现有会话。
    let mut events = EventLoop::<Batch>::try_new().unwrap();
    let (send, source) = channel::channel();
    events
        .handle()
        .insert_source(source, |_, _, batch| batch.changed = true)
        .unwrap();
    let mut display = Display::<()>::new().unwrap();
    let (peer, stream) = UnixStream::pair().unwrap();
    display
        .handle()
        .insert_client(stream, Arc::new(()))
        .unwrap();
    let (mut listener, mut writer) = UnixStream::pair().unwrap();
    send.send(()).unwrap();
    drop(peer);
    writer.write_all(&[1]).unwrap();
    let mut sources = [
        PollFd::new(&events, PollFlags::IN),
        PollFd::new(&display, PollFlags::IN),
        PollFd::new(&listener, PollFlags::IN),
    ];
    wait_readable(&mut sources, Duration::ZERO).unwrap();
    assert!(
        sources
            .iter()
            .all(|fd| fd.revents().contains(PollFlags::IN))
    );
    // 同步等待只观察就绪状态。每个 owner 都能继续消费自己的消息。
    assert!(
        Batch::dispatch(&mut events, Duration::ZERO)
            .unwrap()
            .changed
    );
    display.dispatch_clients(&mut ()).unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut data = [0];
    listener.read_exact(&mut data).unwrap();
    assert_eq!(data, [1]);
}

#[test]
fn a_keyboard_must_offer_the_whole_session_exit_chord() {
    // 使用 evdev 键码覆盖左右修饰键、仅有媒体键和缺少一种修饰键的设备。
    for keys in [[1, 42, 56], [1, 54, 100], [1, 42, 100], [1, 54, 56]] {
        assert!(supports_exit(|key| keys.contains(&key)));
    }
    for keys in [[116, 113, 114], [1, 42, 54], [1, 56, 100], [28, 42, 56]] {
        assert!(!supports_exit(|key| keys.contains(&key)));
    }
}

#[test]
fn an_empty_libinput_queue_cannot_pass_the_first_modeset_gate() {
    // path context 没有自动枚举，且空 Session 拒绝所有设备。已到期时仍取一次初始队列，
    // 然后必须以超时返回，不等待宿主的输入或真实时钟推进。
    let mut input = Libinput::new_from_path(LibinputSessionInterface::from(()));
    let mut events = EventLoop::try_new().unwrap();
    let error = SeatAccess::wait(&mut input, &mut events, || true, Instant::now())
        .err()
        .expect("no input device was added");
    assert_eq!(
        error.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::TimedOut
    );
    assert!(error.to_string().contains("Alt+Shift+Esc"));
}

#[test]
fn a_second_pause_during_keyboard_enumeration_is_recoverable() {
    // 用无设备的本地 libinput context 模拟恢复中再次失权。最后一次 Enable
    // 可能已在同批把 active 恢复为 true，仍不能使用刚才的半初始化设备。
    for (paused, active) in [(true, false), (true, true), (false, false)] {
        let mut input = Libinput::new_from_path(LibinputSessionInterface::from(()));
        let mut events = EventLoop::<Batch>::try_new().unwrap();
        let (notify, source) = channel::channel();
        events
            .handle()
            .insert_source(source, move |_, _, batch| batch.paused = paused)
            .unwrap();
        notify.send(()).unwrap();
        let attempt = SeatAccess::wait(&mut input, &mut events, || active, Instant::now());
        assert!(
            matches!(attempt, Ok(None)),
            "再次暂停应放弃候选设备并保留会话"
        );
    }
}

#[test]
fn unplug_while_acquiring_is_fatal_even_if_a_pause_is_also_queued() {
    // 实际节点移除不能因为同批 Pause 被误判为可以重试的短暂撤权。
    let mut input = Libinput::new_from_path(LibinputSessionInterface::from(()));
    let mut events = EventLoop::<Batch>::try_new().unwrap();
    let (notify, source) = channel::channel();
    events
        .handle()
        .insert_source(source, |_, _, batch| {
            batch.removed = true;
            batch.paused = true;
        })
        .unwrap();
    notify.send(()).unwrap();
    let error = SeatAccess::wait(&mut input, &mut events, || false, Instant::now())
        .err()
        .expect("原 DRM 主节点已移除");
    assert_eq!(
        error.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::NotConnected
    );
}

#[test]
fn repeated_activation_defers_reopen_without_extending_the_budget() {
    // 重新失权应立即退还主循环。Pause 与 Enable 同批时等待退避，持续波动也有截止时间。
    let mut events = EventLoop::<Batch>::try_new().unwrap();
    assert!(!retry_acquisition(&mut events, || false, true, Instant::now()).unwrap());
    let now = Instant::now();
    assert!(retry_acquisition(&mut events, || true, true, now + Duration::from_secs(1)).unwrap());
    assert!(now.elapsed() >= Duration::from_millis(40));
    let expired = retry_acquisition(&mut events, || true, true, now).unwrap_err();
    assert_eq!(
        expired.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::TimedOut
    );
}

#[test]
fn drm_denied_before_input_loss_wakes_for_one_pause_and_never_claims_a_frame() {
    // 模拟 present 返回权限错误。首轮必须立即醒来，即使还没有键盘移除或真实 Pause。
    let now = Instant::now();
    let mut access = SeatAccess::default();
    assert_eq!(access.observe_drm(Ok(()), now).unwrap(), Some(()));
    let denied = io::Error::from_raw_os_error(Errno::ACCESS.raw_os_error());
    assert_eq!(access.observe_drm::<()>(Err(denied), now).unwrap(), None);
    assert_eq!(access.pause_wait(now), Some(Duration::ZERO));
    let mut batch = Batch {
        events: vec![DirectEvent::Presented],
        flipped: true,
        ..Batch::default()
    };
    assert_eq!(
        access.check(&mut batch, true, now).unwrap(),
        SeatStep::AwaitPause
    );
    assert!(matches!(batch.events.as_slice(), [DirectEvent::Pause]));
    assert!(!batch.flipped);
    assert_eq!(access.pause_wait(now), Some(PAUSE_GRACE));
    let mut confirmed = Batch {
        paused: true,
        ..Batch::default()
    };
    assert_eq!(
        access
            .check(&mut confirmed, true, now + PAUSE_GRACE)
            .unwrap(),
        SeatStep::Revoke
    );
    assert!(confirmed.events.is_empty());
}

#[test]
fn immediate_confirmation_after_a_denied_submit_does_not_lose_the_pause() {
    // 提交失败到下一轮之间可能已经完成整个 VT 往返，仍需先通知旧会话撤销焦点和回调。
    let mut access = SeatAccess::default();
    let now = Instant::now();
    access
        .observe_drm::<()>(Err(Errno::PERM.into()), now)
        .unwrap();
    let mut batch = Batch {
        paused: true,
        ..Batch::default()
    };
    assert_eq!(
        access.check(&mut batch, true, now).unwrap(),
        SeatStep::Revoke
    );
    assert!(matches!(batch.events.as_slice(), [DirectEvent::Pause]));
}

#[test]
fn a_drm_denial_without_a_pause_preserves_the_original_errno() {
    // 即使键盘也在同批消失，未获撤权确认时仍应返回最初的 DRM 权限错误。
    for errno in [Errno::ACCESS, Errno::PERM] {
        let now = Instant::now();
        let mut keyboards = SeatAccess::default();
        let mut batch = Batch {
            output_error: Some(io::Error::from_raw_os_error(errno.raw_os_error())),
            ..Batch::default()
        };
        // 若结帧前出错，析构路径也必须认出已失效的旧租约。
        assert!(batch.lease_invalidated());
        assert_eq!(
            keyboards.check(&mut batch, true, now).unwrap(),
            SeatStep::AwaitPause
        );
        let error = keyboards
            .check(&mut Batch::default(), true, now + PAUSE_GRACE)
            .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(errno.raw_os_error()));
    }
}

#[test]
fn ordinary_drm_errors_are_not_misclassified_as_vt_switches() {
    // 不依赖错误文案或宽泛的 PermissionDenied 分类，真实故障不能延迟一秒才暴露。
    for error in [
        io::Error::from_raw_os_error(Errno::IO.raw_os_error()),
        io::Error::from_raw_os_error(Errno::NODEV.raw_os_error()),
        io::Error::from_raw_os_error(Errno::INVAL.raw_os_error()),
        io::Error::new(io::ErrorKind::PermissionDenied, "no kernel errno"),
    ] {
        let expected = (error.kind(), error.raw_os_error());
        let mut batch = Batch {
            output_error: Some(error),
            ..Batch::default()
        };
        assert!(!batch.lease_invalidated());
        let error = SeatAccess::default()
            .check(&mut batch, true, Instant::now())
            .unwrap_err();
        assert_eq!((error.kind(), error.raw_os_error()), expected);
    }
}

#[test]
fn keyboard_loss_can_precede_a_later_libseat_pause_batch() {
    // 按实际 VT 切换的顺序分两次投递。首批最后一个输入设备已经消失，
    // 下一批 libseat 才确认暂停，不能在两者之间结束登录会话。
    let mut events = EventLoop::<Batch>::try_new().unwrap();
    let (notify, source) = channel::channel();
    events
        .handle()
        .insert_source(source, |_, _, batch| batch.paused = true)
        .unwrap();
    let mut keyboards = SeatAccess::default();
    let mut first = Batch::dispatch(&mut events, Duration::ZERO).unwrap();
    first.events.push(DirectEvent::Redraw);
    first.flipped = true;
    assert!(!first.paused);
    let now = Instant::now();
    assert_eq!(
        keyboards.check(&mut first, true, now).unwrap(),
        SeatStep::AwaitPause
    );
    assert!(matches!(first.events.as_slice(), [DirectEvent::Pause]));
    assert!(!first.flipped && first.output_error.is_none());
    notify.send(()).unwrap();
    let mut next = Batch::dispatch(&mut events, Duration::ZERO).unwrap();
    assert!(next.paused);
    // 计时器和确认同时就绪时，真实撤权优先，不重复发 Pause，也不尝试正常退出还原。
    assert_eq!(
        keyboards
            .check(&mut next, false, now + PAUSE_GRACE)
            .unwrap(),
        SeatStep::Revoke
    );
    assert!(next.events.is_empty());
}

#[test]
fn keyboard_unplug_without_seat_pause_exits_at_the_original_deadline() {
    // 仍有授权但无法退出，后续噪声既不能刷延期，也不能把旧输入或翻页交给上层。
    let now = Instant::now();
    let mut keyboards = SeatAccess::default();
    let mut first = Batch::default();
    assert_eq!(
        keyboards.check(&mut first, true, now).unwrap(),
        SeatStep::AwaitPause
    );
    let mut late = Batch {
        events: vec![DirectEvent::Presented, DirectEvent::Redraw],
        flipped: true,
        changed: true,
        ..Batch::default()
    };
    assert_eq!(
        keyboards
            .check(&mut late, true, now + PAUSE_GRACE / 2)
            .unwrap(),
        SeatStep::AwaitPause
    );
    assert!(late.events.is_empty() && !late.flipped && !late.changed);
    assert_eq!(keyboards.pause_wait(now), Some(PAUSE_GRACE));
    let error = keyboards
        .check(&mut late, true, now + PAUSE_GRACE)
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::NotConnected);
    assert!(error.to_string().contains("Alt+Shift+Esc"));
}

#[test]
fn a_pause_followed_by_immediate_activation_still_revokes_the_old_lease() {
    // session.is_active 可能已被同批 Enable 改回 true，曾收到 Pause 就不能使用旧设备。
    let mut keyboards = SeatAccess::default();
    let mut batch = Batch {
        events: vec![DirectEvent::Presented],
        paused: true,
        flipped: true,
        ..Batch::default()
    };
    assert_eq!(
        keyboards.check(&mut batch, true, Instant::now()).unwrap(),
        SeatStep::Revoke
    );
    assert!(matches!(batch.events.as_slice(), [DirectEvent::Pause]));
    assert!(!batch.flipped);
    assert!(keyboards.pending.is_none());
}

#[test]
fn resume_rejects_a_different_connector_even_with_the_same_size() {
    // 相同显卡、相同模式也可能是另一根线。不能静默接管新出现的输出。
    let current = OutputTarget {
        connector: NonZeroU32::new(3).unwrap().into(),
        size: (1280, 720).into(),
    };
    assert!(current.accepts(current.connector, current.size));
    assert!(!current.accepts(current.connector, (1024, 768).into()));
    assert!(!current.accepts(NonZeroU32::new(4).unwrap().into(), current.size));
}

#[test]
fn device_flags_prevent_client_inheritance_even_when_open_flags_were_ignored() {
    // 用匿名 socket 模拟未带 CLOEXEC 的受管 fd，仅调整本测试拥有的描述符。
    let (fd, _peer) = UnixStream::pair().unwrap();
    fcntl_setfd(&fd, FdFlags::empty()).unwrap();
    configure_device(&fd).unwrap();
    assert!(fcntl_getfd(&fd).unwrap().contains(FdFlags::CLOEXEC));
}

#[test]
fn queued_pause_invalidates_the_same_batch_before_another_frame() {
    // 复现 libseat 的两级投递。第一路就绪后才写入第二路，旧翻页与重绘不得交付。
    let mut events = EventLoop::<Batch>::try_new().unwrap();
    let (notify, source) = channel::channel();
    let (disable, paused) = channel::channel();
    events
        .handle()
        .insert_source(source, move |_, _, batch| {
            batch.events.push(DirectEvent::Redraw);
            batch.flipped = true;
            disable.send(()).unwrap();
        })
        .unwrap();
    events
        .handle()
        .insert_source(paused, |_, _, batch| batch.paused = true)
        .unwrap();
    notify.send(()).unwrap();
    let batch = Batch::dispatch(&mut events, Duration::ZERO).unwrap();
    assert!(batch.paused);
    assert!(!batch.flipped && batch.events.is_empty());
}

#[test]
fn frame_pump_drains_in_order_and_rechecks_revocation_before_delivery() {
    // 用真实 calloop 通道模拟绘制时先后就绪的设备通知。若只在帧末分发，首个断言就失败。
    let mut events = EventLoop::<Batch>::try_new().unwrap();
    let (sender, source) = channel::channel();
    events
        .handle()
        .insert_source(source, |event, _, batch| {
            if let channel::Event::Msg(event) = event {
                batch.events.push(event);
            }
        })
        .unwrap();

    let mut pending = Batch::default();
    sender.send(DirectEvent::Redraw).unwrap();
    pending.pump(&mut events, Duration::ZERO).unwrap();
    assert!(matches!(pending.events.as_slice(), [DirectEvent::Redraw]));
    sender.send(DirectEvent::Presented).unwrap();
    let mut next = pending.finish(&mut events, Duration::ZERO).unwrap();
    assert!(matches!(
        next.events.as_slice(),
        [DirectEvent::Redraw, DirectEvent::Presented]
    ));

    // 已入队的输入同样不能跨越暂停，即使通知来自另一个事件源、稍后才被读到。
    let (pause, source) = channel::channel();
    events
        .handle()
        .insert_source(source, |_, _, batch| batch.paused = true)
        .unwrap();
    pause.send(()).unwrap();
    next.pump(&mut events, Duration::ZERO).unwrap();
    assert!(!next.may_submit());
    let stopped = next.finish(&mut events, Duration::ZERO).unwrap();
    assert!(stopped.paused && stopped.events.is_empty());
}

#[test]
fn old_flip_must_not_complete_a_new_submission() {
    // 提交前旧的完成标志只能归给旧帧。不能让后来提交的新帧继承这次翻页。
    let stale = Batch {
        flipped: true,
        ..Batch::default()
    };
    assert!(!stale.may_submit());
}

#[test]
fn copy_checkpoint_offers_the_read_batch_before_copy_and_does_not_replay_it() {
    // 真实通道驱动两轮检查。标记事件只验证检查点次序，普通键分类由会话夹具验证。
    let mut events = EventLoop::<Batch>::try_new().unwrap();
    let (sender, source) = channel::channel();
    events
        .handle()
        .insert_source(source, |event, _, batch| {
            if let channel::Event::Msg(event) = event {
                batch.events.push(event);
            }
        })
        .unwrap();
    let mut pending = Batch::default();
    sender.send(DirectEvent::Redraw).unwrap();
    let mut delivered = Vec::new();
    let mut offer = |batch: &mut Vec<DirectEvent>| {
        if delivered.is_empty() {
            sender.send(DirectEvent::Presented).unwrap();
        }
        delivered.append(batch);
        Ok(())
    };
    assert!(
        pending
            .copy_checkpoint(&mut events, || true, true, &mut offer)
            .unwrap()
    );
    assert!(
        matches!(delivered.as_slice(), [DirectEvent::Redraw]),
        "复制前没有交付已读的输入批次"
    );
    // 转发期间到达的第二批只收集，不在同一个检查点递归派发。
    assert!(matches!(
        pending.events.as_slice(),
        [DirectEvent::Presented]
    ));
    assert!(
        pending
            .copy_checkpoint(&mut events, || true, true, &mut |batch| {
                delivered.append(batch);
                Ok(())
            })
            .unwrap()
    );
    assert!(matches!(
        delivered.as_slice(),
        [DirectEvent::Redraw, DirectEvent::Presented]
    ));
    assert!(pending.events.is_empty());
}

#[test]
fn copy_checkpoint_cancels_on_a_pause_during_delivery() {
    // 模拟转发期间到达的两跳撤权。已发事件不重放，本次缓冲不能继续提交。
    let mut events = EventLoop::<Batch>::try_new().unwrap();
    let (notify, source) = channel::channel();
    let (pause, paused) = channel::channel();
    events
        .handle()
        .insert_source(source, move |_, _, _| pause.send(()).unwrap())
        .unwrap();
    events
        .handle()
        .insert_source(paused, |_, _, batch| batch.paused = true)
        .unwrap();
    let mut pending = Batch::default();
    pending.events.push(DirectEvent::Redraw);
    let ready = pending
        .copy_checkpoint(&mut events, || true, true, &mut |batch| {
            batch.clear();
            notify.send(()).unwrap();
            Ok(())
        })
        .unwrap();
    assert!(!ready && pending.paused && pending.events.is_empty());
}

#[test]
fn copy_checkpoint_retains_rejected_batches_and_preserves_delivery_errors() {
    // 无键盘租约和会话拒收两种情况都保留事件。发送失败后必须保留原错误并终止。
    let mut events = EventLoop::<Batch>::try_new().unwrap();
    let mut pending = Batch::default();
    pending
        .events
        .extend([DirectEvent::Redraw, DirectEvent::Presented]);
    assert!(
        pending
            .copy_checkpoint(&mut events, || true, false, &mut |_| panic!("无租约交付"))
            .unwrap()
    );
    assert!(
        pending
            .copy_checkpoint(&mut events, || true, true, &mut |_| Ok(()))
            .unwrap()
    );
    assert!(matches!(
        pending.events.as_slice(),
        [DirectEvent::Redraw, DirectEvent::Presented]
    ));
    let error = pending
        .copy_checkpoint(&mut events, || true, true, &mut |batch| {
            batch.clear();
            Err(io::Error::from_raw_os_error(Errno::ACCESS.raw_os_error()).into())
        })
        .unwrap_err();
    assert_eq!(
        error.downcast_ref::<io::Error>().unwrap().raw_os_error(),
        Some(Errno::ACCESS.raw_os_error())
    );
    assert!(pending.events.is_empty());
    pending.events.push(DirectEvent::Redraw);
    assert!(
        !pending
            .copy_checkpoint(&mut events, || false, true, &mut |_| panic!("失权后交付"))
            .unwrap()
    );
    assert!(pending.paused);
}

#[test]
fn copy_checkpoint_does_not_classify_a_client_error_as_drm_denial() {
    // 在第二次行检查时模拟客户端发送失败。经过实际复制和错误适配层，
    // 不触碰 KMS。只有来自输出操作的同一错误码才可进入等待暂停状态。
    let mut access = SeatAccess::default();
    let mut checks = 0;
    let mut dst = [0; 512 * 4];
    let denied = || io::Error::from_raw_os_error(Errno::ACCESS.raw_os_error());
    let error = access
        .submit_checked(
            || {
                checks += 1;
                if checks == 2 {
                    return Err(denied().into());
                }
                Ok(true)
            },
            |check| {
                let complete = copy_rows(&mut dst, 4, &[1; 512 * 4], 4, (1, 512), false, check)?;
                assert!(!complete, "转发失败后仍完成了扫描缓冲复制");
                Ok(false)
            },
        )
        .unwrap_err();
    assert_eq!(checks, 2);
    assert_eq!((dst[0], dst[dst.len() - 1]), (1, 0));
    assert_eq!(
        error.downcast_ref::<io::Error>().unwrap().raw_os_error(),
        denied().raw_os_error()
    );
    assert!(access.pending.is_none());

    let result = access
        .submit_checked(|| Ok(true), |_| Err(denied()))
        .unwrap();
    assert_eq!(result, None);
    assert!(access.pending.is_some());
}

#[test]
fn final_submission_checkpoint_must_settle_both_seat_notifications() {
    // 最后一次检查时才到达 libseat fd。即便 seat 已重入，第二跳暂停仍使旧授权失效。
    let mut events = EventLoop::<Batch>::try_new().unwrap();
    let (sender, source) = channel::channel();
    let (pause, paused) = channel::channel();
    events
        .handle()
        .insert_source(source, move |_, _, _| pause.send(()).unwrap())
        .unwrap();
    events
        .handle()
        .insert_source(paused, |_, _, batch| batch.paused = true)
        .unwrap();
    let mut pending = Batch::default();
    sender.send(()).unwrap();
    pending.settle(&mut events, Duration::ZERO).unwrap();
    assert!(pending.paused && !pending.may_submit());
}

#[test]
fn interrupted_scanout_is_never_a_complete_frame() {
    // 途中撤权留下的后备缓冲不得进入翻页。只检查边界，不把内存复制视为 KMS 证明。
    let src = [1; 512 * 4];
    let mut dst = [0; 512 * 4];
    let mut checks = 0;
    let complete = copy_rows(&mut dst, 4, &src, 4, (1, 512), false, || {
        checks += 1;
        Ok(checks == 1)
    })
    .unwrap();
    assert!(!complete);
    assert_eq!(checks, 2);
    assert_eq!(dst.first(), Some(&1));
    assert_eq!(dst.last(), Some(&0));
    let error = copy_rows(&mut dst, 4, &src, 4, (1, 512), false, || {
        Err(io::Error::other("事件分发失败"))
    })
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Other);
}

#[test]
fn row_copy_honors_both_strides_and_orientation() {
    // 两行来源都有独立内容；首行后的填充不应进入目标，最后一行不要求额外尾部。
    let src = [
        1, 2, 3, 4, 5, 6, 7, 8, 31, 32, 9, 10, 11, 12, 13, 14, 15, 16,
    ];
    for flip in [false, true] {
        let mut dst = [255; 20];
        assert!(copy_rows(&mut dst, 12, &src, 10, (2, 2), flip, || Ok(true)).unwrap());
        let (top, bottom) = if flip { (10, 0) } else { (0, 10) };
        assert_eq!(&dst[..8], &src[top..top + 8]);
        assert_eq!(&dst[8..12], &[255; 4]);
        assert_eq!(&dst[12..], &src[bottom..bottom + 8]);
    }
}

#[test]
fn row_bounds_are_checked_before_writing_a_single_pixel() {
    // 前几种不合法的跨度在第一行仍可复制；逐行检查会在失败前破坏目标前缀。
    for (pitch, stride, size) in [
        (3, 4, (1, 2)),
        (4, 3, (1, 2)),
        (5, 4, (1, 2)),
        (4, 5, (1, 2)),
        (4, 4, (1, 0)),
        (4, 4, (0, 1)),
        (usize::MAX, 4, (1, 3)),
        (4, usize::MAX, (1, 2)),
        (4, 4, (usize::MAX, 1)),
    ] {
        let mut dst = [0; 8];
        let error = copy_rows(&mut dst, pitch, &[1; 8], stride, size, true, || {
            panic!("输入没有通过边界检查，不得调用事件泵")
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(dst, [0; 8]);
    }
}

#[test]
fn modeset_is_reported_once_and_unmatched_events_do_not_free_a_buffer() {
    // 初始没有在途提交。同步 modeset 后只能在下一轮分发一次完成通知。
    let now = Instant::now();
    let mut frame = FrameState::Cold;
    assert_eq!(frame.available(), Some(0));
    assert!(!frame.complete(true, now).unwrap());
    frame = FrameState::Modeset;
    assert_eq!(frame.available(), None);
    assert_eq!(
        frame.wait_bound(Duration::from_secs(1), now),
        Duration::ZERO
    );
    assert!(frame.complete(false, now).unwrap());
    assert!(!frame.complete(true, now).unwrap());
    assert_eq!(frame.available(), Some(1));
}

#[test]
fn queued_flip_requires_completion_before_reusing_the_old_front() {
    // 两个缓冲轮换，直到收到目标 CRTC 的完成通知才允许覆盖旧前台。
    let now = Instant::now();
    for next in [1, 0] {
        let mut frame = FrameState::Pending {
            next,
            submitted: now,
        };
        assert!(!frame.complete(false, now).unwrap());
        assert_eq!(frame.available(), None);
        assert!(frame.complete(true, now).unwrap());
        assert_eq!(frame.available(), Some(1 - next));
        assert!(!frame.complete(true, now).unwrap());
    }
}

#[test]
fn stalled_flip_bounds_the_wait_and_cannot_masquerade_as_presented() {
    // 用同一单调时间点驱动期限，不 sleep、不依赖宿主调度或实际显卡。
    let submitted = Instant::now();
    let mut frame = FrameState::Pending { next: 1, submitted };
    let deadline = submitted + FLIP_TIMEOUT;
    let tick = Duration::from_millis(1);
    assert_eq!(frame.wait_bound(FLIP_TIMEOUT, deadline - tick), tick);
    assert_eq!(frame.wait_bound(tick, submitted), tick);
    assert!(!frame.complete(false, deadline - tick).unwrap());
    assert_eq!(
        frame.complete(false, deadline).unwrap_err().kind(),
        io::ErrorKind::TimedOut
    );
    assert_eq!(frame.available(), None);
}

#[test]
fn scan_pages_belong_to_one_back_buffer_and_one_lease() {
    // 受控证明：匿名内存代替设备页，只检查复用次数、两面隔离及释放，不证明 KMS 扫描。
    let mut sides = [ScanPages::default(), ScanPages::default()];
    let opens = std::cell::Cell::new(0);
    let create = || {
        opens.set(opens.get() + 1);
        memmap2::MmapMut::map_anon(24).map(Some)
    };
    // A/B/A 会轮到第一块两次。Red 在第三次重建映射，Green 仅打开两面。
    for index in [0, 1, 0] {
        let view = sides[index].writable(create).unwrap().unwrap();
        view[0] = 10 + index as u8;
    }
    assert_eq!(opens.get(), 2, "轮换后重复建立了同一面的映射");
    for (i, side) in sides.iter_mut().enumerate() {
        assert_eq!(side.writable(create).unwrap().unwrap()[0], 10 + i as u8);
        side.release();
        side.release();
        assert_eq!(
            side.writable(create).unwrap().unwrap()[0],
            0,
            "释放后仍借用旧映射"
        );
    }
    assert_eq!(opens.get(), 4);
}

#[test]
fn scan_pages_keep_access_loss_distinct_from_transient_fallback() {
    // 权限拒绝必须传播。只有明确不保留映射时才选择临时路径，后续不重复探测。
    let mut side = ScanPages::default();
    let err = side
        .writable(|| Err(io::Error::from_raw_os_error(libc::EACCES)))
        .unwrap_err();
    assert_eq!(err.raw_os_error(), Some(libc::EACCES));
    assert!(side.writable(|| Ok(None)).unwrap().is_none());
    side.release();
    assert!(
        side.writable(|| panic!("不应重试长期映射"))
            .unwrap()
            .is_none()
    );
}

#[test]
fn scan_mapping_falls_back_only_on_incompatible_mmap() {
    // 受控错误注入。短映射不兼容时只探测一次，后续由原路径映射完整分配。
    for code in [libc::EINVAL, libc::EOPNOTSUPP] {
        let mut side = ScanPages::default();
        let view = side
            .writable(|| retain_scan_mapping(Err(io::Error::from_raw_os_error(code))))
            .expect("短映射不兼容时应退回临时映射");
        assert!(view.is_none());
        assert!(
            side.writable(|| panic!("不能逐帧重新探测"))
                .unwrap()
                .is_none()
        );
    }

    // 权限丢失与设备错误不会变成另一条可写路径，也不能误记为不支持。
    let mut side = ScanPages::default();
    for code in [
        libc::EACCES,
        libc::EPERM,
        libc::EIO,
        libc::ENODEV,
        libc::ENOMEM,
    ] {
        let error = side
            .writable(|| retain_scan_mapping(Err(io::Error::from_raw_os_error(code))))
            .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(code));
    }
}

#[test]
fn scan_span_accounts_for_pitch_and_excludes_trailing_padding() {
    // 验证可见行、最后一个有效字节以及乘法溢出，错误尺寸不能触碰设备。
    assert_eq!(scan_span(2, 2, 12).unwrap(), 20);
    assert_eq!(scan_span(1, 1, 4096).unwrap(), 4);
    for (w, h, p) in [
        (0, 4, 32),
        (4, 0, 32),
        (3, 2, 11),
        (u32::MAX, 1, u32::MAX),
        (1, u32::MAX, u32::MAX),
    ] {
        assert_eq!(
            scan_span(w, h, p).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }
}
