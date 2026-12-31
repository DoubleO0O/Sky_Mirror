//! 用真实的日志原型验证分流。只有无参对照允许进入持续运行的模拟循环。
use std::{
    env,
    ffi::OsStr,
    fs,
    io::{BufRead, BufReader, Read},
    process::{Child, Command, Output, Stdio},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    thread,
    time::{Duration, Instant},
};

const SESSION: &str = r#"{"current_workspace":73,"focus":{"workspace":73,"slot":0,"window":42},
"workspaces":[{"id":73,"layout":"Fullscreen","slots":[{"id":0,"content":{"Single":42}}]}],
"next_window_id":43}"#;

// 必须依次看到启动、恢复私有会话和完整首帧，防止把卡在启动中误判为无参成功。
const FIRST_FRAME: &str = concat!(
    "[Sky Mirror] Starting...\n",
    "[Backend] DRM backend created\n",
    "[WindowRegistry] Created mock window 1\n",
    "[Workspace] Assigned window 1 to workspace 0, slot 0\n",
    "[Focus] workspace=0, slot=0, window=Some(1)\n",
    "[WindowRegistry] Created mock window 2\n",
    "[Workspace] Assigned window 2 to workspace 0, slot 1\n",
    "[Focus] workspace=0, slot=0, window=Some(1)\n",
    "[WindowRegistry] Created mock window 3\n",
    "[Workspace] Assigned window 3 to workspace 0, slot 2\n",
    "[Focus] workspace=0, slot=0, window=Some(1)\n",
    "[Focus] workspace=73, slot=0, window=Some(42)\n",
    "[Session] Loaded session from sky_mirror_session.json\n",
    "[Core] EventLoop created\n",
    "[Core] EventLoop started\n",
    "[Backend] DRM initialized\n",
    "[Render] workspace=73, commands=[DrawWindow { window: 42, ",
    "metadata: Some(RenderWindowMetadata { title: \"Restored Window 42\", ",
    "app_id: Some(\"sky-mirror.restored\"), kind: Mock, alive: true }), ",
    "rect: Rect { x: 0, y: 0, width: 1920, height: 1080 }, focused: true, z_index: 10 }]\n",
);

/// 只持有本例启动的直接子进程。读线程创建或等待失败时也先终止、回收再离开作用域。
struct Prototype(Child);

impl Drop for Prototype {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn invoke(args: &[&OsStr]) -> Output {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = env::temp_dir().join(format!(
        "sky-prototype-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&dir).unwrap();
    let file = dir.join("sky_mirror_session.json");
    fs::write(&file, SESSION).unwrap();

    let rendered = AtomicBool::new(false);
    #[derive(Debug, PartialEq)]
    enum Stop {
        Exited,
        FirstFrame,
        Timeout,
    }
    let (output, stopped) = thread::scope(|scope| {
        let mut child = Prototype(
            Command::new(env!("CARGO_BIN_EXE_sky_mirror"))
                .args(args)
                .current_dir(&dir)
                .env_clear()
                .env("HOME", &dir)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        // 两路并读，首帧按完整行判定。即使旧入口忽略参数也不等模拟循环自行结束。
        let mut out = BufReader::new(child.0.stdout.take().unwrap()).take(65536);
        let mut err = child.0.stderr.take().unwrap().take(65536);
        let seen = &rendered;
        let stdout = scope.spawn(move || {
            let mut bytes = Vec::new();
            while out.read_until(b'\n', &mut bytes).unwrap() != 0 {
                if bytes == FIRST_FRAME.as_bytes() {
                    seen.store(true, Ordering::Relaxed);
                }
            }
            bytes
        });
        let stderr = scope.spawn(move || {
            let mut bytes = Vec::new();
            err.read_to_end(&mut bytes).unwrap();
            bytes
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        let stopped = loop {
            if child.0.try_wait().unwrap().is_some() {
                break Stop::Exited;
            }
            if rendered.load(Ordering::Relaxed) {
                child.0.kill().unwrap();
                break Stop::FirstFrame;
            }
            if Instant::now() >= deadline {
                child.0.kill().unwrap();
                break Stop::Timeout;
            }
            thread::sleep(Duration::from_millis(5));
        };
        let status = child.0.wait().unwrap();
        let stdout = stdout.join().unwrap();
        let stderr = stderr.join().unwrap();
        (
            Output {
                status,
                stdout,
                stderr,
            },
            stopped,
        )
    });

    assert_eq!(fs::read(&file).unwrap(), SESSION.as_bytes());
    fs::remove_file(file).unwrap();
    fs::remove_dir(dir).unwrap();
    assert_ne!(stopped, Stop::Timeout, "原型超时 {args:?} {output:?}");
    if args.is_empty() {
        assert_eq!(stopped, Stop::FirstFrame, "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
    } else {
        assert_eq!(
            stopped,
            Stop::Exited,
            "带参误入模拟循环 {args:?} {output:?}"
        );
    }
    output
}

#[test]
fn no_arguments_restore_the_session_and_render_the_first_frame() {
    invoke(&[]);
}

#[test]
fn help_describes_the_log_prototype() {
    for flag in ["--help", "-h"] {
        let output = invoke(&[OsStr::new(flag)]);
        assert_eq!(output.status.code(), Some(0));
        assert_eq!(output.stdout, "用法: sky_mirror [--help | -h]\n无参数运行日志原型，模拟输入和绘制，不启动独立会话。\n".as_bytes());
        assert!(output.stderr.is_empty());
    }
}

#[test]
fn session_never_enters_the_simulator() {
    let output = invoke(&[OsStr::new("--session")]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        output.stderr,
        "sky_mirror 日志原型不支持独立会话。\n".as_bytes()
    );
    assert!(output.stdout.is_empty());
}

fn usage_error(args: &[&OsStr]) {
    let output = invoke(args);
    assert_eq!(output.status.code(), Some(1), "{args:?} {output:?}");
    assert!(output.stdout.is_empty(), "{args:?} {output:?}");
    assert_eq!(
        output.stderr,
        "用法: sky_mirror [--help | -h]\n".as_bytes(),
        "{args:?}"
    );
}

#[test]
fn malformed_arguments_never_echo_the_input() {
    for args in [
        &[""][..],
        &["--"],
        &["--unknown\nprivate"],
        &["--session="],
        &["--session=private"],
        &["--help", "--help"],
        &["--session", "--session"],
        &["--session", "--help"],
        &["--help", "--session"],
        &["-h", ""],
        &["--", "--session"],
        &["--session", "private", "-h"],
    ] {
        usage_error(&args.iter().map(OsStr::new).collect::<Vec<_>>());
    }
}

#[cfg(unix)]
#[test]
fn non_utf8_arguments_are_usage_errors() {
    use std::os::unix::ffi::OsStrExt;
    let invalid = OsStr::from_bytes(b"--session\xff");
    usage_error(&[invalid]);
    usage_error(&[OsStr::new("--help"), invalid]);
}
