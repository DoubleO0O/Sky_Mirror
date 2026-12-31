//! 手排扫描结果与真实隔离 fd 分开验。两者都走窗口用例的判定与绝限。
use super::*;

fn entry(ino: u64) -> Entry {
    Entry {
        key: Key(7, ino),
        link: Some("/memfd:session-image (deleted)".into()),
    }
}

fn fixture() -> (Table, Vec<Pool>, Sample) {
    let before = Table::from([(14, entry(100))]);
    // 模拟 A1 早退后 B2 复用同一号码。只有设备与 inode 才能判别是哪一池。
    let pools = vec![
        Pool {
            name: "A1",
            fd: 5,
            entry: entry(1),
        },
        Pool {
            name: "B1",
            fd: 8,
            entry: entry(2),
        },
        Pool {
            name: "B2",
            fd: 5,
            entry: entry(3),
        },
    ];
    let sample = Sample {
        table: before.clone(),
        ..Sample::default()
    };
    (before, pools, sample)
}

#[test]
fn only_original_pool_slots_may_drain() {
    let (base, pools, clean) = fixture();
    let allowed = registered(&base, &pools).unwrap();
    let decide = |s: &Sample| evaluate(&base, &pools, &allowed, s);
    assert_eq!(decide(&clean), Ok(State::Clean));
    let mut pending = clean.clone();
    pending.original.insert(5, entry(3));
    pending.table.insert(5, entry(3));
    let remaining = Set::from([Key(7, 3)]);
    assert_eq!(decide(&pending), Ok(State::Pending(remaining.clone())));
    assert_eq!(
        evaluate(&base, &pools, &remaining, &clean),
        Ok(State::Clean)
    );
    assert_eq!(
        evaluate(&base, &pools, &Set::new(), &pending),
        Err(Fault::Returned(5))
    );

    let mut impossible = clean.clone();
    impossible.original.insert(14, entry(3));
    assert_eq!(decide(&impossible), Err(Fault::Baseline(14)));
    let mut old = clean.clone();
    old.original.insert(5, entry(1));
    old.table.insert(5, entry(1));
    assert_eq!(decide(&old), Err(Fault::Returned(5)));
    let mut collision = base.clone();
    collision.insert(5, entry(101));
    assert_eq!(registered(&collision, &pools), Err(Fault::Baseline(5)));
    let mut identity_collision = base.clone();
    identity_collision.insert(15, entry(1));
    assert_eq!(
        registered(&identity_collision, &pools),
        Err(Fault::Baseline(15))
    );
    let mut missing = clean.clone();
    missing.table.clear();
    assert_eq!(decide(&missing), Err(Fault::Baseline(14)));
    let mut replaced = clean.clone();
    replaced.table.insert(14, entry(101));
    assert_eq!(decide(&replaced), Err(Fault::Baseline(14)));
    let mut changed = clean.clone();
    changed.table.get_mut(&14).unwrap().link = Some("pipe:[5]".into());
    assert_eq!(decide(&changed), Err(Fault::Baseline(14)));
    let mut extra = clean.clone();
    extra.table.insert(10, entry(99));
    assert_eq!(decide(&extra), Err(Fault::Foreign(10)));
    extra.table.get_mut(&10).unwrap().link = Some("socket:[42]".into());
    assert_eq!(decide(&extra), Err(Fault::Foreign(10)));
    let mut alias = pending.clone();
    alias.table.insert(11, entry(3));
    assert_eq!(decide(&alias), Err(Fault::Alias(11)));
    let mut wrong = pending.clone();
    wrong.table.get_mut(&5).unwrap().key = Key(8, 3);
    assert_eq!(decide(&wrong), Err(Fault::Foreign(5)));
    let mut reused = pending.clone();
    reused.table.insert(5, entry(1));
    assert_eq!(decide(&reused), Err(Fault::Returned(5)));
    let mut original_only = clean.clone();
    original_only.original.insert(5, entry(3));
    assert_eq!(decide(&original_only), Ok(State::Pending(Set::new())));
    assert_eq!(
        evaluate(&base, &pools, &Set::new(), &original_only),
        Err(Fault::Returned(5))
    );
    let mut relink = pending.clone();
    relink.table.get_mut(&5).unwrap().link = Some("other".into());
    assert_eq!(decide(&relink), Err(Fault::Link(5)));

    // 同轮先验真后关闭必须进入下一轮复核；从未验真的消失不能记净。
    let mut vanished = clean.clone();
    vanished.vanished.insert(5);
    assert_eq!(decide(&vanished), Err(Fault::Unclassified(5)));
    vanished.original.insert(5, entry(3));
    assert_eq!(decide(&vanished), Ok(State::Pending(Set::new())));
    vanished.original.get_mut(&5).unwrap().link = None;
    assert_eq!(decide(&vanished), Err(Fault::Returned(5)));
    let mut raced = pending.clone();
    raced.table.get_mut(&5).unwrap().link = None;
    assert_eq!(decide(&raced), Ok(State::Pending(Set::new())));
    let mut missing_link = clean.clone();
    missing_link.table.get_mut(&14).unwrap().link = None;
    assert_eq!(decide(&missing_link), Err(Fault::Baseline(14)));
    assert_eq!(
        optional::<Entry>(Err(io::ErrorKind::PermissionDenied.into()))
            .unwrap_err()
            .kind(),
        io::ErrorKind::PermissionDenied
    );
}

#[test]
fn scan_must_finish_strictly_before_deadline() {
    let (base, pools, clean) = fixture();
    let start = Instant::now();
    for elapsed in [
        LIMIT - Duration::from_nanos(1),
        LIMIT,
        LIMIT + Duration::from_nanos(1),
    ] {
        let mut time = [start, start, start + elapsed].into_iter();
        let result = observe(
            &base,
            &pools,
            || Ok(clean.clone()),
            || time.next().unwrap(),
            |_| unreachable!(),
        );
        if elapsed < LIMIT {
            assert_eq!(result, Ok(1));
        } else {
            assert_eq!(result, Err(Fault::Timeout));
        }
    }

    // 不能按开扫时刻放行。若上一轮有池，下一轮的净表也须在同一绝限内完成。
    let mut pending = clean.clone();
    pending.original.insert(8, entry(2));
    pending.table.insert(8, entry(2));
    let mut scans = [pending, clean].into_iter();
    let mut time = [start, start, start, start, start, start + LIMIT].into_iter();
    assert_eq!(
        observe(
            &base,
            &pools,
            || Ok(scans.next().unwrap()),
            || time.next().unwrap(),
            |_| {}
        ),
        Err(Fault::Timeout)
    );
    assert!(scans.next().is_none());
    let result = observe(
        &base,
        &pools,
        || Err(io::ErrorKind::PermissionDenied.into()),
        || start,
        |_| unreachable!(),
    );
    assert_eq!(result, Err(Fault::Scan(io::ErrorKind::PermissionDenied)));
}

// 单项隔离子进程内使用真实 memfd 和正式扫描器。只在轮间释放受控文件或推进
// 逻辑钟，窗口协议路径不具备注入开关。用精确拒因区分身份错误与真正的超时。
pub(in super::super) fn controls() {
    use smithay::reexports::rustix::fs::{MemfdFlags, memfd_create};
    use std::cell::Cell;
    let make = || File::from(memfd_create(c"session-image", MemfdFlags::CLOEXEC).unwrap());
    let before = super::super::descriptors();
    let base = baseline(&before);
    let start = Instant::now();
    let mut file = Some(make());
    let pools = [Pool::bind("late", created(file.as_ref().unwrap()))];
    let result = observe(
        &base,
        &pools,
        || scan(&pools),
        Instant::now,
        |_| drop(file.take().unwrap()),
    );
    eprintln!("SESSION_FD control=late_drop result={result:?}");
    assert_eq!(result, Ok(2));
    assert!(file.is_none());

    let held = make();
    let pools = [Pool::bind("held", created(&held))];
    let clock = Cell::new(start);
    let result = observe(
        &base,
        &pools,
        || scan(&pools),
        || clock.get(),
        |_| clock.set(start + LIMIT),
    );
    eprintln!("SESSION_FD control=held result={result:?} clock=logical");
    assert_eq!(result, Err(Fault::Timeout));
    assert_eq!(created(&held), pools[0].entry);

    let foreign = make();
    let result = observe(&base, &pools, || scan(&pools), || start, |_| unreachable!());
    eprintln!("SESSION_FD control=foreign result={result:?}");
    assert_eq!(result, Err(Fault::Foreign(foreign.as_raw_fd())));
    drop(foreign);
    let alias = held.try_clone().unwrap();
    let result = observe(&base, &pools, || scan(&pools), || start, |_| unreachable!());
    eprintln!("SESSION_FD control=alias result={result:?}");
    assert_eq!(result, Err(Fault::Alias(alias.as_raw_fd())));
    drop((alias, held));
    assert_eq!(super::super::descriptors(), before);
}
