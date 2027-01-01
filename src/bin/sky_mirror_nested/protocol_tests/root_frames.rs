//! 同一时刻只持有一批根资格。协议与队列走真实连接，只注入宿主提交结果。
use super::*;
use wayland_client::Proxy;

struct Root {
    client: TestClient,
    surface: wl_surface::WlSurface,
    id: WindowId,
    sid: ObjectId,
    tid: ObjectId,
    generation: std::rc::Weak<()>,
}

impl Root {
    fn open(
        mut client: TestClient,
        d: &mut Display<NestedCompositor>,
        s: &mut NestedCompositor,
    ) -> Self {
        let (surface, _xdg, top) = client.frame_window(d, s);
        let id = s.core.compositor.focus.window.unwrap();
        surface.attach(Some(&client.test_pixel()), 0, 0);
        surface.commit();
        assert!(client.sync_frames(d, s).is_empty());
        let w = &s.windows[&id];
        let sid = w.surface_id.clone();
        let tid = w.toplevel.xdg_toplevel().id();
        assert_eq!(sid.protocol_id(), surface.id().protocol_id());
        assert_eq!(tid.protocol_id(), top.id().protocol_id());
        assert!(w.pending_buffer.is_some());
        let generation = Rc::downgrade(&w.frame_generation);
        let root = Self {
            client,
            surface,
            id,
            sid,
            tid,
            generation,
        };
        root.pending(s, &[]);
        root
    }

    // 协议数字只在本连接内对位。跨提交及跨屏障检查完整服务端身份、顺序和活性。
    fn pending(&self, s: &NestedCompositor, expected: &[&ObjectId]) {
        let w = &s.windows[&self.id];
        assert!(w.publishable(&s.display_handle) && !w.explicitly_unmapped);
        assert_eq!(w._client_id.as_ref(), Some(&self.client.server_id));
        assert_eq!(w.surface_id, self.sid);
        assert_eq!(w.toplevel.xdg_toplevel().id(), self.tid);
        assert_eq!(s.surface_to_window[&self.sid], self.id);
        assert_eq!(s.toplevel_to_window[&self.tid], self.id);
        assert!(self.generation.ptr_eq(&Rc::downgrade(&w.frame_generation)));
        assert_eq!(w.pending_callbacks.len(), expected.len());
        for (cb, &id) in w.pending_callbacks.iter().zip(expected) {
            assert!(cb.is_alive() && id.same_client_as(&self.sid));
            assert_eq!(&cb.id(), id);
        }
    }

    fn request(
        &mut self,
        d: &mut Display<NestedCompositor>,
        s: &mut NestedCompositor,
        tag: u32,
    ) -> ObjectId {
        let proxy = self
            .surface
            .frame(&self.client.queue.handle(), CallbackTag::Frame(tag));
        self.surface.commit();
        assert!(self.client.sync_frames(d, s).is_empty());
        let last = s.windows[&self.id].pending_callbacks.last().unwrap();
        assert!(last.is_alive());
        assert_eq!(last.id().protocol_id(), proxy.id().protocol_id());
        last.id()
    }

    fn received(
        &mut self,
        d: &mut Display<NestedCompositor>,
        s: &mut NestedCompositor,
        tags: &[u32],
        pending: &[&ObjectId],
    ) {
        self.pending(s, pending);
        assert_eq!(self.client.sync_frames(d, s), tags);
        assert!(self.client.sync_frames(d, s).is_empty());
        self.pending(s, pending);
    }

    // 只有这一根可见。下一批须兑现唯一余项，再驱一帧不得重发。
    fn finish(&mut self, d: &mut Display<NestedCompositor>, s: &mut NestedCompositor, tag: u32) {
        let next = capture(s, &[(self, 1)]);
        s.complete_frame(next, Ok(())).unwrap();
        self.received(d, s, &[tag], &[]);
        let empty = capture(s, &[(self, 0)]);
        s.complete_frame(empty, Ok(())).unwrap();
        self.received(d, s, &[], &[]);
    }
}

fn capture(s: &NestedCompositor, expected: &[(&Root, usize)]) -> FrameRecipients {
    let mut layers = Vec::new();
    let batch = s.visit_frame_cards(&s.current_placements(), |c| {
        layers.push((c.window_id, c.opacity));
    });
    assert!(
        layers
            .into_iter()
            .eq(expected.iter().map(|(r, _)| (r.id, 1.0_f32)))
    );
    assert_eq!(batch.len(), expected.len());
    for (item, &(root, count)) in batch.iter().zip(expected) {
        assert_eq!(item.window, root.id);
        let (generation, n) = item.prefix.as_ref().expect("可见的挂图根须有前缀");
        assert!(generation.ptr_eq(&root.generation) && generation.upgrade().is_some());
        assert_eq!(*n, count);
        assert_eq!(s.windows[&root.id].pending_callbacks.len(), count);
    }
    batch
}

#[test]
fn zero_prefix_defers_same_generation_request_to_next_frame() {
    let (mut d, mut s) = server();
    s.config.animation.enabled = false;
    let mut root = Root::open(TestClient::connect(&mut d, &mut s), &mut d, &mut s);
    let empty = capture(&s, &[(&root, 0)]);
    let id = root.request(&mut d, &mut s, 301);
    root.pending(&s, &[&id]);
    s.complete_frame(empty, Ok(())).unwrap();
    root.received(&mut d, &mut s, &[], &[&id]);
    root.finish(&mut d, &mut s, 301);
}

#[test]
fn failed_submit_keeps_original_callbacks_and_retry_excludes_late_request() {
    use smithay::backend::SwapBuffersError::AlreadySwapped;
    let (mut d, mut s) = server();
    s.config.animation.enabled = false;
    let mut root = Root::open(TestClient::connect(&mut d, &mut s), &mut d, &mut s);
    let a = root.request(&mut d, &mut s, 401);
    root.pending(&s, &[&a]);
    let first = capture(&s, &[(&root, 1)]);
    let b = root.request(&mut d, &mut s, 402);
    assert_ne!(a, b);
    root.pending(&s, &[&a, &b]);
    assert!(s.needs_redraw);
    assert!(matches!(
        s.complete_frame(first, Err(AlreadySwapped)),
        Err(AlreadySwapped)
    ));
    assert!(s.needs_redraw);
    root.received(&mut d, &mut s, &[], &[&a, &b]);
    assert!(s.needs_redraw);

    let retry = capture(&s, &[(&root, 2)]);
    let c = root.request(&mut d, &mut s, 403);
    assert!(c != a && c != b);
    root.pending(&s, &[&a, &b, &c]);
    s.complete_frame(retry, Ok(())).unwrap();
    root.received(&mut d, &mut s, &[401, 402], &[&c]);
    root.finish(&mut d, &mut s, 403);
}

#[test]
fn disconnected_first_root_does_not_cancel_or_extend_surviving_prefix() {
    let (mut d, mut s) = server();
    s.config.animation.enabled = false;
    s.request_action(Action::SetLayoutGrid);
    s.sync_layout_and_configure();
    let (client, watch) = TestClient::connect_watched(&mut d, &mut s, false);
    let mut a = Root::open(client, &mut d, &mut s);
    let mut b = Root::open(TestClient::connect(&mut d, &mut s), &mut d, &mut s);
    assert_eq!(watch.peer, a.client.server_id);
    assert_ne!(watch.peer, b.client.server_id);
    assert_ne!(a.id, b.id);
    let old_a = a.request(&mut d, &mut s, 501);
    let old_b = b.request(&mut d, &mut s, 601);
    assert!(!old_a.same_client_as(&old_b));
    // B 入场后 A 可能收到失焦配置。排尽自动 ACK，不能让残余请求冒充 EOF。
    let count = a.client.events.configures;
    a.received(&mut d, &mut s, &[], &[&old_a]);
    assert_eq!(a.client.events.configures, count);
    b.pending(&s, &[&old_b]);
    assert!(
        s.current_placements()
            .iter()
            .map(|p| (p.0, p.1))
            .eq([(0, a.id), (1, b.id)])
    );
    let batch = capture(&s, &[(&a, 1), (&b, 1)]);

    // A 排在首位。观测端只持有服务端副本；清退不能依赖下一轮派发或 B 的屏障。
    let peer = a.client.server_id.clone();
    let departed = a.id;
    drop(a);
    let deadline = Instant::now() + Duration::from_secs(2);
    watch.wait(&d);
    assert!(Instant::now() < deadline, "等待 A 的 EOF 超时");
    d.dispatch_clients(&mut s).unwrap();
    assert!(Instant::now() < deadline, "EOF 和单次派发超过共同截止时间");
    let handle = d.handle().backend_handle();
    assert!(handle.get_client_data(peer).is_err());
    assert!(handle.get_client_data(b.client.server_id.clone()).is_ok());
    let check = |s: &NestedCompositor| {
        assert!(s.cut_gate.is_none() && s.tail.is_none());
        assert!(!s.core.registry.get(departed).unwrap().alive);
        assert!(s.core.registry.is_alive(b.id));
        assert_eq!(s.windows.len(), 1);
        assert_eq!(s.surface_to_window.len(), 1);
        assert_eq!(s.toplevel_to_window.len(), 1);
        assert!(batch[0].prefix.as_ref().unwrap().0.upgrade().is_none());
        assert!(
            s.current_placements()
                .iter()
                .map(|p| (p.0, p.1))
                .eq([(1, b.id)])
        );
        b.pending(s, &[&old_b]);
    };
    check(&s);
    s.finish_removals().unwrap();
    s.flush_content_pointer();
    check(&s);

    b.received(&mut d, &mut s, &[], &[&old_b]);
    let new_b = b.request(&mut d, &mut s, 602);
    assert_ne!(new_b, old_b);
    b.pending(&s, &[&old_b, &new_b]);
    s.complete_frame(batch, Ok(())).unwrap();
    b.received(&mut d, &mut s, &[601], &[&new_b]);
    b.finish(&mut d, &mut s, 602);
}
