//! The capture socket's client side, for the command line.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};

use crate::capture::protocol::{Command, Message, Request, State};

/// Longer than the clipboard and the overlay may take together.
const REPLY_LIMIT: Duration = Duration::from_secs(15);
const MAX_LINE_BYTES: u64 = 1024 * 1024;

pub struct Client {
    stream: BufReader<UnixStream>,
    /// States that arrived ahead of a reply, still to be handed out. What a
    /// command did is announced before it is answered.
    held: VecDeque<State>,
}

impl Client {
    pub fn connect(path: &Path) -> std::io::Result<Self> {
        let stream = UnixStream::connect(path)?;
        stream.set_write_timeout(Some(REPLY_LIMIT))?;
        Ok(Self {
            stream: BufReader::new(stream),
            held: VecDeque::new(),
        })
    }

    /// The next message, waiting for as long as it takes; `None` once the
    /// service has gone away.
    pub fn receive(&mut self) -> Result<Option<Message>> {
        if let Some(state) = self.held.pop_front() {
            return Ok(Some(Message::State(Box::new(state))));
        }
        self.stream.get_ref().set_read_timeout(None)?;
        self.read()
    }

    fn read(&mut self) -> Result<Option<Message>> {
        let mut line = Vec::new();
        (&mut self.stream)
            .take(MAX_LINE_BYTES)
            .read_until(b'\n', &mut line)
            .map_err(|error| match error.kind() {
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => {
                    anyhow!("The capture service did not answer")
                }
                _ => anyhow!("The capture service could not be read: {error}"),
            })?;
        if line.is_empty() {
            return Ok(None);
        }
        serde_json::from_slice(&line)
            .map(Some)
            .context("The capture service sent something unreadable")
    }

    /// The next state; the first one arrives on connecting.
    pub fn state(&mut self) -> Result<State> {
        if let Some(state) = self.held.pop_front() {
            return Ok(state);
        }
        self.stream.get_ref().set_read_timeout(Some(REPLY_LIMIT))?;
        while let Some(message) = self.read()? {
            if let Message::State(state) = message {
                return Ok(*state);
            }
        }
        bail!("The capture service closed the connection")
    }

    /// Sends `command` and waits for its reply. The error is the service's
    /// own reason when it refused.
    pub fn send(&mut self, command: Command) -> Result<()> {
        let id = uuid::Uuid::new_v4().to_string();
        let mut line = serde_json::to_vec(&Request {
            id: Some(id.clone()),
            command,
        })?;
        line.push(b'\n');
        self.stream.get_ref().set_read_timeout(Some(REPLY_LIMIT))?;
        self.stream
            .get_mut()
            .write_all(&line)
            .context("The capture service could not be reached")?;
        while let Some(message) = self.read()? {
            match message {
                Message::Reply {
                    id: Some(answered),
                    ok,
                    error,
                } if answered == id => {
                    if ok {
                        return Ok(());
                    }
                    bail!(error.unwrap_or_else(|| "The command was refused".to_string()));
                }
                Message::Reply {
                    id: None,
                    ok: false,
                    error: Some(error),
                } => bail!(error),
                Message::State(state) => self.held.push_back(*state),
                Message::Reply { .. } => {}
            }
        }
        bail!("The capture service closed the connection")
    }
}
