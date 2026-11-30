//! The window's link to nioxd: threads that talk to the control socket
//! so the UI thread never blocks on it.
//!
//! - One follows nioxd's status (a subscription), reconnecting with
//!   backoff while nioxd is away, and sends the status after every event.
//! - One reads the config: whenever the status says something structural
//!   changed (a reload), after each edit, and every [`CONFIG_POLL`]
//!   anyway, since a hand edit changes the file without a reload. It only
//!   sends what's new.
//! - Each [`Command`] runs on a thread of its own, over a connection of
//!   its own: a hotkey capture can wait for seconds, and edits shouldn't
//!   queue behind it.
//!
//! Every [`Update`] is followed by a call to the `notify` callback (the
//! UI's `request_repaint`), so the window repaints as things happen.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::Duration;

use niox_ipc::{Client, ClientError, ConfigView, Edit, Edited, Event, Refusal, Status};
use tracing::warn;

/// The first wait before reconnecting to nioxd; doubles up to
/// [`RETRY_MAX`].
const RETRY_MIN: Duration = Duration::from_millis(250);
const RETRY_MAX: Duration = Duration::from_secs(5);
/// How often the config is reread with nothing else prompting it, so a
/// hand edit shows without a reload.
const CONFIG_POLL: Duration = Duration::from_secs(2);

/// Which part of the window an edit came from, so its outcome is shown
/// there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Form {
    Port,
    Hotkey,
    AudioEnabled,
    AudioMode,
    Latency,
    /// The peer form (adding one or changing one).
    Peer,
    /// Toggling a peer's skip flag in the peer table.
    SkipPeer(String),
    /// Removing the named peer.
    RemovePeer(String),
}

/// Something for the link to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Edit the config: `edits` made against `revision`.
    Edit {
        form: Form,
        revision: String,
        edits: Vec<Edit>,
    },
    /// Capture the next key combination pressed on nioxd's keyboards.
    CaptureHotkey,
}

/// What the link learned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Update {
    /// nioxd's current status, or why it can't be reached.
    Status(Result<Status, String>),
    /// The config file's editable part, or why it can't be read.
    Config(Result<ConfigView, String>),
    /// How an edit went. `revision` is the one it was made against.
    Edited {
        form: Form,
        revision: String,
        result: Result<Edited, Refusal>,
    },
    /// A captured hotkey's evdev codes, or why there isn't one.
    Hotkey(Result<Vec<u16>, String>),
}

/// Sends updates to the UI and wakes it.
#[derive(Clone)]
struct Out {
    tx: Sender<Update>,
    notify: Arc<dyn Fn() + Send + Sync>,
}

impl Out {
    /// False once the UI is gone.
    fn send(&self, update: Update) -> bool {
        let sent = self.tx.send(update).is_ok();
        (self.notify)();
        sent
    }
}

/// Starts the link's threads. Returns where to send commands and where
/// updates arrive.
pub fn start(
    socket: PathBuf,
    notify: impl Fn() + Send + Sync + 'static,
) -> (Sender<Command>, Receiver<Update>) {
    let (updates, received) = mpsc::channel();
    let (commands, to_run) = mpsc::channel();
    let (refresh, refreshes) = mpsc::channel();
    let out = Out {
        tx: updates,
        notify: Arc::new(notify),
    };
    let socket = Arc::new(socket);
    spawn("status", {
        let (socket, out, refresh) = (Arc::clone(&socket), out.clone(), refresh.clone());
        move || follow(&socket, &out, &refresh)
    });
    spawn("config", {
        let (socket, out) = (Arc::clone(&socket), out.clone());
        move || read_configs(&socket, &out, &refreshes)
    });
    spawn("commands", move || {
        for command in to_run {
            let (socket, out, refresh) = (Arc::clone(&socket), out.clone(), refresh.clone());
            spawn("command", move || run(&socket, command, &out, &refresh));
        }
    });
    (commands, received)
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) {
    if let Err(e) = thread::Builder::new().name(name.into()).spawn(f) {
        warn!("starting the {name} thread: {e}");
    }
}

/// Follows nioxd's status until the UI is gone.
fn follow(socket: &Path, out: &Out, refresh: &Sender<()>) {
    let mut retry = RETRY_MIN;
    let mut last_error = None;
    loop {
        let why = match Client::connect(socket).and_then(Client::subscribe) {
            Ok((mut status, mut events)) => {
                retry = RETRY_MIN;
                last_error = None;
                if !out.send(Update::Status(Ok(status.clone()))) {
                    return;
                }
                let _ = refresh.send(());
                loop {
                    match events.next_event() {
                        Ok(Some(event)) => {
                            if apply(&mut status, event) {
                                let _ = refresh.send(());
                            }
                            if !out.send(Update::Status(Ok(status.clone()))) {
                                return;
                            }
                        }
                        Ok(None) => break "nioxd closed the connection".to_owned(),
                        Err(e) => break describe(e),
                    }
                }
            }
            Err(e) => describe(e),
        };
        if last_error.as_ref() != Some(&why) {
            if !out.send(Update::Status(Err(why.clone()))) {
                return;
            }
            last_error = Some(why);
        }
        thread::sleep(retry);
        retry = (retry * 2).min(RETRY_MAX);
    }
}

/// Applies `event` to `status`. True if the config may have changed
/// (a full status replacement, or a peer's `skip` flag changing).
fn apply(status: &mut Status, event: Event) -> bool {
    match event {
        Event::Focus { focus } => status.focus = Some(focus),
        Event::Peer(peer) => {
            if let Some(p) = status.peers.iter_mut().find(|p| p.name == peer.name) {
                let config_changed = p.skip != peer.skip;
                *p = peer;
                return config_changed;
            }
        }
        Event::Status(new) => {
            *status = new;
            return true;
        }
        Event::Audio { .. } => {}
    }
    false
}

/// Rereads the config when asked to and every [`CONFIG_POLL`], sending
/// it whenever it differs from the last sent.
fn read_configs(socket: &Path, out: &Out, refreshes: &Receiver<()>) {
    let mut last = None;
    loop {
        let result = Client::connect(socket)
            .and_then(|mut c| c.config())
            .map_err(describe);
        if last.as_ref() != Some(&result) {
            if !out.send(Update::Config(result.clone())) {
                return;
            }
            last = Some(result);
        }
        match refreshes.recv_timeout(CONFIG_POLL) {
            Ok(()) | Err(RecvTimeoutError::Timeout) => while refreshes.try_recv().is_ok() {},
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

fn run(socket: &Path, command: Command, out: &Out, refresh: &Sender<()>) {
    match command {
        Command::Edit {
            form,
            revision,
            edits,
        } => {
            let result = Client::connect(socket)
                .and_then(|mut c| c.edit(&revision, edits))
                .map_err(refusal);
            out.send(Update::Edited {
                form,
                revision,
                result,
            });
            let _ = refresh.send(());
        }
        Command::CaptureHotkey => {
            let result = Client::connect(socket)
                .and_then(|mut c| c.capture_hotkey(None))
                .map_err(describe);
            out.send(Update::Hotkey(result));
        }
    }
}

/// `e` as one line, each layer once.
fn describe(e: ClientError) -> String {
    match e {
        ClientError::Refused { message, .. } => message,
        e => format!("{:#}", anyhow::Error::from(e)),
    }
}

fn refusal(e: ClientError) -> Refusal {
    match e {
        ClientError::Refused {
            message,
            field,
            stale,
        } => Refusal {
            message,
            field,
            stale,
        },
        e => Refusal::from(describe(e)),
    }
}
