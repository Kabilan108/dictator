use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use super::event::*;
use crate::ipc::protocol::default_socket_directory;
use crate::ipc::unix_socket::{SocketProbe, ensure_private_socket_parent, probe_socket};

pub const RELIABLE_QUEUE_SIZE: usize = 16;
pub const MAX_CLIENTS: usize = 4;
const WRITE_TIMEOUT: Duration = Duration::from_millis(500);
const SNAPSHOT_RETRY_LIMIT: usize = 3;
const SOCKET_FILE_PERM: u32 = 0o600;

pub type SnapshotFn = Arc<dyn Fn() -> StateEvent + Send + Sync>;

/// Where OSD events are published.
#[derive(Clone)]
pub enum Sink {
    Noop,
    Socket(Arc<SocketSink>),
}

impl Sink {
    pub fn publish(&self, event: impl Into<Event>) {
        if let Sink::Socket(sink) = self {
            sink.publish(event.into());
        }
    }

    pub async fn close(&self) -> Result<()> {
        match self {
            Sink::Noop => Ok(()),
            Sink::Socket(sink) => sink.close().await,
        }
    }
}

pub fn default_socket_path() -> PathBuf {
    default_socket_directory().join("osd.sock")
}

struct Client {
    reliable: mpsc::Sender<Event>,
    /// Previews and meter samples are coalesced: a slow client gets the
    /// newest one and is never dropped for them.
    latest_preview: Mutex<Option<PreviewEvent>>,
    latest_meter: Mutex<Option<MeterEvent>>,
    wake: Arc<Notify>,
    done: CancellationToken,
}

impl Client {
    fn publish_reliable(&self, event: Event) -> bool {
        if self.done.is_cancelled() {
            return false;
        }
        match self.reliable.try_send(event) {
            Ok(()) => {
                self.wake.notify_one();
                true
            }
            Err(_) => false,
        }
    }

    fn publish_preview(&self, event: PreviewEvent) {
        *self.latest_preview.lock().unwrap() = Some(event);
        self.wake.notify_one();
    }

    fn clear_preview(&self) {
        *self.latest_preview.lock().unwrap() = None;
    }

    fn take_preview(&self) -> Option<PreviewEvent> {
        self.latest_preview.lock().unwrap().take()
    }

    fn publish_meter(&self, event: MeterEvent) {
        *self.latest_meter.lock().unwrap() = Some(event);
        self.wake.notify_one();
    }

    fn clear_meter(&self) {
        *self.latest_meter.lock().unwrap() = None;
    }

    fn take_meter(&self) -> Option<MeterEvent> {
        self.latest_meter.lock().unwrap().take()
    }

    fn close(&self) {
        self.done.cancel();
    }
}

struct SinkState {
    clients: Vec<Arc<Client>>,
    state_generation: u64,
    latest_state: Option<StateEvent>,
    /// The current recording's newest preview, for clients that connect
    /// while it records or transcribes.
    latest_preview: Option<PreviewEvent>,
}

impl SinkState {
    /// Whether `next` ends the current preview: any state but recording and
    /// transcribing, and a recording that is starting rather than going on.
    fn preview_ends(&self, next: &StateEvent) -> bool {
        let current = self.latest_state.as_ref().map(|state| state.value);
        match next.value {
            StateValue::Transcribing => false,
            StateValue::Recording => current != Some(StateValue::Recording),
            StateValue::Idle | StateValue::Typing | StateValue::Error => true,
        }
    }

    /// Whether a preview may be shown in the current state.
    fn previewing(&self) -> bool {
        self.latest_state.as_ref().is_none_or(|state| {
            matches!(
                state.value,
                StateValue::Recording | StateValue::Transcribing
            )
        })
    }
}

#[derive(Clone, Copy)]
struct SocketIdentity {
    device: u64,
    inode: u64,
}

pub struct SocketSink {
    socket_path: PathBuf,
    socket_identity: SocketIdentity,
    snapshot: SnapshotFn,
    cancel: CancellationToken,
    state: Mutex<SinkState>,
    accept_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl SocketSink {
    /// Binds the OSD socket and starts accepting clients. `snapshot` is called
    /// for every new client so it receives the current state immediately.
    pub fn new(snapshot: Option<SnapshotFn>) -> Result<Arc<Self>> {
        Self::with_path(snapshot, default_socket_path())
    }

    /// Like [`SocketSink::new`] but listens on a custom socket path.
    pub fn with_path(snapshot: Option<SnapshotFn>, socket_path: PathBuf) -> Result<Arc<Self>> {
        let runtime = tokio::runtime::Handle::try_current()
            .map_err(|_| anyhow!("OSD socket requires a Tokio runtime"))?;
        ensure_private_socket_parent(&socket_path)?;
        prepare_socket_path(&socket_path)?;

        let listener = UnixListener::bind(&socket_path)
            .map_err(|e| anyhow!("failed to listen on OSD socket: {e}"))?;
        let socket_identity = match socket_identity(&socket_path) {
            Ok(identity) => identity,
            Err(err) => {
                drop(listener);
                return Err(err);
            }
        };

        if let Err(err) = std::fs::set_permissions(
            &socket_path,
            std::fs::Permissions::from_mode(SOCKET_FILE_PERM),
        ) {
            drop(listener);
            let _ = remove_socket_if_owned(&socket_path, socket_identity);
            bail!("failed to set OSD socket permissions: {err}");
        }

        let snapshot = snapshot.unwrap_or_else(|| {
            Arc::new(|| new_state_event(StateValue::Idle, None, "")) as SnapshotFn
        });
        let sink = Arc::new(Self {
            socket_path: socket_path.clone(),
            socket_identity,
            snapshot,
            cancel: CancellationToken::new(),
            state: Mutex::new(SinkState {
                clients: Vec::new(),
                state_generation: 0,
                latest_state: None,
                latest_preview: None,
            }),
            accept_task: Mutex::new(None),
        });

        let handle = runtime.spawn(accept_connections(
            Arc::downgrade(&sink),
            listener,
            sink.cancel.clone(),
        ));
        *sink.accept_task.lock().unwrap() = Some(handle);

        info!(path = %socket_path.display(), "OSD event socket started");
        Ok(sink)
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn publish(&self, event: Event) {
        let mut state = self.state.lock().unwrap();
        let mut ends_preview = false;
        match &event {
            Event::State(state_event) => {
                ends_preview = state.preview_ends(state_event);
                if ends_preview {
                    state.latest_preview = None;
                }
                state.state_generation = state.state_generation.wrapping_add(1);
                state.latest_state = Some(state_event.clone());
            }
            Event::Preview(preview) => {
                if !state.previewing() {
                    debug!(
                        seq = preview.seq,
                        "dropping a preview after its recording ended"
                    );
                    return;
                }
                state.latest_preview = Some(preview.clone());
            }
            Event::Meter(_) => {}
        }

        let mut dropped: Vec<usize> = Vec::new();
        for (idx, client) in state.clients.iter().enumerate() {
            match &event {
                Event::State(state_event) => {
                    if state_event.value != StateValue::Recording {
                        client.clear_meter();
                    }
                    if ends_preview {
                        client.clear_preview();
                    }
                    if !client.publish_reliable(event.clone()) {
                        debug!(event = %state_event.value, "dropping slow OSD client");
                        dropped.push(idx);
                    }
                }
                Event::Meter(meter) => client.publish_meter(meter.clone()),
                Event::Preview(preview) => client.publish_preview(preview.clone()),
            }
        }

        for idx in dropped.into_iter().rev() {
            let client = state.clients.remove(idx);
            client.close();
            debug!("OSD client disconnected");
        }
    }

    pub async fn close(&self) -> Result<()> {
        self.cancel.cancel();

        {
            let mut state = self.state.lock().unwrap();
            for client in state.clients.drain(..) {
                client.close();
            }
        }

        let accept_task = self.accept_task.lock().unwrap().take();
        let task_result = match accept_task {
            Some(task) => task.await,
            None => Ok(()),
        };
        let socket_result = remove_socket_if_owned(&self.socket_path, self.socket_identity);

        if let Err(err) = task_result {
            return Err(anyhow!("OSD server task failed during shutdown: {err}"));
        }
        socket_result
    }

    fn add_client(&self) -> Option<(Arc<Client>, mpsc::Receiver<Event>)> {
        let (tx, rx) = mpsc::channel::<Event>(RELIABLE_QUEUE_SIZE);
        let client = Arc::new(Client {
            reliable: tx,
            latest_preview: Mutex::new(None),
            latest_meter: Mutex::new(None),
            wake: Arc::new(Notify::new()),
            done: CancellationToken::new(),
        });

        if self.cancel.is_cancelled() {
            client.close();
            return None;
        }

        let mut snapshot_retries = 0;
        loop {
            let generation = {
                let state = self.state.lock().unwrap();
                if state.clients.len() >= MAX_CLIENTS {
                    warn!(
                        limit = MAX_CLIENTS,
                        "rejecting OSD client because client limit is reached"
                    );
                    client.close();
                    return None;
                }
                state.state_generation
            };

            // The callback can acquire daemon locks, so do not call it while
            // holding the client registry lock. If a publish races the
            // callback, retry the snapshot instead of registering a client
            // with state from before an event it never received.
            let mut snapshot: Event = (self.snapshot)().into();
            let mut state = self.state.lock().unwrap();

            if self.cancel.is_cancelled() {
                client.close();
                return None;
            }
            if state.clients.len() >= MAX_CLIENTS {
                warn!(
                    limit = MAX_CLIENTS,
                    "rejecting OSD client because client limit is reached"
                );
                client.close();
                return None;
            }
            if state.state_generation != generation {
                if snapshot_retries < SNAPSHOT_RETRY_LIMIT {
                    snapshot_retries += 1;
                    continue;
                }
                // A reentrant callback can publish on every invocation. Avoid
                // retrying forever and use the newest state event observed by
                // the sink as the registration snapshot.
                snapshot = state
                    .latest_state
                    .clone()
                    .expect("a changed state generation has a cached event")
                    .into();
            }
            let previewing = matches!(
                &snapshot,
                Event::State(StateEvent {
                    value: StateValue::Recording | StateValue::Transcribing,
                    ..
                })
            );
            if !client.publish_reliable(snapshot) {
                client.close();
                return None;
            }
            if previewing && let Some(preview) = state.latest_preview.clone() {
                client.publish_preview(preview);
            }

            state.clients.push(Arc::clone(&client));
            debug!("OSD client connected");
            return Some((client, rx));
        }
    }

    fn remove_client(&self, client: &Arc<Client>) {
        let mut state = self.state.lock().unwrap();
        if let Some(idx) = state.clients.iter().position(|c| Arc::ptr_eq(c, client)) {
            state.clients.remove(idx);
            client.close();
            debug!("OSD client disconnected");
        }
    }
}

impl Drop for SocketSink {
    fn drop(&mut self) {
        self.cancel.cancel();
        for client in self.state.lock().unwrap().clients.drain(..) {
            client.close();
        }
        if let Err(err) = remove_socket_if_owned(&self.socket_path, self.socket_identity) {
            warn!(err = %err, "failed to remove OSD socket while dropping sink");
        }
    }
}

async fn accept_connections(
    sink: std::sync::Weak<SocketSink>,
    listener: UnixListener,
    cancel: CancellationToken,
) {
    let mut clients = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            result = clients.join_next(), if !clients.is_empty() => {
                if let Some(Err(err)) = result {
                    warn!(err = %err, "OSD client task panicked");
                }
            }
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    let Some(sink_ref) = sink.upgrade() else { break };
                    let Some((client, rx)) = sink_ref.add_client() else {
                        drop(stream);
                        continue;
                    };
                    let task_sink = sink.clone();
                    clients.spawn(async move {
                        run_client(Arc::clone(&client), stream, rx).await;
                        if let Some(sink) = task_sink.upgrade() {
                            sink.remove_client(&client);
                        }
                    });
                }
                Err(err) => {
                    warn!(err = %err, "failed to accept OSD client");
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            }
        }
    }

    while let Some(result) = clients.join_next().await {
        if let Err(err) = result {
            warn!(err = %err, "OSD client task panicked during shutdown");
        }
    }
}

async fn run_client(client: Arc<Client>, stream: UnixStream, mut reliable: mpsc::Receiver<Event>) {
    let (mut reader, mut writer) = stream.into_split();
    let mut peer_input = [0_u8; 1];
    loop {
        if client.done.is_cancelled() {
            break;
        }

        // reliable events first
        match reliable.try_recv() {
            Ok(event) => {
                if !write_event(&mut writer, &event).await {
                    break;
                }
                continue;
            }
            Err(mpsc::error::TryRecvError::Disconnected) => break,
            Err(mpsc::error::TryRecvError::Empty) => {}
        }

        if let Some(preview) = client.take_preview() {
            if !write_event(&mut writer, &Event::Preview(preview)).await {
                break;
            }
            continue;
        }

        if let Some(meter) = client.take_meter() {
            if !write_event(&mut writer, &Event::Meter(meter)).await {
                break;
            }
            continue;
        }

        tokio::select! {
            _ = client.done.cancelled() => break,
            event = reliable.recv() => match event {
                Some(event) => {
                    if !write_event(&mut writer, &event).await {
                        break;
                    }
                }
                None => break,
            },
            _ = client.wake.notified() => {}
            result = reader.read(&mut peer_input) => {
                match result {
                    Ok(0) => break,
                    Ok(_) => {
                        warn!("disconnecting OSD client that sent unexpected data");
                        break;
                    }
                    Err(err) => {
                        debug!(err = %err, "OSD client read side closed");
                        break;
                    }
                }
            }
        }
    }

    client.close();
    let _ = writer.shutdown().await;
}

async fn write_event<W: AsyncWrite + Unpin>(stream: &mut W, event: &Event) -> bool {
    let mut payload = match serde_json::to_vec(event) {
        Ok(payload) => payload,
        Err(err) => {
            warn!(err = %err, "failed to write OSD event");
            return false;
        }
    };
    payload.push(b'\n');

    match tokio::time::timeout(WRITE_TIMEOUT, stream.write_all(&payload)).await {
        Ok(Ok(())) => true,
        Ok(Err(err)) => {
            warn!(err = %err, "failed to write OSD event");
            false
        }
        Err(_) => {
            warn!("failed to write OSD event: write timed out");
            false
        }
    }
}

fn prepare_socket_path(socket_path: &Path) -> Result<()> {
    let meta = match std::fs::symlink_metadata(socket_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => bail!("failed to inspect OSD socket path: {err}"),
    };
    if !meta.file_type().is_socket() {
        bail!(
            "OSD socket path exists and is not a socket: {}",
            socket_path.display()
        );
    }
    let identity = SocketIdentity {
        device: meta.dev(),
        inode: meta.ino(),
    };

    match probe_socket(socket_path)? {
        SocketProbe::Active => {
            bail!("OSD socket already in use: {}", socket_path.display())
        }
        SocketProbe::Stale => {}
    }

    remove_socket_if_owned(socket_path, identity)
        .map_err(|err| anyhow!("failed to remove stale OSD socket: {err}"))
}

fn socket_identity(socket_path: &Path) -> Result<SocketIdentity> {
    let metadata = std::fs::symlink_metadata(socket_path)?;
    Ok(SocketIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    })
}

fn remove_socket_if_owned(socket_path: &Path, expected: SocketIdentity) -> Result<()> {
    let metadata = match std::fs::symlink_metadata(socket_path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    if !metadata.file_type().is_socket()
        || metadata.dev() != expected.device
        || metadata.ino() != expected.inode
    {
        bail!("refusing to remove an OSD socket path no longer owned by this sink");
    }
    std::fs::remove_file(socket_path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use tokio::io::{AsyncBufReadExt, BufReader};

    use super::*;

    fn preview(seq: u64) -> PreviewEvent {
        PreviewEvent {
            seq,
            text: format!("words {seq}"),
            tentative: String::new(),
            truncated: false,
        }
    }

    fn state(value: StateValue) -> Event {
        new_state_event(value, None, "").into()
    }

    fn private_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    fn cached(sink: &SocketSink) -> Option<u64> {
        sink.state
            .lock()
            .unwrap()
            .latest_preview
            .as_ref()
            .map(|preview| preview.seq)
    }

    async fn next_event(reader: &mut BufReader<UnixStream>) -> Event {
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(1), reader.read_line(&mut line))
            .await
            .expect("no event arrived")
            .unwrap();
        serde_json::from_str(&line).unwrap()
    }

    #[tokio::test]
    async fn the_cached_preview_lives_from_recording_through_transcribing() {
        let dir = private_dir();
        let sink = SocketSink::with_path(None, dir.path().join("d/osd.sock")).unwrap();
        sink.publish(state(StateValue::Recording));
        sink.publish(preview(1).into());
        assert_eq!(cached(&sink), Some(1));
        sink.publish(state(StateValue::Recording));
        assert_eq!(
            cached(&sink),
            Some(1),
            "a repeated recording state keeps it"
        );
        sink.publish(state(StateValue::Transcribing));
        assert_eq!(cached(&sink), Some(1), "the final pass keeps showing it");
        sink.publish(preview(2).into());
        assert_eq!(cached(&sink), Some(2));

        for ends in [StateValue::Typing, StateValue::Error, StateValue::Idle] {
            sink.publish(state(StateValue::Recording));
            sink.publish(preview(3).into());
            sink.publish(state(ends));
            assert_eq!(cached(&sink), None, "{ends} ends it");
            sink.publish(preview(4).into());
            assert_eq!(
                cached(&sink),
                None,
                "a late preview after {ends} is dropped"
            );
        }

        sink.publish(state(StateValue::Transcribing));
        sink.publish(preview(5).into());
        sink.publish(state(StateValue::Recording));
        assert_eq!(cached(&sink), None, "a new recording starts without one");
        sink.close().await.unwrap();
    }

    #[test]
    fn a_client_keeps_only_its_newest_preview() {
        let (reliable, _rx) = mpsc::channel(RELIABLE_QUEUE_SIZE);
        let client = Client {
            reliable,
            latest_preview: Mutex::new(None),
            latest_meter: Mutex::new(None),
            wake: Arc::new(Notify::new()),
            done: CancellationToken::new(),
        };
        for seq in 1..=50 {
            client.publish_preview(preview(seq));
        }
        assert_eq!(client.take_preview(), Some(preview(50)));
        assert_eq!(client.take_preview(), None);
        client.publish_preview(preview(51));
        client.clear_preview();
        assert_eq!(client.take_preview(), None);
    }

    #[tokio::test]
    async fn a_client_is_sent_states_then_its_preview_then_its_meter() {
        let (tx, rx) = mpsc::channel(RELIABLE_QUEUE_SIZE);
        let client = Arc::new(Client {
            reliable: tx,
            latest_preview: Mutex::new(None),
            latest_meter: Mutex::new(None),
            wake: Arc::new(Notify::new()),
            done: CancellationToken::new(),
        });
        client.publish_meter(new_meter_event(0.1, 0.2));
        client.publish_preview(preview(9));
        assert!(client.publish_reliable(state(StateValue::Recording)));
        let (ours, theirs) = UnixStream::pair().unwrap();
        let task = tokio::spawn(run_client(Arc::clone(&client), ours, rx));
        let mut reader = BufReader::new(theirs);
        assert!(matches!(next_event(&mut reader).await, Event::State(_)));
        assert_eq!(next_event(&mut reader).await, Event::Preview(preview(9)));
        assert!(matches!(next_event(&mut reader).await, Event::Meter(_)));
        client.close();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn a_client_connecting_mid_dictation_gets_the_preview_after_its_snapshot() {
        let dir = private_dir();
        let current = Arc::new(Mutex::new(StateValue::Recording));
        let snapshot_state = Arc::clone(&current);
        let snapshot: SnapshotFn =
            Arc::new(move || new_state_event(*snapshot_state.lock().unwrap(), None, ""));
        let path = dir.path().join("d/osd.sock");
        let sink = SocketSink::with_path(Some(snapshot), path.clone()).unwrap();
        sink.publish(state(StateValue::Recording));
        sink.publish(preview(3).into());
        *current.lock().unwrap() = StateValue::Transcribing;
        sink.publish(state(StateValue::Transcribing));

        let mut late = BufReader::new(UnixStream::connect(&path).await.unwrap());
        assert!(matches!(
            next_event(&mut late).await,
            Event::State(StateEvent {
                value: StateValue::Transcribing,
                ..
            })
        ));
        assert_eq!(next_event(&mut late).await, Event::Preview(preview(3)));

        *current.lock().unwrap() = StateValue::Idle;
        sink.publish(state(StateValue::Idle));
        let mut after = BufReader::new(UnixStream::connect(&path).await.unwrap());
        assert!(matches!(next_event(&mut after).await, Event::State(_)));
        let mut line = String::new();
        let extra =
            tokio::time::timeout(Duration::from_millis(150), after.read_line(&mut line)).await;
        assert!(extra.is_err(), "an idle client got a stale preview: {line}");
        sink.close().await.unwrap();
    }

    #[tokio::test]
    async fn a_preview_burst_is_coalesced_without_dropping_the_client() {
        let dir = private_dir();
        let path = dir.path().join("d/osd.sock");
        let sink = SocketSink::with_path(None, path.clone()).unwrap();
        let mut reader = BufReader::new(UnixStream::connect(&path).await.unwrap());
        assert!(matches!(next_event(&mut reader).await, Event::State(_)));

        sink.publish(state(StateValue::Recording));
        for seq in 1..=500 {
            sink.publish(preview(seq).into());
        }
        sink.publish(state(StateValue::Transcribing));
        let mut last_seq = 0;
        let mut states = Vec::new();
        while states.len() < 2 {
            match next_event(&mut reader).await {
                Event::Preview(preview) => {
                    assert!(preview.seq > last_seq, "{} after {last_seq}", preview.seq);
                    last_seq = preview.seq;
                }
                Event::State(state) => states.push(state.value),
                Event::Meter(_) => {}
            }
        }
        assert_eq!(states, [StateValue::Recording, StateValue::Transcribing]);
        if last_seq < 500 {
            assert_eq!(next_event(&mut reader).await, Event::Preview(preview(500)));
        }
        assert_eq!(sink.state.lock().unwrap().clients.len(), 1, "never dropped");
        sink.close().await.unwrap();
    }
}
