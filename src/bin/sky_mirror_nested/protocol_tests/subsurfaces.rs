//! 真实 Wayland 连接、SHM 和软件 GLES。只替代显示后端的提交完成通知，
//! 不把离屏读回或直接调用 presented 当作真实 KMS 翻页。
use super::*;
use crate::direct::Offscreen;
use smithay::reexports::rustix::fs::{MemfdFlags, memfd_create};
use std::sync::OnceLock;
use wayland_client::protocol::{wl_subcompositor::WlSubcompositor, wl_subsurface::WlSubsurface};

wayland_client::delegate_noop!(ClientEvents: ignore WlSubcompositor);
wayland_client::delegate_noop!(ClientEvents: ignore WlSubsurface);

/// 独立注册表只给这组测试绑定子表面协议，不改变其他测试的连接和请求序列。
#[derive(Clone, Default)]
struct Subcompositor(Arc<OnceLock<WlSubcompositor>>);

impl Dispatch<wl_registry::WlRegistry, Subcompositor> for ClientEvents {
    fn event(
        _: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        bind: &Subcompositor,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name, interface, ..
        } = event
            && interface == "wl_subcompositor"
        {
            bind.0.set(registry.bind(name, 1, qh, ())).unwrap();
        }
    }
}

fn green(client: &TestClient, surface: &wl_surface::WlSurface) -> wl_buffer::WlBuffer {
    let fd = memfd_create(c"sky-child-green", MemfdFlags::CLOEXEC).unwrap();
    let mut file = std::fs::File::from(fd);
    let bytes = [0, 255, 0, 255].repeat(128 * 80);
    file.write_all(&bytes).unwrap();
    let qh = client.queue.handle();
    let pool =
        client
            .events
            .shm
            .as_ref()
            .unwrap()
            .create_pool(file.as_fd(), bytes.len() as i32, &qh, ());
    let buffer = pool.create_buffer(0, 128, 80, 128 * 4, wl_shm::Format::Xrgb8888, &qh, ());
    pool.destroy();
    surface.attach(Some(&buffer), 0, 0);
    surface.damage_buffer(0, 0, 128, 80);
    surface.commit();
    buffer
}

/// 根有窗口几何偏移，内容在独立提交的子表面。旧实现只画黑色根，也漏掉子回调。
#[test]
fn desync_content_draws_and_callbacks_belong_to_the_submitted_frame()
-> Result<(), Box<dyn std::error::Error>> {
    Offscreen::test_with_software_egl(|| {
        let (mut display, mut state) = server();
        state.config.animation.enabled = false;
        let size = (800, 600).into();
        let mut output = Offscreen::new(size)?;
        let mut client = TestClient::connect(&mut display, &mut state);
        let qh = client.queue.handle();
        let bind = Subcompositor::default();
        let _registry = client.conn.display().get_registry(&qh, bind.clone());
        client.events.seat.as_ref().unwrap().get_keyboard(&qh, ());
        let (root, xdg) = client.xdg_surface();
        let _top = xdg.get_toplevel(&qh, ());
        root.commit();
        client.pump(&mut display, &mut state);
        let child = client
            .events
            .compositor
            .as_ref()
            .unwrap()
            .create_surface(&qh, ());
        let role = bind.0.get().unwrap().get_subsurface(&child, &root, &qh, ());
        role.set_desync();
        role.set_position(66, 63);
        // 和浏览器内容层相同，空输入区域不能夺走根表面的指针及键盘。
        let empty = client
            .events
            .compositor
            .as_ref()
            .unwrap()
            .create_region(&qh, ());
        child.set_input_region(Some(&empty));
        empty.destroy();
        child.frame(&qh, 728);
        let first = green(&client, &child);
        xdg.set_window_geometry(26, 23, 784, 584);
        let root_buffer = client.attach_shm(&root, 836, 630);
        client.pump(&mut display, &mut state);
        assert!(client.events.frames.is_empty());
        let frame = output.draw(|r, t| state.paint_scene(r, t, size))?;
        let [(_, id, rect)] = state.current_placements()[..] else {
            panic!("子表面不得自行占用格位");
        };
        let pixel = |x: usize, y: usize| {
            let row = if frame.flip_y { 599 - y } else { y };
            let i = row * frame.stride + x * 4;
            [frame.pixels[i], frame.pixels[i + 1], frame.pixels[i + 2]]
        };
        let x = rect.x as usize;
        let y = rect.y as usize;
        assert_eq!(
            pixel(x + 44, y + 44),
            [0, 255, 0],
            "内容子表面没有按客户区偏移合成"
        );
        assert_eq!(pixel(x + 35, y + 44), [0; 3], "内容越过左边界");
        assert_eq!(pixel(x + 44, y + 125), [0; 3], "内容越过下边界");
        let focus = state.seat.get_keyboard().unwrap().current_focus().unwrap();
        assert_eq!(state.surface_to_window.get(&focus.id()), Some(&id));
        let point = ((x + 44) as f64, (y + 44) as f64).into();
        assert_eq!(state.surface_under(point).unwrap().0, focus);

        // 模拟接受第一帧后再提交第二个请求。能读到像素不代表任何一帧已经完成。
        let mut batch = FrameBatch::default();
        state.collect_frame_callbacks(&mut batch);
        state.needs_redraw = false;
        child.frame(&qh, 729);
        child.commit();
        client.pump(&mut display, &mut state);
        assert!(state.needs_redraw, "独立提交不得依赖根窗口下一次重绘");
        assert_eq!(client.events.released, [root_buffer.clone()]);
        assert!(client.events.frames.is_empty());
        batch.presented(state.start_time.elapsed());
        client.pump(&mut display, &mut state);
        assert_eq!(client.events.frames, [728], "迟到的子回调串入旧帧");
        output.draw(|r, t| state.paint_scene(r, t, size))?;
        state.collect_frame_callbacks(&mut batch);
        batch.presented(state.start_time.elapsed());
        client.pump(&mut display, &mut state);
        assert_eq!(client.events.frames, [728, 729]);

        // 替换和卸载分别只释放一次。原根纹理、键盘与格位始终归同一窗口。
        let replacement = green(&client, &child);
        client.pump(&mut display, &mut state);
        assert_eq!(client.events.released, [root_buffer.clone(), first.clone()]);
        child.attach(None, 0, 0);
        child.commit();
        client.pump(&mut display, &mut state);
        assert_eq!(client.events.released, [root_buffer, first, replacement]);
        let next = output.draw(|r, t| state.paint_scene(r, t, size))?;
        let row = if next.flip_y { 599 - y - 44 } else { y + 44 };
        let i = row * next.stride + (x + 44) * 4;
        assert_eq!(&next.pixels[i..i + 3], &[0; 3]);
        assert_eq!(
            state.seat.get_keyboard().unwrap().current_focus(),
            Some(focus)
        );
        assert_eq!(state.windows.len(), 1);
        role.destroy();
        child.destroy();
        client.pump(&mut display, &mut state);
        assert_eq!(client.events.released.len(), 3);
        Ok(())
    })
}

wayland_client::delegate_noop!(ClientEvents: ignore wayland_client::protocol::wl_region::WlRegion);

/// 默认同步的子层必须等父提交。把 2 倍密度的子图画到放大一倍的根上，
/// 检查相对层次、卡片边界及不带新根缓冲的移动和角色销毁。
#[test]
fn sync_content_obeys_parent_order_and_clipping() -> Result<(), Box<dyn std::error::Error>> {
    Offscreen::test_with_software_egl(|| {
        let (mut display, mut state) = server();
        state.config.animation.enabled = false;
        let mut client = TestClient::connect(&mut display, &mut state);
        let qh = client.queue.handle();
        let bind = Subcompositor::default();
        let _registry = client.conn.display().get_registry(&qh, bind.clone());
        let (root, xdg) = client.xdg_surface();
        let _top = xdg.get_toplevel(&qh, ());
        root.commit();
        client.pump(&mut display, &mut state);
        let initial = client.attach_shm(&root, 392, 292);
        client.pump(&mut display, &mut state);
        let size = (800, 600).into();
        let mut output = Offscreen::new(size)?;
        output.draw(|r, t| state.paint_scene(r, t, size))?;
        client.pump(&mut display, &mut state);
        let rect = state.current_placements()[0].2;
        assert_eq!((rect.width, rect.height), (784, 584));
        assert_eq!(client.events.released, [initial]);
        client.events.released.clear();
        let child = client
            .events
            .compositor
            .as_ref()
            .unwrap()
            .create_surface(&qh, ());
        let role = bind.0.get().unwrap().get_subsurface(&child, &root, &qh, ());
        role.set_position(80, 72);
        child.set_buffer_scale(2);
        child.frame(&qh, 731);
        let image = green(&client, &child);
        client.pump(&mut display, &mut state);
        let mut sample = |state: &mut NestedCompositor,
                          x: usize,
                          y: usize|
         -> Result<[u8; 3], Box<dyn std::error::Error>> {
            let frame = output.draw(|r, t| state.paint_scene(r, t, size))?;
            let y = y + rect.y as usize;
            let row = if frame.flip_y { 599 - y } else { y };
            let i = row * frame.stride + (x + rect.x as usize) * 4;
            Ok(frame.pixels[i..i + 3].try_into().unwrap())
        };
        let mut batch = FrameBatch::default();
        assert_eq!(sample(&mut state, 170, 155)?, [0; 3]);
        state.collect_frame_callbacks(&mut batch);
        assert!(batch.0.is_empty() && batch.1.is_empty(), "同步提交提前生效");
        root.commit();
        client.pump(&mut display, &mut state);
        assert_eq!(sample(&mut state, 170, 155)?, [0, 255, 0]);
        assert_eq!(
            sample(&mut state, 295, 155)?,
            [0; 3],
            "子图 buffer_scale 丢失"
        );
        state.collect_frame_callbacks(&mut batch);
        assert!(client.events.frames.is_empty());
        batch.presented(state.start_time.elapsed());
        client.pump(&mut display, &mut state);
        assert_eq!(client.events.frames, [731]);

        // 在根背后时不能覆盖根。裁到卡片外的请求则必须保留到真实绘制。
        role.place_below(&root);
        root.commit();
        client.pump(&mut display, &mut state);
        assert_eq!(sample(&mut state, 170, 155)?, [0; 3]);
        role.place_above(&root);
        role.set_position(-100, 16);
        child.frame(&qh, 732);
        child.commit();
        root.commit();
        client.pump(&mut display, &mut state);
        assert_eq!(sample(&mut state, 16, 48)?, [0; 3]);
        state.collect_frame_callbacks(&mut batch);
        assert!(
            batch.0.is_empty() && batch.1.is_empty(),
            "裁空的子层提前完成"
        );
        role.set_position(-32, 16);
        child.commit();
        root.commit();
        client.pump(&mut display, &mut state);
        assert_eq!(sample(&mut state, 16, 48)?, [0, 255, 0]);
        assert_eq!(sample(&mut state, 70, 48)?, [0; 3]);
        state.collect_frame_callbacks(&mut batch);
        batch.presented(state.start_time.elapsed());
        client.pump(&mut display, &mut state);
        assert_eq!(client.events.frames, [731, 732]);

        // 等待首幅绘制时发生输出变化，绑定新目标后会对同一批次再绘一次。
        // 第一幅未提交，第二幅已裁空，此时即便合成器收到完成通知也不应回调。
        child.frame(&qh, 733);
        child.commit();
        root.commit();
        client.pump(&mut display, &mut state);
        assert_eq!(sample(&mut state, 16, 48)?, [0, 255, 0]);
        state.collect_frame_callbacks(&mut batch);
        assert!(batch.0.is_empty() && !batch.1.is_empty());
        role.set_position(-100, 16);
        child.frame(&qh, 734);
        child.commit();
        root.commit();
        client.pump(&mut display, &mut state);
        assert_eq!(sample(&mut state, 16, 48)?, [0; 3]);
        state.collect_frame_callbacks(&mut batch);
        batch.presented(state.start_time.elapsed());
        client.pump(&mut display, &mut state);
        assert_eq!(
            client.events.frames,
            [731, 732],
            "未提交的旧子图被重绑后的空画面确认"
        );
        role.set_position(-32, 16);
        child.commit();
        root.commit();
        client.pump(&mut display, &mut state);
        assert_eq!(sample(&mut state, 16, 48)?, [0, 255, 0]);
        state.collect_frame_callbacks(&mut batch);
        batch.presented(state.start_time.elapsed());
        client.pump(&mut display, &mut state);
        assert_eq!(
            client.events.frames,
            [731, 732, 733, 734],
            "恢复后回调必须按原顺序交付"
        );

        // 仅解除角色，没有任何像素提交刺激重绘。保留 wl_surface 后再单独销毁它。
        state.needs_redraw = false;
        role.destroy();
        client.pump(&mut display, &mut state);
        let mut clock = SceneClock::new();
        assert!(clock.prepare(&mut state, true)?, "角色销毁后未请求清除残图");
        assert_eq!(sample(&mut state, 16, 48)?, [0; 3]);
        child.destroy();
        client.pump(&mut display, &mut state);
        assert_eq!(client.events.released, [image]);
        assert_eq!(state.windows.len(), 1);
        Ok(())
    })
}

/// 根与子层都参加本次构图时，不能按只有根表面的首图提前放弃下一次读回。
/// 客户端在完成事件之前断连，不应再触发协议发送，也不能遗留子层回调。
#[test]
fn mixed_first_frame_is_not_root_only_and_disconnect_retires_both_groups()
-> Result<(), Box<dyn std::error::Error>> {
    Offscreen::test_with_software_egl(|| {
        let (mut display, mut state) = server();
        state.config.animation.enabled = false;
        let mut client = TestClient::connect(&mut display, &mut state);
        let qh = client.queue.handle();
        let bind = Subcompositor::default();
        let _registry = client.conn.display().get_registry(&qh, bind.clone());
        let (root, xdg) = client.xdg_surface();
        let _top = xdg.get_toplevel(&qh, ());
        root.commit();
        client.pump(&mut display, &mut state);
        let child = client
            .events
            .compositor
            .as_ref()
            .unwrap()
            .create_surface(&qh, ());
        let _role = bind.0.get().unwrap().get_subsurface(&child, &root, &qh, ());
        child.frame(&qh, 735);
        let _content = green(&client, &child);
        root.frame(&qh, 736);
        client.attach_shm(&root, 784, 584);
        client.pump(&mut display, &mut state);
        let size = (800, 600).into();
        let mut output = Offscreen::new(size)?;
        output.draw(|r, t| state.paint_scene(r, t, size))?;
        let mut batch = FrameBatch::default();
        state.collect_frame_callbacks(&mut batch);
        let mut flight = state.core.compositor.focus.window;
        assert!(flight.is_some());
        assert_eq!(batch.0.len(), 1);
        assert_eq!(batch.0[0].0, flight);
        assert!(!batch.1.is_empty());
        assert!(session::FrameInput::first_presented(&mut flight, &batch).is_none());
        assert!(flight.is_none());
        client.pump(&mut display, &mut state);
        assert!(client.events.frames.is_empty());
        UnixStream::from(client.conn.as_fd().try_clone_to_owned()?)
            .shutdown(std::net::Shutdown::Both)?;
        display.dispatch_clients(&mut state)?;
        assert!(!batch.0[0].1.is_alive());
        batch.presented(state.start_time.elapsed());
        assert!(batch.0.is_empty() && batch.1.is_empty());
        state.prune_disconnected_windows();
        assert!(state.windows.is_empty());
        Ok(())
    })
}
