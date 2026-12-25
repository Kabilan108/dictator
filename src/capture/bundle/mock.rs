//! A transcription provider on a local port, for tests.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

use super::transcript::Narrator;
use crate::audio::WhisperClient;

pub(crate) struct Reply {
    status: u16,
    body: String,
}

impl Reply {
    pub fn ok(body: &str) -> Self {
        Self::status(200, body)
    }

    pub fn status(status: u16, body: &str) -> Self {
        Self {
            status,
            body: body.into(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct Sent {
    pub authorization: String,
    body: String,
}

impl Sent {
    pub fn field(&self, name: &str) -> Option<String> {
        let header = format!("name=\"{name}\"\r\n\r\n");
        let start = self.body.find(&header)? + header.len();
        let end = self.body[start..].find("\r\n")?;
        Some(self.body[start..start + end].to_owned())
    }
}

/// Answers each request with the next reply, then with 500s.
pub(crate) struct Provider {
    endpoint: String,
    sent: Arc<Mutex<Vec<Sent>>>,
    glossary: tempfile::TempDir,
}

impl Provider {
    pub fn start(replies: Vec<Reply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let sent = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&sent);
        std::thread::spawn(move || {
            let mut replies = replies.into_iter();
            for stream in listener.incoming() {
                let reply = replies
                    .next()
                    .unwrap_or_else(|| Reply::status(500, "unexpected request"));
                answer(stream.unwrap(), &reply, &log);
            }
        });
        Self::at(endpoint, sent)
    }

    /// Takes requests and never answers.
    pub fn mute() -> Self {
        let listener = Box::leak(Box::new(TcpListener::bind("127.0.0.1:0").unwrap()));
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        Self::at(endpoint, Arc::default())
    }

    fn at(endpoint: String, sent: Arc<Mutex<Vec<Sent>>>) -> Self {
        let glossary = tempfile::tempdir().unwrap();
        std::fs::write(
            glossary.path().join("glossary.json"),
            r#"{"version":1,"terms":["Dictator"]}"#,
        )
        .unwrap();
        Self {
            endpoint,
            sent,
            glossary,
        }
    }

    pub fn narrator(&self) -> Narrator {
        let mut api = crate::utils::default_config().api;
        api.active_provider = "mock".into();
        api.providers.insert(
            "mock".into(),
            crate::utils::Provider {
                endpoint: self.endpoint.clone(),
                key: "test-key".into(),
                send_vocabulary: true,
                ..Default::default()
            },
        );
        let client = WhisperClient::new(&api)
            .unwrap()
            .with_glossary_path(self.glossary.path().join("glossary.json"));
        Narrator::new(client, "mock".into())
    }

    pub fn requests(&self) -> Vec<Sent> {
        self.sent.lock().unwrap().clone()
    }
}

fn answer(stream: TcpStream, reply: &Reply, log: &Mutex<Vec<Sent>>) {
    let mut reader = BufReader::new(stream);
    let mut length = 0;
    let mut authorization = String::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(": ") {
            match name.to_ascii_lowercase().as_str() {
                "content-length" => length = value.parse().unwrap(),
                "authorization" => authorization = value.to_owned(),
                _ => {}
            }
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    log.lock().unwrap().push(Sent {
        authorization,
        body: String::from_utf8_lossy(&body).into_owned(),
    });
    write!(
        reader.get_mut(),
        "HTTP/1.1 {} Mock\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        reply.status,
        reply.body.len(),
        reply.body
    )
    .unwrap();
}
