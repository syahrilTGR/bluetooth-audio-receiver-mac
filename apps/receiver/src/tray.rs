//! macOS menu bar UI (winit + tray-icon).
//!
//! Main-thread rules: the `winit` event loop runs on the main thread with
//! `ActivationPolicy::Accessory` (no Dock icon, no focus stealing), and the
//! `TrayIcon` is created inside `new_events(StartCause::Init)`. The
//! Bluetooth supervisor runs on its own thread and pushes [`UiSnapshot`]
//! values through the `EventLoopProxy`.

use std::path::PathBuf;
use std::sync::Arc;

use bt_core::types::BdAddr;
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};
use winit::application::ApplicationHandler;
use winit::event::StartCause;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
use winit::window::WindowId;

use crate::launch_agent::{
    default_app_executable_path, default_log_path, default_plist_path, LaunchAgentManager,
};
use crate::supervisor::{DongleStatus, DongleSupervisor, SupervisorCommand, UiSnapshot};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayIconState {
    Unplugged,
    Ready,
    Active,
}

pub fn icon_state_for(snapshot: &UiSnapshot) -> TrayIconState {
    match snapshot.dongle {
        DongleStatus::NotPlugged | DongleStatus::Error(_) => TrayIconState::Unplugged,
        _ if snapshot.connected_peer.is_some() => TrayIconState::Active,
        _ => TrayIconState::Ready,
    }
}

/// 44x44 RGBA template icon (22pt @2x retina) drawn in pure Rust: black
/// RGB, shape in alpha, 4x4 supersampled anti-aliasing. Motif: Bluetooth
/// rune; `Active` adds sound arcs on the right, `Unplugged` adds a slash.
/// The same geometry is mirrored in scripts/generate-app-icon.py for the
/// bundle AppIcon.icns.
pub fn render_template_icon_rgba(state: TrayIconState) -> (Vec<u8>, u32, u32) {
    const SIZE: usize = 44;
    const SS: usize = 4; // supersamples per axis

    fn dist_to_segment(px: f64, py: f64, ax: f64, ay: f64, bx: f64, by: f64) -> f64 {
        let (dx, dy) = (bx - ax, by - ay);
        let len_sq = dx * dx + dy * dy;
        let t = if len_sq == 0.0 {
            0.0
        } else {
            ((px - ax) * dx + (py - ay) * dy) / len_sq
        }
        .clamp(0.0, 1.0);
        let (cx, cy) = (ax + t * dx, ay + t * dy);
        ((px - cx) * (px - cx) + (py - cy) * (py - cy)).sqrt()
    }

    // Bluetooth rune strokes (spine + two bows) in 44x44 space.
    const RUNE: [(f64, f64, f64, f64); 5] = [
        (14.0, 7.0, 14.0, 37.0),  // spine
        (14.0, 7.0, 26.0, 14.5), // upper bow top
        (26.0, 14.5, 14.0, 22.0),
        (14.0, 22.0, 26.0, 29.5), // lower bow
        (26.0, 29.5, 14.0, 37.0),
    ];
    const RUNE_HALF_WIDTH: f64 = 1.9;

    let covered = |x: f64, y: f64| -> bool {
        if RUNE
            .iter()
            .any(|&(ax, ay, bx, by)| dist_to_segment(x, y, ax, ay, bx, by) <= RUNE_HALF_WIDTH)
        {
            return true;
        }
        match state {
            TrayIconState::Ready => false,
            TrayIconState::Active => {
                // Two sound arcs opening right, centered on the rune waist.
                let (cx, cy) = (27.0, 22.0);
                let dist = ((x - cx) * (x - cx) + (y - cy) * (y - cy)).sqrt();
                let angle = (y - cy).atan2(x - cx).abs();
                angle <= 0.95
                    && ((dist - 6.0).abs() <= 1.5 || (dist - 11.0).abs() <= 1.5)
            }
            TrayIconState::Unplugged => {
                dist_to_segment(x, y, 6.0, 38.0, 38.0, 6.0) <= 2.0
            }
        }
    };

    let mut rgba = vec![0u8; SIZE * SIZE * 4];
    for py in 0..SIZE {
        for px in 0..SIZE {
            let mut hits = 0usize;
            for sy in 0..SS {
                for sx in 0..SS {
                    let x = px as f64 + (sx as f64 + 0.5) / SS as f64;
                    let y = py as f64 + (sy as f64 + 0.5) / SS as f64;
                    if covered(x, y) {
                        hits += 1;
                    }
                }
            }
            let alpha = (hits * 255 / (SS * SS)) as u8;
            rgba[(py * SIZE + px) * 4 + 3] = alpha;
        }
    }
    (rgba, SIZE as u32, SIZE as u32)
}

pub fn format_status_label(snapshot: &UiSnapshot) -> String {
    if let Some(remaining) = snapshot.pairing_remaining_secs {
        return format!("Status: Mode Pairing terbuka ({remaining} dtk)");
    }
    match &snapshot.dongle {
        DongleStatus::NotPlugged => "Status: Dongle tidak tercolok".to_owned(),
        DongleStatus::Settling => "Status: Menunggu dongle stabil...".to_owned(),
        DongleStatus::Initializing => "Status: Menginisialisasi dongle...".to_owned(),
        DongleStatus::Error(msg) => format!("Status: Error — {msg}"),
        DongleStatus::Ready => match snapshot.connected_peer {
            Some(addr) => {
                let name = snapshot
                    .known_devices
                    .iter()
                    .find(|d| d.bd_addr == addr)
                    .and_then(|d| d.name.clone())
                    .unwrap_or_else(|| addr.to_colon_string());
                if snapshot.avdtp_streaming {
                    format!("Status: Terhubung — {name} (Memutar)")
                } else {
                    format!("Status: Terhubung — {name}")
                }
            }
            None => "Status: Siap — Terkunci".to_owned(),
        },
    }
}

pub fn format_pairing_label(remaining_secs: Option<u64>) -> String {
    match remaining_secs {
        Some(remaining) => format!("Batalkan Mode Pairing ({remaining} dtk)"),
        None => "Buka Mode Pairing (60 dtk)".to_owned(),
    }
}

enum TrayUserEvent {
    Snapshot(UiSnapshot),
    Menu(MenuEvent),
}

struct TrayApp {
    wav_path: Option<PathBuf>,
    audio_enabled: bool,
    proxy: winit::event_loop::EventLoopProxy<TrayUserEvent>,
    supervisor: Option<DongleSupervisor>,
    tray: Option<TrayIcon>,
    snapshot: UiSnapshot,
    launch_agent: LaunchAgentManager,
    last_icon_state: Option<TrayIconState>,
}

impl TrayApp {
    fn build_menu(&self) -> Menu {
        let snapshot = &self.snapshot;
        let menu = Menu::new();

        let status = MenuItem::with_id("status", format_status_label(snapshot), false, None);
        let connect = MenuItem::with_id(
            "connect",
            "Sambungkan Sekarang",
            snapshot.can_connect_now,
            None,
        );
        let pairing_open = snapshot.pairing_remaining_secs.is_some();
        let pairing_enabled = pairing_open
            || (matches!(snapshot.dongle, DongleStatus::Ready)
                && snapshot.connected_peer.is_none());
        let pairing = MenuItem::with_id(
            "pairing",
            format_pairing_label(snapshot.pairing_remaining_secs),
            pairing_enabled,
            None,
        );

        let forget = Submenu::with_id("forget", "Hapus Perangkat Tersimpan", true);
        if snapshot.known_devices.is_empty() {
            let empty = MenuItem::with_id("forget-empty", "(Kosong)", false, None);
            let _ = forget.append(&empty);
        } else {
            for device in &snapshot.known_devices {
                let label = match &device.name {
                    Some(name) => format!("{name} ({})", device.bd_addr),
                    None => device.bd_addr.to_colon_string(),
                };
                let item = MenuItem::with_id(
                    format!("forget:{}", device.bd_addr.to_colon_string()),
                    label,
                    true,
                    None,
                );
                let _ = forget.append(&item);
            }
        }

        let login = CheckMenuItem::with_id(
            "login",
            "Jalankan saat Login",
            true,
            self.launch_agent.is_installed(),
            None,
        );
        let quit = MenuItem::with_id("quit", "Keluar", true, None);

        let _ = menu.append_items(&[
            &status,
            &PredefinedMenuItem::separator(),
            &connect,
            &pairing,
            &forget,
            &login,
            &PredefinedMenuItem::separator(),
            &quit,
        ]);
        menu
    }

    fn refresh_tray(&mut self) {
        let state = icon_state_for(&self.snapshot);
        if let Some(tray) = &self.tray {
            if self.last_icon_state != Some(state) {
                let (rgba, w, h) = render_template_icon_rgba(state);
                if let Ok(icon) = Icon::from_rgba(rgba, w, h) {
                    let _ = tray.set_icon_templated(Some(icon));
                }
                self.last_icon_state = Some(state);
            }
            tray.set_menu(Some(Box::new(self.build_menu())));
        }
    }

    fn send(&self, cmd: SupervisorCommand) {
        if let Some(supervisor) = &self.supervisor {
            supervisor.send(cmd);
        }
    }

    fn toggle_login_item(&mut self) {
        if self.launch_agent.is_installed() {
            match self.launch_agent.uninstall() {
                Ok(()) => tracing::info!("LaunchAgent login item removed"),
                Err(err) => tracing::warn!(error = %err, "failed to remove LaunchAgent"),
            }
        } else {
            let exe = default_app_executable_path()
                .ok()
                .filter(|p| p.is_file())
                .or_else(|| std::env::current_exe().ok());
            let log = default_log_path();
            match (exe, log) {
                (Some(exe), Ok(log)) => match self.launch_agent.install(&exe, &log) {
                    Ok(()) => tracing::info!(
                        executable = %exe.display(),
                        "LaunchAgent login item installed"
                    ),
                    Err(err) => {
                        tracing::warn!(error = %err, "failed to install LaunchAgent")
                    }
                },
                _ => tracing::warn!("cannot resolve executable/log path for LaunchAgent"),
            }
        }
        self.refresh_tray();
    }

    fn handle_menu_event(&mut self, event: MenuEvent, event_loop: &ActiveEventLoop) {
        let id = event.id.0.as_str();
        match id {
            "connect" => self.send(SupervisorCommand::ConnectNow),
            "pairing" => {
                if self.snapshot.pairing_remaining_secs.is_some() {
                    self.send(SupervisorCommand::CancelPairing);
                } else {
                    self.send(SupervisorCommand::StartPairing);
                }
            }
            "login" => self.toggle_login_item(),
            "quit" => {
                tracing::info!("quit requested from menu bar; shutting down");
                if let Some(supervisor) = self.supervisor.take() {
                    // Never freeze the menu bar: graceful shutdown gets ~2s,
                    // then we exit anyway (USB teardown is best-effort).
                    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
                    std::thread::spawn(move || {
                        supervisor.shutdown();
                        let _ = done_tx.send(());
                    });
                    if done_rx
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .is_err()
                    {
                        tracing::warn!("supervisor shutdown timed out after 2s; exiting anyway");
                    }
                }
                event_loop.exit();
            }
            _ => {
                if let Some(addr_raw) = id.strip_prefix("forget:") {
                    if let Ok(addr) = BdAddr::from_str_colon(addr_raw) {
                        self.send(SupervisorCommand::ForgetDevice(addr));
                    }
                }
            }
        }
    }
}

impl ApplicationHandler<TrayUserEvent> for TrayApp {
    fn new_events(&mut self, _event_loop: &ActiveEventLoop, cause: StartCause) {
        if cause != StartCause::Init || self.tray.is_some() {
            return;
        }
        let (rgba, w, h) = render_template_icon_rgba(icon_state_for(&self.snapshot));
        let icon = Icon::from_rgba(rgba, w, h).ok();
        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(self.build_menu()))
            .with_tooltip("BT Audio Receiver SYH");
        let tray = match icon {
            Some(icon) => tray.with_icon_templated(icon),
            None => tray,
        };
        match tray.build() {
            Ok(tray) => {
                self.tray = Some(tray);
                self.last_icon_state = Some(icon_state_for(&self.snapshot));
            }
            Err(err) => {
                tracing::error!(error = %err, "failed to create menu bar tray icon");
            }
        }

        let proxy = self.proxy.clone();
        match DongleSupervisor::start(self.wav_path.clone(), self.audio_enabled, move |snapshot| {
            let _ = proxy.send_event(TrayUserEvent::Snapshot(snapshot));
        }) {
            Ok(supervisor) => {
                self.supervisor = Some(supervisor);
            }
            Err(err) => {
                tracing::error!(error = %err, "failed to start dongle supervisor");
                self.snapshot.dongle = DongleStatus::Error(err);
                self.refresh_tray();
            }
        }
    }

    fn resumed(&mut self, _event_loop: &ActiveEventLoop) {}

    fn window_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        _event: winit::event::WindowEvent,
    ) {
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: TrayUserEvent) {
        match event {
            TrayUserEvent::Snapshot(snapshot) => {
                if snapshot != self.snapshot {
                    self.snapshot = snapshot;
                    self.refresh_tray();
                }
            }
            TrayUserEvent::Menu(menu_event) => self.handle_menu_event(menu_event, event_loop),
        }
    }
}

pub fn run_menubar(wav_path: Option<PathBuf>, audio_enabled: bool) -> Result<(), String> {
    let mut builder = EventLoop::<TrayUserEvent>::with_user_event();
    builder
        .with_activation_policy(ActivationPolicy::Accessory)
        .with_default_menu(false)
        .with_activate_ignoring_other_apps(false);
    let event_loop = builder
        .build()
        .map_err(|err| format!("failed to create winit event loop: {err}"))?;
    event_loop.set_control_flow(ControlFlow::Wait);

    let proxy = event_loop.create_proxy();
    let menu_proxy = proxy.clone();
    MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
        let _ = menu_proxy.send_event(TrayUserEvent::Menu(event));
    })));

    let launch_agent = LaunchAgentManager::new(default_plist_path()?);
    let mut app = TrayApp {
        wav_path,
        audio_enabled,
        proxy,
        supervisor: None,
        tray: None,
        snapshot: UiSnapshot::idle(DongleStatus::NotPlugged, audio_enabled),
        launch_agent,
        last_icon_state: None,
    };
    event_loop
        .run_app(&mut app)
        .map_err(|err| format!("menu bar event loop failed: {err}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supervisor::{DongleStatus, StoredDeviceSummary, UiSnapshot};
    use bt_core::types::BdAddr;

    fn snapshot(dongle: DongleStatus) -> UiSnapshot {
        UiSnapshot::idle(dongle, true)
    }

    #[test]
    fn template_icon_rgba_dimensions_and_non_empty_alpha_for_all_states() {
        let mut buffers = Vec::new();
        for state in [
            TrayIconState::Unplugged,
            TrayIconState::Ready,
            TrayIconState::Active,
        ] {
            let (rgba, w, h) = render_template_icon_rgba(state);
            // 44x44 = 22pt @2x retina; tray-icon scales to menu bar height.
            assert_eq!((w, h), (44, 44));
            assert_eq!(rgba.len(), 44 * 44 * 4);
            // Corners stay transparent; shape is anti-aliased (some
            // partial-alpha edge pixels, not a hard binary mask).
            assert_eq!(rgba[3], 0);
            assert!(rgba.chunks(4).any(|px| px[3] > 0 && px[3] < 255));
            assert!(rgba.chunks(4).any(|px| px[3] > 0));
            // Template icon: black RGB everywhere, shape carried by alpha.
            assert!(rgba
                .chunks(4)
                .all(|px| px[0] == 0 && px[1] == 0 && px[2] == 0));
            buffers.push(rgba);
        }
        assert_ne!(buffers[0], buffers[1]);
        assert_ne!(buffers[1], buffers[2]);
        assert_ne!(buffers[0], buffers[2]);
    }

    #[test]
    fn status_and_pairing_labels_match_indonesian_ui_states() {
        assert_eq!(
            format_status_label(&snapshot(DongleStatus::NotPlugged)),
            "Status: Dongle tidak tercolok"
        );
        assert_eq!(
            format_status_label(&snapshot(DongleStatus::Settling)),
            "Status: Menunggu dongle stabil..."
        );
        assert_eq!(
            format_status_label(&snapshot(DongleStatus::Initializing)),
            "Status: Menginisialisasi dongle..."
        );
        assert_eq!(
            format_status_label(&snapshot(DongleStatus::Ready)),
            "Status: Siap — Terkunci"
        );
        assert_eq!(
            format_status_label(&snapshot(DongleStatus::Error("I/O error".into()))),
            "Status: Error — I/O error"
        );

        let addr = BdAddr::from_str_colon("AA:BB:CC:DD:EE:FF").unwrap();
        let mut connected = snapshot(DongleStatus::Ready);
        connected.connected_peer = Some(addr);
        connected.known_devices = vec![StoredDeviceSummary {
            bd_addr: addr,
            name: Some("Redmi Note 14".into()),
        }];
        assert_eq!(
            format_status_label(&connected),
            "Status: Terhubung — Redmi Note 14"
        );
        connected.avdtp_streaming = true;
        assert_eq!(
            format_status_label(&connected),
            "Status: Terhubung — Redmi Note 14 (Memutar)"
        );
        connected.known_devices[0].name = None;
        assert_eq!(
            format_status_label(&connected),
            "Status: Terhubung — AA:BB:CC:DD:EE:FF (Memutar)"
        );

        let mut pairing = snapshot(DongleStatus::Ready);
        pairing.pairing_remaining_secs = Some(42);
        assert_eq!(
            format_status_label(&pairing),
            "Status: Mode Pairing terbuka (42 dtk)"
        );

        assert_eq!(format_pairing_label(None), "Buka Mode Pairing (60 dtk)");
        assert_eq!(
            format_pairing_label(Some(42)),
            "Batalkan Mode Pairing (42 dtk)"
        );
    }

    #[test]
    fn icon_state_follows_snapshot() {
        assert_eq!(
            icon_state_for(&snapshot(DongleStatus::NotPlugged)),
            TrayIconState::Unplugged
        );
        assert_eq!(
            icon_state_for(&snapshot(DongleStatus::Ready)),
            TrayIconState::Ready
        );
        let mut active = snapshot(DongleStatus::Ready);
        active.connected_peer = Some(BdAddr::from_str_colon("AA:BB:CC:DD:EE:01").unwrap());
        assert_eq!(icon_state_for(&active), TrayIconState::Active);
    }
}
