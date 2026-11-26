//! Shell history kept by the browser. web-terminal keeps one list of commands
//! for all its tabs and nodes, and sends it with `Open`. A bash session gets
//! it as its history file (so ↑ and Ctrl+R find it) and appends every command
//! it runs to that file; the new lines go back to the frontend, which passes
//! them on to its other tabs. There they land in an inbox directory that bash
//! reads at its next prompt. Neither step reads the whole history again, so a
//! long one costs nothing per command.
//!
//! Only commands bash puts in its history get in: never what's typed at a
//! password prompt, nor a command that starts with a space.

use std::fs::{DirBuilder, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// Lines taken from the frontend at most (the newest), and the longest line.
/// The frontend keeps what fits in its storage, far fewer than this.
pub const MAX_LINES: usize = 1_000_000;
/// And how much of it (in messages) a node takes.
pub const MAX_BYTES: usize = 256 << 20;
pub const MAX_LINE: usize = 4096;

/// A bash session's history file, in a directory of its own that goes away
/// with it.
pub struct ShellHistory {
    dir: PathBuf,
    file: PathBuf,
    /// How much of the file has been looked at.
    seen: u64,
    /// Batches written to the inbox so far (their names).
    batches: u64,
}

impl ShellHistory {
    /// Writes `lines` (oldest first) as the history file, and the startup
    /// file that points bash at it.
    pub fn create(lines: &[String]) -> std::io::Result<ShellHistory> {
        let name = format!("node-terminal-{}-{}", std::process::id(), &crate::random_token()?[..12]);
        let dir = std::env::temp_dir().join(name);
        // Fails if it exists: nobody else gets to prepare it.
        DirBuilder::new().mode(0o700).create(&dir)?;
        DirBuilder::new().mode(0o700).create(dir.join("inbox"))?;
        let mut h = ShellHistory { file: dir.join("history"), dir, seen: 0, batches: 0 };
        let usable: Vec<&str> = lines.iter().map(String::as_str).filter(|l| usable(l)).collect();
        let start = usable.len().saturating_sub(MAX_LINES);
        let mut text = String::new();
        for line in &usable[start..] {
            text.push_str(line);
            text.push('\n');
        }
        write_private(&h.file, &text)?;
        write_private(&h.rcfile(), &bashrc(&h.file, &h.dir.join("inbox")))?;
        h.seen = text.len() as u64;
        Ok(h)
    }

    /// For `bash --rcfile`.
    pub fn rcfile(&self) -> PathBuf {
        self.dir.join("bashrc")
    }

    /// Adds commands run in other tabs, for bash to read at its next prompt:
    /// a file in the inbox, put there whole (written aside, then renamed).
    pub fn append(&mut self, lines: &[String]) -> std::io::Result<()> {
        let mut text = String::new();
        for line in lines.iter().filter(|l| usable(l)) {
            text.push_str(line);
            text.push('\n');
        }
        if text.is_empty() {
            return Ok(());
        }
        self.batches += 1;
        let name = format!("{:012}", self.batches);
        let aside = self.dir.join(&name);
        write_private(&aside, &text)?;
        std::fs::rename(&aside, self.dir.join("inbox").join(&name))
    }

    /// The commands bash has written since the last call.
    pub fn take_new(&mut self) -> Vec<String> {
        let Ok(mut f) = OpenOptions::new().read(true).open(&self.file) else { return Vec::new() };
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        if len < self.seen {
            // Rewritten (bash trims it to HISTFILESIZE on exit): start over at the end.
            self.seen = len;
            return Vec::new();
        }
        let mut buf = Vec::new();
        if f.seek(SeekFrom::Start(self.seen)).is_err() || f.read_to_end(&mut buf).is_err() {
            return Vec::new();
        }
        // Only whole lines; the rest is still being written.
        let Some(end) = buf.iter().rposition(|&b| b == b'\n') else { return Vec::new() };
        self.seen += end as u64 + 1;
        let mut new = Vec::new();
        for line in String::from_utf8_lossy(&buf[..end]).split('\n') {
            // HISTTIMEFORMAT makes bash put "#<seconds>" before each command.
            let stamp = line.len() > 1 && line.starts_with('#') && line[1..].bytes().all(|b| b.is_ascii_digit());
            if !stamp && usable(line) {
                new.push(line.to_string());
            }
        }
        new
    }
}

impl Drop for ShellHistory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn usable(line: &str) -> bool {
    !line.trim().is_empty() && line.len() <= MAX_LINE && !line.contains(['\n', '\r', '\0'])
}

fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?.write_all(text.as_bytes())
}

/// Whether `shell` is bash, the shell this works with.
pub fn is_bash(shell: &str) -> bool {
    Path::new(shell).file_name().is_some_and(|n| n == "bash")
}

/// What bash reads at startup instead of a login shell's files: those same
/// files, then the history settings.
fn bashrc(history: &Path, inbox: &Path) -> String {
    let file = sh_quote(&history.to_string_lossy());
    let inbox = sh_quote(&inbox.to_string_lossy());
    format!(
        r#"# Written by node-terminal for one web-terminal tab; removed when it closes.
# What a login shell reads (bash -l):
if [ -r /etc/profile ]; then . /etc/profile; fi
if [ -r ~/.bash_profile ]; then . ~/.bash_profile
elif [ -r ~/.bash_login ]; then . ~/.bash_login
elif [ -r ~/.profile ]; then . ~/.profile
fi

# The history web-terminal keeps for all its tabs and nodes. After each
# command: write it out (it goes to the browser), then take in what the other
# tabs ran.
HISTFILE={file}
HISTSIZE={MAX_LINES}
HISTFILESIZE={MAX_LINES}
HISTCONTROL=${{HISTCONTROL:-ignoreboth}}
shopt -s histappend
__node_terminal_history() {{
  local s=$? f g=
  history -a
  # (an empty inbox must not be an error, whatever the options)
  shopt -q failglob && g=1 && shopt -u failglob
  for f in {inbox}/*; do
    [ -f "$f" ] && history -r "$f" && rm -f "$f"
  done
  [ -n "$g" ] && shopt -s failglob
  return $s
}}
PROMPT_COMMAND="__node_terminal_history${{PROMPT_COMMAND:+; $PROMPT_COMMAND}}"
"#
    )
}

/// Single-quotes `s` for sh.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn append_raw(h: &ShellHistory, text: &str) {
        OpenOptions::new().append(true).open(&h.file).unwrap().write_all(text.as_bytes()).unwrap();
    }

    #[test]
    fn round_trip() {
        let lines: Vec<String> = ["ls -l", "", "bad\nline", "echo 'hi'"].iter().map(|s| s.to_string()).collect();
        let mut h = ShellHistory::create(&lines).unwrap();
        let dir = h.dir.clone();
        assert_eq!(std::fs::read_to_string(&h.file).unwrap(), "ls -l\necho 'hi'\n");
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(std::fs::metadata(&h.file).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(std::fs::read_to_string(h.rcfile()).unwrap().contains(&format!("HISTFILE='{}'", h.file.display())));
        // What the frontend sent isn't new.
        assert!(h.take_new().is_empty());

        // bash writes a command (with HISTTIMEFORMAT set, after a timestamp),
        // and half of the next one.
        append_raw(&h, "#1732600000\nmake test\ngit sta");
        assert_eq!(h.take_new(), ["make test"]);
        append_raw(&h, "tus\n");
        assert_eq!(h.take_new(), ["git status"]);

        // Lines from other tabs go to the inbox, one whole file per batch, in order.
        h.append(&["cargo build".into(), "bad\0".into()]).unwrap();
        h.append(&["ls -l".into()]).unwrap();
        h.append(&[]).unwrap();
        let inbox = h.dir.join("inbox");
        let mut names: Vec<_> = std::fs::read_dir(&inbox).unwrap().map(|e| e.unwrap().file_name()).collect();
        names.sort();
        assert_eq!(names, ["000000000001", "000000000002"]);
        assert_eq!(std::fs::read_to_string(inbox.join("000000000001")).unwrap(), "cargo build\n");
        assert!(h.take_new().is_empty(), "the inbox isn't the history file");

        // bash trimming the file on exit.
        std::fs::write(&h.file, "x\n").unwrap();
        assert!(h.take_new().is_empty());
        append_raw(&h, "y\n");
        assert_eq!(h.take_new(), ["y"]);

        drop(h);
        assert!(!dir.exists());
    }

    #[test]
    fn keeps_the_newest() {
        let lines: Vec<String> = (0..MAX_LINES + 3).map(|i| format!("{i}")).collect();
        let h = ShellHistory::create(&lines).unwrap();
        let text = std::fs::read_to_string(&h.file).unwrap();
        assert_eq!(text.lines().count(), MAX_LINES);
        assert_eq!(text.lines().next(), Some("3"));
    }

    #[test]
    fn quoting() {
        assert_eq!(sh_quote("/tmp/it's"), r"'/tmp/it'\''s'");
        assert!(is_bash("/bin/bash") && is_bash("bash") && !is_bash("/usr/bin/zsh") && !is_bash("/bin/rbash"));
    }
}
