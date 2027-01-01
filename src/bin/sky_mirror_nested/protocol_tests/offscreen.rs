//! 双连接离屏受控测试。只替代宿主提交结果，不启动 Winit、监听器或独立会话。
//!
//! 单独运行已按 smithay-linux 构建的 sky_mirror_nested 测试二进制。外部先隔离
//! 设备、父显示与用户会话，创建两个独立的当前用户 0700 空目录，使用干净环境。
//! 例如在隔离环境中指定 TEST_BIN、RUNTIME、CACHE 后运行
//! ```text
//! env -i XDG_RUNTIME_DIR="$RUNTIME" XDG_CACHE_HOME="$CACHE" EGL_PLATFORM=surfaceless \
//!   LIBGL_ALWAYS_SOFTWARE=1 GALLIUM_DRIVER=llvmpipe "$TEST_BIN" --ignored --exact \
//!   linux_nested::protocol_tests::offscreen::three_frames --test-threads=1 --nocapture
//! ```
//! 另一个独立进程只将全名换为 linux_nested::protocol_tests::offscreen::switch_after_disconnect。

mod pixels;
mod popup;
mod wire;

use super::*;
use pixels::Scene;
use smithay::backend::{
    SwapBuffersError::{self, AlreadySwapped},
    allocator::Fourcc,
    egl::{EGLContext, EGLDevice, EGLDisplay, native::EGLSurfacelessDisplay},
    renderer::{
        Bind, ExportMem, Offscreen, Texture, TextureMapping,
        gles::{GlesError, GlesRenderbuffer, ffi},
    },
};
use std::sync::atomic::{AtomicBool, Ordering};
pub(super) use wire::Trace;

const CASE: &str = "linux_nested::protocol_tests::offscreen::three_frames";

const SWITCH: &str = "linux_nested::protocol_tests::offscreen::switch_after_disconnect";
const REPOSITION: &str = "linux_nested::protocol_tests::offscreen::reposition_after_import";

#[test]
fn only_one_exact_ignored_test_can_use_egl() {
    for (case, other) in [
        (CASE, SWITCH),
        (SWITCH, CASE),
        (REPOSITION, CASE),
        (REPOSITION, SWITCH),
        (CASE, REPOSITION),
        (SWITCH, REPOSITION),
    ] {
        let args = [case, "--ignored", "--exact", "--test-threads=1"];
        assert!(exclusive(case, &args));
        assert!(exclusive(
            case,
            &[
                "--nocapture",
                "--exact",
                "--test-threads=1",
                case,
                "--ignored"
            ]
        ));
        for i in 0..args.len() {
            let mut missing = args.to_vec();
            missing.remove(i);
            assert!(!exclusive(case, &missing));
            let mut duplicate = args.to_vec();
            duplicate.push(args[i]);
            assert!(!exclusive(case, &duplicate));
        }
        for extra in [
            "--include-ignored",
            "another_case",
            "--test-threads=2",
            "--skip",
            "",
        ] {
            let mut more = args.to_vec();
            more.push(extra);
            assert!(!exclusive(case, &more));
        }
        assert!(!exclusive(
            case,
            &[case, "--include-ignored", "--exact", "--test-threads=1"]
        ));
        assert!(!exclusive(
            case,
            &[
                case,
                "--ignored",
                "--exact",
                "--test-threads=1",
                "--nocapture",
                "--nocapture"
            ]
        ));
        for name in [
            other,
            "linux_nested::protocol_tests::offscreen",
            "switch_after_disconnect",
            "reposition_after_import",
        ] {
            assert!(!exclusive(
                case,
                &[name, "--ignored", "--exact", "--test-threads=1"]
            ));
        }
        assert!(!exclusive(
            case,
            &[case, other, "--ignored", "--exact", "--test-threads=1"]
        ));
    }
}

// 唯一允许的可选项不改变筛选。不能依赖环境线程数或子串匹配。
fn exclusive(case: &str, args: &[&str]) -> bool {
    let mut allowed = vec![case, "--ignored", "--exact", "--test-threads=1"];
    if args.contains(&"--nocapture") {
        allowed.push("--nocapture");
    }
    args.len() == allowed.len() && allowed.iter().all(|arg| args.contains(arg))
}

#[test]
fn failed_submit_distinguishes_early_done_from_lost_damage() {
    use Violation::*;
    assert_eq!(Stage::Failed.check(0, 1, true), Ok(()));
    assert_eq!(Stage::Failed.check(1, 1, true), Err(EarlyDone));
    assert_eq!(Stage::Failed.check(1, 0, false), Err(EarlyDone));
    assert_eq!(Stage::Failed.check(0, 1, false), Err(EarlyClean));
    assert_eq!(Stage::Failed.check(0, 0, true), Err(Queue));
    assert_eq!(Stage::Retried.check(1, 0, false), Ok(()));
    assert_eq!(Stage::Retried.check(2, 0, false), Err(DoneCount));
    assert_eq!(Stage::Retried.check(1, 1, false), Err(Queue));
    assert_eq!(Stage::Retried.check(1, 0, true), Err(StillDirty));
}

/// 实绘和默认反例共用同一判据。提前成功先指出已兑现的原帧，避免被原错检查掩盖。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    Failed,
    Retried,
    Presented,
}

#[derive(Debug, PartialEq, Eq)]
enum Violation {
    EarlyDone,
    EarlyClean,
    DoneCount,
    Queue,
    StillDirty,
}

impl Stage {
    fn check(self, done: usize, queued: usize, dirty: bool) -> Result<(), Violation> {
        use Violation::*;
        match self {
            Self::Failed if done != 0 => Err(EarlyDone),
            Self::Failed if queued != 1 => Err(Queue),
            Self::Failed if !dirty => Err(EarlyClean),
            Self::Retried | Self::Presented if done != 1 => Err(DoneCount),
            Self::Retried | Self::Presented if queued != 0 => Err(Queue),
            Self::Retried | Self::Presented if dirty => Err(StillDirty),
            _ => Ok(()),
        }
    }
}

fn require_isolation(case: &str) {
    use std::{env, os::unix::fs::MetadataExt};
    static USED: AtomicBool = AtomicBool::new(false);

    let args: Vec<_> = env::args().skip(1).collect();
    assert!(
        exclusive(case, &args.iter().map(String::as_str).collect::<Vec<_>>()),
        "离屏测试须以唯一全名 --exact --ignored --test-threads=1 独占进程"
    );
    assert!(
        !USED.swap(true, Ordering::AcqRel),
        "同一进程不得再次初始化 EGL"
    );
    for key in [
        "DISPLAY",
        "WAYLAND_DISPLAY",
        "WAYLAND_SOCKET",
        "XAUTHORITY",
        "DBUS_SESSION_BUS_ADDRESS",
        "SESSION_MANAGER",
        "XDG_SESSION_ID",
        "LD_PRELOAD",
        "MESA_SHADER_CACHE_DIR",
        "MESA_GLSL_CACHE_DIR",
    ] {
        assert!(env::var_os(key).is_none(), "隔离环境仍含 {key}");
    }
    for (key, value) in [
        ("LIBGL_ALWAYS_SOFTWARE", "1"),
        ("EGL_PLATFORM", "surfaceless"),
        ("GALLIUM_DRIVER", "llvmpipe"),
    ] {
        assert_eq!(env::var(key).as_deref(), Ok(value), "{key}");
    }
    let private = |key: &str| {
        let path = PathBuf::from(env::var_os(key).unwrap_or_else(|| panic!("缺少 {key}")));
        assert!(
            path.is_absolute() && path.canonicalize().unwrap() == path,
            "{key}"
        );
        let meta = path.symlink_metadata().unwrap();
        assert!(meta.is_dir() && meta.mode() & 0o7777 == 0o700, "{key}");
        assert_eq!(
            meta.uid(),
            smithay::reexports::rustix::process::geteuid().as_raw(),
            "{key}"
        );
        assert!(
            path.read_dir().unwrap().next().is_none(),
            "{key} 须为空目录"
        );
        (meta.dev(), meta.ino())
    };
    assert_ne!(private("XDG_RUNTIME_DIR"), private("XDG_CACHE_HOME"));
}

#[test]
#[ignore = "需单独进程、无显示和设备、私有目录及 Mesa surfaceless llvmpipe"]
fn three_frames() {
    software(CASE, exercise);
}

#[test]
#[ignore = "需单独进程、无显示和设备、私有目录及 Mesa surfaceless llvmpipe"]
fn switch_after_disconnect() {
    software(SWITCH, wire::switch::exercise);
}

#[test]
#[ignore = "需单独进程、无显示和设备、私有目录及 Mesa surfaceless llvmpipe"]
fn reposition_after_import() {
    software(REPOSITION, popup::exercise);
}

fn software(case: &str, run_case: fn(&mut GlesRenderer)) {
    require_isolation(case);
    // SAFETY: 专用单项进程和不可重置的入口守卫已核。仅 Smithay 取得此
    // surfaceless display，没有外部创建者或提前 eglTerminate 的别名。
    let display = unsafe { EGLDisplay::new(EGLSurfacelessDisplay) }.expect("surfaceless EGL");
    let software = EGLDevice::device_for_display(&display)
        .unwrap()
        .is_software();
    assert!(software, "EGL 未报告软件设备");
    let context = EGLContext::new(&display).unwrap();
    // SAFETY: 新建未共享的上下文按值移交，从未交给其他线程或在其他线程激活。
    // 从初始化、读取、渲染到释放，始终在当前测试线程内。
    let mut renderer = unsafe { GlesRenderer::new(context) }.expect("独占 GLES 上下文");

    // 映射、帧、双窗纹理及离屏目标均只在内层存活。即使断言展开也先释放
    // 这些持有者，再处理 Smithay 的待清理队列。底层 eglTerminate 无结果可验。
    let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let name = renderer
            .with_context(|gl| {
                assert!(gl.GetString.is_loaded(), "缺少 glGetString");
                // SAFETY: with_context 已在本线程激活上下文。GLES 规定非空的
                // GL_RENDERER 指向本上下文有效的 NUL 结尾字符串。只在闭包内读并复制。
                unsafe {
                    let ptr = gl.GetString(ffi::RENDERER);
                    assert!(!ptr.is_null(), "GL_RENDERER 为空");
                    std::ffi::CStr::from_ptr(ptr.cast())
                        .to_str()
                        .unwrap()
                        .to_owned()
                }
            })
            .unwrap();
        eprintln!("EGL software={software}, GL_RENDERER={name}");
        assert_eq!(name.split_whitespace().next(), Some("llvmpipe"));
        run_case(&mut renderer);
    }));
    if let Err(err) = renderer.cleanup_texture_cache() {
        if run.is_ok() {
            panic!("清理离屏纹理、映射和目标失败 {err:?}");
        }
        eprintln!("异常展开后清理纹理失败 {err:?}");
    }
    drop(renderer);
    drop(display);
    if let Err(payload) = run {
        std::panic::resume_unwind(payload);
    }
}

// 锁版 GLES 用 4 字节像素紧排读回。只有驱动明确拒绝首选格式才能换用另一种。
fn readback(renderer: &mut GlesRenderer, target: &GlesTarget<'_>) -> Vec<[u8; 3]> {
    let region = Rectangle::from_size((800, 600).into());
    let (mapping, requested) = match renderer.copy_framebuffer(target, region, Fourcc::Abgr8888) {
        Ok(mapping) => (mapping, Fourcc::Abgr8888),
        Err(GlesError::UnsupportedPixelFormat(Fourcc::Abgr8888)) => (
            renderer
                .copy_framebuffer(target, region, Fourcc::Argb8888)
                .unwrap(),
            Fourcc::Argb8888,
        ),
        Err(err) => panic!("离屏读回失败 {err:?}"),
    };
    assert_eq!((mapping.width(), mapping.height()), (800, 600));
    let format = Texture::format(&mapping).expect("缺少读回格式");
    assert_eq!(format, requested);
    let flip = mapping.flipped();
    let bytes = renderer.map_texture(&mapping).unwrap();
    assert_eq!(bytes.len(), 1_920_000);
    eprintln!(
        "读回 {format:?} flipped={flip} stride={} len={}",
        pixels::STRIDE,
        bytes.len()
    );
    pixels::unpack(bytes, pixels::STRIDE, format, flip).unwrap()
}

// paint_scene 已执行真实导入、绘制和 finish。保持原批次，读回后直接交还，
// 不派发协议、不另采样、不借下一轮提交改变本帧资格。
fn draw(
    s: &mut NestedCompositor,
    renderer: &mut GlesRenderer,
    target: &mut GlesTarget<'_>,
    expected: &[WindowId],
    submitted: Result<(), SwapBuffersError>,
) -> (Vec<[u8; 3]>, Result<(), SwapBuffersError>) {
    let scene = if expected.is_empty() {
        Scene::Empty
    } else {
        Scene::Pair
    };
    let batch = s.paint_scene(renderer, target, (800, 600).into()).unwrap();
    assert_eq!(batch.roots.len(), expected.len());
    assert!(
        expected
            .iter()
            .all(|id| batch.roots.iter().any(|r| r.window == *id))
    );
    assert!(batch.changes.invalid.is_empty());
    let image = readback(renderer, target);
    pixels::check(&image, scene).unwrap();
    let result = s.complete_frame(batch, submitted);
    (image, result)
}

fn textures(s: &NestedCompositor, ids: [WindowId; 2]) -> [u32; 2] {
    let textures = ids.map(|id| {
        let w = &s.windows[&id];
        assert!(w.pending_buffer.is_none() && w.last_buffer_error.is_none());
        let tex = w.texture.as_ref().expect("缺少已导入纹理");
        assert_eq!((tex.width(), tex.height()), (384, 284));
        assert_eq!(tex.format(), Some(Fourcc::Xrgb8888));
        assert_ne!(tex.tex_id(), 0);
        tex.tex_id()
    });
    assert_ne!(textures[0], textures[1]);
    textures
}

fn exercise(renderer: &mut GlesRenderer) {
    // 两次分配始终同时存活。失败帧只写第二块，第一块留在已核验的空场；
    // 若重试跳过绘制，第一块仍是空场，不能靠沿用双窗旧像素通过。
    let mut allocate = || {
        let buffer: GlesRenderbuffer = renderer
            .create_buffer(Fourcc::Abgr8888, (800, 600).into())
            .unwrap();
        assert_eq!(buffer.format(), Some(Fourcc::Abgr8888));
        buffer
    };
    let mut empty_and_retry = allocate();
    let mut first_draw = allocate();
    let mut target = renderer.bind(&mut empty_and_retry).unwrap();
    let mut failure_target = renderer.bind(&mut first_draw).unwrap();
    let (mut d, mut s) = server();
    s.config.animation.enabled = false;
    s.request_action(Action::SetLayoutGrid);
    s.sync_layout_and_configure();
    assert_eq!(
        s.core.compositor.current_workspace().unwrap().layout,
        LayoutMode::Grid
    );
    assert!(s.windows.is_empty());
    draw(&mut s, renderer, &mut target, &[], Ok(())).1.unwrap();
    assert!(!s.needs_redraw);

    let mut windows = wire::pair(&mut d, &mut s);
    let ids = [windows[0].id, windows[1].id];
    let (first, failed) = draw(
        &mut s,
        renderer,
        &mut failure_target,
        &ids,
        Err(AlreadySwapped),
    );
    let imported = textures(&s, ids);
    wire::receive(&mut d, &mut s, &mut windows, Stage::Failed);
    assert!(
        matches!(failed, Err(AlreadySwapped)),
        "未保留原提交错误 {failed:?}"
    );

    // 两端都不重新 commit，同一对纹理重画出新批次，只有该批成功才能兑现原回调。
    assert_eq!(textures(&s, ids), imported);
    let (retry, accepted) = draw(&mut s, renderer, &mut target, &ids, Ok(()));
    accepted.unwrap();
    assert_eq!(textures(&s, ids), imported);
    if let Some(i) = first.iter().zip(&retry).position(|(a, b)| a != b) {
        panic!(
            "重画差异 ({}, {}) {:?} -> {:?}",
            i % 800,
            i / 800,
            first[i],
            retry[i]
        );
    }
    assert_eq!(first.len(), retry.len());
    wire::receive(&mut d, &mut s, &mut windows, Stage::Retried);
    wire::close(&mut d, &mut s, windows);
}
