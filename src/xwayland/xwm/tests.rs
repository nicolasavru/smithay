use std::{
    os::fd::OwnedFd,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use calloop::EventLoop;
use wayland_server::{Client, Display, DisplayHandle, backend::ClientData};
use x11rb::{
    protocol::xproto::{ClientMessageData, ClientMessageEvent, CreateWindowAux, EventMask, WindowClass},
    rust_connection::RustConnection,
};

use super::*;
use crate::{
    input::{Seat, SeatHandler, SeatState, dnd::DndGrabHandler, pointer::CursorImageStatus},
    wayland::{
        buffer::BufferHandler,
        compositor::{CompositorClientState, CompositorHandler, CompositorState},
        pointer_constraints::PointerConstraintsHandler,
        selection::SelectionTarget,
        shm::{ShmHandler, ShmState},
        xwayland_shell::{XWaylandShellHandler, XWaylandShellState},
    },
    xwayland::{XWayland, XWaylandEvent},
};

#[derive(Default)]
struct TestClientData {
    compositor_state: CompositorClientState,
}

impl ClientData for TestClientData {}

struct TestState {
    compositor_state: CompositorState,
    shm_state: ShmState,
    xwayland_shell_state: XWaylandShellState,
    seat_state: SeatState<Self>,
    xwm: Option<X11Wm>,
    new_windows: Vec<X11Surface>,
    fullscreen_requests: Vec<X11Window>,
    disconnected: bool,
}

impl TestState {
    fn new(dh: &DisplayHandle) -> Self {
        let compositor_state = CompositorState::new::<Self>(dh);
        let shm_state = ShmState::new::<Self>(dh, vec![]);
        let xwayland_shell_state = XWaylandShellState::new::<Self>(dh);
        let mut seat_state = SeatState::new();
        let _seat = seat_state.new_wl_seat(dh, "test-seat");
        Self {
            compositor_state,
            shm_state,
            xwayland_shell_state,
            seat_state,
            xwm: None,
            new_windows: Vec::new(),
            fullscreen_requests: Vec::new(),
            disconnected: false,
        }
    }
}

impl CompositorHandler for TestState {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor_state
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        if let Some(data) = client.get_data::<XWaylandClientData>() {
            &data.compositor_state
        } else {
            &client.get_data::<TestClientData>().unwrap().compositor_state
        }
    }

    fn commit(&mut self, _surface: &wayland_server::protocol::wl_surface::WlSurface) {}
}

impl BufferHandler for TestState {
    fn buffer_destroyed(&mut self, _buffer: &wayland_server::protocol::wl_buffer::WlBuffer) {}
}

impl ShmHandler for TestState {
    fn shm_state(&self) -> &ShmState {
        &self.shm_state
    }
}

impl XWaylandShellHandler for TestState {
    fn xwayland_shell_state(&mut self) -> &mut XWaylandShellState {
        &mut self.xwayland_shell_state
    }
}

impl SeatHandler for TestState {
    type KeyboardFocus = X11Surface;
    type PointerFocus = X11Surface;
    type TouchFocus = X11Surface;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seat_state
    }

    fn focus_changed(&mut self, _seat: &Seat<Self>, _focused: Option<&Self::KeyboardFocus>) {}
    fn cursor_image(&mut self, _seat: &Seat<Self>, _image: CursorImageStatus) {}
}

impl PointerConstraintsHandler for TestState {}
impl DndGrabHandler for TestState {}

impl XwmHandler for TestState {
    fn xwm_state(&mut self, _xwm: XwmId) -> &mut X11Wm {
        self.xwm.as_mut().expect("X11Wm not started")
    }

    fn new_window(&mut self, _xwm: XwmId, window: X11Surface) {
        self.new_windows.push(window);
    }

    fn new_override_redirect_window(&mut self, _xwm: XwmId, window: X11Surface) {
        self.new_windows.push(window);
    }

    fn map_window_request(&mut self, _xwm: XwmId, window: X11Surface) {
        let _ = window.set_mapped(true);
    }

    fn mapped_override_redirect_window(&mut self, _xwm: XwmId, _window: X11Surface) {}
    fn unmapped_window(&mut self, _xwm: XwmId, _window: X11Surface) {}
    fn destroyed_window(&mut self, _xwm: XwmId, _window: X11Surface) {}

    fn configure_request(
        &mut self,
        _xwm: XwmId,
        _window: X11Surface,
        _x: Option<i32>,
        _y: Option<i32>,
        _w: Option<u32>,
        _h: Option<u32>,
        _reorder: Option<Reorder>,
    ) {
    }

    fn configure_notify(
        &mut self,
        _xwm: XwmId,
        _window: X11Surface,
        _geometry: Rectangle<i32, Logical>,
        _above: Option<X11Window>,
    ) {
    }

    fn resize_request(&mut self, _xwm: XwmId, _window: X11Surface, _button: u32, _resize_edge: ResizeEdge) {}
    fn move_request(&mut self, _xwm: XwmId, _window: X11Surface, _button: u32) {}

    fn fullscreen_request(&mut self, _xwm: XwmId, window: X11Surface) {
        self.fullscreen_requests.push(window.window_id());
    }

    fn send_selection(&mut self, _xwm: XwmId, _selection: SelectionTarget, _mime_type: String, _fd: OwnedFd) {
    }

    fn disconnected(&mut self, _xwm: XwmId) {
        self.disconnected = true;
    }
}

crate::delegate_dispatch2!(TestState);

struct TestXwmHarness {
    event_loop: EventLoop<'static, TestState>,
    display: Display<TestState>,
    state: TestState,
    client_conn: RustConnection,
    screen_num: usize,
}

impl TestXwmHarness {
    fn try_spawn() -> Option<Self> {
        if Command::new("Xwayland")
            .arg("-version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_err()
        {
            return None;
        }

        let mut event_loop = EventLoop::<TestState>::try_new().expect("create event loop");
        let mut display = Display::<TestState>::new().expect("create wayland display");
        let dh = display.handle();
        let mut state = TestState::new(&dh);

        let (xwayland, xw_client) = XWayland::spawn(
            &dh,
            None,
            std::iter::empty::<(String, String)>(),
            std::iter::empty::<String>(),
            false,
            Stdio::null(),
            Stdio::null(),
            |_| (),
        )
        .expect("spawn Xwayland");

        let display_number = std::rc::Rc::new(std::cell::Cell::new(None::<u32>));
        let display_number_cb = display_number.clone();
        let loop_handle = event_loop.handle();
        let dh_cb = dh.clone();
        event_loop
            .handle()
            .insert_source(xwayland, move |event, _, data| match event {
                XWaylandEvent::Ready {
                    x11_socket,
                    display_number,
                } => {
                    let wm = X11Wm::start_wm(loop_handle.clone(), &dh_cb, x11_socket, xw_client.clone())
                        .expect("start X11Wm");
                    data.xwm = Some(wm);
                    display_number_cb.set(Some(display_number));
                }
                XWaylandEvent::Error => panic!("Xwayland failed to start"),
            })
            .expect("insert XWayland source");

        let deadline = Instant::now() + Duration::from_secs(10);
        while display_number.get().is_none() {
            assert!(Instant::now() < deadline, "timed out waiting for Xwayland Ready");
            display.dispatch_clients(&mut state).expect("dispatch wayland");
            display.flush_clients().expect("flush wayland");
            event_loop
                .dispatch(Some(Duration::from_millis(20)), &mut state)
                .expect("dispatch event loop");
        }

        let display_name = format!(":{}", display_number.get().unwrap());
        let (client_conn, screen_num) =
            RustConnection::connect(Some(&display_name)).expect("connect test X11 client");

        Some(Self {
            event_loop,
            display,
            state,
            client_conn,
            screen_num,
        })
    }

    fn root(&self) -> X11Window {
        self.client_conn.setup().roots[self.screen_num].root
    }

    fn atoms(&self) -> Atoms {
        self.state.xwm.as_ref().unwrap().atoms
    }

    fn dispatch_until(&mut self, timeout: Duration, mut pred: impl FnMut(&TestState) -> bool) {
        let deadline = Instant::now() + timeout;
        while !pred(&self.state) {
            assert!(Instant::now() < deadline, "timed out waiting for XWM state");
            self.display
                .dispatch_clients(&mut self.state)
                .expect("dispatch wayland");
            self.display.flush_clients().expect("flush wayland");
            self.event_loop
                .dispatch(Some(Duration::from_millis(10)), &mut self.state)
                .expect("dispatch event loop");
        }
    }

    fn pump(&mut self, duration: Duration) {
        let deadline = Instant::now() + duration;
        while Instant::now() < deadline {
            self.display
                .dispatch_clients(&mut self.state)
                .expect("dispatch wayland");
            self.display.flush_clients().expect("flush wayland");
            self.event_loop
                .dispatch(Some(Duration::from_millis(10)), &mut self.state)
                .expect("dispatch event loop");
        }
    }

    fn create_test_window(&mut self, parent: X11Window, override_redirect: bool) -> X11Window {
        let win = self.client_conn.generate_id().expect("generate window id");
        let aux = CreateWindowAux::new().override_redirect(u32::from(override_redirect));
        self.client_conn
            .create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                win,
                parent,
                10,
                10,
                100,
                100,
                0,
                WindowClass::INPUT_OUTPUT,
                x11rb::COPY_FROM_PARENT,
                &aux,
            )
            .expect("create window");
        self.client_conn.flush().expect("flush");
        win
    }
}

#[test]
fn malformed_client_messages_do_not_panic_or_dispatch() {
    let Some(mut harness) = TestXwmHarness::try_spawn() else {
        return;
    };

    let root = harness.root();
    let win = harness.create_test_window(root, false);
    harness.dispatch_until(Duration::from_secs(2), |s| {
        s.new_windows.iter().any(|w| w.window_id() == win)
    });

    let atoms = harness.atoms();
    let invalid_atom: u32 = 0x00de_adbe;

    // 1. Unhandled ClientMessage with invalid atom ID as type_.
    let invalid_type_msg = ClientMessageEvent {
        response_type: x11rb::protocol::xproto::CLIENT_MESSAGE_EVENT,
        format: 32,
        sequence: 0,
        window: win,
        type_: invalid_atom,
        data: ClientMessageData::from([1u32, 2, 3, 4, 5]),
    };
    harness
        .client_conn
        .send_event(
            false,
            root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            invalid_type_msg,
        )
        .expect("send invalid type ClientMessage");

    // 2. WM_PROTOCOLS ClientMessage with invalid atom ID in data[0].
    let invalid_proto_msg = ClientMessageEvent::new(32, win, atoms.WM_PROTOCOLS, [invalid_atom, 0, 0, 0, 0]);
    harness
        .client_conn
        .send_event(
            false,
            root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            invalid_proto_msg,
        )
        .expect("send invalid WM_PROTOCOLS ClientMessage");

    // 3. Format-8 _NET_WM_STATE ClientMessage whose raw bytes match a valid format-32 fullscreen request.
    let mut format8_bytes = [0u8; 20];
    format8_bytes[0..4].copy_from_slice(&1u32.to_ne_bytes());
    format8_bytes[4..8].copy_from_slice(&atoms._NET_WM_STATE_FULLSCREEN.to_ne_bytes());
    let format8_msg = ClientMessageEvent {
        response_type: x11rb::protocol::xproto::CLIENT_MESSAGE_EVENT,
        format: 8,
        sequence: 0,
        window: win,
        type_: atoms._NET_WM_STATE,
        data: ClientMessageData::from(format8_bytes),
    };
    harness
        .client_conn
        .send_event(
            false,
            root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            format8_msg,
        )
        .expect("send format-8 _NET_WM_STATE ClientMessage");
    harness.client_conn.flush().expect("flush");

    harness.pump(Duration::from_millis(100));
    assert!(
        !harness.state.disconnected,
        "X11Wm should remain connected after malformed ClientMessages"
    );
    assert!(
        harness.state.fullscreen_requests.is_empty(),
        "format-8 _NET_WM_STATE ClientMessage must be ignored"
    );

    // 4. Verify subsequent valid format-32 _NET_WM_STATE ClientMessage is still handled.
    let valid_msg = ClientMessageEvent::new(
        32,
        win,
        atoms._NET_WM_STATE,
        [1, atoms._NET_WM_STATE_FULLSCREEN, 0, 1, 0],
    );
    harness
        .client_conn
        .send_event(
            false,
            root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            valid_msg,
        )
        .expect("send valid _NET_WM_STATE ClientMessage");
    harness.client_conn.flush().expect("flush");

    harness.dispatch_until(Duration::from_secs(2), |s| {
        s.fullscreen_requests.as_slice() == [win]
    });
}
