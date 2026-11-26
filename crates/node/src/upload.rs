//! File uploads. Each upload has its own WebSocket; the frontend names the
//! terminal session it was dropped on, and where the file goes depends on
//! what that terminal is running at that moment:
//!
//! * `ssh` in the foreground: the file goes through that ssh session into
//!   the remote shell's current directory. We type `rz` there and speak
//!   ZMODEM to it, like Xshell or SecureCRT do; the remote needs lrzsz.
//! * anything else (usually the shell itself): the file is written into the
//!   foreground process's working directory on this node.
//!
//! Either way the data streams through; nothing holds the whole file.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::extract::ws::Message;
use futures_util::StreamExt;
use proto::NodeMsg;
use tokio::io::AsyncWriteExt;

use crate::live::Live;
use crate::zmodem::{self, Item};
use crate::{close, send, AppState, Rx, Tx};

/// How long the frontend may go quiet in the middle of an upload.
const IDLE: Duration = Duration::from_secs(60);
const PROGRESS_EVERY: Duration = Duration::from_millis(250);

pub async fn serve(mut tx: Tx, mut rx: Rx, st: Arc<AppState>, peer: SocketAddr, session: u64, name: String, size: u64) {
    let started = Instant::now();
    let live = st.live.lock().unwrap_or_else(|e| e.into_inner()).get(&session).cloned();
    let result = match (live, clean_name(&name)) {
        (None, _) => Err("that terminal session is gone".to_string()),
        (_, None) => Err(format!("can't use {name:?} as a file name")),
        (Some(live), Some(name)) => match wait_turn(&live).await {
            None => Err("another upload into this terminal is still running".into()),
            Some(_busy) => {
                let target = target(&live);
                log!("{peer}: upload of {name:?} ({size} bytes) into session #{session}: {}", target.describe());
                match target {
                    Target::Dir(dir) => save_local(&mut tx, &mut rx, &dir, &name, size).await,
                    Target::Ssh(cmd) => send_remote(&mut tx, &mut rx, &live, &cmd, &name, size).await,
                }
            }
        },
    };
    match result {
        Ok(dest) => {
            let secs = started.elapsed().as_secs_f64();
            log!(
                "{peer}: upload into session #{session} done: {dest} ({:.1} MB/s)",
                size as f64 / 1e6 / secs.max(0.001)
            );
            let _ = send(&mut tx, &NodeMsg::UploadDone { dest }).await;
            close(&mut tx, 1000, "upload done").await;
        }
        Err(message) => {
            log!("{peer}: upload into session #{session} failed: {message}");
            let _ = send(&mut tx, &NodeMsg::Error { message }).await;
            close(&mut tx, 4004, "upload failed").await;
        }
    }
}

/// One upload per terminal at a time; a cancelled one may need a moment to
/// wind down, so wait a little before giving up.
async fn wait_turn(live: &Arc<Live>) -> Option<crate::live::Busy> {
    for _ in 0..50 {
        if let Some(busy) = live.try_busy() {
            return Some(busy);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    None
}

/// Keeps only the last path component and replaces control characters.
fn clean_name(name: &str) -> Option<String> {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("").trim();
    let clean: String = base.chars().map(|c| if c.is_control() { '_' } else { c }).collect();
    (!clean.is_empty() && clean != "." && clean != ".." && clean.len() <= 240).then_some(clean)
}

// ---- where does it go? -----------------------------------------------------

enum Target {
    Dir(PathBuf),
    /// The ssh command line in the foreground, for display.
    Ssh(String),
}

impl Target {
    fn describe(&self) -> String {
        match self {
            Target::Dir(d) => format!("into {}", d.display()),
            Target::Ssh(cmd) => format!("through `{cmd}` with ZMODEM"),
        }
    }
}

fn target(live: &Live) -> Target {
    let home = || std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"));
    let Some(shell) = live.shell_pid else { return Target::Dir(home()) };
    let fg = foreground_group(shell);
    if let Some(cmd) = fg.and_then(ssh_in_group) {
        return Target::Ssh(cmd);
    }
    let cwd = |pid: u32| std::fs::read_link(format!("/proc/{pid}/cwd")).ok();
    let dir = fg
        .and_then(|pg| cwd(pg as u32))
        .or_else(|| cwd(shell))
        .unwrap_or_else(home);
    Target::Dir(dir)
}

/// Fields of /proc/<pid>/stat after the command name.
fn stat(pid: u32) -> Option<(String, Vec<String>)> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let open = s.find('(')?;
    let close = s.rfind(')')?;
    let comm = s.get(open + 1..close)?.to_string();
    Some((comm, s[close + 1..].split_whitespace().map(str::to_string).collect()))
}

/// The foreground process group of the shell's terminal (`tpgid`).
fn foreground_group(shell: u32) -> Option<i32> {
    let (_, f) = stat(shell)?;
    // state ppid pgrp session tty_nr tpgid
    f.get(5)?.parse().ok().filter(|&p: &i32| p > 0)
}

/// If an `ssh` client is part of the foreground job, its command line.
fn ssh_in_group(pgid: i32) -> Option<String> {
    for entry in std::fs::read_dir("/proc").ok()?.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else { continue };
        let Some((comm, f)) = stat(pid) else { continue };
        if comm != "ssh" || f.get(2).and_then(|p| p.parse::<i32>().ok()) != Some(pgid) {
            continue;
        }
        let raw = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        let mut cmd = raw
            .split(|&b| b == 0)
            .filter(|a| !a.is_empty())
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        if cmd.is_empty() {
            cmd = "ssh".into();
        }
        if cmd.chars().count() > 80 {
            cmd = cmd.chars().take(79).collect::<String>() + "…";
        }
        return Some(cmd);
    }
    None
}

/// `/home/me/x` -> `~/x`, for display.
fn tilde(path: &Path) -> String {
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        if home != Path::new("/") {
            if let Ok(rest) = path.strip_prefix(&home) {
                return if rest.as_os_str().is_empty() { "~".into() } else { format!("~/{}", rest.display()) };
            }
        }
    }
    path.display().to_string()
}

struct Progress {
    last: Instant,
    sent: u64,
}

impl Progress {
    fn new() -> Progress {
        Progress { last: Instant::now(), sent: 0 }
    }

    async fn report(&mut self, tx: &mut Tx, bytes: u64, force: bool) -> Result<(), String> {
        if bytes != self.sent && (force || self.last.elapsed() >= PROGRESS_EVERY) {
            self.last = Instant::now();
            self.sent = bytes;
            send(tx, &NodeMsg::UploadProgress { bytes }).await.map_err(|_| "the browser went away".to_string())?;
        }
        Ok(())
    }
}

// ---- into a directory on this node -------------------------------------------

/// Removes a half-written file unless disarmed.
struct Scratch(Option<PathBuf>);

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

async fn save_local(tx: &mut Tx, rx: &mut Rx, dir: &Path, name: &str, size: u64) -> Result<String, String> {
    let tmp = dir.join(format!(".node-terminal-upload-{}-{:x}", std::process::id(), nanos()));
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .await
        .map_err(|e| format!("can't write in {}: {e}", dir.display()))?;
    let mut scratch = Scratch(Some(tmp.clone()));
    send(tx, &NodeMsg::UploadReady { dest: tilde(dir), remote: false })
        .await
        .map_err(|_| "the browser went away".to_string())?;

    let mut got = 0u64;
    let mut progress = Progress::new();
    while got < size {
        let data = match tokio::time::timeout(IDLE, rx.next()).await {
            Err(_) => return Err("the browser stopped sending".into()),
            Ok(Some(Ok(Message::Binary(data)))) => data,
            Ok(Some(Ok(Message::Close(_)))) | Ok(Some(Err(_))) | Ok(None) => return Err("cancelled".into()),
            Ok(Some(Ok(_))) => continue,
        };
        if got + data.len() as u64 > size {
            return Err("received more data than announced".into());
        }
        file.write_all(&data).await.map_err(|e| format!("writing {}: {e}", tmp.display()))?;
        got += data.len() as u64;
        progress.report(tx, got, false).await?;
    }
    file.flush().await.map_err(|e| format!("writing {}: {e}", tmp.display()))?;
    drop(file);

    let dest = publish(&tmp, dir, name)?;
    scratch.0 = None;
    progress.report(tx, got, true).await?;
    Ok(dest.display().to_string())
}

fn nanos() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
}

/// Gives the finished file its name without replacing anything: `name`,
/// else `name (1).ext`, `name (2).ext`, ...
fn publish(tmp: &Path, dir: &Path, name: &str) -> Result<PathBuf, String> {
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => name.split_at(i),
        _ => (name, ""),
    };
    for n in 0..1000 {
        let candidate = if n == 0 { dir.join(name) } else { dir.join(format!("{stem} ({n}){ext}")) };
        // A hard link fails if the name exists, so nothing gets clobbered.
        match std::fs::hard_link(tmp, &candidate) {
            Ok(()) => {
                let _ = std::fs::remove_file(tmp);
                return Ok(candidate);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            // Filesystems without hard links: check, then rename.
            Err(_) => {
                if std::fs::symlink_metadata(&candidate).is_ok() {
                    continue;
                }
                return std::fs::rename(tmp, &candidate)
                    .map(|_| candidate)
                    .map_err(|e| format!("can't create {name} in {}: {e}", dir.display()));
            }
        }
    }
    Err(format!("too many files called {name} in {}", dir.display()))
}

// ---- through ssh, with ZMODEM ---------------------------------------------------

/// The `rz` we start: binary, and rename instead of overwriting.
const RZ: &[u8] = b"rz -b -E\r";
const ZRINIT_WAIT: Duration = Duration::from_secs(10);
/// Unacknowledged bytes allowed in flight.
const WINDOW: u64 = 4 << 20;
/// Ask the receiver to acknowledge this often.
const ACK_EVERY: u64 = 256 << 10;
const SUBPACKET: usize = 1024;
/// Bytes per write to the PTY.
const BATCH: usize = 64 << 10;

async fn send_remote(tx: &mut Tx, rx: &mut Rx, live: &Arc<Live>, cmd: &str, name: &str, size: u64) -> Result<String, String> {
    if size >= 1 << 32 {
        return Err("ZMODEM can't carry files of 4 GiB or more; exit ssh and drop it on the node instead".into());
    }
    let Some(mut io) = live.tap() else { return Err("that terminal session is gone".into()) };
    let mut rd = zmodem::Reader::default();
    if !live.write(RZ.to_vec()) {
        return Err("that terminal session is gone".into());
    }

    // 1. Wait for rz to announce itself; everything before that (the echoed
    //    command, "rz waiting to receive.") is shown as usual.
    let deadline = tokio::time::Instant::now() + ZRINIT_WAIT;
    let zrinit = 'wait: loop {
        while let Some(item) = rd.next() {
            match item {
                Item::Text(t) => live.show(t).await,
                Item::Header(zmodem::ZRINIT, h) => break 'wait h,
                Item::Header(..) => {}
                Item::Cancelled => return Err("rz cancelled".into()),
            }
        }
        tokio::select! {
            out = io.output.recv() => match out {
                Some(bytes) => rd.push(&bytes),
                None => return Err("that terminal session is gone".into()),
            },
            keys = io.keys.recv() => match keys {
                Some(k) if k.contains(&3) => return Err("cancelled".into()),
                Some(_) => {}
                None => return Err("that terminal session is gone".into()),
            },
            _ = tokio::time::sleep_until(deadline) => {
                live.show(rd.rest()).await;
                return Err(format!(
                    "rz didn't start on the other side of `{cmd}`. Is lrzsz installed there, \
                     and is a shell prompt showing?"
                ));
            }
        }
    };

    let enc = zmodem::Encoding::for_receiver(zrinit);
    let result = zmodem_send(tx, rx, live, &mut io, &mut rd, enc, name, size).await;
    if result.is_err() {
        // Make rz give up, then let its farewell and the prompt through.
        live.write(zmodem::ABORT.to_vec());
    }
    let settle = tokio::time::Instant::now() + Duration::from_millis(if result.is_ok() { 200 } else { 800 });
    live.show(b"\r\n".to_vec()).await;
    loop {
        while let Some(item) = rd.next() {
            if let Item::Text(t) = item {
                live.show(t).await;
            }
        }
        tokio::select! {
            out = io.output.recv() => match out {
                Some(bytes) => rd.push(&bytes),
                None => break,
            },
            _ = tokio::time::sleep_until(settle) => break,
        }
    }
    live.show(rd.rest()).await;
    drop(io);
    result.map(|_| format!("{name} via {cmd}"))
}

#[allow(clippy::too_many_arguments)]
async fn zmodem_send(
    tx: &mut Tx,
    rx: &mut Rx,
    live: &Live,
    io: &mut crate::live::Tapped,
    rd: &mut zmodem::Reader,
    enc: zmodem::Encoding,
    name: &str,
    size: u64,
) -> Result<(), String> {
    use zmodem::*;
    let gone = || "that terminal session is gone".to_string();

    // 2. Offer the file.
    let mtime = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let mut offer = Vec::new();
    bin_header(&mut offer, ZFILE, [0, 0, 0, ZCBIN], enc);
    let info = format!("{name}\0{size} {mtime:o} 100644 0 1 {size}\0");
    subpacket(&mut offer, info.as_bytes(), ZCRCW, enc);
    if !live.write(offer.clone()) {
        return Err(gone());
    }
    let mut offers = 1;
    let deadline = tokio::time::Instant::now() + ZRINIT_WAIT;
    loop {
        match next_header(io, rd, deadline).await? {
            Some((ZRPOS, h)) if hdr_pos(h) == 0 => break,
            Some((ZRPOS, _)) => return Err("rz wants to resume an earlier transfer; that isn't supported".into()),
            Some((ZSKIP, _)) => return Err("rz skipped the file".into()),
            // It missed our offer; say it again.
            Some((ZRINIT | ZNAK, _)) if offers < 4 => {
                offers += 1;
                live.write(offer.clone());
            }
            Some((kind, _)) => return Err(format!("rz refused the file (answer {kind})")),
            None => return Err("rz didn't answer the file offer".into()),
        }
    }
    send(tx, &NodeMsg::UploadReady { dest: format!("{name} (rz)"), remote: true })
        .await
        .map_err(|_| "the browser went away".to_string())?;

    // 3. Stream the data. `window` holds bytes from `acked` on, which we may
    //    have to send again if rz asks (ZRPOS).
    let mut window: Vec<u8> = Vec::new();
    let mut acked = 0u64;
    let mut sent = 0u64;
    let mut need_header = true;
    let mut since_ack_request = 0u64;
    let mut eof_sent = false;
    let mut progress = Progress::new();
    let mut last_heard = Instant::now();
    let mut browser_done = size == 0;

    loop {
        while let Ok(bytes) = io.output.try_recv() {
            rd.push(&bytes);
            last_heard = Instant::now();
        }
        let mut finished = false;
        while let Some(item) = rd.next() {
            match item {
                Item::Text(_) => {}
                Item::Header(kind @ (ZACK | ZRPOS), h) if hdr_pos(h) >= acked => {
                    let pos = hdr_pos(h).min(acked + window.len() as u64);
                    window.drain(..(pos - acked) as usize);
                    acked = pos;
                    if kind == ZRPOS {
                        // Garbled on the way: go back.
                        sent = pos;
                        need_header = true;
                        eof_sent = false;
                    }
                }
                Item::Header(ZRINIT, _) if eof_sent => finished = true,
                Item::Header(ZNAK, _) if eof_sent => eof_sent = false,
                Item::Header(ZSKIP | ZFERR | ZABORT | ZCAN | ZFIN, _) => {
                    return Err("rz gave up on the file".into());
                }
                Item::Header(..) => {}
                Item::Cancelled => return Err("rz cancelled the transfer".into()),
            }
        }
        if finished {
            break;
        }
        progress.report(tx, acked, false).await?;

        let have = acked + window.len() as u64;
        if sent < have && sent - acked < WINDOW {
            let mut batch = Vec::with_capacity(BATCH + BATCH / 2);
            if need_header {
                bin_header(&mut batch, ZDATA, pos_hdr(sent), enc);
                need_header = false;
            }
            while sent < have && sent - acked < WINDOW && batch.len() < BATCH {
                let off = (sent - acked) as usize;
                let n = SUBPACKET.min((have - sent) as usize);
                since_ack_request += n as u64;
                let end = if sent + n as u64 == size {
                    ZCRCE
                } else if since_ack_request >= ACK_EVERY {
                    since_ack_request = 0;
                    ZCRCQ
                } else {
                    ZCRCG
                };
                subpacket(&mut batch, &window[off..off + n], end, enc);
                sent += n as u64;
                if end == ZCRCE {
                    break;
                }
            }
            if sent == size && !eof_sent {
                bin_header(&mut batch, ZEOF, pos_hdr(size), enc);
                eof_sent = true;
            }
            if !live.write(batch) {
                return Err(gone());
            }
            continue;
        }
        if sent == size && !eof_sent {
            // Empty file, or ZEOF needs repeating.
            let mut eof = Vec::new();
            bin_header(&mut eof, ZEOF, pos_hdr(size), enc);
            if !live.write(eof) {
                return Err(gone());
            }
            eof_sent = true;
        }

        let want_data = !browser_done && have - acked < WINDOW + (1 << 20);
        tokio::select! {
            out = io.output.recv() => match out {
                Some(bytes) => {
                    rd.push(&bytes);
                    last_heard = Instant::now();
                }
                None => return Err(gone()),
            },
            msg = rx.next(), if want_data => match msg {
                Some(Ok(Message::Binary(data))) => {
                    if have + data.len() as u64 > size {
                        return Err("received more data than announced".into());
                    }
                    window.extend_from_slice(&data);
                    browser_done = have + data.len() as u64 == size;
                }
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return Err("cancelled".into()),
                Some(Ok(_)) => {}
            },
            keys = io.keys.recv() => match keys {
                Some(k) if k.contains(&3) => return Err("cancelled with Ctrl+C".into()),
                Some(_) => {}
                None => return Err(gone()),
            },
            _ = tokio::time::sleep(Duration::from_secs(5)) => {
                let waiting_for_rz = sent > acked || eof_sent;
                if waiting_for_rz && last_heard.elapsed() > Duration::from_secs(30) {
                    return Err("rz stopped answering".into());
                }
                if !waiting_for_rz && !browser_done && last_heard.elapsed() > IDLE {
                    return Err("the browser stopped sending".into());
                }
                if eof_sent && last_heard.elapsed() > Duration::from_secs(10) {
                    eof_sent = false; // say ZEOF again
                }
            }
        }
    }
    progress.report(tx, size, true).await?;

    // 4. Done: ZFIN both ways, then "over and out".
    let fin = hex_header(ZFIN, [0; 4]);
    live.write(fin.clone());
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        match next_header(io, rd, deadline).await {
            Ok(Some((ZFIN, _))) => break,
            Ok(Some((ZRINIT, _))) => {
                live.write(fin.clone());
            }
            Ok(Some(_)) => {}
            // The file is complete either way.
            Ok(None) | Err(_) => return Ok(()),
        }
    }
    live.write(b"OO".to_vec());
    Ok(())
}

/// The next header from rz, skipping other output. `None` on timeout.
async fn next_header(
    io: &mut crate::live::Tapped,
    rd: &mut zmodem::Reader,
    deadline: tokio::time::Instant,
) -> Result<Option<(u8, [u8; 4])>, String> {
    loop {
        while let Some(item) = rd.next() {
            match item {
                Item::Header(kind, h) => return Ok(Some((kind, h))),
                Item::Cancelled => return Err("rz cancelled the transfer".into()),
                Item::Text(_) => {}
            }
        }
        tokio::select! {
            out = io.output.recv() => match out {
                Some(bytes) => rd.push(&bytes),
                None => return Err("that terminal session is gone".into()),
            },
            keys = io.keys.recv() => match keys {
                Some(k) if k.contains(&3) => return Err("cancelled with Ctrl+C".into()),
                Some(_) => {}
                None => return Err("that terminal session is gone".into()),
            },
            _ = tokio::time::sleep_until(deadline) => return Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_cleaned() {
        assert_eq!(clean_name("a.txt").as_deref(), Some("a.txt"));
        assert_eq!(clean_name("../../etc/passwd").as_deref(), Some("passwd"));
        assert_eq!(clean_name("C:\\x\\y.bin").as_deref(), Some("y.bin"));
        assert_eq!(clean_name("a\nb").as_deref(), Some("a_b"));
        assert_eq!(clean_name(".."), None);
        assert_eq!(clean_name("dir/"), None);
    }

    #[test]
    fn publish_never_overwrites() {
        let dir = std::env::temp_dir().join(format!("node-terminal-test-{}", nanos()));
        std::fs::create_dir_all(&dir).unwrap();
        for (i, want) in ["f.tar.gz", "f.tar (1).gz", "f.tar (2).gz"].iter().enumerate() {
            let tmp = dir.join(format!("tmp{i}"));
            std::fs::write(&tmp, [i as u8]).unwrap();
            assert_eq!(publish(&tmp, &dir, "f.tar.gz").unwrap(), dir.join(want));
            assert!(!tmp.exists());
        }
        assert_eq!(std::fs::read(dir.join("f.tar.gz")).unwrap(), [0]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
