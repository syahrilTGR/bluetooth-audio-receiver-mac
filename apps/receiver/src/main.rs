use std::collections::VecDeque;
use std::io::{self, BufRead};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use bt_audio::{AudioFormat, DecodeStats, SbcStreamDecoder, WavWriter};
use bt_core::avdtp::codec::SbcCodecInfo;
use bt_core::avdtp::media::parse_a2dp_sbc_packet;
use bt_core::avdtp::{AvdtpAction, AvdtpManager};
use bt_core::hci::codec::{decode_event, encode_command, HciCommand, HciEvent, DEFAULT_COD};
use bt_core::hci::controller::{
    AclRxReassembler, AclTxQueue, ControllerInfo, ControllerInit, HciCmdQueue, InitStatus,
};
use bt_core::l2cap::{L2capAction, L2capManager, PSM_AVDTP, PSM_SDP};
use bt_core::pairing::{PairingAction, PairingManager, PeerRecord};
use bt_core::sdp::SdpServer;
use bt_core::types::{BdAddr, ConnHandle, DisconnectReason, LinkKey};
use bt_store::{default_store_path, DeviceStore, StoreData, StoredDevice};
use bt_usb::{UsbError, UsbRxPacket, UsbTransport};
use tracing_subscriber::EnvFilter;

const LOCAL_NAME: &str = "Syahril Mac Receiver";
const SUPPORTED_STORE_VERSION: u32 = 1;
const RX_POLL_TIMEOUT: Duration = Duration::from_millis(250);
const INIT_TIMEOUT: Duration = Duration::from_secs(15);
const OPCODE_CREATE_CONNECTION: u16 = 0x0405;
const OPCODE_AUTHENTICATION_REQUESTED: u16 = 0x0411;
const OPCODE_SET_CONNECTION_ENCRYPTION: u16 = 0x0413;
const MEDIA_STATS_LOG_INTERVAL: u64 = 100;

/// Tracks whether the active ACL connection was initiated outbound by this host.
#[derive(Debug, Default)]
struct ActiveConnTracker {
    pending_outbound: Option<BdAddr>,
    active: Option<(ConnHandle, bool)>,
}

impl ActiveConnTracker {
    fn on_command_sent(&mut self, cmd: &HciCommand) {
        if let HciCommand::CreateConnection { bd_addr, .. } = cmd {
            self.pending_outbound = Some(*bd_addr);
        }
    }

    fn on_command_status_error(&mut self, opcode: u16) {
        if opcode == OPCODE_CREATE_CONNECTION {
            self.pending_outbound = None;
        }
    }

    fn on_connection_complete(&mut self, status: u8, handle: ConnHandle, bd_addr: BdAddr) {
        let outbound = if self.pending_outbound == Some(bd_addr) {
            self.pending_outbound = None;
            true
        } else {
            false
        };
        if status == 0x00 {
            self.active = Some((ConnHandle::new(handle.raw()), outbound));
        }
    }

    fn on_disconnect(&mut self, handle: ConnHandle) {
        let norm = ConnHandle::new(handle.raw());
        if matches!(self.active, Some((active_handle, _)) if active_handle == norm) {
            self.active = None;
        }
    }

    fn is_outbound(&self, handle: ConnHandle) -> bool {
        let norm = ConnHandle::new(handle.raw());
        matches!(self.active, Some((active_handle, true)) if active_handle == norm)
    }
}

fn handle_auth_complete_event(
    status: u8,
    handle: ConnHandle,
    auth: &mut AuthCoordinator,
    l2cap: &mut L2capManager,
) -> (Option<HciCommand>, Vec<L2capAction>) {
    let auth_cmd = auth.on_authentication_complete(status, handle, l2cap.is_encrypted(handle));
    let mut l2cap_actions = Vec::new();
    if status != 0x00 && !l2cap.is_encrypted(handle) {
        l2cap_actions.extend(l2cap.on_encryption_change(handle, status, false));
    }
    (auth_cmd, l2cap_actions)
}

fn format_sbc_config(config: SbcCodecInfo) -> String {
    let freq = match config.frequency_mask {
        0x08 => "16kHz",
        0x04 => "32kHz",
        0x02 => "44.1kHz",
        0x01 => "48kHz",
        _ => "unknownHz",
    };
    let ch = match config.channel_mode_mask {
        0x08 => "Mono",
        0x04 => "DualChannel",
        0x02 => "Stereo",
        0x01 => "JointStereo",
        _ => "unknownCh",
    };
    let blocks = match config.block_len_mask {
        0x08 => "4blk",
        0x04 => "8blk",
        0x02 => "12blk",
        0x01 => "16blk",
        _ => "unknownBlk",
    };
    let subbands = match config.subbands_mask {
        0x02 => "4sb",
        0x01 => "8sb",
        _ => "unknownSb",
    };
    let alloc = match config.allocation_mask {
        0x02 => "SNR",
        0x01 => "Loudness",
        _ => "unknownAlloc",
    };
    format!(
        "{freq} {ch} {blocks} {subbands} {alloc} bp={}..{}",
        config.min_bitpool, config.max_bitpool
    )
}

fn rotated_wav_path(base: &Path, format: AudioFormat, segment_index: u32) -> PathBuf {
    let stem = base
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("recording");
    let ext = base
        .extension()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("wav");
    let filename = format!(
        "{stem}-{}hz-{}ch-{segment_index}.{ext}",
        format.sample_rate, format.channels
    );
    match base.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(filename),
        _ => PathBuf::from(filename),
    }
}

struct MediaRecorder {
    decoder: SbcStreamDecoder,
    base_wav_path: Option<PathBuf>,
    writer: Option<WavWriter>,
    current_format: Option<AudioFormat>,
    segment_index: u32,
    packets_received: u64,
    packets_since_log: u64,
    parse_errors: u64,
    decode_errors: u64,
    writer_failed: bool,
    pcm_buf: Vec<i16>,
}

impl MediaRecorder {
    fn new(base_wav_path: Option<PathBuf>) -> Self {
        Self {
            decoder: SbcStreamDecoder::new(),
            base_wav_path,
            writer: None,
            current_format: None,
            segment_index: 0,
            packets_received: 0,
            packets_since_log: 0,
            parse_errors: 0,
            decode_errors: 0,
            writer_failed: false,
            pcm_buf: Vec::new(),
        }
    }

    fn set_wav_path(&mut self, path: Option<PathBuf>) {
        self.finalize_writer();
        self.base_wav_path = path;
        self.current_format = None;
        self.segment_index = 0;
        self.writer_failed = false;
    }

    fn active_wav_path(&self) -> Option<&Path> {
        self.writer
            .as_ref()
            .map(WavWriter::path)
            .or(self.base_wav_path.as_deref())
    }

    fn stats(&self) -> DecodeStats {
        self.decoder.stats()
    }

    fn ensure_writer(&mut self, format: AudioFormat) {
        if self.base_wav_path.is_none() {
            return;
        }
        if self.current_format == Some(format) && (self.writer.is_some() || self.writer_failed) {
            return;
        }
        if self.current_format != Some(format) {
            self.finalize_writer();
            self.writer_failed = false;
            self.current_format = Some(format);
        }
        if self.writer_failed || self.writer.is_some() {
            return;
        }

        let Some(base) = self.base_wav_path.as_deref() else {
            return;
        };
        let target_path = if self.segment_index == 0 {
            base.to_path_buf()
        } else {
            rotated_wav_path(base, format, self.segment_index)
        };
        self.segment_index = self.segment_index.saturating_add(1);

        match WavWriter::create(&target_path, format) {
            Ok(writer) => {
                tracing::info!(
                    path = %writer.path().display(),
                    sample_rate = format.sample_rate,
                    channels = format.channels,
                    "opened WAV recording file"
                );
                self.writer = Some(writer);
            }
            Err(err) => {
                tracing::error!(
                    error = %err,
                    path = %target_path.display(),
                    "failed to create WAV recording file"
                );
                self.writer_failed = true;
            }
        }
    }

    fn finalize_writer(&mut self) {
        if let Some(writer) = self.writer.take() {
            let path = writer.path().to_path_buf();
            let format = writer.format();
            match writer.finalize() {
                Ok(samples) => {
                    tracing::info!(
                        path = %path.display(),
                        sample_rate = format.sample_rate,
                        channels = format.channels,
                        samples,
                        "finalized WAV recording file"
                    );
                }
                Err(err) => {
                    tracing::error!(
                        error = %err,
                        path = %path.display(),
                        "failed to finalize WAV recording file"
                    );
                }
            }
        }
    }

    fn on_media_packet(&mut self, payload: &[u8]) {
        self.packets_received = self.packets_received.saturating_add(1);
        self.packets_since_log = self.packets_since_log.saturating_add(1);

        let packet = match parse_a2dp_sbc_packet(payload) {
            Ok(packet) => packet,
            Err(err) => {
                self.parse_errors = self.parse_errors.saturating_add(1);
                self.decoder.record_drop(1);
                tracing::warn!(error = %err, len = payload.len(), "failed to parse RTP/SBC media packet");
                self.maybe_log_stats();
                return;
            }
        };

        for frame in packet.frames {
            self.pcm_buf.clear();
            match self.decoder.decode_frame(frame, &mut self.pcm_buf) {
                Ok(format) => {
                    if self.base_wav_path.is_some() {
                        self.ensure_writer(format);
                        if let Some(writer) = self.writer.as_mut() {
                            if let Err(err) = writer.write_samples(&self.pcm_buf) {
                                let path = writer.path().to_path_buf();
                                tracing::error!(
                                    error = %err,
                                    path = %path.display(),
                                    "failed to write PCM samples to WAV; closing file"
                                );
                                self.finalize_writer();
                                self.writer_failed = true;
                            }
                        }
                    } else {
                        self.current_format = Some(format);
                    }
                }
                Err(err) => {
                    self.decode_errors = self.decode_errors.saturating_add(1);
                    tracing::warn!(error = %err, len = frame.len(), "failed to decode SBC frame");
                }
            }
        }

        self.maybe_log_stats();
    }

    fn maybe_log_stats(&mut self) {
        if self.packets_since_log >= MEDIA_STATS_LOG_INTERVAL {
            self.packets_since_log = 0;
            let stats = self.decoder.stats();
            let format = match self.current_format {
                Some(fmt) => format!("{}Hz/{}ch", fmt.sample_rate, fmt.channels),
                None => "none".to_owned(),
            };
            let wav_path = self
                .active_wav_path()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "none".to_owned());
            tracing::info!(
                packets = self.packets_received,
                frames_decoded = stats.frames_decoded,
                frames_dropped = stats.frames_dropped,
                samples_produced = stats.samples_produced,
                parse_errors = self.parse_errors,
                decode_errors = self.decode_errors,
                format = %format,
                wav_path = %wav_path,
                "AVDTP media stats"
            );
        }
    }

    fn on_stream_stopped(&mut self) {
        self.decoder.reset();
        self.finalize_writer();
        self.current_format = None;
        self.packets_since_log = 0;
        self.writer_failed = false;
    }

    fn finish(&mut self) {
        self.on_stream_stopped();
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct CliArgs {
    wav_path: Option<PathBuf>,
}

fn parse_args<I, S>(args: I) -> Result<CliArgs, String>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut iter = args.into_iter().map(Into::into);
    let mut wav_path = None;

    while let Some(arg) = iter.next() {
        if arg == "--wav" {
            let path = iter
                .next()
                .ok_or_else(|| "missing path argument after --wav".to_owned())?;
            if path.is_empty() {
                return Err("WAV path after --wav must not be empty".to_owned());
            }
            if wav_path.is_some() {
                return Err("--wav specified more than once".to_owned());
            }
            wav_path = Some(PathBuf::from(path));
        } else if let Some(path) = arg.strip_prefix("--wav=") {
            if path.is_empty() {
                return Err("WAV path in --wav=<path> must not be empty".to_owned());
            }
            if wav_path.is_some() {
                return Err("--wav specified more than once".to_owned());
            }
            wav_path = Some(PathBuf::from(path));
        } else {
            return Err(format!(
                "unknown argument: `{arg}` (supported: --wav <path>)"
            ));
        }
    }

    Ok(CliArgs { wav_path })
}

/// Tracks in-flight link authentication/encryption so `L2capAction::RequestEncryption`
/// deduplicates against outbound `PairingManager` auth and triggers `SetConnectionEncryption`
/// for inbound connections (where `PairingManager::handle_auth_complete` stays silent).
#[derive(Debug, Default)]
struct AuthCoordinator {
    auth_in_flight: Option<ConnHandle>,
    l2cap_requested_auth: Option<ConnHandle>,
}

impl AuthCoordinator {
    fn on_command_sent(&mut self, cmd: &HciCommand) {
        match cmd {
            HciCommand::AuthenticationRequested(handle)
            | HciCommand::SetConnectionEncryption {
                handle,
                enable: true,
            } => {
                self.auth_in_flight = Some(ConnHandle::new(handle.raw()));
            }
            _ => {}
        }
    }

    fn on_l2cap_request_encryption(
        &mut self,
        handle: ConnHandle,
        l2cap: &L2capManager,
        pairing: &PairingManager,
    ) -> Option<HciCommand> {
        let norm = ConnHandle::new(handle.raw());
        if l2cap.is_encrypted(norm) {
            return None;
        }
        let matches_active = pairing
            .active_peer()
            .is_some_and(|(active, _, _)| ConnHandle::new(active.raw()) == norm);
        if !matches_active || self.auth_in_flight == Some(norm) {
            return None;
        }
        self.auth_in_flight = Some(norm);
        self.l2cap_requested_auth = Some(norm);
        Some(HciCommand::AuthenticationRequested(norm))
    }

    fn on_authentication_complete(
        &mut self,
        status: u8,
        handle: ConnHandle,
        l2cap_encrypted: bool,
    ) -> Option<HciCommand> {
        let norm = ConnHandle::new(handle.raw());
        if self.auth_in_flight == Some(norm) {
            self.auth_in_flight = None;
        }
        let l2cap_initiated = self.l2cap_requested_auth == Some(norm);
        if l2cap_initiated {
            self.l2cap_requested_auth = None;
        }
        if status == 0x00 && l2cap_initiated && !l2cap_encrypted {
            Some(HciCommand::SetConnectionEncryption {
                handle: norm,
                enable: true,
            })
        } else {
            None
        }
    }

    fn on_encryption_change(&mut self, handle: ConnHandle) {
        let norm = ConnHandle::new(handle.raw());
        if self.auth_in_flight == Some(norm) {
            self.auth_in_flight = None;
        }
        if self.l2cap_requested_auth == Some(norm) {
            self.l2cap_requested_auth = None;
        }
    }

    fn on_disconnect(&mut self, handle: ConnHandle) {
        self.on_encryption_change(handle);
    }

    fn on_command_status_error(&mut self, opcode: u16) {
        if opcode == OPCODE_AUTHENTICATION_REQUESTED || opcode == OPCODE_SET_CONNECTION_ENCRYPTION {
            self.auth_in_flight = None;
            self.l2cap_requested_auth = None;
        }
    }
}

#[cfg(test)]
fn format_hex_prefix(bytes: &[u8], max_bytes: usize) -> String {
    bytes
        .iter()
        .take(max_bytes)
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn handle_sdp_channel_data(
    l2cap: &L2capManager,
    sdp: &SdpServer,
    acl_tx: &mut AclTxQueue,
    handle: ConnHandle,
    local_cid: u16,
    peer_mtu: u16,
    payload: &[u8],
) -> bool {
    let resp = sdp.handle_pdu(payload, peer_mtu);
    if let Some(wrapped) = l2cap.send_channel_data(handle, local_cid, &resp) {
        acl_tx.enqueue_l2cap_pdu(handle, &wrapped);
        true
    } else {
        false
    }
}

fn handle_acl_disconnect(
    handle: ConnHandle,
    auth: &mut AuthCoordinator,
    acl_tx: &mut AclTxQueue,
    acl_rx: &mut AclRxReassembler,
    l2cap: &mut L2capManager,
) -> Vec<L2capAction> {
    let norm = ConnHandle::new(handle.raw());
    auth.on_disconnect(norm);
    acl_tx.on_disconnect(norm);
    acl_rx.on_disconnect(norm);
    l2cap.on_disconnect(norm)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CliCommand {
    Pair,
    Cancel,
    Connect,
    Forget(Option<BdAddr>),
    WavStart(PathBuf),
    WavStop,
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
        "wav" => match arg {
            None => Err("usage: wav <path> | wav stop".to_owned()),
            Some(s) if s.eq_ignore_ascii_case("stop") => Ok(Some(CliCommand::WavStop)),
            Some(path) => Ok(Some(CliCommand::WavStart(PathBuf::from(path)))),
        },
        "pair" | "cancel" | "connect" | "status" | "help" | "?" | "quit" | "exit" => {
            Err(format!("command `{verb}` does not take arguments"))
        }
        _ => Err(format!(
            "unknown command: `{trimmed}` (try: pair, cancel, connect, forget [BD_ADDR], wav <path|stop>, status, help, quit)"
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

fn drain_acl_tx(acl_tx: &mut AclTxQueue, usb: &UsbTransport) -> Flow {
    while let Some(frag) = acl_tx.poll_tx() {
        match usb.send_acl(&frag) {
            Ok(()) => {}
            Err(UsbError::Disconnected(msg)) => {
                tracing::warn!(reason = %msg, "USB dongle disconnected while sending ACL packet");
                return Flow::ExitClean;
            }
            Err(err) => {
                tracing::error!(error = %err, bytes = frag.len(), "failed to send ACL packet");
                return Flow::ExitClean;
            }
        }
    }
    Flow::Continue
}

enum PendingAction {
    L2cap(L2capAction),
    Avdtp(AvdtpAction),
}

#[allow(clippy::too_many_arguments)]
fn process_actions(
    initial_l2cap: Vec<L2capAction>,
    initial_avdtp: Vec<AvdtpAction>,
    l2cap: &mut L2capManager,
    avdtp: &mut AvdtpManager,
    sdp: &SdpServer,
    pairing: &PairingManager,
    auth: &mut AuthCoordinator,
    media_recorder: &mut MediaRecorder,
    acl_tx: &mut AclTxQueue,
    cmd_queue: &mut HciCmdQueue,
    usb: &UsbTransport,
    now: u64,
) -> Flow {
    let mut queue = VecDeque::with_capacity(initial_l2cap.len() + initial_avdtp.len());
    queue.extend(initial_l2cap.into_iter().map(PendingAction::L2cap));
    queue.extend(initial_avdtp.into_iter().map(PendingAction::Avdtp));

    while let Some(item) = queue.pop_front() {
        match item {
            PendingAction::L2cap(action) => match action {
                L2capAction::SendPdu { handle, pdu } => {
                    acl_tx.enqueue_l2cap_pdu(handle, &pdu);
                    if matches!(drain_acl_tx(acl_tx, usb), Flow::ExitClean) {
                        return Flow::ExitClean;
                    }
                }
                L2capAction::RequestEncryption { handle } => {
                    if let Some(cmd) = auth.on_l2cap_request_encryption(handle, l2cap, pairing) {
                        cmd_queue.enqueue(cmd);
                        if matches!(drain_cmd_queue(cmd_queue, usb), Flow::ExitClean) {
                            return Flow::ExitClean;
                        }
                    }
                }
                L2capAction::ChannelOpened {
                    handle,
                    psm,
                    local_cid,
                    remote_cid,
                    peer_mtu,
                } => {
                    tracing::info!(
                        handle = format_args!("0x{:04X}", handle.raw()),
                        psm = format_args!("0x{psm:04X}"),
                        local_cid = format_args!("0x{local_cid:04X}"),
                        remote_cid = format_args!("0x{remote_cid:04X}"),
                        peer_mtu,
                        "L2CAP channel opened"
                    );
                    if psm == PSM_AVDTP {
                        queue.extend(
                            avdtp
                                .on_channel_opened(handle, local_cid, now)
                                .into_iter()
                                .map(PendingAction::Avdtp),
                        );
                    }
                }
                L2capAction::ChannelOpenFailed {
                    handle,
                    psm,
                    local_cid,
                    result,
                } => {
                    tracing::warn!(
                        handle = format_args!("0x{:04X}", handle.raw()),
                        psm = format_args!("0x{psm:04X}"),
                        local_cid = format_args!("0x{local_cid:04X}"),
                        ?result,
                        "L2CAP channel open failed"
                    );
                    if psm == PSM_AVDTP {
                        queue.extend(
                            avdtp
                                .on_channel_open_failed(handle, local_cid)
                                .into_iter()
                                .map(PendingAction::Avdtp),
                        );
                    }
                }
                L2capAction::ChannelData {
                    handle,
                    psm: PSM_SDP,
                    local_cid,
                    peer_mtu,
                    payload,
                } => {
                    if handle_sdp_channel_data(
                        l2cap, sdp, acl_tx, handle, local_cid, peer_mtu, &payload,
                    ) {
                        if matches!(drain_acl_tx(acl_tx, usb), Flow::ExitClean) {
                            return Flow::ExitClean;
                        }
                    } else {
                        tracing::warn!(
                            handle = format_args!("0x{:04X}", handle.raw()),
                            local_cid = format_args!("0x{local_cid:04X}"),
                            "dropped SDP response: L2CAP channel no longer open"
                        );
                    }
                }
                L2capAction::ChannelData {
                    handle,
                    psm: PSM_AVDTP,
                    local_cid,
                    payload,
                    ..
                } => {
                    queue.extend(
                        avdtp
                            .on_channel_data(handle, local_cid, &payload)
                            .into_iter()
                            .map(PendingAction::Avdtp),
                    );
                }
                L2capAction::ChannelData {
                    handle,
                    psm,
                    local_cid,
                    payload,
                    ..
                } => {
                    tracing::debug!(
                        handle = format_args!("0x{:04X}", handle.raw()),
                        psm = format_args!("0x{psm:04X}"),
                        local_cid = format_args!("0x{local_cid:04X}"),
                        len = payload.len(),
                        "L2CAP payload received on unhandled PSM"
                    );
                }
                L2capAction::ChannelClosed {
                    handle,
                    psm,
                    local_cid,
                } => {
                    tracing::info!(
                        handle = format_args!("0x{:04X}", handle.raw()),
                        psm = format_args!("0x{psm:04X}"),
                        local_cid = format_args!("0x{local_cid:04X}"),
                        "L2CAP channel closed"
                    );
                    if psm == PSM_AVDTP {
                        queue.extend(
                            avdtp
                                .on_channel_closed(handle, local_cid)
                                .into_iter()
                                .map(PendingAction::Avdtp),
                        );
                    }
                }
                L2capAction::StatusChanged(msg) => {
                    tracing::info!(status = %msg, "L2CAP status changed");
                }
            },
            PendingAction::Avdtp(action) => match action {
                AvdtpAction::SendSignaling {
                    handle,
                    local_cid,
                    payload,
                } => {
                    if let Some(wrapped) = l2cap.send_channel_data(handle, local_cid, &payload) {
                        acl_tx.enqueue_l2cap_pdu(handle, &wrapped);
                        if matches!(drain_acl_tx(acl_tx, usb), Flow::ExitClean) {
                            return Flow::ExitClean;
                        }
                    } else {
                        tracing::warn!(
                            handle = format_args!("0x{:04X}", handle.raw()),
                            local_cid = format_args!("0x{local_cid:04X}"),
                            "dropped AVDTP signaling PDU: L2CAP channel no longer open"
                        );
                    }
                }
                AvdtpAction::OpenL2capChannel { handle, psm } => {
                    tracing::info!(
                        handle = format_args!("0x{:04X}", handle.raw()),
                        psm = format_args!("0x{psm:04X}"),
                        "AVDTP requesting outbound L2CAP channel"
                    );
                    queue.extend(
                        l2cap
                            .open_channel(handle, psm)
                            .into_iter()
                            .map(PendingAction::L2cap),
                    );
                }
                AvdtpAction::CloseL2capChannel { handle, local_cid } => {
                    tracing::info!(
                        handle = format_args!("0x{:04X}", handle.raw()),
                        local_cid = format_args!("0x{local_cid:04X}"),
                        "AVDTP closing L2CAP channel"
                    );
                    queue.extend(
                        l2cap
                            .close_channel(handle, local_cid)
                            .into_iter()
                            .map(PendingAction::L2cap),
                    );
                }
                AvdtpAction::StreamConfigured { handle, config } => {
                    tracing::info!(
                        handle = format_args!("0x{:04X}", handle.raw()),
                        sbc = %format_sbc_config(config),
                        "AVDTP stream configured"
                    );
                }
                AvdtpAction::StreamStarted { handle, config } => {
                    tracing::info!(
                        handle = format_args!("0x{:04X}", handle.raw()),
                        sbc = %format_sbc_config(config),
                        "AVDTP stream started"
                    );
                }
                AvdtpAction::StreamSuspended { handle } => {
                    tracing::info!(
                        handle = format_args!("0x{:04X}", handle.raw()),
                        "AVDTP stream suspended"
                    );
                    media_recorder.on_stream_stopped();
                }
                AvdtpAction::StreamClosed { handle } => {
                    tracing::info!(
                        handle = format_args!("0x{:04X}", handle.raw()),
                        "AVDTP stream closed"
                    );
                    media_recorder.on_stream_stopped();
                }
                AvdtpAction::MediaPacket { payload, .. } => {
                    media_recorder.on_media_packet(&payload);
                }
                AvdtpAction::StatusChanged(msg) => {
                    tracing::info!(status = %msg, "AVDTP status changed");
                }
            },
        }
    }
    Flow::Continue
}

#[allow(clippy::too_many_arguments)]
fn execute_actions(
    actions: Vec<PairingAction>,
    cmd_queue: &mut HciCmdQueue,
    auth: &mut AuthCoordinator,
    active_conn: &mut ActiveConnTracker,
    usb: &UsbTransport,
    store: &DeviceStore,
    store_data: &mut StoreData,
) -> Flow {
    for action in actions {
        match &action {
            PairingAction::SendCommand(cmd) => {
                auth.on_command_sent(cmd);
                active_conn.on_command_sent(cmd);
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
        "commands: pair | cancel | connect | forget [BD_ADDR] | wav <path|stop> | status | help | quit"
    );
}

fn log_status(
    pairing: &PairingManager,
    avdtp: &AvdtpManager,
    media_recorder: &MediaRecorder,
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
    let (avdtp_state, sbc_params) = match pairing.active_peer() {
        Some((handle, _, _)) => (
            format!("{:?}", avdtp.sep_state(handle)),
            avdtp
                .active_config(handle)
                .map(format_sbc_config)
                .unwrap_or_else(|| "none".to_owned()),
        ),
        None => ("Idle".to_owned(), "none".to_owned()),
    };
    let stats = media_recorder.stats();
    let wav_path = media_recorder
        .active_wav_path()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "none".to_owned());
    let known = pairing
        .known_devices()
        .iter()
        .map(|p| p.bd_addr.to_colon_string())
        .collect::<Vec<_>>();
    tracing::info!(
        pairing_open = pairing.is_pairing_open(),
        connection = %active,
        avdtp_state = %avdtp_state,
        sbc_params = %sbc_params,
        frames_decoded = stats.frames_decoded,
        frames_dropped = stats.frames_dropped,
        wav_path = %wav_path,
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

fn run(args: CliArgs) -> Result<(), String> {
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
        wav_path = args.wav_path.as_ref().map(|p| p.display().to_string()).as_deref().unwrap_or("none"),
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
    let mut acl_rx = AclRxReassembler::new();
    let mut cmd_queue = HciCmdQueue::new();
    let mut auth = AuthCoordinator::default();
    let mut active_conn = ActiveConnTracker::default();
    let mut pairing = PairingManager::new(known_peers, last_connected);
    let mut l2cap = L2capManager::new();
    let mut avdtp = AvdtpManager::new();
    let mut media_recorder = MediaRecorder::new(args.wav_path);
    let sdp = SdpServer::default_a2dp_sink();
    let start = Instant::now();

    let initial_actions = pairing.on_controller_ready(now_ms(start));
    if matches!(
        execute_actions(
            initial_actions,
            &mut cmd_queue,
            &mut auth,
            &mut active_conn,
            &usb,
            &store,
            &mut store_data,
        ),
        Flow::ExitClean
    ) {
        media_recorder.finish();
        usb.shutdown(false);
        return Ok(());
    }

    let stdin_rx = spawn_stdin_reader();
    log_help();

    let graceful_shutdown = 'event_loop: loop {
        match usb.rx().recv_timeout(RX_POLL_TIMEOUT) {
            Ok(UsbRxPacket::Event(raw)) => match decode_event(&raw) {
                Ok(ev) => {
                    log_hci_event(&ev);
                    cmd_queue.on_event(&ev);
                    let now = now_ms(start);
                    let mut l2cap_actions = Vec::new();
                    let mut avdtp_actions = Vec::new();
                    let mut auth_cmd = None;
                    match &ev {
                        HciEvent::NumberOfCompletedPackets { entries } => {
                            for &(handle, count) in entries {
                                acl_tx.on_completed_packets(handle, count);
                            }
                            if matches!(drain_acl_tx(&mut acl_tx, &usb), Flow::ExitClean) {
                                break 'event_loop false;
                            }
                        }
                        HciEvent::ConnectionComplete {
                            status,
                            handle,
                            bd_addr,
                            encryption_enabled,
                            ..
                        } => {
                            active_conn.on_connection_complete(*status, *handle, *bd_addr);
                            if *status == 0x00 && *encryption_enabled {
                                l2cap_actions
                                    .extend(l2cap.on_encryption_change(*handle, 0x00, true));
                                avdtp.on_link_encrypted(
                                    *handle,
                                    active_conn.is_outbound(*handle),
                                    now,
                                );
                            }
                        }
                        HciEvent::AuthenticationComplete { status, handle } => {
                            let (cmd, actions) =
                                handle_auth_complete_event(*status, *handle, &mut auth, &mut l2cap);
                            auth_cmd = cmd;
                            l2cap_actions.extend(actions);
                        }
                        HciEvent::EncryptionChange {
                            status,
                            handle,
                            enabled,
                        } => {
                            auth.on_encryption_change(*handle);
                            l2cap_actions
                                .extend(l2cap.on_encryption_change(*handle, *status, *enabled));
                            if *status == 0x00 && *enabled {
                                avdtp.on_link_encrypted(
                                    *handle,
                                    active_conn.is_outbound(*handle),
                                    now,
                                );
                            }
                        }
                        HciEvent::DisconnectionComplete {
                            status: 0x00,
                            handle,
                            ..
                        } => {
                            active_conn.on_disconnect(*handle);
                            avdtp_actions.extend(avdtp.on_disconnect(*handle));
                            l2cap_actions.extend(handle_acl_disconnect(
                                *handle,
                                &mut auth,
                                &mut acl_tx,
                                &mut acl_rx,
                                &mut l2cap,
                            ));
                            media_recorder.on_stream_stopped();
                        }
                        HciEvent::CommandStatus { status, opcode, .. } if *status != 0x00 => {
                            auth.on_command_status_error(*opcode);
                            active_conn.on_command_status_error(*opcode);
                        }
                        _ => {}
                    }
                    let actions = pairing.on_event(&ev, now);
                    if matches!(
                        execute_actions(
                            actions,
                            &mut cmd_queue,
                            &mut auth,
                            &mut active_conn,
                            &usb,
                            &store,
                            &mut store_data,
                        ),
                        Flow::ExitClean
                    ) {
                        break 'event_loop false;
                    }
                    if let Some(cmd) = auth_cmd {
                        auth.on_command_sent(&cmd);
                        cmd_queue.enqueue(cmd);
                    }
                    if matches!(drain_cmd_queue(&mut cmd_queue, &usb), Flow::ExitClean)
                        || matches!(
                            process_actions(
                                l2cap_actions,
                                avdtp_actions,
                                &mut l2cap,
                                &mut avdtp,
                                &sdp,
                                &pairing,
                                &mut auth,
                                &mut media_recorder,
                                &mut acl_tx,
                                &mut cmd_queue,
                                &usb,
                                now,
                            ),
                            Flow::ExitClean
                        )
                    {
                        break 'event_loop false;
                    }
                }
                Err(err) => {
                    tracing::warn!(error = %err, len = raw.len(), "failed to decode HCI event");
                }
            },
            Ok(UsbRxPacket::Acl(raw)) => match acl_rx.push_acl_frame(&raw) {
                Ok(Some(pdu)) => {
                    let now = now_ms(start);
                    let l2cap_actions = l2cap.on_acl_pdu(&pdu, now);
                    if matches!(
                        process_actions(
                            l2cap_actions,
                            Vec::new(),
                            &mut l2cap,
                            &mut avdtp,
                            &sdp,
                            &pairing,
                            &mut auth,
                            &mut media_recorder,
                            &mut acl_tx,
                            &mut cmd_queue,
                            &usb,
                            now,
                        ),
                        Flow::ExitClean
                    ) {
                        break 'event_loop false;
                    }
                }
                Ok(None) => {}
                Err(err) => {
                    tracing::warn!(error = %err, bytes = raw.len(), "received malformed ACL packet");
                }
            },
            Ok(UsbRxPacket::Disconnected(msg)) => {
                tracing::warn!(reason = %msg, "USB dongle disconnected; exiting cleanly");
                break 'event_loop false;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                tracing::warn!("USB receiver channel closed; exiting cleanly");
                break 'event_loop false;
            }
        }

        while let Ok(input) = stdin_rx.try_recv() {
            match input {
                StdinEvent::Eof => {
                    tracing::info!("stdin EOF received; shutting down");
                    break 'event_loop true;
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
                                execute_actions(
                                    actions,
                                    &mut cmd_queue,
                                    &mut auth,
                                    &mut active_conn,
                                    &usb,
                                    &store,
                                    &mut store_data,
                                ),
                                Flow::ExitClean
                            ) {
                                break 'event_loop false;
                            }
                        }
                    }
                    Ok(Some(CliCommand::Cancel)) => {
                        let actions = pairing.cancel_pairing();
                        if actions.is_empty() {
                            tracing::info!("pairing mode is not open");
                        } else if matches!(
                            execute_actions(
                                actions,
                                &mut cmd_queue,
                                &mut auth,
                                &mut active_conn,
                                &usb,
                                &store,
                                &mut store_data,
                            ),
                            Flow::ExitClean
                        ) {
                            break 'event_loop false;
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
                                execute_actions(
                                    actions,
                                    &mut cmd_queue,
                                    &mut auth,
                                    &mut active_conn,
                                    &usb,
                                    &store,
                                    &mut store_data,
                                ),
                                Flow::ExitClean
                            ) {
                                break 'event_loop false;
                            }
                        }
                    }
                    Ok(Some(CliCommand::Forget(requested))) => {
                        match resolve_forget_target(pairing.known_devices(), requested) {
                            Ok(addr) => {
                                let actions = pairing.forget_device(addr);
                                if matches!(
                                    execute_actions(
                                        actions,
                                        &mut cmd_queue,
                                        &mut auth,
                                        &mut active_conn,
                                        &usb,
                                        &store,
                                        &mut store_data,
                                    ),
                                    Flow::ExitClean
                                ) {
                                    break 'event_loop false;
                                }
                            }
                            Err(msg) => tracing::info!("{msg}"),
                        }
                    }
                    Ok(Some(CliCommand::WavStart(path))) => {
                        tracing::info!(path = %path.display(), "WAV recording target set");
                        media_recorder.set_wav_path(Some(path));
                    }
                    Ok(Some(CliCommand::WavStop)) => {
                        tracing::info!("WAV recording stopped");
                        media_recorder.set_wav_path(None);
                    }
                    Ok(Some(CliCommand::Status)) => {
                        log_status(
                            &pairing,
                            &avdtp,
                            &media_recorder,
                            &store_data,
                            &acl_tx,
                            &cmd_queue,
                        );
                    }
                    Ok(Some(CliCommand::Help)) => {
                        log_help();
                    }
                    Ok(Some(CliCommand::Quit)) => {
                        tracing::info!("quit requested; shutting down");
                        break 'event_loop true;
                    }
                    Err(msg) => {
                        tracing::warn!("{msg}");
                    }
                },
            }
        }

        let tick_now = now_ms(start);
        let tick_actions = pairing.tick(tick_now);
        let l2cap_tick = l2cap.tick(tick_now);
        let avdtp_tick = avdtp.tick(tick_now);
        if matches!(
            execute_actions(
                tick_actions,
                &mut cmd_queue,
                &mut auth,
                &mut active_conn,
                &usb,
                &store,
                &mut store_data,
            ),
            Flow::ExitClean
        ) || matches!(
            process_actions(
                l2cap_tick,
                avdtp_tick,
                &mut l2cap,
                &mut avdtp,
                &sdp,
                &pairing,
                &mut auth,
                &mut media_recorder,
                &mut acl_tx,
                &mut cmd_queue,
                &usb,
                tick_now,
            ),
            Flow::ExitClean
        ) {
            break 'event_loop false;
        }
    };

    media_recorder.finish();
    usb.shutdown(graceful_shutdown);
    Ok(())
}

fn main() -> ExitCode {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let args = match parse_args(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(err) => {
            tracing::error!("{err}");
            return ExitCode::FAILURE;
        }
    };

    match run(args) {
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

    fn make_active_pairing(addr: BdAddr, handle: ConnHandle, outbound: bool) -> PairingManager {
        let mut pairing = PairingManager::new(
            vec![PeerRecord {
                bd_addr: addr,
                link_key: LinkKey::from_hex(KEY_A).unwrap(),
                key_type: 0x04,
                name: None,
            }],
            Some(addr),
        );
        if outbound {
            let _ = pairing.on_controller_ready(0);
        } else {
            let _ = pairing.on_event(
                &HciEvent::ConnectionRequest {
                    bd_addr: addr,
                    class_of_device: [0x0C, 0x02, 0x5A],
                    link_type: 0x01,
                },
                0,
            );
        }
        let _ = pairing.on_event(
            &HciEvent::ConnectionComplete {
                status: 0x00,
                handle,
                bd_addr: addr,
                link_type: 0x01,
                encryption_enabled: false,
            },
            10,
        );
        pairing
    }

    #[test]
    fn auth_coordinator_deduplicates_outbound_and_handles_inbound_encryption() {
        let addr = BdAddr::from_str_colon(ADDR_A).unwrap();
        let handle = ConnHandle::new(0x0042);
        // Simulate a handle carrying unnormalized PB/BC flag bits in upper nibble.
        let flagged_handle = ConnHandle(0x2042);
        assert_eq!(flagged_handle.0 & ConnHandle::MASK, handle.raw());

        // Case 1: Outbound auth already in flight -> RequestEncryption is deduplicated,
        // and AuthenticationComplete(0x00) does NOT emit a duplicate SetConnectionEncryption.
        let mut auth = AuthCoordinator::default();
        let l2cap = L2capManager::new();
        let pairing_out = make_active_pairing(addr, handle, true);
        auth.on_command_sent(&HciCommand::AuthenticationRequested(handle));
        assert_eq!(
            auth.on_l2cap_request_encryption(flagged_handle, &l2cap, &pairing_out),
            None
        );
        assert_eq!(
            auth.on_authentication_complete(0x00, flagged_handle, false),
            None
        );
        // When PairingManager subsequently emits SetConnectionEncryption, duplicate auth is still blocked.
        auth.on_command_sent(&HciCommand::SetConnectionEncryption {
            handle,
            enable: true,
        });
        assert_eq!(
            auth.on_l2cap_request_encryption(handle, &l2cap, &pairing_out),
            None
        );
        auth.on_encryption_change(flagged_handle);

        // Case 2: Inbound connection -> RequestEncryption sends AuthenticationRequested,
        // duplicate request while in flight is suppressed, AuthenticationComplete(0x00)
        // triggers SetConnectionEncryption.
        let pairing_in = make_active_pairing(addr, handle, false);
        assert_eq!(
            auth.on_l2cap_request_encryption(flagged_handle, &l2cap, &pairing_in),
            Some(HciCommand::AuthenticationRequested(handle))
        );
        assert_eq!(
            auth.on_l2cap_request_encryption(handle, &l2cap, &pairing_in),
            None
        );
        assert_eq!(
            auth.on_authentication_complete(0x00, flagged_handle, false),
            Some(HciCommand::SetConnectionEncryption {
                handle,
                enable: true,
            })
        );
        // Simulate sending the returned SetConnectionEncryption command.
        auth.on_command_sent(&HciCommand::SetConnectionEncryption {
            handle,
            enable: true,
        });
        assert_eq!(
            auth.on_l2cap_request_encryption(handle, &l2cap, &pairing_in),
            None
        );
        auth.on_encryption_change(handle);

        // Case 3: AuthenticationComplete failure clears flags and emits no SetConnectionEncryption.
        assert_eq!(
            auth.on_l2cap_request_encryption(handle, &l2cap, &pairing_in),
            Some(HciCommand::AuthenticationRequested(handle))
        );
        assert_eq!(
            auth.on_authentication_complete(0x05, handle, false),
            None
        );
        // After failure, a new request is no longer blocked.
        assert_eq!(
            auth.on_l2cap_request_encryption(handle, &l2cap, &pairing_in),
            Some(HciCommand::AuthenticationRequested(handle))
        );

        // Case 4: CommandStatus error for AuthenticationRequested (0x0411) clears flags.
        auth.on_command_status_error(0x0411);
        assert_eq!(
            auth.on_l2cap_request_encryption(handle, &l2cap, &pairing_in),
            Some(HciCommand::AuthenticationRequested(handle))
        );

        // Case 5: Already encrypted link or non-matching peer emits nothing.
        let mut l2cap_enc = L2capManager::new();
        let _ = l2cap_enc.on_encryption_change(handle, 0x00, true);
        let mut auth_enc = AuthCoordinator::default();
        assert_eq!(
            auth_enc.on_l2cap_request_encryption(handle, &l2cap_enc, &pairing_in),
            None
        );
        let other_handle = ConnHandle::new(0x0099);
        assert_eq!(
            auth_enc.on_l2cap_request_encryption(other_handle, &l2cap, &pairing_in),
            None
        );
    }

    #[test]
    fn sdp_round_trip_via_l2cap_sdp_server_and_acl_tx_queue() {
        use bt_core::l2cap::codec::{
            encode_sig_command, CID_SIGNALING, ConfigOption, ConfigResult, SigCommand,
        };
        use bt_core::sdp::de::{encode_de, DataElement};
        use bt_core::sdp::AUDIO_SINK_RECORD_HANDLE;

        let handle = ConnHandle::new(0x0042);
        let remote_cid = 0x0050;
        let mut l2cap = L2capManager::new();
        let sdp = SdpServer::default_a2dp_sink();
        let mut acl_tx = AclTxQueue::new(679, 8);
        let mut peer_rx = AclRxReassembler::new();

        // 1. Open PSM_SDP channel.
        let conn_actions = l2cap.on_acl_pdu(
            &bt_core::hci::controller::L2capPdu {
                handle,
                cid: CID_SIGNALING,
                payload: encode_sig_command(&SigCommand::ConnectionRequest {
                    id: 1,
                    psm: PSM_SDP,
                    source_cid: remote_cid,
                }),
            },
            0,
        );
        let mut local_cid = None;
        for action in conn_actions {
            if let L2capAction::SendPdu { pdu, .. } = action {
                if let Ok(cmds) = bt_core::l2cap::codec::decode_sig_commands(&pdu[4..]) {
                    for cmd in cmds {
                        if let SigCommand::ConnectionResponse { dest_cid, .. } = cmd {
                            local_cid = Some(dest_cid);
                        }
                    }
                }
            }
        }
        let local_cid = local_cid.expect("SDP ConnectionResponse must assign local CID");

        // 2. Peer sends ConfigRequest and ConfigResponse to move channel to OPEN.
        let _ = l2cap.on_acl_pdu(
            &bt_core::hci::controller::L2capPdu {
                handle,
                cid: CID_SIGNALING,
                payload: encode_sig_command(&SigCommand::ConfigurationRequest {
                    id: 2,
                    dest_cid: local_cid,
                    flags: 0,
                    options: vec![ConfigOption::Mtu(672)],
                }),
            },
            10,
        );
        let opened = l2cap.on_acl_pdu(
            &bt_core::hci::controller::L2capPdu {
                handle,
                cid: CID_SIGNALING,
                payload: encode_sig_command(&SigCommand::ConfigurationResponse {
                    id: 1,
                    source_cid: local_cid,
                    flags: 0,
                    result: ConfigResult::Success,
                    options: vec![],
                }),
            },
            20,
        );
        assert!(opened.iter().any(|a| matches!(
            a,
            L2capAction::ChannelOpened {
                psm: PSM_SDP,
                local_cid: cid,
                ..
            } if *cid == local_cid
        )));

        // 3. Peer sends SDP ServiceSearchAttributeRequest for UUID 0x110B (AudioSink).
        let mut params = Vec::new();
        encode_de(
            &DataElement::Sequence(vec![DataElement::Uuid16(0x110B)]),
            &mut params,
        );
        params.extend_from_slice(&512u16.to_be_bytes());
        encode_de(
            &DataElement::Sequence(vec![DataElement::Uint32(0x0000_FFFF)]),
            &mut params,
        );
        params.push(0x00); // continuation state length 0
        let mut sdp_req = vec![0x06, 0x00, 0x07];
        sdp_req.extend_from_slice(&(params.len() as u16).to_be_bytes());
        sdp_req.extend_from_slice(&params);

        let data_actions = l2cap.on_acl_pdu(
            &bt_core::hci::controller::L2capPdu {
                handle,
                cid: local_cid,
                payload: sdp_req,
            },
            30,
        );
        let mut queued = false;
        for action in data_actions {
            if let L2capAction::ChannelData {
                handle,
                psm: PSM_SDP,
                local_cid,
                peer_mtu,
                payload,
            } = action
            {
                queued = handle_sdp_channel_data(
                    &l2cap,
                    &sdp,
                    &mut acl_tx,
                    handle,
                    local_cid,
                    peer_mtu,
                    &payload,
                );
            }
        }
        assert!(queued, "SDP response must be queued into AclTxQueue");

        let acl_frame = acl_tx.poll_tx().expect("framed ACL packet in tx queue");
        assert_eq!(acl_tx.credits(), 7);
        let reassembled = peer_rx
            .push_acl_frame(&acl_frame)
            .expect("valid ACL frame")
            .expect("complete L2CAP PDU");
        assert_eq!(reassembled.cid, remote_cid);
        assert_eq!(reassembled.payload[0], 0x07); // ServiceSearchAttributeResponse
        assert_eq!(
            u16::from_be_bytes([reassembled.payload[1], reassembled.payload[2]]),
            0x0007
        );
        // Response must contain the A2DP Audio Sink service record handle 0x0001_0001.
        let handle_bytes = AUDIO_SINK_RECORD_HANDLE.to_be_bytes();
        assert!(reassembled
            .payload
            .windows(4)
            .any(|w| w == handle_bytes));
    }

    #[test]
    fn format_hex_prefix_handles_empty_short_and_truncated() {
        assert_eq!(format_hex_prefix(&[], 32), "");
        assert_eq!(format_hex_prefix(&[0x01, 0x0A, 0xFF], 32), "01 0A FF");
        let long: Vec<u8> = (0u8..40).collect();
        let formatted = format_hex_prefix(&long, 4);
        assert_eq!(formatted, "00 01 02 03");
    }

    #[test]
    fn handle_acl_disconnect_clears_auth_acl_and_l2cap_state() {
        use bt_core::l2cap::codec::{
            encode_sig_command, wrap_basic_pdu, CID_SIGNALING, ConfigOption, ConfigResult,
            SigCommand,
        };

        let addr = BdAddr::from_str_colon(ADDR_A).unwrap();
        let handle = ConnHandle::new(0x0042);
        let mut auth = AuthCoordinator::default();
        let mut acl_tx = AclTxQueue::new(100, 4);
        let mut acl_rx = AclRxReassembler::new();
        let mut l2cap = L2capManager::new();
        let pairing = make_active_pairing(addr, handle, false);

        // Put auth in flight.
        assert!(auth
            .on_l2cap_request_encryption(handle, &l2cap, &pairing)
            .is_some());

        // Consume one ACL TX credit.
        acl_tx.enqueue_l2cap_pdu(handle, &wrap_basic_pdu(CID_SIGNALING, &[0x08, 0x01, 0x00, 0x00]));
        assert!(acl_tx.poll_tx().is_some());
        assert_eq!(acl_tx.credits(), 3);

        // Feed an incomplete first ACL fragment into acl_rx.
        let partial = [0x42, 0x20, 0x04, 0x00, 0x10, 0x00, 0x01, 0x00];
        assert_eq!(acl_rx.push_acl_frame(&partial), Ok(None));

        // Open an SDP L2CAP channel so disconnect emits ChannelClosed.
        let conn_actions = l2cap.on_acl_pdu(
            &bt_core::hci::controller::L2capPdu {
                handle,
                cid: CID_SIGNALING,
                payload: encode_sig_command(&SigCommand::ConnectionRequest {
                    id: 1,
                    psm: PSM_SDP,
                    source_cid: 0x0055,
                }),
            },
            0,
        );
        let local_cid = conn_actions
            .iter()
            .find_map(|a| match a {
                L2capAction::SendPdu { pdu, .. } => {
                    bt_core::l2cap::codec::decode_sig_commands(&pdu[4..])
                        .ok()?
                        .into_iter()
                        .find_map(|cmd| match cmd {
                            SigCommand::ConnectionResponse { dest_cid, .. } => Some(dest_cid),
                            _ => None,
                        })
                }
                _ => None,
            })
            .expect("local CID assigned");
        let _ = l2cap.on_acl_pdu(
            &bt_core::hci::controller::L2capPdu {
                handle,
                cid: CID_SIGNALING,
                payload: encode_sig_command(&SigCommand::ConfigurationRequest {
                    id: 2,
                    dest_cid: local_cid,
                    flags: 0,
                    options: vec![ConfigOption::Mtu(672)],
                }),
            },
            1,
        );
        let _ = l2cap.on_acl_pdu(
            &bt_core::hci::controller::L2capPdu {
                handle,
                cid: CID_SIGNALING,
                payload: encode_sig_command(&SigCommand::ConfigurationResponse {
                    id: 1,
                    source_cid: local_cid,
                    flags: 0,
                    result: ConfigResult::Success,
                    options: vec![],
                }),
            },
            2,
        );

        let closed = handle_acl_disconnect(handle, &mut auth, &mut acl_tx, &mut acl_rx, &mut l2cap);
        assert_eq!(acl_tx.credits(), 4);
        assert_eq!(
            closed,
            vec![L2capAction::ChannelClosed {
                handle,
                psm: PSM_SDP,
                local_cid,
            }]
        );
        // Continuing fragment after disconnect must be dropped cleanly (Ok(None)).
        let cont = [0x42, 0x10, 0x02, 0x00, 0xAA, 0xBB];
        assert_eq!(acl_rx.push_acl_frame(&cont), Ok(None));
        // Auth coordinator must be cleared so a new connection on the same handle can request auth.
        assert_eq!(
            auth.on_l2cap_request_encryption(handle, &l2cap, &pairing),
            Some(HciCommand::AuthenticationRequested(handle))
        );
    }

    fn sbc_crc8(bytes: &[u8], trailing_bits: usize) -> u8 {
        let mut crc = 0x0Fu8;
        for &b in bytes {
            for bit in (0..8).rev() {
                let data_bit = (b >> bit) & 1;
                let msb = (crc >> 7) & 1;
                crc <<= 1;
                if (msb ^ data_bit) != 0 {
                    crc ^= 0x1D;
                }
            }
        }
        // Trailing zero bits (used for scale factor nibbles).
        for _ in 0..trailing_bits {
            let msb = (crc >> 7) & 1;
            crc <<= 1;
            if msb != 0 {
                crc ^= 0x1D;
            }
        }
        crc
    }

    /// Builds a valid silent SBC frame (16 blocks, 8 subbands, Loudness) for unit tests.
    fn make_silent_sbc_frame(freq_bits: u8, channel_mode_bits: u8, bitpool: u8) -> Vec<u8> {
        // settings: freq(2) | blocks=11(16) | ch_mode(2) | alloc=0(Loudness) | subbands=1(8)
        let settings = (freq_bits << 6) | (0x03 << 4) | (channel_mode_bits << 2) | 0x01;
        let subbands = 8usize;
        let blocks = 16usize;
        let body_len = match channel_mode_bits {
            0 => (4 * subbands) / 8 + (blocks * bitpool as usize).div_ceil(8),
            1 => (4 * subbands * 2) / 8 + (blocks * 2 * bitpool as usize).div_ceil(8),
            2 => (4 * subbands * 2) / 8 + (blocks * bitpool as usize).div_ceil(8),
            3 => (4 * subbands * 2) / 8 + (subbands + blocks * bitpool as usize).div_ceil(8),
            _ => unreachable!(),
        };
        let mut frame = vec![0u8; 4 + body_len];
        frame[0] = 0x9C;
        frame[1] = settings;
        frame[2] = bitpool;
        let crc_full_bytes = match channel_mode_bits {
            0 => 4, // 8 * 4-bit scale factors
            1 | 2 => 8,
            3 => 9, // 8-bit join + 16 * 4-bit scale factors
            _ => unreachable!(),
        };
        // For JointStereo, frame[4] is the join byte followed by 16 scale factor nibbles.
        let mut crc_slice = Vec::with_capacity(2 + crc_full_bytes);
        crc_slice.extend_from_slice(&frame[1..3]);
        crc_slice.extend_from_slice(&frame[4..4 + crc_full_bytes]);
        frame[3] = sbc_crc8(&crc_slice, 0);
        frame
    }

    fn make_rtp_sbc_packet(seq: u16, frames: &[Vec<u8>]) -> Vec<u8> {
        let mut pkt = Vec::new();
        // RFC 3550 fixed header: V=2, P=0, X=0, CC=0, M=0, PT=96
        pkt.push(0x80);
        pkt.push(96);
        pkt.extend_from_slice(&seq.to_be_bytes());
        pkt.extend_from_slice(&(u32::from(seq) * 128).to_be_bytes());
        pkt.extend_from_slice(&0x1234_5678u32.to_be_bytes());
        // A2DP SBC media payload header: F=0, S=0, L=0, num_frames
        pkt.push((frames.len() & 0x0F) as u8);
        for f in frames {
            pkt.extend_from_slice(f);
        }
        pkt
    }

    fn read_wav_header_info(path: &std::path::Path) -> (u32, u16, u32, usize) {
        let bytes = std::fs::read(path).expect("read WAV file");
        assert!(bytes.len() >= 44, "WAV shorter than 44-byte header");
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WAVE");
        assert_eq!(&bytes[12..16], b"fmt ");
        assert_eq!(&bytes[36..40], b"data");
        let riff_size = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
        let channels = u16::from_le_bytes(bytes[22..24].try_into().unwrap());
        let sample_rate = u32::from_le_bytes(bytes[24..28].try_into().unwrap());
        let data_size = u32::from_le_bytes(bytes[40..44].try_into().unwrap());
        assert_eq!(riff_size, 36 + data_size);
        assert_eq!(bytes.len() - 44, data_size as usize);
        (sample_rate, channels, data_size, bytes.len())
    }

    #[test]
    fn parse_args_supports_optional_wav_flag_and_cli_wav_commands() {
        assert_eq!(
            parse_args(std::iter::empty::<&str>()),
            Ok(CliArgs { wav_path: None })
        );
        assert_eq!(
            parse_args(["--wav", "out.wav"]),
            Ok(CliArgs {
                wav_path: Some(std::path::PathBuf::from("out.wav")),
            })
        );
        assert_eq!(
            parse_args(["--wav=out.wav"]),
            Ok(CliArgs {
                wav_path: Some(std::path::PathBuf::from("out.wav")),
            })
        );
        assert!(parse_args(["--wav"]).is_err());
        assert!(parse_args(["--wav="]).is_err());
        assert!(parse_args(["--wav", ""]).is_err());
        assert!(parse_args(["--unknown"]).is_err());
        assert!(parse_args(["positional"]).is_err());

        assert_eq!(
            parse_cli_command("wav rec.wav"),
            Ok(Some(CliCommand::WavStart(std::path::PathBuf::from("rec.wav"))))
        );
        assert_eq!(
            parse_cli_command("wav stop"),
            Ok(Some(CliCommand::WavStop))
        );
        assert_eq!(
            parse_cli_command("WAV STOP"),
            Ok(Some(CliCommand::WavStop))
        );
        assert!(parse_cli_command("wav").is_err());
        assert!(parse_cli_command("wav a b").is_err());
    }

    #[test]
    fn auth_failure_does_not_clear_already_encrypted_l2cap() {
        let handle = ConnHandle::new(0x0042);
        let mut auth = AuthCoordinator::default();
        let mut l2cap = L2capManager::new();

        // Mark handle encrypted first.
        assert!(l2cap.on_encryption_change(handle, 0x00, true).is_empty());
        assert!(l2cap.is_encrypted(handle));

        // A stray non-zero AuthenticationComplete must NOT drop encryption state.
        let (cmd, actions) = handle_auth_complete_event(0x05, handle, &mut auth, &mut l2cap);
        assert_eq!(cmd, None);
        assert!(actions.is_empty());
        assert!(l2cap.is_encrypted(handle));

        // On an unencrypted handle, non-zero AuthenticationComplete still notifies L2CAP.
        let unenc = ConnHandle::new(0x0043);
        assert!(!l2cap.is_encrypted(unenc));
        let (cmd2, _actions2) = handle_auth_complete_event(0x05, unenc, &mut auth, &mut l2cap);
        assert_eq!(cmd2, None);
        assert!(!l2cap.is_encrypted(unenc));
    }

    #[test]
    fn avdtp_media_pipeline_decodes_to_wav_rotates_on_format_change_and_resets_on_suspend() {
        use bt_core::avdtp::codec::{
            CODEC_TYPE_SBC, MEDIA_TYPE_AUDIO, MessageType, SbcCodecInfo, ServiceCapability,
            SignalId, SignalingMessage, encode_capabilities, encode_signaling,
        };
        use bt_core::avdtp::{AvdtpAction, AvdtpManager, LOCAL_SINK_SEID, SepState};

        let tmp_dir = std::env::temp_dir().join(format!(
            "bt-receiver-m3-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp_dir).expect("create temp dir");
        let base_wav = tmp_dir.join("out.wav");

        let handle = ConnHandle::new(0x0042);
        let sig_cid = 0x0040;
        let media_cid = 0x0041;
        let mut avdtp = AvdtpManager::new();
        let mut recorder = MediaRecorder::new(Some(base_wav.clone()));

        assert!(avdtp.on_channel_opened(handle, sig_cid, 0).is_empty());

        // SetConfiguration: 44.1 kHz, JointStereo, 16 blocks, 8 subbands, Loudness, bp 2..53.
        let cfg_44k = SbcCodecInfo {
            frequency_mask: 0x02,
            channel_mode_mask: 0x01,
            block_len_mask: 0x01,
            subbands_mask: 0x01,
            allocation_mask: 0x01,
            min_bitpool: 2,
            max_bitpool: 53,
        };
        let mut set_cfg_params = vec![LOCAL_SINK_SEID << 2, 1 << 2];
        set_cfg_params.extend_from_slice(&encode_capabilities(&[
            ServiceCapability::MediaTransport,
            ServiceCapability::MediaCodec {
                media_type: MEDIA_TYPE_AUDIO,
                codec_type: CODEC_TYPE_SBC,
                info: cfg_44k.encode().to_vec(),
            },
        ]));
        let _ = avdtp.on_channel_data(
            handle,
            sig_cid,
            &encode_signaling(&SignalingMessage {
                transaction_label: 1,
                message_type: MessageType::Command,
                signal_id: SignalId::SetConfiguration,
                params: set_cfg_params,
            }),
        );
        let _ = avdtp.on_channel_data(
            handle,
            sig_cid,
            &encode_signaling(&SignalingMessage {
                transaction_label: 2,
                message_type: MessageType::Command,
                signal_id: SignalId::Open,
                params: vec![LOCAL_SINK_SEID << 2],
            }),
        );
        assert!(avdtp.on_channel_opened(handle, media_cid, 10).is_empty());
        let _ = avdtp.on_channel_data(
            handle,
            sig_cid,
            &encode_signaling(&SignalingMessage {
                transaction_label: 3,
                message_type: MessageType::Command,
                signal_id: SignalId::Start,
                params: vec![LOCAL_SINK_SEID << 2],
            }),
        );
        assert_eq!(avdtp.sep_state(handle), SepState::Streaming);

        // Send synthetic RTP+SBC 44.1 kHz JointStereo packet through AVDTP -> MediaRecorder.
        let pkt_44k = make_rtp_sbc_packet(1, &[make_silent_sbc_frame(0b10, 0b11, 35)]);
        let actions_44k = avdtp.on_channel_data(handle, media_cid, &pkt_44k);
        assert!(actions_44k
            .iter()
            .any(|a| matches!(a, AvdtpAction::MediaPacket { .. })));
        for action in actions_44k {
            if let AvdtpAction::MediaPacket { payload, .. } = action {
                recorder.on_media_packet(&payload);
            }
        }
        assert_eq!(recorder.stats().frames_decoded, 1);

        // Suspend resets decoder and finalizes the first WAV file.
        let suspend_actions = avdtp.on_channel_data(
            handle,
            sig_cid,
            &encode_signaling(&SignalingMessage {
                transaction_label: 4,
                message_type: MessageType::Command,
                signal_id: SignalId::Suspend,
                params: vec![LOCAL_SINK_SEID << 2],
            }),
        );
        assert!(suspend_actions
            .iter()
            .any(|a| matches!(a, AvdtpAction::StreamSuspended { .. })));
        recorder.on_stream_stopped();
        assert!(recorder.writer.is_none());

        let (rate1, ch1, data1, _) = read_wav_header_info(&base_wav);
        assert_eq!(rate1, 44_100);
        assert_eq!(ch1, 2);
        assert!(data1 > 0);

        // Reconfigure to 48 kHz Stereo and Start again.
        let cfg_48k = SbcCodecInfo {
            frequency_mask: 0x01,
            channel_mode_mask: 0x02,
            block_len_mask: 0x01,
            subbands_mask: 0x01,
            allocation_mask: 0x01,
            min_bitpool: 2,
            max_bitpool: 51,
        };
        let mut reconf_params = vec![LOCAL_SINK_SEID << 2];
        reconf_params.extend_from_slice(&encode_capabilities(&[ServiceCapability::MediaCodec {
            media_type: MEDIA_TYPE_AUDIO,
            codec_type: CODEC_TYPE_SBC,
            info: cfg_48k.encode().to_vec(),
        }]));
        let _ = avdtp.on_channel_data(
            handle,
            sig_cid,
            &encode_signaling(&SignalingMessage {
                transaction_label: 5,
                message_type: MessageType::Command,
                signal_id: SignalId::Reconfigure,
                params: reconf_params,
            }),
        );
        let _ = avdtp.on_channel_data(
            handle,
            sig_cid,
            &encode_signaling(&SignalingMessage {
                transaction_label: 6,
                message_type: MessageType::Command,
                signal_id: SignalId::Start,
                params: vec![LOCAL_SINK_SEID << 2],
            }),
        );

        let pkt_48k = make_rtp_sbc_packet(2, &[make_silent_sbc_frame(0b11, 0b10, 35)]);
        for action in avdtp.on_channel_data(handle, media_cid, &pkt_48k) {
            if let AvdtpAction::MediaPacket { payload, .. } = action {
                recorder.on_media_packet(&payload);
            }
        }
        assert_eq!(recorder.stats().frames_decoded, 2);
        recorder.finish();

        let rotated_wav = tmp_dir.join("out-48000hz-2ch-1.wav");
        assert!(rotated_wav.exists(), "rotated 48kHz WAV must exist");
        let (rate2, ch2, data2, _) = read_wav_header_info(&rotated_wav);
        assert_eq!(rate2, 48_000);
        assert_eq!(ch2, 2);
        assert!(data2 > 0);

        // First WAV remains untouched at 44.1 kHz.
        let (rate1_after, ch1_after, data1_after, _) = read_wav_header_info(&base_wav);
        assert_eq!((rate1_after, ch1_after, data1_after), (44_100, 2, data1));

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn active_conn_tracker_keys_pending_outbound_by_bd_addr() {
        let addr_a = BdAddr::from_str_colon(ADDR_A).unwrap();
        let addr_b = BdAddr::from_str_colon(ADDR_B).unwrap();
        let handle_a = ConnHandle::new(0x0042);
        let handle_b = ConnHandle::new(0x0043);

        let mut tracker = ActiveConnTracker::default();
        tracker.on_command_sent(&HciCommand::CreateConnection {
            bd_addr: addr_a,
            packet_type: 0xCC18,
            page_scan_rep_mode: 0x02,
            clock_offset: 0x0000,
            allow_role_switch: 0x01,
        });
        assert_eq!(tracker.pending_outbound, Some(addr_a));

        // Rejected inbound connection attempt from unknown peer B must NOT clear pending_outbound(A).
        tracker.on_connection_complete(0x0D, handle_b, addr_b);
        assert_eq!(tracker.pending_outbound, Some(addr_a));

        // Outbound ConnectionComplete(A) clears pending_outbound and classifies as outbound.
        tracker.on_connection_complete(0x00, handle_a, addr_a);
        assert_eq!(tracker.pending_outbound, None);
        assert!(tracker.is_outbound(handle_a));

        // Inbound ConnectionComplete(B) classifies as NOT outbound.
        tracker.on_connection_complete(0x00, handle_b, addr_b);
        assert!(!tracker.is_outbound(handle_b));
        assert!(!tracker.is_outbound(handle_a));
    }
}
