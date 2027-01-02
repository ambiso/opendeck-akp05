use std::{collections::HashMap, sync::Arc, time::Duration};

use mirajazz::{device::list_devices, error::MirajazzError};
use openaction::device_plugin;
#[cfg(any(target_os = "windows", test))]
use tokio::time::{Instant, sleep_until};
use tokio::{
    sync::Notify,
    task::JoinHandle,
    time::{MissedTickBehavior, interval, sleep, timeout},
};
use tokio_util::sync::CancellationToken;
#[cfg(target_os = "windows")]
use {
    async_hid::{DeviceEvent, DeviceId},
    futures_lite::StreamExt,
    std::collections::HashSet,
};

use crate::{
    DEVICES, config,
    device::device_task,
    mappings::{CandidateDevice, DEVICE_NAMESPACE, Kind, QUERIES},
};

/// Includes connecting and stopping tasks, which must finish before an id is reused.
struct DeviceTask {
    cancel: CancellationToken,
    handle: JoinHandle<()>,
    #[cfg(target_os = "windows")]
    interface_path: Option<String>,
    #[cfg(target_os = "windows")]
    started: Instant,
}

impl Drop for DeviceTask {
    fn drop(&mut self) {
        // Don't leave device I/O running if the watcher itself fails.
        self.cancel.cancel();
        self.handle.abort();
    }
}

async fn get_candidates() -> Result<Vec<CandidateDevice>, MirajazzError> {
    Ok(list_devices(QUERIES)
        .await?
        .into_iter()
        .filter_map(|dev| {
            let id = format!("{DEVICE_NAMESPACE}-{}", dev.serial_number.as_ref()?);
            let kind = Kind::from_vid_pid(dev.vendor_id, dev.product_id)?;
            Some(CandidateDevice {
                id,
                dev: dev.clone(),
                kind,
            })
        })
        .collect())
}

pub async fn watcher_task(shutdown: CancellationToken, resume: Arc<Notify>) {
    if config::load().event_driven_usb {
        #[cfg(target_os = "windows")]
        {
            log::info!("Using event-driven USB discovery (no periodic enumeration)");
            event_watcher_task(shutdown, resume).await;
            return;
        }
        #[cfg(not(target_os = "windows"))]
        log::warn!("event_driven_usb is currently supported only on Windows; using polling");
    }
    let mut tasks = HashMap::new();
    let mut rescan = interval(Duration::from_secs(5));
    rescan.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        let candidates = tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            _ = resume.notified() => {
                log::info!("Reconnecting devices after system resume");
                stop_devices(&mut tasks, true).await;
                // Give USB interfaces time to return. Polling retries if they're late.
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = sleep(Duration::from_secs(1)) => {},
                }
                rescan.reset_immediately();
                continue;
            },
            result = async { rescan.tick().await; get_candidates().await } => match result {
                Ok(candidates) => candidates,
                Err(err) => {
                    log::warn!("Device enumeration failed: {err}; retrying");
                    continue;
                }
            },
        };
        // Cleanup is awaited outside cancellable futures, so an old task can
        // never outlive its entry and interfere with a replacement.
        reconcile_devices(&mut tasks, candidates, true).await;
    }
    stop_devices(&mut tasks, false).await;
}

/// One bounded burst of enumeration after startup, a relevant USB event or resume.
/// Idle time never schedules another scan on its own.
#[cfg(any(target_os = "windows", test))]
const RETRY_DELAYS: [Duration; 4] = [
    Duration::ZERO,
    Duration::from_secs(1),
    Duration::from_secs(3),
    Duration::from_secs(7),
];

#[cfg(any(target_os = "windows", test))]
struct DiscoveryBurst {
    started: Instant,
    next: usize,
}

#[cfg(any(target_os = "windows", test))]
impl DiscoveryBurst {
    fn new(started: Instant) -> Self {
        Self { started, next: 0 }
    }

    fn deadline(&self) -> Option<Instant> {
        RETRY_DELAYS
            .get(self.next)
            .map(|delay| self.started + *delay)
    }

    fn rearm_arrival(&mut self, now: Instant) {
        // Do not postpone an already queued first scan during event chatter.
        if self.next != 0 || self.deadline().is_none() {
            *self = Self::new(now + Duration::from_millis(250));
        }
    }

    fn advance(&mut self) {
        self.next = (self.next + 1).min(RETRY_DELAYS.len());
    }
}

#[cfg(any(target_os = "windows", test))]
async fn wait_for_scan(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => sleep_until(deadline).await,
        None => std::future::pending::<()>().await,
    }
}

#[cfg(target_os = "windows")]
#[derive(Debug, PartialEq, Eq)]
enum WatchExit {
    Shutdown,
    Resume,
    Failed,
}

/// A Windows HID interface link contains VID/PID in its hardware-id component.
/// Filter before querying the hardware so unrelated keyboard/mouse arrivals
/// cannot trigger a complete enumeration or cause a notification feedback loop.
#[cfg(any(target_os = "windows", test))]
fn is_supported_hid_path(path: &str) -> bool {
    let path = path.to_ascii_lowercase();
    let Some(hardware_id) = path
        .strip_prefix(r"\\?\hid#")
        .and_then(|s| s.split('#').next())
    else {
        return false;
    };
    let value = |prefix: &str| {
        hardware_id.split('&').find_map(|part| {
            let hex = part.strip_prefix(prefix)?;
            (hex.len() == 4 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
                .then(|| u16::from_str_radix(hex, 16).ok())
                .flatten()
        })
    };
    match (value("vid_"), value("pid_")) {
        (Some(vid), Some(pid)) => Kind::from_vid_pid(vid, pid).is_some(),
        _ => false,
    }
}

#[cfg(target_os = "windows")]
fn normalized_hid_path(id: &DeviceId) -> Option<String> {
    match id {
        DeviceId::UncPath(path) => Some(path.to_string_lossy().to_ascii_lowercase()),
        _ => None,
    }
}

#[cfg(target_os = "windows")]
async fn remove_disconnected_interface(tasks: &mut HashMap<String, DeviceTask>, path: &str) {
    // Composite decks may present other HID interfaces. Only the exact path
    // owned by a registered task is proof that this task was disconnected.
    let removed: Vec<_> = tasks
        .iter()
        .filter(|(_, task)| task.interface_path.as_deref() == Some(path))
        .map(|(id, _)| id.clone())
        .collect();
    for id in &removed {
        tasks[id].cancel.cancel();
    }
    for id in removed {
        finish_device(&id, tasks.remove(&id).unwrap()).await;
    }
}

#[cfg(target_os = "windows")]
async fn event_watcher_task(shutdown: CancellationToken, resume: Arc<Notify>) {
    let mut tasks = HashMap::new();
    let mut failures = 0;
    loop {
        let session_started = Instant::now();
        let result = event_watch_session(&mut tasks, &shutdown, &resume).await;
        // A long-lived subscription has a fresh failure budget, but a stream
        // that opens and immediately closes must not retry forever.
        if session_started.elapsed() >= Duration::from_secs(30) {
            failures = 0;
        }
        let mut reset_devices = result == WatchExit::Resume;
        match result {
            WatchExit::Shutdown => break,
            WatchExit::Resume => failures = 0,
            WatchExit::Failed => {
                failures += 1;
                if failures >= RETRY_DELAYS.len() {
                    // Preserve an already working deck and do one best-effort
                    // discovery before waiting for a fresh wake event. Never
                    // silently fall back to constant USB polling.
                    log::warn!("USB event watcher unavailable; waiting for system resume");
                    let candidates = tokio::select! {
                        biased;
                        _ = shutdown.cancelled() => break,
                        _ = resume.notified() => {
                            failures = 0;
                            stop_devices(&mut tasks, true).await;
                            continue;
                        },
                        result = get_candidates() => result,
                    };
                    if let Ok(candidates) = candidates {
                        reconcile_devices(&mut tasks, candidates, false).await;
                    }
                    let mut cleanup = interval(Duration::from_secs(1));
                    cleanup.set_missed_tick_behavior(MissedTickBehavior::Skip);
                    loop {
                        tokio::select! {
                            biased;
                            _ = shutdown.cancelled() => break,
                            _ = resume.notified() => { reset_devices = true; break; },
                            _ = cleanup.tick() => {
                                // No enumeration while degraded; remove ended tasks.
                                for id in finished_ids(&tasks) {
                                    finish_device(&id, tasks.remove(&id).unwrap()).await;
                                }
                            }
                        }
                    }
                    if shutdown.is_cancelled() {
                        break;
                    }
                    failures = 0;
                }
            }
        }
        // Only discard healthy handles on actual resume (or a resume received
        // while waiting for a failed notification backend).
        if reset_devices {
            stop_devices(&mut tasks, true).await;
        }
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            _ = sleep(Duration::from_secs(1)) => {},
        }
    }
    stop_devices(&mut tasks, false).await;
}

#[cfg(target_os = "windows")]
async fn event_watch_session(
    tasks: &mut HashMap<String, DeviceTask>,
    shutdown: &CancellationToken,
    resume: &Notify,
) -> WatchExit {
    // The pinned async-hid Win32 backend uses CM_Register_Notification. Subscribe
    // BEFORE the first snapshot and avoid mirajazz's watcher, which enumerates
    // devices before subscription and unwraps queries for unrelated arrivals.
    let backend = mirajazz::device::new_hid_backend();
    let mut events = match backend.watch() {
        Ok(events) => events,
        Err(err) => {
            log::warn!("USB event watcher initialization failed: {err}");
            return WatchExit::Failed;
        }
    };
    let mut scans = DiscoveryBurst::new(Instant::now());
    let mut retried_faults = HashSet::new();
    // This timer only inspects JoinHandles in memory; it never enumerates USB.
    let mut cleanup = interval(Duration::from_secs(1));
    cleanup.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => return WatchExit::Shutdown,
            _ = resume.notified() => {
                log::info!("Reconnecting devices after system resume");
                return WatchExit::Resume;
            },
            _ = wait_for_scan(scans.deadline()) => {
                log::debug!("Event-driven USB enumeration attempt {} of {}", scans.next + 1, RETRY_DELAYS.len());
                scans.advance();
                let candidates = tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => return WatchExit::Shutdown,
                    _ = resume.notified() => return WatchExit::Resume,
                    result = get_candidates() => match result {
                        Ok(candidates) => candidates,
                        Err(err) => {
                            log::warn!("USB enumeration failed: {err}");
                            continue;
                        }
                    },
                };
                // Cleanup is deliberately outside cancellable futures.
                // A transient enumeration error can omit a still-working deck.
                // Event mode never prunes healthy tasks based on snapshots alone.
                reconcile_devices(tasks, candidates, false).await;
            },
            _ = cleanup.tick() => {
                for id in finished_ids(tasks) {
                    let task = tasks.remove(&id).unwrap();
                    let lived = task.started.elapsed();
                    finish_device(&id, task).await;
                    // Healthy long-lived connections get a fresh recovery budget.
                    // Persistent initialization failures must not start endless scans.
                    if lived >= Duration::from_secs(30) { retried_faults.remove(&id); }
                    if scans.deadline().is_none() && retried_faults.insert(id) {
                        scans = DiscoveryBurst::new(Instant::now() + Duration::from_secs(1));
                    }
                }
            },
            event = events.next() => {
                let Some(event) = event else {
                    log::warn!("USB event watcher stopped unexpectedly");
                    return WatchExit::Failed;
                };
                let (id, connected) = match &event {
                    DeviceEvent::Connected(id) => (id, true),
                    DeviceEvent::Disconnected(id) => (id, false),
                };
                let Some(path) = normalized_hid_path(id).filter(|path| is_supported_hid_path(path)) else {
                    continue;
                };
                if connected {
                    log::debug!("USB deck arrival; scheduling bounded rediscovery");
                    // Debounce the burst for multiple composite-device events.
                    scans.rearm_arrival(Instant::now());
                    retried_faults.clear();
                } else {
                    log::debug!("USB deck removal; closing matching interface only");
                    // A removal never starts a burst or opens unrelated HID devices.
                    remove_disconnected_interface(tasks, &path).await;
                }
            },
        }
    }
}

#[cfg(target_os = "windows")]
fn finished_ids(tasks: &HashMap<String, DeviceTask>) -> Vec<String> {
    tasks
        .iter()
        .filter(|(_, task)| task.handle.is_finished())
        .map(|(id, _)| id.clone())
        .collect()
}

async fn reconcile_devices(
    tasks: &mut HashMap<String, DeviceTask>,
    candidates: Vec<CandidateDevice>,
    prune_missing: bool,
) {
    let stopped: Vec<_> = tasks
        .iter()
        .filter(|(id, task)| {
            task.handle.is_finished()
                || (prune_missing && !candidates.iter().any(|candidate| &candidate.id == *id))
        })
        .map(|(id, _)| id.clone())
        .collect();
    // Cancel all removed devices before awaiting any of their shutdowns.
    for id in &stopped {
        tasks[id].cancel.cancel();
    }
    for id in stopped {
        finish_device(&id, tasks.remove(&id).unwrap()).await;
    }
    for candidate in candidates {
        tasks.entry(candidate.id.clone()).or_insert_with(|| {
            let cancel = CancellationToken::new();
            #[cfg(target_os = "windows")]
            let interface_path = normalized_hid_path(&candidate.dev.id);
            let handle = tokio::spawn(device_task(candidate, cancel.clone()));
            DeviceTask {
                cancel,
                handle,
                #[cfg(target_os = "windows")]
                interface_path,
                #[cfg(target_os = "windows")]
                started: Instant::now(),
            }
        });
    }
}

async fn stop_devices(tasks: &mut HashMap<String, DeviceTask>, force: bool) {
    for task in tasks.values() {
        task.cancel.cancel();
        if force {
            // Resume must discard stale handles, even during pending initialization.
            task.handle.abort();
        }
    }
    for (id, task) in tasks.drain() {
        finish_device(&id, task).await;
    }
}

async fn finish_device(id: &str, mut task: DeviceTask) {
    if let Err(err) = (&mut task.handle).await
        && !err.is_cancelled()
    {
        log::warn!("Device {id} task failed: {err}");
    }
    if DEVICES.write().await.remove(id).is_some() {
        match timeout(
            Duration::from_secs(2),
            device_plugin::unregister_device(id.to_owned()),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(err)) => log::warn!("Failed to deregister device {id}: {err}"),
            Err(_) => log::warn!("Timed out deregistering device {id}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::oneshot;

    struct StaleHandle(Option<oneshot::Sender<()>>);

    impl Drop for StaleHandle {
        fn drop(&mut self) {
            self.0.take().unwrap().send(()).ok();
        }
    }

    #[test]
    fn raw_windows_events_filter_only_supported_deck_ids() {
        assert!(is_supported_hid_path(
            r"\\?\HID#VID_0300&PID_3013&MI_00#instance#{guid}"
        ));
        assert!(is_supported_hid_path(
            r"\\?\hid#vid_5548&pid_1023#device#{guid}"
        ));
        assert!(!is_supported_hid_path(
            r"\\?\hid#vid_046d&pid_c54d#mouse#{guid}"
        ));
        assert!(!is_supported_hid_path(
            r"\\?\hid#vid_0300&pid_9999#keyboard#{guid}"
        ));
        assert!(!is_supported_hid_path(
            r"\\?\hid#vid_0300&pid_30130#invalid#{guid}"
        ));
        assert!(!is_supported_hid_path(
            r"\\?\hid#other#vid_0300&pid_3013#{guid}"
        ));
    }

    #[tokio::test]
    async fn discovery_burst_is_bounded() {
        let start = Instant::now();
        let mut burst = DiscoveryBurst::new(start);
        for delay in RETRY_DELAYS {
            assert_eq!(burst.deadline(), Some(start + delay));
            burst.advance();
        }
        assert_eq!(burst.deadline(), None);
        burst.advance();
        assert_eq!(burst.deadline(), None);
        assert!(
            timeout(Duration::from_millis(20), wait_for_scan(burst.deadline()))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn fresh_event_rearms_discovery_after_idle() {
        let now = Instant::now();
        let mut burst = DiscoveryBurst::new(now);
        for _ in RETRY_DELAYS {
            burst.advance();
        }
        assert!(burst.deadline().is_none());
        let new_event = now + Duration::from_secs(30);
        burst = DiscoveryBurst::new(new_event);
        assert_eq!(burst.deadline(), Some(new_event));
    }

    #[test]
    fn event_chatter_does_not_postpone_first_scan() {
        let now = Instant::now();
        let mut burst = DiscoveryBurst::new(now);
        burst.rearm_arrival(now + Duration::from_millis(100));
        assert_eq!(burst.deadline(), Some(now));
        burst.advance();
        let arrival = now + Duration::from_secs(1);
        burst.rearm_arrival(arrival);
        let first = arrival + Duration::from_millis(250);
        assert_eq!(burst.deadline(), Some(first));
        burst.rearm_arrival(arrival + Duration::from_millis(200));
        assert_eq!(burst.deadline(), Some(first));
    }

    #[tokio::test]
    async fn event_snapshot_does_not_remove_healthy_device() {
        let cancel = CancellationToken::new();
        let child = cancel.clone();
        let handle = tokio::spawn(async move {
            child.cancelled().await;
        });
        let mut tasks = HashMap::from([(
            "healthy".to_owned(),
            DeviceTask {
                cancel: cancel.clone(),
                handle,
                #[cfg(target_os = "windows")]
                interface_path: None,
                #[cfg(target_os = "windows")]
                started: Instant::now(),
            },
        )]);
        reconcile_devices(&mut tasks, Vec::new(), false).await;
        assert!(tasks.contains_key("healthy"));
        assert!(!cancel.is_cancelled());
        stop_devices(&mut tasks, false).await;
    }

    #[tokio::test]
    async fn polling_removal_waits_for_graceful_device_exit() {
        let cancel = CancellationToken::new();
        let stopped = cancel.clone();
        let (finished, cleanup) = oneshot::channel();
        let handle = tokio::spawn(async move {
            stopped.cancelled().await;
            // A forced abort would drop this sender without completing cleanup.
            finished.send(()).unwrap();
        });
        let mut tasks = HashMap::from([(
            "unplugged-device".to_owned(),
            DeviceTask {
                cancel,
                handle,
                #[cfg(target_os = "windows")]
                interface_path: None,
                #[cfg(target_os = "windows")]
                started: Instant::now(),
            },
        )]);

        timeout(
            Duration::from_secs(1),
            reconcile_devices(&mut tasks, Vec::new(), true),
        )
        .await
        .expect("polling must stop devices missing from enumeration");
        cleanup
            .await
            .expect("graceful cleanup must finish before removal");
        assert!(tasks.is_empty());
    }

    #[tokio::test]
    async fn resume_releases_stale_handles_even_when_device_task_is_stuck() {
        let cancel = CancellationToken::new();
        let (started, running) = oneshot::channel();
        let (released, dropped) = oneshot::channel();
        let handle = tokio::spawn(async move {
            let _handle = StaleHandle(Some(released));
            started.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        let mut tasks = HashMap::from([(
            "stuck-before-resume".to_owned(),
            DeviceTask {
                cancel: cancel.clone(),
                handle,
                #[cfg(target_os = "windows")]
                interface_path: None,
                #[cfg(target_os = "windows")]
                started: Instant::now(),
            },
        )]);
        running.await.unwrap();

        timeout(Duration::from_secs(1), stop_devices(&mut tasks, true))
            .await
            .expect("resume must not wait for unresponsive device I/O");
        dropped
            .await
            .expect("stale handle must be released before reconnect");
        assert!(tasks.is_empty());
        assert!(cancel.is_cancelled());
    }
}
