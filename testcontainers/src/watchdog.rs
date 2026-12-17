//! Watchdog that stops and removes containers when the process is interrupted, and force-removes them on a second interrupt or a Windows console close.
//!
//! By default, the watchdog is disabled. To enable it, enable the `watchdog` feature.
//! Its handlers are installed before the first admitted start, and cleanup runs on a background thread.

use std::{
    collections::HashSet,
    future::{poll_fn, Future},
    sync::{mpsc, Arc, OnceLock},
    task::{Context, Poll},
    thread,
    time::Duration,
};

use futures::{stream::FuturesUnordered, StreamExt};
use tokio::runtime::Runtime;

use crate::core::cleanup::ContainerResource;

mod registry;
pub(crate) use registry::{admit, check_startup, commit, register, request_removal, unregister};

/// Seconds Docker gives a container to stop before killing it, small enough to fit nextest's 10 second grace period.
const STOP_TIMEOUT_SECS: i32 = 5;
/// How long removal waits for the stop request, since Docker answers it only once a killed container has exited.
const STOP_REQUEST_LIMIT: Duration = Duration::from_secs(7);

static WATCHDOG: OnceLock<()> = OnceLock::new();

/// Installs the signal handlers before returning, so a signal from then on reaches the background thread.
fn start() {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            log::error!(
                "Failed to start the watchdog runtime, interrupts keep their default behaviour: {error}"
            );
            return;
        }
    };
    let (sender, receiver) = mpsc::sync_channel(1);
    // The thread starts before any handler is installed, so a failed spawn leaves no interrupt unhandled.
    let spawned = thread::Builder::new()
        .name("testcontainers-watchdog".into())
        .spawn(move || watch(&receiver));
    if let Err(error) = spawned {
        log::error!(
            "Failed to start the watchdog thread, interrupts keep their default behaviour: {error}"
        );
        // Dropping a runtime inside the caller's async context panics.
        runtime.shutdown_background();
        return;
    }
    let events = {
        let _context = runtime.enter();
        platform::Events::register()
    };
    if let Err(mpsc::SendError((runtime, _))) = sender.send((runtime, events)) {
        runtime.shutdown_background();
    }
}

fn watch(receiver: &mpsc::Receiver<(Runtime, platform::Events)>) {
    let Ok((runtime, events)) = receiver.recv() else {
        return;
    };
    runtime.block_on(platform::watch(events));
}

#[cfg(unix)]
mod platform {
    use signal_hook::consts::{SIGINT, SIGQUIT, SIGTERM};
    use tokio::signal::unix::{signal, Signal, SignalKind};

    use super::{install, next};

    pub(super) async fn watch(mut events: Events) {
        let signal = events.recv().await;
        super::clean_up(events.recv()).await;

        let _ = signal_hook::low_level::emulate_default_handler(signal);
    }

    /// A signal whose handler failed to install is `None` and keeps its default behaviour.
    pub(super) struct Events {
        interrupt: Option<Signal>,
        terminate: Option<Signal>,
        quit: Option<Signal>,
    }

    impl Events {
        /// Must run inside the watchdog runtime's context.
        pub(super) fn register() -> Self {
            Self {
                interrupt: install(signal(SignalKind::interrupt()), "SIGINT"),
                terminate: install(signal(SignalKind::terminate()), "SIGTERM"),
                quit: install(signal(SignalKind::quit()), "SIGQUIT"),
            }
        }

        /// Waits for the next termination signal and returns its number.
        async fn recv(&mut self) -> i32 {
            tokio::select! {
                () = next(&mut self.interrupt, Signal::poll_recv) => SIGINT,
                () = next(&mut self.terminate, Signal::poll_recv) => SIGTERM,
                () = next(&mut self.quit, Signal::poll_recv) => SIGQUIT,
            }
        }
    }
}

#[cfg(windows)]
mod platform {
    use tokio::signal::windows::{ctrl_break, ctrl_c, ctrl_close, CtrlBreak, CtrlC, CtrlClose};

    use super::{install, next};

    /// Exit code the default console control handler ends the process with.
    const STATUS_CONTROL_C_EXIT: i32 = 0xC000_013A_u32.cast_signed();

    /// Exits the way the default console handler would have, since listening for events replaced it.
    pub(super) async fn watch(mut events: Events) {
        match events.recv().await {
            ConsoleEvent::Interrupt => super::clean_up(events.recv()).await,
            ConsoleEvent::Close => {
                super::registry::close();
                super::force_cleanup().await;
            }
        }

        std::process::exit(STATUS_CONTROL_C_EXIT);
    }

    enum ConsoleEvent {
        /// CTRL+C or CTRL+BREAK, which leave the process as long as it needs.
        Interrupt,
        /// Console close, after which Windows ends the process within 5 seconds.
        Close,
    }

    /// An event whose handler failed to install is `None` and keeps its default behaviour.
    pub(super) struct Events {
        ctrl_c: Option<CtrlC>,
        ctrl_break: Option<CtrlBreak>,
        ctrl_close: Option<CtrlClose>,
    }

    impl Events {
        /// Must run inside the watchdog runtime's context.
        pub(super) fn register() -> Self {
            Self {
                ctrl_c: install(ctrl_c(), "CTRL+C"),
                ctrl_break: install(ctrl_break(), "CTRL+BREAK"),
                ctrl_close: install(ctrl_close(), "console close"),
            }
        }

        async fn recv(&mut self) -> ConsoleEvent {
            tokio::select! {
                () = next(&mut self.ctrl_c, CtrlC::poll_recv) => ConsoleEvent::Interrupt,
                () = next(&mut self.ctrl_break, CtrlBreak::poll_recv) => ConsoleEvent::Interrupt,
                () = next(&mut self.ctrl_close, CtrlClose::poll_recv) => ConsoleEvent::Close,
            }
        }
    }
}

fn install<S>(stream: std::io::Result<S>, name: &str) -> Option<S> {
    stream
        .inspect_err(|error| {
            log::error!("Failed to watch {name}, it keeps its default behaviour: {error}");
        })
        .ok()
}

/// Waits for the next event on `stream`, forever when it is not watched.
async fn next<S>(stream: &mut Option<S>, poll: fn(&mut S, &mut Context<'_>) -> Poll<Option<()>>) {
    if let Some(stream) = stream {
        if poll_fn(|cx| poll(stream, cx)).await.is_some() {
            return;
        }
    }
    // A closed stream never yields again, like an event that is not watched.
    std::future::pending().await
}

/// Stops and removes the registered containers, force-removing them if `escalation` completes first.
async fn clean_up(escalation: impl Future) {
    registry::close();
    tokio::select! {
        result = tokio::time::timeout(STOP_REQUEST_LIMIT, drain(false)) => {
            if result.is_err() { force_cleanup().await; }
        }
        _ = escalation => force_cleanup().await,
    }
}

// Includes already-admitted creates that return IDs after the first snapshot.
// The caller bounds this loop; an unresponsive daemon never delays exit forever.
async fn drain(force: bool) {
    let mut attempted = HashSet::new();
    let mut pending = FuturesUnordered::new();
    loop {
        let (containers, _) = registry::snapshot();
        for resource in containers {
            if attempted.insert(resource.key().clone()) {
                pending.push(async move {
                    let attempt = CleanupAttempt { resource };
                    if !force {
                        attempt.stop().await;
                    }
                    let dispatched = attempt.remove().await;
                    (attempt.resource.key().clone(), dispatched)
                });
            }
        }
        if pending.is_empty() && registry::finish_if_idle() {
            return;
        }
        // Keep polling new registrations while previous Docker requests are
        // pending. Each resource gets one attempt per graceful/force phase.
        tokio::select! {
            completed = pending.next(), if !pending.is_empty() => {
                if let Some((key, false)) = completed {
                    // Eligibility expired before dispatch. A later explicit rm
                    // still deserves this phase's actual removal attempt.
                    attempted.remove(&key);
                }
            },
            () = registry::wait_for_change() => {},
        }
    }
}

async fn force_cleanup() {
    const FORCE_LIMIT: Duration = Duration::from_secs(2);
    if tokio::time::timeout(FORCE_LIMIT, drain(true))
        .await
        .is_err()
    {
        log::warn!("Watchdog cleanup exceeded its force-removal deadline; remaining resources may need external cleanup");
    }
}

struct CleanupAttempt {
    resource: Arc<ContainerResource>,
}

impl CleanupAttempt {
    async fn stop(&self) {
        let resource = &self.resource;
        if !registry::eligible(resource.key()) {
            return;
        }
        let id = resource.id();
        if resource.container_present() {
            let stop = resource.client().stop(id, Some(STOP_TIMEOUT_SECS));
            match tokio::time::timeout(STOP_REQUEST_LIMIT, stop).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    log::error!("Failed to stop container {id} on interrupt: {error}")
                }
                Err(_) => log::error!(
                    "Container {id} did not stop within {STOP_REQUEST_LIMIT:?} of the interrupt"
                ),
            }
        }
    }

    async fn remove(&self) -> bool {
        let resource = &self.resource;
        // A queued attempt may outlive the explicit rm that made a persistent
        // resource eligible, especially while awaiting a graceful stop.
        if !registry::eligible(resource.key()) {
            return false;
        }
        match resource.try_remove().await {
            Ok(true) => {}
            Ok(false) => log::warn!(
                "Network cleanup for container {} is busy; its best-effort removal may remain incomplete",
                resource.id()
            ),
            Err(error) => log::error!(
                "Failed to remove container {} on interrupt: {error}",
                resource.id()
            ),
        }
        #[cfg(feature = "reusable-containers")]
        if !resource.container_present() {
            crate::core::reuse::ReusableResources::forget(resource);
        }
        if resource.ownership_released() {
            unregister(resource.key());
        }
        true
    }
}

/// Starts the existing signal watcher once, before startup may commit.
pub(crate) fn ensure_started() {
    WATCHDOG.get_or_init(start);
}

#[cfg(test)]
mod tests;
