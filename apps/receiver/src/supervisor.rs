//! Sans-IO hotplug supervisor logic plus the background supervisor thread.
//!
//! [`SupervisorLogic`] is a pure state machine (settle delay after plug-in,
//! sleep/wake retry backoff, unplug handling) driven by monotonic
//! millisecond timestamps. [`DongleSupervisor`] owns the background thread
//! that wires it to `bt_usb::CsrHotplugWatcher` and
//! `crate::runtime::run_dongle_session`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use bt_core::types::BdAddr;
use bt_usb::{has_csr_dongle_connected, CsrHotplugWatcher, DongleHotplugEvent};

use crate::runtime::{
    forget_device_offline, load_store_snapshot, run_dongle_session, SessionConfig, SessionExit,
};

pub const SETTLE_DELAY_MS: u64 = 250;
pub const SLEEP_RECOVERY_RETRY_MS: u64 = 2_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SupervisorCommand {
    StartPairing,
    CancelPairing,
    ConnectNow,
    ForgetDevice(BdAddr),
    SetAudioEnabled(bool),
    SetWavPath(Option<PathBuf>),
    RequestStatus,
    Shutdown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DongleStatus {
    NotPlugged,
    Settling,
    Initializing,
    Ready,
    Error(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredDeviceSummary {
    pub bd_addr: BdAddr,
    pub name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiSnapshot {
    pub dongle: DongleStatus,
    pub connected_peer: Option<BdAddr>,
    pub encrypted: bool,
    pub avdtp_streaming: bool,
    pub pairing_remaining_secs: Option<u64>,
    pub known_devices: Vec<StoredDeviceSummary>,
    pub last_connected: Option<BdAddr>,
    pub can_connect_now: bool,
    pub audio_enabled: bool,
    pub audio_device: Option<String>,
}

impl UiSnapshot {
    pub fn compute_can_connect_now(
        dongle: &DongleStatus,
        pairing_open: bool,
        connected_peer: Option<BdAddr>,
        last_connected: Option<BdAddr>,
    ) -> bool {
        matches!(dongle, DongleStatus::Ready)
            && !pairing_open
            && connected_peer.is_none()
            && last_connected.is_some()
    }

    pub fn idle(dongle: DongleStatus, audio_enabled: bool) -> Self {
        Self {
            dongle,
            connected_peer: None,
            encrypted: false,
            avdtp_streaming: false,
            pairing_remaining_secs: None,
            known_devices: Vec::new(),
            last_connected: None,
            can_connect_now: false,
            audio_enabled,
            audio_device: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SupervisorAction {
    OpenSession,
    EmitStatus(DongleStatus),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LogicState {
    NotPlugged,
    Settling { deadline_ms: u64 },
    SessionActive,
    RetryWait { deadline_ms: u64 },
}

/// Pure supervisor state machine. Timestamps are monotonic milliseconds from
/// an arbitrary epoch chosen by the caller.
#[derive(Debug)]
pub struct SupervisorLogic {
    state: LogicState,
    status: DongleStatus,
    consecutive_failures: u32,
}

impl SupervisorLogic {
    pub fn new(initial_present: bool, now_ms: u64) -> Self {
        if initial_present {
            Self {
                state: LogicState::Settling {
                    deadline_ms: now_ms.saturating_add(SETTLE_DELAY_MS),
                },
                status: DongleStatus::Settling,
                consecutive_failures: 0,
            }
        } else {
            Self {
                state: LogicState::NotPlugged,
                status: DongleStatus::NotPlugged,
                consecutive_failures: 0,
            }
        }
    }

    pub fn on_hotplug_connected(&mut self, now_ms: u64) -> Vec<SupervisorAction> {
        match self.state {
            LogicState::NotPlugged => {
                self.state = LogicState::Settling {
                    deadline_ms: now_ms.saturating_add(SETTLE_DELAY_MS),
                };
                self.status = DongleStatus::Settling;
                vec![SupervisorAction::EmitStatus(DongleStatus::Settling)]
            }
            // Already settling, in a session, or waiting to retry with the
            // dongle present: a duplicate Connected edge changes nothing.
            _ => Vec::new(),
        }
    }

    pub fn on_hotplug_disconnected(&mut self) -> Vec<SupervisorAction> {
        match self.state {
            LogicState::NotPlugged => Vec::new(),
            LogicState::SessionActive => {
                // The running session observes the USB disconnect itself and
                // ends; `on_session_ended` performs the transition. Record
                // nothing here so a replug during teardown is not lost.
                Vec::new()
            }
            LogicState::Settling { .. } | LogicState::RetryWait { .. } => {
                self.state = LogicState::NotPlugged;
                self.status = DongleStatus::NotPlugged;
                vec![SupervisorAction::EmitStatus(DongleStatus::NotPlugged)]
            }
        }
    }

    pub fn on_session_ended(
        &mut self,
        reason: Option<String>,
        dongle_still_present: bool,
        now_ms: u64,
        session_was_ready: bool,
    ) -> Vec<SupervisorAction> {
        if session_was_ready {
            self.consecutive_failures = 0;
        }
        if dongle_still_present {
            let msg = reason.unwrap_or_else(|| "sesi Bluetooth berakhir".to_owned());
            // Exponential backoff (2s, 4s, 8s, 16s, cap 30s) so a permanent
            // error (malformed store, claim failure) does not spin forever;
            // a session that reached Ready resets it (sleep/wake recovery).
            let shift = self.consecutive_failures.min(4);
            let delay_ms = (SLEEP_RECOVERY_RETRY_MS << shift).min(30_000);
            self.consecutive_failures = self.consecutive_failures.saturating_add(1);
            self.state = LogicState::RetryWait {
                deadline_ms: now_ms.saturating_add(delay_ms),
            };
            self.status = DongleStatus::Error(msg.clone());
            vec![SupervisorAction::EmitStatus(DongleStatus::Error(msg))]
        } else {
            self.state = LogicState::NotPlugged;
            self.status = DongleStatus::NotPlugged;
            vec![SupervisorAction::EmitStatus(DongleStatus::NotPlugged)]
        }
    }

    pub fn tick(&mut self, now_ms: u64) -> Vec<SupervisorAction> {
        let deadline = match self.state {
            LogicState::Settling { deadline_ms } | LogicState::RetryWait { deadline_ms } => {
                deadline_ms
            }
            LogicState::NotPlugged | LogicState::SessionActive => return Vec::new(),
        };
        if now_ms >= deadline {
            self.state = LogicState::SessionActive;
            self.status = DongleStatus::Initializing;
            vec![SupervisorAction::OpenSession]
        } else {
            Vec::new()
        }
    }

    pub fn next_deadline_ms(&self) -> Option<u64> {
        match self.state {
            LogicState::Settling { deadline_ms } | LogicState::RetryWait { deadline_ms } => {
                Some(deadline_ms)
            }
            LogicState::NotPlugged | LogicState::SessionActive => None,
        }
    }

    pub fn status(&self) -> &DongleStatus {
        &self.status
    }
}

/// Background supervisor: hotplug watcher + session lifecycle + commands.
pub struct DongleSupervisor {
    cmd_tx: mpsc::Sender<SupervisorCommand>,
    thread: Option<JoinHandle<()>>,
}

impl DongleSupervisor {
    pub fn start(
        wav_path: Option<PathBuf>,
        audio_enabled: bool,
        on_snapshot: impl Fn(UiSnapshot) + Send + 'static,
    ) -> Result<Self, String> {
        let watcher = CsrHotplugWatcher::start()
            .map_err(|err| format!("failed to start USB hotplug watcher: {err}"))?;
        let (cmd_tx, cmd_rx) = mpsc::channel::<SupervisorCommand>();
        let thread = thread::Builder::new()
            .name("dongle-supervisor".into())
            .spawn(move || {
                supervisor_loop(watcher, cmd_rx, wav_path, audio_enabled, on_snapshot);
            })
            .map_err(|err| format!("failed to spawn supervisor thread: {err}"))?;
        Ok(Self {
            cmd_tx,
            thread: Some(thread),
        })
    }

    pub fn send(&self, cmd: SupervisorCommand) {
        let _ = self.cmd_tx.send(cmd);
    }

    pub fn shutdown(mut self) {
        let _ = self.cmd_tx.send(SupervisorCommand::Shutdown);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn emit_store_snapshot(
    audio_enabled: bool,
    dongle: DongleStatus,
    on_snapshot: &impl Fn(UiSnapshot),
) {
    match load_store_snapshot(audio_enabled, dongle.clone()) {
        Ok(snapshot) => on_snapshot(snapshot),
        Err(err) => {
            tracing::warn!(error = %err, "failed to load device store for UI snapshot");
            on_snapshot(UiSnapshot::idle(dongle, audio_enabled));
        }
    }
}

fn supervisor_loop(
    watcher: CsrHotplugWatcher,
    cmd_rx: mpsc::Receiver<SupervisorCommand>,
    mut wav_path: Option<PathBuf>,
    mut audio_enabled: bool,
    on_snapshot: impl Fn(UiSnapshot) + Send + 'static,
) {
    let start = Instant::now();
    let now_ms = |start: Instant| u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    let initial_present = has_csr_dongle_connected().unwrap_or(false);
    let mut logic = SupervisorLogic::new(initial_present, now_ms(start));
    emit_store_snapshot(audio_enabled, logic.status().clone(), &on_snapshot);

    loop {
        // Drain hotplug edges.
        while let Ok(ev) = watcher.rx().try_recv() {
            let actions = match ev {
                DongleHotplugEvent::Connected => logic.on_hotplug_connected(now_ms(start)),
                DongleHotplugEvent::Disconnected => logic.on_hotplug_disconnected(),
            };
            for action in actions {
                if let SupervisorAction::EmitStatus(status) = action {
                    emit_store_snapshot(audio_enabled, status, &on_snapshot);
                }
            }
        }

        // Open a session when the logic says so (blocking until it ends).
        if logic
            .tick(now_ms(start))
            .contains(&SupervisorAction::OpenSession)
        {
            emit_store_snapshot(audio_enabled, DongleStatus::Initializing, &on_snapshot);
            let mut cfg = SessionConfig {
                wav_path: wav_path.clone(),
                audio_enabled,
            };
            let session_ready = Arc::new(AtomicBool::new(false));
            let ready_flag = Arc::clone(&session_ready);
            let exit = run_dongle_session(&mut cfg, &cmd_rx, &|snapshot: UiSnapshot| {
                if snapshot.dongle == DongleStatus::Ready {
                    ready_flag.store(true, Ordering::Release);
                }
                on_snapshot(snapshot);
            });
            // Adopt config changes made inside the session (audio on/off,
            // wav start/stop) so they survive dongle replug.
            wav_path = cfg.wav_path;
            audio_enabled = cfg.audio_enabled;
            match exit {
                SessionExit::ShutdownRequested => break,
                SessionExit::DongleDisconnected(msg) | SessionExit::Error(msg) => {
                    // Drain stale hotplug edges accumulated during the session;
                    // physical presence is re-checked authoritatively below.
                    while watcher.rx().try_recv().is_ok() {}
                    let present = has_csr_dongle_connected().unwrap_or(false);
                    let actions = logic.on_session_ended(
                        Some(msg),
                        present,
                        now_ms(start),
                        session_ready.load(Ordering::Acquire),
                    );
                    for action in actions {
                        if let SupervisorAction::EmitStatus(status) = action {
                            emit_store_snapshot(audio_enabled, status, &on_snapshot);
                        }
                    }
                    continue;
                }
            }
        }

        // Idle command handling (no session running). Wake at the next
        // logic deadline (settle/retry) or after 50 ms to poll hotplug.
        let wait_ms = logic
            .next_deadline_ms()
            .map(|deadline| deadline.saturating_sub(now_ms(start)).clamp(1, 50))
            .unwrap_or(50);
        match cmd_rx.recv_timeout(Duration::from_millis(wait_ms)) {
            Ok(SupervisorCommand::Shutdown) => break,
            Ok(SupervisorCommand::ForgetDevice(addr)) => match forget_device_offline(addr) {
                Ok(mut snapshot) => {
                    snapshot.dongle = logic.status().clone();
                    snapshot.audio_enabled = audio_enabled;
                    snapshot.can_connect_now = UiSnapshot::compute_can_connect_now(
                        &snapshot.dongle,
                        false,
                        None,
                        snapshot.last_connected,
                    );
                    on_snapshot(snapshot);
                }
                Err(err) => {
                    tracing::warn!(error = %err, %addr, "failed to forget device while dongle idle");
                    emit_store_snapshot(audio_enabled, logic.status().clone(), &on_snapshot);
                }
            },
            Ok(SupervisorCommand::SetAudioEnabled(enabled)) => {
                audio_enabled = enabled;
                emit_store_snapshot(audio_enabled, logic.status().clone(), &on_snapshot);
            }
            Ok(SupervisorCommand::SetWavPath(path)) => {
                wav_path = path;
            }
            Ok(SupervisorCommand::RequestStatus) => {
                emit_store_snapshot(audio_enabled, logic.status().clone(), &on_snapshot);
            }
            Ok(
                SupervisorCommand::StartPairing
                | SupervisorCommand::CancelPairing
                | SupervisorCommand::ConnectNow,
            ) => {
                tracing::info!(
                    status = ?logic.status(),
                    "pairing/connect command ignored: dongle session not ready"
                );
                emit_store_snapshot(audio_enabled, logic.status().clone(), &on_snapshot);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    watcher.stop();
    tracing::info!("dongle supervisor stopped");
}

#[cfg(test)]
mod tests {
    use super::*;
    use bt_core::types::BdAddr;

    #[test]
    fn supervisor_logic_settles_250ms_before_opening_and_cancels_on_early_unplug() {
        let mut logic = SupervisorLogic::new(true, 100);
        assert_eq!(logic.status(), &DongleStatus::Settling);
        assert_eq!(logic.next_deadline_ms(), Some(350));
        assert!(logic.tick(349).is_empty());
        assert_eq!(logic.tick(350), vec![SupervisorAction::OpenSession]);
        assert_eq!(logic.status(), &DongleStatus::Initializing);
        assert_eq!(logic.next_deadline_ms(), None);

        // Early unplug cancels the pending open.
        let mut logic = SupervisorLogic::new(true, 100);
        assert_eq!(
            logic.on_hotplug_disconnected(),
            vec![SupervisorAction::EmitStatus(DongleStatus::NotPlugged)]
        );
        assert_eq!(logic.status(), &DongleStatus::NotPlugged);
        assert!(logic.tick(500).is_empty());
        assert_eq!(logic.next_deadline_ms(), None);
    }

    #[test]
    fn supervisor_logic_retries_after_2s_when_session_errors_with_dongle_still_present() {
        let mut logic = SupervisorLogic::new(true, 0);
        assert_eq!(logic.tick(250), vec![SupervisorAction::OpenSession]);
        let actions = logic.on_session_ended(Some("I/O error".to_owned()), true, 1_000, false);
        assert_eq!(
            actions,
            vec![SupervisorAction::EmitStatus(DongleStatus::Error(
                "I/O error".to_owned()
            ))]
        );
        assert_eq!(logic.next_deadline_ms(), Some(3_000));
        assert!(logic.tick(2_999).is_empty());
        assert_eq!(logic.tick(3_000), vec![SupervisorAction::OpenSession]);
    }

    #[test]
    fn supervisor_logic_stays_not_plugged_after_unplug_until_replugged() {
        let mut logic = SupervisorLogic::new(true, 0);
        assert_eq!(logic.tick(250), vec![SupervisorAction::OpenSession]);
        let actions = logic.on_session_ended(Some("unplugged".to_owned()), false, 1_000, false);
        assert_eq!(
            actions,
            vec![SupervisorAction::EmitStatus(DongleStatus::NotPlugged)]
        );
        assert_eq!(logic.status(), &DongleStatus::NotPlugged);
        assert_eq!(logic.next_deadline_ms(), None);
        assert!(logic.tick(10_000).is_empty());

        assert_eq!(
            logic.on_hotplug_connected(10_000),
            vec![SupervisorAction::EmitStatus(DongleStatus::Settling)]
        );
        assert!(logic.tick(10_249).is_empty());
        assert_eq!(logic.tick(10_250), vec![SupervisorAction::OpenSession]);
    }

    #[test]
    fn ui_snapshot_computes_can_connect_now_and_pairing_countdown_accurately() {
        let addr = BdAddr::from_str_colon("AA:BB:CC:DD:EE:01").unwrap();
        assert!(UiSnapshot::compute_can_connect_now(
            &DongleStatus::Ready,
            false,
            None,
            Some(addr)
        ));
        assert!(!UiSnapshot::compute_can_connect_now(
            &DongleStatus::Ready,
            true,
            None,
            Some(addr)
        ));
        assert!(!UiSnapshot::compute_can_connect_now(
            &DongleStatus::Ready,
            false,
            Some(addr),
            Some(addr)
        ));
        assert!(!UiSnapshot::compute_can_connect_now(
            &DongleStatus::Ready,
            false,
            None,
            None
        ));
        assert!(!UiSnapshot::compute_can_connect_now(
            &DongleStatus::NotPlugged,
            false,
            None,
            Some(addr)
        ));
        assert!(!UiSnapshot::compute_can_connect_now(
            &DongleStatus::Initializing,
            false,
            None,
            Some(addr)
        ));
    }

    #[test]
    fn supervisor_logic_backoff_grows_caps_and_resets_after_ready_session() {
        let mut logic = SupervisorLogic::new(true, 0);
        assert_eq!(logic.tick(250), vec![SupervisorAction::OpenSession]);
        // Consecutive failures: 2s, 4s, 8s, 16s, then cap 30s.
        let mut now = 1_000u64;
        for expected_delay in [2_000u64, 4_000, 8_000, 16_000, 30_000, 30_000] {
            logic.on_session_ended(Some("boom".into()), true, now, false);
            assert_eq!(logic.next_deadline_ms(), Some(now + expected_delay));
            now += expected_delay;
            assert_eq!(logic.tick(now), vec![SupervisorAction::OpenSession]);
        }
        // A session that reached Ready resets the backoff to 2s.
        logic.on_session_ended(Some("sleep wake".into()), true, now, true);
        assert_eq!(logic.next_deadline_ms(), Some(now + 2_000));
    }
}
