//! Linux 受控回归。普通文件名后保留斜线，先实证本机拒绝此类替换，再查保存失败的清理。
//! 事件只能证明临时件的可见生命周期，不能证明同步成功或正常路径上的旧档保护。
use super::{WatchEvent, WatchRead, decode_events, mkdir, watch_config, with_private_test_dir};
use crate::core::{layout::OutputSize, state::State};
use smithay::reexports::rustix::{fs::inotify::ReadFlags, process::geteuid};
use std::{
    env,
    ffi::OsStr,
    fs::{self, File},
    io::{self, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{FileExt, MetadataExt},
    },
    path::{Path, PathBuf},
    process::Command,
};

const TEST: &str =
    "linux_nested::session::tests::rename::failed_replace_removes_only_own_temporary";
const CHILD: &str = "SM_RENAME153_CASE";
const ROOT: &str = "SM_RENAME153_ROOT";
const DONE: &str = "RENAME153_OK probe=20 save=20 temporary=2 controls=2";
const DEST: &str = "session.json";
const TEMP: &str = ".session.json.2.tmp";

// 临时名计数器属于整个进程。重新执行本 ELF，不靠串行顺序推断起值，也不重置计数器。
#[test]
fn failed_replace_removes_only_own_temporary() {
    let args = [
        "--exact",
        TEST,
        "--test-threads=1",
        "--nocapture",
        "--format=pretty",
        "--color=never",
    ];
    let homes = ["HOME", "XDG_RUNTIME_DIR", "XDG_CONFIG_HOME"];
    if env::var_os(CHILD).is_some() || env::var_os(ROOT).is_some() {
        assert_eq!(env::var(CHILD).unwrap(), TEST);
        assert!(env::args().skip(1).eq(args));
        let root = env::current_dir().unwrap();
        assert_eq!(root.parent(), Some(Path::new("/tmp")));
        let id = env::var(ROOT).unwrap();
        assert_eq!(directory_id(&root), id);
        for key in homes {
            assert_eq!(env::var_os(key).as_deref(), Some(root.as_os_str()));
        }
        assert!(root.read_dir().unwrap().next().is_none());
        private_case(&root, "probe", probe);
        private_case(&root, "save", save_once);
        private_case(&root, "overwrite", |dir| interference(dir, false));
        private_case(&root, "replace", |dir| interference(dir, true));
        assert_eq!(directory_id(&root), id);
        assert!(root.read_dir().unwrap().next().is_none());
        println!("\n{DONE}");
        return;
    }

    let mut path = None;
    with_private_test_dir(|root| {
        path = Some(root.to_owned());
        let mut child = Command::new("timeout");
        child
            .env_clear()
            .current_dir(root)
            .args(["-k", "2s", "15s"])
            .arg(env::current_exe().unwrap())
            .args(args)
            .env(CHILD, TEST)
            .env(ROOT, directory_id(root));
        for key in homes {
            child.env(key, root);
        }
        // 捕获双流，子进程摘要不得进入父进程正常输出。--nocapture 可能穿插业务日志。
        let out = child.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let stdout = std::str::from_utf8(&out.stdout).unwrap();
        let lines = |prefix: &str| {
            stdout
                .lines()
                .filter(|l| l.starts_with(prefix))
                .collect::<Vec<_>>()
        };
        assert_eq!(lines("running "), ["running 1 test"], "{out:?}");
        assert_eq!(
            stdout.matches(&format!("test {TEST} ... ")).count(),
            1,
            "{out:?}"
        );
        assert_eq!(stdout.matches("RENAME153_OK").count(), 1, "{out:?}");
        assert_eq!(lines("RENAME153_OK"), [DONE], "{out:?}");
        let results = lines("test result:");
        assert!(
            matches!(results.as_slice(), [line] if single_pass(line)),
            "{out:?}"
        );
    });
    assert!(
        matches!(path.unwrap().symlink_metadata(), Err(e) if e.kind() == io::ErrorKind::NotFound)
    );
}

fn single_pass(line: &str) -> bool {
    let Some((filtered, elapsed)) = line
        .strip_prefix("test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; ")
        .and_then(|s| s.split_once(" filtered out; finished in "))
    else {
        return false;
    };
    filtered.parse::<usize>().is_ok_and(|n| n > 0)
        && elapsed
            .strip_suffix('s')
            .and_then(|s| s.parse::<f64>().ok())
            .is_some_and(|n| n.is_finite() && n >= 0.0)
}

fn directory_id(dir: &Path) -> String {
    let meta = dir.symlink_metadata().unwrap();
    assert!(meta.is_dir());
    assert_eq!(meta.uid(), geteuid().as_raw());
    assert_eq!(meta.mode() & 0o7777, 0o700);
    format!("{}:{}", meta.dev(), meta.ino())
}

fn private_case(root: &Path, name: &str, run: impl FnOnce(&Path)) {
    let dir = root.join(name);
    mkdir(&dir);
    let id = directory_id(&dir);
    assert_eq!(
        dir.metadata().unwrap().dev(),
        root.metadata().unwrap().dev()
    );
    run(&dir);
    assert_eq!(directory_id(&dir), id);
    fs::remove_dir(dir).unwrap();
}

// 所有播种写句柄在装表前关闭。保留独立只读句柄，防止删建后 inode 复用掩盖替换。
#[derive(Debug, PartialEq, Eq)]
struct Identity {
    dev: u64,
    ino: u64,
    mode: u32,
    links: u64,
    len: u64,
}

impl From<fs::Metadata> for Identity {
    fn from(m: fs::Metadata) -> Self {
        assert!(m.is_file());
        Self {
            dev: m.dev(),
            ino: m.ino(),
            mode: m.mode(),
            links: m.nlink(),
            len: m.len(),
        }
    }
}

struct Seed {
    path: PathBuf,
    file: File,
    original: Identity,
    bytes: &'static [u8],
}

impl Seed {
    fn new(dir: &Path, name: &str, bytes: &'static [u8]) -> Self {
        let path = dir.join(name);
        File::create_new(&path).unwrap().write_all(bytes).unwrap();
        let file = File::open(&path).unwrap();
        let original = Identity::from(file.metadata().unwrap());
        assert_eq!((original.links, original.len), (1, bytes.len() as u64));
        let seed = Self {
            path,
            file,
            original,
            bytes,
        };
        seed.check();
        seed
    }

    fn same_entry(&self) -> bool {
        Identity::from(self.path.symlink_metadata().unwrap()) == self.original
    }

    fn check(&self) {
        assert!(self.same_entry(), "{:?}", self.path);
        assert_eq!(Identity::from(self.file.metadata().unwrap()), self.original);
        let mut held = vec![0; self.bytes.len()];
        self.file.read_exact_at(&mut held, 0).unwrap();
        assert_eq!(held, self.bytes);
        assert_eq!(fs::read(&self.path).unwrap(), self.bytes);
    }

    fn remove(self) {
        self.check();
        drop(self.file);
        fs::remove_file(self.path).unwrap();
    }
}

fn check_directory(dir: &Path, seeds: &[Seed]) {
    let mut actual: Vec<_> = dir.read_dir().unwrap().map(|e| e.unwrap().path()).collect();
    let mut expected: Vec<_> = seeds.iter().map(|seed| seed.path.clone()).collect();
    actual.sort();
    expected.sort();
    assert_eq!(actual, expected);
    for seed in seeds {
        seed.check();
    }
}

fn require_not_dir<T>(result: io::Result<T>, stage: &str) {
    let error = result
        .err()
        .unwrap_or_else(|| panic!("{stage} 未拒绝带尾斜线的目标"));
    assert_eq!(error.raw_os_error(), Some(20), "{stage}: {error:?}");
    assert_eq!(error.kind(), io::ErrorKind::NotADirectory);
}

// Path 的相等比较忽略末尾分隔符，故核对实际传递的 Unix 字节。父目录仍须能创建临时件。
fn destination(dir: &Path) -> PathBuf {
    assert!(dir.is_absolute());
    let path = dir.join("session.json/");
    assert_eq!(
        path.as_os_str().as_bytes(),
        [dir.as_os_str().as_bytes(), b"/session.json/"].concat()
    );
    assert_eq!(path.parent(), Some(dir));
    assert_eq!(path.file_name(), Some(OsStr::new(DEST)));
    assert!(dir.join(DEST).symlink_metadata().unwrap().is_file());
    require_not_dir(path.metadata(), "metadata");
    assert!(!path.is_dir());
    path
}

// 同文件系统的兄弟目录先独立校准 rename；不预热保存入口，不占用任何临时编号。
fn probe(dir: &Path) {
    let seeds = [
        Seed::new(dir, "source", b"source"),
        Seed::new(dir, DEST, b"target"),
    ];
    check_directory(dir, &seeds);
    require_not_dir(fs::rename(&seeds[0].path, destination(dir)), "rename probe");
    check_directory(dir, &seeds);
    for seed in seeds {
        seed.remove();
    }
}

// 每场一只 ALL_EVENTS 监视，原始块连同读终点留作失败诊断。关表后方可枚举或再读哨兵。
#[derive(Debug)]
struct Trace {
    wd: i32,
    reads: Vec<WatchRead>,
}

impl Trace {
    fn capture<T>(dir: &Path, action: impl FnOnce() -> T) -> (Self, T) {
        let (mut watch, wd) = watch_config(dir);
        let before = WatchRead::once(&mut watch);
        assert!(before.quiet(), "{before:?}");
        let result = action();
        let mut trace = Self {
            wd,
            reads: Vec::new(),
        };
        for _ in 0..8 {
            trace.reads.push(WatchRead::once(&mut watch));
            let sample = trace.reads.last().unwrap();
            if sample.quiet() {
                return (trace, result);
            }
            assert!(
                matches!(sample.read, Ok(n) if n > 0 && n == sample.raw.len()),
                "{trace:?}"
            );
        }
        panic!("事件未在上限内排空: {trace:?}");
    }

    fn events(&self) -> Vec<WatchEvent<'_>> {
        let mut all = Vec::new();
        for sample in &self.reads {
            let (records, tail) = decode_events(&sample.raw);
            assert!(tail.is_empty(), "事件截断: {self:?}");
            for record in records {
                assert_eq!(record.wd, self.wd, "{self:?}");
                all.push(record);
            }
        }
        all
    }
}

// 逐条精确匹配，不对掩码求并。相邻 MODIFY 可能合并，不从事件数量推断写次数。
fn only_temporary(events: &[WatchEvent<'_>]) -> bool {
    let [create, open, writes @ .., close, delete] = events else {
        return false;
    };
    events.iter().all(|e| e.name == TEMP && e.cookie == 0)
        && create.mask == ReadFlags::CREATE.bits()
        && open.mask == ReadFlags::OPEN.bits()
        && !writes.is_empty()
        && writes.iter().all(|e| e.mask == ReadFlags::MODIFY.bits())
        && close.mask == ReadFlags::CLOSE_WRITE.bits()
        && delete.mask == ReadFlags::DELETE.bits()
}

fn save_once(dir: &Path) {
    let seeds = [
        Seed::new(dir, DEST, b"original"),
        Seed::new(dir, ".session.json.0.tmp", b"reserved zero"),
        Seed::new(dir, ".session.json.1.tmp", b"reserved one"),
    ];
    let path = destination(dir);
    let snapshot = State::new_empty(OutputSize {
        width: 800,
        height: 600,
    })
    .session_snapshot();
    check_directory(dir, &seeds);
    // 只有目标带末斜线；临时件的创建、写入和移除须在同一窗口完整出现。
    let (trace, result) = Trace::capture(dir, || snapshot.save_to_path(&path));
    require_not_dir(result, "save_to_path");
    assert!(only_temporary(&trace.events()), "{trace:?}");
    check_directory(dir, &seeds);
    // 绝不代删临时件。若目录集合有变化，上面的断言先失败。
    for seed in seeds {
        seed.remove();
    }
}

// 两个独立负控各自生成完整的临时件事件前缀，再对同字节哨兵实做覆写或替换。
// 先证明前缀单独可过，避免缺少正常事件或夹具失败被当成成功检出干扰。
fn interference(dir: &Path, replace: bool) {
    let original = Seed::new(dir, DEST, b"same");
    let staged = replace.then(|| Seed::new(dir, "replacement", original.bytes));
    let (trace, ()) = Trace::capture(dir, || {
        let tmp = dir.join(TEMP);
        File::create_new(&tmp)
            .unwrap()
            .write_all(b"control")
            .unwrap();
        fs::remove_file(tmp).unwrap();
        if let Some(other) = &staged {
            fs::rename(&other.path, &original.path).unwrap();
        } else {
            File::options()
                .write(true)
                .open(&original.path)
                .unwrap()
                .write_all(original.bytes)
                .unwrap();
        }
    });
    let events = trace.events();
    let split = events.iter().take_while(|e| e.name == TEMP).count();
    assert!(only_temporary(&events[..split]), "{trace:?}");
    assert!(!only_temporary(&events), "{trace:?}");
    let changed = if replace {
        ReadFlags::MOVED_TO
    } else {
        ReadFlags::MODIFY
    };
    assert!(
        events[split..]
            .iter()
            .any(|e| e.name == DEST && e.mask == changed.bits()),
        "{trace:?}"
    );
    assert_eq!(fs::read(&original.path).unwrap(), original.bytes);
    if let Some(mut replacement) = staged {
        assert!(!original.same_entry());
        assert_eq!(original.file.metadata().unwrap().nlink(), 0);
        replacement.path = original.path.clone();
        drop(original);
        replacement.remove();
    } else {
        original.remove();
    }
}
