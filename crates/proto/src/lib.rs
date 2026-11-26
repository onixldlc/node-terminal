//! Wire protocol shared by the browser frontend and the node.
//!
//! One WebSocket = one terminal session (or one status probe).
//!
//! * Text frames carry JSON control messages ([`ClientMsg`] / [`NodeMsg`]).
//! * Binary frames carry raw terminal bytes: keystrokes from the frontend,
//!   PTY output from the node.
//!
//! Handshake:
//!
//! ```text
//! frontend                         node
//!    | --- Auth {token} ------------> |
//!    | <-------------------- Hello -- |   (probe connections stop here)
//!    | --- Open {cols, rows} -------> |
//!    | <-------------------- Ready -- |   PTY + login shell spawned
//!    | <== binary output / input ===> |
//!    | --- Resize {cols, rows} -----> |
//!    | <--------------- Exit {code} -- |   shell exited
//! ```
//!
//! Shell history: the frontend keeps one list of commands for all its tabs
//! and nodes. It sends it in pieces, as `History` messages right before
//! `Open` and the last piece in `Open` (a node takes messages of up to 1 MiB);
//! a bash session uses it as its history. The commands it runs come back as
//! `History` from the node, and the frontend passes those to its other tabs
//! as `History` to their nodes.
//!
//! File uploads use a connection of their own, so a big file never holds up
//! the terminal:
//!
//! ```text
//!    | --- Auth {token} ------------> |
//!    | <-------------------- Hello -- |
//!    | --- Upload {session, ..} ----> |   `session` from that tab's Ready
//!    | <------------- UploadReady --- |   destination picked
//!    | === binary file data =======>  |   exactly `size` bytes
//!    | <---------- UploadProgress --- |   (repeatedly)
//!    | <-------------- UploadDone --- |   or Error
//! ```

use serde::{Deserialize, Serialize};

/// Bumped whenever the message format changes incompatibly.
pub const PROTOCOL_VERSION: u32 = 1;

/// Default TCP port a node listens on.
pub const DEFAULT_PORT: u16 = 7022;

/// Path of the WebSocket endpoint on a node.
pub const WS_PATH: &str = "/ws";

/// Largest message a node accepts.
pub const MAX_MESSAGE: usize = 1 << 20;

/// Messages sent by the frontend to a node.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMsg {
    /// Must be the first message on every connection.
    Auth { token: String },
    /// Spawn a PTY of the given size running a login shell, or, if `ssh`
    /// is set, `ssh` with exactly those arguments (no shell involved).
    Open {
        cols: u16,
        rows: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ssh: Option<Vec<String>>,
        /// The frontend's shell history, oldest first: the last piece, after
        /// those in the `History` messages just before. A bash session uses
        /// it as its history and reports the commands it runs
        /// ([`NodeMsg::History`]); other programs ignore it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        history: Option<Vec<String>>,
    },
    /// The terminal viewport changed size.
    Resize { cols: u16, rows: u16 },
    /// Instead of `Open`: upload a file into the place the given session is
    /// working in (its current directory, or the remote side of an `ssh`
    /// running in it).
    Upload { session: u64, name: String, size: u64 },
    /// On the terminal connection: stop the upload running into this
    /// session. (Closing the upload's own socket works too, but it only
    /// takes effect once the data already queued in it has drained.)
    CancelUpload,
    /// Before `Open`: a piece of the shell history (see `Open`). After it:
    /// commands run in the frontend's other tabs, for this session's history.
    History { lines: Vec<String> },
}

/// Messages sent by a node to the frontend.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum NodeMsg {
    /// Sent after a successful [`ClientMsg::Auth`].
    Hello {
        /// Display name of the node (`--name`, defaults to the hostname).
        node: String,
        hostname: String,
        /// Unix user that sessions run as.
        user: String,
        version: String,
        protocol: u32,
        /// Frontend connections currently attached (including this one).
        clients: usize,
        /// Terminal sessions currently running on the node.
        sessions: usize,
    },
    /// The PTY is up; binary frames follow.
    Ready { session: u64, shell: String },
    /// The shell exited. The node closes the socket right after this.
    Exit { code: u32, signal: Option<String> },
    /// Something went wrong (bad token, spawn failure, ...).
    Error { message: String },
    /// The upload has somewhere to go; send the file data now. `dest` is for
    /// display: a directory on the node, or the `ssh` command it goes through.
    UploadReady { dest: String, remote: bool },
    /// Bytes stored so far (for remote uploads: confirmed by the receiver).
    UploadProgress { bytes: u64 },
    /// All bytes arrived. `dest` is the file's final name (for local uploads
    /// the full path; it may differ from the requested name if that existed).
    UploadDone { dest: String },
    /// Commands the shell added to its history since the last `History`.
    History { lines: Vec<String> },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_shape_is_stable() {
        let m = ClientMsg::Open { cols: 80, rows: 24, ssh: None, history: None };
        assert_eq!(
            serde_json::to_string(&m).unwrap(),
            r#"{"type":"open","cols":80,"rows":24}"#
        );
        let n: NodeMsg =
            serde_json::from_str(r#"{"type":"exit","code":0,"signal":null}"#).unwrap();
        assert_eq!(n, NodeMsg::Exit { code: 0, signal: None });
        let o: ClientMsg =
            serde_json::from_str(r#"{"type":"open","cols":1,"rows":2,"ssh":["-p","2","h"]}"#).unwrap();
        assert_eq!(
            o,
            ClientMsg::Open { cols: 1, rows: 2, ssh: Some(vec!["-p".into(), "2".into(), "h".into()]), history: None }
        );
        let o: ClientMsg = serde_json::from_str(r#"{"type":"open","cols":1,"rows":2,"history":["ls"]}"#).unwrap();
        assert_eq!(o, ClientMsg::Open { cols: 1, rows: 2, ssh: None, history: Some(vec!["ls".into()]) });
        let h = NodeMsg::History { lines: vec!["make".into()] };
        assert_eq!(serde_json::to_string(&h).unwrap(), r#"{"type":"history","lines":["make"]}"#);
        let u = ClientMsg::Upload { session: 3, name: "a b.txt".into(), size: 5 };
        assert_eq!(
            serde_json::to_string(&u).unwrap(),
            r#"{"type":"upload","session":3,"name":"a b.txt","size":5}"#
        );
    }
}
