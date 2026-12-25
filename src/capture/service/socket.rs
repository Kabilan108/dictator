//! The capture socket's server side.
//!
//! Every client has a bounded queue. State goes to all of them without
//! waiting; a client whose queue fills up is disconnected, because skipping
//! messages would leave it showing something that is no longer true.

use std::collections::HashMap;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::OwnedReadHalf;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use super::engine::Msg;
use crate::capture::protocol::{Message, Request, State};
use crate::ipc::unix_socket::{SocketProbe, probe_socket};

pub const MAX_LINE_BYTES: usize = 64 * 1024;
const MAX_CLIENTS: usize = 64;
const QUEUE: usize = 64;
const WRITE_LIMIT: Duration = Duration::from_secs(5);
const DRAIN_LIMIT: Duration = Duration::from_secs(1);

type Line = Arc<str>;
type ClientId = u64;

struct Client {
    queue: mpsc::Sender<Line>,
    evicted: CancellationToken,
}

#[derive(Default)]
struct Clients {
    state: Option<Line>,
    joined: HashMap<ClientId, Client>,
    next: ClientId,
    closed: bool,
}

/// Everyone connected, and the state a newcomer is sent.
#[derive(Default)]
pub(super) struct Hub(Mutex<Clients>);

impl Hub {
    fn clients(&self) -> MutexGuard<'_, Clients> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn publish(&self, state: &State) {
        let Some(line) = encode(&Message::State(Box::new(state.clone()))) else {
            return;
        };
        let mut clients = self.clients();
        clients.state = Some(Arc::clone(&line));
        clients
            .joined
            .retain(|_, client| deliver(client, Arc::clone(&line)));
    }

    fn send(&self, id: ClientId, message: &Message) {
        let Some(line) = encode(message) else {
            return;
        };
        let mut clients = self.clients();
        let kept = clients
            .joined
            .get(&id)
            .is_none_or(|client| deliver(client, line));
        if !kept {
            clients.joined.remove(&id);
        }
    }

    /// Joining and taking the current state is one step, so a newcomer
    /// neither misses a change nor sees two out of order.
    fn join(&self) -> Option<(ClientId, mpsc::Receiver<Line>, CancellationToken)> {
        let mut clients = self.clients();
        if clients.closed || clients.joined.len() >= MAX_CLIENTS {
            return None;
        }
        let (queue, outbox) = mpsc::channel(QUEUE);
        if let Some(state) = &clients.state {
            let _ = queue.try_send(Arc::clone(state));
        }
        let evicted = CancellationToken::new();
        let id = clients.next;
        clients.next += 1;
        clients.joined.insert(
            id,
            Client {
                queue,
                evicted: evicted.clone(),
            },
        );
        Some((id, outbox, evicted))
    }

    /// Ends the client's queue; what is already in it is still written.
    fn leave(&self, id: ClientId) {
        self.clients().joined.remove(&id);
    }

    fn close(&self) {
        let mut clients = self.clients();
        clients.closed = true;
        clients.joined.clear();
    }
}

fn deliver(client: &Client, line: Line) -> bool {
    let delivered = client.queue.try_send(line).is_ok();
    if !delivered {
        debug!("disconnecting a capture client that does not keep up");
        client.evicted.cancel();
    }
    delivered
}

fn encode(message: &Message) -> Option<Line> {
    match serde_json::to_string(message) {
        Ok(mut line) => {
            line.push('\n');
            Some(line.into())
        }
        Err(error) => {
            warn!(%error, "a capture message could not be encoded");
            None
        }
    }
}

/// The bound socket, removed again when dropped.
pub(super) struct Bound {
    path: PathBuf,
    identity: (u64, u64),
    listener: Option<std::os::unix::net::UnixListener>,
}

impl Bound {
    /// The caller holds the service's lock, so a socket that is already here
    /// belongs to a process that is gone, unless something else took the path.
    pub fn new(path: &Path) -> Result<Self> {
        match path.symlink_metadata() {
            Ok(metadata) if !metadata.file_type().is_socket() => {
                bail!("{} exists and is not a socket", path.display());
            }
            Ok(_) => {
                let deadline = Instant::now() + super::HANDOVER_LIMIT;
                while probe_socket(path)? == SocketProbe::Active {
                    if Instant::now() >= deadline {
                        bail!("{} is already in use", path.display());
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                std::fs::remove_file(path)
                    .with_context(|| format!("failed to remove the stale {}", path.display()))?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("failed to check {}", path.display()));
            }
        }
        let listener = std::os::unix::net::UnixListener::bind(path)
            .with_context(|| format!("failed to listen on {}", path.display()))?;
        let metadata = path.symlink_metadata()?;
        let bound = Self {
            path: path.to_path_buf(),
            identity: (metadata.dev(), metadata.ino()),
            listener: Some(listener),
        };
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("failed to restrict {}", path.display()))?;
        Ok(bound)
    }

    /// Call inside a runtime.
    pub fn listen(&mut self) -> Result<UnixListener> {
        let listener = self
            .listener
            .take()
            .context("the capture socket is already served")?;
        listener.set_nonblocking(true)?;
        Ok(UnixListener::from_std(listener)?)
    }
}

impl Drop for Bound {
    fn drop(&mut self) {
        let ours = self
            .path
            .symlink_metadata()
            .is_ok_and(|now| (now.dev(), now.ino()) == self.identity);
        if ours {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Accepts clients until `closing` fires, then lets them read what is queued.
pub(super) async fn serve(
    listener: UnixListener,
    hub: Arc<Hub>,
    engine: Sender<Msg>,
    closing: CancellationToken,
) {
    let mut tasks = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            () = closing.cancelled() => break,
            Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    tasks.spawn(serve_client(stream, Arc::clone(&hub), engine.clone()));
                }
                Err(error) => {
                    warn!(%error, "failed to accept a capture client");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            },
        }
    }
    hub.close();
    let drained = async { while tasks.join_next().await.is_some() {} };
    let _ = tokio::time::timeout(DRAIN_LIMIT, drained).await;
}

async fn serve_client(stream: UnixStream, hub: Arc<Hub>, engine: Sender<Msg>) {
    let Some((id, mut outbox, evicted)) = hub.join() else {
        debug!("too many capture clients");
        return;
    };
    let (reader, mut writer) = stream.into_split();
    let writing = async {
        while let Some(line) = outbox.recv().await {
            let written = tokio::time::timeout(WRITE_LIMIT, writer.write_all(line.as_bytes()));
            if !matches!(written.await, Ok(Ok(()))) {
                break;
            }
        }
    };
    tokio::pin!(writing);
    tokio::select! {
        () = evicted.cancelled() => {}
        () = &mut writing => {}
        () = read_requests(reader, &hub, id, &engine) => {
            hub.leave(id);
            writing.await;
        }
    }
    hub.leave(id);
}

/// Returns when the client hangs up or sends something that cannot be a line.
async fn read_requests(reader: OwnedReadHalf, hub: &Hub, id: ClientId, engine: &Sender<Msg>) {
    let mut reader = BufReader::new(reader);
    let mut line = Vec::new();
    loop {
        line.clear();
        let mut bounded = (&mut reader).take(MAX_LINE_BYTES as u64 + 1);
        match bounded.read_until(b'\n', &mut line).await {
            Ok(0) | Err(_) => return,
            Ok(_) if line.len() > MAX_LINE_BYTES => {
                let error = format!("A command may be at most {MAX_LINE_BYTES} bytes");
                hub.send(id, &refused(None, error));
                return;
            }
            Ok(_) => {}
        }
        if line.trim_ascii().is_empty() {
            continue;
        }
        let reply = match serde_json::from_slice::<Request>(&line) {
            Ok(request) => {
                let result = ask(engine, &request).await;
                Message::Reply {
                    id: request.id,
                    ok: result.is_ok(),
                    error: result.err(),
                }
            }
            Err(error) => refused(id_of(&line), format!("The command is not valid: {error}")),
        };
        hub.send(id, &reply);
    }
}

async fn ask(engine: &Sender<Msg>, request: &Request) -> Result<(), String> {
    let (answer, answered) = oneshot::channel();
    let answer = Box::new(move |result| {
        let _ = answer.send(result);
    });
    let _ = engine.send(Msg::Command(request.command.clone(), answer));
    answered
        .await
        .unwrap_or_else(|_| Err("The capture service is shutting down".to_string()))
}

fn refused(id: Option<String>, error: String) -> Message {
    Message::Reply {
        id,
        ok: false,
        error: Some(error),
    }
}

/// So a client can match the refusal of a command that made no sense.
fn id_of(line: &[u8]) -> Option<String> {
    let value: serde_json::Value = serde_json::from_slice(line).ok()?;
    Some(value.get("id")?.as_str()?.to_string())
}
