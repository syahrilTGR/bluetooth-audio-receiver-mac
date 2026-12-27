//! Probe HCI mentah ke dongle Bluetooth USB (0a12:0001) lewat nusb.
//!
//! Tujuan: membuktikan dongle mau diajak bicara dari userspace macOS
//! tanpa driver kernel dan tanpa bluetoothd. Hanya perintah baca +
//! HCI Reset. Sengaja TIDAK mengirim HCI_FLT_CLEAR_ALL (quirk klon CSR:
//! bisa lock-up).

use nusb::transfer::{ControlOut, ControlType, In, Interrupt, Recipient};
use nusb::MaybeFuture;
use std::io::Read;
use std::time::Duration;

const VID: u16 = 0x0a12;
const PID: u16 = 0x0001;
const EP_EVENT_IN: u8 = 0x81;

fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let info = nusb::list_devices()
        .wait()?
        .find(|d| d.vendor_id() == VID && d.product_id() == PID)
        .ok_or("dongle 0a12:0001 tidak ditemukan")?;
    println!(
        "device: {:04x}:{:04x} product={:?} manufacturer={:?} serial={:?}",
        info.vendor_id(),
        info.product_id(),
        info.product_string(),
        info.manufacturer_string(),
        info.serial_number()
    );

    let device = info.open().wait()?;
    if device.active_configuration().is_err() {
        println!("belum ada konfigurasi aktif, set_configuration(1)");
        device.set_configuration(1).wait()?;
    }
    let interface = device.claim_interface(0).wait()?;
    println!("interface 0 berhasil di-claim");

    let mut events = interface
        .endpoint::<Interrupt, In>(EP_EVENT_IN)?
        .reader(256);
    events.set_read_timeout(Duration::from_secs(3));

    // (nama, opcode, parser return-params sesudah byte status)
    let commands: &[(&str, u16, fn(&[u8]))] = &[
        ("HCI Reset", 0x0c03, |_| {}),
        ("Read Local Version", 0x1001, |p| {
            if p.len() >= 8 {
                println!(
                    "  HCI version={} revision=0x{:04x} LMP version={} manufacturer={} LMP subversion=0x{:04x}",
                    p[0],
                    u16::from_le_bytes([p[1], p[2]]),
                    p[3],
                    u16::from_le_bytes([p[4], p[5]]),
                    u16::from_le_bytes([p[6], p[7]])
                );
            }
        }),
        ("Read BD_ADDR", 0x1009, |p| {
            if p.len() >= 6 {
                let a: Vec<String> = p[..6].iter().rev().map(|b| format!("{b:02X}")).collect();
                println!("  BD_ADDR={}", a.join(":"));
            }
        }),
        ("Read Buffer Size", 0x1005, |p| {
            if p.len() >= 7 {
                println!(
                    "  ACL MTU={} SCO MTU={} ACL buffers={} SCO buffers={}",
                    u16::from_le_bytes([p[0], p[1]]),
                    p[2],
                    u16::from_le_bytes([p[3], p[4]]),
                    u16::from_le_bytes([p[5], p[6]])
                );
            }
        }),
        ("Read Local Supported Features", 0x1003, |p| {
            println!("  features={}", hex(p));
        }),
        ("Read Local Name", 0x0c14, |p| {
            let end = p.iter().position(|&b| b == 0).unwrap_or(p.len());
            println!("  name={:?}", String::from_utf8_lossy(&p[..end]));
        }),
        ("Read Class of Device", 0x0c23, |p| {
            if p.len() >= 3 {
                println!(
                    "  CoD=0x{:06x}",
                    p[0] as u32 | (p[1] as u32) << 8 | (p[2] as u32) << 16
                );
            }
        }),
    ];

    for (name, opcode, parse) in commands {
        let pkt = [(*opcode & 0xff) as u8, (*opcode >> 8) as u8, 0u8];
        println!("> {name} (opcode 0x{opcode:04x}): {}", hex(&pkt));
        interface
            .control_out(
                ControlOut {
                    control_type: ControlType::Class,
                    recipient: Recipient::Device,
                    request: 0,
                    value: 0,
                    index: 0,
                    data: &pkt,
                },
                Duration::from_secs(2),
            )
            .wait()?;

        // Baca event sampai Command Complete untuk opcode ini.
        loop {
            let mut hdr = [0u8; 2];
            events.read_exact(&mut hdr)?;
            let (code, len) = (hdr[0], hdr[1] as usize);
            let mut params = vec![0u8; len];
            events.read_exact(&mut params)?;
            println!("< event 0x{code:02x} len={len}: {}", hex(&params));
            if code == 0x0e && params.len() >= 3 {
                let done_opcode = u16::from_le_bytes([params[1], params[2]]);
                if done_opcode == *opcode {
                    let ret = &params[3..];
                    if !ret.is_empty() {
                        println!("  status=0x{:02x}", ret[0]);
                        parse(&ret[1..]);
                    }
                    break;
                }
            }
        }
    }

    println!("probe selesai: dongle menjawab HCI dari userspace");
    Ok(())
}
