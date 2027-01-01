//! 在原协议场的三个稳定点读回同一目标。只模拟宿主提交成功。
use super::super::reposition::{self, Phase};
use super::*;
use smithay::reexports::rustix::fs::{MemfdFlags, memfd_create};
use std::os::unix::fs::FileExt;
use wayland_client::protocol::{wl_buffer, wl_shm};

fn root_buffer(c: &TestClient, is_left: bool) -> wl_buffer::WlBuffer {
    let color: u32 = if is_left { 0xff21_3345 } else { 0xff72_8496 };
    let bytes = color.to_ne_bytes().repeat(384 * 584);
    let fd = memfd_create(c"popup-root", MemfdFlags::CLOEXEC).unwrap();
    let file = std::fs::File::from(fd);
    file.write_all_at(&bytes, 0).unwrap();
    let q = c.queue.handle();
    let shm = c.events.shm.as_ref().unwrap();
    let pool = shm.create_pool(file.as_fd(), bytes.len().try_into().unwrap(), &q, TestPixel);
    let buffer = pool.create_buffer(0, 384, 584, 1536, wl_shm::Format::Xrgb8888, &q, TestPixel);
    pool.destroy();
    buffer
}

fn imported(s: &NestedCompositor, id: WindowId) -> &GlesTexture {
    let w = s.pointer_window(id).unwrap();
    assert!(w.remap_armed && w.pending_buffer.is_none() && w.last_buffer_error.is_none());
    let tex = w.texture.as_ref().unwrap();
    assert_eq!((tex.width(), tex.height()), (384, 584));
    assert_eq!(tex.format(), Some(Fourcc::Xrgb8888));
    assert_ne!(tex.tex_id(), 0);
    tex
}

pub(super) fn exercise(renderer: &mut GlesRenderer) {
    use Phase::*;
    const A: [u8; 3] = [33, 51, 69];
    const B: [u8; 3] = [114, 132, 150];
    const BLACK: [u8; 3] = [0; 3];
    let mut steps = [
        (Original, [255u8, 0, 0], [BLACK, B, B]),
        (Hidden, [0, 255, 0], [A, A, A]),
        (Restored, [0, 0, 255], [B, BLACK, BLACK]),
    ]
    .into_iter();
    let size: Size<i32, Physical> = (800, 600).into();
    let mut buffer: GlesRenderbuffer = renderer
        .create_buffer(Fourcc::Abgr8888, (800, 600).into())
        .unwrap();
    assert_eq!(buffer.format(), Some(Fourcc::Abgr8888));
    let mut target = renderer.bind(&mut buffer).unwrap();
    // 保持首绘 B 纹理存活，避免删除后复用同一 GL 名字。每次仍从原根重新取证。
    let mut first: Option<GlesTexture> = None;
    let mut draw = |s: &mut NestedCompositor, ids: [WindowId; 2], phase: Phase| {
        let (step, marker, expected) = steps.next().unwrap();
        assert_eq!(phase, step);
        let [left, right] = ids;
        assert_eq!(s.core.compositor.focus.window, Some(left));
        if let Some(original) = &first {
            assert_eq!(imported(s, right).tex_id(), original.tex_id());
        } else {
            assert!(s.windows[&right].texture.is_none());
        }

        let [r, g, b] = marker.map(|v| f32::from(v) / 255.0);
        let mut frame = renderer
            .render(&mut target, size, Transform::Flipped180)
            .unwrap();
        frame
            .clear(Color32F::new(r, g, b, 1.0), &[Rectangle::from_size(size)])
            .unwrap();
        let _ = frame.finish().unwrap();
        let before = readback(renderer, &target);
        assert_eq!(before.len(), 800 * 600);
        assert!(
            before.iter().all(|pixel| *pixel == marker),
            "{phase:?} 预清失败"
        );
        drop(before);

        let batch = s.paint_scene(renderer, &mut target, size).unwrap();
        let roots = if phase == Hidden { &ids[..1] } else { &ids[..] };
        assert!(
            batch
                .roots
                .iter()
                .map(|r| r.window)
                .eq(roots.iter().copied())
        );
        assert!(batch.changes.invalid.is_empty());
        let tex = imported(s, right);
        let original = first.get_or_insert_with(|| (*tex).clone());
        assert_eq!(tex.tex_id(), original.tex_id());
        assert_ne!(imported(s, left).tex_id(), original.tex_id());
        let pixels = readback(renderer, &target);
        assert_eq!(pixels.len(), 800 * 600);
        // 左点只在新弹层内。若绘制只移了 Y，前两点仍会通过，左点却是 B。
        let actual = [
            pixels[22 * 800 + 421],
            pixels[33 * 800 + 443],
            pixels[27 * 800 + 417],
        ];
        assert_eq!(actual, expected, "{phase:?} (421,22) / (443,33) / (417,27)");
        s.complete_frame(batch, Ok(())).unwrap();
        assert_eq!(imported(s, right).tex_id(), original.tex_id());
        eprintln!("popup {phase:?} roots={roots:?} marker={marker:?} pixels={actual:?}");
    };
    reposition::exercise_offscreen(root_buffer, &mut draw);
    assert!(steps.next().is_none());
}
