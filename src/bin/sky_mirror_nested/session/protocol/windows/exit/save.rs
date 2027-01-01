//! Linux 受控回归。只让同目录的临时文件名发生冲突，不模拟写入、同步或断电失败。
//! 注入宿主关闭事件，每个子进程各走一次正式保存和清退路径，临时名编号从 0 开始。
use super::*;
use std::{
    collections::BTreeMap,
    env,
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, FileExt},
    path::PathBuf,
    process::{Command, Output},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Collision {
    Exhaust,
    Replace,
    Cleanup,
}

#[test]
fn exhausted_names_preserve_history() {
    isolated("exhausted_names_preserve_history", Collision::Exhaust);
}

#[test]
fn last_free_name_replaces_history() {
    isolated("last_free_name_replaces_history", Collision::Replace);
}

#[test]
fn exhausted_names_precede_cleanup_error() {
    isolated("exhausted_names_precede_cleanup_error", Collision::Cleanup);
}

const CHILD: &str = "SM_SAVE153_CASE";
const ROOT: &str = "SM_SAVE153_ROOT";

// 两个哨兵必须同时缺席或同时匹配。子进程先验全名、参数和父进程新建的空目录，
// 错例、缺半个哨兵或继承到其他用例时直接失败，不能退回父分支递归派生。
fn isolated(test: &str, case: Collision) {
    let name = format!("linux_nested::session::protocol::windows::exit::save::{test}");
    let args = [
        "--exact",
        name.as_str(),
        "--nocapture",
        "--test-threads=1",
        "--color=never",
        "--format=pretty",
    ];
    let marker = format!("SAVE153_OK {name} {case:?}");
    let roots = ["HOME", "XDG_CONFIG_HOME", "XDG_RUNTIME_DIR"];
    if env::var_os(CHILD).is_some() || env::var_os(ROOT).is_some() {
        assert_eq!(env::var(CHILD).unwrap(), name);
        assert!(env::args().skip(1).eq(args));
        let dir = env::current_dir().unwrap();
        assert_eq!(dir.parent(), Some(Path::new("/tmp")));
        assert_eq!(env::var(ROOT).unwrap(), directory_id(&dir));
        for key in roots {
            assert_eq!(env::var_os(key).as_deref(), Some(dir.as_os_str()));
        }
        assert!(dir.read_dir().unwrap().next().is_none());
        exercise_save(&dir, case).unwrap();
        assert!(dir.read_dir().unwrap().next().is_none());
        assert_eq!(env::var(ROOT).unwrap(), directory_id(&dir));
        println!("\n{marker}");
        return;
    }

    let mut root = None;
    with_private_test_dir(|dir| {
        root = Some(dir.to_owned());
        let mut child = Command::new("timeout");
        child
            .env_clear()
            .current_dir(dir)
            .args(["-k", "2s", "30s"])
            .arg(env::current_exe().unwrap())
            .args(args)
            .env(CHILD, &name)
            .env(ROOT, directory_id(dir));
        for key in roots {
            child.env(key, dir);
        }
        // 双流留给父进程核验。成功时不把子进程摘要混入外层测试输出。
        let output = child.output().unwrap();
        check_output(&output, &name, &marker, case);
    });
    assert_absent(&root.unwrap());
}

fn single_result(line: &str) -> bool {
    let Some((filtered, time)) = line
        .strip_prefix("test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; ")
        .and_then(|tail| tail.split_once(" filtered out; finished in "))
    else {
        return false;
    };
    filtered.parse::<usize>().is_ok_and(|n| n > 0)
        && time
            .strip_suffix('s')
            .and_then(|s| s.parse::<f64>().ok())
            .is_some_and(|t| t.is_finite() && t >= 0.0)
}

fn check_output(output: &Output, name: &str, marker: &str, case: Collision) {
    assert!(output.status.success(), "{name}: {output:?}");
    let stdout = std::str::from_utf8(&output.stdout).unwrap();
    let stderr = std::str::from_utf8(&output.stderr).unwrap();
    // --nocapture 可把业务日志夹在测试名前缀与 ok 之间。以完整末标和单测摘要防空跑。
    let lines = |prefix: &str| {
        stdout
            .lines()
            .filter(|l| l.starts_with(prefix))
            .collect::<Vec<_>>()
    };
    assert_eq!(lines("running "), ["running 1 test"], "{output:?}");
    assert_eq!(
        stdout.matches(&format!("test {name} ... ")).count(),
        1,
        "{output:?}"
    );
    assert_eq!(stdout.matches("SAVE153_OK").count(), 1, "{output:?}");
    assert_eq!(lines("SAVE153_OK"), [marker], "{output:?}");
    let results = lines("test result:");
    assert!(
        matches!(results.as_slice(), [line] if single_result(line)),
        "{output:?}"
    );

    // retire 先记录未结清状态，finish_nested 再报告被保存首错保留在次位的 Identity。
    let prefix = "[Sky Mirror] 退出时另有错误: ";
    let expected: &[&str] = if case == Collision::Cleanup {
        &[
            "退出时窗口、焦点或清退批次未结清",
            "window 1 first removal refused: Identity",
        ]
    } else {
        &[]
    };
    let errors: Vec<_> = stderr
        .lines()
        .filter_map(|l| l.strip_prefix(prefix))
        .collect();
    assert!(!stdout.contains(prefix), "{output:?}");
    assert_eq!(stderr.matches(prefix).count(), expected.len(), "{output:?}");
    assert_eq!(errors, expected, "{output:?}");
}

fn directory_id(path: &Path) -> String {
    let m = path.symlink_metadata().unwrap();
    assert!(m.is_dir());
    assert_eq!(m.uid(), rustix::process::geteuid().as_raw());
    assert_eq!(m.mode() & 0o7777, 0o700);
    format!("{}:{}", m.dev(), m.ino())
}

// 直接播种一个合法且可区别于默认值的工作区，不消耗进程内的临时名计数器。
const SEED: &[u8] = br#"{
    "current_workspace": 0,
    "focus": {"workspace": 0, "slot": 0, "window": null},
    "workspaces": [{"id": 0, "layout": "Split", "split_ratio": 0.625,
        "slots": [{"id": 0, "content": "Empty"}, {"id": 1, "content": "Empty"},
                  {"id": 2, "content": "Empty"}, {"id": 3, "content": "Empty"}]}],
    "next_window_id": 1
}"#;

// 旧档、恢复后、待保存和重读均按独立语义核对，避免仅用生产快照自证。
fn check_layout(snapshot: &SessionState, both: bool) {
    let focus = snapshot.focus;
    assert_eq!((snapshot.current_workspace, focus.workspace), (0, 0));
    assert_eq!(snapshot.next_window_id, if both { 3 } else { 1 });
    let [ws] = snapshot.workspaces.as_slice() else {
        panic!("应仅有工作区 0")
    };
    assert_eq!((ws.id, ws.split_ratio, ws.slots.len()), (0, 0.625, 4));
    if both {
        assert!(matches!(ws.layout, SessionLayoutMode::Grid));
        assert_eq!((focus.slot, focus.window), (1, Some(2)));
    } else {
        assert!(matches!(ws.layout, SessionLayoutMode::Split));
        assert_eq!((focus.slot, focus.window), (0, None));
    }
    for (i, slot) in ws.slots.iter().enumerate() {
        assert_eq!(slot.id as usize, i);
        match (both, i) {
            (true, 0) => assert!(matches!(slot.content, SessionSlotContent::Single(1))),
            (true, 1) => assert!(matches!(slot.content, SessionSlotContent::Single(2))),
            _ => assert!(matches!(slot.content, SessionSlotContent::Empty)),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Image {
    dev: u64,
    ino: u64,
    mode: u32,
    links: u64,
    len: u64,
    bytes: Vec<u8>,
}

impl Image {
    fn read(file: &fs::File) -> io::Result<Self> {
        let m = file.metadata()?;
        assert!(m.is_file());
        let mut bytes = vec![0; m.len() as usize];
        file.read_exact_at(&mut bytes, 0)?;
        Ok(Self {
            dev: m.dev(),
            ino: m.ino(),
            mode: m.mode(),
            links: m.nlink(),
            len: m.len(),
            bytes,
        })
    }

    fn at(path: &Path) -> io::Result<Self> {
        let m = path.symlink_metadata()?;
        assert!(m.is_file() && m.nlink() == 1, "{path:?}");
        let image = Self::read(&fs::File::open(path)?)?;
        assert_eq!((image.dev, image.ino, image.links), (m.dev(), m.ino(), 1));
        Ok(image)
    }
}

// 只拥有自己创建的目录和各项。旧档读句柄跨越 rename，避免 inode 回收复用掩盖覆盖。
struct History {
    dir: PathBuf,
    identity: String,
    path: PathBuf,
    files: BTreeMap<PathBuf, Image>,
    old: fs::File,
    original: Image,
}

impl History {
    fn seed(root: &Path, collisions: usize) -> TestResult<Self> {
        let dir = root.join("sky-mirror");
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
        let identity = directory_id(&dir);
        let path = dir.join("session.json");
        let mut files = BTreeMap::new();
        let mut create = |path: &Path, bytes: &[u8]| -> io::Result<()> {
            fs::File::create_new(path)?.write_all(bytes)?;
            let image = Image::at(path)?;
            assert_eq!(image.bytes, bytes);
            assert!(files.insert(path.to_owned(), image).is_none());
            Ok(())
        };
        create(&path, SEED)?;
        for i in 0..collisions {
            let name = format!(".session.json.{i}.tmp");
            create(&dir.join(&name), name.as_bytes())?;
        }
        let old = fs::File::open(&path)?;
        let original = files[&path].clone();
        let history = Self {
            dir,
            identity,
            path,
            files,
            old,
            original,
        };
        history.check()?;
        Ok(history)
    }

    // 正控只准替换目标。第一次查到的新身份随后也须稳定到所有客户析构之后。
    fn accept_replacement(&mut self, expected: &[u8]) -> io::Result<()> {
        let new = Image::at(&self.path)?;
        assert_ne!(new.ino, self.original.ino);
        assert_eq!((new.dev, new.mode), (self.original.dev, self.original.mode));
        assert_eq!(new.bytes, expected);
        assert_eq!(
            self.files.insert(self.path.clone(), new).unwrap(),
            self.original
        );
        self.original.links = 0;
        Ok(())
    }

    fn check(&self) -> StartResult {
        assert_eq!(directory_id(&self.dir), self.identity);
        let mut names = self
            .dir
            .read_dir()?
            .map(|e| e.map(|v| v.path()))
            .collect::<io::Result<Vec<_>>>()?;
        names.sort();
        assert!(names.iter().eq(self.files.keys()), "目录集合变化 {names:?}");
        for (path, expected) in &self.files {
            assert_eq!(&Image::at(path)?, expected, "{path:?}");
        }
        assert_eq!(Image::read(&self.old)?, self.original);
        check_layout(
            &SessionState::load_from_path(&self.path)?,
            self.original.links == 0,
        );
        Ok(())
    }

    // 仅在完整后采通过时逐件释放，未知项或身份变化均不得递归清理。
    fn remove(self) -> io::Result<()> {
        assert_eq!(directory_id(&self.dir), self.identity);
        drop(self.old);
        for (path, image) in self.files {
            assert_eq!(Image::at(&path)?, image);
            fs::remove_file(path)?;
        }
        fs::remove_dir(self.dir)
    }
}

fn exercise_save(dir: &Path, case: Collision) -> StartResult {
    let replace = case == Collision::Replace;
    let mut history = History::seed(dir, if replace { 99 } else { 100 })?;
    let path = history.path.clone();
    with_session(dir, &path, |mut session, socket, restored| {
        let state = &session.data.state;
        assert!(restored.is_ok(), "{restored:?}");
        let ws = state.core.compositor.current_workspace().unwrap();
        assert_eq!(ws.layout, LayoutMode::Split);
        assert_eq!(
            (ws.id, ws.split_ratio, state.core.registry.next_id()),
            (0, 0.625, 1)
        );
        check_layout(&state.core.session_snapshot(), false);

        // 复用已验的双活夹具。Cleanup 仅在真实根销毁钩内检查 saves==1 后置 Identity。
        let setup = if case == Collision::Cleanup {
            Boundary::Cleanup
        } else {
            Boundary::TwoWindows
        };
        let clients = connect_clients(setup, &mut session, socket)?;
        assert_eq!(
            (clients.peers.len(), clients.ids.len(), clients.roots.len()),
            (2, 2, 2)
        );
        exact(&session.clients(), &clients.ids);
        assert!(clients.ids.iter().all(|id| session.active(id)));
        let mut state = session.data.state;
        assert!(state.departures.pending().is_empty());
        assert!(state.departures.observed.lock().unwrap().is_empty());
        assert_eq!(state.windows.len(), 2);
        assert_eq!(
            state.core.compositor.current_workspace().unwrap().layout,
            LayoutMode::Grid
        );
        assert_eq!((ratio(&state), state.core.registry.next_id()), (0.625, 3));
        assert!(!state.should_quit);
        state.handle_host_event(WinitEvent::CloseRequested);
        assert!(state.should_quit_after_dispatch()?);
        assert!(state.cut_gate.is_none());
        assert_eq!(state.exit_trace.saves, 0);
        assert!(clients.roots.iter().all(|root| root.sample().0 == 0));
        let snapshot = state.core.session_snapshot();
        check_layout(&snapshot, true);
        let expected = serde_json::to_vec_pretty(&snapshot)?;
        assert_ne!(expected, SEED);
        history.check()?;

        // 一次退出，不补派发。失败必须来自临时名耗尽，不能由恢复错误或清退错误替代。
        let handle = session.events.handle();
        let weak = handle.downgrade();
        let result = finish_nested(
            handle,
            session.events,
            session.sources,
            &mut state,
            &path,
            Ok(()),
            restored,
        );
        assert_eq!(state.exit_trace.saves, 1);
        assert!(weak.expired());
        assert_absent(socket);
        assert_absent(&socket.with_extension("lock"));
        if replace {
            result?;
            history.accept_replacement(&expected)?;
        } else {
            assert_eq!(
                result.unwrap_err().to_string(),
                format!(
                    "保存会话 {} 失败: could not allocate a unique session temporary file",
                    path.display()
                )
            );
        }
        history.check()?;
        check_clients(&state, &session.original, &clients.ids, &clients.ids);
        if case == Collision::Cleanup {
            // 客户已经离表，但清退门失败，不能宣称窗口已结清。
            assert!(matches!(
                state.cut_gate,
                Some(CutGate::Failed(1, CutError::Identity))
            ));
            assert!(clients.roots.iter().all(|root| root.sample().0 == 1));
        } else {
            check_empty(&state, 2);
            assert!(clients.roots.iter().all(|root| root.sample() == (1, 0)));
        }

        drop(state);
        assert!(session.original.upgrade().is_none());
        assert!(clients.roots.iter().all(|root| root.sample() == (1, 0)));
        drop(clients);
        assert_absent(socket);
        assert_absent(&socket.with_extension("lock"));
        history.check()
    })?;
    history.remove()?;
    Ok(())
}
