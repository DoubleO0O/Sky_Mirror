//! Sky Mirror compositor 原型的程序入口。
//!
//! 入口层只负责组装全局状态、尝试恢复会话并启动事件循环。
//! workspace、focus、layout 等业务状态不会在这里直接修改，而是统一交由
//! `State` 和 `CompositorState` 管理。

mod backend;
mod core;
// default build 需要编译 adapter 的纯数据 client session 边界及其测试；
// 真实 probe 与 Linux 资源模块仍由 smithay_backend 内部的 feature gate 隔离。
mod smithay_backend;

use core::event_loop::EventLoop;

// 只有无参调用能进入原型的启动、会话读取和模拟循环。
fn main() {
    use std::io::Write;

    const USAGE: &str = "用法: sky_mirror [--help | -h]";
    let mut args = std::env::args_os().skip(1);
    // 即使输出管道已关闭，也按参数返回，不启动模拟器。
    let error = match (args.next(), args.next()) {
        (None, None) => return run_prototype(),
        (Some(flag), None) if flag == "--help" || flag == "-h" => {
            let _ = writeln!(
                std::io::stdout(),
                "{USAGE}\n无参数运行日志原型，模拟输入和绘制，不启动独立会话。"
            );
            return;
        }
        (Some(flag), None) if flag == "--session" => "sky_mirror 日志原型不支持独立会话。",
        _ => USAGE,
    };
    let _ = writeln!(std::io::stderr(), "{error}");
    std::process::exit(1);
}

/// 创建 compositor 全局状态并进入主事件循环。
fn run_prototype() {
    // 提前输出启动日志，便于区分初始化阶段与后续事件循环日志。
    println!("[Sky Mirror] Starting...");

    // 原型入口持有日志占位对象，创建顺序仍早于默认窗口和会话恢复。
    let mut backend = backend::drm::DrmBackend::new();

    // 创建全局根状态。
    //
    // `State::new()` 会建立默认 workspace、窗口注册表以及当前 MVP 使用的测试窗口。
    // 如果随后成功恢复 session，这些纯数据状态会被恢复内容替换。
    let mut state = core::state::State::new();

    // 尝试从固定路径恢复上次会话。
    //
    // 加载失败不是致命错误：首次启动、文件缺失或内容无效时继续使用默认状态，
    // 从而保证 compositor 仍可进入事件循环。
    if let Err(error) = state.load_session("sky_mirror_session.json") {
        println!("[Session] Using default state: {}", error);
    }

    // 创建 calloop 驱动的事件循环。
    //
    // 事件循环创建失败意味着 compositor 无法调度输入和渲染流程，因此直接终止。
    let mut event_loop = EventLoop::new().expect("failed to create compositor event loop");

    // 仅在 calloop 构造成功后初始化，随后由 run 设置运行位并提交首帧。
    println!("[Core] EventLoop started");
    backend.init();

    // 将唯一的全局可变状态借给事件循环运行。
    //
    // EventLoop 本身只负责调度；业务状态修改仍通过 `State::dispatch_action()` 完成。
    event_loop
        .run(&mut state)
        .expect("compositor event loop failed");
}
