use std::io::{self, BufRead};
use std::process::ExitCode;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use bt_core::hci::codec::{
    decode_event, encode_command, AclHeader, HciCommand, HciEvent, DEFAULT_COD,
};
use bt_core::hci::controller::{
    AclTxQueue, ControllerInfo, ControllerInit, HciCmdQueue, InitStatus,
};
use bt_core::pairing::{PairingAction, PairingManager, PeerRecord};
use bt_core::types::{BdAddr, DisconnectReason, LinkKey};
use bt_store::{default_store_path, DeviceStore, StoreData, StoredDevice};
use bt_usb::{UsbError, UsbRxPacket, UsbTransport};
use tracing_subscriber::EnvFilter;

const LOCAL_NAME: &str = "Syahril Mac Receiver";
const SUPPORTED_STORE_VERSION: u32 = 1;
const RX_POLL_TIMEOUT: Duration = Duration::from_millis(250);
const INIT_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, PartialEq, Eq)]
enum CliCommand {
    Pair,
    Cancel,
    Connect,
    Forget(Option<BdAddr>),
    Status,
    Help,
    Quit,
}

enum StdinEvent {
    Line(String),
    Eof,
}

enum Flow {
    Continue,
    ExitClean,
}

fn parse_cli_command(line: &str) -> Result<Option<CliCommand>, String> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }

    let mut parts = trimmed.split_whitespace();
    let verb = parts.next().unwrap_or_default().to_ascii_lowercase();
    let arg = parts.next();
    let extra = parts.next();

    if extra.is_some() {
        return Err(format!(
            "too many arguments for `{verb}` (try `help` for usage)"
        ));
    }

    match verb.as_str() {
        "pair" if arg.is_none() => Ok(Some(CliCommand::Pair)),
        "cancel" if arg.is_none() => Ok(Some(CliCommand::Cancel)),
        "connect" if arg.is_none() => Ok(Some(CliCommand::Connect)),
        "status" if arg.is_none() => Ok(Some(CliCommand::Status)),
        "help" | "?" if arg.is_none() => Ok(Some(CliCommand::Help)),
        "quit" | "exit" if arg.is_none() => Ok(Some(CliCommand::Quit)),
        "forget" => match arg {
            None => Ok(Some(CliCommand::Forget(None))),
            Some(addr_str) => BdAddr::from_str_colon(addr_str)
                .map(|addr| Some(CliCommand::Forget(Some(addr))))
                .map_err(|err| format!("{err}")),
        },
        "pair" | "cancel" | "connect" | "status" | "help" | "?" | "quit" | "exit" => {
            Err(format!("command `{verb}` does not take arguments"))
        }
        _ => Err(format!(
            "unknown command: `{trimmed}` (try: pair, cancel, connect, forget [BD_ADDR], status, help, quit)"
        )),
    }
}

fn store_to_peers(data: &StoreData) -> Result<(Vec<PeerRecord>, Option<BdAddr>), String> {
    if data.version != SUPPORTED_STORE_VERSION {
        return Err(format!(
            "unsupported devices.json version {} (expected {SUPPORTED_STORE_VERSION})",
            data.version
        ));
    }

    let mut peers = Vec::with_capacity(data.devices.len());
    for (idx, dev) in data.devices.iter().enumerate() {
        let bd_addr = BdAddr::from_str_colon(&dev.bd_addr)
            .map_err(|err| format!("devices[{idx}].bd_addr: {err}"))?;
        let link_key = LinkKey::from_hex(&dev.link_key)
            .map_err(|err| format!("devices[{idx}].link_key: {err}"))?;
        peers.push(PeerRecord {
            bd_addr,
            link_key,
            key_type: dev.key_type,
            name: dev.name.clone(),
        });
    }

    let last_connected = match data.last_connected.as_deref() {
        Some(raw) => Some(
            BdAddr::from_str_colon(raw)
                .map_err(|err| format!("last_connected: {err}"))?,
        ),
        None => None,
    };

    Ok((peers, last_connected))
}

fn addr_matches(raw: &str, target: BdAddr) -> bool {
    BdAddr::from_str_colon(raw).ok() == Some(target)
}

fn apply_store_action(data: &mut StoreData, action: &PairingAction) -> bool {
    match action {
        PairingAction::PersistDevice {
            peer,
            set_last_connected,
        } => {
            let addr_str = peer.bd_addr.to_colon_string();
            let key_hex = peer.link_key.to_hex();
            if let Some(existing) = data
                .devices
                .iter_mut()
                .find(|d| addr_matches(&d.bd_addr, peer.bd_addr))
            {
                existing.bd_addr = addr_str.clone();
                existing.link_key = key_hex;
                existing.key_type = peer.key_type;
                if let Some(name) = &peer.name {
                    existing.name = Some(name.clone());
                }
            } else {
                data.devices.push(StoredDevice {
                    bd_addr: addr_str.clone(),
                    link_key: key_hex,
                    key_type: peer.key_type,
                    name: peer.name.clone(),
                });
            }
            if *set_last_connected {
                data.last_connected = Some(addr_str);
            }
            true
        }
        PairingAction::RemoveDevice(bd_addr) => {
            let prev_len = data.devices.len();
            data.devices.retain(|d| !addr_matches(&d.bd_addr, *bd_addr));
            let removed = data.devices.len() != prev_len;

            let cleared_last = data
                .last_connected
                .as_deref()
                .is_some_and(|raw| addr_matches(raw, *bd_addr));
            if cleared_last {
                data.last_connected = None;
            }
            removed || cleared_last
        }
        PairingAction::SetLastConnected(bd_addr) => {
            let target = bd_addr.to_colon_string();
            if data.last_connected.as_deref() == Some(target.as_str()) {
                false
            } else {
                data.last_connected = Some(target);
                true
            }
        }
        PairingAction::SendCommand(_) | PairingAction::StatusChanged(_) => false,
    }
}

fn resolve_forget_target(
    known: &[PeerRecord],
    requested: Option<BdAddr>,
) -> Result<BdAddr, String> {
    match requested {
        Some(addr) => {
            if known.iter().any(|p| p.bd_addr == addr) {
                Ok(addr)
            } else {
                Err(format!("device {addr} is not in paired store"))
            }
        }
        None => match known {
            [] => Err("no paired devices to forget".to_owned()),
            [only] => Ok(only.bd_addr),
            many => {
                let list = many
                    .iter()
                    .map(|p| p.bd_addr.to_colon_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                Err(format!(
                    "multiple paired devices stored ({list}); specify `forget <BD_ADDR>`"
                ))
            }
        },
    }
}

fn command_summary(cmd: &HciCommand) -> String {
    match cmd {
        HciCommand::Reset => "Reset".to_owned(),
        HciCommand::ReadLocalVersion => "ReadLocalVersion".to_owned(),
        HciCommand::ReadBdAddr => "ReadBdAddr".to_owned(),
        HciCommand::ReadBufferSize => "ReadBufferSize".to_owned(),
        HciCommand::SetEventMask(mask) => format!("SetEventMask(0x{mask:016X})"),
        HciCommand::WriteSimplePairingMode(on) => format!("WriteSimplePairingMode({on})"),
        HciCommand::WriteLocalName(name) => format!("WriteLocalName(\"{name}\")"),
        HciCommand::WriteExtendedInquiryResponse { fec_required, .. } => {
            format!("WriteExtendedInquiryResponse(fec={fec_required})")
        }
        HciCommand::WriteClassOfDevice(cod) => {
            format!("WriteClassOfDevice({:02X}{:02X}{:02X})", cod[2], cod[1], cod[0])
        }
        HciCommand::WriteScanEnable(mode) => format!("WriteScanEnable({mode:?})"),
        HciCommand::CreateConnection { bd_addr, .. } => format!("CreateConnection({bd_addr})"),
        HciCommand::Disconnect { handle, reason } => {
            format!("Disconnect(handle=0x{:04X}, reason=0x{reason:02X})", handle.raw())
        }
        HciCommand::CreateConnectionCancel(bd_addr) => {
            format!("CreateConnectionCancel({bd_addr})")
        }
        HciCommand::AcceptConnectionRequest { bd_addr, role } => {
            format!("AcceptConnectionRequest({bd_addr}, role=0x{role:02X})")
        }
        HciCommand::RejectConnectionRequest { bd_addr, reason } => {
            format!("RejectConnectionRequest({bd_addr}, reason=0x{reason:02X})")
        }
        HciCommand::LinkKeyRequestReply { bd_addr, .. } => {
            format!("LinkKeyRequestReply({bd_addr}, link_key=[REDACTED])")
        }
        HciCommand::LinkKeyRequestNegativeReply(bd_addr) => {
            format!("LinkKeyRequestNegativeReply({bd_addr})")
        }
        HciCommand::AuthenticationRequested(handle) => {
            format!("AuthenticationRequested(handle=0x{:04X})", handle.raw())
        }
        HciCommand::SetConnectionEncryption { handle, enable } => {
            format!(
                "SetConnectionEncryption(handle=0x{:04X}, enable={enable})",
                handle.raw()
            )
        }
        HciCommand::IoCapabilityRequestReply {
            bd_addr,
            io_cap,
            oob_present,
            auth_req,
        } => format!(
            "IoCapabilityRequestReply({bd_addr}, io_cap=0x{io_cap:02X}, oob=0x{oob_present:02X}, auth_req=0x{auth_req:02X})"
        ),
        HciCommand::IoCapabilityRequestNegativeReply { bd_addr, reason } => {
            format!("IoCapabilityRequestNegativeReply({bd_addr}, reason=0x{reason:02X})")
        }
        HciCommand::UserConfirmationRequestReply(bd_addr) => {
            format!("UserConfirmationRequestReply({bd_addr})")
        }
        HciCommand::UserConfirmationRequestNegativeReply(bd_addr) => {
            format!("UserConfirmationRequestNegativeReply({bd_addr})")
        }
    }
}

fn now_ms(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn send_hci_command(usb: &UsbTransport, cmd: &HciCommand) -> Result<Flow, String> {
    let raw = encode_command(cmd);
    tracing::debug!(
        opcode = format_args!("0x{:04X}", cmd.opcode()),
        command = %command_summary(cmd),
        "sending HCI command"
    );
    match usb.send_command(&raw) {
        Ok(()) => Ok(Flow::Continue),
        Err(UsbError::Disconnected(msg)) => {
            tracing::warn!(reason = %msg, "USB dongle disconnected while sending command");
            Ok(Flow::ExitClean)
        }
        Err(err) => Err(format!(
            "failed to send HCI command {} (0x{:04X}): {err}",
            command_summary(cmd),
            cmd.opcode()
        )),
    }
}

fn run_controller_init(usb: &UsbTransport) -> Result<Option<ControllerInfo>, String> {
    let mut init = ControllerInit::new(LOCAL_NAME.to_owned(), DEFAULT_COD);
    let first_cmd = init.start();
    if matches!(send_hci_command(usb, &first_cmd)?, Flow::ExitClean) {
        return Ok(None);
    }

    let deadline = Instant::now() + INIT_TIMEOUT;
    loop {
        if Instant::now() >= deadline {
            return Err("controller initialization timed out".to_owned());
        }

        match usb.rx().recv_timeout(RX_POLL_TIMEOUT) {
            Ok(UsbRxPacket::Event(raw)) => match decode_event(&raw) {
                Ok(ev) => match init.on_event(&ev) {
                    Some(InitStatus::Pending(next_cmd)) => {
                        if matches!(send_hci_command(usb, &next_cmd)?, Flow::ExitClean) {
                            return Ok(None);
                        }
                    }
                    Some(InitStatus::Ready(info)) => return Ok(Some(info)),
                    Some(InitStatus::Failed { step, status }) => {
                        return Err(format!(
                            "controller init failed at step {step} with HCI status 0x{status:02X}"
                        ));
                    }
                    None => {
                        tracing::debug!(?ev, "ignoring event during controller init");
                    }
                },
                Err(err) => {
                    tracing::warn!(error = %err, len = raw.len(), "failed to decode HCI event during init");
                }
            },
            Ok(UsbRxPacket::Acl(raw)) => {
                tracing::debug!(bytes = raw.len(), "ignoring ACL packet during init");
            }
            Ok(UsbRxPacket::Disconnected(msg)) => {
                tracing::warn!(reason = %msg, "USB dongle disconnected during init");
                return Ok(None);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                tracing::warn!("USB event channel closed during init");
                return Ok(None);
            }
        }
    }
}

fn spawn_stdin_reader() -> mpsc::Receiver<StdinEvent> {
    let (tx, rx) = mpsc::channel();
    let _ = thread::Builder::new().name("stdin-cli".into()).spawn(move || {
        let stdin = io::stdin();
        for line_res in stdin.lock().lines() {
            match line_res {
                Ok(line) => {
                    if tx.send(StdinEvent::Line(line)).is_err() {
                        break;
                    }
                }
                Err(err) => {
                    tracing::warn!(error = %err, "stdin read error; closing CLI input");
                    break;
                }
            }
        }
        let _ = tx.send(StdinEvent::Eof);
    });
    rx
}

fn persist_store_action(
    store_data: &mut StoreData,
    action: &PairingAction,
    save_fn: impl FnOnce(&StoreData) -> Result<(), String>,
) -> Result<bool, String> {
    let mut candidate = store_data.clone();
    if !apply_store_action(&mut candidate, action) {
        return Ok(false);
    }
    save_fn(&candidate)?;
    *store_data = candidate;
    Ok(true)
}

fn drain_cmd_queue(cmd_queue: &mut HciCmdQueue, usb: &UsbTransport) -> Flow {
    while let Some(cmd) = cmd_queue.poll_tx() {
        match send_hci_command(usb, &cmd) {
            Ok(Flow::Continue) => {}
            Ok(Flow::ExitClean) => return Flow::ExitClean,
            Err(err) => {
                tracing::error!("{err}");
                return Flow::ExitClean;
            }
        }
    }
    Flow::Continue
}

fn execute_actions(
    actions: Vec<PairingAction>,
    cmd_queue: &mut HciCmdQueue,
    usb: &UsbTransport,
    store: &DeviceStore,
    store_data: &mut StoreData,
) -> Flow {
    for action in actions {
        match &action {
            PairingAction::SendCommand(cmd) => {
                cmd_queue.enqueue(cmd.clone());
                if matches!(drain_cmd_queue(cmd_queue, usb), Flow::ExitClean) {
                    return Flow::ExitClean;
                }
            }
            PairingAction::PersistDevice { peer, .. } => {
                match persist_store_action(store_data, &action, |d| {
                    store.save(d).map_err(|e| e.to_string())
                }) {
                    Ok(true) => {
                        tracing::info!(
                            bd_addr = %peer.bd_addr,
                            key_type = peer.key_type,
                            path = %store.path().display(),
                            "saved paired device (link key redacted)"
                        );
                    }
                    Ok(false) => {}
                    Err(err) => {
                        tracing::error!(
                            error = %err,
                            path = %store.path().display(),
                            bd_addr = %peer.bd_addr,
                            "failed to persist paired device"
                        );
                    }
                }
            }
            PairingAction::RemoveDevice(bd_addr) => {
                match persist_store_action(store_data, &action, |d| {
                    store.save(d).map_err(|e| e.to_string())
                }) {
                    Ok(true) => {
                        tracing::info!(
                            bd_addr = %bd_addr,
                            path = %store.path().display(),
                            "removed paired device from store"
                        );
                    }
                    Ok(false) => {}
                    Err(err) => {
                        tracing::error!(
                            error = %err,
                            path = %store.path().display(),
                            bd_addr = %bd_addr,
                            "failed to update store after removing device"
                        );
                    }
                }
            }
            PairingAction::SetLastConnected(bd_addr) => {
                if let Err(err) = persist_store_action(store_data, &action, |d| {
                    store.save(d).map_err(|e| e.to_string())
                }) {
                    tracing::error!(
                        error = %err,
                        path = %store.path().display(),
                        bd_addr = %bd_addr,
                        "failed to persist last_connected device"
                    );
                }
            }
            PairingAction::StatusChanged(msg) => {
                tracing::info!(status = %msg, "pairing status changed");
            }
        }
    }
    Flow::Continue
}

fn log_hci_event(ev: &HciEvent) {
    match ev {
        HciEvent::ConnectionRequest {
            bd_addr,
            class_of_device,
            link_type,
        } => {
            tracing::info!(
                %bd_addr,
                cod = format_args!(
                    "{:02X}{:02X}{:02X}",
                    class_of_device[2], class_of_device[1], class_of_device[0]
                ),
                link_type,
                "ConnectionRequest"
            );
        }
        HciEvent::ConnectionComplete {
            status,
            handle,
            bd_addr,
            link_type,
            encryption_enabled,
        } => {
            tracing::info!(
                status = format_args!("0x{status:02X}"),
                handle = format_args!("0x{:04X}", handle.raw()),
                %bd_addr,
                link_type,
                encrypted = encryption_enabled,
                "ConnectionComplete"
            );
        }
        HciEvent::DisconnectionComplete {
            status,
            handle,
            reason,
        } => {
            tracing::info!(
                status = format_args!("0x{status:02X}"),
                handle = format_args!("0x{:04X}", handle.raw()),
                reason = format_args!("0x{reason:02X}"),
                reason_kind = ?DisconnectReason::from_u8(*reason),
                "DisconnectionComplete"
            );
        }
        HciEvent::AuthenticationComplete { status, handle } => {
            tracing::info!(
                status = format_args!("0x{status:02X}"),
                handle = format_args!("0x{:04X}", handle.raw()),
                "AuthenticationComplete"
            );
        }
        HciEvent::EncryptionChange {
            status,
            handle,
            enabled,
        } => {
            tracing::info!(
                status = format_args!("0x{status:02X}"),
                handle = format_args!("0x{:04X}", handle.raw()),
                encrypted = enabled,
                "EncryptionChange"
            );
        }
        HciEvent::LinkKeyRequest { bd_addr } => {
            tracing::info!(%bd_addr, "LinkKeyRequest");
        }
        HciEvent::LinkKeyNotification {
            bd_addr, key_type, ..
        } => {
            tracing::info!(
                %bd_addr,
                key_type,
                "LinkKeyNotification (link key redacted)"
            );
        }
        HciEvent::IoCapabilityRequest { bd_addr } => {
            tracing::info!(%bd_addr, "IoCapabilityRequest");
        }
        HciEvent::IoCapabilityResponse {
            bd_addr,
            io_cap,
            oob_present,
            auth_req,
        } => {
            tracing::debug!(
                %bd_addr,
                io_cap = format_args!("0x{io_cap:02X}"),
                oob_present = format_args!("0x{oob_present:02X}"),
                auth_req = format_args!("0x{auth_req:02X}"),
                "IoCapabilityResponse"
            );
        }
        HciEvent::UserConfirmationRequest {
            bd_addr,
            numeric_value,
        } => {
            tracing::info!(%bd_addr, numeric_value, "UserConfirmationRequest (Just Works)");
        }
        HciEvent::SimplePairingComplete { status, bd_addr } => {
            tracing::info!(
                status = format_args!("0x{status:02X}"),
                %bd_addr,
                "SimplePairingComplete"
            );
        }
        HciEvent::CommandStatus {
            status, opcode, ..
        } if *status != 0x00 => {
            tracing::warn!(
                status = format_args!("0x{status:02X}"),
                opcode = format_args!("0x{opcode:04X}"),
                "CommandStatus error"
            );
        }
        HciEvent::CommandComplete {
            opcode,
            return_params,
            ..
        } if return_params.first().copied().unwrap_or(0x00) != 0x00 => {
            tracing::warn!(
                opcode = format_args!("0x{opcode:04X}"),
                status = format_args!("0x{:02X}", return_params[0]),
                "CommandComplete error"
            );
        }
        HciEvent::HardwareError { code } => {
            tracing::error!(code = format_args!("0x{code:02X}"), "HCI HardwareError");
        }
        HciEvent::NumberOfCompletedPackets { entries } => {
            tracing::debug!(?entries, "NumberOfCompletedPackets");
        }
        HciEvent::CommandStatus {
            status,
            num_hci_command_packets,
            opcode,
        } => {
            tracing::debug!(
                status = format_args!("0x{status:02X}"),
                credits = num_hci_command_packets,
                opcode = format_args!("0x{opcode:04X}"),
                "CommandStatus"
            );
        }
        HciEvent::CommandComplete {
            num_hci_command_packets,
            opcode,
            return_params,
        } => {
            tracing::debug!(
                credits = num_hci_command_packets,
                opcode = format_args!("0x{opcode:04X}"),
                status = format_args!("0x{:02X}", return_params.first().copied().unwrap_or(0x00)),
                "CommandComplete"
            );
        }
        HciEvent::Unknown { code, params } => {
            tracing::debug!(
                code = format_args!("0x{code:02X}"),
                len = params.len(),
                "unknown HCI event"
            );
        }
    }
}

fn log_help() {
    tracing::info!(
        "commands: pair | cancel | connect | forget [BD_ADDR] | status | help | quit"
    );
}

fn log_status(
    pairing: &PairingManager,
    store_data: &StoreData,
    acl_tx: &AclTxQueue,
    cmd_queue: &HciCmdQueue,
) {
    let active = match pairing.active_peer() {
        Some((handle, bd_addr, encrypted)) => {
            format!("connected(handle=0x{:04X}, peer={bd_addr}, encrypted={encrypted})", handle.raw())
        }
        None => "idle".to_owned(),
    };
    let known = pairing
        .known_devices()
        .iter()
        .map(|p| p.bd_addr.to_colon_string())
        .collect::<Vec<_>>();
    tracing::info!(
        pairing_open = pairing.is_pairing_open(),
        connection = %active,
        reconnect_suppressed = pairing.is_reconnect_suppressed(),
        last_connected = store_data.last_connected.as_deref().unwrap_or("none"),
        known_count = known.len(),
        known_devices = %known.join(", "),
        acl_credits = acl_tx.credits(),
        cmd_credits = cmd_queue.credits(),
        cmd_pending = cmd_queue.pending(),
        "receiver status"
    );
}

fn run() -> Result<(), String> {
    let store_path = default_store_path().map_err(|err| format!("failed to locate store: {err}"))?;
    let store = DeviceStore::open(store_path);
    let mut store_data = store.load().map_err(|err| {
        format!(
            "failed to load {} (refusing to overwrite): {err}",
            store.path().display()
        )
    })?;
    let (known_peers, last_connected) = store_to_peers(&store_data).map_err(|err| {
        format!(
            "malformed data in {} (refusing to overwrite): {err}",
            store.path().display()
        )
    })?;

    tracing::info!(
        path = %store.path().display(),
        known_devices = known_peers.len(),
        last_connected = last_connected.map(|a| a.to_colon_string()).as_deref().unwrap_or("none"),
        "loaded paired device store"
    );

    let usb = UsbTransport::open_csr_dongle()
        .map_err(|err| format!("failed to open CSR8510 dongle: {err}"))?;
    let endpoints = usb.endpoints();

    let info = match run_controller_init(&usb) {
        Ok(Some(info)) => info,
        Ok(None) => {
            usb.shutdown(false);
            return Ok(());
        }
        Err(err) => {
            usb.shutdown(false);
            return Err(err);
        }
    };

    tracing::info!(
        local_name = LOCAL_NAME,
        bd_addr = %info.bd_addr,
        hci_version = info.hci_version,
        lmp_version = info.lmp_version,
        manufacturer = format_args!("0x{:04X}", info.manufacturer),
        lmp_subversion = format_args!("0x{:04X}", info.lmp_subversion),
        acl_mtu = info.acl_mtu,
        acl_max_pkts = info.acl_max_pkts,
        event_in = format_args!("0x{:02X}", endpoints.event_in),
        acl_in = format_args!("0x{:02X}", endpoints.acl_in),
        acl_out = format_args!("0x{:02X}", endpoints.acl_out),
        "controller ready"
    );

    let mut acl_tx = AclTxQueue::new(info.acl_mtu, info.acl_max_pkts);
    let mut cmd_queue = HciCmdQueue::new();
    let mut pairing = PairingManager::new(known_peers, last_connected);
    let start = Instant::now();

    let initial_actions = pairing.on_controller_ready(now_ms(start));
    if matches!(
        execute_actions(initial_actions, &mut cmd_queue, &usb, &store, &mut store_data),
        Flow::ExitClean
    ) {
        usb.shutdown(false);
        return Ok(());
    }

    let stdin_rx = spawn_stdin_reader();
    log_help();

    loop {
        match usb.rx().recv_timeout(RX_POLL_TIMEOUT) {
            Ok(UsbRxPacket::Event(raw)) => match decode_event(&raw) {
                Ok(ev) => {
                    log_hci_event(&ev);
                    cmd_queue.on_event(&ev);
                    match &ev {
                        HciEvent::NumberOfCompletedPackets { entries } => {
                            for &(handle, count) in entries {
                                acl_tx.on_completed_packets(handle, count);
                            }
                        }
                        HciEvent::DisconnectionComplete {
                            status: 0x00,
                            handle,
                            ..
                        } => {
                            acl_tx.on_disconnect(*handle);
                        }
                        _ => {}
                    }
                    let actions = pairing.on_event(&ev, now_ms(start));
                    if matches!(
                        execute_actions(actions, &mut cmd_queue, &usb, &store, &mut store_data),
                        Flow::ExitClean
                    ) || matches!(drain_cmd_queue(&mut cmd_queue, &usb), Flow::ExitClean)
                    {
                        usb.shutdown(false);
                        return Ok(());
                    }
                }
                Err(err) => {
                    tracing::warn!(error = %err, len = raw.len(), "failed to decode HCI event");
                }
            },
            Ok(UsbRxPacket::Acl(raw)) => match AclHeader::decode(&raw) {
                Ok(hdr) => {
                    tracing::info!(
                        handle = format_args!("0x{:04X}", hdr.handle.raw()),
                        pb = ?hdr.pb,
                        len = hdr.length,
                        "ACL packet received (L2CAP deferred to M2)"
                    );
                }
                Err(err) => {
                    tracing::warn!(error = %err, bytes = raw.len(), "received malformed ACL packet");
                }
            },
            Ok(UsbRxPacket::Disconnected(msg)) => {
                tracing::warn!(reason = %msg, "USB dongle disconnected; exiting cleanly");
                usb.shutdown(false);
                return Ok(());
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                tracing::warn!("USB receiver channel closed; exiting cleanly");
                usb.shutdown(false);
                return Ok(());
            }
        }

        while let Ok(input) = stdin_rx.try_recv() {
            match input {
                StdinEvent::Eof => {
                    tracing::info!("stdin EOF received; shutting down");
                    usb.shutdown(true);
                    return Ok(());
                }
                StdinEvent::Line(line) => match parse_cli_command(&line) {
                    Ok(None) => {}
                    Ok(Some(CliCommand::Pair)) => {
                        if let Some((_, bd_addr, _)) = pairing.active_peer() {
                            tracing::info!(
                                %bd_addr,
                                "already connected to a peer; v1 is single-device — disconnect from the phone to keep its pairing, or run `forget` to delete the stored link key (requires re-pairing later)"
                            );
                        } else {
                            let actions = pairing.start_pairing(now_ms(start));
                            if matches!(
                                execute_actions(actions, &mut cmd_queue, &usb, &store, &mut store_data),
                                Flow::ExitClean
                            ) {
                                usb.shutdown(false);
                                return Ok(());
                            }
                        }
                    }
                    Ok(Some(CliCommand::Cancel)) => {
                        let actions = pairing.cancel_pairing();
                        if actions.is_empty() {
                            tracing::info!("pairing mode is not open");
                        } else if matches!(
                            execute_actions(actions, &mut cmd_queue, &usb, &store, &mut store_data),
                            Flow::ExitClean
                        ) {
                            usb.shutdown(false);
                            return Ok(());
                        }
                    }
                    Ok(Some(CliCommand::Connect)) => {
                        if pairing.is_pairing_open() {
                            tracing::info!(
                                "cannot reconnect while pairing mode is open; run `cancel` first"
                            );
                        } else if pairing.active_peer().is_some() {
                            tracing::info!("already connected to active peer");
                        } else {
                            let actions = pairing.trigger_manual_reconnect(now_ms(start));
                            if actions.is_empty() {
                                tracing::info!(
                                    "cannot start reconnect (no last-connected paired device or connection attempt already in progress)"
                                );
                            } else if matches!(
                                execute_actions(actions, &mut cmd_queue, &usb, &store, &mut store_data),
                                Flow::ExitClean
                            ) {
                                usb.shutdown(false);
                                return Ok(());
                            }
                        }
                    }
                    Ok(Some(CliCommand::Forget(requested))) => {
                        match resolve_forget_target(pairing.known_devices(), requested) {
                            Ok(addr) => {
                                let actions = pairing.forget_device(addr);
                                if matches!(
                                    execute_actions(actions, &mut cmd_queue, &usb, &store, &mut store_data),
                                    Flow::ExitClean
                                ) {
                                    usb.shutdown(false);
                                    return Ok(());
                                }
                            }
                            Err(msg) => tracing::info!("{msg}"),
                        }
                    }
                    Ok(Some(CliCommand::Status)) => {
                        log_status(&pairing, &store_data, &acl_tx, &cmd_queue);
                    }
                    Ok(Some(CliCommand::Help)) => {
                        log_help();
                    }
                    Ok(Some(CliCommand::Quit)) => {
                        tracing::info!("quit requested; shutting down");
                        usb.shutdown(true);
                        return Ok(());
                    }
                    Err(msg) => {
                        tracing::warn!("{msg}");
                    }
                },
            }
        }

        let tick_actions = pairing.tick(now_ms(start));
        if matches!(
            execute_actions(tick_actions, &mut cmd_queue, &usb, &store, &mut store_data),
            Flow::ExitClean
        ) {
            usb.shutdown(false);
            return Ok(());
        }
    }
}

fn main() -> ExitCode {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!("{err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ADDR_A: &str = "AA:BB:CC:DD:EE:01";
    const ADDR_B: &str = "AA:BB:CC:DD:EE:02";
    const KEY_A: &str = "00112233445566778899aabbccddeeff";
    const KEY_B: &str = "ffeeddccbbaa99887766554433221100";

    fn sample_store() -> StoreData {
        StoreData {
            version: 1,
            last_connected: Some(ADDR_A.to_owned()),
            devices: vec![StoredDevice {
                bd_addr: ADDR_A.to_owned(),
                link_key: KEY_A.to_owned(),
                key_type: 0x04,
                name: Some("Redmi Note 14".to_owned()),
            }],
        }
    }

    #[test]
    fn parse_cli_command_supports_all_commands_and_rejects_bad_input() {
        assert_eq!(parse_cli_command("   \n"), Ok(None));
        assert_eq!(parse_cli_command("pair"), Ok(Some(CliCommand::Pair)));
        assert_eq!(parse_cli_command(" PAIR "), Ok(Some(CliCommand::Pair)));
        assert_eq!(parse_cli_command("cancel"), Ok(Some(CliCommand::Cancel)));
        assert_eq!(parse_cli_command("connect"), Ok(Some(CliCommand::Connect)));
        assert_eq!(parse_cli_command("forget"), Ok(Some(CliCommand::Forget(None))));
        assert_eq!(
            parse_cli_command("forget aa:bb:cc:dd:ee:01"),
            Ok(Some(CliCommand::Forget(Some(
                BdAddr::from_str_colon(ADDR_A).unwrap()
            ))))
        );
        assert_eq!(parse_cli_command("status"), Ok(Some(CliCommand::Status)));
        assert_eq!(parse_cli_command("help"), Ok(Some(CliCommand::Help)));
        assert_eq!(parse_cli_command("?"), Ok(Some(CliCommand::Help)));
        assert_eq!(parse_cli_command("quit"), Ok(Some(CliCommand::Quit)));
        assert_eq!(parse_cli_command("exit"), Ok(Some(CliCommand::Quit)));

        assert!(parse_cli_command("pair extra").is_err());
        assert!(parse_cli_command("forget not-an-addr").is_err());
        assert!(parse_cli_command("forget AA:BB:CC:DD:EE:01 extra").is_err());
        assert!(parse_cli_command("bogus").is_err());
    }

    #[test]
    fn store_to_peers_converts_valid_data() {
        let data = sample_store();
        let (peers, last) = store_to_peers(&data).expect("valid store");
        assert_eq!(last, Some(BdAddr::from_str_colon(ADDR_A).unwrap()));
        assert_eq!(
            peers,
            vec![PeerRecord {
                bd_addr: BdAddr::from_str_colon(ADDR_A).unwrap(),
                link_key: LinkKey::from_hex(KEY_A).unwrap(),
                key_type: 0x04,
                name: Some("Redmi Note 14".to_owned()),
            }]
        );
    }

    #[test]
    fn store_to_peers_rejects_malformed_entries_and_bad_version() {
        let mut bad_version = sample_store();
        bad_version.version = 2;
        assert!(store_to_peers(&bad_version).is_err());

        let mut bad_addr = sample_store();
        bad_addr.devices[0].bd_addr = "INVALID".to_owned();
        assert!(store_to_peers(&bad_addr).is_err());

        let mut bad_key = sample_store();
        bad_key.devices[0].link_key = "1234".to_owned();
        assert!(store_to_peers(&bad_key).is_err());

        let mut bad_last = sample_store();
        bad_last.last_connected = Some("ZZ:ZZ:ZZ:ZZ:ZZ:ZZ".to_owned());
        assert!(store_to_peers(&bad_last).is_err());
    }

    #[test]
    fn apply_store_action_updates_devices_and_last_connected() {
        let mut data = StoreData::default();
        let addr_a = BdAddr::from_str_colon(ADDR_A).unwrap();
        let addr_b = BdAddr::from_str_colon(ADDR_B).unwrap();

        let peer_a = PeerRecord {
            bd_addr: addr_a,
            link_key: LinkKey::from_hex(KEY_A).unwrap(),
            key_type: 0x04,
            name: Some("Redmi Note 14".to_owned()),
        };
        assert!(apply_store_action(
            &mut data,
            &PairingAction::PersistDevice {
                peer: peer_a,
                set_last_connected: true,
            }
        ));
        assert_eq!(data.devices.len(), 1);
        assert_eq!(data.last_connected.as_deref(), Some(ADDR_A));

        // Re-persisting with None name preserves existing stored name.
        let peer_a_updated = PeerRecord {
            bd_addr: addr_a,
            link_key: LinkKey::from_hex(KEY_B).unwrap(),
            key_type: 0x05,
            name: None,
        };
        assert!(apply_store_action(
            &mut data,
            &PairingAction::PersistDevice {
                peer: peer_a_updated,
                set_last_connected: false,
            }
        ));
        assert_eq!(data.devices.len(), 1);
        assert_eq!(data.devices[0].link_key, KEY_B);
        assert_eq!(data.devices[0].key_type, 0x05);
        assert_eq!(data.devices[0].name.as_deref(), Some("Redmi Note 14"));

        // Setting identical last_connected is a no-op.
        assert!(!apply_store_action(
            &mut data,
            &PairingAction::SetLastConnected(addr_a)
        ));
        assert!(apply_store_action(
            &mut data,
            &PairingAction::SetLastConnected(addr_b)
        ));
        assert_eq!(data.last_connected.as_deref(), Some(ADDR_B));

        // Removing device removes matching entry and clears matching last_connected.
        assert!(apply_store_action(
            &mut data,
            &PairingAction::SetLastConnected(addr_a)
        ));
        assert!(apply_store_action(
            &mut data,
            &PairingAction::RemoveDevice(addr_a)
        ));
        assert!(data.devices.is_empty());
        assert_eq!(data.last_connected, None);

        // Removing missing device is a no-op.
        assert!(!apply_store_action(
            &mut data,
            &PairingAction::RemoveDevice(addr_a)
        ));
    }

    #[test]
    fn resolve_forget_target_handles_zero_one_many_and_explicit() {
        let addr_a = BdAddr::from_str_colon(ADDR_A).unwrap();
        let addr_b = BdAddr::from_str_colon(ADDR_B).unwrap();
        let peer_a = PeerRecord {
            bd_addr: addr_a,
            link_key: LinkKey::from_hex(KEY_A).unwrap(),
            key_type: 0x04,
            name: None,
        };
        let peer_b = PeerRecord {
            bd_addr: addr_b,
            link_key: LinkKey::from_hex(KEY_B).unwrap(),
            key_type: 0x04,
            name: None,
        };

        assert!(resolve_forget_target(&[], None).is_err());
        assert_eq!(
            resolve_forget_target(std::slice::from_ref(&peer_a), None),
            Ok(addr_a)
        );

        let multi_err = resolve_forget_target(&[peer_a.clone(), peer_b.clone()], None)
            .expect_err("must ask user to disambiguate");
        assert!(multi_err.contains(ADDR_A));
        assert!(multi_err.contains(ADDR_B));

        assert_eq!(
            resolve_forget_target(&[peer_a.clone(), peer_b], Some(addr_b)),
            Ok(addr_b)
        );
        assert!(resolve_forget_target(&[peer_a], Some(addr_b)).is_err());
    }

    #[test]
    fn persist_store_action_does_not_mutate_memory_when_save_fails() {
        let mut data = sample_store();
        let original = data.clone();
        let addr_b = BdAddr::from_str_colon(ADDR_B).unwrap();
        let action = PairingAction::PersistDevice {
            peer: PeerRecord {
                bd_addr: addr_b,
                link_key: LinkKey::from_hex(KEY_B).unwrap(),
                key_type: 0x04,
                name: Some("Second".to_owned()),
            },
            set_last_connected: true,
        };

        let err = persist_store_action(&mut data, &action, |_candidate| {
            Err("simulated disk full".to_owned())
        });
        assert!(err.is_err());
        assert_eq!(data, original);

        let ok = persist_store_action(&mut data, &action, |_candidate| Ok(()));
        assert_eq!(ok, Ok(true));
        assert_eq!(data.devices.len(), 2);
        assert_eq!(data.last_connected.as_deref(), Some(ADDR_B));
    }

    #[test]
    fn command_summary_formats_io_cap_negative_reply() {
        let addr = BdAddr::from_str_colon(ADDR_A).unwrap();
        let summary = command_summary(&HciCommand::IoCapabilityRequestNegativeReply {
            bd_addr: addr,
            reason: 0x05,
        });
        assert_eq!(
            summary,
            "IoCapabilityRequestNegativeReply(AA:BB:CC:DD:EE:01, reason=0x05)"
        );
    }
}
