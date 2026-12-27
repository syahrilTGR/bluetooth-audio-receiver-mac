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

/// 22x22 RGBA template icon drawn in pure Rust: black RGB, shape in alpha.
/// Headphone silhouette; `Unplugged` adds a diagonal slash, `Active` adds
/// sound arcs on both sides.
pub fn render_template_icon_rgba(state: TrayIconState) -> (Vec<u8>, u32, u32) {
    const SIZE: i32 = 22;
    let mut rgba = vec![0u8; (SIZE * SIZE * 4) as usize];
    let mut set = |x: i32, y: i32, alpha: u8| {
        if (0..SIZE).contains(&x) && (0..SIZE).contains(&y) {
            let idx = ((y * SIZE + x) * 4) as usize;
            rgba[idx + 3] = rgba[idx + 3].max(alpha);
        }
    };

    // Headband: arc over the top (center 10.5,11 radius 7.5, upper half).
    for y in 0..SIZE {
        for x in 0..SIZE {
            let dx = x as f64 - 10.5;
            let dy = y as f64 - 11.0;
            let dist = (dx * dx + dy * dy).sqrt();
            if dy <= 1.0 && (6.6..=8.4).contains(&dist) {
                set(x, y, 255);
            }
        }
    }
    // Ear cups: rounded rects on both sides.
    for y in 10..=17 {
        for x in 2..=5 {
            set(x, y, 255);
        }
        for x in 16..=19 {
            set(x, y, 255);
        }
    }
    // Soften cup corners.
    set(2, 10, 0);
    set(5, 10, 0);
    set(16, 10, 0);
    set(19, 10, 0);

    match state {
        TrayIconState::Ready => {}
        TrayIconState::Active => {
            // Sound arcs outside the cups.
            for y in 0..SIZE {
                for x in 0..SIZE {
                    let dx = x as f64 - 10.5;
                    let dy = y as f64 - 13.5;
                    let dist = (dx * dx + dy * dy).sqrt();
                    if (9.8..=10.6).contains(&dist) && dy.abs() <= 4.5 {
                        set(x, y, 255);
                    }
                }
            }
        }
        TrayIconState::Unplugged => {
            // Diagonal slash.
            for i in 0..SIZE {
                for t in -1..=1 {
                    set(i, i + t, 255);
                }
            }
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
            .with_tooltip("Syahril Mac Receiver");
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
            assert_eq!((w, h), (22, 22));
            assert_eq!(rgba.len(), 22 * 22 * 4);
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
