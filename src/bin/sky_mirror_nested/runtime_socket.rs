//! Nested 的运行目录选择、监听器绑定与目录守卫。

use smithay::reexports::wayland_server::ListeningSocket;
use std::{
    ffi::OsStr,
    io::ErrorKind,
    path::{Path, PathBuf},
};

type SocketResult<T> = Result<T, Box<dyn std::error::Error>>;

// 逐层检查而不是跟随链接后再检查目标。sticky 父目录还要求下一层属主可信。
fn runtime_metadata(path: &Path, uid: u32) -> SocketResult<std::fs::Metadata> {
    use std::os::unix::fs::MetadataExt;
    use std::path::Component;
    if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
        return Err(format!("XDG_RUNTIME_DIR 必须是无 .. 的绝对路径: {path:?}").into());
    }
    let mut clean = PathBuf::new();
    let mut parts = path.components().peekable();
    while let Some(part) = parts.next() {
        clean.push(part);
        let meta = clean
            .symlink_metadata()
            .map_err(|e| format!("检查运行目录 {clean:?} 失败: {e}"))?;
        if !meta.is_dir() || (meta.uid() != uid && meta.uid() != 0) {
            return Err(format!(
                "运行目录 {clean:?} 不是可信属主的真实目录 (uid={})",
                meta.uid()
            )
            .into());
        }
        if parts.peek().is_none() {
            return Ok(meta);
        }
        if meta.mode() & 0o022 != 0 && meta.mode() & 0o1000 == 0 {
            return Err(format!("运行目录父级可被其他用户替换: {clean:?}").into());
        }
    }
    unreachable!("绝对路径至少包含根目录")
}

fn wslg_display(dir: &Path, display: &OsStr) -> bool {
    use std::os::unix::fs::FileTypeExt;
    let path = Path::new(display);
    let Some(name) = path.file_name() else {
        return false;
    };
    let child = dir.join(name);
    (display == name || display == child.as_os_str())
        && child
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_socket())
}

pub(super) enum Runtime {
    Provided(PathBuf, std::fs::Metadata),
    Private(&'static str),
    Wslg,
}

impl Runtime {
    /// 独立会话只接受调用者自己的真实目录，不探测上游显示或选择临时根。
    #[cfg(test)]
    pub(super) fn for_session(raw: Option<std::ffi::OsString>, uid: u32) -> SocketResult<Self> {
        use std::os::unix::fs::MetadataExt;
        if uid == 0 {
            return Err("独立会话不能以 root 运行".into());
        }
        let path = PathBuf::from(raw.ok_or("独立会话需要 XDG_RUNTIME_DIR")?);
        let meta = runtime_metadata(&path, uid)?;
        if meta.uid() != uid || meta.mode() & 0o7777 != 0o700 {
            return Err("独立会话运行目录必须属于当前用户且权限为 0700".into());
        }
        Ok(Self::Provided(path, meta))
    }

    pub(super) fn from_env() -> SocketResult<Self> {
        use std::os::unix::fs::MetadataExt;
        let Some(raw) = std::env::var_os("XDG_RUNTIME_DIR") else {
            return Ok(Self::Private("未设置 XDG_RUNTIME_DIR"));
        };
        if raw.is_empty() {
            return Ok(Self::Private("XDG_RUNTIME_DIR 为空"));
        }
        let path = PathBuf::from(raw);
        let uid = smithay::reexports::rustix::process::geteuid().as_raw();
        let meta = runtime_metadata(&path, uid)?;
        let mode = meta.mode() & 0o7777;
        if meta.uid() == uid && mode == 0o700 {
            return Ok(Self::Provided(path, meta));
        }
        if path.as_os_str() == "/mnt/wslg/runtime-dir"
            && std::env::var_os("WAYLAND_SOCKET").is_none()
            && std::env::var_os("WAYLAND_DISPLAY")
                .is_some_and(|display| wslg_display(&path, &display))
        {
            return Ok(Self::Wslg);
        }
        Err(format!(
            "XDG_RUNTIME_DIR {path:?} 必须属于 uid {uid} 且权限为 0700，实际 uid={} mode={mode:04o}",
            meta.uid()
        ).into())
    }
}

struct RuntimeDir {
    path: PathBuf,
    original: std::fs::Metadata,
    private: bool,
}

impl RuntimeDir {
    fn private(root: &Path) -> SocketResult<Self> {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt};
        let parent = root
            .symlink_metadata()
            .map_err(|e| format!("检查临时根 {root:?} 失败: {e}"))?;
        if !parent.is_dir() || parent.uid() != 0 || parent.mode() & 0o1000 == 0 {
            return Err(format!("不可信的临时根 {root:?}").into());
        }
        let uid = smithay::reexports::rustix::process::geteuid().as_raw();
        let pid = std::process::id();
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        for i in 0..16 {
            let path = root.join(format!("sm-{uid}-{pid}-{stamp:x}-{i}"));
            match std::fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => {
                    let original = path
                        .symlink_metadata()
                        .map_err(|e| format!("复核新目录 {path:?} 失败: {e}"))?;
                    let dir = Self {
                        path,
                        original,
                        private: true,
                    };
                    dir.check()?;
                    return Ok(dir);
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("创建私有运行目录 {path:?} 失败: {e}").into()),
            }
        }
        Err(format!("在 {root:?} 创建私有运行目录连续重名").into())
    }

    fn same_directory(&self, meta: &std::fs::Metadata) -> bool {
        use std::os::unix::fs::MetadataExt;
        meta.is_dir()
            && meta.uid() == smithay::reexports::rustix::process::geteuid().as_raw()
            && meta.dev() == self.original.dev()
            && meta.ino() == self.original.ino()
    }

    fn check(&self) -> SocketResult<()> {
        use std::os::unix::fs::MetadataExt;
        let uid = smithay::reexports::rustix::process::geteuid().as_raw();
        let meta = runtime_metadata(&self.path, uid)?;
        if !self.same_directory(&meta) || meta.mode() & 0o7777 != 0o700 {
            return Err(format!("运行目录 {:?} 身份改变或权限不是 0700", self.path).into());
        }
        Ok(())
    }
}

impl Drop for RuntimeDir {
    fn drop(&mut self) {
        if !self.private {
            return;
        }
        if !self
            .path
            .symlink_metadata()
            .is_ok_and(|m| self.same_directory(&m))
        {
            eprintln!("私有运行目录身份不明，保留 {:?}", self.path);
        } else if let Err(e) = std::fs::remove_dir(&self.path) {
            eprintln!("保留无法清理的私有目录 {:?}: {e}", self.path);
        }
    }
}

// 监听器先释放。目录描述符让库的锁、绑定及 Drop 始终指向同一目录。
pub(super) struct BoundSocket {
    pub(super) listener: ListeningSocket,
    pub(super) name: String,
    _dir: RuntimeDir,
    _handle: std::fs::File,
}

fn occupied(path: &Path) -> SocketResult<bool> {
    match path.symlink_metadata() {
        Ok(meta) => {
            eprintln!("跳过已占用的 Wayland 路径 {path:?} {:?}", meta.file_type());
            Ok(true)
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("检查 Wayland 路径 {path:?} 失败: {e}").into()),
    }
}

pub(super) fn bind_wayland_socket(
    runtime: Runtime,
    wayland_host: bool,
) -> SocketResult<BoundSocket> {
    use smithay::reexports::wayland_server::BindError;
    use std::os::{fd::AsRawFd, unix::ffi::OsStrExt};
    let dir = match runtime {
        Runtime::Provided(path, original) => RuntimeDir {
            path,
            original,
            private: false,
        },
        Runtime::Wslg if !wayland_host => return Err("WSLg 上游未通过 Wayland 初始化".into()),
        fallback => {
            let reason = match fallback {
                Runtime::Private(reason) => reason,
                _ => "WSLg 运行目录仅可用于宿主",
            };
            eprintln!("[Wayland] {reason}，为本次监听创建私有目录");
            RuntimeDir::private(Path::new("/tmp"))?
        }
    };
    dir.check()?;
    let handle = std::fs::File::open(&dir.path)
        .map_err(|e| format!("打开运行目录 {:?} 失败: {e}", dir.path))?;
    if !dir.same_directory(&handle.metadata()?) {
        return Err("运行目录已被替换".into());
    }
    let pinned = PathBuf::from(format!("/proc/self/fd/{}", handle.as_raw_fd()));
    for i in 1..64 {
        let name = format!("sky-mirror-{i}");
        let path = dir.path.join(&name);
        if path.as_os_str().as_bytes().len() >= 108 {
            return Err(format!("Wayland socket 路径过长 (最多 107 字节): {path:?}").into());
        }
        let local = pinned.join(&name);
        // 库会截断锁并尝试清理旧 socket，已有条目（包括悬空链接）一律跳过。
        if occupied(&local)? || occupied(&local.with_extension("lock"))? {
            continue;
        }
        dir.check()?;
        let listener = match ListeningSocket::bind_absolute(local) {
            Ok(listener) => listener,
            Err(BindError::AlreadyInUse) => continue,
            Err(e) => return Err(format!("绑定 Wayland socket {path:?} 失败: {e}").into()),
        };
        dir.check()?;
        let name = if dir.private {
            eprintln!("[Wayland] 子客户端 XDG_RUNTIME_DIR={}", dir.path.display());
            path.into_os_string()
                .into_string()
                .map_err(|_| "私有路径无法发布")?
        } else {
            name
        };
        return Ok(BoundSocket {
            listener,
            name,
            _handle: handle,
            _dir: dir,
        });
    }
    Err(format!("运行目录 {:?} 中的 Wayland 名称 1..63 已耗尽", dir.path).into())
}

#[cfg(test)]
pub(super) fn with_private_test_dir(run: impl FnOnce(&Path)) {
    let dir = RuntimeDir::private(Path::new("/tmp")).unwrap();
    run(&dir.path);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{os::unix::net::UnixStream, process::Command};

    #[test]
    fn runtime_directory_permissions() {
        use std::fs;
        use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};

        const CASE: &str = "SM_TEST_RUNTIME_MODE";
        if let Some(mode) = std::env::var_os(CASE) {
            if mode == "missing" || mode == "empty" {
                let value = std::env::var_os("XDG_RUNTIME_DIR");
                let bound = bind_wayland_socket(Runtime::from_env().unwrap(), false).unwrap();
                assert_eq!(value, std::env::var_os("XDG_RUNTIME_DIR"));
                assert!(Path::new(&bound.name).is_absolute());
                let _client = UnixStream::connect(&bound.name).unwrap();
                assert!(bound.listener.accept().unwrap().is_some());
                return;
            }
            let dir = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap());
            assert!(dir.starts_with(std::env::temp_dir()));
            let socket = dir.join("sky-mirror-1");
            let result =
                Runtime::from_env().and_then(|runtime| bind_wayland_socket(runtime, false));
            if let Ok(bound) = result {
                assert!(socket.symlink_metadata().unwrap().file_type().is_socket());
                assert_eq!(bound.name, "sky-mirror-1");
                let _client = UnixStream::connect(&socket).unwrap();
                assert!(bound.listener.accept().unwrap().is_some());
                eprintln!("listener created in {mode:?}");
                drop(bound);
                assert_eq!(mode, "0700", "accepted non-private XDG_RUNTIME_DIR");
            } else {
                let error = result.err().unwrap().to_string();
                assert_eq!(mode, "0755", "{error}");
                assert!(error.contains("0700"), "{error}");
            }
            return;
        }

        let root = std::env::temp_dir().join(format!("sm-mode-{}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        assert_eq!(root.symlink_metadata().unwrap().mode() & 0o7777, 0o700);
        let run = |mode: &str, path: Option<&Path>| {
            let mut command = Command::new("timeout");
            command
                .arg("10s")
                .arg(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "linux_nested::runtime_socket::tests::runtime_directory_permissions",
                    "--nocapture",
                ])
                .env(CASE, mode)
                .env_remove("XDG_RUNTIME_DIR");
            if let Some(path) = path {
                command.env("XDG_RUNTIME_DIR", path);
            }
            let output = command.output().unwrap();
            eprintln!("{mode}: {output:?}");
            assert!(output.status.success());
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        };
        for mode in ["0700", "0755"] {
            let dir = root.join(mode);
            fs::create_dir(&dir).unwrap();
            let bits = u32::from_str_radix(mode, 8).unwrap();
            fs::set_permissions(&dir, fs::Permissions::from_mode(bits)).unwrap();
            let before = dir.symlink_metadata().unwrap();
            assert_eq!(
                before.uid(),
                smithay::reexports::rustix::process::geteuid().as_raw()
            );
            assert_eq!(before.mode() & 0o7777, bits);
            run(mode, Some(&dir));
            let after = dir.symlink_metadata().unwrap();
            assert_eq!(
                (before.ino(), before.uid(), before.mode()),
                (after.ino(), after.uid(), after.mode())
            );
            assert!(dir.read_dir().unwrap().next().is_none());
            fs::remove_dir(&dir).unwrap();
        }
        fs::remove_dir(root).unwrap();
        run("missing", None);
        run("empty", Some(Path::new("")));
    }

    #[test]
    fn runtime_directory_private_instances_and_conflicts() {
        use std::os::unix::fs::{MetadataExt, symlink};
        let first = bind_wayland_socket(Runtime::Private("test"), false).unwrap();
        let second = bind_wayland_socket(Runtime::Private("test"), false).unwrap();
        let dir = Path::new(&first.name).parent().unwrap().to_owned();
        assert!(dir.is_absolute());
        assert_ne!(Some(dir.as_path()), Path::new(&second.name).parent());
        assert_eq!(dir.metadata().unwrap().mode() & 0o7777, 0o700);
        assert!(wslg_display(&dir, OsStr::new("sky-mirror-1")));
        assert!(!wslg_display(&dir, OsStr::new("../sky-mirror-1")));
        let lock = dir.join("sky-mirror-2.lock");
        let link = dir.join("sky-mirror-3");
        std::fs::write(&lock, b"keep").unwrap();
        symlink(&first.name, &link).unwrap();
        assert!(!wslg_display(&dir, link.as_os_str()));
        let other = bind_wayland_socket(
            Runtime::Provided(dir.clone(), dir.metadata().unwrap()),
            false,
        )
        .unwrap();
        assert_eq!(other.name, "sky-mirror-4");
        let _client = UnixStream::connect(dir.join(&other.name)).unwrap();
        assert!(other.listener.accept().unwrap().is_some());
        drop(other);
        assert_eq!(std::fs::read(&lock).unwrap(), b"keep");
        assert_eq!(std::fs::read_link(&link).unwrap(), Path::new(&first.name));
        std::fs::remove_file(link).unwrap();
        std::fs::remove_file(lock).unwrap();
        drop(second);
        let _client = UnixStream::connect(&first.name).unwrap();
        assert!(first.listener.accept().unwrap().is_some());
        drop(first);
        assert!(!dir.try_exists().unwrap());
    }

    #[test]
    fn runtime_directory_rejects_links_and_replacement() {
        use std::os::unix::fs::{DirBuilderExt, symlink};
        let uid = smithay::reexports::rustix::process::geteuid().as_raw();
        let private = RuntimeDir::private(Path::new("/tmp")).unwrap();
        let dir = &private.path;
        let link = dir.join("link");
        symlink(dir, &link).unwrap();
        for path in [
            PathBuf::from("relative"),
            dir.join(".."),
            link.join(""),
            link.join("link"),
            dir.join("missing"),
        ] {
            assert!(runtime_metadata(&path, uid).is_err(), "{path:?}");
        }
        std::fs::remove_file(link).unwrap();

        let original = dir.join("original");
        let replaced = dir.join("replaced");
        let create = || {
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&original)
                .unwrap()
        };
        create();
        let bound = bind_wayland_socket(
            Runtime::Provided(original.clone(), original.metadata().unwrap()),
            false,
        )
        .unwrap();
        std::fs::rename(&original, &replaced).unwrap();
        create();
        let sentinel = original.join(&bound.name);
        std::fs::write(&sentinel, b"keep").unwrap();
        drop(bound);
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"keep");
        std::fs::remove_file(sentinel).unwrap();
        std::fs::remove_dir(original).unwrap();
        std::fs::remove_dir(replaced).unwrap();
    }
}
