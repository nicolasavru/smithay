use std::{
    collections::{HashMap, VecDeque},
    fmt,
    os::fd::{BorrowedFd, OwnedFd},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use calloop::{LoopHandle, RegistrationToken, ping};
use tracing::{debug, trace, warn};
use x11rb::{
    connection::Connection as _,
    errors::ReplyOrIdError,
    protocol::{
        xfixes::{ConnectionExt as _, SelectionEventMask},
        xproto::{
            Atom, AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, GetPropertyReply, PropMode,
            SELECTION_NOTIFY_EVENT, Screen, SelectionNotifyEvent, SelectionRequestEvent, Visualid,
            Window as X11Window, WindowClass,
        },
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};

use crate::{
    wayland::selection::SelectionTarget,
    xwayland::xwm::{Atoms, OwnedX11Window},
};

// copied from wlroots - docs say "maximum size can vary widely depending on the implementation"
// and there is no way to query the maximum size, you just get a non-descriptive `Length` error...
pub const INCR_CHUNK_SIZE: usize = 64 * 1024;

/// Maximum time an active incoming X11 -> Wayland selection transfer may stall without
/// progress before being aborted so queued transfers can proceed.
pub const INCOMING_TRANSFER_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub struct QueuedIncomingTransfer {
    pub atom: Atom,
    pub fd: OwnedFd,
}

#[derive(Debug, Clone, Copy)]
pub struct ActiveIncomingTransfer {
    pub window: X11Window,
    pub last_activity: Instant,
}

#[derive(Debug)]
pub struct XWmSelection {
    pub atom: Atom,

    pub conn: Arc<RustConnection>,
    pub atoms: Atoms,
    pub root: X11Window,
    pub root_depth: u8,
    pub root_visual: Visualid,
    pub window: OwnedX11Window,
    pub owner: X11Window,
    pub mime_types: Vec<String>,
    pub timestamp: u32,

    pub pending_transfers: Arc<Mutex<HashMap<X11Window, (OwnedX11Window, OwnedFd)>>>,
    pub incoming: HashMap<X11Window, IncomingTransfer>,
    pub outgoing: HashMap<X11Window, OutgoingTransfer>,
    pub queued_incoming: VecDeque<QueuedIncomingTransfer>,
    pub active_incoming: Option<ActiveIncomingTransfer>,
    pub incoming_timeout: Duration,
    pub timeout_ping: Option<ping::Ping>,
}

pub struct IncomingTransfer {
    pub token: Option<RegistrationToken>,
    pub window: OwnedX11Window,

    pub incr: bool,
    pub source_data: Vec<u8>,
    pub incr_done: bool,
}

impl fmt::Debug for IncomingTransfer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IncomingTransfer")
            .field("token", &self.token)
            .field("window", &self.window)
            .field("incr", &self.incr)
            .field("source_data", &self.source_data)
            .field("incr_done", &self.incr_done)
            .finish()
    }
}

impl IncomingTransfer {
    pub fn read_selection_prop(&mut self, reply: GetPropertyReply) {
        self.source_data.extend(&reply.value)
    }

    pub fn write_selection(&mut self, fd: BorrowedFd<'_>) -> std::io::Result<bool> {
        if self.source_data.is_empty() {
            return Ok(true);
        }

        let len = rustix::io::write(fd, &self.source_data)?;
        self.source_data = self.source_data.split_off(len);

        Ok(self.source_data.is_empty())
    }

    pub fn destroy<D>(mut self, handle: &LoopHandle<'_, D>) {
        if let Some(token) = self.token.take() {
            handle.remove(token);
        }
    }
}

impl Drop for IncomingTransfer {
    fn drop(&mut self) {
        if self.token.is_some() {
            tracing::warn!(
                ?self,
                "IncomingTransfer freed before being removed from EventLoop"
            );
        }
    }
}

pub struct OutgoingTransfer {
    pub conn: Arc<RustConnection>,
    pub token: Option<RegistrationToken>,

    pub incr: bool,
    pub source_data: Vec<u8>,
    pub request: SelectionRequestEvent,

    pub property_set: bool,
    pub flush_property_on_delete: bool,
    /// The final 0-byte data chunk has been sent, denoting the completion of this transfer
    pub sent_finished: bool,
}

impl fmt::Debug for OutgoingTransfer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OutgoingTransfer")
            .field("conn", &"...")
            .field("token", &self.token)
            .field("incr", &self.incr)
            .field("source_data", &self.source_data)
            .field("request", &self.request)
            .field("property_set", &self.property_set)
            .field("flush_property_on_delete", &self.flush_property_on_delete)
            .finish()
    }
}

impl OutgoingTransfer {
    pub fn flush_data(&mut self) -> Result<usize, ReplyOrIdError> {
        let len = std::cmp::min(self.source_data.len(), INCR_CHUNK_SIZE);

        if len == 0 {
            // This flush will complete the transfer
            self.sent_finished = true;
        }

        let mut data = self.source_data.split_off(len);
        std::mem::swap(&mut data, &mut self.source_data);

        self.conn.change_property8(
            PropMode::REPLACE,
            self.request.requestor,
            self.request.property,
            self.request.target,
            &data,
        )?;
        self.conn.flush()?;

        let remaining = self.source_data.len();
        self.property_set = true;
        Ok(remaining)
    }

    pub fn destroy<D>(mut self, handle: &LoopHandle<'_, D>) {
        if let Some(token) = self.token.take() {
            handle.remove(token);
        }
    }
}

impl Drop for OutgoingTransfer {
    fn drop(&mut self) {
        if self.token.is_some() {
            tracing::warn!(
                ?self,
                "OutgoingTransfer freed before being removed from EventLoop"
            );
        }
    }
}

impl XWmSelection {
    pub fn new(
        conn: &Arc<RustConnection>,
        screen: &Screen,
        atoms: &Atoms,
        atom: Atom,
        timeout_ping: Option<ping::Ping>,
    ) -> Result<Self, ReplyOrIdError> {
        let window = conn.generate_id()?;
        conn.create_window(
            screen.root_depth,
            window,
            screen.root,
            0,
            0,
            10,
            10,
            0,
            WindowClass::INPUT_OUTPUT,
            screen.root_visual,
            &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )?;

        if atom == atoms.CLIPBOARD {
            conn.set_selection_owner(window, atoms.CLIPBOARD_MANAGER, x11rb::CURRENT_TIME)?;
        }
        conn.xfixes_select_selection_input(
            window,
            atom,
            SelectionEventMask::SET_SELECTION_OWNER
                | SelectionEventMask::SELECTION_WINDOW_DESTROY
                | SelectionEventMask::SELECTION_CLIENT_CLOSE,
        )?;
        conn.flush()?;

        debug!(
            selection_window = ?window,
            ?atom,
            "Selection init",
        );

        Ok(XWmSelection {
            atom,
            conn: conn.clone(),
            atoms: *atoms,
            root: screen.root,
            root_depth: screen.root_depth,
            root_visual: screen.root_visual,
            window: OwnedX11Window::new(window, conn),
            owner: x11rb::NONE,
            mime_types: Vec::new(),
            timestamp: x11rb::CURRENT_TIME,
            pending_transfers: Arc::new(Mutex::new(HashMap::new())),
            incoming: HashMap::new(),
            outgoing: HashMap::new(),
            queued_incoming: VecDeque::new(),
            active_incoming: None,
            incoming_timeout: INCOMING_TRANSFER_TIMEOUT,
            timeout_ping,
        })
    }

    pub fn enqueue_incoming(&mut self, atom: Atom, fd: OwnedFd) -> Result<(), ReplyOrIdError> {
        if self.active_incoming.is_none() {
            self.start_incoming_transfer(atom, fd)
        } else {
            self.queued_incoming
                .push_back(QueuedIncomingTransfer { atom, fd });
            Ok(())
        }
    }

    fn start_incoming_transfer(&mut self, atom: Atom, fd: OwnedFd) -> Result<(), ReplyOrIdError> {
        let incoming_window = self.conn.generate_id()?;
        self.conn.create_window(
            self.root_depth,
            incoming_window,
            self.root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            self.root_visual,
            &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )?;
        let owned_window = OwnedX11Window::new(incoming_window, &self.conn);
        self.conn.convert_selection(
            incoming_window,
            self.atom,
            atom,
            self.atoms._WL_SELECTION,
            x11rb::CURRENT_TIME,
        )?;
        self.conn.flush()?;

        self.pending_transfers
            .lock()
            .unwrap()
            .insert(incoming_window, (owned_window, fd));
        self.active_incoming = Some(ActiveIncomingTransfer {
            window: incoming_window,
            last_activity: Instant::now(),
        });
        if let Some(ping) = &self.timeout_ping {
            ping.ping();
        }
        Ok(())
    }

    pub fn touch_incoming_activity(&mut self, window: X11Window) {
        if let Some(active) = &mut self.active_incoming {
            if active.window == window {
                active.last_activity = Instant::now();
            }
        }
    }

    pub fn finish_incoming(&mut self, window: X11Window) {
        if !self.active_incoming.is_some_and(|a| a.window == window) {
            return;
        }
        self.active_incoming = None;

        while let Some(next) = self.queued_incoming.pop_front() {
            match self.start_incoming_transfer(next.atom, next.fd) {
                Ok(()) => return,
                Err(err) => {
                    warn!(
                        ?err,
                        selection = ?self.type_(),
                        "Failed to start queued incoming selection transfer",
                    );
                }
            }
        }

        if let Some(ping) = &self.timeout_ping {
            ping.ping();
        }
    }

    pub fn incoming_deadline(&self) -> Option<Instant> {
        self.active_incoming
            .map(|active| active.last_activity + self.incoming_timeout)
    }

    pub fn expire_stalled_incoming<D>(&mut self, loop_handle: &LoopHandle<'_, D>, now: Instant) {
        let Some(active) = self.active_incoming else {
            return;
        };
        if now.saturating_duration_since(active.last_activity) < self.incoming_timeout {
            return;
        }

        warn!(
            window = active.window,
            selection = ?self.type_(),
            "Incoming X11 selection transfer stalled, aborting",
        );
        self.pending_transfers.lock().unwrap().remove(&active.window);
        if let Some(transfer) = self.incoming.remove(&active.window) {
            transfer.destroy(loop_handle);
        }
        self.finish_incoming(active.window);
    }

    pub fn window_destroyed<D>(&mut self, window: &X11Window, loop_handle: &LoopHandle<'_, D>) -> bool {
        let removed_incoming = if let Some(transfer) = self.incoming.remove(window) {
            transfer.destroy(loop_handle);
            true
        } else {
            false
        };
        let removed_outgoing = if let Some(transfer) = self.outgoing.remove(window) {
            transfer.destroy(loop_handle);
            true
        } else {
            false
        };
        let removed_pending = self.pending_transfers.lock().unwrap().remove(window).is_some();
        if removed_incoming || removed_pending {
            self.finish_incoming(*window);
        }
        removed_incoming || removed_outgoing || removed_pending
    }

    pub fn has_window(&self, window: &X11Window) -> bool {
        self.window == *window
            || self.incoming.contains_key(window)
            || self.pending_transfers.lock().unwrap().contains_key(window)
    }

    pub fn type_(&self) -> Option<SelectionTarget> {
        match self.atom {
            x if x == self.atoms.CLIPBOARD => Some(SelectionTarget::Clipboard),
            x if x == self.atoms.PRIMARY => Some(SelectionTarget::Primary),
            _ => None,
        }
    }
}

pub enum OutgoingAction {
    Done,
    DoneReading,
    WaitForReadable,
    WaitForPropertyDelete,
}

pub fn read_selection_callback(
    conn: &RustConnection,
    atoms: &Atoms,
    fd: BorrowedFd<'_>,
    transfer: &mut OutgoingTransfer,
) -> Result<OutgoingAction, ReplyOrIdError> {
    let mut buf = [0; INCR_CHUNK_SIZE];
    let len = match rustix::io::read(fd, &mut buf) {
        Ok(len) => len,
        Err(rustix::io::Errno::AGAIN | rustix::io::Errno::INTR) => {
            return Ok(OutgoingAction::WaitForReadable);
        }
        Err(_) => {
            debug!(
                requestor = transfer.request.requestor,
                "File descriptor closed, aborting transfer."
            );
            send_selection_notify_resp(conn, &transfer.request, false)?;
            return Ok(OutgoingAction::Done);
        }
    };
    trace!(
        requestor = transfer.request.requestor,
        "Transfer became readable, read {} bytes", len
    );

    transfer.source_data.extend_from_slice(&buf[..len]);
    if transfer.source_data.len() >= INCR_CHUNK_SIZE {
        if !transfer.incr {
            // start incr transfer
            trace!(
                requestor = transfer.request.requestor,
                "Transfer became incremental",
            );
            conn.change_property32(
                PropMode::REPLACE,
                transfer.request.requestor,
                transfer.request.property,
                atoms.INCR,
                &[INCR_CHUNK_SIZE as u32],
            )?;
            conn.flush()?;
            transfer.incr = true;
            transfer.property_set = true;
            transfer.flush_property_on_delete = true;
            send_selection_notify_resp(conn, &transfer.request, true)?;
        } else if transfer.property_set {
            // got more bytes, waiting for property delete
            transfer.flush_property_on_delete = true;
        } else {
            // got more bytes, property deleted
            let len = transfer.flush_data()?;
            trace!(
                requestor = transfer.request.requestor,
                "Send data chunk: {} bytes", len
            );
        }
    }

    if len == 0 {
        if transfer.incr {
            debug!("Incr transfer completed");
            if !transfer.property_set {
                let len = transfer.flush_data()?;
                trace!(
                    requestor = transfer.request.requestor,
                    "Send data chunk: {} bytes", len
                );
            }
            transfer.flush_property_on_delete = true;
            Ok(OutgoingAction::DoneReading)
        } else {
            let len = transfer.flush_data()?;
            debug!("Non-Incr transfer completed with {} bytes", len);
            send_selection_notify_resp(conn, &transfer.request, true)?;
            Ok(OutgoingAction::Done)
        }
    } else if transfer.property_set && transfer.source_data.len() >= INCR_CHUNK_SIZE {
        Ok(OutgoingAction::WaitForPropertyDelete)
    } else {
        Ok(OutgoingAction::WaitForReadable)
    } // nothing to be done, buffered the bytes
}

pub enum IncomingAction {
    Done,
    WaitForProperty,
    WaitForWritable,
}

pub fn write_selection_callback(
    fd: BorrowedFd<'_>,
    conn: &RustConnection,
    atoms: &Atoms,
    transfer: &mut IncomingTransfer,
) -> Result<IncomingAction, ReplyOrIdError> {
    match transfer.write_selection(fd) {
        Ok(true) => {
            if transfer.incr {
                conn.delete_property(*transfer.window, atoms._WL_SELECTION)?;
                conn.flush()?;
                Ok(IncomingAction::WaitForProperty)
            } else {
                debug!(?transfer, "Non-Incr Transfer complete!");
                Ok(IncomingAction::Done)
            }
        }
        Ok(false) => Ok(IncomingAction::WaitForWritable),
        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => Ok(IncomingAction::WaitForWritable),
        Err(err) => {
            warn!(?err, "Transfer errored");
            transfer.source_data.clear();
            if transfer.incr {
                // even if it failed, we still need to drain the incr transfer
                conn.delete_property(*transfer.window, atoms._WL_SELECTION)?;
                conn.flush()?;
                Ok(IncomingAction::WaitForProperty)
            } else {
                Ok(IncomingAction::Done)
            }
        }
    }
}

pub fn should_emit_cleared_selection(
    prev_owner: X11Window,
    new_owner: X11Window,
    proxy_window: X11Window,
) -> bool {
    new_owner == x11rb::NONE && prev_owner != proxy_window
}

pub fn is_selection_meta_atom(atom: Atom, atoms: &Atoms) -> bool {
    atom == atoms.TARGETS || atom == atoms.TIMESTAMP || atom == atoms.MULTIPLE || atom == atoms.SAVE_TARGETS
}

pub fn send_selection_notify_resp(
    conn: &RustConnection,
    req: &SelectionRequestEvent,
    success: bool,
) -> Result<(), ReplyOrIdError> {
    conn.send_event(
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
            property: if success {
                req.property
            } else {
                AtomEnum::NONE.into()
            },
        },
    )?;
    conn.flush()?;
    Ok(())
}
