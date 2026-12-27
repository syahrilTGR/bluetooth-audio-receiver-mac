//! USB hotplug watching for the CSR8510 dongle, without an async runtime.
//!
//! `nusb::watch_devices()` returns a `futures_core::Stream`. Instead of
//! pulling in an async runtime, a dedicated thread polls the stream with a
//! minimal `std::task::Wake` waker that unparks the thread; the thread parks
//! itself whenever the stream is `Pending`.

use std::collections::HashSet;
use std::hash::Hash;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, JoinHandle};

use futures_core::Stream;
use nusb::hotplug::HotplugEvent;
use nusb::{DeviceId, MaybeFuture};

use crate::{UsbError, CSR_PID, CSR_VID};

/// Edge event for the CSR8510 dongle as a whole (not per USB device id).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DongleHotplugEvent {
    Connected,
    Disconnected,
}

pub fn is_csr_dongle(vendor_id: u16, product_id: u16) -> bool {
    vendor_id == CSR_VID && product_id == CSR_PID
}

/// One-shot check whether a CSR8510 dongle is currently plugged in.
pub fn has_csr_dongle_connected() -> Result<bool, UsbError> {
    let present = nusb::list_devices()
        .wait()
        .map_err(|e| UsbError::Nusb(e.to_string()))?
        .any(|d| is_csr_dongle(d.vendor_id(), d.product_id()));
    Ok(present)
}

/// Sans-IO edge tracker: emits `Connected` only on the 0 -> 1 transition of
/// tracked CSR dongles and `Disconnected` only on 1 -> 0. Unrelated USB
/// devices and duplicate events are ignored.
#[derive(Debug)]
pub struct HotplugTracker<K: Eq + Hash = DeviceId> {
    tracked: HashSet<K>,
}

impl<K: Eq + Hash> Default for HotplugTracker<K> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K: Eq + Hash> HotplugTracker<K> {
    pub fn new() -> Self {
        Self {
            tracked: HashSet::new(),
        }
    }

    pub fn on_connected(
        &mut self,
        id: K,
        vendor_id: u16,
        product_id: u16,
    ) -> Option<DongleHotplugEvent> {
        if !is_csr_dongle(vendor_id, product_id) {
            return None;
        }
        let was_empty = self.tracked.is_empty();
        if self.tracked.insert(id) && was_empty {
            Some(DongleHotplugEvent::Connected)
        } else {
            None
        }
    }

    pub fn on_disconnected(&mut self, id: &K) -> Option<DongleHotplugEvent> {
        if self.tracked.remove(id) && self.tracked.is_empty() {
            Some(DongleHotplugEvent::Disconnected)
        } else {
            None
        }
    }

    pub fn tracked_count(&self) -> usize {
        self.tracked.len()
    }
}

struct ThreadWaker(thread::Thread);

impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

/// Background watcher thread driving `nusb::watch_devices()`.
///
/// Events are edge-triggered via [`HotplugTracker`]. Devices already plugged
/// in when the watcher starts are reported as an initial `Connected` (either
/// pre-seeded from `list_devices()` or via the watch's initial-match events;
/// the tracker deduplicates by `DeviceId`).
pub struct CsrHotplugWatcher {
    rx: mpsc::Receiver<DongleHotplugEvent>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl CsrHotplugWatcher {
    pub fn start() -> Result<Self, UsbError> {
        let mut watch =
            nusb::watch_devices().map_err(|e| UsbError::Nusb(e.to_string()))?;
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));

        let thread = thread::Builder::new()
            .name("csr-hotplug".into())
            .spawn({
                let stop = Arc::clone(&stop);
                move || {
                    let mut tracker: HotplugTracker<DeviceId> = HotplugTracker::new();
                    // Pre-seed with devices already present so a dongle plugged
                    // in before app start still yields a Connected edge even if
                    // the platform watch does not replay existing devices.
                    match nusb::list_devices().wait() {
                        Ok(devices) => {
                            for info in devices {
                                if let Some(ev) = tracker.on_connected(
                                    info.id(),
                                    info.vendor_id(),
                                    info.product_id(),
                                ) {
                                    if tx.send(ev).is_err() {
                                        return;
                                    }
                                }
                            }
                        }
                        Err(err) => {
                            tracing::warn!(error = %err, "hotplug pre-seed list_devices failed");
                        }
                    }

                    let waker = Waker::from(Arc::new(ThreadWaker(thread::current())));
                    let mut cx = Context::from_waker(&waker);
                    loop {
                        if stop.load(Ordering::Acquire) {
                            break;
                        }
                        match Pin::new(&mut watch).poll_next(&mut cx) {
                            Poll::Ready(Some(HotplugEvent::Connected(info))) => {
                                if let Some(ev) = tracker.on_connected(
                                    info.id(),
                                    info.vendor_id(),
                                    info.product_id(),
                                ) {
                                    if tx.send(ev).is_err() {
                                        break;
                                    }
                                }
                            }
                            Poll::Ready(Some(HotplugEvent::Disconnected(id))) => {
                                if let Some(ev) = tracker.on_disconnected(&id) {
                                    if tx.send(ev).is_err() {
                                        break;
                                    }
                                }
                            }
                            Poll::Ready(None) => break,
                            Poll::Pending => {
                                if stop.load(Ordering::Acquire) {
                                    break;
                                }
                                thread::park();
                            }
                        }
                    }
                }
            })?;

        Ok(Self {
            rx,
            stop,
            thread: Some(thread),
        })
    }

    pub fn rx(&self) -> &mpsc::Receiver<DongleHotplugEvent> {
        &self.rx
    }

    pub fn stop(mut self) {
        self.stop_and_join();
    }

    fn stop_and_join(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            handle.thread().unpark();
            let _ = handle.join();
        }
    }
}

impl Drop for CsrHotplugWatcher {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_csr_dongle_matches_exact_vid_pid_only() {
        assert!(is_csr_dongle(0x0a12, 0x0001));
        assert!(!is_csr_dongle(0x8087, 0x0a2b)); // Intel internal BT
        assert!(!is_csr_dongle(0x0a12, 0x0002));
        assert!(!is_csr_dongle(0x0001, 0x0001));
    }

    #[test]
    fn hotplug_tracker_filters_csr_vid_pid_and_matches_disconnect_by_device_id() {
        let mut tracker = HotplugTracker::new();
        assert_eq!(
            tracker.on_connected(1u64, 0x0a12, 0x0001),
            Some(DongleHotplugEvent::Connected)
        );
        assert_eq!(tracker.on_connected(2u64, 0x8087, 0x0a2b), None);
        assert_eq!(tracker.on_disconnected(&2u64), None);
        assert_eq!(
            tracker.on_disconnected(&1u64),
            Some(DongleHotplugEvent::Disconnected)
        );
        assert_eq!(tracker.tracked_count(), 0);
    }

    #[test]
    fn hotplug_tracker_ignores_unrelated_usb_devices_and_duplicate_disconnects() {
        let mut tracker = HotplugTracker::new();
        assert_eq!(
            tracker.on_connected(10u64, 0x0a12, 0x0001),
            Some(DongleHotplugEvent::Connected)
        );
        // Second CSR dongle: tracked, but no new Connected edge.
        assert_eq!(tracker.on_connected(11u64, 0x0a12, 0x0001), None);
        assert_eq!(tracker.tracked_count(), 2);
        // Duplicate connect of same id is idempotent.
        assert_eq!(tracker.on_connected(11u64, 0x0a12, 0x0001), None);
        assert_eq!(tracker.tracked_count(), 2);

        assert_eq!(tracker.on_disconnected(&10u64), None);
        assert_eq!(
            tracker.on_disconnected(&11u64),
            Some(DongleHotplugEvent::Disconnected)
        );
        assert_eq!(tracker.on_disconnected(&11u64), None);
        assert_eq!(tracker.tracked_count(), 0);
    }
}
