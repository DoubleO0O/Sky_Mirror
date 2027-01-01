use super::*;
use crate::linux_nested::{NestedClientData, runtime_socket::with_private_test_dir};
use smithay::reexports::rustix::{
    fs::inotify,
    io::{FdFlags, fcntl_getfd},
};
use std::{
    collections::BTreeMap,
    env,
    ffi::OsStr,
    fmt, fs,
    io::{self, Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, FileTypeExt, symlink},
        net::UnixStream,
    },
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::Duration,
};

mod rename;

const CASE: &str = "SM_TEST_SESSION_ACQUIRE";

fn mkdir(dir: &Path) {
    fs::DirBuilder::new().mode(0o700).create(dir).unwrap();
}

// 收集完路径再读链接，避免把枚举 /proc/self/fd 临时打开的目录算进去。
pub(super) fn descriptors() -> BTreeMap<PathBuf, PathBuf> {
    let paths: Vec<_> = fs::read_dir("/proc/self/fd")
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    paths
        .into_iter()
        .filter_map(|path| match fs::read_link(&path) {
            Ok(target) => Some((path, target)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => panic!("{path:?}: {e}"),
        })
        .collect()
}

// 隔离环境和 fd 表，禁止子进程继承宿主地址。监测历史目录，收尾后实读作正控。
fn isolated(root: &Path, runtime: Option<&Path>, case: &str) {
    isolated_case(
        root,
        runtime,
        case,
        "linux_nested::session::tests::denial_releases_display_and_listener",
    );
}

// 父级持有两个原始写句柄。并发 fork 可能暂时共享同一打开文件，CLOEXEC 只在
// exec 时生效，因此须由父级把最后一次关闭明确留在静默窗和两次读回正控之后。
fn seed_config(config: &Path) -> ([PathBuf; 2], [fs::File; 2]) {
    let files = [config.join("session.json"), config.join("session-kms.json")];
    let seeds = files.each_ref().map(|path| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .unwrap();
        assert!(fcntl_getfd(&file).unwrap().contains(FdFlags::CLOEXEC));
        file.write_all(b"keep").unwrap();
        file
    });
    (files, seeds)
}

fn watch_config(config: &Path) -> (fs::File, i32) {
    let watch =
        inotify::init(inotify::CreateFlags::NONBLOCK | inotify::CreateFlags::CLOEXEC).unwrap();
    let wd = inotify::add_watch(&watch, config, inotify::WatchFlags::ALL_EVENTS).unwrap();
    (fs::File::from(watch), wd)
}

struct WatchRead {
    read: io::Result<usize>,
    raw: Vec<u8>,
}

impl WatchRead {
    // 单次非阻塞读取。成功读到零字节也不得当作静默，不重试、不筛选事件。
    fn once(events: &mut fs::File) -> Self {
        let mut raw = vec![0; 4096];
        let read = events.read(&mut raw);
        raw.truncate(read.as_ref().copied().unwrap_or(0));
        Self { read, raw }
    }

    fn quiet(&self) -> bool {
        matches!(&self.read, Err(e) if e.kind() == io::ErrorKind::WouldBlock)
    }
}

struct WatchEvent<'a> {
    wd: i32,
    mask: u32,
    cookie: u32,
    len: u32,
    name: &'a OsStr,
}

// Linux inotify_event 固定头为四个本机序的 32 位字段，len 含名称终止符和填充。
// 先验完整头部再取定长字段。截断或缺少终止符时保留整条未解码尾部。
fn decode_events(mut raw: &[u8]) -> (Vec<WatchEvent<'_>>, &[u8]) {
    let mut records = Vec::new();
    while let Some((header, body)) = raw.split_first_chunk::<16>() {
        let wd = i32::from_ne_bytes(header[0..4].try_into().unwrap());
        let mask = u32::from_ne_bytes(header[4..8].try_into().unwrap());
        let cookie = u32::from_ne_bytes(header[8..12].try_into().unwrap());
        let len = u32::from_ne_bytes(header[12..16].try_into().unwrap());
        let Some((padded, rest)) = body.split_at_checked(len as usize) else {
            break;
        };
        let name = if padded.is_empty() {
            OsStr::new("")
        } else if let Some(end) = padded.iter().position(|&b| b == 0) {
            OsStr::from_bytes(&padded[..end])
        } else {
            break;
        };
        records.push(WatchEvent {
            wd,
            mask,
            cookie,
            len,
            name,
        });
        raw = rest;
    }
    (records, raw)
}

impl fmt::Debug for WatchRead {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "read={:?} raw={:02x?}", self.read, self.raw)?;
        let (records, tail) = decode_events(&self.raw);
        for WatchEvent {
            wd,
            mask,
            cookie,
            len,
            name,
        } in records
        {
            write!(
                f,
                " [wd={wd} mask={mask:#010x} cookie={cookie} len={len} name={name:?}]"
            )?;
        }
        write!(f, " undecoded={:02x?}", tail)
    }
}

// 一个用例独占进程、私有配置和运行目录，子进程只运行指定测试。
pub(super) fn isolated_case(root: &Path, runtime: Option<&Path>, case: &str, test: &str) {
    let config = root.join("sky-mirror");
    mkdir(&config);
    let (files, seeds) = seed_config(&config);
    let (mut events, _) = watch_config(&config);
    let mut child = Command::new("timeout");
    child
        .env_clear()
        .current_dir(root)
        .args(["-k", "2s", if case == "protocol" { "30s" } else { "10s" }])
        .arg(env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env("HOME", root)
        .env("XDG_CONFIG_HOME", root)
        .env(CASE, case);
    if let Some(dir) = runtime {
        child.env("XDG_RUNTIME_DIR", dir);
    }
    let output = child
        .output()
        .unwrap_or_else(|e| panic!("SESSION_WATCH case={case} test={test} child={e:?}"));
    let first = WatchRead::once(&mut events);
    // 子进程的两个输出流按原字节保留，避免非 UTF-8 内容在诊断时丢失。
    let evidence = || {
        format!(
            "SESSION_WATCH case={case} test={test} status={:?} stdout={:?} stderr={:?} {first:?}",
            output.status, output.stdout, output.stderr
        )
    };
    assert!(first.quiet(), "{}", evidence());
    for file in &files {
        let content = fs::read(file).unwrap_or_else(|e| panic!("{} {file:?}: {e:?}", evidence()));
        assert_eq!(content, b"keep", "{} {file:?}", evidence());
        let control = WatchRead::once(&mut events);
        assert!(
            matches!(control.read, Ok(n) if n > 0),
            "{} {file:?} control={control:?}",
            evidence()
        );
    }
    drop(seeds);
    for file in files {
        fs::remove_file(&file).unwrap_or_else(|e| panic!("{} unlink {file:?}: {e:?}", evidence()));
    }
    fs::remove_dir(&config).unwrap_or_else(|e| panic!("{} rmdir {config:?}: {e:?}", evidence()));
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "{} output={output:?}",
        evidence()
    );
}

// 两次各用全新目录和队列。负控独立 open 后写回相同内容，不能靠读回 keep 判静默。
// 原件和额外写句柄都保留至单读后，检查 OPEN、MODIFY，不依赖并发 fork 下的最后关闭时刻。
#[test]
fn config_watch_rejects_independent_write() {
    for write in [false, true] {
        with_private_test_dir(|dir| {
            let (files, seeds) = seed_config(dir);
            let (mut events, wd) = watch_config(dir);
            let writer = write.then(|| {
                let mut file = fs::OpenOptions::new().write(true).open(&files[0]).unwrap();
                file.write_all(b"keep").unwrap();
                file
            });
            let sample = WatchRead::once(&mut events);
            if write {
                assert!(
                    !sample.quiet() && matches!(sample.read, Ok(n) if n > 0),
                    "{sample:?}"
                );
                let (records, tail) = decode_events(&sample.raw);
                assert!(tail.is_empty(), "{sample:?}");
                let mut seen = inotify::ReadFlags::empty();
                for event in records {
                    if event.wd == wd && event.name == "session.json" {
                        seen |= inotify::ReadFlags::from_bits_retain(event.mask);
                    }
                }
                assert!(
                    seen.contains(inotify::ReadFlags::OPEN | inotify::ReadFlags::MODIFY),
                    "{sample:?}"
                );
                eprintln!(
                    "SESSION_WATCH control=independent_write result=rejected name=session.json open=true modify=true"
                );
            } else {
                assert!(sample.quiet(), "{sample:?}");
                eprintln!("SESSION_WATCH control=quiet result=WouldBlock");
            }
            drop((writer, seeds));
            for file in files {
                fs::remove_file(file).unwrap();
            }
        });
    }
}

// 只有测试借用监听器执行 connect、accept 和 Display 插入。未派发任何协议请求。
fn deny(dir: &Path, name: &str, replace: bool) {
    let socket = dir.join(name);
    let lock = socket.with_extension("lock");
    let retired = dir.with_file_name("retired");
    let mut peer = None;
    let denied = Box::new(io::Error::from(io::ErrorKind::PermissionDenied));
    let identity = std::ptr::from_ref(&*denied);
    let error = start(|display, bound| {
        assert_eq!(bound.name, name);
        assert!(socket.symlink_metadata().unwrap().file_type().is_socket());
        assert!(lock.is_file());
        peer = Some(UnixStream::connect(&socket).unwrap());
        let stream = bound.listener.accept().unwrap().unwrap();
        let mut handle = display.handle();
        let client = handle
            .insert_client(stream, Arc::new(NestedClientData::default()))
            .unwrap();
        assert_eq!(
            client.get_credentials(&handle).unwrap().pid as u32,
            std::process::id()
        );
        if replace {
            fs::rename(dir, &retired).unwrap();
            mkdir(dir);
            fs::write(&socket, b"new socket").unwrap();
            fs::write(&lock, b"new lock").unwrap();
        }
        Err(denied)
    })
    .unwrap_err();
    let original = error.downcast::<io::Error>().unwrap();
    assert_eq!(original.kind(), io::ErrorKind::PermissionDenied);
    assert!(std::ptr::eq(identity, &*original));
    let mut peer = peer.unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    assert_eq!(peer.read(&mut [0]).unwrap(), 0, "Display 未关闭静默连接");
    if replace {
        assert_eq!(fs::read(&socket).unwrap(), b"new socket");
        assert_eq!(fs::read(&lock).unwrap(), b"new lock");
        assert!(retired.read_dir().unwrap().next().is_none());
    } else {
        assert!(!socket.try_exists().unwrap() && !lock.try_exists().unwrap());
    }
}

#[test]
fn denial_releases_display_and_listener() {
    if let Ok(case) = env::var(CASE) {
        let before = descriptors();
        let dir = env::current_dir().unwrap().join("run");
        match case.as_str() {
            "reenter" => {
                for _ in 0..2 {
                    deny(&dir, "sky-mirror-1", false);
                    assert_eq!(descriptors(), before);
                }
            }
            "occupied" => deny(&dir, "sky-mirror-3", false),
            "replace" => {
                // 只换名本进程在私有根下新建的目录。
                mkdir(&dir);
                deny(&dir, "sky-mirror-1", true);
            }
            "invalid" => {
                let mut called = false;
                let result = start(|_, _| {
                    called = true;
                    Err("unexpected acquisition".into())
                });
                assert!(!called, "无效目录仍调用了取权回调");
                assert!(result.is_err());
            }
            _ => panic!("未知子用例"),
        }
        assert_eq!(descriptors(), before);
        return;
    }
    with_private_test_dir(|root| {
        let dir = root.join("run");
        mkdir(&dir);
        isolated(root, Some(&dir), "reenter");
        fs::remove_dir(&dir).unwrap();
        isolated(root, Some(&dir), "replace");
        for name in ["sky-mirror-1", "sky-mirror-1.lock"] {
            fs::remove_file(dir.join(name)).unwrap();
        }
        fs::remove_dir(root.join("retired")).unwrap();
        fs::remove_dir(dir).unwrap();
    });
}

#[test]
fn no_nested_fallback_for_missing_runtime() {
    with_private_test_dir(|root| isolated(root, None, "invalid"));
}

#[test]
fn no_nested_fallback_for_empty_runtime() {
    with_private_test_dir(|root| isolated(root, Some(Path::new("")), "invalid"));
}

#[test]
fn invalid_paths_never_reach_acquisition() {
    with_private_test_dir(|root| {
        let dir = root.join("run");
        let link = root.join("link");
        let long = root.join("x".repeat(108));
        mkdir(&dir);
        mkdir(&long);
        symlink(root, &link).unwrap();
        for path in [
            PathBuf::from("run"),
            root.join("absent"),
            dir.join("../run"),
            link.clone(),
            link.join("run"),
            long.clone(),
        ] {
            isolated(root, Some(&path), "invalid");
        }
        fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o750)).unwrap();
        isolated(root, Some(&dir), "invalid");
        fs::remove_file(link).unwrap();
        fs::remove_dir(long).unwrap();
        fs::remove_dir(dir).unwrap();
    });
}

#[test]
fn occupied_entries_survive_denial_and_exhaustion() {
    with_private_test_dir(|root| {
        let dir = root.join("run");
        mkdir(&dir);
        let path = |n| {
            dir.join(if n == 2 {
                "sky-mirror-2.lock".into()
            } else {
                format!("sky-mirror-{n}")
            })
        };
        for n in 1..=63 {
            fs::write(path(n), b"occupied").unwrap();
            if n == 2 {
                isolated(root, Some(&dir), "occupied");
            }
        }
        isolated(root, Some(&dir), "invalid");
        for n in 1..=63 {
            assert_eq!(fs::read(path(n)).unwrap(), b"occupied");
            fs::remove_file(path(n)).unwrap();
        }
        fs::remove_dir(dir).unwrap();
    });
}

#[test]
fn root_is_rejected_before_directory_lookup() {
    // 只验证 UID 判定，不以 root 启动。
    let Err(error) = Runtime::for_session(None, 0) else {
        panic!("允许了 root");
    };
    assert_eq!(error.to_string(), "独立会话不能以 root 运行");
}

#[test]
fn replacement_before_bind_invalidates_the_snapshot() {
    with_private_test_dir(|root| {
        let dir = root.join("run");
        let retired = root.join("retired");
        mkdir(&dir);
        let runtime =
            Runtime::for_session(Some(dir.clone().into_os_string()), geteuid().as_raw()).unwrap();
        fs::rename(&dir, &retired).unwrap();
        mkdir(&dir);
        assert!(bind_wayland_socket(runtime, false).is_err());
        fs::remove_dir(dir).unwrap();
        fs::remove_dir(retired).unwrap();
    });
}
