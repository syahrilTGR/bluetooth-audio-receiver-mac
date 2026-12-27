//! USB HCI transport for CSR8510 Bluetooth dongle via nusb.

pub mod hotplug;

pub use hotplug::{
    has_csr_dongle_connected, is_csr_dongle, CsrHotplugWatcher, DongleHotplugEvent,
    HotplugTracker,
};

use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use bt_core::hci::codec::{encode_command, is_forbidden_csr_command, HciCommand};
use nusb::descriptors::{InterfaceDescriptor, TransferType};
use nusb::transfer::{
    Buffer, Bulk, ControlOut, ControlType, Direction, In, Interrupt, Out, Recipient, TransferError,
};
use nusb::{Endpoint, Interface, MaybeFuture};

pub const CSR_VID: u16 = 0x0a12;
pub const CSR_PID: u16 = 0x0001;

const READ_TIMEOUT: Duration = Duration::from_millis(250);
const TX_TIMEOUT: Duration = Duration::from_secs(2);
const EVENT_READER_BUF_SIZE: usize = 512;
const ACL_READER_BUF_SIZE: usize = 2048;

/// Discovered USB endpoint addresses for HCI events and ACL data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsbEndpoints {
    pub event_in: u8,
    pub acl_in: u8,
    pub acl_out: u8,
}

/// Packets received from the dongle's parallel USB reader threads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UsbRxPacket {
    Event(Vec<u8>),
    Acl(Vec<u8>),
    Disconnected(String),
}

/// Errors produced by the `bt-usb` transport layer.
#[derive(Debug, thiserror::Error)]
pub enum UsbError {
    #[error("CSR8510 Bluetooth dongle (0a12:0001) not found")]
    DeviceNotFound,
    #[error("missing required USB endpoint: {0}")]
    MissingEndpoint(&'static str),
    #[error("blocked forbidden CSR8510 HCI command opcode 0x{0:04X}")]
    ForbiddenCsrCommand(u16),
    #[error("USB device disconnected: {0}")]
    Disconnected(String),
    #[error("USB I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("nusb error: {0}")]
    Nusb(String),
}

fn read_remaining_exact<R: Read>(reader: &mut R, dst: &mut [u8], label: &str) -> Result<(), UsbError> {
    reader.read_exact(dst).map_err(|e| match e.kind() {
        io::ErrorKind::UnexpectedEof => {
            UsbError::Disconnected(format!("truncated {label} frame: {e}"))
        }
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => {
            UsbError::Disconnected(format!("timed out mid-frame reading {label}: {e}"))
        }
        _ => UsbError::Io(e),
    })
}

fn read_frame_exact<R: Read>(
    reader: &mut R,
    header_len: usize,
    payload_len_fn: impl FnOnce(&[u8]) -> usize,
    label: &str,
) -> Result<Vec<u8>, UsbError> {
    let mut first = [0u8; 1];
    loop {
        match reader.read(&mut first) {
            Ok(0) => {
                return Err(UsbError::Disconnected(format!(
                    "unexpected EOF reading {label} header"
                )));
            }
            Ok(_) => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            // Surface first-byte timeout/WouldBlock so reader loops can check `stop` and retry.
            Err(e) => return Err(UsbError::Io(e)),
        }
    }

    let mut frame = vec![0u8; header_len];
    frame[0] = first[0];
    read_remaining_exact(reader, &mut frame[1..], label)?;

    let payload_len = payload_len_fn(&frame);
    if payload_len > 0 {
        frame.resize(header_len + payload_len, 0);
        read_remaining_exact(reader, &mut frame[header_len..], label)?;
    }

    Ok(frame)
}

/// Reads a single HCI event frame (`event_code`, `param_len`, `params...`).
pub fn read_hci_event_frame<R: Read>(reader: &mut R) -> Result<Vec<u8>, UsbError> {
    read_frame_exact(reader, 2, |hdr| hdr[1] as usize, "HCI event")
}

/// Reads a single HCI ACL data frame (`handle+flags LE`, `data_len LE`, `data...`).
pub fn read_hci_acl_frame<R: Read>(reader: &mut R) -> Result<Vec<u8>, UsbError> {
    read_frame_exact(
        reader,
        4,
        |hdr| u16::from_le_bytes([hdr[2], hdr[3]]) as usize,
        "HCI ACL",
    )
}

/// Validates HCI command framing and blocks opcodes known to hang CSR8510 clones.
pub fn check_tx_command(raw: &[u8]) -> Result<(), UsbError> {
    if raw.len() < 3 {
        return Err(UsbError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("HCI command too short: {} bytes (minimum 3)", raw.len()),
        )));
    }
    let param_len = raw[2] as usize;
    if raw.len() != 3 + param_len {
        return Err(UsbError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "HCI command length mismatch: header declares {param_len} param bytes, got {}",
                raw.len() - 3
            ),
        )));
    }
    let opcode = u16::from_le_bytes([raw[0], raw[1]]);
    if is_forbidden_csr_command(opcode, &raw[3..]) {
        return Err(UsbError::ForbiddenCsrCommand(opcode));
    }
    Ok(())
}

/// Discovers HCI Interrupt IN, Bulk IN, and Bulk OUT endpoints from an interface descriptor.
pub fn discover_endpoints(interface_desc: InterfaceDescriptor<'_>) -> Result<UsbEndpoints, UsbError> {
    let mut event_in = None;
    let mut acl_in = None;
    let mut acl_out = None;

    for ep in interface_desc.endpoints() {
        match (ep.transfer_type(), ep.direction()) {
            (TransferType::Interrupt, Direction::In) if event_in.is_none() => {
                event_in = Some(ep.address());
            }
            (TransferType::Bulk, Direction::In) if acl_in.is_none() => {
                acl_in = Some(ep.address());
            }
            (TransferType::Bulk, Direction::Out) if acl_out.is_none() => {
                acl_out = Some(ep.address());
            }
            _ => {}
        }
    }

    Ok(UsbEndpoints {
        event_in: event_in.ok_or(UsbError::MissingEndpoint("interrupt IN (HCI event)"))?,
        acl_in: acl_in.ok_or(UsbError::MissingEndpoint("bulk IN (HCI ACL)"))?,
        acl_out: acl_out.ok_or(UsbError::MissingEndpoint("bulk OUT (HCI ACL)"))?,
    })
}

fn run_reader_loop<R, F>(
    mut reader: R,
    read_frame: F,
    tx: mpsc::Sender<UsbRxPacket>,
    wrap: fn(Vec<u8>) -> UsbRxPacket,
    stop: Arc<AtomicBool>,
    disconnected: Arc<AtomicBool>,
    label: &'static str,
) where
    R: Read,
    F: Fn(&mut R) -> Result<Vec<u8>, UsbError>,
{
    while !stop.load(Ordering::Acquire) {
        match read_frame(&mut reader) {
            Ok(frame) => {
                if tx.send(wrap(frame)).is_err() {
                    break;
                }
            }
            Err(UsbError::Io(e))
                if matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock) =>
            {
                continue;
            }
            Err(err) => {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                tracing::warn!(reader = label, error = %err, "USB reader exiting");
                disconnected.store(true, Ordering::Release);
                let _ = tx.send(UsbRxPacket::Disconnected(format!("{label}: {err}")));
                break;
            }
        }
    }
}

/// Blocking/threaded USB HCI transport backed by `nusb`.
pub struct UsbTransport {
    interface: Interface,
    acl_out: Mutex<Endpoint<Bulk, Out>>,
    endpoints: UsbEndpoints,
    rx: mpsc::Receiver<UsbRxPacket>,
    stop: Arc<AtomicBool>,
    disconnected: Arc<AtomicBool>,
    event_thread: Option<JoinHandle<()>>,
    acl_thread: Option<JoinHandle<()>>,
}

impl UsbTransport {
    pub fn open_csr_dongle() -> Result<Self, UsbError> {
        let info = nusb::list_devices()
            .wait()
            .map_err(|e| UsbError::Nusb(e.to_string()))?
            .find(|d| d.vendor_id() == CSR_VID && d.product_id() == CSR_PID)
            .ok_or(UsbError::DeviceNotFound)?;

        let device = info.open().wait().map_err(|e| UsbError::Nusb(e.to_string()))?;
        if !matches!(device.active_configuration(), Ok(cfg) if cfg.configuration_value() == 1) {
            device
                .set_configuration(1)
                .wait()
                .map_err(|e| UsbError::Nusb(e.to_string()))?;
        }

        let interface = device
            .claim_interface(0)
            .wait()
            .map_err(|e| UsbError::Nusb(e.to_string()))?;

        let intf_desc = interface
            .descriptor()
            .ok_or(UsbError::MissingEndpoint("interface 0 descriptor"))?;
        let endpoints = discover_endpoints(intf_desc)?;

        let mut event_reader = interface
            .endpoint::<Interrupt, In>(endpoints.event_in)
            .map_err(|e| UsbError::Nusb(e.to_string()))?
            .reader(EVENT_READER_BUF_SIZE);
        event_reader.set_read_timeout(READ_TIMEOUT);

        let mut acl_reader = interface
            .endpoint::<Bulk, In>(endpoints.acl_in)
            .map_err(|e| UsbError::Nusb(e.to_string()))?
            .reader(ACL_READER_BUF_SIZE);
        acl_reader.set_read_timeout(READ_TIMEOUT);

        let acl_out = interface
            .endpoint::<Bulk, Out>(endpoints.acl_out)
            .map_err(|e| UsbError::Nusb(e.to_string()))?;

        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let disconnected = Arc::new(AtomicBool::new(false));

        let event_thread = thread::Builder::new()
            .name("hci-event-rx".into())
            .spawn({
                let tx = tx.clone();
                let stop = Arc::clone(&stop);
                let disconnected = Arc::clone(&disconnected);
                move || {
                    run_reader_loop(
                        event_reader,
                        read_hci_event_frame,
                        tx,
                        UsbRxPacket::Event,
                        stop,
                        disconnected,
                        "hci-event-rx",
                    );
                }
            })?;

        let acl_thread = match thread::Builder::new()
            .name("hci-acl-rx".into())
            .spawn({
                let stop = Arc::clone(&stop);
                let disconnected = Arc::clone(&disconnected);
                move || {
                    run_reader_loop(
                        acl_reader,
                        read_hci_acl_frame,
                        tx,
                        UsbRxPacket::Acl,
                        stop,
                        disconnected,
                        "hci-acl-rx",
                    );
                }
            }) {
            Ok(handle) => handle,
            Err(err) => {
                stop.store(true, Ordering::Release);
                let _ = event_thread.join();
                return Err(UsbError::Io(err));
            }
        };

        tracing::info!(
            event_in = format_args!("0x{:02X}", endpoints.event_in),
            acl_in = format_args!("0x{:02X}", endpoints.acl_in),
            acl_out = format_args!("0x{:02X}", endpoints.acl_out),
            "opened CSR8510 dongle"
        );

        Ok(Self {
            interface,
            acl_out: Mutex::new(acl_out),
            endpoints,
            rx,
            stop,
            disconnected,
            event_thread: Some(event_thread),
            acl_thread: Some(acl_thread),
        })
    }

    pub fn endpoints(&self) -> UsbEndpoints {
        self.endpoints
    }

    pub fn rx(&self) -> &mpsc::Receiver<UsbRxPacket> {
        &self.rx
    }

    fn map_transfer_err(&self, err: TransferError) -> UsbError {
        if err == TransferError::Disconnected {
            self.disconnected.store(true, Ordering::Release);
            UsbError::Disconnected(err.to_string())
        } else {
            UsbError::Nusb(err.to_string())
        }
    }

    pub fn send_command(&self, raw: &[u8]) -> Result<(), UsbError> {
        check_tx_command(raw)?;
        self.interface
            .control_out(
                ControlOut {
                    control_type: ControlType::Class,
                    recipient: Recipient::Device,
                    request: 0,
                    value: 0,
                    index: 0,
                    data: raw,
                },
                TX_TIMEOUT,
            )
            .wait()
            .map_err(|e| self.map_transfer_err(e))
    }

    pub fn send_acl(&self, raw: &[u8]) -> Result<(), UsbError> {
        let mut ep = self.acl_out.lock().unwrap_or_else(|p| p.into_inner());
        ep.transfer_blocking(Buffer::from(raw.to_vec()), TX_TIMEOUT)
            .into_result()
            .map(|_| ())
            .map_err(|e| self.map_transfer_err(e))
    }

    fn stop_and_join(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.event_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.acl_thread.take() {
            let _ = handle.join();
        }
    }

    pub fn shutdown(mut self, send_reset: bool) {
        if send_reset && !self.disconnected.load(Ordering::Acquire) {
            let reset = encode_command(&HciCommand::Reset);
            if let Err(err) = self.send_command(&reset) {
                tracing::debug!(error = %err, "best-effort HCI_Reset failed during shutdown");
            }
        }
        self.stop_and_join();
    }
}

impl Drop for UsbTransport {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::io::Cursor;

    struct ScriptedReader {
        steps: VecDeque<io::Result<Vec<u8>>>,
    }

    impl ScriptedReader {
        fn new(steps: Vec<io::Result<Vec<u8>>>) -> Self {
            Self {
                steps: steps.into_iter().collect(),
            }
        }
    }

    impl Read for ScriptedReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            match self.steps.pop_front() {
                Some(Ok(bytes)) => {
                    assert!(
                        bytes.len() <= buf.len(),
                        "scripted chunk {} larger than caller buffer {}",
                        bytes.len(),
                        buf.len()
                    );
                    buf[..bytes.len()].copy_from_slice(&bytes);
                    Ok(bytes.len())
                }
                Some(Err(e)) => Err(e),
                None => Ok(0),
            }
        }
    }

    #[test]
    fn read_hci_event_frame_reads_exact_and_zero_param() {
        let mut data = vec![0x0E, 0x00];
        let disconn = vec![0x05, 0x04, 0x00, 0x42, 0x00, 0x13];
        data.extend_from_slice(&disconn);
        let mut cursor = Cursor::new(data);

        assert_eq!(read_hci_event_frame(&mut cursor).unwrap(), vec![0x0E, 0x00]);
        assert_eq!(read_hci_event_frame(&mut cursor).unwrap(), disconn);
    }

    #[test]
    fn read_hci_acl_frame_reads_exact_length() {
        let acl = vec![0x42, 0x20, 0x05, 0x00, 0x11, 0x22, 0x33, 0x44, 0x55];
        let mut cursor = Cursor::new(acl.clone());

        assert_eq!(read_hci_acl_frame(&mut cursor).unwrap(), acl);
    }

    #[test]
    fn truncated_frame_returns_disconnected() {
        let mut cursor = Cursor::new(vec![0x05, 0x04, 0x00]);
        assert!(matches!(
            read_hci_event_frame(&mut cursor),
            Err(UsbError::Disconnected(_))
        ));

        let mut short_hdr = Cursor::new(vec![0x05]);
        assert!(matches!(
            read_hci_event_frame(&mut short_hdr),
            Err(UsbError::Disconnected(_))
        ));

        let mut empty = Cursor::new(Vec::<u8>::new());
        assert!(matches!(
            read_hci_event_frame(&mut empty),
            Err(UsbError::Disconnected(_))
        ));

        let mut short_acl = Cursor::new(vec![0x42, 0x20, 0x05, 0x00, 0xAA, 0xBB]);
        assert!(matches!(
            read_hci_acl_frame(&mut short_acl),
            Err(UsbError::Disconnected(_))
        ));
    }

    #[test]
    fn validate_command_blocks_forbidden_csr_opcode() {
        let forbidden = [0x05, 0x0C, 0x01, 0x00];
        assert!(matches!(
            check_tx_command(&forbidden),
            Err(UsbError::ForbiddenCsrCommand(0x0C05))
        ));
    }

    #[test]
    fn check_tx_command_allows_safe_and_rejects_malformed() {
        assert!(check_tx_command(&[0x03, 0x0C, 0x00]).is_ok());
        // Set_Event_Filter with non-zero filter type is allowed by CSR guard.
        assert!(check_tx_command(&[0x05, 0x0C, 0x01, 0x01]).is_ok());
        // Too short (< 3 bytes).
        assert!(matches!(
            check_tx_command(&[0x03, 0x0C]),
            Err(UsbError::Io(_))
        ));
        // Length mismatch.
        assert!(matches!(
            check_tx_command(&[0x05, 0x0C, 0x02, 0x00]),
            Err(UsbError::Io(_))
        ));
    }

    #[test]
    fn first_byte_timeout_surfaces_io_timeout_and_midframe_timeout_disconnects() {
        let mut idle = ScriptedReader::new(vec![Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "idle timeout",
        ))]);
        match read_hci_event_frame(&mut idle) {
            Err(UsbError::Io(e)) => assert_eq!(e.kind(), io::ErrorKind::TimedOut),
            other => panic!("expected Io(TimedOut), got {other:?}"),
        }

        let mut midframe = ScriptedReader::new(vec![
            Ok(vec![0x05]),
            Err(io::Error::new(io::ErrorKind::TimedOut, "midframe stall")),
        ]);
        assert!(matches!(
            read_hci_event_frame(&mut midframe),
            Err(UsbError::Disconnected(_))
        ));
    }

    #[test]
    fn discover_endpoints_extracts_csr_layout_and_rejects_missing() {
        // Configuration descriptor (9) + Interface 0 descriptor (9) + 3 Endpoint descriptors (3 * 7 = 21) => total 39.
        let raw_cfg: Vec<u8> = vec![
            // Configuration descriptor
            9, 2, 39, 0, 1, 1, 0, 0xE0, 50,
            // Interface 0, alt 0, 3 endpoints, class 0xE0/0x01/0x01
            9, 4, 0, 0, 3, 0xE0, 0x01, 0x01, 0,
            // EP 0x81 Interrupt IN, max packet 16
            7, 5, 0x81, 0x03, 16, 0, 1,
            // EP 0x02 Bulk OUT, max packet 64
            7, 5, 0x02, 0x02, 64, 0, 0,
            // EP 0x82 Bulk IN, max packet 64
            7, 5, 0x82, 0x02, 64, 0, 0,
        ];
        let cfg = nusb::descriptors::ConfigurationDescriptor::new(&raw_cfg).unwrap();
        let intf = cfg.interface_alt_settings().next().unwrap();
        assert_eq!(
            discover_endpoints(intf).unwrap(),
            UsbEndpoints {
                event_in: 0x81,
                acl_in: 0x82,
                acl_out: 0x02,
            }
        );

        // Missing Bulk OUT (total = 9 + 9 + 14 = 32).
        let raw_missing: Vec<u8> = vec![
            9, 2, 32, 0, 1, 1, 0, 0xE0, 50,
            9, 4, 0, 0, 2, 0xE0, 0x01, 0x01, 0,
            7, 5, 0x81, 0x03, 16, 0, 1,
            7, 5, 0x82, 0x02, 64, 0, 0,
        ];
        let cfg_missing = nusb::descriptors::ConfigurationDescriptor::new(&raw_missing).unwrap();
        let intf_missing = cfg_missing.interface_alt_settings().next().unwrap();
        assert!(matches!(
            discover_endpoints(intf_missing),
            Err(UsbError::MissingEndpoint(_))
        ));
    }

    #[test]
    fn reader_loop_retries_timeout_then_delivers_event_and_reports_disconnect() {
        let reader = ScriptedReader::new(vec![
            Err(io::Error::new(io::ErrorKind::TimedOut, "idle 1")),
            Err(io::Error::new(io::ErrorKind::WouldBlock, "idle 2")),
            Ok(vec![0x0E]),
            Ok(vec![0x00]),
            // Next read hits EOF -> Disconnected
        ]);
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let disconnected = Arc::new(AtomicBool::new(false));

        run_reader_loop(
            reader,
            read_hci_event_frame,
            tx,
            UsbRxPacket::Event,
            Arc::clone(&stop),
            Arc::clone(&disconnected),
            "test-event-rx",
        );

        assert!(disconnected.load(Ordering::Acquire));
        assert_eq!(rx.recv().unwrap(), UsbRxPacket::Event(vec![0x0E, 0x00]));
        assert!(matches!(rx.recv().unwrap(), UsbRxPacket::Disconnected(_)));
    }

    #[test]
    fn reader_loop_stops_quietly_when_stop_flag_is_set() {
        struct StopOnFirstRead {
            stop: Arc<AtomicBool>,
        }

        impl Read for StopOnFirstRead {
            fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
                self.stop.store(true, Ordering::Release);
                Err(io::Error::new(io::ErrorKind::TimedOut, "idle"))
            }
        }

        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let disconnected = Arc::new(AtomicBool::new(false));
        let reader = StopOnFirstRead {
            stop: Arc::clone(&stop),
        };

        run_reader_loop(
            reader,
            read_hci_event_frame,
            tx,
            UsbRxPacket::Event,
            Arc::clone(&stop),
            Arc::clone(&disconnected),
            "test-stop-rx",
        );

        assert!(stop.load(Ordering::Acquire));
        assert!(!disconnected.load(Ordering::Acquire));
        assert!(rx.try_recv().is_err());
    }
}
