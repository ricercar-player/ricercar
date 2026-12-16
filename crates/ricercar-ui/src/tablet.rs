//! Pen input on Wayland. winit has no support for `zwp_tablet_v2` and
//! compositors send a pen's events through it alone: the tablets are read
//! here, on the window's own connection, and the pen is handed to Slint as
//! a pointer. X11 (and XWayland) already emulates a mouse.
//!
//! shortcut: the title bar winit draws when the compositor has none does not
//! answer the pen, until winit supports tablets itself (0.31).

use slint::platform::{PointerEventButton, WindowEvent};
use slint::winit_030::winit::raw_window_handle::{
    HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle,
};
use slint::winit_030::{WinitWindowAccessor, winit};
use slint::{ComponentHandle, LogicalPosition};
use wayland_client::backend::{Backend, ObjectId, WaylandError};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_registry, wl_seat};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop, event_created_child,
};
use wayland_protocols::wp::cursor_shape::v1::client::{
    wp_cursor_shape_device_v1::{Shape, WpCursorShapeDeviceV1},
    wp_cursor_shape_manager_v1::WpCursorShapeManagerV1,
};
use wayland_protocols::wp::tablet::zv2::client::{
    zwp_tablet_manager_v2::ZwpTabletManagerV2,
    zwp_tablet_pad_group_v2::{self, ZwpTabletPadGroupV2},
    zwp_tablet_pad_ring_v2::ZwpTabletPadRingV2,
    zwp_tablet_pad_strip_v2::ZwpTabletPadStripV2,
    zwp_tablet_pad_v2::{self, ZwpTabletPadV2},
    zwp_tablet_seat_v2::{self, ZwpTabletSeatV2},
    zwp_tablet_tool_v2::{self, ButtonState, ZwpTabletToolV2},
    zwp_tablet_v2::{self, ZwpTabletV2},
};

use crate::MainWindow;

/// Read the tablets for as long as the app runs. Does nothing on X11, or
/// when the compositor knows no tablets.
pub fn start(window: &MainWindow) {
    let window = window.as_weak();
    let task = async move {
        let Some(win) = window.upgrade() else { return };
        let Ok(handle) = win.window().winit_window().await else {
            return;
        };
        drop(win);
        let Some(conn) = connection(&handle) else {
            return;
        };
        drop(handle);
        // Never dropped: its queue must not outlive the display, which winit
        // closes at exit.
        let Some(reader) = Reader::new(conn) else {
            return;
        };
        let mut reader = std::mem::ManuallyDrop::new(reader);
        if let Err(e) = reader.run(&window).await {
            tracing::warn!("tablet input stopped: {e}");
        }
    };
    if let Err(e) = slint::spawn_local(task) {
        tracing::warn!("no tablet input: {e}");
    }
}

fn connection(window: &winit::window::Window) -> Option<Connection> {
    let RawDisplayHandle::Wayland(h) = window.display_handle().ok()?.as_raw() else {
        return None;
    };
    // SAFETY: winit's display lives until its event loop is dropped, at exit;
    // everything here runs on that loop.
    let backend = unsafe { Backend::from_foreign_display(h.display.as_ptr().cast()) };
    Some(Connection::from_backend(backend))
}

/// Whether `surface` is the window's content (not its drawn title bar). Read
/// each time: the window gets a new surface when it comes back from the tray.
fn is_content(window: &MainWindow, surface: &ObjectId) -> bool {
    window
        .window()
        .with_winit_window(|w| match w.window_handle().map(|h| h.as_raw()) {
            Ok(RawWindowHandle::Wayland(h)) => h.surface.as_ptr().cast() == surface.as_ptr(),
            _ => false,
        })
        .unwrap_or(false)
}

struct Reader {
    conn: Connection,
    queue: EventQueue<Tablets>,
    tablets: Tablets,
}

impl Reader {
    fn new(conn: Connection) -> Option<Self> {
        let (globals, queue) = registry_queue_init::<Tablets>(&conn).ok()?;
        let qh = queue.handle();
        let manager: ZwpTabletManagerV2 = globals.bind(&qh, 1..=1, ()).ok()?;
        let seat: wl_seat::WlSeat = globals.bind(&qh, 1..=1, ()).ok()?;
        manager.get_tablet_seat(&seat, &qh, ());
        let tablets = Tablets {
            shapes: globals.bind(&qh, 1..=1, ()).ok(),
            ..Default::default()
        };
        Some(Self {
            conn,
            queue,
            tablets,
        })
    }

    async fn run(
        &mut self,
        window: &slint::Weak<MainWindow>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let fd = self.conn.backend().poll_fd().try_clone_to_owned()?;
        let fd = async_io::Async::new_nonblocking(fd)?;
        loop {
            self.read()?;
            for (surface, event) in self.tablets.ready.drain(..) {
                if let Some(w) = window.upgrade()
                    && is_content(&w, &surface)
                {
                    w.window().dispatch_event(event);
                }
            }
            fd.readable().await?;
        }
    }

    /// Take what the compositor sent, whether winit read it from the socket
    /// or it is still there. Never blocks.
    fn read(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        match self.conn.prepare_read() {
            Some(guard) => match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e.into()),
            },
            None => {
                self.conn.backend().dispatch_inner_queue()?;
            }
        }
        self.queue.dispatch_pending(&mut self.tablets)?;
        match self.conn.flush() {
            Err(WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(()),
            r => Ok(r?),
        }
    }
}

#[derive(Default)]
struct Tablets {
    shapes: Option<WpCursorShapeManagerV1>,
    /// Pens over one of our surfaces.
    pens: std::collections::HashMap<ObjectId, Pen>,
    ready: Vec<(ObjectId, WindowEvent)>,
}

struct Pen {
    surface: ObjectId,
    position: LogicalPosition,
    /// What happened since the last frame.
    moved: bool,
    buttons: Vec<(PointerEventButton, bool)>,
    left: bool,
}

impl Pen {
    /// The frame's events: the pen moves, then its buttons change there.
    fn frame(&mut self) -> Vec<WindowEvent> {
        let position = self.position;
        let mut out = Vec::new();
        if std::mem::take(&mut self.moved) {
            out.push(WindowEvent::PointerMoved { position });
        }
        for (button, pressed) in self.buttons.drain(..) {
            out.push(if pressed {
                WindowEvent::PointerPressed { position, button }
            } else {
                WindowEvent::PointerReleased { position, button }
            });
        }
        if self.left {
            out.push(WindowEvent::PointerExited);
        }
        out
    }
}

impl Dispatch<ZwpTabletToolV2, ()> for Tablets {
    fn event(
        st: &mut Self,
        tool: &ZwpTabletToolV2,
        event: zwp_tablet_tool_v2::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        use zwp_tablet_tool_v2::Event;
        let id = tool.id();
        if let Event::ProximityIn {
            serial, surface, ..
        } = event
        {
            // The compositor leaves a pen's cursor to the app.
            if let Some(shapes) = &st.shapes {
                let device = shapes.get_tablet_tool_v2(tool, qh, ());
                device.set_shape(serial, Shape::Default);
                device.destroy();
            }
            let pen = Pen {
                surface: surface.id(),
                position: LogicalPosition::default(),
                moved: false,
                buttons: Vec::new(),
                left: false,
            };
            st.pens.insert(id, pen);
            return;
        }
        if let Event::Removed = event {
            st.pens.remove(&id);
            tool.destroy();
            return;
        }
        let Some(pen) = st.pens.get_mut(&id) else {
            return;
        };
        match event {
            Event::Motion { x, y } => {
                pen.position = LogicalPosition::new(x as f32, y as f32);
                pen.moved = true;
            }
            Event::Down { .. } => pen.buttons.push((PointerEventButton::Left, true)),
            Event::Up => pen.buttons.push((PointerEventButton::Left, false)),
            // The buttons on the pen's side open the menus.
            Event::Button { state, .. } => {
                let pressed = state == WEnum::Value(ButtonState::Pressed);
                pen.buttons.push((PointerEventButton::Right, pressed));
            }
            Event::ProximityOut => pen.left = true,
            Event::Frame { .. } => {
                let surface = pen.surface.clone();
                let events = pen.frame();
                if pen.left {
                    st.pens.remove(&id);
                }
                st.ready
                    .extend(events.into_iter().map(|e| (surface.clone(), e)));
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwpTabletSeatV2, ()> for Tablets {
    fn event(
        _: &mut Self,
        _: &ZwpTabletSeatV2,
        _: zwp_tablet_seat_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
    event_created_child!(Tablets, ZwpTabletSeatV2, [
        zwp_tablet_seat_v2::EVT_TABLET_ADDED_OPCODE => (ZwpTabletV2, ()),
        zwp_tablet_seat_v2::EVT_TOOL_ADDED_OPCODE => (ZwpTabletToolV2, ()),
        zwp_tablet_seat_v2::EVT_PAD_ADDED_OPCODE => (ZwpTabletPadV2, ()),
    ]);
}

impl Dispatch<ZwpTabletV2, ()> for Tablets {
    fn event(
        _: &mut Self,
        tablet: &ZwpTabletV2,
        event: zwp_tablet_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_tablet_v2::Event::Removed = event {
            tablet.destroy();
        }
    }
}

// The pad's own buttons and rings are not used, but come with every tablet.
impl Dispatch<ZwpTabletPadV2, ()> for Tablets {
    fn event(
        _: &mut Self,
        pad: &ZwpTabletPadV2,
        event: zwp_tablet_pad_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_tablet_pad_v2::Event::Removed = event {
            pad.destroy();
        }
    }
    event_created_child!(Tablets, ZwpTabletPadV2, [
        zwp_tablet_pad_v2::EVT_GROUP_OPCODE => (ZwpTabletPadGroupV2, ()),
    ]);
}

impl Dispatch<ZwpTabletPadGroupV2, ()> for Tablets {
    fn event(
        _: &mut Self,
        _: &ZwpTabletPadGroupV2,
        _: zwp_tablet_pad_group_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
    event_created_child!(Tablets, ZwpTabletPadGroupV2, [
        zwp_tablet_pad_group_v2::EVT_RING_OPCODE => (ZwpTabletPadRingV2, ()),
        zwp_tablet_pad_group_v2::EVT_STRIP_OPCODE => (ZwpTabletPadStripV2, ()),
    ]);
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Tablets {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(Tablets: ignore ZwpTabletPadRingV2);
delegate_noop!(Tablets: ignore ZwpTabletPadStripV2);
delegate_noop!(Tablets: ignore wl_seat::WlSeat);
delegate_noop!(Tablets: ZwpTabletManagerV2);
delegate_noop!(Tablets: WpCursorShapeManagerV1);
delegate_noop!(Tablets: WpCursorShapeDeviceV1);

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use wayland_protocols::wp::tablet::zv2::server as srv;
    use wayland_server::protocol::{wl_compositor, wl_seat, wl_surface};
    use wayland_server::{DataInit, Display, DisplayHandle, GlobalDispatch, New, Resource};

    use super::*;

    /// A compositor with one seat and, once asked for its tablets, one pen.
    #[derive(Default)]
    struct Compositor {
        tool: Option<srv::zwp_tablet_tool_v2::ZwpTabletToolV2>,
        tablet: Option<srv::zwp_tablet_v2::ZwpTabletV2>,
        surface: Option<wl_surface::WlSurface>,
    }

    macro_rules! global {
        ($($i:ty),*) => {$(
            impl GlobalDispatch<$i, ()> for Compositor {
                fn bind(_: &mut Self, _: &DisplayHandle, _: &wayland_server::Client, r: New<$i>, _: &(), init: &mut DataInit<'_, Self>) {
                    init.init(r, ());
                }
            }
        )*};
    }
    global!(
        wl_seat::WlSeat,
        wl_compositor::WlCompositor,
        srv::zwp_tablet_manager_v2::ZwpTabletManagerV2
    );
    macro_rules! ignore_requests {
        ($($i:ty),*) => {$(
            impl wayland_server::Dispatch<$i, ()> for Compositor {
                fn request(_: &mut Self, _: &wayland_server::Client, _: &$i, _: <$i as Resource>::Request, _: &(), _: &DisplayHandle, _: &mut DataInit<'_, Self>) {}
            }
        )*};
    }
    ignore_requests!(
        wl_seat::WlSeat,
        wl_surface::WlSurface,
        srv::zwp_tablet_seat_v2::ZwpTabletSeatV2,
        srv::zwp_tablet_tool_v2::ZwpTabletToolV2,
        srv::zwp_tablet_v2::ZwpTabletV2,
        srv::zwp_tablet_pad_v2::ZwpTabletPadV2,
        srv::zwp_tablet_pad_group_v2::ZwpTabletPadGroupV2,
        srv::zwp_tablet_pad_ring_v2::ZwpTabletPadRingV2
    );

    impl wayland_server::Dispatch<wl_compositor::WlCompositor, ()> for Compositor {
        fn request(
            st: &mut Self,
            _: &wayland_server::Client,
            _: &wl_compositor::WlCompositor,
            request: wl_compositor::Request,
            _: &(),
            _: &DisplayHandle,
            init: &mut DataInit<'_, Self>,
        ) {
            if let wl_compositor::Request::CreateSurface { id } = request {
                st.surface = Some(init.init(id, ()));
            }
        }
    }

    impl wayland_server::Dispatch<srv::zwp_tablet_manager_v2::ZwpTabletManagerV2, ()> for Compositor {
        fn request(
            st: &mut Self,
            client: &wayland_server::Client,
            _: &srv::zwp_tablet_manager_v2::ZwpTabletManagerV2,
            request: srv::zwp_tablet_manager_v2::Request,
            _: &(),
            dh: &DisplayHandle,
            init: &mut DataInit<'_, Self>,
        ) {
            let srv::zwp_tablet_manager_v2::Request::GetTabletSeat { tablet_seat, .. } = request
            else {
                return;
            };
            let seat = init.init(tablet_seat, ());
            macro_rules! new {
                ($i:ty) => {
                    client.create_resource::<$i, (), Self>(dh, 1, ()).unwrap()
                };
            }
            let tablet = new!(srv::zwp_tablet_v2::ZwpTabletV2);
            seat.tablet_added(&tablet);
            tablet.done();
            let tool = new!(srv::zwp_tablet_tool_v2::ZwpTabletToolV2);
            seat.tool_added(&tool);
            tool.done();
            // Every tablet comes with a pad, whose objects must be accepted.
            let pad = new!(srv::zwp_tablet_pad_v2::ZwpTabletPadV2);
            seat.pad_added(&pad);
            let group = new!(srv::zwp_tablet_pad_group_v2::ZwpTabletPadGroupV2);
            pad.group(&group);
            group.ring(&new!(srv::zwp_tablet_pad_ring_v2::ZwpTabletPadRingV2));
            (st.tool, st.tablet) = (Some(tool), Some(tablet));
        }
    }

    delegate_noop!(Tablets: wayland_client::protocol::wl_compositor::WlCompositor);
    delegate_noop!(Tablets: ignore wayland_client::protocol::wl_surface::WlSurface);

    #[test]
    fn a_pen_is_a_pointer() {
        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut display = Display::<Compositor>::new().unwrap();
        let mut dh = display.handle();
        dh.create_global::<Compositor, wl_seat::WlSeat, ()>(1, ());
        dh.create_global::<Compositor, wl_compositor::WlCompositor, ()>(1, ());
        dh.create_global::<Compositor, srv::zwp_tablet_manager_v2::ZwpTabletManagerV2, ()>(1, ());
        dh.insert_client(a, Arc::new(())).unwrap();
        let st = Arc::new(Mutex::new(Compositor::default()));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let server = std::thread::spawn({
            let (st, stop) = (st.clone(), stop.clone());
            move || {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    display.dispatch_clients(&mut st.lock().unwrap()).unwrap();
                    display.flush_clients().unwrap();
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            }
        });

        let mut r = Reader::new(Connection::from_socket(b).unwrap()).expect("tablets");
        let (globals, _) = registry_queue_init::<Tablets>(&r.conn).unwrap();
        let compositor: wayland_client::protocol::wl_compositor::WlCompositor =
            globals.bind(&r.queue.handle(), 1..=1, ()).unwrap();
        let surface = compositor.create_surface(&r.queue.handle(), ());
        r.queue.roundtrip(&mut r.tablets).unwrap();

        {
            let st = st.lock().unwrap();
            let (tool, tablet) = (st.tool.as_ref().unwrap(), st.tablet.as_ref().unwrap());
            assert!(tool.is_alive());
            tool.proximity_in(1, tablet, st.surface.as_ref().unwrap());
            tool.motion(40.5, 20.0);
            tool.frame(1);
            tool.down(2);
            tool.frame(2);
            tool.up();
            tool.frame(3);
            tool.button(3, 0x14b, srv::zwp_tablet_tool_v2::ButtonState::Pressed);
            tool.button(4, 0x14b, srv::zwp_tablet_tool_v2::ButtonState::Released);
            tool.proximity_out();
            tool.frame(4);
            // Out of the window: nothing more.
            tool.motion(1.0, 1.0);
            tool.frame(5);
        }
        r.queue.roundtrip(&mut r.tablets).unwrap();
        r.read().unwrap();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        server.join().unwrap();

        let position = LogicalPosition::new(40.5, 20.0);
        let (left, right) = (PointerEventButton::Left, PointerEventButton::Right);
        assert!(r.tablets.ready.iter().all(|(s, _)| *s == surface.id()));
        let events: Vec<_> = r.tablets.ready.into_iter().map(|(_, e)| e).collect();
        assert_eq!(
            events,
            [
                WindowEvent::PointerMoved { position },
                WindowEvent::PointerPressed {
                    position,
                    button: left
                },
                WindowEvent::PointerReleased {
                    position,
                    button: left
                },
                WindowEvent::PointerPressed {
                    position,
                    button: right
                },
                WindowEvent::PointerReleased {
                    position,
                    button: right
                },
                WindowEvent::PointerExited,
            ]
        );
        assert!(r.tablets.pens.is_empty());
    }
}
