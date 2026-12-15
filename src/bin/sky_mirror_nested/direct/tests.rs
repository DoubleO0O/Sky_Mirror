//! 只覆盖内存布局与提交次序，不打开 seat、设备或图形会话。

use super::{FLIP_TIMEOUT, FrameState, copy_rows};
use std::{
    io,
    time::{Duration, Instant},
};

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
