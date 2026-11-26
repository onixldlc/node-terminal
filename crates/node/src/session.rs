//! One PTY + login shell, bridged to async code with a few small threads.
//!
//! portable-pty only offers blocking I/O, so each session runs:
//! * a reader thread  (PTY -> bounded tokio channel, gives back-pressure),
//! * a writer thread  (std channel -> PTY),
//! * a waiter thread  (reaps the child, reports its exit status).

use std::io::{Read, Write};

use portable_pty::{native_pty_system, ChildKiller, CommandBuilder, ExitStatus, MasterPty, PtySize};
use tokio::sync::{mpsc, oneshot};

pub struct Session {
    master: Box<dyn MasterPty + Send>,
    input: Option<std::sync::mpsc::Sender<Vec<u8>>>,
    killer: Box<dyn ChildKiller + Send + Sync>,
    /// PTY output. Closed when every holder of the slave side has exited.
    pub output: mpsc::Receiver<Vec<u8>>,
    /// Resolves once the shell process has exited and been reaped.
    pub exited: oneshot::Receiver<ExitStatus>,
    pub shell: String,
    pub pid: Option<u32>,
    /// Set once the shell has exited or been hung up; after that its pid
    /// may be reused, so we must not signal it again.
    done: bool,
}

/// What runs in the PTY.
pub enum Program<'a> {
    /// The given shell, or the user's login shell.
    Shell(Option<&'a str>),
    /// bash with this startup file instead of a login shell's (history.rs).
    BashRc(&'a str, &'a std::path::Path),
    /// `ssh` with these arguments, executed directly (no shell parses them).
    Ssh(&'a [String]),
}

fn pty_size(cols: u16, rows: u16) -> PtySize {
    PtySize {
        rows: rows.clamp(1, 1000),
        cols: cols.clamp(1, 1000),
        pixel_width: 0,
        pixel_height: 0,
    }
}

/// The user's login shell ($SHELL, or the passwd entry).
pub fn default_shell() -> String {
    CommandBuilder::new_default_prog().get_shell()
}

impl Session {
    /// Spawn `program` on a new PTY.
    pub fn spawn(program: Program<'_>, cols: u16, rows: u16) -> Result<Session, String> {
        let pair = native_pty_system()
            .openpty(pty_size(cols, rows))
            .map_err(|e| format!("openpty failed: {e:#}"))?;

        let (mut cmd, shell_name) = match program {
            Program::Shell(Some(path)) => (CommandBuilder::new(path), path.to_string()),
            // Runs $SHELL (or the passwd entry) as a login shell in $HOME,
            // which is what you get from a fresh SSH login too.
            Program::Shell(None) => {
                let cmd = CommandBuilder::new_default_prog();
                let name = cmd.get_shell();
                (cmd, name)
            }
            Program::BashRc(bash, rcfile) => {
                let mut cmd = CommandBuilder::new(bash);
                cmd.arg("--rcfile");
                cmd.arg(rcfile);
                cmd.arg("-i");
                (cmd, bash.to_string())
            }
            Program::Ssh(args) => {
                let mut cmd = CommandBuilder::new("ssh");
                cmd.args(args);
                (cmd, format!("ssh {}", args.join(" ")))
            }
        };
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        cmd.env("TERM_PROGRAM", "web-terminal");
        cmd.env("TERM_PROGRAM_VERSION", crate::version());
        if let Some(home) = std::env::var_os("HOME") {
            cmd.cwd(home);
        }

        let mut child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| format!("failed to start {shell_name}: {e:#}"))?;
        // Only the child should hold the slave side, so the reader sees EOF
        // when the shell and everything it started have gone away.
        drop(pair.slave);

        let killer = child.clone_killer();
        let pid = child.process_id();
        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| format!("pty reader: {e:#}"))?;
        let mut writer = pair
            .master
            .take_writer()
            .map_err(|e| format!("pty writer: {e:#}"))?;

        let (out_tx, output) = mpsc::channel::<Vec<u8>>(64);
        std::thread::Builder::new()
            .name("pty-read".into())
            .spawn(move || {
                let mut buf = vec![0u8; 32 * 1024];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            if out_tx.blocking_send(buf[..n].to_vec()).is_err() {
                                break;
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        // EIO: the slave side is closed.
                        Err(_) => break,
                    }
                }
            })
            .map_err(|e| e.to_string())?;

        let (in_tx, in_rx) = std::sync::mpsc::channel::<Vec<u8>>();
        std::thread::Builder::new()
            .name("pty-write".into())
            .spawn(move || {
                for data in in_rx {
                    if writer.write_all(&data).and_then(|_| writer.flush()).is_err() {
                        break;
                    }
                }
            })
            .map_err(|e| e.to_string())?;

        let (exit_tx, exited) = oneshot::channel();
        std::thread::Builder::new()
            .name("pty-wait".into())
            .spawn(move || {
                let status = child
                    .wait()
                    .unwrap_or_else(|_| ExitStatus::with_exit_code(1));
                let _ = exit_tx.send(status);
            })
            .map_err(|e| e.to_string())?;

        Ok(Session {
            master: pair.master,
            input: Some(in_tx),
            killer,
            output,
            exited,
            shell: shell_name,
            pid,
            done: false,
        })
    }

    /// Another handle for writing to the PTY (uploads use it).
    pub fn input_sender(&self) -> Option<std::sync::mpsc::Sender<Vec<u8>>> {
        self.input.clone()
    }

    pub fn write(&self, data: Vec<u8>) {
        if let Some(input) = &self.input {
            let _ = input.send(data);
        }
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        let _ = self.master.resize(pty_size(cols, rows));
    }

    /// Hang up the session like a closed terminal window would: SIGHUP the
    /// foreground job and the shell (which forwards it to its other jobs).
    pub fn hangup(&mut self) {
        if std::mem::replace(&mut self.done, true) {
            return;
        }
        self.input = None;
        // `exited` is only consumed together with `finished()`, so it is safe
        // to peek here. If the shell is already reaped, leave its pid alone.
        if self.exited.try_recv().is_ok() {
            return;
        }
        #[cfg(unix)]
        if let Some(pgid) = self.master.process_group_leader() {
            if pgid > 0 {
                // SAFETY: plain syscall; a negative pid targets the process group.
                unsafe {
                    libc::kill(-pgid, libc::SIGHUP);
                }
            }
        }
        let _ = self.killer.kill();
    }

    /// The shell exited on its own: stop the writer without signalling.
    pub fn finished(&mut self) {
        self.done = true;
        self.input = None;
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.hangup();
    }
}
