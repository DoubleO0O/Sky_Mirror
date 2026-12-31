//! 仅双窗口协议子例检查 SHM 退出。Smithay 0.7 的 Pool::drop 把 InnerPool
//! 交给后台线程。Display 和客户 EOF 都不保证此时 OwnedFd 已关闭。
//! 只允许这次实际传递的原池短暂存活，不能用名称、号码或等待替代最终全表判等。
use super::{Duration, Instant, PathBuf, fs, io};
use smithay::reexports::rustix::fs::Dir;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    os::{
        fd::{AsRawFd, RawFd},
        unix::fs::MetadataExt,
    },
};

mod tests;
pub(super) use tests::controls;

const LIMIT: Duration = Duration::from_secs(2);
const ROOT: &str = "/proc/self/fd";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
struct Key(u64, u64);

impl From<fs::Metadata> for Key {
    fn from(meta: fs::Metadata) -> Self {
        Self(meta.dev(), meta.ino())
    }
}

/// 先取真实身份。只有 stat 成功后恰逢关闭才会缺少链接文本。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Entry {
    key: Key,
    link: Option<PathBuf>,
}

type Table = BTreeMap<RawFd, Entry>;
type Set = BTreeSet<Key>;

fn path(fd: RawFd) -> PathBuf {
    PathBuf::from(ROOT).join(fd.to_string())
}

/// 创建者仅交出值，不保留 File、复制 fd 或延长缓冲租约。
pub(super) fn created(file: &File) -> Entry {
    Entry {
        key: file.metadata().unwrap().into(),
        link: Some(fs::read_link(path(file.as_raw_fd())).unwrap()),
    }
}

pub(super) fn baseline(before: &BTreeMap<PathBuf, PathBuf>) -> Table {
    before
        .iter()
        .map(|(p, target)| {
            let fd = p.file_name().unwrap().to_str().unwrap().parse().unwrap();
            (
                fd,
                Entry {
                    key: fs::metadata(p).unwrap().into(),
                    link: Some(target.clone()),
                },
            )
        })
        .collect()
}

/// 在现有 attach 屏障之后、commit 之前定位唯一服务端副本。A1 退出后，
/// B2 可用相同号码；两者的文件身份必须不同。
#[derive(Debug)]
pub(super) struct Pool {
    name: &'static str,
    fd: RawFd,
    entry: Entry,
}

impl Pool {
    pub(super) fn bind(name: &'static str, entry: Entry) -> Self {
        let mut found = None;
        enumerate(|fd| {
            if let Some(current) = inspect(fd)? {
                if current.key == entry.key {
                    assert_eq!(current, entry, "{name} 服务端池链接变化");
                    assert!(found.replace(fd).is_none(), "{name} 存在别名");
                }
            }
            Ok(())
        })
        .unwrap();
        Self {
            name,
            fd: found.expect("缺少已挂载的服务端图池"),
            entry,
        }
    }
}

fn registered(base: &Table, pools: &[Pool]) -> Result<Set, Fault> {
    let mut seen = Set::new();
    for p in pools {
        if !seen.insert(p.entry.key) {
            return Err(Fault::Alias(p.fd));
        }
        if base.contains_key(&p.fd) {
            return Err(Fault::Baseline(p.fd));
        }
    }
    for (&fd, entry) in base {
        if seen.contains(&entry.key) {
            return Err(Fault::Baseline(fd));
        }
    }
    // 三次登记按协议顺序到达。号码若已被后一池实际使用，则旧身份在该号上
    // 已经消失，第一轮也不能重新认领它。保留全部历史供识别异号别名。
    let mut numbers = BTreeSet::new();
    for pool in pools.iter().rev() {
        if !numbers.insert(pool.fd) {
            seen.remove(&pool.entry.key);
        }
    }
    Ok(seen)
}

// 目录迭代器保持存活，跳过的仅是本次枚举真正占用的 fd。
fn enumerate(mut visit: impl FnMut(RawFd) -> io::Result<()>) -> io::Result<()> {
    let dir = Dir::new(File::open(ROOT)?)?;
    let own = dir.fd()?.as_raw_fd();
    for item in dir {
        let item = item?;
        let name = item.file_name().to_str().map_err(io::Error::other)?;
        if matches!(name, "." | "..") {
            continue;
        }
        let fd = name.parse::<RawFd>().map_err(io::Error::other)?;
        if fd != own {
            visit(fd)?;
        }
    }
    Ok(())
}

fn optional<T>(value: io::Result<T>) -> io::Result<Option<T>> {
    match value {
        Ok(v) => Ok(Some(v)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn inspect(fd: RawFd) -> io::Result<Option<Entry>> {
    let p = path(fd);
    let Some(meta) = optional(fs::metadata(&p))? else {
        return Ok(None);
    };
    Ok(Some(Entry {
        key: meta.into(),
        link: optional(fs::read_link(&p))?,
    }))
}

/// 两段顺序观察，不声称原子快照。枚举到但 stat 时已消失的项必须另行归属。
#[derive(Clone, Debug, Default)]
struct Sample {
    original: Table,
    table: Table,
    vanished: BTreeSet<RawFd>,
}

fn scan(pools: &[Pool]) -> io::Result<Sample> {
    let mut s = Sample::default();
    for fd in pools.iter().map(|p| p.fd).collect::<BTreeSet<_>>() {
        if let Some(entry) = inspect(fd)? {
            s.original.insert(fd, entry);
        }
    }
    enumerate(|fd| {
        match inspect(fd)? {
            Some(entry) => {
                assert!(s.table.insert(fd, entry).is_none());
            }
            None => {
                s.vanished.insert(fd);
            }
        }
        Ok(())
    })?;
    Ok(s)
}

/// Pending 空集表示同轮已经见到原池退场，必须再采，不能称为首轮全净。
#[derive(Debug, PartialEq)]
enum State {
    Clean,
    Pending(Set),
}

#[derive(Debug, PartialEq)]
enum Fault {
    Baseline(RawFd),
    Foreign(RawFd),
    Link(RawFd),
    Alias(RawFd),
    Returned(RawFd),
    Unclassified(RawFd),
    Scan(io::ErrorKind),
    Timeout,
}

// 已消失的池不可回生。额外项不论名称，均须同时匹配创建身份、服务端原位与链接。
fn evaluate(base: &Table, pools: &[Pool], allowed: &Set, s: &Sample) -> Result<State, Fault> {
    for (&fd, expected) in base {
        if s.original.contains_key(&fd) || s.table.get(&fd) != Some(expected) {
            return Err(Fault::Baseline(fd));
        }
    }
    let mut live = Set::new();
    for (&fd, entry) in s.original.iter().chain(&s.table) {
        if base.contains_key(&fd) {
            continue;
        }
        let Some(pool) = pools.iter().find(|p| p.entry.key == entry.key) else {
            return Err(Fault::Foreign(fd));
        };
        if fd != pool.fd {
            return Err(Fault::Alias(fd));
        }
        if !allowed.contains(&entry.key) {
            return Err(Fault::Returned(fd));
        }
        if entry.link.is_some() && entry.link != pool.entry.link {
            return Err(Fault::Link(fd));
        }
    }
    for &fd in &s.vanished {
        match s.original.get(&fd) {
            None => return Err(Fault::Unclassified(fd)),
            // 原位 readlink 已见 ENOENT，随后目录又列出该号，不能拿前一次身份认领。
            Some(old) if old.link.is_none() => return Err(Fault::Returned(fd)),
            Some(_) => {}
        }
    }
    for (&fd, entry) in &s.table {
        if base.contains_key(&fd) {
            continue;
        }
        // 原位已空（或读链时关闭）后，全表不得再次出现同号项。
        if !s
            .original
            .get(&fd)
            .is_some_and(|old| old.link.is_some() && old.key == entry.key)
        {
            return Err(Fault::Returned(fd));
        }
        if entry.link.is_some() {
            live.insert(entry.key);
        }
    }
    if s.original.is_empty() && live.is_empty() {
        Ok(State::Clean)
    } else {
        Ok(State::Pending(live))
    }
}

// 同一个绝限覆盖全部池和每次扫描。首末诊断不覆盖，超期返回的空表也不能放行。
fn observe(
    base: &Table,
    pools: &[Pool],
    mut read: impl FnMut() -> io::Result<Sample>,
    mut now: impl FnMut() -> Instant,
    mut pause: impl FnMut(Duration),
) -> Result<usize, Fault> {
    let mut allowed = registered(base, pools)?;
    let start = now();
    let deadline = start + LIMIT;
    let mut rounds = 0;
    let mut backoff = Duration::from_micros(100);
    let mut last = None;
    let outcome = loop {
        let began = now();
        if began >= deadline {
            break Err(Fault::Timeout);
        }
        let sample = read();
        let decision = match &sample {
            Ok(s) => evaluate(base, pools, &allowed, s),
            Err(e) => Err(Fault::Scan(e.kind())),
        };
        let end = now();
        rounds += 1;
        let record = (
            began.duration_since(start),
            end.duration_since(start),
            sample,
        );
        if rounds == 1 {
            eprintln!(
                "SESSION_FD first pools={pools:?} base={base:?} sample={record:?} decision={decision:?}"
            );
        }
        last = Some(record);
        match decision {
            Err(fault) => break Err(fault),
            Ok(_) if end >= deadline => break Err(Fault::Timeout),
            Ok(State::Clean) => break Ok(rounds),
            Ok(State::Pending(next)) => allowed = next,
        }
        let remaining = deadline.saturating_duration_since(now());
        if remaining.is_zero() {
            break Err(Fault::Timeout);
        }
        pause(backoff.min(remaining));
        backoff = (backoff * 2).min(Duration::from_millis(5));
    };
    eprintln!("SESSION_FD last rounds={rounds} sample={last:?} result={outcome:?}");
    outcome
}

pub(super) fn after_eof(base: &Table, pools: &[Pool]) {
    assert_eq!(
        pools.iter().map(|p| p.name).collect::<Vec<_>>(),
        ["A1", "B1", "B2"]
    );
    observe(
        base,
        pools,
        || scan(pools),
        Instant::now,
        std::thread::sleep,
    )
    .expect("窗口退出 FD 表未严格恢复");
}
