//! Tests of the Telegram adapter against a loopback mock of the Bot API. They use
//! a dummy token and never contact a real service.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::Value;

use super::settings::Format;
use super::*;
use crate::messaging::Markdown;

const TOKEN: &str = "123:SECRET-test-token";
const RATE_LIMITED: &str = r#"{"ok":false,"error_code":429,"description":"Too Many Requests: retry after 3","parameters":{"retry_after":3}}"#;
const ECHOES_TOKEN: &str = r#"{"ok":false,"error_code":400,"description":"Bad Request 123:SECRET-test-token https://x.invalid/bot123:SECRET-test-token/sendMessage"}"#;

/// What the mock answers to one request.
enum Reply {
    Send {
        status: u16,
        body: String,
        location: Option<String>,
    },
    /// Holds the connection without answering, until the client gives up.
    Stall,
}

fn reply(status: u16, body: &str) -> Reply {
    Reply::Send {
        status,
        body: body.to_owned(),
        location: None,
    }
}

/// The API as a healthy bot with a private chat.
fn healthy(path: &str) -> Reply {
    if path.ends_with("/getMe") {
        reply(200, r#"{"ok":true,"result":{"id":123,"is_bot":true}}"#)
    } else if path.ends_with("/getChat") {
        reply(200, r#"{"ok":true,"result":{"id":42,"type":"private"}}"#)
    } else {
        reply(200, r#"{"ok":true,"result":{"message_id":7}}"#)
    }
}

/// `healthy`, except that `sendMessage` is answered by `answer`.
fn sending(answer: fn() -> Reply) -> impl Fn(&str, &str) -> Reply + Send + 'static {
    move |path, _body| {
        if path.ends_with("/sendMessage") {
            answer()
        } else {
            healthy(path)
        }
    }
}

/// A loopback server that answers with a handler and records every request's
/// path and body.
struct Mock {
    base: String,
    seen: Arc<Mutex<Vec<(String, String)>>>,
}

impl Mock {
    fn start(handler: impl Fn(&str, &str) -> Reply + Send + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let _ = serve(stream, &handler, &log);
            }
        });
        Self {
            base: format!("http://127.0.0.1:{port}"),
            seen,
        }
    }

    fn endpoint(&self) -> ApiEndpoint {
        ApiEndpoint::try_from(self.base.clone()).unwrap()
    }

    fn requests(&self) -> Vec<(String, String)> {
        self.seen.lock().unwrap().clone()
    }

    /// How many requests ended with `suffix`, such as `/sendMessage`.
    fn count(&self, suffix: &str) -> usize {
        self.requests()
            .iter()
            .filter(|(path, _)| path.ends_with(suffix))
            .count()
    }

    /// The body of the last request ending with `suffix`, as JSON.
    fn last_body(&self, suffix: &str) -> Value {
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

fn token() -> BotToken {
    BotToken::parse(TOKEN).unwrap()
}

fn settings_for(endpoint: ApiEndpoint, chat: i64) -> TelegramSettings {
    TelegramSettings {
        api_url: endpoint,
        chat_id: ChatId::try_from(chat).unwrap(),
        format: Format::Auto,
    }
}

fn conversation() -> ConversationId {
    ConversationId::new("42").unwrap()
}

fn markdown(text: &str) -> Markdown {
    Markdown::new(text).unwrap()
}

async fn connected(mock: &Mock) -> TelegramProvider {
    TelegramProvider::connect(&settings_for(mock.endpoint(), 42), token())
        .await
        .unwrap()
}

fn connect_error(result: Result<TelegramProvider, ConnectError>) -> ConnectError {
    match result {
        Ok(_) => panic!("the connection should have been refused"),
        Err(error) => error,
    }
}

fn kind(error: &DeliveryError) -> &'static str {
    match error {
        DeliveryError::Formatting { .. } => "formatting",
        DeliveryError::RateLimited { .. } => "rate-limited",
        DeliveryError::Transient { .. } => "transient",
        DeliveryError::Ambiguous { .. } => "ambiguous",
        DeliveryError::Rejected { .. } => "rejected",
        DeliveryError::Paused { .. } => "paused",
    }
}

/// Asserts that no message, debug output or source in the chain carries the secret.
fn assert_redacted(error: &(dyn std::error::Error + 'static)) {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(link) = current {
        let shown = format!("{link} {link:?}");
        assert!(!shown.contains("SECRET-test-token"), "{shown}");
        current = link.source();
    }
}

#[tokio::test]
async fn verifies_the_bot_and_chat_then_sends_plain_text() {
    let mock = Mock::start(sending(|| {
        reply(200, r#"{"ok":true,"result":{"message_id":7}}"#)
    }));

    let provider = connected(&mock).await;
    assert_eq!(
        provider.instance().as_str(),
        format!("telegram:{}#123", mock.base)
    );
    let delivered = provider
        .send(&conversation(), &markdown("**not** rendered"))
        .await
        .unwrap();

    assert_eq!(delivered.message_id.as_str(), "7");
    let sent = mock.last_body("/sendMessage");
    assert_eq!(sent["chat_id"], 42);
    assert_eq!(sent["text"], "**not** rendered");
    assert!(sent.get("parse_mode").is_none());
}

#[tokio::test]
async fn refuses_a_group_and_sends_nothing() {
    let mock = Mock::start(|path, _| {
        if path.ends_with("/getChat") {
            reply(200, r#"{"ok":true,"result":{"id":42,"type":"supergroup"}}"#)
        } else {
            healthy(path)
        }
    });

    let error =
        connect_error(TelegramProvider::connect(&settings_for(mock.endpoint(), 42), token()).await);

    assert!(
        matches!(error, ConnectError::NotPrivate { chat: 42 }),
        "{error}"
    );
    assert_eq!(mock.count("/sendMessage"), 0);
}

#[tokio::test]
async fn refuses_a_token_whose_bot_is_not_the_one_at_the_endpoint() {
    let mock = Mock::start(|path, _| {
        if path.ends_with("/getMe") {
            reply(200, r#"{"ok":true,"result":{"id":999,"is_bot":true}}"#)
        } else {
            healthy(path)
        }
    });

    let error =
        connect_error(TelegramProvider::connect(&settings_for(mock.endpoint(), 42), token()).await);

    assert!(
        matches!(
            error,
            ConnectError::BotMismatch {
                token_bot: 123,
                reported_bot: 999
            }
        ),
        "{error}"
    );
    assert_eq!(mock.count("/getChat"), 0);
}

#[tokio::test]
async fn refuses_an_account_that_is_not_a_bot() {
    let mock = Mock::start(|path, _| {
        if path.ends_with("/getMe") {
            reply(200, r#"{"ok":true,"result":{"id":123,"is_bot":false}}"#)
        } else {
            healthy(path)
        }
    });

    let error =
        connect_error(TelegramProvider::connect(&settings_for(mock.endpoint(), 42), token()).await);

    assert!(matches!(error, ConnectError::NotABot), "{error}");
}

#[tokio::test]
async fn refuses_a_chat_that_answers_with_another_id() {
    let mock = Mock::start(|path, _| {
        if path.ends_with("/getChat") {
            reply(200, r#"{"ok":true,"result":{"id":43,"type":"private"}}"#)
        } else {
            healthy(path)
        }
    });

    let error =
        connect_error(TelegramProvider::connect(&settings_for(mock.endpoint(), 42), token()).await);

    assert!(
        matches!(error, ConnectError::ChatMismatch { chat: 42 }),
        "{error}"
    );
}

#[tokio::test]
async fn a_refused_token_is_paused_and_its_secret_never_appears() {
    let mock = Mock::start(|path, _| {
        if path.ends_with("/getMe") {
            reply(
                401,
                r#"{"ok":false,"error_code":401,"description":"Unauthorized 123:SECRET-test-token https://x.invalid/bot123:SECRET-test-token/getMe"}"#,
            )
        } else {
            healthy(path)
        }
    });

    let error =
        connect_error(TelegramProvider::connect(&settings_for(mock.endpoint(), 42), token()).await);

    assert!(
        matches!(error, ConnectError::Identity(DeliveryError::Paused { .. })),
        "{error}"
    );
    assert_redacted(&error);
}

#[tokio::test]
async fn a_redirect_is_reported_and_not_followed() {
    let mock = Mock::start(|path, _| {
        if path.ends_with("/getMe") {
            Reply::Send {
                status: 302,
                body: String::new(),
                location: Some("/elsewhere/getMe".to_owned()),
            }
        } else {
            healthy(path)
        }
    });

    let error =
        connect_error(TelegramProvider::connect(&settings_for(mock.endpoint(), 42), token()).await);

    assert!(
        matches!(error, ConnectError::Identity(DeliveryError::Paused { .. })),
        "{error}"
    );
    assert_eq!(mock.count("/elsewhere/getMe"), 0);
}

#[tokio::test]
async fn a_refused_connection_is_transient() {
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let endpoint = ApiEndpoint::try_from(format!("http://127.0.0.1:{port}")).unwrap();

    let error =
        connect_error(TelegramProvider::connect(&settings_for(endpoint, 42), token()).await);

    assert!(
        matches!(
            error,
            ConnectError::Identity(DeliveryError::Transient { .. })
        ),
        "{error}"
    );
}

#[tokio::test]
async fn each_failed_send_is_classified_by_what_happens_next() {
    type FailureCase = (fn() -> Reply, &'static str);

    let cases: [FailureCase; 11] = [
        (|| reply(429, RATE_LIMITED), "rate-limited"),
        (
            || {
                reply(
                    500,
                    r#"{"ok":false,"error_code":500,"description":"Internal"}"#,
                )
            },
            "transient",
        ),
        (|| reply(502, "<html>bad gateway</html>"), "ambiguous"),
        (|| reply(200, "not json"), "ambiguous"),
        (|| reply(200, r#"{"ok":true,"result":{}}"#), "ambiguous"),
        (|| reply(200, &"x".repeat(70 * 1024)), "ambiguous"),
        (
            || {
                reply(
                    400,
                    r#"{"ok":false,"error_code":400,"description":"Bad Request: message is too long"}"#,
                )
            },
            "rejected",
        ),
        (
            || {
                reply(
                    400,
                    r#"{"ok":false,"error_code":400,"description":"Bad Request: chat not found"}"#,
                )
            },
            "paused",
        ),
        (
            || {
                reply(
                    403,
                    r#"{"ok":false,"error_code":403,"description":"Forbidden: bot was blocked by the user"}"#,
                )
            },
            "paused",
        ),
        (
            || {
                reply(
                    404,
                    r#"{"ok":false,"error_code":404,"description":"Not Found"}"#,
                )
            },
            "paused",
        ),
        (
            || Reply::Send {
                status: 301,
                body: String::new(),
                location: Some("/elsewhere/sendMessage".to_owned()),
            },
            "paused",
        ),
    ];

    for (answer, expected) in cases {
        let mock = Mock::start(sending(answer));
        let provider = connected(&mock).await;

        let error = provider
            .send(&conversation(), &markdown("hello"))
            .await
            .unwrap_err();

        assert_eq!(kind(&error), expected, "{error}");
        assert_eq!(mock.count("/elsewhere/sendMessage"), 0);
    }
}

#[tokio::test]
async fn rate_limiting_reports_the_retry_after_the_api_asked_for() {
    let mock = Mock::start(sending(|| reply(429, RATE_LIMITED)));
    let provider = connected(&mock).await;

    let error = provider
        .send(&conversation(), &markdown("hello"))
        .await
        .unwrap_err();

    assert_eq!(
        error,
        DeliveryError::RateLimited {
            retry_after: Some(Duration::from_secs(3)),
        }
    );
}

#[tokio::test]
async fn a_send_that_times_out_is_ambiguous_and_is_sent_once() {
    let mock = Mock::start(sending(|| Reply::Stall));
    let provider = TelegramProvider::connect_within(
        &settings_for(mock.endpoint(), 42),
        token(),
        Duration::from_millis(300),
    )
    .await
    .unwrap();

    let error = provider
        .send(&conversation(), &markdown("hello"))
        .await
        .unwrap_err();

    assert_eq!(kind(&error), "ambiguous", "{error}");
    assert_eq!(mock.count("/sendMessage"), 1);
}

#[tokio::test]
async fn replies_that_echo_the_token_never_leak_it() {
    let mock = Mock::start(sending(|| reply(400, ECHOES_TOKEN)));
    let provider = connected(&mock).await;

    let error = provider
        .send(&conversation(), &markdown("hello"))
        .await
        .unwrap_err();

    assert_eq!(kind(&error), "rejected");
    assert_redacted(&error);
}

#[tokio::test]
async fn refuses_another_conversation_or_oversized_text_without_sending() {
    let mock = Mock::start(sending(|| {
        reply(200, r#"{"ok":true,"result":{"message_id":7}}"#)
    }));
    let provider = connected(&mock).await;

    let other = ConversationId::new("43").unwrap();
    let error = provider.send(&other, &markdown("hi")).await.unwrap_err();
    assert_eq!(kind(&error), "rejected", "{error}");

    let long = "a".repeat(PLAIN_TEXT_LIMIT + 1);
    let error = provider
        .send(&conversation(), &markdown(&long))
        .await
        .unwrap_err();
    assert_eq!(kind(&error), "rejected", "{error}");
    assert_eq!(mock.count("/sendMessage"), 0);
}

/// An instance is identified by its endpoint and bot, and by nothing else.
mod identity {
    use super::*;

    fn id(endpoint: &str, bot: u64) -> String {
        let endpoint = ApiEndpoint::try_from(endpoint.to_owned()).unwrap();
        instance_id(&endpoint, bot).unwrap().to_string()
    }

    #[test]
    fn the_identity_is_stable_and_names_endpoint_and_bot() {
        assert_eq!(
            id("https://api.telegram.org", 1),
            "telegram:https://api.telegram.org#1"
        );
    }

    #[test]
    fn a_different_endpoint_or_bot_is_a_different_instance() {
        let official = id("https://api.telegram.org", 1);
        assert_ne!(official, id("https://api.telegram.org", 2));
        assert_ne!(official, id("https://rasagram.example", 1));
    }

    #[test]
    fn equivalent_spellings_of_one_endpoint_share_an_identity() {
        assert_eq!(
            id("https://rasagram.example/api/", 7),
            id("https://rasagram.example/api", 7)
        );
        assert_eq!(
            id("HTTPS://Rasagram.Example:443/", 7),
            id("https://rasagram.example", 7)
        );
    }

    #[test]
    fn meaningful_path_differences_separate_identities() {
        assert_ne!(
            id("https://rasagram.example/a", 7),
            id("https://rasagram.example/b", 7)
        );
    }
}
