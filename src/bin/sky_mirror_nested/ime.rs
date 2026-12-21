//! 单席位输入法。普通监听器只接收应用。管理器和虚拟键盘的可见性由
//! 合成器创建的私有连接决定，实际读写还必须通过当前文本焦点及激活代次检查。
//! 不按进程号、标题或同用户身份提升权限，也不为候选窗创建 Core 窗口。
use super::*;
use ime_launcher::ImeLauncher;
use smithay::reexports::{
    wayland_protocols::wp::text_input::zv3::server::{
        zwp_text_input_manager_v3::{self as text_manager, ZwpTextInputManagerV3 as TextManager},
        zwp_text_input_v3::{self as ti, ZwpTextInputV3 as Text},
    },
    wayland_protocols_misc::zwp_input_method_v2::server::{
        zwp_input_method_keyboard_grab_v2::ZwpInputMethodKeyboardGrabV2 as Grab,
        zwp_input_method_manager_v2::{
            self as method_manager, ZwpInputMethodManagerV2 as MethodManager,
        },
        zwp_input_method_v2::{self as im, ZwpInputMethodV2 as Method},
        zwp_input_popup_surface_v2::ZwpInputPopupSurfaceV2 as Popup,
    },
    wayland_server::{DataInit, Dispatch, GlobalDispatch, New, WEnum, backend::GlobalId},
};
use std::{
    io,
    net::Shutdown,
    os::unix::net::UnixStream,
    sync::atomic::{AtomicBool, Ordering},
};

mod keys;
mod popup;
mod text;

/// 显式启动的专线服务可选择自己的首次交互约定。协议没有统一的就绪回执，
/// 不靠进程名、注册表绑定或应用身份猜测，默认按当前已有抓取立即路由。
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum StartPolicy {
    #[default]
    Direct,
    Grab,
    Preedit,
}

impl StartPolicy {
    fn configured(self, value: Option<&str>) -> Self {
        match value {
            Some("grab") => Self::Grab,
            Some("preedit") => Self::Preedit,
            Some("direct") => Self::Direct,
            _ => self,
        }
    }
}

#[test]
fn login_policy_only_changes_on_a_recognized_override() {
    use StartPolicy::*;
    // 旧的显式程序缺省为直通。拼错覆盖值不能取消登录预设的首键保护。
    for value in [None, Some(""), Some("misspelled")] {
        for default in [Direct, Grab, Preedit] {
            assert!(default.configured(value) == default);
        }
    }
    assert!(Grab.configured(Some("direct")) == Direct);
    assert!(Preedit.configured(Some("grab")) == Grab);
    assert!(Direct.configured(Some("preedit")) == Preedit);
}

/// 私有连接和子进程只有一个 owner。即使服务意外派生进程，关闭服务器端
/// 也会切断该连接的所有副本，不把释放协议权限的责任推给外部程序。
struct Channel {
    id: WlClientId,
    closed: Arc<AtomicBool>,
    control: UnixStream,
    globals: [GlobalId; 3],
    launcher: Option<ImeLauncher>,
}

impl Drop for Channel {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
        let _ = self.control.shutdown(Shutdown::Both);
        // 字段按所有权回收，先撤权，再由 ImeLauncher 回收直接子进程。
    }
}

/// 文本焦点只跟随 Seat 的实际键盘目标。聚焦顶层不等于已启用编辑器，
/// 输入法抓取对象和虚拟键盘的存在也不代表当前有权接收按键。
#[derive(Default)]
pub(super) struct InputMethod {
    pub(super) start_policy: StartPolicy,
    channel: Option<Channel>,
    focus: Option<WlSurface>,
    texts: HashMap<ObjectId, text::Editor>,
    active: Option<ObjectId>,
    method: Option<Method>,
    serial: u32,
    // 本次 activate 对应的首个 done。跨焦点的结果不能混入下一编辑器。
    activation: Option<u32>,
    edits: text::Edits,
    // 只能在当前 Display 分发期间存活，绑定原编辑器，不能跨越焦点或服务代次。
    choice: Option<text::Choice>,
    keys: keys::Routing,
    popup: Option<popup::Candidate>,
}

impl InputMethod {
    pub(super) fn trusted(&self, client: &Client) -> bool {
        self.channel
            .as_ref()
            .is_some_and(|c| c.id == client.id() && !c.closed.load(Ordering::Acquire))
    }

    fn live(&self) -> bool {
        self.channel
            .as_ref()
            .is_some_and(|c| !c.closed.load(Ordering::Acquire))
            && self.method.as_ref().is_some_and(Resource::is_alive)
            && self.focus.as_ref().is_some_and(Resource::is_alive)
            && self.activation.is_some()
            && self
                .active
                .as_ref()
                .and_then(|id| self.texts.get(id))
                .is_some_and(|e| e.object.is_alive())
    }
}

impl NestedCompositor {
    /// 两个后端共用同一协议边界。先结清本次已接受的上屏，再把分发错误
    /// 交给调用方。不得把未配对的上屏拖到下一轮事件、绘制或等待之后。
    pub(super) fn dispatch_clients(&mut self, display: &mut Display<Self>) -> io::Result<usize> {
        let result = display.dispatch_clients(self);
        self.ime.finish_choice();
        result
    }

    /// 仅显式配置才启动服务。启动失败保留原键盘路径及桌面退出能力。
    pub(super) fn start_input_method(&mut self, session_directory: Option<&std::path::Path>) {
        let result = ImeLauncher::start(session_directory).and_then(|configured| {
            if let Some((launcher, stream, policy)) = configured {
                self.attach_input_method(stream)?;
                self.ime.start_policy =
                    policy.configured(std::env::var("SKY_MIRROR_IME_START").ok().as_deref());
                self.ime
                    .channel
                    .as_mut()
                    .expect("已登记的专用连接")
                    .launcher = Some(launcher);
            }
            Ok(())
        });
        if let Err(error) = result {
            eprintln!("[Sky Mirror] 输入法启动失败，保留普通键盘：{error}");
        }
    }

    /// 只从本进程创建的 socketpair 进入。Global 绑定到包含代次的 ClientId，
    /// 客户端即使猜中注册表中的数值名也不能从普通 socket 绑定特权管理器。
    pub(super) fn attach_input_method(&mut self, stream: UnixStream) -> io::Result<WlClientId> {
        if self.ime.channel.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "席位已有输入法服务",
            ));
        }
        let control = stream.try_clone()?;
        let closed = Arc::new(AtomicBool::new(false));
        let data = NestedClientData {
            input_method_closed: Some(closed.clone()),
            ..Default::default()
        };
        let id = self
            .display_handle
            .insert_client(stream, Arc::new(data))?
            .id();
        let display = &self.display_handle;
        let globals = [
            display.create_global::<Self, TextManager, _>(1, ()),
            display.create_global::<Self, MethodManager, _>(1, id.clone()),
            keys::virtual_keyboard_global(display, id.clone()),
        ];
        self.ime.channel = Some(Channel {
            id: id.clone(),
            closed,
            control,
            globals,
            launcher: None,
        });
        Ok(id)
    }

    /// 不能让已退出的前台服务借派生进程延续授权。正常事件循环非阻塞检查。
    pub(super) fn check_input_method(&mut self) {
        let Some(channel) = &mut self.ime.channel else {
            return;
        };
        if channel.closed.load(Ordering::Acquire)
            || channel
                .launcher
                .as_mut()
                .is_some_and(|p| !matches!(p.try_wait(), Ok(None)))
        {
            self.stop_input_method();
        } else {
            self.expire_activation(Instant::now());
        }
    }

    pub(super) fn stop_input_method(&mut self) {
        self.ime.finish_choice();
        if self.ime.channel.is_none() {
            return;
        }
        self.forward_unclaimed_keys();
        self.balance_ime_keys();
        self.sync_text_focus(None);
        let mut previous = std::mem::take(&mut self.ime);
        self.ime.keys.retain_releases(&mut previous.keys);
        if let Some(channel) = previous.channel {
            // 先停止新绑定。已经在途的请求仍由当前 channel 身份检查拒绝。
            for id in &channel.globals {
                self.display_handle.disable_global::<Self>(id.clone());
            }
            drop(channel);
        }
        self.needs_redraw = true;
    }

    /// 该回调也会在 Smithay 持有键盘锁时运行，不能在此再次访问 KeyboardHandle。
    pub(super) fn sync_text_focus(&mut self, surface: Option<&WlSurface>) {
        if self.ime.channel.is_none() {
            return;
        }
        let target = surface.filter(|s| {
            self.host_focused
                && !self.help_visible
                && s.is_alive()
                && self.surface_to_window.get(&s.id()).is_some_and(|id| {
                    self.core.compositor.focus.window == Some(*id)
                        && self
                            .windows
                            .get(id)
                            .is_some_and(|w| w.views.current.is_some())
                })
        });
        if self.ime.focus.as_ref() == target {
            return;
        }
        self.ime.keys.leave();
        self.end_editing();
        let previous = self.ime.focus.take();
        for editor in self.ime.texts.values_mut() {
            editor.reset();
            let object = &editor.object;
            if let Some(old) = &previous
                && old.is_alive()
                && object.id().same_client_as(&old.id())
            {
                object.leave(old);
            }
            if let Some(new) = target
                && object.id().same_client_as(&new.id())
            {
                object.enter(new);
            }
        }
        self.ime.focus = target.cloned();
    }

    pub(super) fn refresh_text_focus(&mut self) {
        if self.ime.channel.is_some() {
            let focus = self.seat.get_keyboard().and_then(|k| k.current_focus());
            // 帮助层只隐藏文本目标，原应用没有收到键盘 leave。此处已离开
            // Seat 回调，必须在清除本代记录前补齐应用实际收到的按下。
            if self.help_visible && focus.is_some() && focus == self.ime.focus {
                self.balance_ime_keys();
            }
            self.sync_text_focus(focus.as_ref());
        }
    }
}

impl GlobalDispatch<MethodManager, WlClientId> for NestedCompositor {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<MethodManager>,
        _: &WlClientId,
        init: &mut DataInit<'_, Self>,
    ) {
        init.init(resource, ());
    }

    fn can_view(client: Client, owner: &WlClientId) -> bool {
        client.id() == *owner
    }
}

impl Dispatch<MethodManager, ()> for NestedCompositor {
    fn request(
        state: &mut Self,
        client: &Client,
        _: &MethodManager,
        request: method_manager::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        if let method_manager::Request::GetInputMethod { seat, input_method } = request {
            state.ime.finish_choice();
            let method = init.init(input_method, ());
            if !state.ime.trusted(client) || !state.seat.owns(&seat) || state.ime.method.is_some() {
                method.unavailable();
                return;
            }
            state.ime.method = Some(method);
            state.ime.serial = 0;
            // 应用与服务可以任意次序连接。编辑器若已 enable，补齐本次状态。
            state.update_method(true);
        }
    }
}

impl Dispatch<Method, ()> for NestedCompositor {
    fn request(
        state: &mut Self,
        client: &Client,
        method: &Method,
        request: im::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        let valid = state.ime.trusted(client) && state.ime.method.as_ref() == Some(method);
        let authorized = valid && state.ime.live();
        state.ime.before_edit(&request, authorized);
        match request {
            im::Request::GetInputPopupSurface { id, surface } => {
                let role = init.init(id, ());
                if valid {
                    state.new_candidate(method, role, surface);
                }
            }
            im::Request::GrabKeyboard { keyboard } => {
                let grab = init.init(keyboard, ());
                if valid {
                    state.grab_ime_keyboard(grab);
                }
            }
            _ if !authorized => {}
            im::Request::CommitString { text } => {
                state.ime.edits.replaced_commit |= state.ime.edits.commit.replace(text).is_some();
            }
            im::Request::SetPreeditString {
                text,
                cursor_begin,
                cursor_end,
            } => {
                state.ime.edits.preedit = Some((text, cursor_begin, cursor_end));
            }
            im::Request::DeleteSurroundingText {
                before_length,
                after_length,
            } => {
                state.ime.edits.delete = Some((before_length, after_length));
            }
            im::Request::Commit { serial } => {
                if state.ime.commit_edits(serial) {
                    state.preedit_committed();
                }
            }
            _ => {}
        }
    }

    fn destroyed(state: &mut Self, _: WlClientId, method: &Method, _: &()) {
        if state.ime.method.as_ref() == Some(method) {
            state.ime.finish_choice();
            state.forward_unclaimed_keys();
            state.ime.method = None;
            state.deactivate_method();
            state.ime.keys.detach();
            state.ime.popup = None;
            state.needs_redraw = true;
        }
    }
}
