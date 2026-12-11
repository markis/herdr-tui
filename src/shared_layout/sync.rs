//! Reads the local core's `herdr-app` document and hands each new version to the app loop.
//!
//! One read is in flight at a time; events that arrive during a read only mark the
//! document dirty, so bursts of changes collapse into the next read.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;
use tracing::{debug, warn};

use super::{SharedLayout, DOC_NAME};
use crate::core_backend::{self, DocWatch};
use crate::events::AppEvent;

/// How often the terminal list is read again without an event, so grace periods end.
const TERMINAL_REFRESH: Duration = Duration::from_secs(2);
/// The shortest gap between two terminal list reads, so event bursts cost one read.
const TERMINAL_MIN_GAP: Duration = Duration::from_millis(250);

/// How often the reader checks that its core connection is still up.
const CONNECTION_CHECK: Duration = Duration::from_secs(1);
const RETRY_DELAY: Duration = Duration::from_secs(2);

/// Starts the reader. The watch is registered first, so no doc event is missed.
pub(crate) fn start(events: mpsc::Sender<AppEvent>) {
    let watch = core_backend::watch_doc(DOC_NAME);
    let spawned = crate::thread_spawn::spawn_named("herdr-layout-mirror", move || {
        run(&watch, &events);
    });
    if let Err(err) = spawned {
        warn!(%err, "cannot start reading herdr-app's layout");
    }
}

fn run(watch: &Arc<DocWatch>, events: &mpsc::Sender<AppEvent>) {
    let mut applied: Option<u64> = None;
    let mut force = false;
    let mut failing = false;
    loop {
        let wake = watch.wait(CONNECTION_CHECK);
        force |= wake.reconnected;
        if !wake.dirty {
            if !core_backend::connection_is_down() {
                continue;
            }
            // Nothing else reconnects while no pane is starting; a new connection needs a re-read.
            force = true;
        }
        match core_backend::doc_get(DOC_NAME) {
            Ok((value, version)) => {
                if failing {
                    debug!("reading herdr-app's layout again");
                    failing = false;
                }
                if !force && applied.is_some_and(|applied| version <= applied) {
                    continue;
                }
                let layout = Box::new(SharedLayout::decode(value, version));
                if events
                    .blocking_send(AppEvent::SharedLayoutRead { layout, force })
                    .is_err()
                {
                    return;
                }
                applied = Some(version);
                force = false;
            }
            Err(err) => {
                if !failing {
                    warn!(%err, "cannot read herdr-app's layout; retrying");
                    failing = true;
                }
                std::thread::sleep(RETRY_DELAY);
                watch.retry(force);
            }
        }
    }
}

/// Starts reading the core's live terminals on every terminal event, and every few seconds.
pub(crate) fn start_terminal_lister(events: mpsc::Sender<AppEvent>) {
    let watch = core_backend::watch_terminals();
    let spawned = crate::thread_spawn::spawn_named("herdr-core-terminals", move || {
        let mut failing = false;
        loop {
            watch.wait(TERMINAL_REFRESH);
            match core_backend::list_live_terminals() {
                Ok(terminals) => {
                    failing = false;
                    if events
                        .blocking_send(AppEvent::CoreTerminalsListed { terminals })
                        .is_err()
                    {
                        return;
                    }
                }
                Err(err) => {
                    if !failing {
                        warn!(%err, "cannot list herdr-core terminals; retrying");
                        failing = true;
                    }
                }
            }
            std::thread::sleep(TERMINAL_MIN_GAP);
        }
    });
    if let Err(err) = spawned {
        warn!(%err, "cannot start listing herdr-core terminals");
    }
}
