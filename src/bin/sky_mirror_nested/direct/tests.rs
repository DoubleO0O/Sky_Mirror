//! 覆盖内存布局、提交次序和设备边界，不打开 seat、输入设备或图形会话。

use super::super::{Batch, DirectEvent, configure_device};
use super::{FLIP_TIMEOUT, FrameState, copy_rows};
use smithay::reexports::{
    calloop::{EventLoop, channel},
    rustix::io::{FdFlags, fcntl_getfd, fcntl_setfd},
};
use std::{
    io,
    os::unix::net::UnixStream,
    time::{Duration, Instant},
};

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
fn row_copy_honors_both_strides_and_orientation() {
    // 两行来源都有独立内容；首行后的填充不应进入目标，最后一行不要求额外尾部。
    let src = [
        1, 2, 3, 4, 5, 6, 7, 8, 31, 32, 9, 10, 11, 12, 13, 14, 15, 16,
    ];
    for flip in [false, true] {
        let mut dst = [255; 20];
        copy_rows(&mut dst, 12, &src, 10, (2, 2), flip).unwrap();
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
        let error = copy_rows(&mut dst, pitch, &[1; 8], stride, size, true).unwrap_err();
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
