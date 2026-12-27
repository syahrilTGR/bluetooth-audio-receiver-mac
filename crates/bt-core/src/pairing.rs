use crate::hci::codec::{HciCommand, HciEvent};
use crate::types::{BdAddr, ConnHandle, DisconnectReason, LinkKey, ScanEnable};

/// Duration of the manual pairing window (60 seconds).
pub const PAIRING_WINDOW_MS: u64 = 60_000;

/// Backoff delays for active auto-reconnect retries after the initial attempt.
pub const RECONNECT_BACKOFF_MS: [u64; 4] = [2_000, 5_000, 10_000, 20_000];

const CREATE_CONN_PACKET_TYPE: u16 = 0xCC18;
const CREATE_CONN_PAGE_SCAN_REP_MODE: u8 = 0x02;
const CREATE_CONN_CLOCK_OFFSET: u16 = 0x0000;
const CREATE_CONN_ALLOW_ROLE_SWITCH: u8 = 0x01;
const ROLE_PERIPHERAL: u8 = 0x01;
const REJECT_LIMITED_RESOURCES: u8 = 0x0D;
const STATUS_PAGE_TIMEOUT: u8 = 0x04;
const STATUS_AUTH_FAILURE: u8 = 0x05;
const STATUS_PIN_OR_KEY_MISSING: u8 = 0x06;
const OPCODE_CREATE_CONNECTION: u16 = 0x0405;
const OPCODE_AUTHENTICATION_REQUESTED: u16 = 0x0411;
const OPCODE_SET_CONNECTION_ENCRYPTION: u16 = 0x0413;
const IO_CAP_NO_INPUT_NO_OUTPUT: u8 = 0x03;
const OOB_NOT_PRESENT: u8 = 0x00;
const AUTH_REQ_NO_MITM_GENERAL_BONDING: u8 = 0x04;

/// Stored Bluetooth Classic peer record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerRecord {
    pub bd_addr: BdAddr,
    pub link_key: LinkKey,
    pub key_type: u8,
    pub name: Option<String>,
}

/// Side-effect actions emitted by [`PairingManager`].
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PairingAction {
    SendCommand(HciCommand),
    PersistDevice {
        peer: PeerRecord,
        set_last_connected: bool,
    },
    RemoveDevice(BdAddr),
    SetLastConnected(BdAddr),
    StatusChanged(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ActiveConnection {
    handle: ConnHandle,
    bd_addr: BdAddr,
    encrypted: bool,
    outbound: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CancelAction {
    None,
    Pairing,
    Forget,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConnectionState {
    Idle,
    Connecting {
        bd_addr: BdAddr,
        cancel_action: CancelAction,
    },
    Connected(ActiveConnection),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PairingWindow {
    Closed,
    Open { deadline_ms: u64 },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ReconnectState {
    next_attempt_at_ms: Option<u64>,
    retries_used: usize,
    suppressed: bool,
}

fn create_connection_cmd(bd_addr: BdAddr) -> HciCommand {
    HciCommand::CreateConnection {
        bd_addr,
        packet_type: CREATE_CONN_PACKET_TYPE,
        page_scan_rep_mode: CREATE_CONN_PAGE_SCAN_REP_MODE,
        clock_offset: CREATE_CONN_CLOCK_OFFSET,
        allow_role_switch: CREATE_CONN_ALLOW_ROLE_SWITCH,
    }
}

/// Pure sans-IO pairing, security, and active auto-reconnect state machine.
pub struct PairingManager {
    known_devices: Vec<PeerRecord>,
    last_connected: Option<BdAddr>,
    connection: ConnectionState,
    pairing: PairingWindow,
    reconnect: ReconnectState,
}

impl PairingManager {
    pub fn new(known_devices: Vec<PeerRecord>, last_connected: Option<BdAddr>) -> Self {
        Self {
            known_devices,
            last_connected,
            connection: ConnectionState::Idle,
            pairing: PairingWindow::Closed,
            reconnect: ReconnectState::default(),
        }
    }

    pub fn on_controller_ready(&mut self, _now_ms: u64) -> Vec<PairingAction> {
        self.connection = ConnectionState::Idle;
        self.pairing = PairingWindow::Closed;
        self.reconnect = ReconnectState::default();

        let mut actions = Vec::new();
        if let Some(addr) = self.known_last_connected() {
            self.connection = ConnectionState::Connecting {
                bd_addr: addr,
                cancel_action: CancelAction::None,
            };
            actions.push(PairingAction::SendCommand(create_connection_cmd(addr)));
            actions.push(PairingAction::StatusChanged(format!("Reconnecting to {addr}")));
        } else {
            actions.push(PairingAction::StatusChanged(
                "Ready (locked, waiting for paired device)".to_owned(),
            ));
        }
        actions
    }

    pub fn start_pairing(&mut self, now_ms: u64) -> Vec<PairingAction> {
        self.reconnect.next_attempt_at_ms = None;
        self.reconnect.retries_used = 0;

        let mut actions = Vec::new();
        if let ConnectionState::Connecting {
            bd_addr,
            cancel_action,
        } = self.connection
        {
            if cancel_action == CancelAction::None {
                self.connection = ConnectionState::Connecting {
                    bd_addr,
                    cancel_action: CancelAction::Pairing,
                };
                actions.push(PairingAction::SendCommand(HciCommand::CreateConnectionCancel(
                    bd_addr,
                )));
            }
        }

        self.pairing = PairingWindow::Open {
            deadline_ms: now_ms.saturating_add(PAIRING_WINDOW_MS),
        };
        actions.push(PairingAction::SendCommand(HciCommand::WriteScanEnable(
            ScanEnable::InquiryAndPage,
        )));
        actions.push(PairingAction::StatusChanged("Pairing mode open (60s)".to_owned()));
        actions
    }

    pub fn cancel_pairing(&mut self) -> Vec<PairingAction> {
        if !self.is_pairing_open() {
            return Vec::new();
        }
        self.pairing = PairingWindow::Closed;
        vec![
            PairingAction::SendCommand(HciCommand::WriteScanEnable(ScanEnable::PageOnly)),
            PairingAction::StatusChanged("Pairing mode closed".to_owned()),
        ]
    }

    pub fn trigger_manual_reconnect(&mut self, _now_ms: u64) -> Vec<PairingAction> {
        self.reconnect.suppressed = false;
        self.reconnect.next_attempt_at_ms = None;
        self.reconnect.retries_used = 0;

        if !matches!(self.connection, ConnectionState::Idle) || self.is_pairing_open() {
            return Vec::new();
        }
        let Some(addr) = self.known_last_connected() else {
            return Vec::new();
        };

        self.connection = ConnectionState::Connecting {
            bd_addr: addr,
            cancel_action: CancelAction::None,
        };
        vec![
            PairingAction::SendCommand(create_connection_cmd(addr)),
            PairingAction::StatusChanged(format!("Reconnecting to {addr}")),
        ]
    }

    pub fn forget_device(&mut self, bd_addr: BdAddr) -> Vec<PairingAction> {
        self.known_devices.retain(|p| p.bd_addr != bd_addr);
        if self.last_connected == Some(bd_addr) {
            self.last_connected = None;
            self.reconnect = ReconnectState::default();
        }

        let mut actions = vec![PairingAction::RemoveDevice(bd_addr)];
        match self.connection {
            ConnectionState::Connected(conn) if conn.bd_addr == bd_addr => {
                actions.push(PairingAction::SendCommand(HciCommand::Disconnect {
                    handle: conn.handle,
                    reason: DisconnectReason::RemoteUserTerminated.to_u8(),
                }));
            }
            ConnectionState::Connecting {
                bd_addr: target,
                cancel_action,
            } if target == bd_addr => {
                self.connection = ConnectionState::Connecting {
                    bd_addr: target,
                    cancel_action: CancelAction::Forget,
                };
                if cancel_action == CancelAction::None {
                    actions.push(PairingAction::SendCommand(HciCommand::CreateConnectionCancel(
                        bd_addr,
                    )));
                }
            }
            _ => {}
        }
        actions
    }

    pub fn on_event(&mut self, ev: &HciEvent, now_ms: u64) -> Vec<PairingAction> {
        match ev {
            HciEvent::ConnectionRequest { bd_addr, .. } => self.handle_connection_request(*bd_addr),
            HciEvent::ConnectionComplete {
                status,
                handle,
                bd_addr,
                encryption_enabled,
                ..
            } => self.handle_connection_complete(
                *status,
                ConnHandle::new(handle.raw()),
                *bd_addr,
                *encryption_enabled,
                now_ms,
            ),
            HciEvent::LinkKeyRequest { bd_addr } => self.handle_link_key_request(*bd_addr),
            HciEvent::IoCapabilityRequest { bd_addr } => {
                if self.is_pairing_open() {
                    vec![PairingAction::SendCommand(
                        HciCommand::IoCapabilityRequestReply {
                            bd_addr: *bd_addr,
                            io_cap: IO_CAP_NO_INPUT_NO_OUTPUT,
                            oob_present: OOB_NOT_PRESENT,
                            auth_req: AUTH_REQ_NO_MITM_GENERAL_BONDING,
                        },
                    )]
                } else {
                    vec![
                        PairingAction::SendCommand(
                            HciCommand::IoCapabilityRequestNegativeReply {
                                bd_addr: *bd_addr,
                                reason: STATUS_AUTH_FAILURE,
                            },
                        ),
                        PairingAction::StatusChanged(format!(
                            "Rejected pairing IO capability request from {bd_addr} (locked)"
                        )),
                    ]
                }
            }
            HciEvent::UserConfirmationRequest { bd_addr, .. } => {
                let cmd = if self.is_pairing_open() {
                    HciCommand::UserConfirmationRequestReply(*bd_addr)
                } else {
                    HciCommand::UserConfirmationRequestNegativeReply(*bd_addr)
                };
                vec![PairingAction::SendCommand(cmd)]
            }
            HciEvent::LinkKeyNotification {
                bd_addr,
                link_key,
                key_type,
            } => self.handle_link_key_notification(*bd_addr, *link_key, *key_type),
            HciEvent::AuthenticationComplete { status, handle } => {
                self.handle_auth_complete(*status, ConnHandle::new(handle.raw()))
            }
            HciEvent::EncryptionChange {
                status,
                handle,
                enabled,
            } => self.handle_encryption_change(*status, ConnHandle::new(handle.raw()), *enabled),
            HciEvent::DisconnectionComplete {
                status,
                handle,
                reason,
            } => self.handle_disconnection_complete(
                *status,
                ConnHandle::new(handle.raw()),
                *reason,
                now_ms,
            ),
            HciEvent::CommandStatus { status, opcode, .. } if *status != 0x00 => {
                self.handle_command_status_error(*status, *opcode)
            }
            _ => Vec::new(),
        }
    }

    pub fn tick(&mut self, now_ms: u64) -> Vec<PairingAction> {
        let mut actions = Vec::new();

        if let PairingWindow::Open { deadline_ms } = self.pairing {
            if now_ms >= deadline_ms {
                self.pairing = PairingWindow::Closed;
                actions.push(PairingAction::SendCommand(HciCommand::WriteScanEnable(
                    ScanEnable::PageOnly,
                )));
                actions.push(PairingAction::StatusChanged(
                    "Pairing mode expired".to_owned(),
                ));
            }
        }

        if let Some(next_at) = self.reconnect.next_attempt_at_ms {
            if now_ms >= next_at {
                self.reconnect.next_attempt_at_ms = None;
                if !self.is_pairing_open()
                    && !self.reconnect.suppressed
                    && matches!(self.connection, ConnectionState::Idle)
                {
                    if let Some(addr) = self.known_last_connected() {
                        self.connection = ConnectionState::Connecting {
                            bd_addr: addr,
                            cancel_action: CancelAction::None,
                        };
                        actions.push(PairingAction::SendCommand(create_connection_cmd(addr)));
                    }
                }
            }
        }

        actions
    }

    pub fn is_pairing_open(&self) -> bool {
        matches!(self.pairing, PairingWindow::Open { .. })
    }

    pub fn active_peer(&self) -> Option<(ConnHandle, BdAddr, bool)> {
        match self.connection {
            ConnectionState::Connected(conn) => Some((conn.handle, conn.bd_addr, conn.encrypted)),
            _ => None,
        }
    }

    pub fn is_reconnect_suppressed(&self) -> bool {
        self.reconnect.suppressed
    }

    pub fn known_devices(&self) -> &[PeerRecord] {
        &self.known_devices
    }

    fn find_peer(&self, bd_addr: BdAddr) -> Option<&PeerRecord> {
        self.known_devices.iter().find(|p| p.bd_addr == bd_addr)
    }

    fn is_known(&self, bd_addr: BdAddr) -> bool {
        self.find_peer(bd_addr).is_some()
    }

    fn known_last_connected(&self) -> Option<BdAddr> {
        self.last_connected.filter(|&addr| self.is_known(addr))
    }

    fn schedule_next_reconnect(&mut self, now_ms: u64) -> bool {
        if let Some(&delay) = RECONNECT_BACKOFF_MS.get(self.reconnect.retries_used) {
            self.reconnect.retries_used += 1;
            self.reconnect.next_attempt_at_ms = Some(now_ms.saturating_add(delay));
            true
        } else {
            self.reconnect.next_attempt_at_ms = None;
            false
        }
    }

    fn handle_connection_request(&mut self, bd_addr: BdAddr) -> Vec<PairingAction> {
        if matches!(self.connection, ConnectionState::Connected(_)) {
            return vec![PairingAction::SendCommand(
                HciCommand::RejectConnectionRequest {
                    bd_addr,
                    reason: REJECT_LIMITED_RESOURCES,
                },
            )];
        }

        if self.is_known(bd_addr) || self.is_pairing_open() {
            vec![PairingAction::SendCommand(
                HciCommand::AcceptConnectionRequest {
                    bd_addr,
                    role: ROLE_PERIPHERAL,
                },
            )]
        } else {
            vec![PairingAction::SendCommand(
                HciCommand::RejectConnectionRequest {
                    bd_addr,
                    reason: REJECT_LIMITED_RESOURCES,
                },
            )]
        }
    }

    fn handle_command_status_error(&mut self, status: u8, opcode: u16) -> Vec<PairingAction> {
        match opcode {
            OPCODE_CREATE_CONNECTION => {
                if matches!(self.connection, ConnectionState::Connecting { .. }) {
                    self.connection = ConnectionState::Idle;
                    vec![PairingAction::StatusChanged(format!(
                        "CreateConnection failed (status 0x{status:02X})"
                    ))]
                } else {
                    Vec::new()
                }
            }
            OPCODE_AUTHENTICATION_REQUESTED | OPCODE_SET_CONNECTION_ENCRYPTION => {
                let mut actions = vec![PairingAction::StatusChanged(format!(
                    "Command 0x{opcode:04X} failed (status 0x{status:02X})"
                ))];
                if !self.is_pairing_open() {
                    if let ConnectionState::Connected(conn) = self.connection {
                        actions.push(PairingAction::SendCommand(HciCommand::Disconnect {
                            handle: conn.handle,
                            reason: DisconnectReason::RemoteUserTerminated.to_u8(),
                        }));
                    }
                }
                actions
            }
            _ => Vec::new(),
        }
    }

    fn handle_connection_complete(
        &mut self,
        status: u8,
        handle: ConnHandle,
        bd_addr: BdAddr,
        encryption_enabled: bool,
        now_ms: u64,
    ) -> Vec<PairingAction> {
        let connecting_cancel = match self.connection {
            ConnectionState::Connecting {
                bd_addr: target,
                cancel_action,
            } if target == bd_addr => Some(cancel_action),
            _ => None,
        };

        if status == 0x00 {
            let outbound = connecting_cancel.is_some();
            self.connection = ConnectionState::Connected(ActiveConnection {
                handle,
                bd_addr,
                encrypted: encryption_enabled,
                outbound,
            });
            self.reconnect = ReconnectState::default();

            return match connecting_cancel {
                Some(CancelAction::Forget) => vec![
                    PairingAction::SendCommand(HciCommand::Disconnect {
                        handle,
                        reason: DisconnectReason::RemoteUserTerminated.to_u8(),
                    }),
                    PairingAction::StatusChanged(format!(
                        "Disconnecting forgotten device {bd_addr}"
                    )),
                ],
                Some(CancelAction::Pairing) => {
                    if self.is_known(bd_addr) {
                        vec![PairingAction::SendCommand(
                            HciCommand::AuthenticationRequested(handle),
                        )]
                    } else {
                        vec![PairingAction::SendCommand(HciCommand::Disconnect {
                            handle,
                            reason: DisconnectReason::RemoteUserTerminated.to_u8(),
                        })]
                    }
                }
                Some(CancelAction::None) => vec![PairingAction::SendCommand(
                    HciCommand::AuthenticationRequested(handle),
                )],
                None => Vec::new(),
            };
        }

        let Some(cancel_action) = connecting_cancel else {
            return Vec::new();
        };

        self.connection = ConnectionState::Idle;
        if cancel_action == CancelAction::None
            && status == STATUS_PAGE_TIMEOUT
            && !self.is_pairing_open()
            && !self.reconnect.suppressed
            && self.known_last_connected() == Some(bd_addr)
            && !self.schedule_next_reconnect(now_ms)
        {
            return vec![PairingAction::StatusChanged(
                "Reconnect attempts exhausted; waiting in Page Scan".to_owned(),
            )];
        }

        Vec::new()
    }

    fn handle_link_key_request(&self, bd_addr: BdAddr) -> Vec<PairingAction> {
        let cmd = match self.find_peer(bd_addr) {
            Some(peer) => HciCommand::LinkKeyRequestReply {
                bd_addr,
                link_key: peer.link_key,
            },
            None => HciCommand::LinkKeyRequestNegativeReply(bd_addr),
        };
        vec![PairingAction::SendCommand(cmd)]
    }

    fn handle_link_key_notification(
        &mut self,
        bd_addr: BdAddr,
        link_key: LinkKey,
        key_type: u8,
    ) -> Vec<PairingAction> {
        let active_peer_matches = matches!(
            self.connection,
            ConnectionState::Connected(conn) if conn.bd_addr == bd_addr
        );
        if !self.is_pairing_open() && !self.is_known(bd_addr) && !active_peer_matches {
            return Vec::new();
        }

        let peer = if let Some(existing) = self.known_devices.iter_mut().find(|p| p.bd_addr == bd_addr)
        {
            existing.link_key = link_key;
            existing.key_type = key_type;
            existing.clone()
        } else {
            let record = PeerRecord {
                bd_addr,
                link_key,
                key_type,
                name: None,
            };
            self.known_devices.push(record.clone());
            record
        };

        self.last_connected = Some(bd_addr);
        let mut actions = vec![PairingAction::PersistDevice {
            peer,
            set_last_connected: true,
        }];

        if self.is_pairing_open() {
            self.pairing = PairingWindow::Closed;
            actions.push(PairingAction::SendCommand(HciCommand::WriteScanEnable(
                ScanEnable::PageOnly,
            )));
            actions.push(PairingAction::StatusChanged("Paired and locked".to_owned()));
        }

        actions
    }

    fn handle_auth_complete(&mut self, status: u8, handle: ConnHandle) -> Vec<PairingAction> {
        let ConnectionState::Connected(conn) = self.connection else {
            return Vec::new();
        };
        if conn.handle != handle {
            return Vec::new();
        }

        if status == 0x00 {
            if conn.outbound && !conn.encrypted {
                return vec![PairingAction::SendCommand(
                    HciCommand::SetConnectionEncryption {
                        handle,
                        enable: true,
                    },
                )];
            }
            return Vec::new();
        }

        if status == STATUS_AUTH_FAILURE || status == STATUS_PIN_OR_KEY_MISSING {
            self.known_devices.retain(|p| p.bd_addr != conn.bd_addr);
            if self.last_connected == Some(conn.bd_addr) {
                self.last_connected = None;
            }
            let mut actions = vec![
                PairingAction::RemoveDevice(conn.bd_addr),
                PairingAction::StatusChanged(format!(
                    "Authentication failed (status 0x{status:02X}); removed stored key for {}",
                    conn.bd_addr
                )),
            ];
            if !self.is_pairing_open() {
                actions.push(PairingAction::SendCommand(HciCommand::Disconnect {
                    handle,
                    reason: DisconnectReason::RemoteUserTerminated.to_u8(),
                }));
            }
            return actions;
        }

        Vec::new()
    }

    fn handle_encryption_change(
        &mut self,
        status: u8,
        handle: ConnHandle,
        enabled: bool,
    ) -> Vec<PairingAction> {
        if status != 0x00 {
            return Vec::new();
        }
        let ConnectionState::Connected(ref mut conn) = self.connection else {
            return Vec::new();
        };
        if conn.handle != handle {
            return Vec::new();
        }

        conn.encrypted = enabled;
        let bd_addr = conn.bd_addr;
        if enabled && self.is_known(bd_addr) {
            self.last_connected = Some(bd_addr);
            vec![PairingAction::SetLastConnected(bd_addr)]
        } else {
            Vec::new()
        }
    }

    fn handle_disconnection_complete(
        &mut self,
        status: u8,
        handle: ConnHandle,
        reason: u8,
        now_ms: u64,
    ) -> Vec<PairingAction> {
        if status != 0x00 {
            return Vec::new();
        }
        let ConnectionState::Connected(conn) = self.connection else {
            return Vec::new();
        };
        if conn.handle != handle {
            return Vec::new();
        }

        let bd_addr = conn.bd_addr;
        self.connection = ConnectionState::Idle;
        self.reconnect.next_attempt_at_ms = None;
        self.reconnect.retries_used = 0;

        match DisconnectReason::from_u8(reason) {
            DisconnectReason::RemoteUserTerminated
            | DisconnectReason::RemoteLowResources
            | DisconnectReason::RemotePowerOff => {
                self.reconnect.suppressed = true;
                vec![PairingAction::StatusChanged(
                    "Disconnected by remote device".to_owned(),
                )]
            }
            DisconnectReason::ConnectionTimeout => {
                self.reconnect.suppressed = false;
                if !self.is_pairing_open() && self.known_last_connected() == Some(bd_addr) {
                    self.schedule_next_reconnect(now_ms);
                }
                vec![PairingAction::StatusChanged(
                    "Connection timed out; retrying".to_owned(),
                )]
            }
            _ => vec![PairingAction::StatusChanged(format!(
                "Disconnected (reason 0x{reason:02X})"
            ))],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ScanEnable;

    fn peer_a() -> PeerRecord {
        PeerRecord {
            bd_addr: BdAddr::from_str_colon("AA:BB:CC:DD:EE:01").unwrap(),
            link_key: LinkKey([0x11; 16]),
            key_type: 0x04,
            name: Some("Redmi Note 14".to_owned()),
        }
    }

    fn peer_b() -> PeerRecord {
        PeerRecord {
            bd_addr: BdAddr::from_str_colon("AA:BB:CC:DD:EE:02").unwrap(),
            link_key: LinkKey([0x22; 16]),
            key_type: 0x04,
            name: Some("Other Phone".to_owned()),
        }
    }

    fn unknown_addr() -> BdAddr {
        BdAddr::from_str_colon("FF:EE:DD:CC:BB:AA").unwrap()
    }

    fn conn_req(bd_addr: BdAddr) -> HciEvent {
        HciEvent::ConnectionRequest {
            bd_addr,
            class_of_device: [0x0C, 0x02, 0x5A],
            link_type: 0x01,
        }
    }

    fn conn_complete(status: u8, handle: u16, bd_addr: BdAddr, encrypted: bool) -> HciEvent {
        HciEvent::ConnectionComplete {
            status,
            handle: ConnHandle(handle),
            bd_addr,
            link_type: 0x01,
            encryption_enabled: encrypted,
        }
    }

    fn commands(actions: &[PairingAction]) -> Vec<&HciCommand> {
        actions
            .iter()
            .filter_map(|a| match a {
                PairingAction::SendCommand(cmd) => Some(cmd),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn locked_mode_rejects_unknown_device_with_limited_resources() {
        let mut mgr = PairingManager::new(vec![peer_a()], None);
        let actions = mgr.on_event(&conn_req(unknown_addr()), 0);
        assert_eq!(
            commands(&actions),
            vec![&HciCommand::RejectConnectionRequest {
                bd_addr: unknown_addr(),
                reason: 0x0D,
            }]
        );
    }

    #[test]
    fn locked_mode_accepts_known_device_as_peripheral_and_replies_key() {
        let a = peer_a();
        let mut mgr = PairingManager::new(vec![a.clone()], None);

        let accept = mgr.on_event(&conn_req(a.bd_addr), 0);
        assert_eq!(
            commands(&accept),
            vec![&HciCommand::AcceptConnectionRequest {
                bd_addr: a.bd_addr,
                role: 0x01,
            }]
        );

        let _ = mgr.on_event(&conn_complete(0x00, 0xF042, a.bd_addr, false), 10);
        assert_eq!(
            mgr.active_peer(),
            Some((ConnHandle::new(0x0042), a.bd_addr, false))
        );

        let lk = mgr.on_event(&HciEvent::LinkKeyRequest { bd_addr: a.bd_addr }, 20);
        assert_eq!(
            commands(&lk),
            vec![&HciCommand::LinkKeyRequestReply {
                bd_addr: a.bd_addr,
                link_key: a.link_key,
            }]
        );
    }

    #[test]
    fn single_device_policy_rejects_second_known_device_when_active() {
        let a = peer_a();
        let b = peer_b();
        let mut mgr = PairingManager::new(vec![a.clone(), b.clone()], None);

        let _ = mgr.on_event(&conn_req(a.bd_addr), 0);
        let _ = mgr.on_event(&conn_complete(0x00, 0x0042, a.bd_addr, true), 10);

        let actions = mgr.on_event(&conn_req(b.bd_addr), 20);
        assert_eq!(
            commands(&actions),
            vec![&HciCommand::RejectConnectionRequest {
                bd_addr: b.bd_addr,
                reason: 0x0D,
            }]
        );
    }

    #[test]
    fn start_pairing_cancels_inflight_create_connection_before_scan_enable() {
        let a = peer_a();
        let mut mgr = PairingManager::new(vec![a.clone()], Some(a.bd_addr));

        let ready = mgr.on_controller_ready(0);
        assert_eq!(
            commands(&ready),
            vec![&HciCommand::CreateConnection {
                bd_addr: a.bd_addr,
                packet_type: 0xCC18,
                page_scan_rep_mode: 0x02,
                clock_offset: 0x0000,
                allow_role_switch: 0x01,
            }]
        );

        let actions = mgr.start_pairing(1_000);
        assert!(mgr.is_pairing_open());
        let cmds = commands(&actions);
        assert_eq!(
            cmds,
            vec![
                &HciCommand::CreateConnectionCancel(a.bd_addr),
                &HciCommand::WriteScanEnable(ScanEnable::InquiryAndPage),
            ]
        );
    }

    #[test]
    fn ssp_just_works_saves_key_and_autolocks() {
        let addr = unknown_addr();
        let new_key = LinkKey([0x99; 16]);
        let mut mgr = PairingManager::new(vec![], None);

        let start = mgr.start_pairing(1_000);
        assert!(mgr.is_pairing_open());
        assert_eq!(
            commands(&start),
            vec![&HciCommand::WriteScanEnable(ScanEnable::InquiryAndPage)]
        );

        let accept = mgr.on_event(&conn_req(addr), 1_100);
        assert_eq!(
            commands(&accept),
            vec![&HciCommand::AcceptConnectionRequest {
                bd_addr: addr,
                role: 0x01,
            }]
        );

        let io = mgr.on_event(&HciEvent::IoCapabilityRequest { bd_addr: addr }, 1_200);
        assert_eq!(
            commands(&io),
            vec![&HciCommand::IoCapabilityRequestReply {
                bd_addr: addr,
                io_cap: 0x03,
                oob_present: 0x00,
                auth_req: 0x04,
            }]
        );

        let confirm = mgr.on_event(
            &HciEvent::UserConfirmationRequest {
                bd_addr: addr,
                numeric_value: 123_456,
            },
            1_300,
        );
        assert_eq!(
            commands(&confirm),
            vec![&HciCommand::UserConfirmationRequestReply(addr)]
        );

        let notif = mgr.on_event(
            &HciEvent::LinkKeyNotification {
                bd_addr: addr,
                link_key: new_key,
                key_type: 0x04,
            },
            1_400,
        );
        assert!(!mgr.is_pairing_open());
        assert!(notif.contains(&PairingAction::PersistDevice {
            peer: PeerRecord {
                bd_addr: addr,
                link_key: new_key,
                key_type: 0x04,
                name: None,
            },
            set_last_connected: true,
        }));
        assert!(commands(&notif).contains(&&HciCommand::WriteScanEnable(ScanEnable::PageOnly)));
        assert_eq!(mgr.known_devices().len(), 1);
    }

    #[test]
    fn pairing_window_expires_after_60s_and_cancel_locks() {
        let mut mgr = PairingManager::new(vec![], None);
        let _ = mgr.start_pairing(1_000);
        assert!(mgr.is_pairing_open());

        assert!(mgr.tick(1_000 + 59_999).is_empty());
        assert!(mgr.is_pairing_open());

        let expired = mgr.tick(1_000 + 60_000);
        assert!(!mgr.is_pairing_open());
        assert_eq!(
            commands(&expired),
            vec![&HciCommand::WriteScanEnable(ScanEnable::PageOnly)]
        );

        // Cancel also locks immediately.
        let _ = mgr.start_pairing(70_000);
        assert!(mgr.is_pairing_open());
        let canceled = mgr.cancel_pairing();
        assert!(!mgr.is_pairing_open());
        assert_eq!(
            commands(&canceled),
            vec![&HciCommand::WriteScanEnable(ScanEnable::PageOnly)]
        );
    }

    #[test]
    fn repair_keeps_existing_key_until_auth_failure() {
        let a = peer_a();
        let mut mgr = PairingManager::new(vec![a.clone()], Some(a.bd_addr));

        let _ = mgr.start_pairing(1_000);
        let _ = mgr.on_event(&conn_req(a.bd_addr), 1_100);
        let _ = mgr.on_event(&conn_complete(0x00, 0xF055, a.bd_addr, false), 1_200);

        let lk = mgr.on_event(&HciEvent::LinkKeyRequest { bd_addr: a.bd_addr }, 1_300);
        assert_eq!(
            commands(&lk),
            vec![&HciCommand::LinkKeyRequestReply {
                bd_addr: a.bd_addr,
                link_key: a.link_key,
            }]
        );
        assert_eq!(mgr.known_devices().len(), 1);

        let auth_fail = mgr.on_event(
            &HciEvent::AuthenticationComplete {
                status: 0x06,
                handle: ConnHandle(0xA055),
            },
            1_400,
        );
        assert!(auth_fail.contains(&PairingAction::RemoveDevice(a.bd_addr)));
        assert!(mgr.known_devices().is_empty());
    }

    #[test]
    fn encryption_change_tracks_flag_and_forget_disconnects_active_peer() {
        let a = peer_a();
        let mut mgr = PairingManager::new(vec![a.clone()], None);

        let _ = mgr.on_event(&conn_req(a.bd_addr), 0);
        let _ = mgr.on_event(&conn_complete(0x00, 0xF042, a.bd_addr, false), 10);
        assert_eq!(
            mgr.active_peer(),
            Some((ConnHandle::new(0x0042), a.bd_addr, false))
        );

        let enc = mgr.on_event(
            &HciEvent::EncryptionChange {
                status: 0x00,
                handle: ConnHandle(0x2042),
                enabled: true,
            },
            20,
        );
        assert_eq!(
            mgr.active_peer(),
            Some((ConnHandle::new(0x0042), a.bd_addr, true))
        );
        assert!(enc.contains(&PairingAction::SetLastConnected(a.bd_addr)));

        let forgot = mgr.forget_device(a.bd_addr);
        assert!(forgot.contains(&PairingAction::RemoveDevice(a.bd_addr)));
        assert_eq!(
            commands(&forgot),
            vec![&HciCommand::Disconnect {
                handle: ConnHandle::new(0x0042),
                reason: 0x13,
            }]
        );
        assert!(mgr.known_devices().is_empty());
    }

    #[test]
    fn active_reconnect_retries_with_exact_backoff_and_stops_after_limit() {
        let a = peer_a();
        let mut mgr = PairingManager::new(vec![a.clone()], Some(a.bd_addr));
        let expected_cmd = HciCommand::CreateConnection {
            bd_addr: a.bd_addr,
            packet_type: 0xCC18,
            page_scan_rep_mode: 0x02,
            clock_offset: 0x0000,
            allow_role_switch: 0x01,
        };

        // Attempt 1 (initial)
        let actions = mgr.on_controller_ready(0);
        assert_eq!(commands(&actions), vec![&expected_cmd]);

        let mut now = 0u64;
        for delay in RECONNECT_BACKOFF_MS {
            now += 100;
            let _ = mgr.on_event(&conn_complete(0x04, 0x0000, a.bd_addr, false), now);

            // Too early by 1 ms must not retry.
            assert!(mgr.tick(now + delay - 1).is_empty());

            // Exact deadline triggers retry.
            now += delay;
            let retry = mgr.tick(now);
            assert_eq!(commands(&retry), vec![&expected_cmd]);
        }

        // 5th attempt fails -> no more retries.
        now += 100;
        let _ = mgr.on_event(&conn_complete(0x04, 0x0000, a.bd_addr, false), now);
        assert!(mgr.tick(now + 120_000).is_empty());
        assert!(!mgr.is_pairing_open());
    }

    #[test]
    fn manual_remote_disconnect_suppresses_reconnect_until_manual_trigger() {
        let a = peer_a();
        let mut mgr = PairingManager::new(vec![a.clone()], Some(a.bd_addr));
        let expected_cmd = HciCommand::CreateConnection {
            bd_addr: a.bd_addr,
            packet_type: 0xCC18,
            page_scan_rep_mode: 0x02,
            clock_offset: 0x0000,
            allow_role_switch: 0x01,
        };

        let _ = mgr.on_event(&conn_complete(0x00, 0xF042, a.bd_addr, true), 0);
        let _ = mgr.on_event(
            &HciEvent::DisconnectionComplete {
                status: 0x00,
                handle: ConnHandle(0xA042),
                reason: 0x13,
            },
            100,
        );
        assert!(mgr.is_reconnect_suppressed());
        assert!(mgr.tick(100_000).is_empty());

        // Manual reconnect clears suppression and sends CreateConnection.
        let manual = mgr.trigger_manual_reconnect(100_000);
        assert!(!mgr.is_reconnect_suppressed());
        assert_eq!(commands(&manual), vec![&expected_cmd]);

        // Now connect and lose link due to supervision timeout (0x08).
        let _ = mgr.on_event(&conn_complete(0x00, 0x0043, a.bd_addr, true), 100_500);
        let _ = mgr.on_event(
            &HciEvent::DisconnectionComplete {
                status: 0x00,
                handle: ConnHandle(0x0043),
                reason: 0x08,
            },
            101_000,
        );
        assert!(!mgr.is_reconnect_suppressed());
        assert!(mgr.tick(101_000 + RECONNECT_BACKOFF_MS[0] - 1).is_empty());
        let retry = mgr.tick(101_000 + RECONNECT_BACKOFF_MS[0]);
        assert_eq!(commands(&retry), vec![&expected_cmd]);
    }

    #[test]
    fn outbound_connection_initiates_auth_then_encryption() {
        let a = peer_a();
        let mut mgr = PairingManager::new(vec![a.clone()], Some(a.bd_addr));

        let _ = mgr.on_controller_ready(0);
        let conn = mgr.on_event(&conn_complete(0x00, 0xF077, a.bd_addr, false), 500);
        assert_eq!(
            commands(&conn),
            vec![&HciCommand::AuthenticationRequested(ConnHandle::new(0x0077))]
        );

        let auth = mgr.on_event(
            &HciEvent::AuthenticationComplete {
                status: 0x00,
                handle: ConnHandle(0xA077),
            },
            700,
        );
        assert_eq!(
            commands(&auth),
            vec![&HciCommand::SetConnectionEncryption {
                handle: ConnHandle::new(0x0077),
                enable: true,
            }]
        );
    }

    #[test]
    fn command_status_error_on_create_connection_resets_connecting_to_idle() {
        let a = peer_a();
        let mut mgr = PairingManager::new(vec![a.clone()], Some(a.bd_addr));

        let ready = mgr.on_controller_ready(0);
        assert_eq!(commands(&ready).len(), 1);

        let err = mgr.on_event(
            &HciEvent::CommandStatus {
                status: 0x0C,
                num_hci_command_packets: 1,
                opcode: 0x0405,
            },
            100,
        );
        assert!(err
            .iter()
            .any(|a| matches!(a, PairingAction::StatusChanged(_))));
        assert!(commands(&err).is_empty());

        // Subsequent manual reconnect must work (proves state is back to Idle, not wedged).
        let retry = mgr.trigger_manual_reconnect(200);
        assert_eq!(
            commands(&retry),
            vec![&HciCommand::CreateConnection {
                bd_addr: a.bd_addr,
                packet_type: 0xCC18,
                page_scan_rep_mode: 0x02,
                clock_offset: 0x0000,
                allow_role_switch: 0x01,
            }]
        );
    }

    #[test]
    fn command_status_error_on_auth_or_enc_disconnects_when_locked() {
        for opcode in [0x0411u16, 0x0413u16] {
            let a = peer_a();
            let mut mgr = PairingManager::new(vec![a.clone()], Some(a.bd_addr));
            let _ = mgr.on_controller_ready(0);
            let _ = mgr.on_event(&conn_complete(0x00, 0x0042, a.bd_addr, false), 100);

            let actions = mgr.on_event(
                &HciEvent::CommandStatus {
                    status: 0x0C,
                    num_hci_command_packets: 1,
                    opcode,
                },
                200,
            );
            assert!(actions
                .iter()
                .any(|a| matches!(a, PairingAction::StatusChanged(_))));
            assert_eq!(
                commands(&actions),
                vec![&HciCommand::Disconnect {
                    handle: ConnHandle::new(0x0042),
                    reason: 0x13,
                }]
            );
        }

        // While pairing is open, emit StatusChanged without forcing disconnect.
        let a = peer_a();
        let mut mgr = PairingManager::new(vec![a.clone()], Some(a.bd_addr));
        let _ = mgr.start_pairing(0);
        let _ = mgr.on_event(&conn_complete(0x00, 0x0042, a.bd_addr, false), 100);
        let actions = mgr.on_event(
            &HciEvent::CommandStatus {
                status: 0x0C,
                num_hci_command_packets: 1,
                opcode: 0x0411,
            },
            200,
        );
        assert!(actions
            .iter()
            .any(|a| matches!(a, PairingAction::StatusChanged(_))));
        assert!(commands(&actions).is_empty());
    }

    #[test]
    fn locked_io_capability_request_emits_negative_reply() {
        let addr = unknown_addr();
        let mut mgr = PairingManager::new(vec![], None);
        let actions = mgr.on_event(&HciEvent::IoCapabilityRequest { bd_addr: addr }, 100);
        assert_eq!(
            commands(&actions),
            vec![&HciCommand::IoCapabilityRequestNegativeReply {
                bd_addr: addr,
                reason: 0x05,
            }]
        );
        assert!(actions
            .iter()
            .any(|a| matches!(a, PairingAction::StatusChanged(_))));
    }

    #[test]
    fn forget_during_connecting_disconnects_if_connection_complete_wins_race() {
        let a = peer_a();
        let mut mgr = PairingManager::new(vec![a.clone()], Some(a.bd_addr));
        let _ = mgr.on_controller_ready(0);

        let forgot = mgr.forget_device(a.bd_addr);
        assert!(forgot.contains(&PairingAction::RemoveDevice(a.bd_addr)));
        assert_eq!(
            commands(&forgot),
            vec![&HciCommand::CreateConnectionCancel(a.bd_addr)]
        );

        // ConnectionComplete(0x00) wins the race against CreateConnectionCancel.
        let cc = mgr.on_event(&conn_complete(0x00, 0x0055, a.bd_addr, false), 200);
        assert_eq!(
            commands(&cc),
            vec![&HciCommand::Disconnect {
                handle: ConnHandle::new(0x0055),
                reason: 0x13,
            }]
        );

        // DisconnectionComplete resets to Idle.
        let _ = mgr.on_event(
            &HciEvent::DisconnectionComplete {
                status: 0x00,
                handle: ConnHandle::new(0x0055),
                reason: 0x16,
            },
            300,
        );
        assert_eq!(mgr.active_peer(), None);
    }

    #[test]
    fn cancel_pairing_race_handles_connect_and_unknown_conn_id() {
        // Case 1: known peer connects winning race against start_pairing's cancel.
        let a = peer_a();
        let mut mgr = PairingManager::new(vec![a.clone()], Some(a.bd_addr));
        let _ = mgr.on_controller_ready(0);
        let _ = mgr.start_pairing(100);

        let cc = mgr.on_event(&conn_complete(0x00, 0x0066, a.bd_addr, false), 200);
        assert_eq!(
            commands(&cc),
            vec![&HciCommand::AuthenticationRequested(ConnHandle::new(0x0066))]
        );

        // Case 2: cancel succeeds -> ConnectionComplete(0x02 Unknown Connection Identifier).
        let mut mgr2 = PairingManager::new(vec![a.clone()], Some(a.bd_addr));
        let _ = mgr2.on_controller_ready(0);
        let _ = mgr2.start_pairing(100);
        let cancel_done = mgr2.on_event(&conn_complete(0x02, 0x0000, a.bd_addr, false), 200);
        assert!(commands(&cancel_done).is_empty());

        // Cancel pairing and confirm state is cleanly Idle so manual reconnect works.
        let _ = mgr2.cancel_pairing();
        let reconnect = mgr2.trigger_manual_reconnect(300);
        assert_eq!(
            commands(&reconnect),
            vec![&HciCommand::CreateConnection {
                bd_addr: a.bd_addr,
                packet_type: 0xCC18,
                page_scan_rep_mode: 0x02,
                clock_offset: 0x0000,
                allow_role_switch: 0x01,
            }]
        );
    }

    #[test]
    fn auth_failure_when_locked_removes_key_and_disconnects() {
        let a = peer_a();
        let mut mgr = PairingManager::new(vec![a.clone()], Some(a.bd_addr));
        let _ = mgr.on_event(&conn_req(a.bd_addr), 0);
        let _ = mgr.on_event(&conn_complete(0x00, 0x0042, a.bd_addr, false), 10);

        let auth_fail = mgr.on_event(
            &HciEvent::AuthenticationComplete {
                status: 0x05,
                handle: ConnHandle::new(0x0042),
            },
            20,
        );
        assert!(auth_fail.contains(&PairingAction::RemoveDevice(a.bd_addr)));
        assert!(auth_fail
            .iter()
            .any(|a| matches!(a, PairingAction::StatusChanged(_))));
        assert_eq!(
            commands(&auth_fail),
            vec![&HciCommand::Disconnect {
                handle: ConnHandle::new(0x0042),
                reason: 0x13,
            }]
        );
        assert!(mgr.known_devices().is_empty());
    }

    #[test]
    fn delayed_encryption_change_after_forget_does_not_resurrect_last_connected() {
        let a = peer_a();
        let mut mgr = PairingManager::new(vec![a.clone()], Some(a.bd_addr));
        let _ = mgr.on_event(&conn_req(a.bd_addr), 0);
        let _ = mgr.on_event(&conn_complete(0x00, 0x0042, a.bd_addr, false), 10);
        let _ = mgr.forget_device(a.bd_addr);

        let enc = mgr.on_event(
            &HciEvent::EncryptionChange {
                status: 0x00,
                handle: ConnHandle::new(0x0042),
                enabled: true,
            },
            20,
        );
        assert!(enc.is_empty());
        assert_eq!(mgr.active_peer(), Some((ConnHandle::new(0x0042), a.bd_addr, true)));
    }

    #[test]
    fn stray_link_key_notification_when_locked_for_unknown_peer_is_ignored() {
        let a = peer_a();
        let stranger = unknown_addr();
        let mut mgr = PairingManager::new(vec![a.clone()], Some(a.bd_addr));

        let notif = mgr.on_event(
            &HciEvent::LinkKeyNotification {
                bd_addr: stranger,
                link_key: LinkKey([0x77; 16]),
                key_type: 0x04,
            },
            100,
        );
        assert!(notif.is_empty());
        assert_eq!(mgr.known_devices().len(), 1);
        assert_eq!(mgr.known_devices()[0].bd_addr, a.bd_addr);
    }
}
