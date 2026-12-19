//! 独立会话的命名光标协议。由 Smithay 持有指针和设备，合成器只保存绘制所需的图案。

use super::NestedCompositor;
use smithay::{
    reexports::{
        wayland_protocols::wp::cursor_shape::v1::server::{
            wp_cursor_shape_device_v1::{self as device, WpCursorShapeDeviceV1 as Device},
            wp_cursor_shape_manager_v1::WpCursorShapeManagerV1 as Manager,
        },
        wayland_server::{
            self, Client, DataInit, Dispatch, DisplayHandle, Resource, WEnum, backend::ClientId,
        },
    },
    wayland::cursor_shape::{CursorShapeDeviceUserData, CursorShapeManagerState},
};

use smithay::{
    input::{SeatState, pointer::PointerHandle},
    reexports::wayland_server::protocol::{
        wl_keyboard::WlKeyboard,
        wl_pointer::{self, WlPointer},
        wl_seat::WlSeat,
        wl_touch::WlTouch,
    },
    wayland::seat::{
        KeyboardUserData, PointerUserData, SeatGlobalData, SeatUserData, TouchUserData,
    },
};

// 展开 delegate_seat! 以便只检查独立会话的 SetCursor。其余请求、资源创建和
// 销毁仍交给同一 SeatState。带独立会话支持的嵌套入口也保持原始委托行为。
type Seats = SeatState<NestedCompositor>;
type PointerData = PointerUserData<NestedCompositor>;
wayland_server::delegate_global_dispatch!(NestedCompositor: [WlSeat: SeatGlobalData<NestedCompositor>] => Seats);
wayland_server::delegate_dispatch!(NestedCompositor: [WlSeat: SeatUserData<NestedCompositor>] => Seats);
wayland_server::delegate_dispatch!(NestedCompositor: [WlKeyboard: KeyboardUserData<NestedCompositor>] => Seats);
wayland_server::delegate_dispatch!(NestedCompositor: [WlTouch: TouchUserData<NestedCompositor>] => Seats);

/// 当前独立会话只有一个逻辑 seat。抓取起点同属一个客户端，不能代替最新的
/// 指针进入序号和当前焦点。只在请求入口读取，不在持锁的光标回调里回查指针。
fn current_pointer(
    state: &NestedCompositor,
    client: &Client,
    serial: u32,
) -> Option<PointerHandle<NestedCompositor>> {
    let pointer = state.seat.get_pointer()?;
    if !state.host_focused || pointer.last_enter() != Some(serial.into()) {
        return None;
    }
    let surface = pointer.current_focus()?;
    (surface.is_alive() && surface.client()?.id() == client.id()).then_some(pointer)
}

impl Dispatch<WlPointer, PointerData> for NestedCompositor {
    fn request(
        state: &mut Self,
        client: &Client,
        resource: &WlPointer,
        request: wl_pointer::Request,
        data: &PointerData,
        display: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        if state.desktop.is_some()
            && let wl_pointer::Request::SetCursor { serial, .. } = &request
        {
            let Some(pointer) = current_pointer(state, client, *serial) else {
                return;
            };
            if PointerHandle::<Self>::from_resource(resource).as_ref() != Some(&pointer) {
                return;
            }
        }
        <Seats as Dispatch<WlPointer, PointerData, Self>>::request(
            state, client, resource, request, data, display, init,
        );
    }

    fn destroyed(state: &mut Self, client: ClientId, resource: &WlPointer, data: &PointerData) {
        <Seats as Dispatch<WlPointer, PointerData, Self>>::destroyed(state, client, resource, data);
    }
}

// Smithay 的命名光标分发同时要求手写笔回调。这里只使用默认实现，不注册平板设备。
impl smithay::wayland::tablet_manager::TabletSeatHandler for NestedCompositor {}

// 保留 Smithay 的全局注册、管理对象和设备身份。只在已有设备的请求入口收紧检查。
wayland_server::delegate_global_dispatch!(NestedCompositor: [Manager: ()] => CursorShapeManagerState);
wayland_server::delegate_dispatch!(NestedCompositor: [Manager: ()] => CursorShapeManagerState);
type DeviceData = CursorShapeDeviceUserData<NestedCompositor>;

/// cursor-shape-v1 的 1 至 34 自首版可用。DndAsk 与 AllResize 从第二版起才可请求。
/// 检查设备协商的版本，不以服务器广播的最高版本代替它。
fn accepts(version: u32, shape: &WEnum<device::Shape>) -> bool {
    let WEnum::Value(shape) = shape else {
        return false;
    };
    matches!((version, u32::from(*shape)), (1 | 2, 1..=34) | (2, 35..=36))
}

impl Dispatch<Device, DeviceData> for NestedCompositor {
    fn request(
        state: &mut Self,
        client: &Client,
        resource: &Device,
        request: device::Request,
        data: &DeviceData,
        display: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        if let device::Request::SetShape { serial, shape } = &request {
            if !accepts(resource.version(), shape) {
                resource.post_error(
                    device::Error::InvalidShape,
                    "invalid cursor shape for negotiated version",
                );
                return;
            }
            if state.desktop.is_none() || current_pointer(state, client, *serial).is_none() {
                return;
            }
        }
        // 原分发仍须确认设备关联的弱 seat 与能力。Destroy 不经过形状检查，
        // 也不清除已经设置的图案，生命周期保持原实现。
        <CursorShapeManagerState as Dispatch<Device, DeviceData, Self>>::request(
            state, client, resource, request, data, display, init,
        );
    }

    fn destroyed(state: &mut Self, client: ClientId, resource: &Device, data: &DeviceData) {
        <CursorShapeManagerState as Dispatch<Device, DeviceData, Self>>::destroyed(
            state, client, resource, data,
        );
    }
}

#[test]
fn named_cursor_protocol_checks_shape_and_device_version() {
    use device::Shape;
    // 这是版本决策的边界测试。错误是否由协议对端收到另由真实连接核验。
    for version in [1, 2] {
        for shape in [Shape::Default, Shape::Text, Shape::ZoomOut] {
            assert!(accepts(version, &WEnum::Value(shape)));
        }
        for shape in [Shape::DndAsk, Shape::AllResize] {
            assert_eq!(accepts(version, &WEnum::Value(shape)), version == 2);
        }
        for unknown in [0, 37, u32::MAX] {
            assert!(!accepts(version, &WEnum::Unknown(unknown)));
        }
    }
}
