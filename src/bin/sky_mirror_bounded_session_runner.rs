//! 独立、有界、无图形的 nested session runner。
//!
//! 本 binary 是 `NestedRuntimeOrchestrator::run_next_batch` 的首个非测试调用方。
//! 它只负责真实 session 启动、调用方驱动的有限批次、预算停止与资源释放，不内嵌
//! 客户端线程，不创建测试窗口，不接入 buffer/render/input/DRM。验收客户端由独立
//! 进程承担，本程序仅向 stdout 输出实际 socket 路径供其连接。

#[cfg(all(feature = "smithay-linux", target_os = "linux", not(test)))]
#[path = "../backend/mod.rs"]
mod backend;
#[cfg(all(feature = "smithay-linux", target_os = "linux", not(test)))]
#[path = "../core/mod.rs"]
mod core;
#[cfg(all(feature = "smithay-linux", target_os = "linux", not(test)))]
#[path = "../smithay_backend/mod.rs"]
mod smithay_backend;

#[cfg(all(feature = "smithay-linux", target_os = "linux", not(test)))]
mod session_runner {
    use std::{
        fs,
        io::Write,
        os::unix::{ffi::OsStrExt, fs::DirBuilderExt},
        path::{Path, PathBuf},
        sync::mpsc,
        thread,
        time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    };

    use crate::{
        core::state::State,
        smithay_backend::{
            nested_runtime_loop::{NestedRuntimeLoopConfig, NestedRuntimeLoopExitReason},
            nested_runtime_orchestrator::{
                NestedRuntimeLifecycleState, NestedRuntimeOrchestrator,
                NestedRuntimeOrchestratorConfig,
            },
        },
    };

    /// 正常批次上限：至少执行两批，至多三批。
    const MAX_NORMAL_BATCHES: usize = 3;
    /// 每批 coordinator pump 上限。
    const BATCH_ITERATIONS: usize = 200;
    /// 每轮 pump 等待 accept source 的上限。
    const PUMP_TIMEOUT: Duration = Duration::from_millis(5);
    /// session 总预算：只在批次之间检查单调时钟，不能中断正在执行的批次，
    /// 也不保证程序必定在此时限内退出。
    const SESSION_BUDGET: Duration = Duration::from_secs(8);
    /// 独占子目录名碰撞时的有限换名重试上限。
    const MAX_DIR_RETRIES: u32 = 16;
    /// step 模式下每个控制门的最大等待时长；默认模式八秒预算不受影响。
    const GATE_DEADLINE: Duration = Duration::from_secs(10);
    /// 控制行长度上限（字节，含行终止符）；`run N` 类短命令完全兼容。
    const MAX_CONTROL_LINE_BYTES: usize = 128;
    /// step 模式开关参数。
    const STEP_ARG: &str = "--step-batches";
    /// xdg admission 只读验证开关参数：只能与 step 模式组合。
    const VERIFY_XDG_ARG: &str = "--verify-xdg-admission";
    /// xdg 断连只读验证开关参数：只能与 step 模式组合，且与 admission 验证互斥。
    const VERIFY_XDG_DISCONNECT_ARG: &str = "--verify-xdg-disconnect";
    /// xdg 重新接入只读验证开关参数：只能与 step 模式组合，与其他 verify 互斥。
    const VERIFY_XDG_READMIT_ARG: &str = "--verify-xdg-readmit";
    /// xdg 两轮生命周期只读验证开关参数：只能与 step 模式组合，与其他 verify 互斥。
    const VERIFY_XDG_READMIT_CLOSE_ARG: &str = "--verify-xdg-readmit-close";
    /// readmit-close 模式中处理 B 真实断连的第八个正常批次编号。
    const SECOND_DISCONNECT_BATCH_NUMBER: usize = 8;
    /// 断连验证模式专属的第四个正常批次编号。
    const DISCONNECT_BATCH_NUMBER: usize = 4;
    /// readmit 模式中 B admission 的首个正常批次编号。
    const READMIT_FIRST_BATCH: usize = 5;
    /// readmit 模式中 B admission 的最后一个正常批次编号。
    const READMIT_LAST_BATCH: usize = 7;
    /// Unix socket 路径（含 NUL 的 SUN_LEN）上限；按字节比较。
    const MAX_SOCKET_PATH_BYTES: usize = 108;
    /// 本次运行在独占子目录内的 socket 文件名。
    const SOCKET_FILE_NAME: &str = "session.sock";
    /// bind 会在 socket 旁创建的 lock 文件名（wayland-server 约定）。
    const LOCK_FILE_NAME: &str = "session.lock";

    /// runner 失败文本：调用方只据此决定非零退出，不做 panic 收尾。
    type RunnerResult<T> = Result<T, String>;

    /// 在 XDG 目录下原子创建本次独占的短名称 0700 子目录。
    ///
    /// 使用带 mode 的单次创建，不存在先建后改权限的窗口；名碰撞只做有限换名重试。
    fn create_exclusive_subdir(runtime_dir: &Path) -> RunnerResult<PathBuf> {
        for _ in 0..MAX_DIR_RETRIES {
            let entropy = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|error| format!("生成子目录名时间熵失败: {error}"))?
                .as_nanos();
            let subdir = runtime_dir.join(format!(
                "sky-mirror-session-{}-{entropy}",
                std::process::id()
            ));
            match fs::DirBuilder::new().mode(0o700).create(&subdir) {
                Ok(()) => return Ok(subdir),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(format!("创建独占子目录失败: {error}"));
                }
            }
        }
        Err(format!(
            "独占子目录名在 {MAX_DIR_RETRIES} 次重试内持续碰撞，停止"
        ))
    }

    /// 只清理本次独占子目录内的已知 socket/lock 文件；未知内容一律保留。
    ///
    /// 返回具体清理错误列表；调用方必须把它们并入最终失败结果，不能静默吞掉。
    fn cleanup_known_socket_files(subdir: &Path) -> Vec<String> {
        let mut failures = Vec::new();
        for file_name in [SOCKET_FILE_NAME, LOCK_FILE_NAME] {
            let path = subdir.join(file_name);
            if path.exists() {
                if let Err(error) = fs::remove_file(&path) {
                    failures.push(format!("已知文件 {file_name} 清理失败: {error}"));
                }
            }
        }
        failures
    }

    /// 仅当子目录为空时删除；非空则保留并报告，不递归删除。
    fn remove_subdir_if_empty(subdir: &Path, notes: &mut Vec<String>) -> RunnerResult<()> {
        let mut entries =
            fs::read_dir(subdir).map_err(|error| format!("读取自建子目录失败: {error}"))?;
        if entries.next().is_some() {
            notes.push("自建子目录含未知内容，保留不删除".to_owned());
            return Err("自建子目录非空，已保留并报告".to_owned());
        }
        fs::remove_dir(subdir).map_err(|error| format!("删除空自建子目录失败: {error}"))
    }

    /// 用不 panic 的写入方式把 socket 路径行送到 stdout 并立即 flush。
    ///
    /// 资源仍存活，输出失败必须作为失败交给共同收尾路径，不能提前 return 或 panic。
    fn write_socket_line(socket_path: &Path) -> std::io::Result<()> {
        let stdout = std::io::stdout();
        let mut handle = stdout.lock();
        writeln!(handle, "session socket: {}", socket_path.display())?;
        handle.flush()
    }

    /// 用不 panic 的写入方式输出最终摘要并立即 flush。
    fn write_summary_line(summary: &str) -> std::io::Result<()> {
        let stdout = std::io::stdout();
        let mut handle = stdout.lock();
        writeln!(handle, "{summary}")?;
        handle.flush()
    }

    /// 用不 panic 的写入方式输出任意协议行并立即 flush。
    fn write_stdout_line(line: &str) -> std::io::Result<()> {
        let stdout = std::io::stdout();
        let mut handle = stdout.lock();
        writeln!(handle, "{line}")?;
        handle.flush()
    }

    /// 进程内唯一的 stdin 控制行读取器。
    ///
    /// 读取线程不持有 session、socket 或 Core owner，只搬运文本行；`recv_timeout`
    /// 不能取消已阻塞的读取，超时后主流程直接走资源收尾并退出进程，该线程随
    /// 进程退出回收，不做无条件 join。
    struct GateReader {
        receiver: mpsc::Receiver<RunnerResult<String>>,
    }

    /// 按字节有界读取一行控制输入，最多读取上限字节。
    ///
    /// 先 push 再判长：累计字节（含终止符）超过上限立即报错，因此内容至多
    /// 127 字节加换行；正常 `run N` 命令远小于上限，不受影响。
    fn read_bounded_line() -> RunnerResult<String> {
        use std::io::Read as _;

        let stdin = std::io::stdin();
        let mut handle = stdin.lock();
        let mut buf = Vec::with_capacity(MAX_CONTROL_LINE_BYTES + 1);
        let mut byte = [0u8; 1];
        loop {
            match handle.read(&mut byte) {
                Ok(0) => {
                    if buf.is_empty() {
                        return Err("控制 stdin 遇到 EOF".to_owned());
                    }
                    break;
                }
                Ok(_) => {
                    buf.push(byte[0]);
                    if buf.len() > MAX_CONTROL_LINE_BYTES {
                        return Err("控制行超过长度上限".to_owned());
                    }
                    if byte[0] == b'\n' {
                        break;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(format!("控制 stdin 读取失败: {error}")),
            }
        }
        String::from_utf8(buf)
            .map(|text| text.trim_end_matches(['\r', '\n']).to_owned())
            .map_err(|_| "控制行非 UTF-8".to_owned())
    }

    /// 启动唯一的门控读取线程，复用于全部 step 门控。
    ///
    /// 使用固定容量同步通道，不做无界缓冲；线程退出时通道断开，主流程据此收尾。
    fn spawn_gate_reader() -> GateReader {
        let (sender, receiver) = mpsc::sync_channel(1);
        thread::spawn(move || {
            loop {
                let result = read_bounded_line();
                let failed = result.is_err();
                if sender.send(result).is_err() {
                    break;
                }
                if failed {
                    break;
                }
            }
        });
        GateReader { receiver }
    }

    /// 有界等待精确控制命令；EOF、超时、错文均为失败。
    ///
    /// `label` 只用于超时文案；`expected` 为必须逐字匹配的命令文本。
    fn await_control_command(gate: &GateReader, expected: &str, label: &str) -> RunnerResult<()> {
        match gate.receiver.recv_timeout(GATE_DEADLINE) {
            Err(mpsc::RecvTimeoutError::Timeout) => Err(format!("等待 {label} 控制命令超时")),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err("控制读取线程已结束".to_owned()),
            Ok(Err(error)) => Err(error),
            Ok(Ok(line)) => {
                if line == expected {
                    Ok(())
                } else {
                    Err(format!("控制命令不匹配: 期望 {expected:?} 实际 {line:?}"))
                }
            }
        }
    }

    /// 有界等待精确控制命令 `run {batch}`；EOF、超时、错文均为失败。
    fn await_gate_command(gate: &GateReader, batch: usize) -> RunnerResult<()> {
        await_control_command(gate, &format!("run {batch}"), &format!("batch {batch}"))
    }

    /// 有界等待 harness 的最终确认命令 `finish`。
    ///
    /// 该命令不是第八个正常批次：不执行 pump、不处理 B 断连；它只表示 harness
    /// 已释放并回收 B，runner 不得据此声称自己直接观察了 B 的进程退出或 Core 关闭。
    fn await_finish_command(gate: &GateReader) -> RunnerResult<()> {
        await_control_command(gate, "finish", "finish")
    }

    /// 只读身份基线：在 `State::new()` 后、启动前保存的 alive 三元组与
    /// workspace 归属（按 workspace ID 排序后的 window ID 列表）。
    ///
    /// 现有 mock window 属于基线内容，不修改或删除；验证只认相对差分与
    /// 基线归属是否保持。
    #[derive(Default)]
    struct IdentityBaseline {
        clients: Vec<u64>,
        surfaces: Vec<u64>,
        windows: Vec<u64>,
        workspace_windows: Vec<(u32, Vec<u64>)>,
    }

    /// 从只读 State 快照当前全部 alive client/surface/window 及 workspace 归属。
    fn snapshot_alive_identities(state: &State) -> IdentityBaseline {
        let mut clients: Vec<u64> = state
            .clients
            .records()
            .iter()
            .filter(|record| record.alive)
            .map(|record| record.id)
            .collect();
        clients.sort_unstable();
        let mut surfaces: Vec<u64> = state
            .surfaces
            .records()
            .iter()
            .filter(|record| record.alive)
            .map(|record| record.id)
            .collect();
        surfaces.sort_unstable();
        let mut windows: Vec<u64> = state
            .registry
            .records()
            .iter()
            .filter(|record| record.alive)
            .map(|record| record.id)
            .collect();
        windows.sort_unstable();
        let mut workspace_windows: Vec<(u32, Vec<u64>)> = state
            .compositor
            .workspaces
            .iter()
            .map(|workspace| {
                let mut ids = workspace.window_ids();
                ids.sort_unstable();
                (workspace.id, ids)
            })
            .collect();
        workspace_windows.sort_by_key(|(id, _)| *id);
        IdentityBaseline {
            clients,
            surfaces,
            windows,
            workspace_windows,
        }
    }

    /// verify 模式的 Core 证据：相对基线新增且归属相符的三元组。
    #[derive(Debug, Clone, Copy)]
    struct AdmissionEvidence {
        client: u64,
        surface: u64,
        window: u64,
    }

    /// 只读验证 xdg admission：相对基线恰好新增一个 alive client，其恰有一
    /// 个新增 alive surface 关联一个新增 alive window，归属相符且 window 已
    /// 进入 workspace，State 校验干净。
    ///
    /// 只读查询，不修改 State；动态 ID 来自查询结果，不硬编码，不数总数，
    /// 不读日志文本。任何缺失、歧义、错误归属或 validation 失败均为 Err。
    fn verify_xdg_admission(
        state: &State,
        baseline: &IdentityBaseline,
        batch: usize,
    ) -> RunnerResult<AdmissionEvidence> {
        let mut new_clients: Vec<u64> = state
            .clients
            .records()
            .iter()
            .filter(|record| record.alive && !baseline.clients.contains(&record.id))
            .map(|record| record.id)
            .collect();
        new_clients.sort_unstable();
        let [client] = new_clients.as_slice() else {
            return Err(format!(
                "batch{batch} 后相对基线的新增 alive client 必须恰好一个: {new_clients:?}"
            ));
        };
        let mut new_surfaces: Vec<u64> = state
            .surfaces
            .surfaces_for_client(*client)
            .into_iter()
            .filter(|surface| {
                state.surfaces.is_alive(*surface) && !baseline.surfaces.contains(surface)
            })
            .collect();
        new_surfaces.sort_unstable();
        let [surface] = new_surfaces.as_slice() else {
            return Err(format!(
                "client {client} 的新增 alive surface 必须恰好一个: {new_surfaces:?}"
            ));
        };
        let window = state
            .surfaces
            .window_for_surface(*surface)
            .ok_or_else(|| format!("surface {surface} 必须关联 Core window"))?;
        if baseline.windows.contains(&window) || !state.registry.is_alive(window) {
            return Err(format!(
                "surface {surface} 关联的 window 必须是新增且 alive: {window}"
            ));
        }
        let surface_record = state
            .surfaces
            .get(*surface)
            .ok_or_else(|| format!("surface {surface} 必须仍在 registry"))?;
        if surface_record.client != Some(*client) || surface_record.window != Some(window) {
            return Err(format!(
                "surface {surface} 归属不符: client={:?} window={:?}",
                surface_record.client, surface_record.window
            ));
        }
        if !state
            .compositor
            .workspaces
            .iter()
            .any(|workspace| workspace.window_ids().contains(&window))
        {
            return Err(format!("window {window} 必须已进入 workspace"));
        }
        if !state.validate().is_clean() {
            return Err("admission 验证时 State 校验必须干净".to_owned());
        }
        Ok(AdmissionEvidence {
            client: *client,
            surface: *surface,
            window,
        })
    }

    /// A 三元组关闭检查：三类记录仍存在（tombstone 未被误删）、alive=false、
    /// surface→client 归属保持、窗口不被任何 workspace 的 slot/stack 引用。
    ///
    /// 只读；错误文案与旧 disconnect 检查保持一致。
    fn verify_identity_closed(
        state: &State,
        evidence: &AdmissionEvidence,
        batch: usize,
    ) -> RunnerResult<()> {
        let client_record = state
            .clients
            .get(evidence.client)
            .ok_or_else(|| format!("batch{batch} 后 client 记录不得被删除"))?;
        if client_record.alive {
            return Err(format!(
                "batch{batch} 后 client {} 必须已关闭（仍 alive）",
                evidence.client
            ));
        }
        let surface_record = state
            .surfaces
            .get(evidence.surface)
            .ok_or_else(|| format!("batch{batch} 后 surface 记录不得被删除"))?;
        if surface_record.alive {
            return Err(format!(
                "batch{batch} 后 surface {} 必须已关闭（仍 alive）",
                evidence.surface
            ));
        }
        if surface_record.client != Some(evidence.client) {
            return Err(format!(
                "batch{batch} 后 surface {} 的 client 归属必须保持为 {}，实际 {:?}",
                evidence.surface, evidence.client, surface_record.client
            ));
        }
        let window_record = state
            .registry
            .get(evidence.window)
            .ok_or_else(|| format!("batch{batch} 后 window 记录不得被删除"))?;
        if window_record.alive {
            return Err(format!(
                "batch{batch} 后 window {} 必须已关闭（仍 alive）",
                evidence.window
            ));
        }
        if state
            .compositor
            .workspaces
            .iter()
            .any(|workspace| workspace.window_ids().contains(&evidence.window))
        {
            return Err(format!(
                "batch{batch} 后 window {} 不得残留于任何 workspace 的 slot 或 stack",
                evidence.window
            ));
        }
        Ok(())
    }

    /// 基线保持检查：基线窗口仍存活；各 workspace 的窗口列表在排除
    /// `allowed_extra` 后仍与启动基线排序列表精确相等。
    ///
    /// 旧 disconnect 模式传入空 `allowed_extra`，等价于原有精确相等比较，
    /// 不接受任何新增、丢失或重复引用；readmit 只允许已确认的 B 窗口，且该
    /// 窗口必须在全部 workspace 引用中恰好出现一次。
    fn verify_baseline_preserved(
        state: &State,
        baseline: &IdentityBaseline,
        allowed_extra: &[u64],
        batch: usize,
    ) -> RunnerResult<()> {
        for window in &baseline.windows {
            if !state.registry.is_alive(*window) {
                return Err(format!("启动基线 window {window} 必须仍存活"));
            }
        }
        let mut extra_occurrences: Vec<(u64, usize)> =
            allowed_extra.iter().map(|window| (*window, 0)).collect();
        for (workspace_id, expected) in &baseline.workspace_windows {
            let mut actual: Vec<u64> = state
                .compositor
                .workspaces
                .iter()
                .find(|workspace| workspace.id == *workspace_id)
                .map(|workspace| workspace.window_ids())
                .unwrap_or_default();
            actual.sort_unstable();
            for (window, count) in extra_occurrences.iter_mut() {
                *count += actual.iter().filter(|id| *id == window).count();
            }
            let filtered: Vec<u64> = actual
                .iter()
                .copied()
                .filter(|id| !allowed_extra.contains(id))
                .collect();
            if &filtered != expected {
                return Err(format!(
                    "workspace {workspace_id} 的基线归属必须保持: 期望 {expected:?} 实际 {filtered:?}"
                ));
            }
        }
        for (window, count) in extra_occurrences {
            if count != 1 {
                return Err(format!(
                    "batch{batch} 后允许的新增 window {window} 在 workspace 引用中必须恰好出现一次，实际 {count}"
                ));
            }
        }
        Ok(())
    }

    /// 只读验证断连结果：使用 admission 阶段保存的同一组 ID，确认三类记录
    /// 仍存在（tombstone 未被误删）、alive=false、surface 的 client 归属保持、
    /// window 不再被任何 workspace 的 slot/stack 引用、启动基线窗口与归属
    /// 保持、State 校验干净。
    ///
    /// 不修改 State；不做“drop 旧 session 后新建空 State”式伪验证。
    fn verify_xdg_disconnect(
        state: &State,
        baseline: &IdentityBaseline,
        evidence: &AdmissionEvidence,
        batch: usize,
    ) -> RunnerResult<()> {
        verify_identity_closed(state, evidence, batch)?;
        verify_baseline_preserved(state, baseline, &[], batch)?;
        if !state.validate().is_clean() {
            return Err("断连验证时 State 校验必须干净".to_owned());
        }
        Ok(())
    }

    /// readmit 验证：独立确认 B 的动态三元组（身份、存活、归属、布局与
    /// validation），断言 B 各 ID 与对应 A ID 互异，复核 A tombstone 仍保留，
    /// 并在允许已确认 B 窗口的前提下保持基线布局。
    fn verify_xdg_readmission(
        state: &State,
        baseline: &IdentityBaseline,
        a_evidence: &AdmissionEvidence,
        batch: usize,
    ) -> RunnerResult<AdmissionEvidence> {
        let b_evidence = verify_xdg_admission(state, baseline, batch)?;
        if b_evidence.client == a_evidence.client
            || b_evidence.surface == a_evidence.surface
            || b_evidence.window == a_evidence.window
        {
            return Err(format!(
                "batch{batch} 后 B 的三元组必须与 A 完全不相交: a=({},{},{}) b=({},{},{})",
                a_evidence.client,
                a_evidence.surface,
                a_evidence.window,
                b_evidence.client,
                b_evidence.surface,
                b_evidence.window
            ));
        }
        verify_identity_closed(state, a_evidence, batch)?;
        verify_baseline_preserved(state, baseline, &[b_evidence.window], batch)?;
        if !state.validate().is_clean() {
            return Err("readmit 验证时 State 校验必须干净".to_owned());
        }
        Ok(b_evidence)
    }

    /// 批次执行标量：调用方据此决定计数或停止，不累积完整报告。
    struct BatchScalars {
        exit_reason: NestedRuntimeLoopExitReason,
        iterations: usize,
        end_state: NestedRuntimeLifecycleState,
    }

    /// 执行一批并只提取必要标量；方法 Err、Error 退出、报告错误或 validation
    /// 脏均为失败。调用方按终态决定继续、计数或收尾。
    fn run_one_batch(
        orchestrator: &mut NestedRuntimeOrchestrator,
        state: &mut State,
        pumps: &mut usize,
    ) -> RunnerResult<BatchScalars> {
        match orchestrator.run_next_batch(state) {
            Err(error) => Err(format!("batch 方法返回 Err: {error:?}")),
            Ok(report) => {
                *pumps += report.iterations_run;
                let scalars = BatchScalars {
                    exit_reason: report.exit_reason,
                    iterations: report.iterations_run,
                    end_state: orchestrator.state(),
                };
                let report_errors = !report.errors.is_empty();
                let report_clean = report.validation_is_clean;
                drop(report);
                if scalars.exit_reason == NestedRuntimeLoopExitReason::Error
                    || report_errors
                    || !report_clean
                {
                    return Err(format!(
                        "batch 报告失败: exit={:?} errors={} clean={}",
                        scalars.exit_reason, report_errors, report_clean
                    ));
                }
                Ok(scalars)
            }
        }
    }

    /// 两轮生命周期验证：B 关闭证据（同 ID tombstone、归属、布局移出）必须成立，
    /// A 的既有关闭证据必须保持，且 workspace 窗口集合恢复为启动基线（空
    /// allowed_extra＝旧 disconnect 的精确相等强度，B/A 窗口均不得残留）。
    fn verify_xdg_second_close(
        state: &State,
        baseline: &IdentityBaseline,
        a_evidence: &AdmissionEvidence,
        b_evidence: &AdmissionEvidence,
        batch: usize,
    ) -> RunnerResult<()> {
        verify_identity_closed(state, b_evidence, batch)?;
        verify_identity_closed(state, a_evidence, batch)?;
        verify_baseline_preserved(state, baseline, &[], batch)?;
        if !state.validate().is_clean() {
            return Err("两轮关闭验证时 State 校验必须干净".to_owned());
        }
        Ok(())
    }

    /// 门控执行一个正常批次：ready → 等 `run N` → 执行 → done，并按既有
    /// `Started` 语义累计已执行批次数；任何步骤失败原样返回。
    fn run_gated_normal_batch(
        orchestrator: &mut NestedRuntimeOrchestrator,
        state: &mut State,
        gate: &GateReader,
        batch_number: usize,
        pumps: &mut usize,
        batches: &mut usize,
    ) -> RunnerResult<()> {
        write_stdout_line(&format!("batch ready: n={batch_number}"))
            .map_err(|error| format!("输出 batch ready 失败: {error}"))?;
        await_gate_command(gate, batch_number)?;
        let scalars = run_one_batch(orchestrator, state, pumps)?;
        write_stdout_line(&format!(
            "batch done: n={batch_number} exit={:?} pumps={}",
            scalars.exit_reason, scalars.iterations
        ))
        .map_err(|error| format!("输出 batch done 失败: {error}"))?;
        match scalars.end_state {
            NestedRuntimeLifecycleState::Started => {
                *batches += 1;
                Ok(())
            }
            other => Err(format!(
                "batch {batch_number} 正常退出但 session 状态非 Started: {other:?}"
            )),
        }
    }

    pub(super) fn run() -> RunnerResult<()> {
        // 参数在创建任何资源前解析：未知、重复、verify 脱离 step 或两个 verify
        // 互斥参数同时出现的组合直接非零退出。
        let raw_args = std::env::args().skip(1).collect::<Vec<_>>();
        let (step_mode, verify_xdg, verify_disconnect, verify_readmit, verify_readmit_close) =
            match raw_args
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .as_slice()
            {
                [] => (false, false, false, false, false),
                [only] if *only == STEP_ARG => (true, false, false, false, false),
                [first, second]
                    if (*first == STEP_ARG && *second == VERIFY_XDG_ARG)
                        || (*first == VERIFY_XDG_ARG && *second == STEP_ARG) =>
                {
                    (true, true, false, false, false)
                }
                [first, second]
                    if (*first == STEP_ARG && *second == VERIFY_XDG_DISCONNECT_ARG)
                        || (*first == VERIFY_XDG_DISCONNECT_ARG && *second == STEP_ARG) =>
                {
                    (true, false, true, false, false)
                }
                [first, second]
                    if (*first == STEP_ARG && *second == VERIFY_XDG_READMIT_ARG)
                        || (*first == VERIFY_XDG_READMIT_ARG && *second == STEP_ARG) =>
                {
                    (true, false, false, true, false)
                }
                [first, second]
                    if (*first == STEP_ARG && *second == VERIFY_XDG_READMIT_CLOSE_ARG)
                        || (*first == VERIFY_XDG_READMIT_CLOSE_ARG && *second == STEP_ARG) =>
                {
                    (true, false, false, false, true)
                }
                _ => {
                    return Err(
                        "未知、重复或互斥参数，仅支持 --step-batches 与 --verify-xdg-admission／--verify-xdg-disconnect／--verify-xdg-readmit／--verify-xdg-readmit-close 四选一"
                            .to_owned(),
                    );
                }
            };

        let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .ok_or_else(|| "需要 XDG_RUNTIME_DIR".to_owned())?;
        if !runtime_dir.is_absolute() || !runtime_dir.is_dir() {
            return Err("XDG_RUNTIME_DIR 必须为已存在的绝对目录".to_owned());
        }

        let subdir = create_exclusive_subdir(&runtime_dir)?;
        // 子目录创建之后的所有退出路径都必须经过本函数末尾的共同清理。
        let mut notes: Vec<String> = Vec::new();
        let mut cleanup_failures: Vec<String> = Vec::new();
        let mut failure: Option<String> = None;

        let subdir_name = match subdir.file_name().and_then(|name| name.to_str()) {
            Some(name) => name.to_owned(),
            None => {
                failure = Some("自建子目录名必须是 UTF-8".to_owned());
                String::new()
            }
        };
        // 相对 socket 名（含子目录）：wayland bind 会 join 到 XDG 下，无需改接口或环境。
        let socket_name = format!("{subdir_name}/{SOCKET_FILE_NAME}");
        let socket_path = runtime_dir.join(&socket_name);
        let lock_path = subdir.join(LOCK_FILE_NAME);
        if failure.is_none() && socket_path.as_os_str().as_bytes().len() >= MAX_SOCKET_PATH_BYTES {
            failure = Some("完整 socket 路径达到 Unix SUN_LEN 上限，停止".to_owned());
        }

        let mut orchestrator = None;
        let mut state: Option<State> = None;
        let mut baseline = IdentityBaseline::default();
        let mut stop_consumed = false;
        let mut batches = 0usize;
        let mut pumps = 0usize;

        if failure.is_none() {
            let mut resource_orchestrator =
                NestedRuntimeOrchestrator::new(NestedRuntimeOrchestratorConfig {
                    socket_name,
                    loop_config: NestedRuntimeLoopConfig {
                        max_iterations: BATCH_ITERATIONS,
                        pump_timeout: PUMP_TIMEOUT,
                        stop_when_idle: false,
                        continue_after_error: false,
                    },
                });
            // 仅保留默认状态构造前的创建日志，此路径不初始化 DRM。
            let _backend = crate::backend::drm::DrmBackend::new();
            let resource_state = State::new();
            // 只读身份基线在 State::new() 后、启动前保存；mock window 属于基线。
            if verify_xdg || verify_disconnect || verify_readmit || verify_readmit_close {
                baseline = snapshot_alive_identities(&resource_state);
            }
            match resource_orchestrator.start() {
                Err(error) => {
                    // 先释放 owner，再清理由本次可能已绑定的已知文件与自建目录。
                    drop(resource_orchestrator);
                    drop(resource_state);
                    cleanup_failures.extend(cleanup_known_socket_files(&subdir));
                    let subdir_outcome = remove_subdir_if_empty(&subdir, &mut notes);
                    if let Err(error) = subdir_outcome {
                        cleanup_failures.push(error);
                    }
                    let message = if cleanup_failures.is_empty() {
                        format!("orchestrator start 失败: {error:?}")
                    } else {
                        format!(
                            "orchestrator start 失败: {error:?}; cleanup_failures={cleanup_failures:?}"
                        )
                    };
                    return Err(message);
                }
                Ok(_start_report) => {}
            }
            // start 成功后才输出 socket 路径；输出失败只记录，继续进入共同收尾。
            if let Err(error) = write_socket_line(&socket_path) {
                failure = Some(format!("输出 socket 路径失败: {error}"));
            }
            orchestrator = Some(resource_orchestrator);
            state = Some(resource_state);
        }

        // step 门控读取器在批次循环与断连第四批之间保持存活；非 step 模式不创建。
        let gate = if step_mode {
            Some(spawn_gate_reader())
        } else {
            None
        };

        let started_at = Instant::now();
        if let (Some(orchestrator), Some(state)) = (orchestrator.as_mut(), state.as_mut()) {
            if step_mode {
                // step 模式：八秒批间预算暂停，每门改用独立十秒等待预算；
                // 批次执行参数不变，预算语义不中断执行中的 pump。
                let gate_reader = gate.as_ref().expect("step 模式必须持有门控读取器");
                for batch_number in 1..=MAX_NORMAL_BATCHES {
                    if failure.is_some() {
                        break;
                    }
                    if let Err(error) = write_stdout_line(&format!("batch ready: n={batch_number}"))
                    {
                        failure = Some(format!("输出 batch ready 失败: {error}"));
                        break;
                    }
                    if let Err(error) = await_gate_command(gate_reader, batch_number) {
                        failure = Some(error);
                        break;
                    }
                    match run_one_batch(orchestrator, state, &mut pumps) {
                        Err(error) => {
                            failure = Some(error);
                            break;
                        }
                        Ok(scalars) => {
                            if let Err(error) = write_stdout_line(&format!(
                                "batch done: n={batch_number} exit={:?} pumps={}",
                                scalars.exit_reason, scalars.iterations
                            )) {
                                failure = Some(format!("输出 batch done 失败: {error}"));
                                break;
                            }
                            match scalars.end_state {
                                NestedRuntimeLifecycleState::Started => {
                                    batches += 1;
                                }
                                NestedRuntimeLifecycleState::Stopped => {
                                    stop_consumed = matches!(
                                        scalars.exit_reason,
                                        NestedRuntimeLoopExitReason::StopRequested
                                            | NestedRuntimeLoopExitReason::Interrupted
                                    );
                                    break;
                                }
                                other => {
                                    failure = Some(format!(
                                        "batch 正常退出但 session 状态非 Started/Stopped: {other:?}"
                                    ));
                                    break;
                                }
                            }
                        }
                    }
                }
            } else {
                while failure.is_none()
                    && batches < MAX_NORMAL_BATCHES
                    && started_at.elapsed() < SESSION_BUDGET
                {
                    match run_one_batch(orchestrator, state, &mut pumps) {
                        Err(error) => {
                            failure = Some(error);
                            break;
                        }
                        Ok(scalars) => match scalars.end_state {
                            NestedRuntimeLifecycleState::Started => {
                                batches += 1;
                            }
                            NestedRuntimeLifecycleState::Stopped => {
                                // 普通批次已消费停止或中断并自行终结：直接收尾，不再调用 batch。
                                stop_consumed = matches!(
                                    scalars.exit_reason,
                                    NestedRuntimeLoopExitReason::StopRequested
                                        | NestedRuntimeLoopExitReason::Interrupted
                                );
                                break;
                            }
                            other => {
                                failure = Some(format!(
                                    "batch 正常退出但 session 状态非 Started/Stopped: {other:?}"
                                ));
                                break;
                            }
                        },
                    }
                }
            }
        }

        // verify 模式在 batch3 后、owner 释放前只读确认 admission；
        // 成功才输出 Core 证据行，失败保留非零并走正常收尾。
        let mut admission_evidence: Option<AdmissionEvidence> = None;
        if failure.is_none()
            && (verify_xdg || verify_disconnect || verify_readmit || verify_readmit_close)
        {
            match state.as_ref() {
                None => {
                    failure = Some("verify 阶段 State owner 缺失".to_owned());
                }
                Some(state_ref) => match verify_xdg_admission(state_ref, &baseline, batches) {
                    Err(error) => {
                        failure = Some(error);
                    }
                    Ok(evidence) => {
                        admission_evidence = Some(evidence);
                        if let Err(error) = write_stdout_line(&format!(
                            "xdg admission verified: batch={batches} client={} surface={} window={} alive=client/surface/window ownership=surface->client+window workspace=referenced validation=clean",
                            evidence.client, evidence.surface, evidence.window
                        )) {
                            failure = Some(format!("输出 Core 证据行失败: {error}"));
                        }
                    }
                },
            }
        }

        // 断连模式（disconnect／readmit／readmit-close 共用）：admission 成功后进入
        // 第四批，等待 harness 确认客户端已退出后才放行；第四批必须实际执行 pump，
        // 随后用同一组 ID 只读验证断连结果。
        if failure.is_none() && (verify_disconnect || verify_readmit || verify_readmit_close) {
            match admission_evidence {
                None => {
                    failure = Some("断连验证缺少 admission 前置证据".to_owned());
                }
                Some(evidence) => match (orchestrator.as_mut(), state.as_mut(), gate.as_ref()) {
                    (Some(orchestrator), Some(state), Some(gate_reader)) => {
                        if let Err(error) =
                            write_stdout_line(&format!("batch ready: n={DISCONNECT_BATCH_NUMBER}"))
                        {
                            failure = Some(format!("输出 batch ready 失败: {error}"));
                        } else if let Err(error) =
                            await_gate_command(gate_reader, DISCONNECT_BATCH_NUMBER)
                        {
                            failure = Some(error);
                        } else {
                            match run_one_batch(orchestrator, state, &mut pumps) {
                                Err(error) => {
                                    failure = Some(error);
                                }
                                Ok(scalars) => {
                                    let exit_reason = scalars.exit_reason;
                                    let iterations = scalars.iterations;
                                    let end_state = scalars.end_state;
                                    if let Err(error) = write_stdout_line(&format!(
                                        "batch done: n={DISCONNECT_BATCH_NUMBER} exit={exit_reason:?} pumps={iterations}"
                                    )) {
                                        failure = Some(format!("输出 batch done 失败: {error}"));
                                    } else if iterations == 0 {
                                        failure = Some(
                                                "第四批必须实际执行 pump，不能是 0 iteration 的停止消费批次"
                                                    .to_owned(),
                                            );
                                    } else if end_state != NestedRuntimeLifecycleState::Started {
                                        failure = Some(format!(
                                            "第四批正常退出后 session 状态必须为 Started: {end_state:?}"
                                        ));
                                    } else {
                                        // 第四批已实际执行且正常退出：按前三批语义计入已执行批次。
                                        batches += 1;
                                        match verify_xdg_disconnect(
                                            state,
                                            &baseline,
                                            &evidence,
                                            DISCONNECT_BATCH_NUMBER,
                                        ) {
                                            Err(error) => {
                                                failure = Some(error);
                                            }
                                            Ok(()) => {
                                                if let Err(error) = write_stdout_line(&format!(
                                                    "xdg disconnect verified: batch={DISCONNECT_BATCH_NUMBER} client={} surface={} window={} tombstones=client+surface+window alive=false surface_client_preserved=true unreferenced=true baseline_preserved=true validation=clean",
                                                    evidence.client,
                                                    evidence.surface,
                                                    evidence.window
                                                )) {
                                                    failure = Some(format!(
                                                        "输出断连证据行失败: {error}"
                                                    ));
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    _ => {
                        failure = Some("断连第四批缺少 owner 或门控".to_owned());
                    }
                },
            }
        }

        // readmit／readmit-close 模式：A 关闭证据后（harness 才启动 B）进入批 5–7
        // 完成 B admission。旧 readmit 以 finish 确认收尾；readmit-close 用真实
        // 第八批处理 B 断连并验证两轮关闭，收尾门是 `run 8` 而非 finish。
        if failure.is_none() && (verify_readmit || verify_readmit_close) {
            match admission_evidence {
                None => {
                    failure = Some("readmit 验证缺少 A admission 前置证据".to_owned());
                }
                Some(a_evidence) => match (orchestrator.as_mut(), state.as_mut(), gate.as_ref()) {
                    (Some(orchestrator), Some(state), Some(gate_reader)) => {
                        for batch_number in READMIT_FIRST_BATCH..=READMIT_LAST_BATCH {
                            if failure.is_some() {
                                break;
                            }
                            if let Err(error) = run_gated_normal_batch(
                                orchestrator,
                                state,
                                gate_reader,
                                batch_number,
                                &mut pumps,
                                &mut batches,
                            ) {
                                failure = Some(error);
                            }
                        }
                        if failure.is_none() {
                            match verify_xdg_readmission(
                                state,
                                &baseline,
                                &a_evidence,
                                READMIT_LAST_BATCH,
                            ) {
                                Err(error) => {
                                    failure = Some(error);
                                }
                                Ok(b_evidence) => {
                                    if let Err(error) = write_stdout_line(&format!(
                                        "xdg re-admission verified: batch={READMIT_LAST_BATCH} a=({},{},{}) b=({},{},{}) b_alive=client/surface/window a_tombstone=preserved baseline_preserved=true validation=clean",
                                        a_evidence.client,
                                        a_evidence.surface,
                                        a_evidence.window,
                                        b_evidence.client,
                                        b_evidence.surface,
                                        b_evidence.window
                                    )) {
                                        failure = Some(format!("输出 readmit 证据行失败: {error}"));
                                    } else if verify_readmit_close {
                                        // 收尾门是真实第八批：harness 已释放并回收 B 后
                                        // 才发 `run 8`；该批 pump 处理 B 的真实断连。
                                        if let Err(error) = run_gated_normal_batch(
                                            orchestrator,
                                            state,
                                            gate_reader,
                                            SECOND_DISCONNECT_BATCH_NUMBER,
                                            &mut pumps,
                                            &mut batches,
                                        ) {
                                            failure = Some(error);
                                        } else {
                                            match verify_xdg_second_close(
                                                state,
                                                &baseline,
                                                &a_evidence,
                                                &b_evidence,
                                                SECOND_DISCONNECT_BATCH_NUMBER,
                                            ) {
                                                Err(error) => {
                                                    failure = Some(error);
                                                }
                                                Ok(()) => {
                                                    if let Err(error) = write_stdout_line(&format!(
                                                        "xdg second-disconnect verified: batch={SECOND_DISCONNECT_BATCH_NUMBER} a=({},{},{}) b=({},{},{}) b_tombstones=client+surface+window alive=false a_retained=preserved unreferenced=true baseline_restored=true validation=clean",
                                                        a_evidence.client,
                                                        a_evidence.surface,
                                                        a_evidence.window,
                                                        b_evidence.client,
                                                        b_evidence.surface,
                                                        b_evidence.window
                                                    )) {
                                                        failure = Some(format!(
                                                            "输出第二轮关闭证据行失败: {error}"
                                                        ));
                                                    }
                                                }
                                            }
                                        }
                                    } else if let Err(error) = await_finish_command(gate_reader) {
                                        failure = Some(error);
                                    }
                                }
                            }
                        }
                    }
                    _ => {
                        failure = Some("readmit 阶段缺少 owner 或门控".to_owned());
                    }
                },
            }
        }

        // 预算耗尽且仍 Started：请求停止，再用一批消费停止；其他终态直接释放。
        if failure.is_none()
            && orchestrator.as_ref().is_some_and(|orchestrator| {
                orchestrator.state() == NestedRuntimeLifecycleState::Started
            })
        {
            match orchestrator.as_mut() {
                None => {
                    failure = Some("session owner 在停止阶段缺失".to_owned());
                }
                Some(orchestrator) => match orchestrator.stop_handle() {
                    Err(error) => {
                        failure = Some(format!("预算耗尽后获取 stop handle 失败: {error:?}"));
                    }
                    Ok(handle) => {
                        handle.request_stop_and_wakeup();
                        match state.as_mut() {
                            None => {
                                failure = Some("State owner 在停止消费阶段缺失".to_owned());
                            }
                            Some(state) => match orchestrator.run_next_batch(state) {
                                Err(error) => {
                                    failure = Some(format!("停止消费批次返回 Err: {error:?}"));
                                }
                                Ok(report) => {
                                    let exit_reason = report.exit_reason;
                                    let report_errors = !report.errors.is_empty();
                                    let report_clean = report.validation_is_clean;
                                    let iterations = report.iterations_run;
                                    drop(report);
                                    pumps += iterations;
                                    let stopped_at_end = orchestrator.state()
                                        == NestedRuntimeLifecycleState::Stopped;
                                    let stop_reason_ok = matches!(
                                        exit_reason,
                                        NestedRuntimeLoopExitReason::StopRequested
                                            | NestedRuntimeLoopExitReason::Interrupted
                                    );
                                    if stop_reason_ok
                                        && iterations == 0
                                        && !report_errors
                                        && report_clean
                                        && stopped_at_end
                                    {
                                        stop_consumed = true;
                                    } else {
                                        failure = Some(format!(
                                            "停止消费批次未满足 StopRequested/Interrupted+0 iterations+无错误+validation 干净+Stopped: exit={exit_reason:?} iterations={iterations} errors={report_errors} clean={report_clean} state={:?}",
                                            orchestrator.state()
                                        ));
                                    }
                                }
                            },
                        }
                    }
                },
            }
        }

        let final_state = orchestrator
            .as_ref()
            .map_or(NestedRuntimeLifecycleState::Created, |orchestrator| {
                orchestrator.state()
            });
        drop(orchestrator);
        drop(state);
        finish(
            &subdir,
            &socket_path,
            &lock_path,
            failure,
            final_state,
            batches,
            pumps,
            stop_consumed,
            notes,
            cleanup_failures,
        )
    }

    /// 共同收尾：释放 owner、核验并清理由本次创建的资源、输出摘要并汇总失败。
    ///
    /// 原失败与清理失败必须同时上报；清理成功不能把原失败改写为成功。
    #[allow(clippy::too_many_arguments)]
    fn finish(
        subdir: &Path,
        socket_path: &Path,
        lock_path: &Path,
        mut failure: Option<String>,
        final_state: NestedRuntimeLifecycleState,
        batches: usize,
        pumps: usize,
        stop_consumed: bool,
        mut notes: Vec<String>,
        mut cleanup_failures: Vec<String>,
    ) -> RunnerResult<()> {
        // 先释放 owner，再核验 socket/lock 是否已由 owner 释放而消失。
        // orchestrator/state 在前述作用域已 drop；这里只做文件事实核验。
        let socket_gone = !socket_path.exists();
        let lock_gone = !lock_path.exists();
        if !socket_gone || !lock_gone {
            let residual = "owner 释放后 socket 或 lock 仍残留".to_owned();
            notes.push(residual.clone());
            if failure.is_none() {
                failure = Some(residual);
            }
            // 继续清理本次自建目录内的已知残留，但绝不清除原失败语义。
            cleanup_failures.extend(cleanup_known_socket_files(subdir));
        }
        match remove_subdir_if_empty(subdir, &mut notes) {
            Ok(()) => {}
            Err(error) => {
                cleanup_failures.push(error);
            }
        }

        let summary = format!(
            "session runner: batches={batches} pumps={pumps} stop_consumed={stop_consumed} final_state={final_state:?} socket_gone={socket_gone} lock_gone={lock_gone} failure={failure:?} cleanup_failures={cleanup_failures:?} notes={notes:?}"
        );
        if let Err(error) = write_summary_line(&summary) {
            cleanup_failures.push(format!("输出最终摘要失败: {error}"));
        }

        if failure.is_none() {
            failure = if final_state == NestedRuntimeLifecycleState::Stopped {
                None
            } else {
                Some(format!("最终状态非 Stopped: {final_state:?}"))
            };
        }

        match (failure, cleanup_failures.is_empty()) {
            (None, true) => Ok(()),
            (Some(message), true) => Err(message),
            (None, false) => Err(format!("cleanup_failures={cleanup_failures:?}")),
            (Some(message), false) => {
                Err(format!("{message}; cleanup_failures={cleanup_failures:?}"))
            }
        }
    }
}

#[cfg(all(feature = "smithay-linux", target_os = "linux", not(test)))]
fn main() {
    use std::io::Write as _;

    if let Err(error) = session_runner::run() {
        // 最终 stderr 输出使用不 panic 的写入方式。
        let stderr = std::io::stderr();
        let mut handle = stderr.lock();
        let _ = writeln!(&mut handle, "sky_mirror_bounded_session_runner: {error}");
        let _ = handle.flush();
        std::process::exit(1);
    }
}

/// 非 Linux、未启用 smithay-linux 或测试构建不创建 session 资源。
#[cfg(any(not(all(feature = "smithay-linux", target_os = "linux")), test))]
fn main() {
    use std::io::Write as _;

    let stderr = std::io::stderr();
    let mut handle = stderr.lock();
    let _ = writeln!(
        &mut handle,
        "sky_mirror_bounded_session_runner 需要 Linux smithay-linux feature 并直接运行"
    );
    let _ = handle.flush();
    std::process::exit(2);
}
