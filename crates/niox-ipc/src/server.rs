//! nioxd's end of the control socket.

use std::collections::HashMap;
use std::fs;
use std::io::{self, BufReader, PipeReader, PipeWriter};
use std::net::Shutdown;
use std::os::fd::AsFd as _;
use std::os::unix::fs::{FileTypeExt as _, PermissionsExt as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::socket::{getsockopt, sockopt};
use tracing::{debug, error, warn};

use crate::arbiter::{Arbiter, Waiter};
use crate::audio::AudioChannel;
use crate::capture::Capture;
use crate::protocol::{
    CAPTURE_TIMEOUT_DEFAULT_MS, CAPTURE_TIMEOUT_MAX_MS, ConfigView, Edit, Edited, Message, Refusal,
    Request, Target,
};
use crate::publisher::Publisher;
use crate::{MAX_LINE, Outgoing, fds, line, read_line, write_line};

/// Most connections served at once; more are turned away.
const MAX_CONNECTIONS: usize = 64;
/// Most connections served at once for any one uid but root, so one
/// `niox` group member can't take them all and lock out `nioxctl` or a
/// restarting niox-session. Connections without peer credentials share
/// one allowance.
const MAX_CONNECTIONS_PER_UID: usize = 16;
/// Messages queued for one connection before a subscriber counts as
/// fallen behind.
const QUEUE: usize = 256;
/// How long a write to a client that isn't reading may block.
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// How often the seat's active user is checked while any connection
/// wants the audio channel.
const SEAT_POLL: Duration = Duration::from_millis(500);
/// How often a hotkey capture's result is checked for while its
/// connection is watched for closing.
const CAPTURE_POLL: Duration = Duration::from_millis(50);

/// What nioxd does for control requests. Called on the connection's own
/// thread, never with the [`Publisher`]'s lock held.
pub trait Handler: Send + Sync + 'static {
    /// Moves keyboard/mouse focus. An error is a message for the caller,
    /// e.g. that the client isn't connected.
    fn focus(&self, target: &Target) -> Result<(), String>;

    /// Re-reads the config and applies it. Returns what changed, one line
    /// each, or why the config couldn't be used.
    fn reload(&self) -> Result<Vec<String>, String>;

    /// The config file's editable part, or why it can't be read.
    fn config(&self) -> Result<ConfigView, Refusal>;

    /// Applies `edits` to the config file, if it's still at `revision`,
    /// and reloads it. `uid` is the requester's, if known. Refused, leaving the file untouched, if the file
    /// changed since (`stale`) or the result is invalid (naming the
    /// `field` where there is one).
    fn edit(&self, uid: Option<u32>, revision: &str, edits: &[Edit]) -> Result<Edited, Refusal>;

    /// Starts capturing the next key combination pressed on this
    /// machine's keyboards; the server waits for its result, and drops it
    /// on a timeout or when the connection closes. An error is for the
    /// caller, e.g. that this machine hosts no clients.
    fn capture_hotkey(&self) -> Result<Capture, String>;

    /// Hands nioxd its end of a newly granted audio channel, whose other
    /// end is on its way to the connection that holds it now; or `None`
    /// once no connection holds it. Either way, the end from the call
    /// before (if any) should be closed, which ends that channel for the
    /// connection that had it.
    fn audio_channel(&self, channel: Option<AudioChannel>);

    /// The uid of the user active on the seat, whose connection gets the
    /// audio channel. Checked every half second while any connection
    /// wants it.
    fn active_uid(&self) -> Option<u32> {
        crate::seat::active_uid()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ServerError {
    #[error("another nioxd is already listening on {}", .0.display())]
    InUse(PathBuf),
    #[error("{} exists and isn't a socket", .0.display())]
    NotSocket(PathBuf),
    #[error("binding {}", path.display())]
    Bind {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("setting permissions on {}", path.display())]
    Permissions {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("starting the control socket's thread")]
    Spawn(#[source] io::Error),
}

/// Looks up a group's id by name; `None` if there's no such group.
pub fn lookup_group(name: &str) -> io::Result<Option<u32>> {
    Ok(nix::unistd::Group::from_name(name)
        .map_err(io::Error::from)?
        .map(|g| g.gid.as_raw()))
}

/// The listening control socket. Dropping it stops accepting, closes
/// every connection, and removes the socket file.
pub struct Server {
    shared: Arc<Shared>,
    path: PathBuf,
    /// Dropping it wakes the accept thread.
    wake: Option<PipeWriter>,
    accept: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for Server {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Server")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

struct Shared {
    publisher: Publisher,
    handler: Box<dyn Handler>,
    stopping: AtomicBool,
    conns: Mutex<Conns>,
    audio: Mutex<Arbiter>,
}

#[derive(Default)]
struct Conns {
    next_id: u64,
    /// Open connections and their peers' uids, to shut down on stop.
    open: HashMap<u64, (Option<u32>, UnixStream)>,
    threads: Vec<JoinHandle<()>>,
}

impl Server {
    /// Listens on `path`, then serves status from `publisher` and passes
    /// control requests to `handler`, each connection on its own thread.
    ///
    /// The socket is created with mode `0660` and group `group` (`0600`
    /// when `None`), atomically, so it's never reachable with looser
    /// permissions. A stale socket left by an earlier run is replaced; a
    /// live one is an error. A missing parent directory is created.
    pub fn start(
        path: &Path,
        group: Option<u32>,
        publisher: Publisher,
        handler: impl Handler,
    ) -> Result<Self, ServerError> {
        let listener = bind(path, group)?;
        let (wake_rx, wake) = io::pipe().map_err(ServerError::Spawn)?;
        let shared = Arc::new(Shared {
            publisher,
            handler: Box::new(handler),
            stopping: AtomicBool::new(false),
            conns: Mutex::new(Conns::default()),
            audio: Mutex::new(Arbiter::default()),
        });
        let accept = {
            let shared = Arc::clone(&shared);
            thread::Builder::new()
                .name("control accept".into())
                .spawn(move || accept_loop(&shared, &listener, &wake_rx))
                .map_err(ServerError::Spawn)?
        };
        Ok(Self {
            shared,
            path: path.to_owned(),
            wake: Some(wake),
            accept: Some(accept),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shared.stopping.store(true, Ordering::SeqCst);
        drop(self.wake.take());
        if let Some(accept) = self.accept.take()
            && accept.join().is_err()
        {
            error!("the control socket's accept thread panicked");
        }
        let threads = {
            let mut conns = self.shared.lock_conns();
            for (_, stream) in conns.open.values() {
                let _ = stream.shutdown(Shutdown::Both);
            }
            std::mem::take(&mut conns.threads)
        };
        for t in threads {
            if t.join().is_err() {
                error!("a control connection thread panicked");
            }
        }
        if let Err(e) = fs::remove_file(&self.path)
            && e.kind() != io::ErrorKind::NotFound
        {
            warn!(path = %self.path.display(), "removing the control socket: {e}");
        }
    }
}

impl Shared {
    fn lock_conns(&self) -> MutexGuard<'_, Conns> {
        self.conns.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Changes who waits for the audio channel (if `change` is given),
    /// then gives it to whoever should have it now.
    fn arbitrate_audio(&self, change: impl FnOnce(&mut Arbiter)) {
        let mut audio = self.audio.lock().unwrap_or_else(PoisonError::into_inner);
        change(&mut audio);
        if audio.is_empty() {
            // Nobody to ask about, so skip reading the seat.
            audio.arbitrate(None, &*self.handler);
        } else {
            audio.arbitrate(self.handler.active_uid(), &*self.handler);
        }
    }
}

fn bind(path: &Path, group: Option<u32>) -> Result<UnixListener, ServerError> {
    let bind_err = |source| ServerError::Bind {
        path: path.to_owned(),
        source,
    };
    if let Some(dir) = path.parent()
        && !dir.as_os_str().is_empty()
    {
        fs::create_dir_all(dir).map_err(bind_err)?;
    }
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.file_type().is_socket() => {
            return Err(ServerError::NotSocket(path.to_owned()));
        }
        Ok(_) => {
            if UnixStream::connect(path).is_ok() {
                return Err(ServerError::InUse(path.to_owned()));
            }
            debug!(path = %path.display(), "replacing a stale control socket");
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(bind_err(e)),
    }

    // Bind under a temporary name and rename into place once the
    // permissions are right, so the socket is never reachable with the
    // umask's permissions.
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".{}.tmp", std::process::id()));
    let tmp = PathBuf::from(tmp);
    let _ = fs::remove_file(&tmp);
    let listener = UnixListener::bind(&tmp).map_err(bind_err)?;
    let finish = || -> io::Result<()> {
        let mode = match group {
            Some(gid) => {
                std::os::unix::fs::chown(&tmp, None, Some(gid))?;
                0o660
            }
            None => 0o600,
        };
        fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?;
        fs::rename(&tmp, path)
    };
    if let Err(source) = finish() {
        let _ = fs::remove_file(&tmp);
        return Err(ServerError::Permissions {
            path: path.to_owned(),
            source,
        });
    }
    Ok(listener)
}

fn accept_loop(shared: &Arc<Shared>, listener: &UnixListener, wake: &PipeReader) {
    let mut last_seat_check = Instant::now();
    loop {
        let mut fds = [
            PollFd::new(listener.as_fd(), PollFlags::POLLIN),
            PollFd::new(wake.as_fd(), PollFlags::POLLIN),
        ];
        let timeout = PollTimeout::try_from(SEAT_POLL).unwrap_or(PollTimeout::MAX);
        let ready = match poll(&mut fds, timeout) {
            Ok(n) => n > 0,
            Err(Errno::EINTR) => false,
            Err(e) => {
                error!("control socket: waiting for connections: {e}");
                return;
            }
        };
        if shared.stopping.load(Ordering::SeqCst) {
            return;
        }
        if last_seat_check.elapsed() >= SEAT_POLL {
            // The seat's active user may have changed.
            last_seat_check = Instant::now();
            let waiting = !shared
                .audio
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_empty();
            if waiting {
                shared.arbitrate_audio(|_| {});
            }
        }
        if !ready {
            continue;
        }
        let stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(e) => {
                warn!("control socket: accepting a connection: {e}");
                // Don't spin if the error persists (e.g. out of fds).
                thread::sleep(Duration::from_millis(100));
                continue;
            }
        };
        if let Err(e) = spawn_connection(shared, stream) {
            warn!("control socket: {e}");
        }
    }
}

/// Why a connection from `uid` is turned away, given the uids of the
/// connections already open; `None` if it may be served.
fn refusal(
    uid: Option<u32>,
    open: impl ExactSizeIterator<Item = Option<u32>>,
) -> Option<&'static str> {
    if open.len() >= MAX_CONNECTIONS {
        return Some("too many connections");
    }
    if uid != Some(0) && open.filter(|&u| u == uid).count() >= MAX_CONNECTIONS_PER_UID {
        return Some("too many connections from this user");
    }
    None
}

fn spawn_connection(shared: &Arc<Shared>, mut stream: UnixStream) -> io::Result<()> {
    let cred = match getsockopt(&stream, sockopt::PeerCredentials) {
        Ok(cred) => Some(cred),
        Err(e) => {
            debug!("control connection without peer credentials: {e}");
            None
        }
    };
    let uid = cred.map(|c| c.uid());
    let mut conns = shared.lock_conns();
    conns.threads.retain(|t| !t.is_finished());
    if let Some(why) = refusal(uid, conns.open.values().map(|&(uid, _)| uid)) {
        drop(conns);
        let _ = write_line(&mut stream, &Message::error(why));
        return Err(io::Error::other(format!(
            "{why}; turned one away (uid {uid:?})"
        )));
    }
    let id = conns.next_id;
    conns.next_id += 1;
    if let Some(cred) = cred {
        debug!(
            conn = id,
            uid = cred.uid(),
            pid = cred.pid(),
            "control connection"
        );
    }
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    conns.open.insert(id, (uid, stream.try_clone()?));
    let thread = {
        let shared = Arc::clone(shared);
        thread::Builder::new()
            .name(format!("control conn {id}"))
            .spawn(move || {
                serve(&shared, id, uid, stream);
                shared.lock_conns().open.remove(&id);
                debug!(conn = id, "control connection closed");
            })
    };
    match thread {
        Ok(t) => {
            conns.threads.push(t);
            Ok(())
        }
        Err(e) => {
            conns.open.remove(&id);
            Err(e)
        }
    }
}

/// Serves one connection: requests are read here, and everything sent
/// (replies and events alike) goes through one queue to a writer thread,
/// so lines never interleave.
fn serve(shared: &Shared, id: u64, uid: Option<u32>, stream: UnixStream) {
    let (tx, rx) = sync_channel::<Outgoing>(QUEUE);
    let writer = match stream.try_clone().and_then(|out| {
        thread::Builder::new()
            .name(format!("control write {id}"))
            .spawn(move || write_loop(out, &rx))
    }) {
        Ok(w) => w,
        Err(e) => {
            warn!(conn = id, "control connection: {e}");
            return;
        }
    };

    let mut reader = BufReader::new(&stream);
    let mut line = Vec::new();
    loop {
        match read_line(&mut reader, &mut line) {
            Ok(true) => {}
            Ok(false) => break,
            Err(e) => {
                debug!(conn = id, "control connection: {e}");
                if e.kind() == io::ErrorKind::InvalidData {
                    let _ = tx
                        .send(Message::error(format!("line longer than {MAX_LINE} bytes")).into());
                }
                break;
            }
        }
        if line.trim_ascii().is_empty() {
            continue;
        }
        let reply = match serde_json::from_slice::<Request>(&line) {
            Err(e) => Message::error(format!("invalid request: {e}")),
            Ok(Request::Status) => Message::Status(shared.publisher.status()),
            Ok(Request::Focus { target }) => match shared.handler.focus(&target) {
                Ok(()) => Message::Ok,
                Err(message) => Message::error(message),
            },
            Ok(Request::Reload) => match shared.handler.reload() {
                Ok(changes) => Message::Reloaded { changes },
                Err(message) => Message::error(message),
            },
            Ok(Request::Config) => match shared.handler.config() {
                Ok(config) => Message::Config(config),
                Err(refusal) => refusal.into(),
            },
            Ok(Request::Edit { revision, edits }) => {
                match shared.handler.edit(uid, &revision, &edits) {
                    Ok(edited) => edited.into(),
                    Err(refusal) => refusal.into(),
                }
            }
            Ok(Request::CaptureHotkey { timeout_ms }) => {
                let timeout = timeout_ms
                    .unwrap_or(CAPTURE_TIMEOUT_DEFAULT_MS)
                    .min(CAPTURE_TIMEOUT_MAX_MS);
                match shared.handler.capture_hotkey() {
                    Ok(capture) => {
                        match wait_for_capture(&stream, &capture, Duration::from_millis(timeout)) {
                            Some(reply) => reply,
                            // The connection closed (or the server is
                            // stopping): dropping the capture cancels it.
                            None => break,
                        }
                    }
                    Err(message) => Message::error(message),
                }
            }
            Ok(Request::Subscribe) => {
                let Ok(out) = stream.try_clone() else { break };
                // The status snapshot is queued as the reply.
                if shared.publisher.subscribe(id, tx.clone(), out) {
                    continue;
                }
                break;
            }
            Ok(Request::Audio) => {
                let Ok(out) = stream.try_clone() else { break };
                // The reply goes first, then any grant.
                if tx.send(Message::Ok.into()).is_err() {
                    break;
                }
                let waiter = Waiter {
                    id,
                    uid,
                    tx: tx.clone(),
                    stream: out,
                };
                shared.arbitrate_audio(|a| a.add(waiter));
                continue;
            }
        };
        if tx.send(reply.into()).is_err() {
            break;
        }
    }
    shared.publisher.unsubscribe(id);
    shared.arbitrate_audio(|a| a.remove(id));
    drop(tx);
    // The writer finishes what's queued (e.g. a final error) and stops.
    // If the client stopped reading, a write times out (WRITE_TIMEOUT)
    // and ends it; a client that closed its end fails the write at once.
    let _ = stream.shutdown(Shutdown::Read);
    if writer.join().is_err() {
        error!(conn = id, "control writer thread panicked");
    }
}

/// Waits up to `timeout` for `capture`'s keys. `None` if the connection
/// closes first, which is checked for while waiting, since the capture
/// must end with it.
fn wait_for_capture(stream: &UnixStream, capture: &Capture, timeout: Duration) -> Option<Message> {
    let deadline = Instant::now() + timeout;
    loop {
        match capture.keys().try_recv() {
            Ok(keys) => return Some(Message::Hotkey { keys }),
            Err(TryRecvError::Disconnected) => {
                return Some(Message::error(
                    "the capture was interrupted (keyboard sharing restarted or stopped)",
                ));
            }
            Err(TryRecvError::Empty) => {}
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Some(Message::error(format!(
                "no keys pressed within {}s",
                timeout.as_secs_f32()
            )));
        }
        let mut fds = [PollFd::new(
            stream.as_fd(),
            PollFlags::from_bits_retain(nix::libc::POLLRDHUP),
        )];
        let wait = PollTimeout::try_from(left.min(CAPTURE_POLL)).unwrap_or(PollTimeout::MAX);
        match poll(&mut fds, wait) {
            Ok(0) | Err(Errno::EINTR) => {}
            // POLLRDHUP, POLLHUP, or POLLERR: the other end is gone, or
            // the server shut the connection down.
            Ok(_) => return None,
            Err(e) => {
                warn!("control connection: waiting on a hotkey capture: {e}");
                return None;
            }
        }
    }
}

fn write_loop(mut out: UnixStream, rx: &Receiver<Outgoing>) {
    for Outgoing { message, fd } in rx {
        let written = match fd {
            None => write_line(&mut out, &message),
            Some(fd) => line(&message).and_then(|l| fds::write_with_fd(&out, &l, fd.as_fd())),
        };
        if written.is_err() {
            // Wake the reader too.
            let _ = out.shutdown(Shutdown::Both);
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(uids: &[(Option<u32>, usize)]) -> Vec<Option<u32>> {
        uids.iter()
            .flat_map(|&(uid, n)| std::iter::repeat_n(uid, n))
            .collect()
    }

    #[test]
    fn one_uid_gets_at_most_its_share() {
        let full = open(&[(Some(1000), MAX_CONNECTIONS_PER_UID)]);
        assert_eq!(
            refusal(Some(1000), full.iter().copied()),
            Some("too many connections from this user")
        );
        // Another user, and root, still get in.
        assert_eq!(refusal(Some(1001), full.iter().copied()), None);
        assert_eq!(refusal(Some(0), full.iter().copied()), None);
        let almost = open(&[(Some(1000), MAX_CONNECTIONS_PER_UID - 1)]);
        assert_eq!(refusal(Some(1000), almost.iter().copied()), None);
    }

    #[test]
    fn connections_without_credentials_share_one_allowance() {
        let full = open(&[(None, MAX_CONNECTIONS_PER_UID)]);
        assert!(refusal(None, full.iter().copied()).is_some());
        assert_eq!(refusal(Some(1000), full.iter().copied()), None);
    }

    #[test]
    fn root_is_held_only_to_the_overall_limit() {
        let many = open(&[(Some(0), MAX_CONNECTIONS - 1)]);
        assert_eq!(refusal(Some(0), many.iter().copied()), None);
        let full = open(&[(Some(0), MAX_CONNECTIONS)]);
        assert_eq!(
            refusal(Some(0), full.iter().copied()),
            Some("too many connections")
        );
        let mixed = open(&[
            (Some(1000), 16),
            (Some(1001), 16),
            (Some(1002), 16),
            (Some(1003), 16),
        ]);
        assert_eq!(
            refusal(Some(1004), mixed.iter().copied()),
            Some("too many connections")
        );
    }
}
