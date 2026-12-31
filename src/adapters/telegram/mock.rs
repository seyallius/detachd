//! A loopback mock of the Bot API, shared by the adapter's tests and the daemon's
//! delivery tests. It answers on a dynamically allocated port and records every
//! request. Tests use the dummy token below and never contact a real service.

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

use serde_json::Value;

use super::settings::ApiEndpoint;

/// A dummy token. Its bot id is the id the healthy mock reports.
pub(crate) const TOKEN: &str = "123:SECRET-test-token";

/// What the mock answers to one request.
pub(crate) enum Reply {
    Send {
        status: u16,
        body: String,
        location: Option<String>,
    },
    /// Holds the connection without answering, until the client gives up.
    Stall,
}

pub(crate) fn reply(status: u16, body: &str) -> Reply {
    Reply::Send {
        status,
        body: body.to_owned(),
        location: None,
    }
}

/// The API as a healthy bot with a private chat.
pub(crate) fn healthy(path: &str) -> Reply {
    if path.ends_with("/getMe") {
        reply(200, r#"{"ok":true,"result":{"id":123,"is_bot":true}}"#)
    } else if path.ends_with("/getChat") {
        reply(200, r#"{"ok":true,"result":{"id":42,"type":"private"}}"#)
    } else {
        reply(200, r#"{"ok":true,"result":{"message_id":7}}"#)
    }
}

/// `healthy`, except that both send methods are answered by `answer`.
pub(crate) fn sending(answer: fn() -> Reply) -> impl Fn(&str, &str) -> Reply + Send + 'static {
    move |path, _body| {
        if path.ends_with("/sendMessage") || path.ends_with("/sendRichMessage") {
            answer()
        } else {
            healthy(path)
        }
    }
}

/// A loopback server that answers with a handler and records every request's
/// path and body.
pub(crate) struct Mock {
    pub(crate) base: String,
    seen: Arc<Mutex<Vec<(String, String)>>>,
}

impl Mock {
    /// Each connection is served on its own thread, so a request that is held, such
    /// as a long poll, never delays another, such as a send.
    pub(crate) fn start(handler: impl Fn(&str, &str) -> Reply + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        let handler = Arc::new(handler);
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let handler = Arc::clone(&handler);
                let log = Arc::clone(&log);
                thread::spawn(move || {
                    let _ = serve(stream, &*handler, &log);
                });
            }
        });
        Self {
            base: format!("http://127.0.0.1:{port}"),
            seen,
        }
    }

    pub(crate) fn endpoint(&self) -> ApiEndpoint {
        ApiEndpoint::try_from(self.base.clone()).unwrap()
    }

    pub(crate) fn requests(&self) -> Vec<(String, String)> {
        self.seen.lock().unwrap().clone()
    }

    /// How many requests ended with `suffix`, such as `/sendMessage`.
    pub(crate) fn count(&self, suffix: &str) -> usize {
        self.requests()
            .iter()
            .filter(|(path, _)| path.ends_with(suffix))
            .count()
    }

    /// The body of the last request ending with `suffix`, as JSON.
    pub(crate) fn last_body(&self, suffix: &str) -> Value {
        let requests = self.requests();
        let (_, body) = requests
            .iter()
            .rev()
            .find(|(path, _)| path.ends_with(suffix))
            .unwrap();
        serde_json::from_str(body).unwrap()
    }
}

/// Answers one connection, then closes it.
fn serve(
    stream: TcpStream,
    handler: &impl Fn(&str, &str) -> Reply,
    log: &Mutex<Vec<(String, String)>>,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    reader.read_line(&mut request_line)?;
    let path = request_line
        .split_whitespace()
        .nth(1)
        .unwrap_or_default()
        .to_owned();
    let mut length: usize = 0;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header)? == 0 || header.trim_end().is_empty() {
            break;
        }
        match header.split_once(':') {
            Some((name, value)) if name.eq_ignore_ascii_case("content-length") => {
                length = value.trim().parse().unwrap_or(0);
            }
            _ => {}
        }
    }
    let mut request_body = vec![0; length];
    reader.read_exact(&mut request_body)?;
    let request_body = String::from_utf8_lossy(&request_body).into_owned();
    log.lock()
        .unwrap()
        .push((path.clone(), request_body.clone()));

    match handler(&path, &request_body) {
        Reply::Stall => {
            thread::sleep(Duration::from_millis(1500));
            Ok(())
        }
        Reply::Send {
            status,
            body,
            location,
        } => {
            let location = location
                .map(|target| format!("Location: {target}\r\n"))
                .unwrap_or_default();
            let head = format!(
                "HTTP/1.1 {status} Mock\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\n{location}Connection: close\r\n\r\n",
                body.len()
            );
            let mut stream = reader.into_inner();
            stream.write_all(head.as_bytes())?;
            stream.write_all(body.as_bytes())
        }
    }
}
