//! "Is WayVR's overlay open right now?"
//!
//! By default devices are drawn only while WayVR is shown (its show/hide
//! toggle), in a game or in WayVR's own space.
//!
//! How we find out: `wayvrctl window-list --visible`, the CLI WayVR ships,
//! lists the overlays that are currently shown. When WayVR is hidden, only
//! `watch` (always on the wrist) stays in that list; when shown, the screens
//! (`DP-1`, ...) and/or `Dashboard` appear. WayVR's IPC also defines DashboardShown/Hidden
//! events, but the WayVR source never sends them, so polling it is.
//!
//! Why the CLI and not the IPC crate: calling WayVR's own tool keeps WayVR
//! code out of this repo and survives protocol changes. It runs on a
//! background thread, so a slow or hung WayVR can never stall the frame loop.
//!
//! One connection, not one per poll: a fresh `wayvrctl` per poll made WayVR
//! log "IPC Client wayvrctl-<pid> connected/disconnected" ~3 times a second.
//! Instead we keep a single `wayvrctl batch` running (it reads commands from
//! stdin over one IPC connection). Its output has no end-of-answer marker,
//! so each poll sends `window-list --visible` followed by `input-state`,
//! whose answer is one JSON line starting with `{` (an overlay name never
//! does): the names before that line are the answer.

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

/// How often to ask WayVR.
const POLL_INTERVAL: Duration = Duration::from_millis(300);
/// Give up on one answer after this long (WayVR hung): reconnect.
const CALL_TIMEOUT: Duration = Duration::from_secs(2);
/// Wait this long before reconnecting after wayvrctl failed or exited.
const RETRY_INTERVAL: Duration = Duration::from_secs(2);

/// Overlays that stay visible while WayVR is hidden, so they don't count.
const ALWAYS_VISIBLE: &[&str] = &["watch"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WayVrState {
    /// WayVR isn't running, or `wayvrctl` failed or isn't installed.
    Unknown,
    Open,
    Closed,
}

/// From the names `wayvrctl window-list --visible` prints: open if anything
/// besides the always-visible overlays is shown.
pub fn is_open<'a>(visible: impl IntoIterator<Item = &'a str>) -> bool {
    visible
        .into_iter()
        .map(str::trim)
        .any(|name| !name.is_empty() && !ALWAYS_VISIBLE.contains(&name))
}

/// Polls WayVR in the background; `state()` is always instant.
pub struct WayVrWatcher {
    state: Arc<AtomicU8>,
}

impl WayVrWatcher {
    pub fn spawn() -> Self {
        let state = Arc::new(AtomicU8::new(encode(WayVrState::Unknown)));
        let shared = state.clone();
        // Detached: it lives as long as the process.
        std::thread::Builder::new()
            .name("wayvr-watch".into())
            .spawn(move || loop {
                // Each session lasts until wayvrctl exits (e.g. WayVR
                // restarted) or stops answering. Then reconnect, slowly, so a
                // missing WayVR doesn't mean a process spawn every poll.
                run_session(&shared);
                shared.store(encode(WayVrState::Unknown), Ordering::Relaxed);
                std::thread::sleep(RETRY_INTERVAL);
            })
            .expect("spawning the WayVR watcher thread");
        Self { state }
    }

    pub fn state(&self) -> WayVrState {
        match self.state.load(Ordering::Relaxed) {
            1 => WayVrState::Open,
            2 => WayVrState::Closed,
            _ => WayVrState::Unknown,
        }
    }
}

fn encode(s: WayVrState) -> u8 {
    match s {
        WayVrState::Unknown => 0,
        WayVrState::Open => 1,
        WayVrState::Closed => 2,
    }
}

/// One `wayvrctl batch` process, polled until it fails.
fn run_session(state: &AtomicU8) {
    let Ok(mut child) = Command::new("wayvrctl")
        .arg("batch")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null()) // it logs "Authenticated..." there
        .spawn()
    else {
        return; // not installed
    };
    let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        let _ = child.kill();
        let _ = child.wait();
        return;
    };
    // Reading blocks, so a helper thread forwards lines; the poll loop can
    // then give up on a hung WayVR with a timeout. It ends at EOF, i.e. when
    // the child is killed or exits.
    let (tx, rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });

    'poll: loop {
        if stdin
            .write_all(b"window-list --visible\ninput-state\n")
            .and_then(|_| stdin.flush())
            .is_err()
        {
            break; // wayvrctl exited
        }
        let deadline = Instant::now() + CALL_TIMEOUT;
        let mut visible = vec![];
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left) {
                Ok(line) if line.starts_with('{') => break, // end of this answer
                Ok(line) => visible.push(line),
                Err(_) => break 'poll, // timed out or wayvrctl exited
            }
        }
        let now = if is_open(visible.iter().map(String::as_str)) {
            WayVrState::Open
        } else {
            WayVrState::Closed
        };
        state.store(encode(now), Ordering::Relaxed);
        std::thread::sleep(POLL_INTERVAL);
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_what_wayvr_reported_on_the_users_machine() {
        // Hidden: only the wrist watch.
        assert!(!is_open(["watch"]));
        assert!(!is_open([]));
        // Shown: screens and/or dashboard.
        assert!(is_open(["DP-1", "HDMI-A-1", "watch"]));
        assert!(is_open(["watch", "Dashboard"]));
        assert!(is_open("DP-1\nwatch\n".lines()));
    }
}
