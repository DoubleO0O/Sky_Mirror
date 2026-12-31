//! 单一监听上的双窗口协议验收。只观察已提交资源，不导入纹理或完成帧。
use super::{NestedCompositor, Peer, SessionLoop, StartResult, WlClientId, pool_fd::Pool};
use crate::linux_nested::{
    Action, BufferAssignment, LayoutMode, ManagedWindow, ObjectId, Resource, Serial,
    SurfaceAttributes, WindowId, with_states,
};
use smithay::{
    backend::renderer::buffer_dimensions,
    reexports::wayland_protocols::xdg::shell::server::xdg_surface::XdgSurface,
    wayland::{compositor::Damage, shell::xdg::XdgToplevelSurfaceData},
};
use wayland_client::Proxy;

mod exit;

// 客户端低号刻意重叠。只留服务端身份值，不能在断连时持有客户 fd 或缓冲 Lease。
struct Identity {
    owner: WlClientId,
    id: WindowId,
    slot: u8,
    root: ObjectId,
    shell: ObjectId,
    top: ObjectId,
    images: Vec<(ObjectId, ObjectId)>,
}

impl Identity {
    fn capture(s: &NestedCompositor, c: &Peer, owner: WlClientId, slot: u8) -> Self {
        let mut roles = s
            .windows
            .values()
            .filter(|w| w._client_id.as_ref() == Some(&owner));
        let w = roles.next().unwrap();
        assert!(roles.next().is_none());
        let shell = w
            .toplevel
            .wl_surface()
            .client()
            .unwrap()
            .object_from_protocol_id::<XdgSurface>(
                &s.display_handle,
                c.role().shell.id().protocol_id(),
            )
            .unwrap();
        let this = Self {
            owner,
            slot,
            id: w.window_id,
            root: w.surface_id.clone(),
            top: w.toplevel.xdg_toplevel().id(),
            shell: shell.id(),
            images: vec![],
        };
        this.waiting(s, c);
        this
    }

    fn live<'a>(&self, s: &'a NestedCompositor, c: &Peer) -> &'a ManagedWindow {
        let w = &s.windows[&self.id];
        assert!(s.core.registry.is_alive(self.id) && w.publishable(&s.display_handle));
        assert_eq!(w.window_id, self.id);
        assert_eq!(w._client_id.as_ref(), Some(&self.owner));
        assert_eq!(w.surface_id, self.root);
        assert_eq!(w.toplevel.xdg_toplevel().id(), self.top);
        assert_eq!(s.surface_to_window[&self.root], self.id);
        assert_eq!(s.toplevel_to_window[&self.top], self.id);
        let role = c.role();
        let backend = s.display_handle.backend_handle();
        for (id, proxy) in [
            (&self.root, role.root.id()),
            (&self.shell, role.shell.id()),
            (&self.top, role.top.id()),
        ] {
            assert_eq!(backend.get_client(id.clone()).unwrap(), self.owner);
            assert_eq!(id.protocol_id(), proxy.protocol_id());
        }
        assert_eq!(
            s.core
                .compositor
                .current_workspace()
                .unwrap()
                .slot_window(self.slot),
            Some(self.id)
        );
        assert_eq!(
            s.core
                .compositor
                .workspaces
                .iter()
                .flat_map(|ws| ws.window_ids())
                .filter(|&id| id == self.id)
                .count(),
            1
        );
        w
    }

    fn waiting(&self, s: &NestedCompositor, c: &Peer) {
        let w = self.live(s, c);
        assert!(c.configuration(self.slot == 1).is_none());
        assert!(
            w.initial.is_some()
                && w.last_configured_size.is_none()
                && w.last_configured_activated.is_none()
        );
        assert!(w.pending_buffer.is_none() && w.pending_callbacks.is_empty());
        self.serial(w, None, false, false);
    }

    fn serial(&self, w: &ManagedWindow, n: Option<u32>, acked: bool, committed: bool) {
        with_states(w.toplevel.wl_surface(), |states| {
            let r = states
                .data_map
                .get::<XdgToplevelSurfaceData>()
                .unwrap()
                .lock()
                .unwrap();
            assert_eq!(r.initial_configure_sent, n.is_some());
            let serial = n.map(Serial::from);
            assert_eq!(r.configure_serial, serial.filter(|_| acked));
            assert_eq!(r.current_serial, serial.filter(|_| committed));
            let pending = r.pending_configures();
            if n.is_some() && !acked {
                assert_eq!(pending.len(), 1);
                assert_eq!(Some(pending[0].serial), serial);
            } else {
                assert!(pending.is_empty());
            }
        });
    }

    // 在 attach 屏障确认下一张图和帧请求尚未进入正式待取项。
    fn staged(&mut self, s: &NestedCompositor, c: &Peer) {
        let w = self.live(s, c);
        let (buffer, callback) = &c.role().images[self.images.len()];
        let pair = with_states(w.toplevel.wl_surface(), |states| {
            let mut attrs = states.cached_state.get::<SurfaceAttributes>();
            let next = attrs.pending();
            let Some(BufferAssignment::NewBuffer(pixel)) = &next.buffer else {
                panic!("缺少新图挂载")
            };
            let [frame] = next.frame_callbacks.as_slice() else {
                panic!("缺少唯一帧请求")
            };
            assert!(
                matches!(next.damage.as_slice(),[Damage::Surface(r)] if (r.loc.x,r.loc.y,r.size.w,r.size.h)==(0,0,384,284))
            );
            let size = buffer_dimensions(pixel).unwrap();
            assert_eq!((size.w, size.h), (384, 284));
            assert_eq!(pixel.id().protocol_id(), buffer.id().protocol_id());
            assert_eq!(frame.id().protocol_id(), callback.id().protocol_id());
            assert!(pixel.id().same_client_as(&self.root) && frame.id().same_client_as(&self.root));
            assert!(pixel.is_alive() && frame.is_alive());
            (pixel.id(), frame.id())
        });
        assert!(
            self.images
                .iter()
                .all(|(b, f)| b != &pair.0 && f != &pair.1)
        );
        self.images.push(pair);
    }

    fn content(&self, s: &NestedCompositor, c: &Peer, serial: u32, count: usize) {
        let w = self.live(s, c);
        assert_eq!(c.configuration(self.slot == 1), Some(serial));
        c.check_releases(count == 2);
        self.serial(w, Some(serial), true, count > 0);
        assert_eq!(w.pending_callbacks.len(), count);
        assert_eq!(
            w.pending_buffer.as_ref().map(|b| b.id()),
            self.images[..count].last().map(|pair| pair.0.clone())
        );
        assert!(w.texture.is_none() && !w.explicitly_unmapped);
        for (frame, (_, id)) in w.pending_callbacks.iter().zip(&self.images) {
            assert!(frame.is_alive());
            assert_eq!(frame.id(), *id);
        }
        for (pixel, frame) in &self.images {
            for id in [pixel, frame] {
                assert_eq!(
                    s.display_handle
                        .backend_handle()
                        .get_client(id.clone())
                        .unwrap(),
                    self.owner
                );
            }
        }
    }

    fn gone(&self, session: &SessionLoop) {
        let s = &session.data.state;
        assert!(!session.active(&self.owner));
        assert!(!s.windows.contains_key(&self.id));
        assert!(!s.surface_to_window.contains_key(&self.root));
        assert!(!s.toplevel_to_window.contains_key(&self.top));
        assert!(!s.core.registry.get(self.id).unwrap().alive);
        assert!(
            !s.core
                .compositor
                .workspaces
                .iter()
                .any(|ws| ws.window_ids().contains(&self.id))
        );
        assert!(s.cut_gate.is_none() && s.tail.is_none());
    }
}

// 仅保留完整身份、配置序号和分配进度；两个测试共用至 B2 挂起的全部协议断言。
struct Pair {
    first: Identity,
    second: Identity,
    serial: u32,
    next: WindowId,
}

impl Pair {
    fn survivor(&self, session: &SessionLoop, b: &Peer, count: usize) {
        self.first.gone(session);
        let s = &session.data.state;
        assert_eq!(session.clients(), [self.second.owner.clone()]);
        assert_eq!(
            (
                s.windows.len(),
                s.surface_to_window.len(),
                s.toplevel_to_window.len()
            ),
            (1, 1, 1)
        );
        assert_eq!(s.core.registry.next_id(), self.next);
        assert_eq!(s.core.compositor.focus.window, Some(self.second.id));
        self.second.content(s, b, self.serial, count);
    }

    fn stage_second(&mut self, session: &mut SessionLoop, a: Peer, b: &mut Peer) -> StartResult {
        // 不预排 B 请求。释放整个 A（含 observer），只有一次真实 Display 回调可完成清退。
        drop(a);
        session.turn_checked(session.deadline(), None, |session| {
            assert_eq!(session.data.display_calls, 1);
            self.survivor(session, b, 1);
        })?;
        b.quiet();
        self.survivor(session, b, 1);
        session.sync(b, "B-live")?;
        self.survivor(session, b, 1);

        let image = b.attach_image(0xc3);
        session.sync(b, "B-attach")?;
        self.second.staged(&session.data.state, b);
        session.pools.push(Pool::bind("B2", image));
        self.survivor(session, b, 1);
        Ok(())
    }
}

impl SessionLoop {
    fn first_image(
        &mut self,
        c: &mut Peer,
        key: &mut Identity,
        shade: u8,
    ) -> Result<u32, Box<dyn std::error::Error>> {
        key.waiting(&self.data.state, c);
        c.role().root.commit();
        self.sync(c, "empty")?;
        let serial = c.configuration(key.slot == 1).unwrap();
        let w = key.live(&self.data.state, c);
        assert!(w.initial.is_none() && w.pending_buffer.is_none());
        key.serial(w, Some(serial), false, false);
        c.role().shell.ack_configure(serial);
        self.sync(c, "ack")?;
        key.content(&self.data.state, c, serial, 0);
        let image = c.attach_image(shade);
        self.sync(c, "attach")?;
        key.staged(&self.data.state, c);
        self.pools
            .push(Pool::bind(if key.slot == 0 { "A1" } else { "B1" }, image));
        key.content(&self.data.state, c, serial, 0);
        c.role().root.commit();
        self.sync(c, "commit")?;
        key.content(&self.data.state, c, serial, 1);
        Ok(serial)
    }

    fn open_pair(
        &mut self,
        a: &mut Peer,
        ia: WlClientId,
        b: &mut Peer,
        ib: WlClientId,
    ) -> Result<Pair, Box<dyn std::error::Error>> {
        self.data.state.request_action(Action::SetLayoutGrid);
        self.data.state.sync_layout_and_configure();
        assert_eq!(
            self.data
                .state
                .core
                .compositor
                .current_workspace()
                .unwrap()
                .layout,
            LayoutMode::Grid
        );
        a.open_window();
        self.sync(a, "A-role")?;
        let mut first = Identity::capture(&self.data.state, a, ia, 0);
        b.open_window();
        self.sync(b, "B-role")?;
        let mut second = Identity::capture(&self.data.state, b, ib, 1);
        assert_ne!(first.id, second.id);
        assert_ne!(first.root, second.root);
        assert_eq!(first.root.protocol_id(), second.root.protocol_id());
        assert_eq!(first.top.protocol_id(), second.top.protocol_id());
        assert_eq!(first.shell.protocol_id(), second.shell.protocol_id());
        assert_eq!(
            self.data.state.core.compositor.focus.window,
            Some(second.id)
        );
        let sa = self.first_image(a, &mut first, 0x21)?;
        second.waiting(&self.data.state, b);
        let sb = self.first_image(b, &mut second, 0x72)?;
        a.quiet();
        b.quiet();
        first.content(&self.data.state, a, sa, 1);
        second.content(&self.data.state, b, sb, 1);
        assert!(self.active(&first.owner) && self.active(&second.owner));
        assert_eq!(self.clients().len(), 2);
        let next = self.data.state.core.registry.next_id();
        Ok(Pair {
            first,
            second,
            serial: sb,
            next,
        })
    }

    pub(super) fn windows(
        &mut self,
        mut a: Peer,
        ia: WlClientId,
        b: &mut Peer,
        ib: WlClientId,
    ) -> StartResult {
        let mut pair = self.open_pair(&mut a, ia, b, ib)?;
        pair.stage_second(self, a, b)?;
        // 缺最后一次 commit 时必须在本轮因收不到 B1.release 失败。
        let deadline = self.deadline();
        b.role().root.commit();
        b.send("B-commit");
        self.turn(deadline, None)?;
        assert_eq!(self.data.display_calls, 1);
        b.receive_replacement(deadline);
        pair.survivor(self, b, 2);

        // 末轮纯 sync 只走原退出刷写，不派发下一轮。原 check 负责 EOF 与资源复核。
        let deadline = self.deadline();
        b.send("B-tail");
        self.turn(deadline, Some(b))?;
        assert_eq!(self.data.display_calls, 1);
        pair.survivor(self, b, 2);
        Ok(())
    }
}
