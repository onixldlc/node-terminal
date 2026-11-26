//! What an upload connection can do to a running terminal session: type
//! into it, show text in its frontend, and borrow its I/O for a while (to
//! talk ZMODEM to `rz` through it).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::mpsc;

pub struct Live {
    /// The login shell; its terminal's foreground job decides where uploads go.
    pub shell_pid: Option<u32>,
    input: std::sync::mpsc::Sender<Vec<u8>>,
    display: mpsc::Sender<Vec<u8>>,
    tap: Mutex<Slot>,
    busy: AtomicBool,
}

#[derive(Default)]
struct Slot {
    tap: Option<Tap>,
    closed: bool,
}

/// While installed, the session sends PTY output and keyboard input here
/// instead of to the browser and the PTY.
#[derive(Clone)]
pub struct Tap {
    pub output: mpsc::Sender<Vec<u8>>,
    pub keys: mpsc::Sender<Vec<u8>>,
}

pub struct Tapped {
    pub output: mpsc::Receiver<Vec<u8>>,
    pub keys: mpsc::Receiver<Vec<u8>>,
    live: Arc<Live>,
}

impl Drop for Tapped {
    fn drop(&mut self) {
        self.live.tap.lock().unwrap_or_else(|e| e.into_inner()).tap = None;
    }
}

pub struct Busy(Arc<Live>);

impl Drop for Busy {
    fn drop(&mut self) {
        self.0.busy.store(false, Ordering::SeqCst);
    }
}

impl Live {
    pub fn new(
        shell_pid: Option<u32>,
        input: std::sync::mpsc::Sender<Vec<u8>>,
        display: mpsc::Sender<Vec<u8>>,
    ) -> Live {
        Live { shell_pid, input, display, tap: Mutex::default(), busy: AtomicBool::new(false) }
    }

    /// Writes to the PTY as if typed. False once the session is gone.
    pub fn write(&self, data: Vec<u8>) -> bool {
        !self.is_closed() && self.input.send(data).is_ok()
    }

    /// Shows bytes in the session's terminal without going through the PTY.
    pub async fn show(&self, data: Vec<u8>) {
        if !data.is_empty() {
            let _ = self.display.send(data).await;
        }
    }

    /// One upload per session at a time.
    pub fn try_busy(self: &Arc<Self>) -> Option<Busy> {
        self.busy
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| Busy(self.clone()))
    }

    /// Takes over the session's I/O until the returned value is dropped.
    pub fn tap(self: &Arc<Self>) -> Option<Tapped> {
        let mut slot = self.tap.lock().unwrap_or_else(|e| e.into_inner());
        if slot.closed || slot.tap.is_some() {
            return None;
        }
        let (out_tx, output) = mpsc::channel(64);
        let (keys_tx, keys) = mpsc::channel(64);
        slot.tap = Some(Tap { output: out_tx, keys: keys_tx });
        Some(Tapped { output, keys, live: self.clone() })
    }

    /// Used by the session loop for every chunk of I/O.
    pub fn current_tap(&self) -> Option<Tap> {
        self.tap.lock().unwrap_or_else(|e| e.into_inner()).tap.clone()
    }

    /// The session ended: release any tap (its reader sees the channels
    /// close) and refuse new ones.
    pub fn close(&self) {
        let mut slot = self.tap.lock().unwrap_or_else(|e| e.into_inner());
        slot.closed = true;
        slot.tap = None;
    }

    fn is_closed(&self) -> bool {
        self.tap.lock().unwrap_or_else(|e| e.into_inner()).closed
    }
}
