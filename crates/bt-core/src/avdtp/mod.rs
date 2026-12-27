//! AVDTP v1.3 signaling codec and stream endpoint state machine.

pub mod codec;
pub mod media;

use std::collections::BTreeMap;

use crate::avdtp::codec::{
    AvdtpErrorCode, CAT_MEDIA_CODEC, CAT_MEDIA_TRANSPORT, CODEC_TYPE_SBC, MEDIA_TYPE_AUDIO,
    MessageType, SbcCodecInfo, SeidInfo, ServiceCapability, SignalId, SignalingMessage,
    SignalingReassembler, TSEP_SINK, TSEP_SOURCE, decode_capabilities, encode_capabilities,
    encode_signaling,
};
use crate::l2cap::PSM_AVDTP;
use crate::types::ConnHandle;

/// Local A2DP SBC Sink Stream Endpoint ID advertised by this receiver.
pub const LOCAL_SINK_SEID: u8 = 1;

/// Delay before initiating AVDTP signaling on an outbound encrypted ACL link.
pub const INITIATOR_FALLBACK_DELAY_MS: u64 = 2_000;

/// AVDTP Stream Endpoint lifecycle state (AVDTP v1.3 §9.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SepState {
    Idle,
    Configured,
    Open,
    Streaming,
    Closing,
    Aborting,
}

/// Outbound actions and notifications emitted by [`AvdtpManager`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AvdtpAction {
    /// Send a raw AVDTP signaling PDU over the open signaling L2CAP channel.
    SendSignaling {
        handle: ConnHandle,
        local_cid: u16,
        payload: Vec<u8>,
    },
    /// Request L2CAP to open an outbound channel for the given PSM (`PSM_AVDTP`).
    OpenL2capChannel { handle: ConnHandle, psm: u16 },
    /// Request L2CAP to close a channel.
    CloseL2capChannel { handle: ConnHandle, local_cid: u16 },
    /// Stream endpoint configuration was accepted or reconfigured.
    StreamConfigured {
        handle: ConnHandle,
        config: SbcCodecInfo,
    },
    /// Stream transitioned to `Streaming` state.
    StreamStarted {
        handle: ConnHandle,
        config: SbcCodecInfo,
    },
    /// Stream transitioned from `Streaming` back to `Open`.
    StreamSuspended { handle: ConnHandle },
    /// Stream closed, aborted, or torn down due to channel/ACL closure.
    StreamClosed { handle: ConnHandle },
    /// Media transport payload received on the open media L2CAP channel.
    MediaPacket { handle: ConnHandle, payload: Vec<u8> },
    /// Diagnostic status message for logs or UI.
    StatusChanged(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InitiatorPhase {
    None,
    AwaitingDiscover {
        tl: u8,
    },
    AwaitingGetAllCaps {
        tl: u8,
        remote_seid: u8,
    },
    AwaitingGetCaps {
        tl: u8,
        remote_seid: u8,
    },
    AwaitingSetConfig {
        tl: u8,
        remote_seid: u8,
        config: SbcCodecInfo,
    },
    AwaitingOpen {
        tl: u8,
    },
}

struct PeerState {
    signaling_cid: Option<u16>,
    media_cid: Option<u16>,
    sep_state: SepState,
    remote_seid: Option<u8>,
    active_config: Option<SbcCodecInfo>,
    reassembler: SignalingReassembler,
    fallback_deadline_ms: Option<u64>,
    initiator_open_pending: bool,
    initiator_media_open_pending: bool,
    initiator_phase: InitiatorPhase,
    pending_source_seids: Vec<u8>,
    next_tl: u8,
}

impl PeerState {
    fn new() -> Self {
        Self {
            signaling_cid: None,
            media_cid: None,
            sep_state: SepState::Idle,
            remote_seid: None,
            active_config: None,
            reassembler: SignalingReassembler::new(),
            fallback_deadline_ms: None,
            initiator_open_pending: false,
            initiator_media_open_pending: false,
            initiator_phase: InitiatorPhase::None,
            pending_source_seids: Vec::new(),
            next_tl: 0,
        }
    }

    fn alloc_tl(&mut self) -> u8 {
        let tl = self.next_tl & 0x0F;
        self.next_tl = (tl + 1) & 0x0F;
        tl
    }

    fn reset_stream(&mut self) {
        self.sep_state = SepState::Idle;
        self.remote_seid = None;
        self.active_config = None;
        self.initiator_phase = InitiatorPhase::None;
        self.initiator_media_open_pending = false;
        self.pending_source_seids.clear();
    }
}

/// Pure sans-IO AVDTP v1.3 acceptor and minimal fallback initiator.
#[derive(Default)]
pub struct AvdtpManager {
    peers: BTreeMap<u16, PeerState>,
}

impl AvdtpManager {
    /// Creates a new [`AvdtpManager`] with no tracked peers.
    pub fn new() -> Self {
        Self {
            peers: BTreeMap::new(),
        }
    }

    /// Notifies AVDTP that the ACL link for `handle` is encrypted.
    ///
    /// On outbound links without an open or pending signaling channel, schedules the
    /// minimal fallback initiator timer for [`INITIATOR_FALLBACK_DELAY_MS`].
    pub fn on_link_encrypted(&mut self, handle: ConnHandle, outbound: bool, now_ms: u64) {
        let handle = ConnHandle::new(handle.raw());
        let peer = self.peers.entry(handle.raw()).or_insert_with(PeerState::new);
        if outbound && peer.signaling_cid.is_none() && !peer.initiator_open_pending {
            peer.fallback_deadline_ms = Some(now_ms.saturating_add(INITIATOR_FALLBACK_DELAY_MS));
        }
    }

    /// Notifies AVDTP that a `PSM_AVDTP` L2CAP channel opened.
    pub fn on_channel_opened(
        &mut self,
        handle: ConnHandle,
        local_cid: u16,
        _now_ms: u64,
    ) -> Vec<AvdtpAction> {
        let handle = ConnHandle::new(handle.raw());
        let peer = self.peers.entry(handle.raw()).or_insert_with(PeerState::new);
        peer.fallback_deadline_ms = None;

        if peer.signaling_cid == Some(local_cid) || peer.media_cid == Some(local_cid) {
            return Vec::new();
        }

        if peer.signaling_cid.is_none() {
            peer.signaling_cid = Some(local_cid);
            peer.reassembler.clear();
            if peer.initiator_open_pending {
                // Without `outbound: bool` in this API, `local_cid` for our outbound open is
                // unknown until opened/failed, so we clear the pending flag on the first open
                // and yield cleanly if the peer subsequently sends a Command.
                peer.initiator_open_pending = false;
                let tl = peer.alloc_tl();
                peer.initiator_phase = InitiatorPhase::AwaitingDiscover { tl };
                return vec![send_msg(
                    handle,
                    local_cid,
                    tl,
                    MessageType::Command,
                    SignalId::Discover,
                    Vec::new(),
                )];
            }
            return Vec::new();
        }

        if peer.media_cid.is_none() && peer.sep_state == SepState::Open {
            peer.media_cid = Some(local_cid);
            peer.initiator_media_open_pending = false;
            return Vec::new();
        }

        vec![
            AvdtpAction::CloseL2capChannel { handle, local_cid },
            AvdtpAction::StatusChanged(format!(
                "closed extra AVDTP channel (cid={local_cid:#x})"
            )),
        ]
    }

    /// Notifies AVDTP that an outbound `PSM_AVDTP` channel open failed.
    ///
    /// Note: without `outbound: bool` on `on_channel_opened`/`on_channel_open_failed`, a late
    /// failure from a concurrent duplicate outbound signaling open cannot be distinguished from
    /// a pending media open with a different CID.
    pub fn on_channel_open_failed(
        &mut self,
        handle: ConnHandle,
        local_cid: u16,
    ) -> Vec<AvdtpAction> {
        let handle = ConnHandle::new(handle.raw());
        let Some(peer) = self.peers.get_mut(&handle.raw()) else {
            return Vec::new();
        };

        let mut actions = Vec::new();
        if peer.initiator_open_pending {
            peer.initiator_open_pending = false;
            if peer.signaling_cid.is_none() {
                peer.initiator_phase = InitiatorPhase::None;
                peer.pending_source_seids.clear();
            }
            actions.push(AvdtpAction::StatusChanged(format!(
                "AVDTP signaling channel open failed (cid={local_cid:#x})"
            )));
        } else if peer.signaling_cid != Some(local_cid)
            && (peer.initiator_media_open_pending || peer.media_cid == Some(local_cid))
        {
            peer.initiator_media_open_pending = false;
            if peer.media_cid == Some(local_cid) {
                peer.media_cid = None;
            }
            if peer.sep_state != SepState::Idle {
                peer.reset_stream();
                actions.push(AvdtpAction::StreamClosed { handle });
            }
            actions.push(AvdtpAction::StatusChanged(format!(
                "AVDTP media channel open failed (cid={local_cid:#x})"
            )));
        }
        actions
    }

    /// Processes payload bytes received on an open `PSM_AVDTP` channel.
    pub fn on_channel_data(
        &mut self,
        handle: ConnHandle,
        local_cid: u16,
        payload: &[u8],
    ) -> Vec<AvdtpAction> {
        let handle = ConnHandle::new(handle.raw());
        let Some(peer) = self.peers.get_mut(&handle.raw()) else {
            return Vec::new();
        };

        if peer.media_cid == Some(local_cid) {
            if peer.sep_state == SepState::Streaming {
                return vec![AvdtpAction::MediaPacket {
                    handle,
                    payload: payload.to_vec(),
                }];
            }
            return Vec::new();
        }

        if peer.signaling_cid != Some(local_cid) {
            return Vec::new();
        }

        let msg = match peer.reassembler.push_packet(payload) {
            Ok(Some(msg)) => msg,
            Ok(None) => return Vec::new(),
            Err(err) => {
                return vec![AvdtpAction::StatusChanged(format!(
                    "AVDTP signaling decode error: {err}"
                ))];
            }
        };

        if msg.message_type == MessageType::Command {
            // Glare rule: yield initiator role if peer sends a command before configuration completes.
            if peer.sep_state == SepState::Idle && peer.initiator_phase != InitiatorPhase::None {
                peer.initiator_phase = InitiatorPhase::None;
                peer.initiator_media_open_pending = false;
                peer.pending_source_seids.clear();
            }
            handle_command(peer, handle, local_cid, msg)
        } else {
            handle_response(peer, handle, local_cid, msg)
        }
    }

    /// Notifies AVDTP that a `PSM_AVDTP` channel closed.
    pub fn on_channel_closed(&mut self, handle: ConnHandle, local_cid: u16) -> Vec<AvdtpAction> {
        let handle = ConnHandle::new(handle.raw());
        let Some(peer) = self.peers.get_mut(&handle.raw()) else {
            return Vec::new();
        };

        if peer.media_cid == Some(local_cid) {
            peer.media_cid = None;
            peer.initiator_media_open_pending = false;
            if peer.sep_state != SepState::Idle {
                peer.reset_stream();
                return vec![AvdtpAction::StreamClosed { handle }];
            }
            return Vec::new();
        }

        if peer.signaling_cid == Some(local_cid) {
            let mut actions = Vec::new();
            if let Some(media_cid) = peer.media_cid.take() {
                actions.push(AvdtpAction::CloseL2capChannel {
                    handle,
                    local_cid: media_cid,
                });
            }
            if peer.sep_state != SepState::Idle {
                actions.push(AvdtpAction::StreamClosed { handle });
            }
            self.peers.remove(&handle.raw());
            return actions;
        }

        Vec::new()
    }

    /// Clears all state for `handle` when the ACL link disconnects.
    pub fn on_disconnect(&mut self, handle: ConnHandle) -> Vec<AvdtpAction> {
        let handle = ConnHandle::new(handle.raw());
        if let Some(peer) = self.peers.remove(&handle.raw()) {
            if peer.sep_state != SepState::Idle {
                return vec![AvdtpAction::StreamClosed { handle }];
            }
        }
        Vec::new()
    }

    /// Advances fallback initiator timers to `now_ms`.
    pub fn tick(&mut self, now_ms: u64) -> Vec<AvdtpAction> {
        let mut actions = Vec::new();
        for (&raw_handle, peer) in &mut self.peers {
            let Some(deadline) = peer.fallback_deadline_ms else {
                continue;
            };
            if now_ms < deadline {
                continue;
            }
            peer.fallback_deadline_ms = None;
            if peer.signaling_cid.is_none() && !peer.initiator_open_pending {
                peer.initiator_open_pending = true;
                actions.push(AvdtpAction::OpenL2capChannel {
                    handle: ConnHandle::new(raw_handle),
                    psm: PSM_AVDTP,
                });
            }
        }
        actions
    }

    /// Returns the current [`SepState`] for `handle`.
    pub fn sep_state(&self, handle: ConnHandle) -> SepState {
        let handle = ConnHandle::new(handle.raw());
        self.peers
            .get(&handle.raw())
            .map_or(SepState::Idle, |p| p.sep_state)
    }

    /// Returns the active [`SbcCodecInfo`] configuration for `handle`, if any.
    pub fn active_config(&self, handle: ConnHandle) -> Option<SbcCodecInfo> {
        let handle = ConnHandle::new(handle.raw());
        self.peers.get(&handle.raw()).and_then(|p| p.active_config)
    }
}

fn parse_seid(byte: u8) -> u8 {
    (byte >> 2) & 0x3F
}

fn send_msg(
    handle: ConnHandle,
    local_cid: u16,
    tl: u8,
    message_type: MessageType,
    signal_id: SignalId,
    params: Vec<u8>,
) -> AvdtpAction {
    AvdtpAction::SendSignaling {
        handle,
        local_cid,
        payload: encode_signaling(&SignalingMessage {
            transaction_label: tl,
            message_type,
            signal_id,
            params,
        }),
    }
}

fn sbc_capabilities_wire(config: SbcCodecInfo) -> Vec<u8> {
    encode_capabilities(&[
        ServiceCapability::MediaTransport,
        ServiceCapability::MediaCodec {
            media_type: MEDIA_TYPE_AUDIO,
            codec_type: CODEC_TYPE_SBC,
            info: config.encode().to_vec(),
        },
    ])
}

fn validate_sbc_codec(media_type: u8, codec_type: u8, info: &[u8]) -> Result<SbcCodecInfo, (u8, AvdtpErrorCode)> {
    if media_type != MEDIA_TYPE_AUDIO || codec_type != CODEC_TYPE_SBC || info.len() != 4 {
        return Err((CAT_MEDIA_CODEC, AvdtpErrorCode::InvalidCapabilities));
    }
    let config = SbcCodecInfo::decode([info[0], info[1], info[2], info[3]])
        .map_err(|_| (CAT_MEDIA_CODEC, AvdtpErrorCode::InvalidCapabilities))?;
    if !config.is_valid_single_config() {
        return Err((CAT_MEDIA_CODEC, AvdtpErrorCode::InvalidCapabilities));
    }
    Ok(config)
}

fn validate_set_config_caps(caps: &[ServiceCapability]) -> Result<SbcCodecInfo, (u8, AvdtpErrorCode)> {
    let mut has_transport = false;
    let mut codec = None;

    for cap in caps {
        match cap {
            ServiceCapability::MediaTransport => {
                if has_transport {
                    return Err((CAT_MEDIA_TRANSPORT, AvdtpErrorCode::InvalidCapabilities));
                }
                has_transport = true;
            }
            ServiceCapability::MediaCodec {
                media_type,
                codec_type,
                info,
            } => {
                if codec.is_some() {
                    return Err((CAT_MEDIA_CODEC, AvdtpErrorCode::InvalidCapabilities));
                }
                codec = Some(validate_sbc_codec(*media_type, *codec_type, info)?);
            }
            ServiceCapability::Unknown { category, .. } => {
                return Err((*category, AvdtpErrorCode::BadServCategory));
            }
        }
    }

    if !has_transport {
        return Err((CAT_MEDIA_TRANSPORT, AvdtpErrorCode::InvalidCapabilities));
    }
    codec.ok_or((CAT_MEDIA_CODEC, AvdtpErrorCode::InvalidCapabilities))
}

fn validate_reconfigure_caps(caps: &[ServiceCapability]) -> Result<SbcCodecInfo, (u8, AvdtpErrorCode)> {
    let mut codec = None;

    for cap in caps {
        match cap {
            ServiceCapability::MediaTransport => {
                return Err((CAT_MEDIA_TRANSPORT, AvdtpErrorCode::InvalidCapabilities));
            }
            ServiceCapability::MediaCodec {
                media_type,
                codec_type,
                info,
            } => {
                if codec.is_some() {
                    return Err((CAT_MEDIA_CODEC, AvdtpErrorCode::InvalidCapabilities));
                }
                codec = Some(validate_sbc_codec(*media_type, *codec_type, info)?);
            }
            ServiceCapability::Unknown { category, .. } => {
                return Err((*category, AvdtpErrorCode::BadServCategory));
            }
        }
    }

    codec.ok_or((CAT_MEDIA_CODEC, AvdtpErrorCode::InvalidCapabilities))
}

fn select_sbc_from_caps(caps: &[ServiceCapability]) -> Option<SbcCodecInfo> {
    caps.iter().find_map(|cap| match cap {
        ServiceCapability::MediaCodec {
            media_type: MEDIA_TYPE_AUDIO,
            codec_type: CODEC_TYPE_SBC,
            info,
        } if info.len() == 4 => {
            let source = SbcCodecInfo::decode([info[0], info[1], info[2], info[3]]).ok()?;
            source.select_from_source()
        }
        _ => None,
    })
}

fn handle_command(
    peer: &mut PeerState,
    handle: ConnHandle,
    cid: u16,
    msg: SignalingMessage,
) -> Vec<AvdtpAction> {
    let tl = msg.transaction_label;
    match msg.signal_id {
        SignalId::Discover => {
            let info = SeidInfo {
                seid: LOCAL_SINK_SEID,
                in_use: peer.sep_state != SepState::Idle,
                media_type: MEDIA_TYPE_AUDIO,
                tsep: TSEP_SINK,
            };
            vec![send_msg(
                handle,
                cid,
                tl,
                MessageType::ResponseAccept,
                SignalId::Discover,
                info.encode().to_vec(),
            )]
        }
        SignalId::GetCapabilities | SignalId::GetAllCapabilities => {
            let Some(&seid_byte) = msg.params.first() else {
                return vec![send_msg(
                    handle,
                    cid,
                    tl,
                    MessageType::ResponseReject,
                    msg.signal_id,
                    vec![AvdtpErrorCode::BadLength as u8],
                )];
            };
            if parse_seid(seid_byte) != LOCAL_SINK_SEID {
                return vec![send_msg(
                    handle,
                    cid,
                    tl,
                    MessageType::ResponseReject,
                    msg.signal_id,
                    vec![AvdtpErrorCode::BadAcpSeid as u8],
                )];
            }
            vec![send_msg(
                handle,
                cid,
                tl,
                MessageType::ResponseAccept,
                msg.signal_id,
                sbc_capabilities_wire(SbcCodecInfo::sink_capabilities()),
            )]
        }
        SignalId::SetConfiguration => {
            if msg.params.len() < 2 {
                return vec![send_msg(
                    handle,
                    cid,
                    tl,
                    MessageType::ResponseReject,
                    SignalId::SetConfiguration,
                    vec![0x00, AvdtpErrorCode::BadLength as u8],
                )];
            }
            let acp_seid = parse_seid(msg.params[0]);
            let int_seid = parse_seid(msg.params[1]);
            if acp_seid != LOCAL_SINK_SEID {
                return vec![send_msg(
                    handle,
                    cid,
                    tl,
                    MessageType::ResponseReject,
                    SignalId::SetConfiguration,
                    vec![0x00, AvdtpErrorCode::BadAcpSeid as u8],
                )];
            }
            if peer.sep_state != SepState::Idle {
                return vec![send_msg(
                    handle,
                    cid,
                    tl,
                    MessageType::ResponseReject,
                    SignalId::SetConfiguration,
                    vec![0x00, AvdtpErrorCode::SepInUse as u8],
                )];
            }
            let caps = match decode_capabilities(&msg.params[2..]) {
                Ok(caps) => caps,
                Err(_) => {
                    return vec![send_msg(
                        handle,
                        cid,
                        tl,
                        MessageType::ResponseReject,
                        SignalId::SetConfiguration,
                        vec![0x00, AvdtpErrorCode::BadPayloadFormat as u8],
                    )];
                }
            };
            let config = match validate_set_config_caps(&caps) {
                Ok(config) => config,
                Err((cat, code)) => {
                    return vec![send_msg(
                        handle,
                        cid,
                        tl,
                        MessageType::ResponseReject,
                        SignalId::SetConfiguration,
                        vec![cat, code as u8],
                    )];
                }
            };
            peer.remote_seid = Some(int_seid);
            peer.active_config = Some(config);
            peer.sep_state = SepState::Configured;
            peer.initiator_phase = InitiatorPhase::None;
            vec![
                send_msg(
                    handle,
                    cid,
                    tl,
                    MessageType::ResponseAccept,
                    SignalId::SetConfiguration,
                    Vec::new(),
                ),
                AvdtpAction::StreamConfigured { handle, config },
            ]
        }
        SignalId::GetConfiguration => {
            let Some(&seid_byte) = msg.params.first() else {
                return vec![send_msg(
                    handle,
                    cid,
                    tl,
                    MessageType::ResponseReject,
                    SignalId::GetConfiguration,
                    vec![AvdtpErrorCode::BadLength as u8],
                )];
            };
            if parse_seid(seid_byte) != LOCAL_SINK_SEID {
                return vec![send_msg(
                    handle,
                    cid,
                    tl,
                    MessageType::ResponseReject,
                    SignalId::GetConfiguration,
                    vec![AvdtpErrorCode::BadAcpSeid as u8],
                )];
            }
            let Some(config) = peer.active_config.filter(|_| peer.sep_state != SepState::Idle)
            else {
                return vec![send_msg(
                    handle,
                    cid,
                    tl,
                    MessageType::ResponseReject,
                    SignalId::GetConfiguration,
                    vec![AvdtpErrorCode::SepNotInUse as u8],
                )];
            };
            vec![send_msg(
                handle,
                cid,
                tl,
                MessageType::ResponseAccept,
                SignalId::GetConfiguration,
                sbc_capabilities_wire(config),
            )]
        }
        SignalId::Reconfigure => {
            let Some(&seid_byte) = msg.params.first() else {
                return vec![send_msg(
                    handle,
                    cid,
                    tl,
                    MessageType::ResponseReject,
                    SignalId::Reconfigure,
                    vec![0x00, AvdtpErrorCode::BadLength as u8],
                )];
            };
            if parse_seid(seid_byte) != LOCAL_SINK_SEID {
                return vec![send_msg(
                    handle,
                    cid,
                    tl,
                    MessageType::ResponseReject,
                    SignalId::Reconfigure,
                    vec![0x00, AvdtpErrorCode::BadAcpSeid as u8],
                )];
            }
            if peer.sep_state != SepState::Open {
                return vec![send_msg(
                    handle,
                    cid,
                    tl,
                    MessageType::ResponseReject,
                    SignalId::Reconfigure,
                    vec![0x00, AvdtpErrorCode::BadState as u8],
                )];
            }
            let caps = match decode_capabilities(&msg.params[1..]) {
                Ok(caps) => caps,
                Err(_) => {
                    return vec![send_msg(
                        handle,
                        cid,
                        tl,
                        MessageType::ResponseReject,
                        SignalId::Reconfigure,
                        vec![0x00, AvdtpErrorCode::BadPayloadFormat as u8],
                    )];
                }
            };
            let config = match validate_reconfigure_caps(&caps) {
                Ok(config) => config,
                Err((cat, code)) => {
                    return vec![send_msg(
                        handle,
                        cid,
                        tl,
                        MessageType::ResponseReject,
                        SignalId::Reconfigure,
                        vec![cat, code as u8],
                    )];
                }
            };
            peer.active_config = Some(config);
            vec![
                send_msg(
                    handle,
                    cid,
                    tl,
                    MessageType::ResponseAccept,
                    SignalId::Reconfigure,
                    Vec::new(),
                ),
                AvdtpAction::StreamConfigured { handle, config },
            ]
        }
        SignalId::Open => {
            let Some(&seid_byte) = msg.params.first() else {
                return vec![send_msg(
                    handle,
                    cid,
                    tl,
                    MessageType::ResponseReject,
                    SignalId::Open,
                    vec![AvdtpErrorCode::BadLength as u8],
                )];
            };
            if parse_seid(seid_byte) != LOCAL_SINK_SEID {
                return vec![send_msg(
                    handle,
                    cid,
                    tl,
                    MessageType::ResponseReject,
                    SignalId::Open,
                    vec![AvdtpErrorCode::BadAcpSeid as u8],
                )];
            }
            if peer.sep_state != SepState::Configured {
                return vec![send_msg(
                    handle,
                    cid,
                    tl,
                    MessageType::ResponseReject,
                    SignalId::Open,
                    vec![AvdtpErrorCode::BadState as u8],
                )];
            }
            peer.sep_state = SepState::Open;
            vec![send_msg(
                handle,
                cid,
                tl,
                MessageType::ResponseAccept,
                SignalId::Open,
                Vec::new(),
            )]
        }
        SignalId::Start => {
            if msg.params.is_empty() {
                return vec![send_msg(
                    handle,
                    cid,
                    tl,
                    MessageType::ResponseReject,
                    SignalId::Start,
                    vec![0x00, AvdtpErrorCode::BadLength as u8],
                )];
            }
            if let Some(&bad_byte) = msg
                .params
                .iter()
                .find(|&&b| parse_seid(b) != LOCAL_SINK_SEID)
            {
                return vec![send_msg(
                    handle,
                    cid,
                    tl,
                    MessageType::ResponseReject,
                    SignalId::Start,
                    vec![bad_byte, AvdtpErrorCode::BadAcpSeid as u8],
                )];
            }
            let Some(config) = peer.active_config else {
                return vec![send_msg(
                    handle,
                    cid,
                    tl,
                    MessageType::ResponseReject,
                    SignalId::Start,
                    vec![LOCAL_SINK_SEID << 2, AvdtpErrorCode::BadState as u8],
                )];
            };
            if peer.sep_state != SepState::Open || peer.media_cid.is_none() {
                return vec![send_msg(
                    handle,
                    cid,
                    tl,
                    MessageType::ResponseReject,
                    SignalId::Start,
                    vec![LOCAL_SINK_SEID << 2, AvdtpErrorCode::BadState as u8],
                )];
            }
            peer.sep_state = SepState::Streaming;
            vec![
                send_msg(
                    handle,
                    cid,
                    tl,
                    MessageType::ResponseAccept,
                    SignalId::Start,
                    Vec::new(),
                ),
                AvdtpAction::StreamStarted { handle, config },
            ]
        }
        SignalId::Suspend => {
            if msg.params.is_empty() {
                return vec![send_msg(
                    handle,
                    cid,
                    tl,
                    MessageType::ResponseReject,
                    SignalId::Suspend,
                    vec![0x00, AvdtpErrorCode::BadLength as u8],
                )];
            }
            if let Some(&bad_byte) = msg
                .params
                .iter()
                .find(|&&b| parse_seid(b) != LOCAL_SINK_SEID)
            {
                return vec![send_msg(
                    handle,
                    cid,
                    tl,
                    MessageType::ResponseReject,
                    SignalId::Suspend,
                    vec![bad_byte, AvdtpErrorCode::BadAcpSeid as u8],
                )];
            }
            if peer.sep_state != SepState::Streaming {
                return vec![send_msg(
                    handle,
                    cid,
                    tl,
                    MessageType::ResponseReject,
                    SignalId::Suspend,
                    vec![LOCAL_SINK_SEID << 2, AvdtpErrorCode::BadState as u8],
                )];
            }
            peer.sep_state = SepState::Open;
            vec![
                send_msg(
                    handle,
                    cid,
                    tl,
                    MessageType::ResponseAccept,
                    SignalId::Suspend,
                    Vec::new(),
                ),
                AvdtpAction::StreamSuspended { handle },
            ]
        }
        SignalId::Close => {
            let Some(&seid_byte) = msg.params.first() else {
                return vec![send_msg(
                    handle,
                    cid,
                    tl,
                    MessageType::ResponseReject,
                    SignalId::Close,
                    vec![AvdtpErrorCode::BadLength as u8],
                )];
            };
            if parse_seid(seid_byte) != LOCAL_SINK_SEID {
                return vec![send_msg(
                    handle,
                    cid,
                    tl,
                    MessageType::ResponseReject,
                    SignalId::Close,
                    vec![AvdtpErrorCode::BadAcpSeid as u8],
                )];
            }
            if !matches!(peer.sep_state, SepState::Open | SepState::Streaming) {
                return vec![send_msg(
                    handle,
                    cid,
                    tl,
                    MessageType::ResponseReject,
                    SignalId::Close,
                    vec![AvdtpErrorCode::BadState as u8],
                )];
            }
            let mut actions = vec![send_msg(
                handle,
                cid,
                tl,
                MessageType::ResponseAccept,
                SignalId::Close,
                Vec::new(),
            )];
            if let Some(media_cid) = peer.media_cid.take() {
                actions.push(AvdtpAction::CloseL2capChannel {
                    handle,
                    local_cid: media_cid,
                });
            }
            peer.reset_stream();
            actions.push(AvdtpAction::StreamClosed { handle });
            actions
        }
        SignalId::Abort => {
            let Some(&seid_byte) = msg.params.first() else {
                return vec![send_msg(
                    handle,
                    cid,
                    tl,
                    MessageType::ResponseReject,
                    SignalId::Abort,
                    vec![AvdtpErrorCode::BadLength as u8],
                )];
            };
            if parse_seid(seid_byte) != LOCAL_SINK_SEID {
                return vec![send_msg(
                    handle,
                    cid,
                    tl,
                    MessageType::ResponseReject,
                    SignalId::Abort,
                    vec![AvdtpErrorCode::BadAcpSeid as u8],
                )];
            }
            let was_active = peer.sep_state != SepState::Idle;
            let mut actions = vec![send_msg(
                handle,
                cid,
                tl,
                MessageType::ResponseAccept,
                SignalId::Abort,
                Vec::new(),
            )];
            if let Some(media_cid) = peer.media_cid.take() {
                actions.push(AvdtpAction::CloseL2capChannel {
                    handle,
                    local_cid: media_cid,
                });
            }
            peer.reset_stream();
            if was_active {
                actions.push(AvdtpAction::StreamClosed { handle });
            }
            actions
        }
        SignalId::Unknown(sig_id) => vec![send_msg(
            handle,
            cid,
            tl,
            MessageType::GeneralReject,
            SignalId::Unknown(sig_id),
            Vec::new(),
        )],
    }
}

fn handle_response(
    peer: &mut PeerState,
    handle: ConnHandle,
    cid: u16,
    msg: SignalingMessage,
) -> Vec<AvdtpAction> {
    match peer.initiator_phase {
        InitiatorPhase::None => Vec::new(),
        InitiatorPhase::AwaitingDiscover { tl }
            if msg.transaction_label == tl && msg.signal_id == SignalId::Discover =>
        {
            if msg.message_type != MessageType::ResponseAccept {
                peer.initiator_phase = InitiatorPhase::None;
                peer.pending_source_seids.clear();
                return vec![AvdtpAction::StatusChanged(
                    "AVDTP Discover rejected by peer".to_owned(),
                )];
            }
            peer.pending_source_seids = msg
                .params
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&chunk| SeidInfo::decode(chunk))
                .filter(|info| {
                    info.media_type == MEDIA_TYPE_AUDIO
                        && info.tsep == TSEP_SOURCE
                        && !info.in_use
                })
                .map(|info| info.seid)
                .collect();
            try_next_source_seid(peer, handle, cid)
        }
        InitiatorPhase::AwaitingGetAllCaps { tl, remote_seid }
            if msg.transaction_label == tl && msg.signal_id == SignalId::GetAllCapabilities =>
        {
            match msg.message_type {
                MessageType::ResponseAccept => {
                    send_set_config_from_caps(peer, handle, cid, remote_seid, &msg.params)
                }
                MessageType::GeneralReject => {
                    send_get_capabilities(peer, handle, cid, remote_seid)
                }
                MessageType::ResponseReject
                    if msg.params.first().copied()
                        == Some(AvdtpErrorCode::NotSupportedCommand as u8) =>
                {
                    send_get_capabilities(peer, handle, cid, remote_seid)
                }
                _ => try_next_source_seid(peer, handle, cid),
            }
        }
        InitiatorPhase::AwaitingGetCaps { tl, remote_seid }
            if msg.transaction_label == tl && msg.signal_id == SignalId::GetCapabilities =>
        {
            if msg.message_type != MessageType::ResponseAccept {
                return try_next_source_seid(peer, handle, cid);
            }
            send_set_config_from_caps(peer, handle, cid, remote_seid, &msg.params)
        }
        InitiatorPhase::AwaitingSetConfig {
            tl,
            remote_seid,
            config,
        } if msg.transaction_label == tl && msg.signal_id == SignalId::SetConfiguration => {
            peer.pending_source_seids.clear();
            if msg.message_type != MessageType::ResponseAccept {
                peer.initiator_phase = InitiatorPhase::None;
                return vec![AvdtpAction::StatusChanged(
                    "AVDTP SetConfiguration rejected by peer".to_owned(),
                )];
            }
            peer.remote_seid = Some(remote_seid);
            peer.active_config = Some(config);
            peer.sep_state = SepState::Configured;
            let next_tl = peer.alloc_tl();
            peer.initiator_phase = InitiatorPhase::AwaitingOpen { tl: next_tl };
            vec![
                AvdtpAction::StreamConfigured { handle, config },
                send_msg(
                    handle,
                    cid,
                    next_tl,
                    MessageType::Command,
                    SignalId::Open,
                    vec![(remote_seid & 0x3F) << 2],
                ),
            ]
        }
        InitiatorPhase::AwaitingOpen { tl }
            if msg.transaction_label == tl && msg.signal_id == SignalId::Open =>
        {
            if msg.message_type != MessageType::ResponseAccept {
                peer.reset_stream();
                return vec![
                    AvdtpAction::StreamClosed { handle },
                    AvdtpAction::StatusChanged("AVDTP Open rejected by peer".to_owned()),
                ];
            }
            peer.sep_state = SepState::Open;
            peer.initiator_phase = InitiatorPhase::None;
            if peer.media_cid.is_none() && !peer.initiator_media_open_pending {
                peer.initiator_media_open_pending = true;
                return vec![AvdtpAction::OpenL2capChannel {
                    handle,
                    psm: PSM_AVDTP,
                }];
            }
            Vec::new()
        }
        _ => Vec::new(),
    }
}

fn try_next_source_seid(
    peer: &mut PeerState,
    handle: ConnHandle,
    cid: u16,
) -> Vec<AvdtpAction> {
    if peer.pending_source_seids.is_empty() {
        peer.initiator_phase = InitiatorPhase::None;
        return vec![AvdtpAction::StatusChanged(
            "AVDTP peer has no available compatible SBC source SEP".to_owned(),
        )];
    }
    let remote_seid = peer.pending_source_seids.remove(0);
    let next_tl = peer.alloc_tl();
    peer.initiator_phase = InitiatorPhase::AwaitingGetAllCaps {
        tl: next_tl,
        remote_seid,
    };
    vec![send_msg(
        handle,
        cid,
        next_tl,
        MessageType::Command,
        SignalId::GetAllCapabilities,
        vec![(remote_seid & 0x3F) << 2],
    )]
}

fn send_get_capabilities(
    peer: &mut PeerState,
    handle: ConnHandle,
    cid: u16,
    remote_seid: u8,
) -> Vec<AvdtpAction> {
    let next_tl = peer.alloc_tl();
    peer.initiator_phase = InitiatorPhase::AwaitingGetCaps {
        tl: next_tl,
        remote_seid,
    };
    vec![send_msg(
        handle,
        cid,
        next_tl,
        MessageType::Command,
        SignalId::GetCapabilities,
        vec![(remote_seid & 0x3F) << 2],
    )]
}

fn send_set_config_from_caps(
    peer: &mut PeerState,
    handle: ConnHandle,
    cid: u16,
    remote_seid: u8,
    raw_caps: &[u8],
) -> Vec<AvdtpAction> {
    let config = decode_capabilities(raw_caps)
        .ok()
        .and_then(|caps| select_sbc_from_caps(&caps));
    let Some(config) = config else {
        return try_next_source_seid(peer, handle, cid);
    };
    let next_tl = peer.alloc_tl();
    peer.initiator_phase = InitiatorPhase::AwaitingSetConfig {
        tl: next_tl,
        remote_seid,
        config,
    };
    let mut params = vec![(remote_seid & 0x3F) << 2, (LOCAL_SINK_SEID & 0x3F) << 2];
    params.extend_from_slice(&sbc_capabilities_wire(config));
    vec![send_msg(
        handle,
        cid,
        next_tl,
        MessageType::Command,
        SignalId::SetConfiguration,
        params,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::avdtp::codec::{
        AvdtpErrorCode, CAT_MEDIA_CODEC, CODEC_TYPE_SBC, MEDIA_TYPE_AUDIO, MessageType, SeidInfo,
        ServiceCapability, SignalId, SignalingMessage, SignalingReassembler, TSEP_SOURCE,
        encode_capabilities, encode_signaling,
    };
    use crate::l2cap::PSM_AVDTP;

    fn decode_single(payload: &[u8]) -> SignalingMessage {
        let mut r = SignalingReassembler::new();
        r.push_packet(payload)
            .expect("valid signaling PDU")
            .expect("single-packet message")
    }

    fn extract_signaling(actions: &[AvdtpAction]) -> Vec<(ConnHandle, u16, SignalingMessage)> {
        actions
            .iter()
            .filter_map(|a| match a {
                AvdtpAction::SendSignaling {
                    handle,
                    local_cid,
                    payload,
                } => Some((*handle, *local_cid, decode_single(payload))),
                _ => None,
            })
            .collect()
    }

    fn valid_sbc_44k_joint_stereo() -> SbcCodecInfo {
        SbcCodecInfo {
            frequency_mask: 0x02,    // 44.1 kHz
            channel_mode_mask: 0x01, // Joint Stereo
            block_len_mask: 0x01,    // 16 blocks
            subbands_mask: 0x01,     // 8 subbands
            allocation_mask: 0x01,   // Loudness
            min_bitpool: 2,
            max_bitpool: 53,
        }
    }

    fn valid_sbc_48k_stereo() -> SbcCodecInfo {
        SbcCodecInfo {
            frequency_mask: 0x01,    // 48 kHz
            channel_mode_mask: 0x02, // Stereo
            block_len_mask: 0x01,    // 16 blocks
            subbands_mask: 0x01,     // 8 subbands
            allocation_mask: 0x01,   // Loudness
            min_bitpool: 2,
            max_bitpool: 53,
        }
    }

    fn set_config_cmd(tl: u8, acp_seid: u8, int_seid: u8, caps: &[ServiceCapability]) -> Vec<u8> {
        let mut params = vec![acp_seid << 2, int_seid << 2];
        params.extend_from_slice(&encode_capabilities(caps));
        encode_signaling(&SignalingMessage {
            transaction_label: tl,
            message_type: MessageType::Command,
            signal_id: SignalId::SetConfiguration,
            params,
        })
    }

    fn sbc_caps(cfg: SbcCodecInfo) -> Vec<ServiceCapability> {
        vec![
            ServiceCapability::MediaTransport,
            ServiceCapability::MediaCodec {
                media_type: MEDIA_TYPE_AUDIO,
                codec_type: CODEC_TYPE_SBC,
                info: cfg.encode().to_vec(),
            },
        ]
    }

    fn open_and_configure_to_open(mgr: &mut AvdtpManager, handle: ConnHandle, sig_cid: u16) -> SbcCodecInfo {
        let cfg = valid_sbc_44k_joint_stereo();
        assert!(mgr.on_channel_opened(handle, sig_cid, 100).is_empty());
        let sc = set_config_cmd(1, LOCAL_SINK_SEID, 3, &sbc_caps(cfg));
        let actions = mgr.on_channel_data(handle, sig_cid, &sc);
        assert!(actions.contains(&AvdtpAction::StreamConfigured {
            handle: ConnHandle::new(handle.raw()),
            config: cfg,
        }));
        let open_cmd = encode_signaling(&SignalingMessage {
            transaction_label: 2,
            message_type: MessageType::Command,
            signal_id: SignalId::Open,
            params: vec![LOCAL_SINK_SEID << 2],
        });
        let actions = mgr.on_channel_data(handle, sig_cid, &open_cmd);
        let sigs = extract_signaling(&actions);
        assert_eq!(sigs.len(), 1);
        assert_eq!(sigs[0].2.message_type, MessageType::ResponseAccept);
        assert_eq!(sigs[0].2.signal_id, SignalId::Open);
        assert_eq!(mgr.sep_state(handle), SepState::Open);
        cfg
    }

    #[test]
    fn acceptor_full_stream_lifecycle() {
        let mut mgr = AvdtpManager::new();
        let h_raw = ConnHandle::new(0x0040);
        let h_flagged = ConnHandle(0x2040);
        let sig_cid = 0x0041;
        let media_cid = 0x0042;
        let cfg = valid_sbc_44k_joint_stereo();

        mgr.on_channel_opened(h_flagged, sig_cid, 0);
        assert_eq!(mgr.sep_state(h_raw), SepState::Idle);

        // Exact 2-byte Discover command [0x00, 0x01] from M2 Redmi Note 14 log.
        let actions = mgr.on_channel_data(h_flagged, sig_cid, &[0x00, 0x01]);
        let sigs = extract_signaling(&actions);
        assert_eq!(sigs.len(), 1);
        assert_eq!(sigs[0].0, h_raw);
        assert_eq!(sigs[0].1, sig_cid);
        assert_eq!(sigs[0].2.transaction_label, 0);
        assert_eq!(sigs[0].2.message_type, MessageType::ResponseAccept);
        assert_eq!(sigs[0].2.signal_id, SignalId::Discover);
        assert_eq!(sigs[0].2.params, [0x04, 0x08]); // SEID=1, in_use=false, Audio, Sink

        let expected_caps_wire = encode_capabilities(&sbc_caps(SbcCodecInfo::sink_capabilities()));

        // GetAllCapabilities (0x0C)
        let get_all = encode_signaling(&SignalingMessage {
            transaction_label: 1,
            message_type: MessageType::Command,
            signal_id: SignalId::GetAllCapabilities,
            params: vec![LOCAL_SINK_SEID << 2],
        });
        let sigs = extract_signaling(&mgr.on_channel_data(h_raw, sig_cid, &get_all));
        assert_eq!(sigs.len(), 1);
        assert_eq!(sigs[0].2.transaction_label, 1);
        assert_eq!(sigs[0].2.message_type, MessageType::ResponseAccept);
        assert_eq!(sigs[0].2.signal_id, SignalId::GetAllCapabilities);
        assert_eq!(sigs[0].2.params, expected_caps_wire);

        // GetCapabilities (0x02)
        let get_caps = encode_signaling(&SignalingMessage {
            transaction_label: 2,
            message_type: MessageType::Command,
            signal_id: SignalId::GetCapabilities,
            params: vec![LOCAL_SINK_SEID << 2],
        });
        let sigs = extract_signaling(&mgr.on_channel_data(h_raw, sig_cid, &get_caps));
        assert_eq!(sigs.len(), 1);
        assert_eq!(sigs[0].2.transaction_label, 2);
        assert_eq!(sigs[0].2.message_type, MessageType::ResponseAccept);
        assert_eq!(sigs[0].2.signal_id, SignalId::GetCapabilities);
        assert_eq!(sigs[0].2.params, expected_caps_wire);

        // SetConfiguration (44.1 kHz JointStereo)
        let sc = set_config_cmd(3, LOCAL_SINK_SEID, 5, &sbc_caps(cfg));
        let actions = mgr.on_channel_data(h_raw, sig_cid, &sc);
        let sigs = extract_signaling(&actions);
        assert_eq!(sigs.len(), 1);
        assert_eq!(sigs[0].2.transaction_label, 3);
        assert_eq!(sigs[0].2.message_type, MessageType::ResponseAccept);
        assert_eq!(sigs[0].2.signal_id, SignalId::SetConfiguration);
        assert!(actions.contains(&AvdtpAction::StreamConfigured {
            handle: h_raw,
            config: cfg,
        }));
        assert_eq!(mgr.sep_state(h_raw), SepState::Configured);
        assert_eq!(mgr.active_config(h_raw), Some(cfg));

        // Discover now shows in_use=true ([0x06, 0x08]).
        let sigs = extract_signaling(&mgr.on_channel_data(h_raw, sig_cid, &[0x40, 0x01]));
        assert_eq!(sigs[0].2.params, [0x06, 0x08]);

        // GetConfiguration returns active config.
        let get_cfg = encode_signaling(&SignalingMessage {
            transaction_label: 5,
            message_type: MessageType::Command,
            signal_id: SignalId::GetConfiguration,
            params: vec![LOCAL_SINK_SEID << 2],
        });
        let sigs = extract_signaling(&mgr.on_channel_data(h_raw, sig_cid, &get_cfg));
        assert_eq!(sigs.len(), 1);
        assert_eq!(sigs[0].2.message_type, MessageType::ResponseAccept);
        assert_eq!(sigs[0].2.signal_id, SignalId::GetConfiguration);
        assert_eq!(sigs[0].2.params, encode_capabilities(&sbc_caps(cfg)));

        // Open
        let open_cmd = encode_signaling(&SignalingMessage {
            transaction_label: 6,
            message_type: MessageType::Command,
            signal_id: SignalId::Open,
            params: vec![LOCAL_SINK_SEID << 2],
        });
        let sigs = extract_signaling(&mgr.on_channel_data(h_raw, sig_cid, &open_cmd));
        assert_eq!(sigs.len(), 1);
        assert_eq!(sigs[0].2.message_type, MessageType::ResponseAccept);
        assert_eq!(sigs[0].2.signal_id, SignalId::Open);
        assert_eq!(mgr.sep_state(h_raw), SepState::Open);

        // 2nd PSM_AVDTP channel registers as Media channel (signaling not overwritten).
        let _ = mgr.on_channel_opened(h_raw, media_cid, 50);

        // 3rd PSM_AVDTP channel is rejected/closed with StatusChanged.
        let extra_actions = mgr.on_channel_opened(h_raw, 0x0043, 60);
        assert!(extra_actions.contains(&AvdtpAction::CloseL2capChannel {
            handle: h_raw,
            local_cid: 0x0043,
        }));
        assert!(
            extra_actions
                .iter()
                .any(|a| matches!(a, AvdtpAction::StatusChanged(_)))
        );

        // Start
        let start_cmd = encode_signaling(&SignalingMessage {
            transaction_label: 7,
            message_type: MessageType::Command,
            signal_id: SignalId::Start,
            params: vec![LOCAL_SINK_SEID << 2],
        });
        let actions = mgr.on_channel_data(h_raw, sig_cid, &start_cmd);
        let sigs = extract_signaling(&actions);
        assert_eq!(sigs.len(), 1);
        assert_eq!(sigs[0].2.message_type, MessageType::ResponseAccept);
        assert_eq!(sigs[0].2.signal_id, SignalId::Start);
        assert!(actions.contains(&AvdtpAction::StreamStarted {
            handle: h_raw,
            config: cfg,
        }));
        assert_eq!(mgr.sep_state(h_raw), SepState::Streaming);

        // Media channel payload yields MediaPacket.
        let rtp = vec![0x80, 0x60, 0x00, 0x01, 0xDE, 0xAD, 0xBE, 0xEF];
        let media_actions = mgr.on_channel_data(h_raw, media_cid, &rtp);
        assert_eq!(
            media_actions,
            vec![AvdtpAction::MediaPacket {
                handle: h_raw,
                payload: rtp.clone(),
            }]
        );

        // Suspend
        let suspend_cmd = encode_signaling(&SignalingMessage {
            transaction_label: 8,
            message_type: MessageType::Command,
            signal_id: SignalId::Suspend,
            params: vec![LOCAL_SINK_SEID << 2],
        });
        let actions = mgr.on_channel_data(h_raw, sig_cid, &suspend_cmd);
        let sigs = extract_signaling(&actions);
        assert_eq!(sigs.len(), 1);
        assert_eq!(sigs[0].2.message_type, MessageType::ResponseAccept);
        assert_eq!(sigs[0].2.signal_id, SignalId::Suspend);
        assert!(actions.contains(&AvdtpAction::StreamSuspended { handle: h_raw }));
        assert_eq!(mgr.sep_state(h_raw), SepState::Open);

        // Start again
        let start_again = encode_signaling(&SignalingMessage {
            transaction_label: 9,
            message_type: MessageType::Command,
            signal_id: SignalId::Start,
            params: vec![LOCAL_SINK_SEID << 2],
        });
        let actions = mgr.on_channel_data(h_raw, sig_cid, &start_again);
        assert!(actions.contains(&AvdtpAction::StreamStarted {
            handle: h_raw,
            config: cfg,
        }));
        assert_eq!(mgr.sep_state(h_raw), SepState::Streaming);

        // Close
        let close_cmd = encode_signaling(&SignalingMessage {
            transaction_label: 10,
            message_type: MessageType::Command,
            signal_id: SignalId::Close,
            params: vec![LOCAL_SINK_SEID << 2],
        });
        let actions = mgr.on_channel_data(h_raw, sig_cid, &close_cmd);
        let sigs = extract_signaling(&actions);
        assert_eq!(sigs.len(), 1);
        assert_eq!(sigs[0].2.message_type, MessageType::ResponseAccept);
        assert_eq!(sigs[0].2.signal_id, SignalId::Close);
        assert!(actions.contains(&AvdtpAction::CloseL2capChannel {
            handle: h_raw,
            local_cid: media_cid,
        }));
        assert!(actions.contains(&AvdtpAction::StreamClosed { handle: h_raw }));
        assert_eq!(mgr.sep_state(h_raw), SepState::Idle);
        assert_eq!(mgr.active_config(h_raw), None);
    }

    #[test]
    fn start_rejected_before_media_channel_open() {
        let mut mgr = AvdtpManager::new();
        let h = ConnHandle::new(0x0041);
        let sig_cid = 0x0040;
        open_and_configure_to_open(&mut mgr, h, sig_cid);

        let start_cmd = encode_signaling(&SignalingMessage {
            transaction_label: 4,
            message_type: MessageType::Command,
            signal_id: SignalId::Start,
            params: vec![LOCAL_SINK_SEID << 2],
        });
        let actions = mgr.on_channel_data(h, sig_cid, &start_cmd);
        let sigs = extract_signaling(&actions);
        assert_eq!(sigs.len(), 1);
        assert_eq!(sigs[0].2.message_type, MessageType::ResponseReject);
        assert_eq!(sigs[0].2.signal_id, SignalId::Start);
        assert_eq!(
            sigs[0].2.params,
            vec![LOCAL_SINK_SEID << 2, AvdtpErrorCode::BadState as u8]
        );
        assert_eq!(mgr.sep_state(h), SepState::Open);
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, AvdtpAction::StreamStarted { .. }))
        );
    }

    #[test]
    fn reconfigure_allowed_in_open_and_rejected_in_streaming() {
        let mut mgr = AvdtpManager::new();
        let h = ConnHandle::new(0x0042);
        let sig_cid = 0x0040;
        let media_cid = 0x0041;
        open_and_configure_to_open(&mut mgr, h, sig_cid);
        let _ = mgr.on_channel_opened(h, media_cid, 120);

        let new_cfg = valid_sbc_48k_stereo();
        let mut recfg_params = vec![LOCAL_SINK_SEID << 2];
        // AVDTP v1.3 §8.15.1: Reconfigure carries only application capabilities (no MediaTransport).
        recfg_params.extend_from_slice(&encode_capabilities(&[ServiceCapability::MediaCodec {
            media_type: MEDIA_TYPE_AUDIO,
            codec_type: CODEC_TYPE_SBC,
            info: new_cfg.encode().to_vec(),
        }]));
        let recfg_cmd = encode_signaling(&SignalingMessage {
            transaction_label: 5,
            message_type: MessageType::Command,
            signal_id: SignalId::Reconfigure,
            params: recfg_params,
        });
        let actions = mgr.on_channel_data(h, sig_cid, &recfg_cmd);
        let sigs = extract_signaling(&actions);
        assert_eq!(sigs.len(), 1);
        assert_eq!(sigs[0].2.message_type, MessageType::ResponseAccept);
        assert_eq!(sigs[0].2.signal_id, SignalId::Reconfigure);
        assert!(actions.contains(&AvdtpAction::StreamConfigured {
            handle: h,
            config: new_cfg,
        }));
        assert_eq!(mgr.active_config(h), Some(new_cfg));

        // Transition to Streaming.
        let start_cmd = encode_signaling(&SignalingMessage {
            transaction_label: 6,
            message_type: MessageType::Command,
            signal_id: SignalId::Start,
            params: vec![LOCAL_SINK_SEID << 2],
        });
        let _ = mgr.on_channel_data(h, sig_cid, &start_cmd);
        assert_eq!(mgr.sep_state(h), SepState::Streaming);

        // Reconfigure in Streaming must be rejected with [service_category, BadState].
        let recfg_cmd_2 = encode_signaling(&SignalingMessage {
            transaction_label: 7,
            message_type: MessageType::Command,
            signal_id: SignalId::Reconfigure,
            params: vec![
                LOCAL_SINK_SEID << 2,
                CAT_MEDIA_CODEC,
                0x06,
                0x00,
                0x00,
                0x21,
                0x15,
                0x02,
                0x35,
            ],
        });
        let actions = mgr.on_channel_data(h, sig_cid, &recfg_cmd_2);
        let sigs = extract_signaling(&actions);
        assert_eq!(sigs.len(), 1);
        assert_eq!(sigs[0].2.message_type, MessageType::ResponseReject);
        assert_eq!(sigs[0].2.signal_id, SignalId::Reconfigure);
        assert_eq!(sigs[0].2.params.len(), 2);
        assert_eq!(sigs[0].2.params[1], AvdtpErrorCode::BadState as u8);
        assert_eq!(mgr.active_config(h), Some(new_cfg));
    }

    #[test]
    fn set_configuration_rejects_bad_seid_busy_and_invalid_codec() {
        let mut mgr = AvdtpManager::new();
        let h = ConnHandle::new(0x0043);
        let sig_cid = 0x0040;
        let cfg = valid_sbc_44k_joint_stereo();
        mgr.on_channel_opened(h, sig_cid, 0);

        // Wrong ACP SEID -> BadAcpSeid (0x12).
        let bad_seid = set_config_cmd(1, 2, 1, &sbc_caps(cfg));
        let sigs = extract_signaling(&mgr.on_channel_data(h, sig_cid, &bad_seid));
        assert_eq!(sigs.len(), 1);
        assert_eq!(sigs[0].2.message_type, MessageType::ResponseReject);
        assert_eq!(sigs[0].2.params[1], AvdtpErrorCode::BadAcpSeid as u8);

        // Invalid SBC (32 kHz not supported) -> InvalidCapabilities (0x1A) with CAT_MEDIA_CODEC.
        let bad_sbc = SbcCodecInfo {
            frequency_mask: 0x04, // 32 kHz
            ..cfg
        };
        let bad_codec_cmd = set_config_cmd(2, LOCAL_SINK_SEID, 1, &sbc_caps(bad_sbc));
        let sigs = extract_signaling(&mgr.on_channel_data(h, sig_cid, &bad_codec_cmd));
        assert_eq!(sigs.len(), 1);
        assert_eq!(sigs[0].2.message_type, MessageType::ResponseReject);
        assert_eq!(
            sigs[0].2.params,
            vec![CAT_MEDIA_CODEC, AvdtpErrorCode::InvalidCapabilities as u8]
        );

        // Non-SBC codec (e.g. AAC 0x02) -> InvalidCapabilities (0x1A) with CAT_MEDIA_CODEC.
        let non_sbc = vec![
            ServiceCapability::MediaTransport,
            ServiceCapability::MediaCodec {
                media_type: MEDIA_TYPE_AUDIO,
                codec_type: 0x02,
                info: vec![0x80, 0x01, 0x04, 0x83],
            },
        ];
        let non_sbc_cmd = set_config_cmd(3, LOCAL_SINK_SEID, 1, &non_sbc);
        let sigs = extract_signaling(&mgr.on_channel_data(h, sig_cid, &non_sbc_cmd));
        assert_eq!(sigs.len(), 1);
        assert_eq!(sigs[0].2.message_type, MessageType::ResponseReject);
        assert_eq!(
            sigs[0].2.params,
            vec![CAT_MEDIA_CODEC, AvdtpErrorCode::InvalidCapabilities as u8]
        );

        // Valid config succeeds -> Configured.
        let good = set_config_cmd(4, LOCAL_SINK_SEID, 1, &sbc_caps(cfg));
        let _ = mgr.on_channel_data(h, sig_cid, &good);
        assert_eq!(mgr.sep_state(h), SepState::Configured);

        // Second SetConfiguration while Configured -> SepInUse (0x13).
        let busy = set_config_cmd(5, LOCAL_SINK_SEID, 1, &sbc_caps(cfg));
        let sigs = extract_signaling(&mgr.on_channel_data(h, sig_cid, &busy));
        assert_eq!(sigs.len(), 1);
        assert_eq!(sigs[0].2.message_type, MessageType::ResponseReject);
        assert_eq!(sigs[0].2.params[1], AvdtpErrorCode::SepInUse as u8);
    }

    #[test]
    fn unknown_signal_id_replies_general_reject_and_abort_resets() {
        let mut mgr = AvdtpManager::new();
        let h = ConnHandle::new(0x0044);
        let sig_cid = 0x0040;
        let media_cid = 0x0041;
        open_and_configure_to_open(&mut mgr, h, sig_cid);
        let _ = mgr.on_channel_opened(h, media_cid, 150);

        // Unknown signal ID 0x0D (DelayReport) with tl=9 -> raw [0x91, 0x0D].
        let unknown_cmd = [0x90, 0x0D, LOCAL_SINK_SEID << 2, 0x05, 0xDC];
        let actions = mgr.on_channel_data(h, sig_cid, &unknown_cmd);
        assert_eq!(
            actions,
            vec![AvdtpAction::SendSignaling {
                handle: h,
                local_cid: sig_cid,
                payload: vec![0x91, 0x0D],
            }]
        );

        // Abort from Open closes media channel and resets to Idle.
        let abort_cmd = encode_signaling(&SignalingMessage {
            transaction_label: 10,
            message_type: MessageType::Command,
            signal_id: SignalId::Abort,
            params: vec![LOCAL_SINK_SEID << 2],
        });
        let actions = mgr.on_channel_data(h, sig_cid, &abort_cmd);
        let sigs = extract_signaling(&actions);
        assert_eq!(sigs.len(), 1);
        assert_eq!(sigs[0].2.message_type, MessageType::ResponseAccept);
        assert_eq!(sigs[0].2.signal_id, SignalId::Abort);
        assert!(actions.contains(&AvdtpAction::CloseL2capChannel {
            handle: h,
            local_cid: media_cid,
        }));
        assert!(actions.contains(&AvdtpAction::StreamClosed { handle: h }));
        assert_eq!(mgr.sep_state(h), SepState::Idle);
        assert_eq!(mgr.active_config(h), None);
    }

    #[test]
    fn fallback_initiator_fires_after_2s_and_completes_open() {
        let mut mgr = AvdtpManager::new();
        let h = ConnHandle::new(0x0045);
        let sig_cid = 0x0050;

        mgr.on_link_encrypted(h, true, 1_000);
        assert!(mgr.tick(2_999).is_empty());
        assert_eq!(
            mgr.tick(3_000),
            vec![AvdtpAction::OpenL2capChannel {
                handle: h,
                psm: PSM_AVDTP,
            }]
        );
        // Does not re-fire on subsequent ticks.
        assert!(mgr.tick(5_000).is_empty());

        // Signaling channel opens -> initiator sends Discover.
        let actions = mgr.on_channel_opened(h, sig_cid, 3_050);
        let sigs = extract_signaling(&actions);
        assert_eq!(sigs.len(), 1);
        assert_eq!(sigs[0].2.message_type, MessageType::Command);
        assert_eq!(sigs[0].2.signal_id, SignalId::Discover);
        let disc_tl = sigs[0].2.transaction_label;

        // Peer replies with a Sink (skip) and an Audio Source SEID=2 (pick).
        let mut disc_params = Vec::new();
        disc_params.extend_from_slice(
            &SeidInfo {
                seid: 1,
                in_use: false,
                media_type: MEDIA_TYPE_AUDIO,
                tsep: 1, // Sink
            }
            .encode(),
        );
        disc_params.extend_from_slice(
            &SeidInfo {
                seid: 2,
                in_use: false,
                media_type: MEDIA_TYPE_AUDIO,
                tsep: TSEP_SOURCE,
            }
            .encode(),
        );
        let disc_rsp = encode_signaling(&SignalingMessage {
            transaction_label: disc_tl,
            message_type: MessageType::ResponseAccept,
            signal_id: SignalId::Discover,
            params: disc_params,
        });
        let sigs = extract_signaling(&mgr.on_channel_data(h, sig_cid, &disc_rsp));
        assert_eq!(sigs.len(), 1);
        assert_eq!(sigs[0].2.message_type, MessageType::Command);
        assert_eq!(sigs[0].2.signal_id, SignalId::GetAllCapabilities);
        assert_eq!(sigs[0].2.params, vec![2 << 2]);
        let gac_tl = sigs[0].2.transaction_label;

        // Reject GetAllCapabilities with NotSupportedCommand -> fallback to GetCapabilities.
        let gac_rej = encode_signaling(&SignalingMessage {
            transaction_label: gac_tl,
            message_type: MessageType::ResponseReject,
            signal_id: SignalId::GetAllCapabilities,
            params: vec![AvdtpErrorCode::NotSupportedCommand as u8],
        });
        let sigs = extract_signaling(&mgr.on_channel_data(h, sig_cid, &gac_rej));
        assert_eq!(sigs.len(), 1);
        assert_eq!(sigs[0].2.message_type, MessageType::Command);
        assert_eq!(sigs[0].2.signal_id, SignalId::GetCapabilities);
        assert_eq!(sigs[0].2.params, vec![2 << 2]);
        let gc_tl = sigs[0].2.transaction_label;

        // Peer replies with broad SBC source capabilities.
        let source_caps = SbcCodecInfo {
            frequency_mask: 0x0F,
            channel_mode_mask: 0x0F,
            block_len_mask: 0x0F,
            subbands_mask: 0x03,
            allocation_mask: 0x03,
            min_bitpool: 2,
            max_bitpool: 64,
        };
        let gc_rsp = encode_signaling(&SignalingMessage {
            transaction_label: gc_tl,
            message_type: MessageType::ResponseAccept,
            signal_id: SignalId::GetCapabilities,
            params: encode_capabilities(&sbc_caps(source_caps)),
        });
        let sigs = extract_signaling(&mgr.on_channel_data(h, sig_cid, &gc_rsp));
        assert_eq!(sigs.len(), 1);
        assert_eq!(sigs[0].2.message_type, MessageType::Command);
        assert_eq!(sigs[0].2.signal_id, SignalId::SetConfiguration);
        assert_eq!(sigs[0].2.params[0], 2 << 2);
        assert_eq!(sigs[0].2.params[1], LOCAL_SINK_SEID << 2);
        let expected_selected = source_caps.select_from_source().unwrap();
        assert_eq!(
            &sigs[0].2.params[2..],
            encode_capabilities(&sbc_caps(expected_selected)).as_slice()
        );
        let sc_tl = sigs[0].2.transaction_label;

        // Peer accepts SetConfiguration -> initiator emits StreamConfigured and sends Open.
        let sc_rsp = encode_signaling(&SignalingMessage {
            transaction_label: sc_tl,
            message_type: MessageType::ResponseAccept,
            signal_id: SignalId::SetConfiguration,
            params: Vec::new(),
        });
        let actions = mgr.on_channel_data(h, sig_cid, &sc_rsp);
        assert!(actions.contains(&AvdtpAction::StreamConfigured {
            handle: h,
            config: expected_selected,
        }));
        let sigs = extract_signaling(&actions);
        assert_eq!(sigs.len(), 1);
        assert_eq!(sigs[0].2.message_type, MessageType::Command);
        assert_eq!(sigs[0].2.signal_id, SignalId::Open);
        assert_eq!(sigs[0].2.params, vec![2 << 2]);
        let open_tl = sigs[0].2.transaction_label;
        assert_eq!(mgr.sep_state(h), SepState::Configured);

        // Peer accepts Open -> Open state + OpenL2capChannel(PSM_AVDTP) for Media channel.
        let open_rsp = encode_signaling(&SignalingMessage {
            transaction_label: open_tl,
            message_type: MessageType::ResponseAccept,
            signal_id: SignalId::Open,
            params: Vec::new(),
        });
        let actions = mgr.on_channel_data(h, sig_cid, &open_rsp);
        assert!(actions.contains(&AvdtpAction::OpenL2capChannel {
            handle: h,
            psm: PSM_AVDTP,
        }));
        assert_eq!(mgr.sep_state(h), SepState::Open);
        assert_eq!(mgr.active_config(h), Some(expected_selected));
    }

    #[test]
    fn initiator_yields_on_glare_when_peer_opens_first() {
        // Case A: peer opens PSM_AVDTP before fallback timer fires.
        let mut mgr = AvdtpManager::new();
        let h = ConnHandle::new(0x0046);
        mgr.on_link_encrypted(h, true, 1_000);
        let actions = mgr.on_channel_opened(h, 0x0040, 2_000);
        assert!(actions.is_empty());
        assert!(mgr.tick(3_000).is_empty());

        // Case B: fallback timer already fired (open_pending), peer opens first and sends Discover.
        let mut mgr = AvdtpManager::new();
        let h2 = ConnHandle::new(0x0047);
        let sig_cid = 0x0041;
        mgr.on_link_encrypted(h2, true, 1_000);
        assert_eq!(
            mgr.tick(3_000),
            vec![AvdtpAction::OpenL2capChannel {
                handle: h2,
                psm: PSM_AVDTP,
            }]
        );
        // Peer's incoming channel opens first; we send our Discover.
        let open_actions = mgr.on_channel_opened(h2, sig_cid, 3_010);
        assert_eq!(extract_signaling(&open_actions).len(), 1);

        // Peer sends Discover Command -> initiator yields and responds as acceptor.
        let peer_disc = mgr.on_channel_data(h2, sig_cid, &[0x00, 0x01]);
        let sigs = extract_signaling(&peer_disc);
        assert_eq!(sigs.len(), 1);
        assert_eq!(sigs[0].2.message_type, MessageType::ResponseAccept);
        assert_eq!(sigs[0].2.signal_id, SignalId::Discover);
        assert_eq!(sigs[0].2.params, [0x04, 0x08]);

        // Stale Discover response to our canceled initiator command is safely ignored.
        let disc_tl = extract_signaling(&open_actions)[0].2.transaction_label;
        let stale_rsp = encode_signaling(&SignalingMessage {
            transaction_label: disc_tl,
            message_type: MessageType::ResponseAccept,
            signal_id: SignalId::Discover,
            params: vec![0x08, 0x00],
        });
        assert!(mgr.on_channel_data(h2, sig_cid, &stale_rsp).is_empty());

        // Acceptor continues cleanly with SetConfiguration.
        let cfg = valid_sbc_44k_joint_stereo();
        let sc = set_config_cmd(1, LOCAL_SINK_SEID, 2, &sbc_caps(cfg));
        let sc_actions = mgr.on_channel_data(h2, sig_cid, &sc);
        assert!(sc_actions.contains(&AvdtpAction::StreamConfigured {
            handle: h2,
            config: cfg,
        }));
        assert_eq!(mgr.sep_state(h2), SepState::Configured);
    }

    #[test]
    fn channel_close_and_disconnect_reset_state_cleanly() {
        // Closing Media channel while Streaming emits StreamClosed and resets to Idle.
        let mut mgr = AvdtpManager::new();
        let h = ConnHandle::new(0x0048);
        let sig_cid = 0x0040;
        let media_cid = 0x0041;
        open_and_configure_to_open(&mut mgr, h, sig_cid);
        let _ = mgr.on_channel_opened(h, media_cid, 200);
        let start_cmd = encode_signaling(&SignalingMessage {
            transaction_label: 3,
            message_type: MessageType::Command,
            signal_id: SignalId::Start,
            params: vec![LOCAL_SINK_SEID << 2],
        });
        let _ = mgr.on_channel_data(h, sig_cid, &start_cmd);
        assert_eq!(mgr.sep_state(h), SepState::Streaming);

        let close_media = mgr.on_channel_closed(h, media_cid);
        assert_eq!(close_media, vec![AvdtpAction::StreamClosed { handle: h }]);
        assert_eq!(mgr.sep_state(h), SepState::Idle);
        assert_eq!(mgr.active_config(h), None);

        // Closing Signaling while Open+Media closes Media channel, emits StreamClosed, resets all state.
        let h2 = ConnHandle::new(0x0049);
        open_and_configure_to_open(&mut mgr, h2, sig_cid);
        let _ = mgr.on_channel_opened(h2, media_cid, 210);
        let close_sig = mgr.on_channel_closed(h2, sig_cid);
        assert!(close_sig.contains(&AvdtpAction::CloseL2capChannel {
            handle: h2,
            local_cid: media_cid,
        }));
        assert!(close_sig.contains(&AvdtpAction::StreamClosed { handle: h2 }));
        assert_eq!(mgr.sep_state(h2), SepState::Idle);
        assert_eq!(mgr.active_config(h2), None);

        // on_disconnect clears fallback timer and active state.
        let h3 = ConnHandle::new(0x004A);
        mgr.on_link_encrypted(h3, true, 1_000);
        assert!(mgr.on_disconnect(h3).is_empty());
        assert!(mgr.tick(5_000).is_empty());

        let h4 = ConnHandle::new(0x004B);
        open_and_configure_to_open(&mut mgr, h4, sig_cid);
        let disc_actions = mgr.on_disconnect(h4);
        assert_eq!(disc_actions, vec![AvdtpAction::StreamClosed { handle: h4 }]);
        assert_eq!(mgr.sep_state(h4), SepState::Idle);
        assert_eq!(mgr.active_config(h4), None);
    }

    #[test]
    fn fallback_initiator_skips_non_sbc_source_sep_and_selects_sbc() {
        let mut mgr = AvdtpManager::new();
        let h = ConnHandle::new(0x0050);
        let sig_cid = 0x0060;

        mgr.on_link_encrypted(h, true, 1_000);
        assert_eq!(
            mgr.tick(3_000),
            vec![AvdtpAction::OpenL2capChannel {
                handle: h,
                psm: PSM_AVDTP,
            }]
        );
        let open_actions = mgr.on_channel_opened(h, sig_cid, 3_010);
        let disc_tl = extract_signaling(&open_actions)[0].2.transaction_label;

        // Discover returns SEID 1 (unused Audio Source, will report AAC 0x02),
        // SEID 2 (unused Audio Source, will reject GetAllCapabilities),
        // and SEID 3 (unused Audio Source, SBC).
        let mut disc_params = Vec::new();
        for seid in [1u8, 2u8, 3u8] {
            disc_params.extend_from_slice(
                &SeidInfo {
                    seid,
                    in_use: false,
                    media_type: MEDIA_TYPE_AUDIO,
                    tsep: TSEP_SOURCE,
                }
                .encode(),
            );
        }
        let disc_rsp = encode_signaling(&SignalingMessage {
            transaction_label: disc_tl,
            message_type: MessageType::ResponseAccept,
            signal_id: SignalId::Discover,
            params: disc_params,
        });
        let sigs = extract_signaling(&mgr.on_channel_data(h, sig_cid, &disc_rsp));
        assert_eq!(sigs.len(), 1);
        assert_eq!(sigs[0].2.signal_id, SignalId::GetAllCapabilities);
        assert_eq!(sigs[0].2.params, vec![1 << 2]);
        let gac_1_tl = sigs[0].2.transaction_label;

        // SEID 1 replies with non-SBC codec (AAC 0x02) -> skip and query SEID 2.
        let aac_caps = encode_capabilities(&[
            ServiceCapability::MediaTransport,
            ServiceCapability::MediaCodec {
                media_type: MEDIA_TYPE_AUDIO,
                codec_type: 0x02, // AAC
                info: vec![0x80, 0x01, 0x04, 0x83],
            },
        ]);
        let gac_1_rsp = encode_signaling(&SignalingMessage {
            transaction_label: gac_1_tl,
            message_type: MessageType::ResponseAccept,
            signal_id: SignalId::GetAllCapabilities,
            params: aac_caps,
        });
        let sigs = extract_signaling(&mgr.on_channel_data(h, sig_cid, &gac_1_rsp));
        assert_eq!(sigs.len(), 1);
        assert_eq!(sigs[0].2.signal_id, SignalId::GetAllCapabilities);
        assert_eq!(sigs[0].2.params, vec![2 << 2]);
        let gac_2_tl = sigs[0].2.transaction_label;

        // SEID 2 rejects GetAllCapabilities (not NotSupportedCommand) -> skip and query SEID 3.
        let gac_2_rej = encode_signaling(&SignalingMessage {
            transaction_label: gac_2_tl,
            message_type: MessageType::ResponseReject,
            signal_id: SignalId::GetAllCapabilities,
            params: vec![AvdtpErrorCode::BadState as u8],
        });
        let sigs = extract_signaling(&mgr.on_channel_data(h, sig_cid, &gac_2_rej));
        assert_eq!(sigs.len(), 1);
        assert_eq!(sigs[0].2.signal_id, SignalId::GetAllCapabilities);
        assert_eq!(sigs[0].2.params, vec![3 << 2]);
        let gac_3_tl = sigs[0].2.transaction_label;

        // SEID 3 replies with valid SBC capabilities -> SetConfiguration targets SEID 3.
        let sbc_source = SbcCodecInfo {
            frequency_mask: 0x0F,
            channel_mode_mask: 0x0F,
            block_len_mask: 0x0F,
            subbands_mask: 0x03,
            allocation_mask: 0x03,
            min_bitpool: 2,
            max_bitpool: 53,
        };
        let gac_3_rsp = encode_signaling(&SignalingMessage {
            transaction_label: gac_3_tl,
            message_type: MessageType::ResponseAccept,
            signal_id: SignalId::GetAllCapabilities,
            params: encode_capabilities(&sbc_caps(sbc_source)),
        });
        let sigs = extract_signaling(&mgr.on_channel_data(h, sig_cid, &gac_3_rsp));
        assert_eq!(sigs.len(), 1);
        assert_eq!(sigs[0].2.message_type, MessageType::Command);
        assert_eq!(sigs[0].2.signal_id, SignalId::SetConfiguration);
        assert_eq!(sigs[0].2.params[0], 3 << 2);
        assert_eq!(sigs[0].2.params[1], LOCAL_SINK_SEID << 2);
    }

    #[test]
    fn channel_open_failed_handles_signaling_and_media_cleanly() {
        // 1. Signaling open failure when idle clears initiator_open_pending and emits StatusChanged.
        let mut mgr = AvdtpManager::new();
        let h = ConnHandle::new(0x0051);
        mgr.on_link_encrypted(h, true, 1_000);
        assert_eq!(
            mgr.tick(3_000),
            vec![AvdtpAction::OpenL2capChannel {
                handle: h,
                psm: PSM_AVDTP,
            }]
        );
        let fail_actions = mgr.on_channel_open_failed(h, 0x0040);
        assert_eq!(fail_actions.len(), 1);
        assert!(matches!(fail_actions[0], AvdtpAction::StatusChanged(_)));
        assert_eq!(mgr.sep_state(h), SepState::Idle);
        // After failure, a new encrypted event can schedule fallback again.
        mgr.on_link_encrypted(h, true, 4_000);
        assert_eq!(
            mgr.tick(6_000),
            vec![AvdtpAction::OpenL2capChannel {
                handle: h,
                psm: PSM_AVDTP,
            }]
        );

        // 2. Late open failure when signaling is already open and no media open is pending
        //    does not disturb the active signaling channel or SEP state.
        let mut mgr = AvdtpManager::new();
        let h2 = ConnHandle::new(0x0052);
        let sig_cid = 0x0041;
        open_and_configure_to_open(&mut mgr, h2, sig_cid);
        assert!(mgr.on_channel_open_failed(h2, 0x0042).is_empty());
        assert_eq!(mgr.sep_state(h2), SepState::Open);
        assert!(mgr.active_config(h2).is_some());

        // 3. Media open failure after initiator Open resets stream and emits StreamClosed.
        let mut mgr = AvdtpManager::new();
        let h3 = ConnHandle::new(0x0053);
        let sig_cid_3 = 0x0043;
        mgr.on_link_encrypted(h3, true, 1_000);
        let _ = mgr.tick(3_000);
        let open_actions = mgr.on_channel_opened(h3, sig_cid_3, 3_010);
        let disc_tl = extract_signaling(&open_actions)[0].2.transaction_label;
        let disc_rsp = encode_signaling(&SignalingMessage {
            transaction_label: disc_tl,
            message_type: MessageType::ResponseAccept,
            signal_id: SignalId::Discover,
            params: SeidInfo {
                seid: 2,
                in_use: false,
                media_type: MEDIA_TYPE_AUDIO,
                tsep: TSEP_SOURCE,
            }
            .encode()
            .to_vec(),
        });
        let gac_tl = extract_signaling(&mgr.on_channel_data(h3, sig_cid_3, &disc_rsp))[0]
            .2
            .transaction_label;
        let gac_rsp = encode_signaling(&SignalingMessage {
            transaction_label: gac_tl,
            message_type: MessageType::ResponseAccept,
            signal_id: SignalId::GetAllCapabilities,
            params: encode_capabilities(&sbc_caps(valid_sbc_44k_joint_stereo())),
        });
        let sc_tl = extract_signaling(&mgr.on_channel_data(h3, sig_cid_3, &gac_rsp))[0]
            .2
            .transaction_label;
        let sc_rsp = encode_signaling(&SignalingMessage {
            transaction_label: sc_tl,
            message_type: MessageType::ResponseAccept,
            signal_id: SignalId::SetConfiguration,
            params: Vec::new(),
        });
        let open_tl = extract_signaling(&mgr.on_channel_data(h3, sig_cid_3, &sc_rsp))[0]
            .2
            .transaction_label;
        let open_rsp = encode_signaling(&SignalingMessage {
            transaction_label: open_tl,
            message_type: MessageType::ResponseAccept,
            signal_id: SignalId::Open,
            params: Vec::new(),
        });
        let open_media_actions = mgr.on_channel_data(h3, sig_cid_3, &open_rsp);
        assert!(open_media_actions.contains(&AvdtpAction::OpenL2capChannel {
            handle: h3,
            psm: PSM_AVDTP,
        }));
        assert_eq!(mgr.sep_state(h3), SepState::Open);

        let media_fail = mgr.on_channel_open_failed(h3, 0x0044);
        assert!(media_fail.contains(&AvdtpAction::StreamClosed { handle: h3 }));
        assert!(
            media_fail
                .iter()
                .any(|a| matches!(a, AvdtpAction::StatusChanged(_)))
        );
        assert_eq!(mgr.sep_state(h3), SepState::Idle);
        assert_eq!(mgr.active_config(h3), None);
    }
}
