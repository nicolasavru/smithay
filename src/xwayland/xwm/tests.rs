use std::{
    any::Any,
    io::{Read as _, Write as _},
    os::fd::OwnedFd,
    process::{Command, Stdio},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU32, Ordering as AtomicOrdering},
    },
    time::{Duration, Instant},
};

use calloop::EventLoop;
use smallvec::smallvec;
use wayland_server::{Client, Display, DisplayHandle, backend::ClientData};
use x11rb::{
    protocol::{
        Event as X11Event,
        xproto::{
            AtomEnum, ChangeWindowAttributesAux, ClientMessageData, ClientMessageEvent, CreateWindowAux,
            EventMask, PropMode, Property, SELECTION_NOTIFY_EVENT, SelectionNotifyEvent, WindowClass,
        },
    },
    rust_connection::RustConnection,
};

use super::*;
use crate::{
    input::{
        Seat, SeatHandler, SeatState,
        dnd::{DndAction, DndFocus, DndGrabHandler, OfferData, Source, SourceMetadata},
        pointer::CursorImageStatus,
    },
    utils::{IsAlive, Serial},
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
    seat: Seat<Self>,
    xwm: Option<X11Wm>,
    new_windows: Vec<X11Surface>,
    mapped_windows: Vec<X11Window>,
    unmapped_windows: Vec<X11Window>,
    destroyed_windows: Vec<X11Window>,
    fullscreen_requests: Vec<X11Window>,
    maximize_requests: Vec<X11Window>,
    unmaximize_requests: Vec<X11Window>,
    modal_requests: Vec<X11Window>,
    above_requests: Vec<X11Window>,
    new_selections: Vec<(SelectionTarget, Vec<String>)>,
    cleared_selections: Vec<SelectionTarget>,
    outgoing_payload: Option<Arc<Vec<u8>>>,
    outgoing_writer: Option<std::thread::JoinHandle<()>>,
    disconnected: bool,
}

impl TestState {
    fn new(dh: &DisplayHandle) -> Self {
        let compositor_state = CompositorState::new::<Self>(dh);
        let shm_state = ShmState::new::<Self>(dh, vec![]);
        let xwayland_shell_state = XWaylandShellState::new::<Self>(dh);
        let mut seat_state = SeatState::new();
        let seat = seat_state.new_wl_seat(dh, "test-seat");
        Self {
            compositor_state,
            shm_state,
            xwayland_shell_state,
            seat_state,
            seat,
            xwm: None,
            new_windows: Vec::new(),
            mapped_windows: Vec::new(),
            unmapped_windows: Vec::new(),
            destroyed_windows: Vec::new(),
            fullscreen_requests: Vec::new(),
            maximize_requests: Vec::new(),
            unmaximize_requests: Vec::new(),
            modal_requests: Vec::new(),
            above_requests: Vec::new(),
            new_selections: Vec::new(),
            cleared_selections: Vec::new(),
            outgoing_payload: None,
            outgoing_writer: None,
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

    fn map_window_notify(&mut self, _xwm: XwmId, window: X11Surface) {
        self.mapped_windows.push(window.window_id());
    }

    fn mapped_override_redirect_window(&mut self, _xwm: XwmId, _window: X11Surface) {}
    fn unmapped_window(&mut self, _xwm: XwmId, window: X11Surface) {
        self.unmapped_windows.push(window.window_id());
    }
    fn destroyed_window(&mut self, _xwm: XwmId, window: X11Surface) {
        self.destroyed_windows.push(window.window_id());
    }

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

    fn maximize_request(&mut self, _xwm: XwmId, window: X11Surface) {
        self.maximize_requests.push(window.window_id());
        let _ = window.set_maximized(true);
    }

    fn unmaximize_request(&mut self, _xwm: XwmId, window: X11Surface) {
        self.unmaximize_requests.push(window.window_id());
        let _ = window.set_maximized(false);
    }

    fn modal_request(&mut self, _xwm: XwmId, window: X11Surface) {
        self.modal_requests.push(window.window_id());
    }

    fn above_request(&mut self, _xwm: XwmId, window: X11Surface) {
        self.above_requests.push(window.window_id());
    }

    fn allow_selection_access(&mut self, _xwm: XwmId, _selection: SelectionTarget) -> bool {
        self.outgoing_payload.is_some()
    }

    fn send_selection(&mut self, _xwm: XwmId, _selection: SelectionTarget, _mime_type: String, fd: OwnedFd) {
        if let Some(payload) = self.outgoing_payload.clone() {
            // Reset blocking mode on the writer side so write_all blocks naturally under backpressure.
            let _ = rustix::fs::fcntl_setfl(&fd, OFlags::WRONLY);
            let handle = std::thread::spawn(move || {
                let mut file = std::fs::File::from(fd);
                let _ = file.write_all(&payload);
            });
            self.outgoing_writer = Some(handle);
        }
    }

    fn new_selection(&mut self, _xwm: XwmId, selection: SelectionTarget, mime_types: Vec<String>) {
        self.new_selections.push((selection, mime_types));
    }

    fn cleared_selection(&mut self, _xwm: XwmId, selection: SelectionTarget) {
        self.cleared_selections.push(selection);
    }

    fn disconnected(&mut self, _xwm: XwmId) {
        self.disconnected = true;
    }
}

crate::delegate_dispatch2!(TestState);

static XWAYLAND_TEST_LOCK: Mutex<()> = Mutex::new(());
static NEXT_TEST_DISPLAY: AtomicU32 = AtomicU32::new(150);

struct TestXwmHarness {
    event_loop: EventLoop<'static, TestState>,
    display: Display<TestState>,
    state: TestState,
    client_conn: RustConnection,
    screen_num: usize,
    _lock: MutexGuard<'static, ()>,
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

        let lock = XWAYLAND_TEST_LOCK.lock().expect("lock xwayland test mutex");
        let mut event_loop = EventLoop::<TestState>::try_new().expect("create event loop");
        let mut display = Display::<TestState>::new().expect("create wayland display");
        let dh = display.handle();
        let mut state = TestState::new(&dh);

        let mut spawned = None;
        for _ in 0..100 {
            let candidate = NEXT_TEST_DISPLAY.fetch_add(1, AtomicOrdering::Relaxed);
            match XWayland::spawn(
                &dh,
                Some(candidate),
                std::iter::empty::<(String, String)>(),
                std::iter::empty::<String>(),
                false,
                Stdio::null(),
                Stdio::null(),
                |_| (),
            ) {
                Ok(res) => {
                    spawned = Some(res);
                    break;
                }
                Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => continue,
                Err(err) => panic!("spawn Xwayland: {err}"),
            }
        }
        let (xwayland, xw_client) = spawned.expect("find free Xwayland display");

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
            _lock: lock,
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

#[test]
fn selection_cleared_predicate() {
    let proxy: X11Window = 100;
    let client: X11Window = 200;
    assert!(!should_emit_cleared_selection(proxy, x11rb::NONE, proxy));
    assert!(should_emit_cleared_selection(client, x11rb::NONE, proxy));
    assert!(!should_emit_cleared_selection(proxy, client, proxy));
    assert!(!should_emit_cleared_selection(client, client, proxy));
}

#[test]
fn selection_self_clear_does_not_emit_cleared_selection() {
    let Some(mut harness) = TestXwmHarness::try_spawn() else {
        return;
    };

    let atoms = harness.atoms();
    let root = harness.root();

    // Claim clipboard via X11Wm proxy, then clear it ourselves.
    let proxy_win = *harness.state.xwm.as_ref().unwrap().clipboard.window;
    harness
        .state
        .xwm
        .as_mut()
        .unwrap()
        .new_selection(SelectionTarget::Clipboard, Some(vec!["text/plain".into()]))
        .expect("claim clipboard");
    harness.dispatch_until(Duration::from_secs(2), |s| {
        s.xwm.as_ref().unwrap().clipboard.owner == proxy_win
    });

    harness
        .state
        .xwm
        .as_mut()
        .unwrap()
        .new_selection(SelectionTarget::Clipboard, None)
        .expect("clear own clipboard");
    harness.dispatch_until(Duration::from_secs(2), |s| {
        s.xwm.as_ref().unwrap().clipboard.owner == x11rb::NONE
    });
    harness.pump(Duration::from_millis(50));
    assert!(
        harness.state.cleared_selections.is_empty(),
        "clearing our own selection proxy must not fire cleared_selection"
    );

    // Now have an external X11 client claim and then clear CLIPBOARD.
    let client_win = harness.create_test_window(root, false);
    harness
        .client_conn
        .set_selection_owner(client_win, atoms.CLIPBOARD, x11rb::CURRENT_TIME)
        .expect("client claim clipboard");
    harness.client_conn.flush().expect("flush");
    harness.dispatch_until(Duration::from_secs(2), |s| {
        s.xwm.as_ref().unwrap().clipboard.owner == client_win
    });

    harness
        .client_conn
        .set_selection_owner(x11rb::NONE, atoms.CLIPBOARD, x11rb::CURRENT_TIME)
        .expect("client clear clipboard");
    harness.client_conn.flush().expect("flush");
    harness.dispatch_until(Duration::from_secs(2), |s| {
        s.cleared_selections.as_slice() == [SelectionTarget::Clipboard]
    });
}

#[test]
fn selection_targets_filters_multiple_and_save_targets() {
    let Some(mut harness) = TestXwmHarness::try_spawn() else {
        return;
    };

    let atoms = harness.atoms();
    let root = harness.root();
    let owner_win = harness.create_test_window(root, false);

    harness
        .client_conn
        .set_selection_owner(owner_win, atoms.CLIPBOARD, x11rb::CURRENT_TIME)
        .expect("set selection owner");
    harness.client_conn.flush().expect("flush");

    let deadline = Instant::now() + Duration::from_secs(2);
    let mut answered = false;
    while !answered {
        assert!(Instant::now() < deadline, "timed out waiting for TARGETS request");
        harness.pump(Duration::from_millis(10));
        while let Some(ev) = harness.client_conn.poll_for_event().expect("poll X11") {
            if let X11Event::SelectionRequest(req) = ev {
                if req.target == atoms.TARGETS {
                    let offered = [
                        atoms.TARGETS,
                        atoms.TIMESTAMP,
                        atoms.MULTIPLE,
                        atoms.SAVE_TARGETS,
                        atoms.UTF8_STRING,
                        atoms.TEXT,
                    ];
                    harness
                        .client_conn
                        .change_property32(
                            PropMode::REPLACE,
                            req.requestor,
                            req.property,
                            AtomEnum::ATOM,
                            &offered,
                        )
                        .expect("set TARGETS property");
                    harness
                        .client_conn
                        .send_event(
                            false,
                            req.requestor,
                            EventMask::NO_EVENT,
                            SelectionNotifyEvent {
                                response_type: SELECTION_NOTIFY_EVENT,
                                sequence: 0,
                                time: req.time,
                                requestor: req.requestor,
                                selection: req.selection,
                                target: req.target,
                                property: req.property,
                            },
                        )
                        .expect("send SelectionNotify");
                    harness.client_conn.flush().expect("flush");
                    answered = true;
                }
            }
        }
    }

    harness.dispatch_until(Duration::from_secs(2), |s| !s.new_selections.is_empty());
    assert_eq!(
        harness.state.new_selections,
        vec![(
            SelectionTarget::Clipboard,
            vec!["text/plain;charset=utf-8".to_string(), "text/plain".to_string()]
        )]
    );
}

#[test]
fn send_selection_serializes_concurrent_incr_transfers() {
    let Some(mut harness) = TestXwmHarness::try_spawn() else {
        return;
    };

    let atoms = harness.atoms();
    let root = harness.root();
    let owner_win = harness.create_test_window(root, false);
    let html_atom = harness
        .client_conn
        .intern_atom(false, b"text/html")
        .expect("intern text/html")
        .reply()
        .expect("reply")
        .atom;

    harness
        .client_conn
        .set_selection_owner(owner_win, atoms.CLIPBOARD, x11rb::CURRENT_TIME)
        .expect("set selection owner");
    harness.client_conn.flush().expect("flush");
    harness.dispatch_until(Duration::from_secs(2), |s| {
        s.xwm.as_ref().unwrap().clipboard.owner == owner_win
    });
    // Drain the initial TARGETS SelectionRequest.
    harness.pump(Duration::from_millis(30));
    while let Some(ev) = harness.client_conn.poll_for_event().expect("poll") {
        if let X11Event::SelectionRequest(req) = ev {
            if req.target == atoms.TARGETS {
                harness
                    .client_conn
                    .send_event(
                        false,
                        req.requestor,
                        EventMask::NO_EVENT,
                        SelectionNotifyEvent {
                            response_type: SELECTION_NOTIFY_EVENT,
                            sequence: 0,
                            time: req.time,
                            requestor: req.requestor,
                            selection: req.selection,
                            target: req.target,
                            property: AtomEnum::NONE.into(),
                        },
                    )
                    .expect("reply TARGETS");
                harness.client_conn.flush().expect("flush");
            }
        }
    }

    let (r1, w1) =
        rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC | rustix::pipe::PipeFlags::NONBLOCK)
            .expect("pipe 1");
    let (r2, w2) =
        rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC | rustix::pipe::PipeFlags::NONBLOCK)
            .expect("pipe 2");
    let (r3, w3) =
        rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC | rustix::pipe::PipeFlags::NONBLOCK)
            .expect("pipe 3");

    {
        let xwm = harness.state.xwm.as_mut().unwrap();
        xwm.send_selection(SelectionTarget::Clipboard, "text/plain;charset=utf-8".into(), w1)
            .expect("send 1");
        xwm.send_selection(SelectionTarget::Clipboard, "text/html".into(), w2)
            .expect("send 2");
        xwm.send_selection(SelectionTarget::Clipboard, "text/plain".into(), w3)
            .expect("send 3");
    }

    // Collect SelectionRequests — only the first must arrive while transfer #1 is active.
    let mut requests = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    while requests.is_empty() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for SelectionRequest #1"
        );
        harness.pump(Duration::from_millis(10));
        while let Some(ev) = harness.client_conn.poll_for_event().expect("poll") {
            if let X11Event::SelectionRequest(req) = ev {
                requests.push(req);
            }
        }
    }
    harness.pump(Duration::from_millis(50));
    while let Some(ev) = harness.client_conn.poll_for_event().expect("poll") {
        if let X11Event::SelectionRequest(req) = ev {
            requests.push(req);
        }
    }
    assert_eq!(
        requests.len(),
        1,
        "only one ConvertSelection should be in flight at once"
    );
    let req1 = requests.remove(0);
    assert_eq!(req1.target, atoms.UTF8_STRING);

    // Serve request #1 incrementally (INCR) in two chunks.
    let mut f1 = std::fs::File::from(r1);
    let mut out1 = Vec::new();
    harness
        .client_conn
        .change_window_attributes(
            req1.requestor,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )
        .expect("select property change on requestor");
    harness
        .client_conn
        .change_property32(
            PropMode::REPLACE,
            req1.requestor,
            req1.property,
            atoms.INCR,
            &[16],
        )
        .expect("write INCR marker");
    harness
        .client_conn
        .send_event(
            false,
            req1.requestor,
            EventMask::NO_EVENT,
            SelectionNotifyEvent {
                response_type: SELECTION_NOTIFY_EVENT,
                sequence: 0,
                time: req1.time,
                requestor: req1.requestor,
                selection: req1.selection,
                target: req1.target,
                property: req1.property,
            },
        )
        .expect("send SelectionNotify INCR");
    harness.client_conn.flush().expect("flush");

    let wait_prop_delete =
        |harness: &mut TestXwmHarness,
         win: X11Window,
         prop: u32,
         reader: &mut std::fs::File,
         out: &mut Vec<u8>,
         extra_reqs: &mut Vec<x11rb::protocol::xproto::SelectionRequestEvent>| {
            let dl = Instant::now() + Duration::from_secs(2);
            let mut buf = [0u8; 4096];
            loop {
                assert!(
                    Instant::now() < dl,
                    "timed out waiting for PropertyNotify(DELETE)"
                );
                harness.pump(Duration::from_millis(10));
                while let Ok(n) = reader.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    out.extend_from_slice(&buf[..n]);
                }
                while let Some(ev) = harness.client_conn.poll_for_event().expect("poll") {
                    match ev {
                        X11Event::PropertyNotify(pn)
                            if pn.window == win && pn.atom == prop && pn.state == Property::DELETE =>
                        {
                            return;
                        }
                        X11Event::SelectionRequest(req) => extra_reqs.push(req),
                        _ => {}
                    }
                }
            }
        };

    wait_prop_delete(
        &mut harness,
        req1.requestor,
        req1.property,
        &mut f1,
        &mut out1,
        &mut requests,
    );
    assert!(
        requests.is_empty(),
        "request #2 must not start before INCR #1 completes"
    );

    harness
        .client_conn
        .change_property8(
            PropMode::REPLACE,
            req1.requestor,
            req1.property,
            req1.target,
            b"hello-",
        )
        .expect("write chunk 1");
    harness.client_conn.flush().expect("flush");
    wait_prop_delete(
        &mut harness,
        req1.requestor,
        req1.property,
        &mut f1,
        &mut out1,
        &mut requests,
    );
    assert!(requests.is_empty(), "request #2 must not start mid-INCR");

    harness
        .client_conn
        .change_property8(
            PropMode::REPLACE,
            req1.requestor,
            req1.property,
            req1.target,
            b"incr-1",
        )
        .expect("write chunk 2");
    harness.client_conn.flush().expect("flush");
    wait_prop_delete(
        &mut harness,
        req1.requestor,
        req1.property,
        &mut f1,
        &mut out1,
        &mut requests,
    );

    // Send 0-byte INCR terminator.
    harness
        .client_conn
        .change_property8(PropMode::REPLACE, req1.requestor, req1.property, req1.target, &[])
        .expect("write INCR terminator");
    harness.client_conn.flush().expect("flush");

    // Request #2 should now start and pipe #1 should reach EOF.
    let dl = Instant::now() + Duration::from_secs(2);
    let mut buf = [0u8; 4096];
    let mut eof1 = false;
    while !eof1 || requests.is_empty() {
        assert!(
            Instant::now() < dl,
            "timed out waiting for transfer #1 EOF and request #2"
        );
        harness.pump(Duration::from_millis(10));
        if !eof1 {
            match f1.read(&mut buf) {
                Ok(0) => eof1 = true,
                Ok(n) => out1.extend_from_slice(&buf[..n]),
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(err) => panic!("unexpected read error: {err}"),
            }
        }
        while let Some(ev) = harness.client_conn.poll_for_event().expect("poll") {
            if let X11Event::SelectionRequest(req) = ev {
                requests.push(req);
            }
        }
    }
    assert_eq!(out1, b"hello-incr-1");
    assert_eq!(requests.len(), 1);
    let req2 = requests.remove(0);
    assert_eq!(req2.target, html_atom);

    // Serve request #2 non-incrementally.
    harness
        .client_conn
        .change_property8(
            PropMode::REPLACE,
            req2.requestor,
            req2.property,
            req2.target,
            b"<b>2</b>",
        )
        .expect("write req2");
    harness
        .client_conn
        .send_event(
            false,
            req2.requestor,
            EventMask::NO_EVENT,
            SelectionNotifyEvent {
                response_type: SELECTION_NOTIFY_EVENT,
                sequence: 0,
                time: req2.time,
                requestor: req2.requestor,
                selection: req2.selection,
                target: req2.target,
                property: req2.property,
            },
        )
        .expect("notify req2");
    harness.client_conn.flush().expect("flush");

    // Wait for request #3 and read pipe #2.
    let mut f2 = std::fs::File::from(r2);
    let mut out2 = Vec::new();
    let mut eof2 = false;
    let dl = Instant::now() + Duration::from_secs(2);
    while !eof2 || requests.is_empty() {
        assert!(
            Instant::now() < dl,
            "timed out waiting for transfer #2 and request #3"
        );
        harness.pump(Duration::from_millis(10));
        if !eof2 {
            match f2.read(&mut buf) {
                Ok(0) => eof2 = true,
                Ok(n) => out2.extend_from_slice(&buf[..n]),
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(err) => panic!("unexpected read error: {err}"),
            }
        }
        while let Some(ev) = harness.client_conn.poll_for_event().expect("poll") {
            if let X11Event::SelectionRequest(req) = ev {
                requests.push(req);
            }
        }
    }
    assert_eq!(out2, b"<b>2</b>");
    assert_eq!(requests.len(), 1);
    let req3 = requests.remove(0);
    assert_eq!(req3.target, atoms.TEXT);

    // Serve request #3.
    harness
        .client_conn
        .change_property8(
            PropMode::REPLACE,
            req3.requestor,
            req3.property,
            req3.target,
            b"plain-3",
        )
        .expect("write req3");
    harness
        .client_conn
        .send_event(
            false,
            req3.requestor,
            EventMask::NO_EVENT,
            SelectionNotifyEvent {
                response_type: SELECTION_NOTIFY_EVENT,
                sequence: 0,
                time: req3.time,
                requestor: req3.requestor,
                selection: req3.selection,
                target: req3.target,
                property: req3.property,
            },
        )
        .expect("notify req3");
    harness.client_conn.flush().expect("flush");

    let mut f3 = std::fs::File::from(r3);
    let mut out3 = Vec::new();
    let dl = Instant::now() + Duration::from_secs(2);
    loop {
        assert!(Instant::now() < dl, "timed out waiting for transfer #3 EOF");
        harness.pump(Duration::from_millis(10));
        match f3.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => out3.extend_from_slice(&buf[..n]),
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(err) => panic!("unexpected read error: {err}"),
        }
    }
    assert_eq!(out3, b"plain-3");
}

#[test]
fn send_selection_stall_timeout_unblocks_queue() {
    let Some(mut harness) = TestXwmHarness::try_spawn() else {
        return;
    };

    let atoms = harness.atoms();
    let root = harness.root();
    let owner_win = harness.create_test_window(root, false);

    harness.state.xwm.as_mut().unwrap().clipboard.incoming_timeout = Duration::from_millis(80);
    harness
        .client_conn
        .set_selection_owner(owner_win, atoms.CLIPBOARD, x11rb::CURRENT_TIME)
        .expect("set selection owner");
    harness.client_conn.flush().expect("flush");
    harness.dispatch_until(Duration::from_secs(2), |s| {
        s.xwm.as_ref().unwrap().clipboard.owner == owner_win
    });
    // Drain TARGETS request.
    harness.pump(Duration::from_millis(30));
    while harness.client_conn.poll_for_event().expect("poll").is_some() {}

    let (r1, w1) =
        rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC | rustix::pipe::PipeFlags::NONBLOCK)
            .expect("pipe 1");
    let (r2, w2) =
        rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC | rustix::pipe::PipeFlags::NONBLOCK)
            .expect("pipe 2");

    {
        let xwm = harness.state.xwm.as_mut().unwrap();
        xwm.send_selection(SelectionTarget::Clipboard, "text/plain".into(), w1)
            .expect("send 1");
        xwm.send_selection(SelectionTarget::Clipboard, "text/plain;charset=utf-8".into(), w2)
            .expect("send 2");
    }

    // Intentionally ignore SelectionRequest #1 (simulating a wedged X11 owner) until #2 arrives.
    let mut f1 = std::fs::File::from(r1);
    let mut f2 = std::fs::File::from(r2);
    let mut eof1 = false;
    let mut req2 = None;
    let dl = Instant::now() + Duration::from_secs(2);
    let mut buf = [0u8; 64];
    while !eof1 || req2.is_none() {
        assert!(
            Instant::now() < dl,
            "timed out waiting for stall timeout to advance queue"
        );
        harness.pump(Duration::from_millis(15));
        if !eof1 {
            match f1.read(&mut buf) {
                Ok(0) => eof1 = true,
                Ok(n) => panic!("unexpected {n} bytes on stalled pipe"),
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(err) => panic!("unexpected read error: {err}"),
            }
        }
        while let Some(ev) = harness.client_conn.poll_for_event().expect("poll") {
            if let X11Event::SelectionRequest(req) = ev {
                if req.target == atoms.UTF8_STRING {
                    req2 = Some(req);
                }
            }
        }
    }

    let req2 = req2.unwrap();
    harness
        .client_conn
        .change_property8(
            PropMode::REPLACE,
            req2.requestor,
            req2.property,
            req2.target,
            b"recovered",
        )
        .expect("write req2");
    harness
        .client_conn
        .send_event(
            false,
            req2.requestor,
            EventMask::NO_EVENT,
            SelectionNotifyEvent {
                response_type: SELECTION_NOTIFY_EVENT,
                sequence: 0,
                time: req2.time,
                requestor: req2.requestor,
                selection: req2.selection,
                target: req2.target,
                property: req2.property,
            },
        )
        .expect("notify req2");
    harness.client_conn.flush().expect("flush");

    let mut out2 = Vec::new();
    let dl = Instant::now() + Duration::from_secs(2);
    loop {
        assert!(Instant::now() < dl, "timed out waiting for transfer #2");
        harness.pump(Duration::from_millis(10));
        match f2.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => out2.extend_from_slice(&buf[..n]),
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(err) => panic!("unexpected read error: {err}"),
        }
    }
    assert_eq!(out2, b"recovered");
}

#[test]
fn net_active_window_uses_root_when_unfocused() {
    let Some(mut harness) = TestXwmHarness::try_spawn() else {
        return;
    };

    let atoms = harness.atoms();
    let root = harness.root();

    let read_active_window = |conn: &RustConnection| -> Option<X11Window> {
        conn.get_property(false, root, atoms._NET_ACTIVE_WINDOW, AtomEnum::WINDOW, 0, 1)
            .expect("get _NET_ACTIVE_WINDOW")
            .reply()
            .expect("reply")
            .value32()
            .and_then(|mut it| it.next())
    };

    assert_eq!(read_active_window(&harness.client_conn), Some(root));

    let win = harness.create_test_window(root, false);
    harness.client_conn.map_window(win).expect("map window");
    harness.client_conn.flush().expect("flush");
    harness.dispatch_until(Duration::from_secs(2), |s| s.mapped_windows.contains(&win));

    // Focus the mapped window and verify _NET_ACTIVE_WINDOW updates to `win`.
    harness
        .client_conn
        .set_input_focus(InputFocus::NONE, win, x11rb::CURRENT_TIME)
        .expect("focus window");
    harness.client_conn.flush().expect("flush");
    let dl = Instant::now() + Duration::from_secs(2);
    while read_active_window(&harness.client_conn) != Some(win) {
        assert!(
            Instant::now() < dl,
            "timed out waiting for _NET_ACTIVE_WINDOW == win"
        );
        harness.pump(Duration::from_millis(10));
    }

    // Clear X11 focus to NONE (simulating focus moving to a native Wayland window).
    harness
        .client_conn
        .set_input_focus(InputFocus::NONE, x11rb::NONE, x11rb::CURRENT_TIME)
        .expect("unfocus X11");
    harness.client_conn.flush().expect("flush");
    let dl = Instant::now() + Duration::from_secs(2);
    while read_active_window(&harness.client_conn) != Some(root) {
        assert!(
            Instant::now() < dl,
            "timed out waiting for _NET_ACTIVE_WINDOW == root (got {:?})",
            read_active_window(&harness.client_conn),
        );
        harness.pump(Duration::from_millis(10));
    }
}

fn dummy_atoms() -> Atoms {
    Atoms {
        WL_SURFACE_ID: 1,
        WL_SURFACE_SERIAL: 2,
        _SMITHAY_CLOSE_CONNECTION: 3,
        UTF8_STRING: 4,
        TEXT: 5,
        WM_NAME: 6,
        WM_HINTS: 7,
        WM_PROTOCOLS: 8,
        WM_TAKE_FOCUS: 9,
        WM_DELETE_WINDOW: 10,
        WM_CHANGE_STATE: 11,
        _NET_WM_NAME: 12,
        _NET_WM_MOVERESIZE: 13,
        _NET_WM_PID: 14,
        _NET_WM_WINDOW_OPACITY: 15,
        _NET_WM_WINDOW_TYPE: 16,
        _NET_WM_WINDOW_TYPE_COMBO: 17,
        _NET_WM_WINDOW_TYPE_DESKTOP: 18,
        _NET_WM_WINDOW_TYPE_DND: 19,
        _NET_WM_WINDOW_TYPE_DOCK: 20,
        _NET_WM_WINDOW_TYPE_DROPDOWN_MENU: 21,
        _NET_WM_WINDOW_TYPE_DIALOG: 22,
        _NET_WM_WINDOW_TYPE_MENU: 23,
        _NET_WM_WINDOW_TYPE_NOTIFICATION: 24,
        _NET_WM_WINDOW_TYPE_NORMAL: 25,
        _NET_WM_WINDOW_TYPE_POPUP_MENU: 26,
        _NET_WM_WINDOW_TYPE_SPLASH: 27,
        _NET_WM_WINDOW_TYPE_TOOLBAR: 28,
        _NET_WM_WINDOW_TYPE_TOOLTIP: 29,
        _NET_WM_WINDOW_TYPE_UTILITY: 30,
        _NET_WM_STATE_MODAL: 31,
        _NET_WM_OPAQUE_REGION: 32,
        _MOTIF_WM_HINTS: 33,
        _NET_STARTUP_ID: 34,
        _GTK_FRAME_EXTENTS: 35,
        WM_S0: 36,
        WM_STATE: 37,
        _NET_WM_CM_S0: 38,
        _NET_SUPPORTED: 39,
        _NET_ACTIVE_WINDOW: 40,
        _NET_CLIENT_LIST: 41,
        _NET_CLIENT_LIST_STACKING: 42,
        _NET_WM_PING: 43,
        _NET_WM_STATE: 44,
        _NET_WM_STATE_MAXIMIZED_VERT: 45,
        _NET_WM_STATE_MAXIMIZED_HORZ: 46,
        _NET_WM_STATE_HIDDEN: 47,
        _NET_WM_STATE_FULLSCREEN: 48,
        _NET_WM_STATE_DEMANDS_ATTENTION: 49,
        _NET_WM_STATE_FOCUSED: 50,
        _NET_WM_STATE_ABOVE: 51,
        _NET_WM_STATE_BELOW: 52,
        _NET_WM_STATE_SHADED: 53,
        _NET_WM_STATE_SKIP_TASKBAR: 54,
        _NET_WM_STATE_SKIP_PAGER: 55,
        _NET_WM_STATE_STICKY: 56,
        _NET_WM_SYNC_REQUEST: 57,
        _NET_WM_SYNC_REQUEST_COUNTER: 58,
        _NET_SHOWING_DESKTOP: 59,
        _NET_SUPPORTING_WM_CHECK: 60,
        _XSETTINGS_SETTINGS: 61,
        _XWAYLAND_ALLOW_COMMITS: 62,
        _WL_SELECTION: 63,
        CLIPBOARD_MANAGER: 64,
        CLIPBOARD: 65,
        PRIMARY: 66,
        TARGETS: 67,
        TIMESTAMP: 68,
        INCR: 69,
        DELETE: 70,
        MULTIPLE: 71,
        SAVE_TARGETS: 72,
        _XSETTINGS_S0: 73,
        XdndSelection: 74,
        XdndAware: 75,
        XdndStatus: 76,
        XdndPosition: 77,
        XdndEnter: 78,
        XdndLeave: 79,
        XdndDrop: 80,
        XdndFinished: 81,
        XdndProxy: 82,
        XdndTypeList: 83,
        XdndActionMove: 84,
        XdndActionCopy: 85,
        XdndActionAsk: 86,
        XdndActionPrivate: 87,
    }
}

#[test]
fn decode_net_wm_state_changes_handles_single_axis_and_dual_atoms() {
    let a = dummy_atoms();

    assert_eq!(
        decode_net_wm_state_changes(
            &a,
            [a._NET_WM_STATE_MAXIMIZED_HORZ, a._NET_WM_STATE_MAXIMIZED_VERT]
        )
        .as_slice(),
        &[NetWmStateChange::Maximize]
    );
    assert_eq!(
        decode_net_wm_state_changes(
            &a,
            [a._NET_WM_STATE_MAXIMIZED_VERT, a._NET_WM_STATE_MAXIMIZED_HORZ]
        )
        .as_slice(),
        &[NetWmStateChange::Maximize]
    );
    assert_eq!(
        decode_net_wm_state_changes(&a, [a._NET_WM_STATE_MAXIMIZED_HORZ, 0]).as_slice(),
        &[NetWmStateChange::Maximize]
    );
    assert_eq!(
        decode_net_wm_state_changes(&a, [0, a._NET_WM_STATE_MAXIMIZED_VERT]).as_slice(),
        &[NetWmStateChange::Maximize]
    );
    assert_eq!(
        decode_net_wm_state_changes(&a, [a._NET_WM_STATE_FULLSCREEN, a._NET_WM_STATE_ABOVE]).as_slice(),
        &[NetWmStateChange::Fullscreen, NetWmStateChange::Above]
    );
    assert_eq!(
        decode_net_wm_state_changes(&a, [a._NET_WM_STATE_MAXIMIZED_HORZ, a._NET_WM_STATE_MODAL]).as_slice(),
        &[NetWmStateChange::Maximize, NetWmStateChange::Modal]
    );
    assert_eq!(
        decode_net_wm_state_changes(&a, [a._NET_WM_STATE_ABOVE, a._NET_WM_STATE_ABOVE]).as_slice(),
        &[NetWmStateChange::Above]
    );
    assert!(decode_net_wm_state_changes(&a, [0, 0]).is_empty());
}

#[test]
fn net_wm_state_single_axis_maximize_and_multi_atom() {
    let Some(mut harness) = TestXwmHarness::try_spawn() else {
        return;
    };

    let atoms = harness.atoms();
    let root = harness.root();
    let win = harness.create_test_window(root, false);
    harness.dispatch_until(Duration::from_secs(2), |s| {
        s.new_windows.iter().any(|w| w.window_id() == win)
    });

    let send_state = |conn: &RustConnection, action: u32, atom1: u32, atom2: u32| {
        let msg = ClientMessageEvent::new(32, win, atoms._NET_WM_STATE, [action, atom1, atom2, 1, 0]);
        conn.send_event(
            false,
            root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            msg,
        )
        .expect("send _NET_WM_STATE");
        conn.flush().expect("flush");
    };

    // Single-axis HORZ maximize.
    send_state(&harness.client_conn, 1, atoms._NET_WM_STATE_MAXIMIZED_HORZ, 0);
    harness.dispatch_until(Duration::from_secs(2), |s| s.maximize_requests.len() == 1);

    // Single-axis VERT unmaximize.
    send_state(&harness.client_conn, 0, atoms._NET_WM_STATE_MAXIMIZED_VERT, 0);
    harness.dispatch_until(Duration::from_secs(2), |s| s.unmaximize_requests.len() == 1);

    // Combined HORZ + VERT must deduplicate to a single maximize_request.
    send_state(
        &harness.client_conn,
        1,
        atoms._NET_WM_STATE_MAXIMIZED_HORZ,
        atoms._NET_WM_STATE_MAXIMIZED_VERT,
    );
    harness.dispatch_until(Duration::from_secs(2), |s| s.maximize_requests.len() == 2);
    harness.pump(Duration::from_millis(40));
    assert_eq!(harness.state.maximize_requests.len(), 2);

    // Two distinct states in one message must both dispatch.
    send_state(
        &harness.client_conn,
        1,
        atoms._NET_WM_STATE_FULLSCREEN,
        atoms._NET_WM_STATE_MODAL,
    );
    harness.dispatch_until(Duration::from_secs(2), |s| {
        s.fullscreen_requests.as_slice() == [win] && s.modal_requests.as_slice() == [win]
    });

    // Duplicate identical atom must deduplicate to a single callback.
    send_state(
        &harness.client_conn,
        1,
        atoms._NET_WM_STATE_ABOVE,
        atoms._NET_WM_STATE_ABOVE,
    );
    harness.dispatch_until(Duration::from_secs(2), |s| s.above_requests.len() == 1);
    harness.pump(Duration::from_millis(40));
    assert_eq!(harness.state.above_requests.len(), 1);
}

#[test]
fn xdnd_position_packing_handles_negative_coordinates() {
    for (x, y, expected_x, expected_y) in [
        (0, 0, 0i16, 0i16),
        (1920, -1, 1920, -1),
        (-10, -5, -10, -5),
        (32767, -32768, 32767, -32768),
        (40000, -40000, i16::MAX, i16::MIN),
    ] {
        let packed = dnd::pack_xdnd_position(Point::<i32, crate::utils::Client>::from((x, y)));
        assert_eq!((packed >> 16) as i16, expected_x, "x mismatch for ({x}, {y})");
        assert_eq!((packed & 0xFFFF) as i16, expected_y, "y mismatch for ({x}, {y})");
    }
}

#[test]
fn xdnd_prioritize_atoms_puts_uri_list_and_utf8_first() {
    let utf8: u32 = 100;
    let uri_list: u32 = 200;
    let ordered = dnd::prioritize_xdnd_atoms(
        [
            ("application/x-first".to_string(), 10),
            ("application/x-second".to_string(), 20),
            ("application/x-third".to_string(), 30),
            ("text/plain;charset=utf-8".to_string(), utf8),
            ("UTF8_STRING".to_string(), utf8),
            ("text/uri-list".to_string(), uri_list),
        ],
        utf8,
    );
    assert_eq!(ordered, vec![uri_list, utf8, 10, 20, 30]);
}

#[test]
fn xdnd_default_action_falls_back_when_copy_absent() {
    assert_eq!(dnd::default_dnd_action(&[DndAction::Move]), DndAction::Move);
    assert_eq!(
        dnd::default_dnd_action(&[DndAction::Move, DndAction::Copy]),
        DndAction::Copy
    );
    assert_eq!(
        dnd::default_dnd_action(&[DndAction::None, DndAction::Ask]),
        DndAction::Ask
    );
    assert_eq!(dnd::default_dnd_action(&[]), DndAction::None);
}

#[derive(Debug)]
struct TestDndSource {
    metadata: SourceMetadata,
    chosen_actions: Mutex<Vec<DndAction>>,
    dropped: Mutex<bool>,
}

impl IsAlive for TestDndSource {
    fn alive(&self) -> bool {
        true
    }
}

impl Source for TestDndSource {
    fn metadata(&self) -> Option<SourceMetadata> {
        Some(self.metadata.clone())
    }

    fn choose_action(&self, action: DndAction) {
        self.chosen_actions.lock().unwrap().push(action);
    }

    fn send(&self, _mime_type: &str, _fd: OwnedFd) {}

    fn drop_performed(&self) {
        *self.dropped.lock().unwrap() = true;
    }

    fn cancel(&self) {}
    fn finished(&self) {}

    fn is_client_local(&self, _target: &dyn Any) -> bool {
        false
    }
}

#[test]
fn xdnd_child_aware_walk_move_only_and_negative_y_drop() {
    let Some(mut harness) = TestXwmHarness::try_spawn() else {
        return;
    };

    let atoms = harness.atoms();
    let root = harness.root();
    let uri_list_atom = harness
        .client_conn
        .intern_atom(false, b"text/uri-list")
        .expect("intern text/uri-list")
        .reply()
        .expect("reply")
        .atom;

    // Top-level window intentionally lacks XdndAware.
    let top = harness.create_test_window(root, false);
    harness.client_conn.map_window(top).expect("map top");

    // Nested viewable container -> child_aware with XdndAware = 5.
    let container = harness.client_conn.generate_id().expect("id");
    harness
        .client_conn
        .create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            container,
            top,
            10,
            10,
            80,
            80,
            0,
            WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new(),
        )
        .expect("create container");
    harness.client_conn.map_window(container).expect("map container");

    let child_aware = harness.client_conn.generate_id().expect("id");
    harness
        .client_conn
        .create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            child_aware,
            container,
            10,
            10,
            40,
            40,
            0,
            WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new(),
        )
        .expect("create child_aware");
    harness
        .client_conn
        .change_property32(
            PropMode::REPLACE,
            child_aware,
            atoms.XdndAware,
            AtomEnum::ATOM,
            &[5],
        )
        .expect("set XdndAware on child");
    harness
        .client_conn
        .map_window(child_aware)
        .expect("map child_aware");

    // An unmapped sibling stacked above must be ignored by QueryTree hit-testing.
    let unmapped_sibling = harness.client_conn.generate_id().expect("id");
    harness
        .client_conn
        .create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            unmapped_sibling,
            top,
            0,
            0,
            100,
            100,
            0,
            WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new(),
        )
        .expect("create unmapped_sibling");
    harness
        .client_conn
        .change_property32(
            PropMode::REPLACE,
            unmapped_sibling,
            atoms.XdndAware,
            AtomEnum::ATOM,
            &[5],
        )
        .expect("set XdndAware on unmapped sibling");
    harness.client_conn.flush().expect("flush");

    harness.dispatch_until(Duration::from_secs(2), |s| s.mapped_windows.contains(&top));

    let surface = harness
        .state
        .new_windows
        .iter()
        .find(|w| w.window_id() == top)
        .unwrap()
        .clone();
    // Place window at y = -50 so pointer root y is negative (-20).
    surface
        .configure(Rectangle::new((1920, -50).into(), (100, 100).into()))
        .expect("configure surface");

    let source = Arc::new(TestDndSource {
        metadata: SourceMetadata {
            mime_types: vec![
                "application/x-a".into(),
                "application/x-b".into(),
                "application/x-c".into(),
                "text/plain;charset=utf-8".into(),
                "text/uri-list".into(),
            ],
            dnd_actions: smallvec![DndAction::Move],
        },
        chosen_actions: Mutex::new(Vec::new()),
        dropped: Mutex::new(false),
    });

    let dh = harness.display.handle();
    let seat = harness.state.seat.clone();
    let mut offer = DndFocus::enter(
        &surface,
        &mut harness.state,
        &dh,
        source.clone(),
        &seat,
        (30.0, 30.0).into(),
        &Serial::from(1),
    )
    .expect("enter should locate nested XdndAware child");

    // Collect XdndEnter and XdndPosition sent to child_aware.
    let mut enter_msg = None;
    let mut pos_msg = None;
    let dl = Instant::now() + Duration::from_secs(2);
    while enter_msg.is_none() || pos_msg.is_none() {
        assert!(
            Instant::now() < dl,
            "timed out waiting for XdndEnter/XdndPosition"
        );
        harness.pump(Duration::from_millis(10));
        while let Some(ev) = harness.client_conn.poll_for_event().expect("poll") {
            if let X11Event::ClientMessage(msg) = ev {
                if msg.type_ == atoms.XdndEnter {
                    enter_msg = Some(msg);
                } else if msg.type_ == atoms.XdndPosition {
                    pos_msg = Some(msg);
                }
            }
        }
    }

    let enter_msg = enter_msg.unwrap();
    assert_eq!(enter_msg.window, child_aware);
    let enter_data = enter_msg.data.as_data32();
    assert_eq!(
        enter_data[1] & 1,
        1,
        "XdndTypeList flag should be set for >3 types"
    );
    assert_eq!(
        enter_data[2], uri_list_atom,
        "text/uri-list should be prioritized first"
    );
    assert_eq!(
        enter_data[3], atoms.UTF8_STRING,
        "UTF8_STRING should be prioritized second"
    );

    let pos_msg = pos_msg.unwrap();
    assert_eq!(pos_msg.window, child_aware);
    let pos_data = pos_msg.data.as_data32();
    assert_eq!((pos_data[2] >> 16) as i16, 1950);
    assert_eq!((pos_data[2] & 0xFFFF) as i16, -20);
    assert_eq!(pos_data[4], atoms.XdndActionMove);

    // Reply with XdndStatus referencing child_aware and accepting Move.
    let status_msg = ClientMessageEvent::new(
        32,
        enter_data[0],
        atoms.XdndStatus,
        [child_aware, 1, 0, 0, atoms.XdndActionMove],
    );
    harness
        .client_conn
        .send_event(false, enter_data[0], EventMask::NO_EVENT, status_msg)
        .expect("send XdndStatus");
    harness.client_conn.flush().expect("flush");

    harness.dispatch_until(Duration::from_secs(2), |_| offer.validated());
    assert_eq!(*source.chosen_actions.lock().unwrap(), vec![DndAction::Move]);

    // Drop and verify XdndDrop reaches child_aware.
    DndFocus::drop(&surface, &mut harness.state, Some(&mut offer), &seat);
    let dl = Instant::now() + Duration::from_secs(2);
    let mut got_drop = false;
    while !got_drop {
        assert!(Instant::now() < dl, "timed out waiting for XdndDrop");
        harness.pump(Duration::from_millis(10));
        while let Some(ev) = harness.client_conn.poll_for_event().expect("poll") {
            if let X11Event::ClientMessage(msg) = ev {
                if msg.type_ == atoms.XdndDrop {
                    assert_eq!(msg.window, child_aware);
                    got_drop = true;
                }
            }
        }
    }
    assert!(*source.dropped.lock().unwrap());
}

#[test]
fn mwm_hints_parse_accepts_short_slices_and_unknown_flag_bits() {
    assert_eq!(MwmHints::parse(&[]), None);

    assert_eq!(MwmHints::parse(&[0x2]), Some(MwmHints::default()));

    assert_eq!(
        MwmHints::parse(&[0x3, 0x0, 0x0]),
        Some(MwmHints {
            functions: Some(MwmFunctionsHint::empty()),
            decorations: Some(MwmDecorationsHint::empty()),
            input_mode: None,
            status: None,
        })
    );

    assert_eq!(
        MwmHints::parse(&[
            0x7,
            MwmFunctionsHint::RESIZE.bits(),
            MwmDecorationsHint::TITLE.bits(),
            1
        ]),
        Some(MwmHints {
            functions: Some(MwmFunctionsHint::RESIZE),
            decorations: Some(MwmDecorationsHint::TITLE),
            input_mode: Some(MwmInputMode::PrimaryApplicationModal),
            status: None,
        })
    );

    assert_eq!(
        MwmHints::parse(&[
            0x8000_000f,
            MwmFunctionsHint::MOVE.bits(),
            0,
            2,
            MwmStatusHint::TEAROFF_WINDOW.bits(),
            999,
        ]),
        Some(MwmHints {
            functions: Some(MwmFunctionsHint::MOVE),
            decorations: Some(MwmDecorationsHint::empty()),
            input_mode: Some(MwmInputMode::SystemModal),
            status: Some(MwmStatusHint::TEAROFF_WINDOW),
        })
    );

    assert_eq!(
        MwmHints::parse(&[0x4, 0, 0, 99, 0]),
        Some(MwmHints {
            functions: None,
            decorations: None,
            input_mode: None,
            status: None,
        })
    );
}

#[test]
fn reparent_notify_tracks_and_destroys_windows() {
    let Some(mut harness) = TestXwmHarness::try_spawn() else {
        return;
    };

    let root = harness.root();
    let host = harness.create_test_window(root, false);
    harness.dispatch_until(Duration::from_secs(2), |s| {
        s.new_windows.iter().any(|w| w.window_id() == host)
    });

    // A child window created under `host` is not a root child and must not be tracked yet.
    let child = harness.create_test_window(host, false);
    harness.pump(Duration::from_millis(50));
    assert!(!harness.state.new_windows.iter().any(|w| w.window_id() == child));

    // Reparenting `child` to `root` must start tracking it as a new X11Surface.
    harness
        .client_conn
        .reparent_window(child, root, 0, 0)
        .expect("reparent child to root");
    harness.client_conn.flush().expect("flush");
    harness.dispatch_until(Duration::from_secs(2), |s| {
        s.new_windows.iter().any(|w| w.window_id() == child)
    });

    // Mapping `child` causes X11Wm to reparent it into its own frame; that must not destroy it.
    harness.client_conn.map_window(child).expect("map child");
    harness.client_conn.flush().expect("flush");
    harness.dispatch_until(Duration::from_secs(2), |s| s.mapped_windows.contains(&child));
    assert!(!harness.state.destroyed_windows.contains(&child));

    // Reparenting `child` away from root/frame into `host` must tear it down cleanly without stealing it back.
    harness
        .client_conn
        .reparent_window(child, host, 0, 0)
        .expect("reparent child back into host");
    harness.client_conn.flush().expect("flush");
    harness.dispatch_until(Duration::from_secs(2), |s| {
        s.unmapped_windows.contains(&child) && s.destroyed_windows.contains(&child)
    });
    assert!(
        !harness
            .state
            .xwm
            .as_ref()
            .unwrap()
            .windows
            .iter()
            .any(|w| w.window_id() == child)
    );
    let tree = harness
        .client_conn
        .query_tree(child)
        .expect("query_tree")
        .reply()
        .expect("reply");
    assert_eq!(tree.parent, host);
}

#[test]
fn deleted_or_empty_properties_reset_to_defaults() {
    let Some(mut harness) = TestXwmHarness::try_spawn() else {
        return;
    };

    let atoms = harness.atoms();
    let root = harness.root();
    let win = harness.create_test_window(root, false);
    harness.dispatch_until(Duration::from_secs(2), |s| {
        s.new_windows.iter().any(|w| w.window_id() == win)
    });
    let surface = harness
        .state
        .new_windows
        .iter()
        .find(|w| w.window_id() == win)
        .unwrap()
        .clone();

    // 1. 3-element _MOTIF_WM_HINTS sets decorations=empty, then empty array and delete reset to default.
    harness
        .client_conn
        .change_property32(
            PropMode::REPLACE,
            win,
            atoms._MOTIF_WM_HINTS,
            atoms._MOTIF_WM_HINTS,
            &[0x2, 0, 0],
        )
        .expect("set 3-u32 _MOTIF_WM_HINTS");
    harness.client_conn.flush().expect("flush");
    harness.dispatch_until(Duration::from_secs(2), |_| surface.is_decorated());

    harness
        .client_conn
        .change_property32(
            PropMode::REPLACE,
            win,
            atoms._MOTIF_WM_HINTS,
            atoms._MOTIF_WM_HINTS,
            &[],
        )
        .expect("set empty _MOTIF_WM_HINTS");
    harness.client_conn.flush().expect("flush");
    harness.dispatch_until(Duration::from_secs(2), |_| {
        surface.motif_hints() == MwmHints::default()
    });

    harness
        .client_conn
        .change_property32(
            PropMode::REPLACE,
            win,
            atoms._MOTIF_WM_HINTS,
            atoms._MOTIF_WM_HINTS,
            &[0x2, 0, 0],
        )
        .expect("re-set _MOTIF_WM_HINTS");
    harness.client_conn.flush().expect("flush");
    harness.dispatch_until(Duration::from_secs(2), |_| surface.is_decorated());

    harness
        .client_conn
        .delete_property(win, atoms._MOTIF_WM_HINTS)
        .expect("delete _MOTIF_WM_HINTS");
    harness.client_conn.flush().expect("flush");
    harness.dispatch_until(Duration::from_secs(2), |_| {
        surface.motif_hints() == MwmHints::default()
    });

    // 2. WM_PROTOCOLS resets to empty when deleted.
    harness
        .client_conn
        .change_property32(
            PropMode::REPLACE,
            win,
            atoms.WM_PROTOCOLS,
            AtomEnum::ATOM,
            &[atoms.WM_TAKE_FOCUS, atoms._NET_WM_PING],
        )
        .expect("set WM_PROTOCOLS");
    harness.client_conn.flush().expect("flush");
    harness.dispatch_until(Duration::from_secs(2), |_| {
        surface.input_model() == WmInputModel::LocallyActive
    });

    harness
        .client_conn
        .delete_property(win, atoms.WM_PROTOCOLS)
        .expect("delete WM_PROTOCOLS");
    harness.client_conn.flush().expect("flush");
    harness.dispatch_until(Duration::from_secs(2), |_| {
        surface.input_model() == WmInputModel::Passive
    });

    // 3. _NET_WM_WINDOW_OPACITY resets to None when deleted.
    harness
        .client_conn
        .change_property32(
            PropMode::REPLACE,
            win,
            atoms._NET_WM_WINDOW_OPACITY,
            AtomEnum::CARDINAL,
            &[0x8000_0000],
        )
        .expect("set _NET_WM_WINDOW_OPACITY");
    harness.client_conn.flush().expect("flush");
    harness.dispatch_until(Duration::from_secs(2), |_| surface.opacity() == Some(0x8000_0000));

    harness
        .client_conn
        .delete_property(win, atoms._NET_WM_WINDOW_OPACITY)
        .expect("delete _NET_WM_WINDOW_OPACITY");
    harness.client_conn.flush().expect("flush");
    harness.dispatch_until(Duration::from_secs(2), |_| surface.opacity().is_none());
}

#[test]
fn outgoing_incr_transfer_applies_pipe_backpressure() {
    let Some(mut harness) = TestXwmHarness::try_spawn() else {
        return;
    };

    let atoms = harness.atoms();
    let root = harness.root();
    let req_win = harness.create_test_window(root, false);
    harness.dispatch_until(Duration::from_secs(2), |s| {
        s.new_windows.iter().any(|w| w.window_id() == req_win)
    });
    harness
        .client_conn
        .change_window_attributes(
            req_win,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )
        .expect("select property change");
    harness.client_conn.flush().expect("flush");

    let payload_len: usize = 2 * 1024 * 1024;
    let payload: Vec<u8> = (0..payload_len)
        .map(|i| (i.wrapping_mul(31) & 0xFF) as u8)
        .collect();
    harness.state.outgoing_payload = Some(Arc::new(payload.clone()));

    let mime = "application/octet-stream";
    let target_atom = harness
        .client_conn
        .intern_atom(false, mime.as_bytes())
        .expect("intern mime")
        .reply()
        .expect("reply")
        .atom;
    let prop_atom = harness
        .client_conn
        .intern_atom(false, b"TEST_OUTGOING_INCR")
        .expect("intern prop")
        .reply()
        .expect("reply")
        .atom;

    let proxy_win = *harness.state.xwm.as_ref().unwrap().clipboard.window;
    harness
        .state
        .xwm
        .as_mut()
        .unwrap()
        .new_selection(SelectionTarget::Clipboard, Some(vec![mime.to_string()]))
        .expect("claim clipboard");
    harness.dispatch_until(Duration::from_secs(2), |s| {
        s.xwm.as_ref().unwrap().clipboard.owner == proxy_win
    });

    harness
        .client_conn
        .convert_selection(
            req_win,
            atoms.CLIPBOARD,
            target_atom,
            prop_atom,
            x11rb::CURRENT_TIME,
        )
        .expect("convert_selection");
    harness.client_conn.flush().expect("flush");

    // Wait for SelectionNotify announcing INCR.
    let dl = Instant::now() + Duration::from_secs(2);
    let mut got_notify = false;
    while !got_notify {
        assert!(Instant::now() < dl, "timed out waiting for SelectionNotify(INCR)");
        harness.pump(Duration::from_millis(10));
        while let Some(ev) = harness.client_conn.poll_for_event().expect("poll") {
            if let X11Event::SelectionNotify(sn) = ev {
                assert_eq!(sn.property, prop_atom);
                got_notify = true;
            }
        }
    }
    let incr_prop = harness
        .client_conn
        .get_property(false, req_win, prop_atom, AtomEnum::ANY, 0, 1)
        .expect("get INCR prop")
        .reply()
        .expect("reply");
    assert_eq!(incr_prop.type_, atoms.INCR);

    // Stall without deleting the property while the Wayland writer tries to push 2 MiB.
    // Backpressure must keep buffered source_data bounded near INCR_CHUNK_SIZE (< 2 * INCR_CHUNK_SIZE).
    harness.pump(Duration::from_millis(150));
    let buffered = harness
        .state
        .xwm
        .as_ref()
        .unwrap()
        .clipboard
        .outgoing
        .get(&req_win)
        .expect("outgoing transfer active")
        .source_data
        .len();
    assert!(
        buffered < 2 * INCR_CHUNK_SIZE,
        "expected backpressure to cap outgoing buffer below 2 * INCR_CHUNK_SIZE, got {buffered} bytes"
    );

    // Now delete the INCR marker and drain all chunks to verify full transfer completion.
    harness
        .client_conn
        .delete_property(req_win, prop_atom)
        .expect("delete INCR marker");
    harness.client_conn.flush().expect("flush");

    let mut received = Vec::with_capacity(payload_len);
    let dl = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(
            Instant::now() < dl,
            "timed out draining INCR transfer (received {} / {} bytes)",
            received.len(),
            payload_len,
        );
        harness.pump(Duration::from_millis(5));
        let mut done = false;
        while let Some(ev) = harness.client_conn.poll_for_event().expect("poll") {
            if let X11Event::PropertyNotify(pn) = ev {
                if pn.window == req_win && pn.atom == prop_atom && pn.state == Property::NEW_VALUE {
                    let chunk = harness
                        .client_conn
                        .get_property(true, req_win, prop_atom, AtomEnum::ANY, 0, 0x1fffffff)
                        .expect("get INCR chunk")
                        .reply()
                        .expect("reply");
                    harness.client_conn.flush().expect("flush");
                    if chunk.value.is_empty() {
                        done = true;
                        break;
                    }
                    received.extend_from_slice(&chunk.value);
                }
            }
        }
        if done {
            break;
        }
    }

    assert!(
        received == payload,
        "received payload mismatch (got {} bytes, expected {} bytes)",
        received.len(),
        payload.len(),
    );
    harness.dispatch_until(Duration::from_secs(2), |s| {
        s.xwm.as_ref().unwrap().clipboard.outgoing.is_empty()
    });
    harness
        .state
        .outgoing_writer
        .take()
        .expect("writer thread spawned")
        .join()
        .expect("writer thread joined cleanly");
}
