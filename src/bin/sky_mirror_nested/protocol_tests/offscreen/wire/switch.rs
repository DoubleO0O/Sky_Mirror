//! 四次独立绘制，验证 A 自然退出后同一 B 根上 attach 与 commit 的可见边界。
use super::*;
use smithay::wayland::compositor::Damage;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Pair,
    Survivor,
    Staged,
    Committed,
}

type Rgb = [u8; 3];
const BG: Rgb = [15, 17, 23];
const B1_MAIN: Rgb = [114, 132, 150];
const B1_MARK: Rgb = [26, 189, 74];
const B2_MAIN: Rgb = [195, 213, 231];
const B2_MARK: Rgb = [47, 88, 239];

impl Step {
    fn marker(self) -> Rgb {
        match self {
            Self::Pair => [255, 0, 0],
            Self::Survivor => [0, 255, 0],
            Self::Staged => [0, 0, 255],
            Self::Committed => [255, 255, 0],
        }
    }

    // 只有整帧仍为该目标的预清色才算漏画。局部缺图、旧图或错目标保留坐标。
    fn check(self, image: &[Rgb]) -> Result<(), pixels::Fault> {
        use pixels::Fault;
        if image.len() != 800 * 600 {
            return Err(Fault::Length);
        }
        let marker = self.marker();
        if image.iter().all(|p| *p == marker) {
            return Err(Fault::MissedDraw(marker));
        }
        let sample = |x: usize, y: usize, want: Rgb| {
            let got = image[y * 800 + x];
            if got != want {
                Err(Fault::Pixel { x, y, want, got })
            } else {
                Ok(())
            }
        };
        sample(199, 475, BG)?;
        if self == Self::Pair {
            pixels::check(image, Scene::Pair)?;
        } else {
            for (x, y) in [(136, 108), (64, 56), (64, 243)] {
                sample(x, y, BG)?;
            }
            // A 已离表，整个旧内容区都必须恢复背景。
            for y in 8..292 {
                for x in 8..392 {
                    sample(x, y, BG)?;
                }
            }
        }
        let changed = self == Self::Committed;
        let main = if changed { B2_MAIN } else { B1_MAIN };
        sample(536, 108, main)?;
        sample(464, 56, if changed { main } else { B1_MARK })?;
        sample(464, 243, main)?;
        sample(704, 216, if changed { B2_MARK } else { main })?;
        sample(704, 83, main)?;
        Ok(())
    }
}

// 新标块右下移，覆盖 48×32 个像素。按屏幕坐标单独验收整张新图和 B 外的不变区。
fn check_change(old: &[Rgb], new: &[Rgb]) {
    assert_eq!(old.len(), 800 * 600);
    assert_eq!(new.len(), old.len());
    for (i, (&before, &after)) in old.iter().zip(new).enumerate() {
        let (x, y) = (i % 800, i / 800);
        if (408..792).contains(&x) && (8..292).contains(&y) {
            let one = if (440..488).contains(&x) && (40..72).contains(&y) {
                B1_MARK
            } else {
                B1_MAIN
            };
            let two = if (680..728).contains(&x) && (200..232).contains(&y) {
                B2_MARK
            } else {
                B2_MAIN
            };
            assert_eq!((before, after), (one, two), "B 像素 ({x},{y})");
        } else {
            assert_eq!(before, after, "B 之外发生变化 ({x},{y})");
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum GateError {
    MissingCommit,
    PartialCommit,
    WrongBuffer,
    WrongCallback,
    Dirty,
}

// 只记录服务端对象身份值，不延长缓冲或回调的租约。
#[derive(Debug, PartialEq, Eq)]
struct Snapshot<I> {
    pending: Option<(I, I)>,
    buffer: Option<I>,
    callbacks: Vec<I>,
    dirty: bool,
}

impl<I: Eq> Snapshot<I> {
    fn committed(&self, expected: (I, I)) -> Result<(), GateError> {
        use GateError::*;
        if let Some(pair) = &self.pending {
            if self.buffer.is_some() || !self.callbacks.is_empty() {
                return Err(PartialCommit);
            }
            if pair.0 != expected.0 {
                return Err(WrongBuffer);
            }
            if pair.1 != expected.1 {
                return Err(WrongCallback);
            }
            return Err(if self.dirty { Dirty } else { MissingCommit });
        }
        let (Some(buffer), [callback]) = (&self.buffer, self.callbacks.as_slice()) else {
            return Err(PartialCommit);
        };
        if buffer != &expected.0 {
            return Err(WrongBuffer);
        }
        if callback != &expected.1 {
            return Err(WrongCallback);
        }
        if !self.dirty {
            return Err(Dirty);
        }
        Ok(())
    }
}

fn matches_history<I: Eq>(actual: &[(Image, I)], expected: &[(Image, I)]) -> bool {
    actual == expected
}

// 只在 with_states 内检查双缓冲协议层，返回前释放所有借用。半套请求不能冒充静默。
fn snapshot(b: &Window, s: &NestedCompositor) -> Snapshot<ObjectId> {
    let w = b.live(s);
    assert!(w.last_buffer_error.is_none() && !w.explicitly_unmapped);
    let pending = with_states(w.toplevel.wl_surface(), |state| {
        let mut attrs = state.cached_state.get::<SurfaceAttributes>();
        let current = attrs.current();
        assert!(
            current.buffer.is_none()
                && current.damage.is_empty()
                && current.frame_callbacks.is_empty()
        );
        let p = attrs.pending();
        match (&p.buffer, p.damage.as_slice(), p.frame_callbacks.as_slice()) {
            (None, [], []) => None,
            (Some(BufferAssignment::NewBuffer(buffer)), [Damage::Surface(rect)], [frame]) => {
                assert_eq!(
                    (rect.loc.x, rect.loc.y, rect.size.w, rect.size.h),
                    (0, 0, 384, 284)
                );
                assert!(buffer.is_alive() && frame.is_alive());
                assert!(buffer.id().same_client_as(&b.root) && frame.id().same_client_as(&b.root));
                Some((buffer.id(), frame.id()))
            }
            _ => panic!("B2 挂载、损伤、回调不完整"),
        }
    });
    Snapshot {
        pending,
        buffer: w.pending_buffer.as_ref().map(|buf| {
            assert!(buf.is_alive() && buf.id().same_client_as(&b.root));
            buf.id()
        }),
        callbacks: w
            .pending_callbacks
            .iter()
            .map(|cb| {
                assert!(cb.is_alive() && cb.id().same_client_as(&b.root));
                cb.id()
            })
            .collect(),
        dirty: s.needs_redraw,
    }
}

struct Second {
    buffer: wl_buffer::WlBuffer,
    frame: wl_callback::WlCallback,
    ids: (ObjectId, ObjectId),
}

impl Second {
    fn stage(b: &mut Window, d: &mut Display<NestedCompositor>, s: &mut NestedCompositor) -> Self {
        let buffer = b.peer.image(Image::B2);
        b.surface.attach(Some(&buffer), 0, 0);
        b.surface.damage(0, 0, 384, 284);
        let frame = b
            .surface
            .frame(&b.peer.client.queue.handle(), Done::Frame(Image::B2));
        b.peer.seal(d, s);
        let ids = snapshot(b, s).pending.expect("B2 未到达原根");
        assert_eq!(ids.0.protocol_id(), buffer.id().protocol_id());
        assert_eq!(ids.1.protocol_id(), frame.id().protocol_id());
        assert_ne!(ids.0, b.first_buffer);
        assert_ne!(ids.1, b.queued);
        assert_ne!(buffer.id(), b.buffer.id());
        assert_ne!(frame.id(), b.frame.id());
        Self { buffer, frame, ids }
    }

    // 未交的只读反证和真正提交后走完全相同的门，先排除早发、错客户和纹理切换。
    fn before_draw(
        &self,
        b: &Window,
        s: &NestedCompositor,
        original: u32,
    ) -> Result<(), GateError> {
        history(b, None);
        assert_eq!(texture(b, s), original);
        assert!(self.buffer.is_alive() && self.frame.is_alive());
        snapshot(b, s).committed(self.ids.clone())
    }
}

fn texture(b: &Window, s: &NestedCompositor) -> u32 {
    let w = b.live(s);
    assert!(w.last_buffer_error.is_none());
    let texture = w.texture.as_ref().unwrap();
    assert_eq!((texture.width(), texture.height()), (384, 284));
    assert_eq!(texture.format(), Some(Fourcc::Xrgb8888));
    assert_ne!(texture.tex_id(), 0);
    texture.tex_id()
}

fn history(b: &Window, second: Option<&Second>) {
    assert_eq!(b.peer.side, Side::B);
    let trace = b.peer.trace();
    let mut releases = vec![(Image::B1, b.buffer.id())];
    let mut frames = vec![(Image::B1, b.frame.id())];
    if let Some(next) = second {
        releases.push((Image::B2, next.buffer.id()));
        frames.push((Image::B2, next.frame.id()));
    }
    assert!(
        matches_history(&trace.releases, &releases),
        "release {:?} 期望 {releases:?}",
        trace.releases
    );
    assert!(
        matches_history(&trace.frames, &frames),
        "frame {:?} 期望 {frames:?}",
        trace.frames
    );
    assert_eq!(trace.syncs, b.peer.sent);
}

// 正事件先被动收齐。无新增事件时也要核完整历史、实收下一次 sync 再封口。
fn seal_frame(
    b: &mut Window,
    d: &mut Display<NestedCompositor>,
    s: &mut NestedCompositor,
    second: Option<&Second>,
) {
    let deadline = Instant::now() + Duration::from_secs(2);
    b.peer.flush(d);
    b.peer.receive(deadline, |trace| {
        second.is_none() || (trace.releases.len() >= 2 && trace.frames.len() >= 2)
    });
    history(b, second);
    b.peer.seal(d, s);
    history(b, second);
    placement(b, s);
    assert!(!s.needs_redraw);
}

const STEPS: [Step; 4] = [Step::Pair, Step::Survivor, Step::Staged, Step::Committed];

// 先把四块都初始化，避免后一次分配/预清覆盖前一块却不被发现。
// 预清不经过合成器，不提交任何客户批次。
fn targets(renderer: &mut GlesRenderer) -> [GlesRenderbuffer; 4] {
    let mut buffers = std::array::from_fn(|_| {
        let buf: GlesRenderbuffer = renderer
            .create_buffer(Fourcc::Abgr8888, (800, 600).into())
            .unwrap();
        assert_eq!(buf.format(), Some(Fourcc::Abgr8888));
        buf
    });
    for (buffer, step) in buffers.iter_mut().zip(STEPS) {
        let mut target = renderer.bind(buffer).unwrap();
        let size = (800, 600).into();
        let [r, g, b] = step.marker().map(|v| f32::from(v) / 255.0);
        let mut frame = renderer
            .render(&mut target, size, Transform::Flipped180)
            .unwrap();
        frame
            .clear(Color32F::new(r, g, b, 1.0), &[Rectangle::from_size(size)])
            .unwrap();
        let _ = frame.finish().unwrap();
    }
    buffers
}

// 一个借用内读同一块目标两次。两次映射互不共享；原批次归还前不派发任何请求。
fn paint(
    s: &mut NestedCompositor,
    renderer: &mut GlesRenderer,
    buffer: &mut GlesRenderbuffer,
    step: Step,
    roots: &[WindowId],
    before_submit: impl FnOnce(&NestedCompositor),
) -> (Vec<Rgb>, usize) {
    let mut target = renderer.bind(buffer).unwrap();
    let marker = step.marker();
    let before = readback(renderer, &target);
    assert_eq!(before.len(), 800 * 600);
    assert!(
        before.iter().all(|p| *p == marker),
        "{step:?} 预清颜色不符或目标已被改写"
    );
    eprintln!("4B prepared target={} sentinel={marker:?}", step as usize);
    if step == Step::Committed {
        assert_eq!(step.check(&before), Err(pixels::Fault::MissedDraw(marker)));
        eprintln!("4B control=missed_draw stage=Committed violation=MissedDraw");
    }
    drop(before);
    let batch = s
        .paint_scene(renderer, &mut target, (800, 600).into())
        .unwrap();
    let count = batch.roots.len();
    assert_eq!(count, roots.len());
    assert!(
        roots
            .iter()
            .all(|id| batch.roots.iter().any(|r| r.window == *id))
    );
    assert!(batch.changes.invalid.is_empty());
    let image = readback(renderer, &target);
    step.check(&image).unwrap();
    before_submit(s);
    s.complete_frame(batch, Ok(())).unwrap();
    assert!(!s.needs_redraw);
    (image, count)
}

fn receipt(step: Step, roots: usize, b: &Window, s: &NestedCompositor) {
    let trace = b.peer.trace();
    eprintln!(
        "4B events stage={step:?} B_release={:?} B_done={:?} syncs={}",
        trace.releases,
        trace.frames,
        trace.syncs.len()
    );
    eprintln!(
        "4B frame={step:?} target={} roots={} B_release={} B_done={} dirty={}",
        step as usize,
        roots,
        trace.releases.len(),
        trace.frames.len(),
        s.needs_redraw
    );
}

pub(in super::super) fn exercise(renderer: &mut GlesRenderer) {
    let mut buffers = targets(renderer);
    let (mut d, mut s) = server();
    s.config.animation.enabled = false;
    s.request_action(Action::SetLayoutGrid);
    s.sync_layout_and_configure();
    assert_eq!(
        s.core.compositor.current_workspace().unwrap().layout,
        LayoutMode::Grid
    );
    assert!(s.windows.is_empty() && !s.help_visible);
    let mut windows = pair(&mut d, &mut s);
    let ids = [windows[0].id, windows[1].id];
    for w in &windows {
        eprintln!(
            "4B identity image={:?} client={:?} root={:?} buffer={:?} callback={:?}",
            w.peer.side.first(),
            w.peer.client.server_id,
            w.root,
            w.first_buffer,
            w.queued
        );
    }
    let (_, roots) = paint(&mut s, renderer, &mut buffers[0], Step::Pair, &ids, |s| {
        textures(s, ids);
        for w in &windows {
            let [cb] = w.live(s).pending_callbacks.as_slice() else {
                panic!("首帧回调不唯一")
            };
            assert!(cb.is_alive());
            assert_eq!(cb.id(), w.queued);
        }
    });
    receive(&mut d, &mut s, &mut windows, Stage::Presented);
    let original = textures(&s, ids)[1];
    receipt(Step::Pair, roots, &windows[1], &s);

    let (ids, mut b) = leave_first(&mut d, &mut s, windows, Stage::Presented);
    placement(&b, &s);
    assert!(s.needs_redraw);
    assert_eq!(texture(&b, &s), original);
    let (survivor, roots) = paint(
        &mut s,
        renderer,
        &mut buffers[1],
        Step::Survivor,
        &[b.id],
        |s| {
            assert_eq!(texture(&b, s), original);
            assert!(s.needs_redraw);
        },
    );
    seal_frame(&mut b, &mut d, &mut s, None);
    check_exit(&s, ids, Some(&b));
    assert_eq!(texture(&b, &s), original);
    receipt(Step::Survivor, roots, &b, &s);

    // 同一客户、同一根、独立 SHM 池。只通过 seal 确认挂载到达，不给它提交资格。
    let next = Second::stage(&mut b, &mut d, &mut s);
    eprintln!(
        "4B identity image=B2 client={:?} root={:?} buffer={:?} callback={:?}",
        b.peer.client.server_id, b.root, next.ids.0, next.ids.1
    );
    let staged_state = Snapshot {
        pending: Some(next.ids.clone()),
        buffer: None,
        callbacks: vec![],
        dirty: false,
    };
    let check_staged = |b: &Window, s: &NestedCompositor| {
        placement(b, s);
        history(b, None);
        assert_eq!(texture(b, s), original);
        assert_eq!(snapshot(b, s), staged_state);
    };
    check_staged(&b, &s);
    let (staged, roots) = paint(
        &mut s,
        renderer,
        &mut buffers[2],
        Step::Staged,
        &[b.id],
        |s| check_staged(&b, s),
    );
    check_staged(&b, &s);
    assert!(survivor == staged, "未提交时有效 RGB 发生变化");
    drop(survivor);
    seal_frame(&mut b, &mut d, &mut s, None);
    check_staged(&b, &s);
    receipt(Step::Staged, roots, &b, &s);
    assert_eq!(
        next.before_draw(&b, &s, original),
        Err(GateError::MissingCommit)
    );
    eprintln!("4B control=no_commit stage=Committed violation=MissingCommit");

    // 不重新 attach 或申请 frame。读回后、原批成功之前，已导入新图但仍欠同一回调。
    b.surface.commit();
    b.peer.seal(&mut d, &mut s);
    placement(&b, &s);
    next.before_draw(&b, &s, original).unwrap();
    let (committed, roots) = paint(
        &mut s,
        renderer,
        &mut buffers[3],
        Step::Committed,
        &[b.id],
        |s| {
            texture(&b, s);
            assert_eq!(
                snapshot(&b, s),
                Snapshot {
                    pending: None,
                    buffer: None,
                    callbacks: vec![next.ids.1.clone()],
                    dirty: true
                }
            );
        },
    );
    check_change(&staged, &committed);
    drop((staged, committed));
    seal_frame(&mut b, &mut d, &mut s, Some(&next));
    check_exit(&s, ids, Some(&b));
    receipt(Step::Committed, roots, &b, &s);
    b.peer.settle(&mut d, &mut s);
    history(&b, Some(&next));
    check_exit(&s, ids, Some(&b));
    assert_eq!(
        snapshot(&b, &s),
        Snapshot {
            pending: None,
            buffer: None,
            callbacks: vec![],
            dirty: false
        }
    );
    drop(next);
    disconnect(&mut d, &mut s, b, ids, None);
    eprintln!("4B retired windows={}", s.windows.len());
}

#[test]
fn only_intact_staging_is_a_missing_commit() {
    use GateError::*;
    let expected = (2, 12);
    let staged = Snapshot {
        pending: Some(expected),
        buffer: None,
        callbacks: vec![],
        dirty: false,
    };
    let check = |state: &Snapshot<u32>| state.committed(expected);
    assert_eq!(check(&staged), Err(MissingCommit));
    let mut state = staged;
    state.pending = None;
    assert_eq!(check(&state), Err(PartialCommit));
    state.callbacks.push(12);
    assert_eq!(check(&state), Err(PartialCommit));
    state.callbacks.clear();
    state.pending = Some((1, 12));
    assert_eq!(check(&state), Err(WrongBuffer));
    state.pending = Some((2, 11));
    assert_eq!(check(&state), Err(WrongCallback));
    state.pending = Some(expected);
    state.dirty = true;
    assert_eq!(check(&state), Err(Dirty));
    state.dirty = false;
    state.buffer = Some(2);
    assert_eq!(check(&state), Err(PartialCommit));
    state.pending = None;
    assert_eq!(check(&state), Err(PartialCommit));
    state.callbacks.push(12);
    assert_eq!(check(&state), Err(Dirty));
    state.dirty = true;
    assert_eq!(check(&state), Ok(()));
    state.buffer = Some(1);
    assert_eq!(check(&state), Err(WrongBuffer));
    state.buffer = Some(2);
    state.callbacks[0] = 11;
    assert_eq!(check(&state), Err(WrongCallback));
    state.callbacks.push(12);
    assert_eq!(check(&state), Err(PartialCommit));
}

#[test]
fn releases_and_frames_require_the_right_client_and_generation() {
    use Image::*;
    let first = [(B1, 10)];
    let both = [(B1, 10), (B2, 20)];
    assert!(matches_history(&first, &first));
    assert!(matches_history(&both, &both));
    assert!(!matches_history(&[(A1, 10)], &first));
    assert!(!matches_history(&[(B2, 10)], &first));
    assert!(!matches_history(&both, &first));
    assert!(!matches_history(&first, &both));
    assert!(!matches_history(&[(B1, 10), (B1, 10)], &both));
    assert!(!matches_history(&[(B1, 10), (B2, 10)], &both));
}

#[test]
fn independent_switch_pixels_reject_old_content_and_missed_draw() {
    use Step::*;
    use pixels::Fault;
    // 独立手排 AB24，物理行刻意翻转。A 旧区全为背景，新旧标块位置不重合。
    let mut bytes = vec![0u8; 1_920_000];
    let at = |x: usize, y: usize| ((599 - y) * 800 + x) * 4;
    for y in 0..600 {
        for x in 0..800 {
            let color = if (408..792).contains(&x) && (8..292).contains(&y) {
                if (440..488).contains(&x) && (40..72).contains(&y) {
                    [26, 189, 74]
                } else {
                    [114, 132, 150]
                }
            } else {
                [15, 17, 23]
            };
            bytes[at(x, y)..at(x, y) + 3].copy_from_slice(&color);
        }
    }
    let unpack = |data: &[u8], flip| pixels::unpack(data, 3200, Fourcc::Abgr8888, flip).unwrap();
    let first = unpack(&bytes, true);
    Survivor.check(&first).unwrap();
    Staged.check(&first).unwrap();
    let mut second = first.clone();
    for y in 8..292 {
        for x in 408..792 {
            second[y * 800 + x] = if (680..728).contains(&x) && (200..232).contains(&y) {
                [47, 88, 239]
            } else {
                [195, 213, 231]
            };
        }
    }
    Committed.check(&second).unwrap();
    for (step, image, x, y, bad) in [
        (Staged, &first, 136, 108, [33, 51, 69]),
        (Survivor, &first, 464, 56, [114, 132, 150]),
        (Staged, &first, 464, 243, [26, 189, 74]),
        (Staged, &first, 704, 216, [47, 88, 239]),
        (Committed, &second, 704, 216, [195, 213, 231]),
        (Committed, &second, 704, 83, [47, 88, 239]),
        (Committed, &second, 464, 56, [26, 189, 74]),
    ] {
        let i = y * 800 + x;
        let mut wrong = image.clone();
        wrong[i] = bad;
        assert_eq!(
            step.check(&wrong),
            Err(Fault::Pixel {
                x,
                y,
                want: image[i],
                got: bad
            })
        );
    }
    for (step, image) in [(Staged, &second), (Committed, &first)] {
        assert!(matches!(
            step.check(image),
            Err(Fault::Pixel { x: 536, y: 108, .. })
        ));
    }
    assert!(matches!(
        Staged.check(&unpack(&bytes, false)),
        Err(Fault::Pixel { .. })
    ));
    check_change(&first, &second);
    let mut seen = Vec::new();
    for step in [Pair, Survivor, Staged, Committed] {
        let marker = step.marker();
        assert!(!seen.contains(&marker));
        seen.push(marker);
        assert!(
            ![
                BG,
                [37, 41, 54],
                [33, 51, 69],
                [235, 49, 17],
                B1_MAIN,
                B1_MARK,
                B2_MAIN,
                B2_MARK
            ]
            .contains(&marker)
        );
        assert_eq!(
            step.check(&vec![marker; 800 * 600]),
            Err(Fault::MissedDraw(marker))
        );
    }
}
