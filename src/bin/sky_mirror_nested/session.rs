//! 独立会话取权前的资源作用域。目前仅测试构建接入。

use super::{Display, NestedCompositor, Runtime, bind_wayland_socket, runtime_socket::BoundSocket};
use smithay::reexports::rustix::process::geteuid;

type StartResult = Result<(), Box<dyn std::error::Error>>;

/// 保留第一段拒绝夹具的单参接口。成功路径不能静默丢弃已取得的资源。
#[cfg(test)]
fn start(
    acquire: impl FnOnce(&Display<NestedCompositor>, &BoundSocket) -> StartResult,
) -> StartResult {
    run_session(acquire, |(), _, _| panic!("拒绝夹具意外取得授权"))
}

/// 取权时仅出借原件。拒绝则逆序撤监听、退 Display，保留首错；
/// 成功后结束借用，将凭据及两件原资源一次移入服务作用域。
fn run_session<A>(
    acquire: impl FnOnce(
        &Display<NestedCompositor>,
        &BoundSocket,
    ) -> Result<A, Box<dyn std::error::Error>>,
    serve: impl FnOnce(A, Display<NestedCompositor>, BoundSocket) -> StartResult,
) -> StartResult {
    if !smithay::input::pointer::supports_disconnected_focus() {
        return Err("断连焦点清理要求 Rust Wayland 服务端，当前后端不受支持".into());
    }
    let runtime = Runtime::for_session(std::env::var_os("XDG_RUNTIME_DIR"), geteuid().as_raw())?;
    let display = Display::new()?;
    let bound = bind_wayland_socket(runtime, false)?;
    let active = acquire(&display, &bound)?;
    serve(active, display, bound)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod protocol;
