//! 只检查启动器将实际交给 exec 的程序、参数和握手策略，不在测试进程改环境或启动桌面服务。
use super::*;
use std::{
    ffi::OsStr,
    fs::{self, DirBuilder, OpenOptions, Permissions},
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt, symlink},
    path::PathBuf,
};

/// 每例独占自己的目录，只清理由本次测试创建的入口。
struct Profile(PathBuf);

impl Profile {
    fn new(name: &str) -> Self {
        let path = env::temp_dir().join(format!("sky-ime-{}-{name}", std::process::id()));
        DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
    }

    fn file(&self) -> PathBuf {
        self.0.join("input-method")
    }

    fn write(&self, contents: &[u8]) {
        let mut file = OpenOptions::new()
            .write(true)
            .mode(0o600)
            .create_new(true)
            .open(self.file())
            .unwrap();
        file.write_all(contents).unwrap();
    }

    fn select(&self) -> io::Result<Option<(Command, StartPolicy)>> {
        ImeLauncher::command(None, Some(&self.0))
    }
}

impl Drop for Profile {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.file());
        let _ = fs::remove_dir(&self.0);
    }
}

#[test]
fn session_presets_select_only_the_foreground_executable_and_its_handshake() {
    for (value, program, arg, policy) in [
        ("fcitx5", "/usr/bin/fcitx5", "-D", StartPolicy::Grab),
        (
            "ibus",
            "/usr/lib/ibus/ibus-ui-gtk3",
            "--enable-wayland-im",
            StartPolicy::Preedit,
        ),
    ] {
        let profile = Profile::new(value);
        assert!(profile.select().unwrap().is_none());
        profile.write(format!("{value}\n").as_bytes());
        let (cmd, actual) = profile.select().unwrap().expect("应识别显式选择");
        assert_eq!(cmd.get_program(), OsStr::new(program));
        assert!(cmd.get_args().eq([OsStr::new(arg)]));
        assert!(actual == policy);
    }
}

#[test]
fn nested_stays_disabled_and_explicit_path_takes_precedence_even_on_error() {
    let profile = Profile::new("explicit");
    profile.write(b"fcitx5");
    assert!(ImeLauncher::command(None, None).unwrap().is_none());
    let (cmd, policy) = ImeLauncher::command(Some("/trusted/a b".into()), Some(&profile.0))
        .unwrap()
        .unwrap();
    assert_eq!(cmd.get_program(), OsStr::new("/trusted/a b"));
    assert_eq!(cmd.get_args().count(), 0);
    assert!(policy == StartPolicy::Direct);
    assert!(ImeLauncher::command(Some("wrong".into()), Some(&profile.0)).is_err());
}

#[test]
fn session_preset_is_never_a_path_or_command_line() {
    for (n, invalid) in [
        b"".as_slice(),
        b"other",
        b"fcitx5 -D",
        b"ibus\nfcitx5",
        b"/usr/bin/true",
        b"ibus\0",
        b"ibus;true",
        b"fcitx5\n\n",
        b"\xff",
        &[b'x'; 1024],
    ]
    .into_iter()
    .enumerate()
    {
        let profile = Profile::new(&format!("syntax-{n}"));
        profile.write(invalid);
        assert!(profile.select().is_err(), "错误地接受了第 {n} 个无效输入");
    }
}

#[test]
fn borrowed_paths_and_writable_profiles_cannot_select_a_trusted_service() {
    let profile = Profile::new("mode");
    profile.write(b"ibus");
    fs::set_permissions(profile.file(), Permissions::from_mode(0o622)).unwrap();
    assert!(profile.select().is_err());
    fs::set_permissions(profile.file(), Permissions::from_mode(0o600)).unwrap();
    let alias = Profile::new("symlink");
    symlink(profile.file(), alias.file()).unwrap();
    assert!(alias.select().is_err());
    fs::set_permissions(&profile.0, Permissions::from_mode(0o722)).unwrap();
    assert!(profile.select().is_err());
    assert!(ImeLauncher::command(None, Some(Path::new("relative"))).is_err());
}

#[test]
fn session_uses_the_layout_directory_and_never_creates_a_missing_profile() {
    use super::super::default_session_path_from_env;

    // 走与 session-kms.json 相同的目录解析，夹具不改进程的 HOME 或 XDG 环境。
    let root = Profile::new("config");
    let home = root.0.as_os_str();
    let config = root.0.join(".config");
    let path = default_session_path_from_env(None, Some(home), None);
    let xdg = default_session_path_from_env(Some(config.as_os_str()), None, None);
    assert_eq!(path, xdg);
    let directory = path.parent().unwrap();
    assert_eq!(directory, config.join("sky-mirror"));
    assert!(
        ImeLauncher::command(None, Some(directory))
            .unwrap()
            .is_none()
    );
    assert!(!config.exists());
    DirBuilder::new().mode(0o700).create(&config).unwrap();
    DirBuilder::new().mode(0o700).create(directory).unwrap();
    {
        let profile = Profile(directory.to_owned());
        profile.write(b"ibus\r\n");
        let (program, policy) = ImeLauncher::command(None, xdg.parent()).unwrap().unwrap();
        assert_eq!(program.get_program(), "/usr/lib/ibus/ibus-ui-gtk3");
        assert!(policy == StartPolicy::Preedit);
    }
    fs::remove_dir(config).unwrap();
}

#[test]
fn off_and_unterminated_names_are_exact_choices() {
    for (i, value) in [b"off".as_slice(), b"off\n", b"off\r\n"]
        .into_iter()
        .enumerate()
    {
        let profile = Profile::new(&format!("off-{i}"));
        profile.write(value);
        assert!(profile.select().unwrap().is_none());
    }
    let profile = Profile::new("eof");
    profile.write(b"fcitx5");
    let (cmd, policy) = profile.select().unwrap().unwrap();
    assert_eq!(cmd.get_program(), "/usr/bin/fcitx5");
    assert!(policy == StartPolicy::Grab);
}

#[test]
fn aliases_cannot_delegate_input_method_selection() {
    let original = Profile::new("original");
    original.write(b"ibus");
    let alias = Profile::new("dir-link");
    symlink(&original.0, alias.file()).unwrap();
    assert!(ImeLauncher::command(None, Some(&alias.file())).is_err());
    {
        let linked = Profile::new("file-link");
        fs::hard_link(original.file(), linked.file()).unwrap();
        assert!(linked.select().is_err());
        assert!(original.select().is_err());
    }
    // 去掉额外引用后，不应永久拒绝已恢复为单一链接的文件。
    assert!(original.select().unwrap().is_some());
}

#[test]
fn a_pipe_without_a_writer_cannot_block_login() {
    use smithay::reexports::rustix::fs::{CWD, Mode, mkfifoat};
    use std::sync::mpsc;

    let profile = Profile::new("fifo");
    mkfifoat(CWD, profile.file(), Mode::RUSR | Mode::WUSR).unwrap();
    let directory = profile.0.clone();
    let (tx, rx) = mpsc::channel();
    let worker = thread::spawn(move || {
        let result = ImeLauncher::command(None, Some(&directory));
        let _ = tx.send(result.err().map(|err| err.kind()));
    });
    // 如果漏掉 NONBLOCK，限时失败并打开另一端解阻。不能让失败路径挂起测试套件。
    let result = rx.recv_timeout(Duration::from_secs(2));
    if result.is_err() {
        let _writer = OpenOptions::new()
            .read(true)
            .write(true)
            .open(profile.file())
            .unwrap();
        panic!("输入法选择阻塞或工作线程异常退出");
    }
    worker.join().unwrap();
    assert_eq!(result.unwrap(), Some(io::ErrorKind::PermissionDenied));
}
