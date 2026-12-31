//! 启动实际二进制。用相对运行目录拦住无参 Linux 对照，避免连接到真实宿主。
use std::{
    env,
    ffi::OsStr,
    fs,
    process::{Command, Output},
    sync::atomic::{AtomicUsize, Ordering},
};

fn invoke(args: &[&OsStr]) -> Output {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let root = env::temp_dir().join(format!(
        "sky-entry-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let mut dir = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        dir.mode(0o700);
    }
    dir.create(&root).unwrap();
    let config = root.join("sky-mirror");
    let runtime = root.join("relative-runtime");
    dir.create(&config).unwrap();
    dir.create(&runtime).unwrap();
    let files = [
        (config.join("config.json"), b"original config".as_slice()),
        (config.join("session.json"), b"original session".as_slice()),
    ];
    for (path, bytes) in &files {
        fs::write(path, bytes).unwrap();
    }

    let output = Command::new(env!("CARGO_BIN_EXE_sky_mirror_nested"))
        .args(args)
        .env_clear()
        .current_dir(&root)
        .env("HOME", &root)
        .env("XDG_CONFIG_HOME", &root)
        .env("XDG_RUNTIME_DIR", "relative-runtime")
        .output()
        .unwrap();

    // 逐件回读，仅清理本例创建的文件。套接字、锁或其他遗留会使空目录删除失败。
    for (path, bytes) in files {
        assert_eq!(fs::read(&path).unwrap(), bytes);
        fs::remove_file(path).unwrap();
    }
    fs::remove_dir(runtime).unwrap();
    fs::remove_dir(config).unwrap();
    fs::remove_dir(root).unwrap();
    output
}

#[test]
fn no_arguments_keep_the_original_startup_path() {
    let output = invoke(&[]);
    assert!(output.stdout.is_empty(), "{output:?}");
    let diagnostic = std::str::from_utf8(&output.stderr).unwrap();
    if cfg!(feature = "smithay-linux") {
        assert_eq!(output.status.code(), Some(1));
        assert!(diagnostic.contains("XDG_RUNTIME_DIR") && diagnostic.contains("relative-runtime"));
    } else {
        assert_eq!(output.status.code(), Some(0));
        assert!(diagnostic.contains("cargo run --features smithay-linux --bin sky_mirror_nested"));
    }
}

#[test]
fn help_runs_without_a_backend() {
    for flag in ["--help", "-h"] {
        let output = invoke(&[OsStr::new(flag)]);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
        let help = std::str::from_utf8(&output.stdout).unwrap();
        assert_eq!(
            help.lines().next(),
            Some("用法: sky_mirror_nested [--help | -h]")
        );
        assert!(!help.contains("--session"));
    }
}

#[test]
fn standalone_session_request_never_falls_back_to_nested() {
    let output = invoke(&[OsStr::new("--session")]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert_eq!(
        output.stderr,
        "sky_mirror_nested 当前不支持独立会话。\n".as_bytes()
    );
}

fn assert_usage_error(args: &[&OsStr]) {
    let output = invoke(args);
    assert_eq!(output.status.code(), Some(1), "{args:?} {output:?}");
    assert!(output.stdout.is_empty(), "{args:?} {output:?}");
    // 固定诊断，不能拼入参数原文，也不能因第一个参数可识别而忽略后续参数。
    assert_eq!(
        output.stderr,
        "用法: sky_mirror_nested [--help | -h]\n".as_bytes(),
        "{args:?}"
    );
}

#[test]
fn malformed_arguments_are_rejected_without_echoing_them() {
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
        assert_usage_error(&args.iter().map(OsStr::new).collect::<Vec<_>>());
    }
}

#[cfg(unix)]
#[test]
fn non_utf8_arguments_are_usage_errors() {
    use std::os::unix::ffi::OsStrExt;
    let invalid = OsStr::from_bytes(b"--session\xff");
    assert_usage_error(&[invalid]);
    assert_usage_error(&[OsStr::new("--help"), invalid]);
}
