//! Tests of the Telegram adapter against a loopback mock of the Bot API. They use
//! a dummy token and never contact a real service.

use std::{
    net::TcpListener,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use serde_json::Value;

use super::*;
use super::{
    mock::{Mock, Reply, TOKEN, healthy, reply, sending},
    settings::Format,
};
use crate::{
    domain::MessageId,
    messaging::{Markdown, deliver},
};

const RATE_LIMITED: &str = r#"{"ok":false,"error_code":429,"description":"Too Many Requests: retry after 3","parameters":{"retry_after":3}}"#;
const ECHOES_TOKEN: &str = r#"{"ok":false,"error_code":400,"description":"Bad Request 123:SECRET-test-token https://x.invalid/bot123:SECRET-test-token/sendMessage"}"#;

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

/// Plans and delivers `text` as the notification path does. Returns the ids of
/// the accepted messages, or the first refusal.
async fn send(
    provider: &TelegramProvider,
    conversation: &ConversationId,
    text: &Markdown,
) -> Result<Vec<MessageId>, DeliveryError> {
    let plan = provider.plan(text)?;
    let mut ids = Vec::new();
    let (_, outcome) = deliver(
        provider,
        conversation,
        &plan,
        provider.start(&plan),
        |step| {
            if let Ok(sent) = &step.outcome {
                ids.push(sent.message_id.clone());
            }
        },
    )
    .await;
    outcome.map(|()| ids)
}

fn conversation() -> ConversationId {
    ConversationId::new("42").unwrap()
}

fn markdown(text: &str) -> Markdown {
    Markdown::new(text).unwrap()
}

async fn connected(mock: &Mock) -> TelegramProvider {
    connected_with(mock, Format::Auto).await
}

async fn connected_with(mock: &Mock, format: Format) -> TelegramProvider {
    let settings = TelegramSettings {
        format,
        ..settings_for(mock.endpoint(), 42)
    };
    TelegramProvider::connect(&settings, token()).await.unwrap()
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
        DeliveryError::Stale { .. } => "stale",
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
async fn verifies_the_bot_and_chat_then_sends_rich_blocks_by_default() {
    let mock = Mock::start(sending(|| {
        reply(200, r#"{"ok":true,"result":{"message_id":7}}"#)
    }));

    let provider = connected(&mock).await;
    assert_eq!(
        provider.instance().as_str(),
        format!("telegram:{}#123", mock.base)
    );
    let ids = send(&provider, &conversation(), &markdown("**bold** text"))
        .await
        .unwrap();

    assert_eq!(ids.len(), 1);
    assert_eq!(ids[0].as_str(), "7");
    let sent = mock.last_body("/sendRichMessage");
    assert_eq!(sent["chat_id"], 42);
    assert!(sent["rich_message"]["blocks"].is_array(), "{sent}");
    assert_eq!(mock.count("/sendMessage"), 0);
}

#[tokio::test]
async fn the_plain_format_sends_text_without_parse_mode() {
    let mock = Mock::start(sending(|| {
        reply(200, r#"{"ok":true,"result":{"message_id":7}}"#)
    }));
    let provider = connected_with(&mock, Format::Plain).await;

    send(&provider, &conversation(), &markdown("**not** rendered"))
        .await
        .unwrap();

    let sent = mock.last_body("/sendMessage");
    assert_eq!(sent["chat_id"], 42);
    assert_eq!(sent["text"], "not rendered");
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

    // The plain format sends one request and has no fallback, so each reply's
    // classification is what shows. A too-long refusal here is a rejection.
    for (answer, expected) in cases {
        let mock = Mock::start(sending(answer));
        let provider = connected_with(&mock, Format::Plain).await;

        let error = send(&provider, &conversation(), &markdown("hello"))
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

    let error = send(&provider, &conversation(), &markdown("hello"))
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

    let error = send(&provider, &conversation(), &markdown("hello"))
        .await
        .unwrap_err();

    assert_eq!(kind(&error), "ambiguous", "{error}");
    // An unknown outcome is never retried in another format: that could send twice.
    assert_eq!(mock.count("/sendRichMessage"), 1);
    assert_eq!(mock.count("/sendMessage"), 0);
}

#[tokio::test]
async fn replies_that_echo_the_token_never_leak_it() {
    let mock = Mock::start(sending(|| reply(400, ECHOES_TOKEN)));
    let provider = connected(&mock).await;

    let error = send(&provider, &conversation(), &markdown("hello"))
        .await
        .unwrap_err();

    assert_eq!(kind(&error), "rejected");
    assert_redacted(&error);
}

#[tokio::test]
async fn refuses_another_conversation_and_sends_nothing() {
    let mock = Mock::start(sending(|| {
        reply(200, r#"{"ok":true,"result":{"message_id":7}}"#)
    }));
    let provider = connected(&mock).await;

    let other = ConversationId::new("43").unwrap();
    let error = send(&provider, &other, &markdown("hi")).await.unwrap_err();
    assert_eq!(kind(&error), "rejected", "{error}");
    assert_eq!(
        mock.count("/sendRichMessage") + mock.count("/sendMessage"),
        0
    );
}

#[tokio::test]
async fn a_long_message_is_sent_in_parts_that_each_arrive_once() {
    let mock = Mock::start(sending(|| {
        reply(200, r#"{"ok":true,"result":{"message_id":7}}"#)
    }));
    let provider = connected(&mock).await;

    // Larger than one rich message, so it must be sent in several.
    let ids = send(&provider, &conversation(), &markdown(&"word ".repeat(9000)))
        .await
        .unwrap();

    assert!(
        ids.len() > 1,
        "expected several messages, got {}",
        ids.len()
    );
    assert_eq!(mock.count("/sendRichMessage"), ids.len());
}

#[tokio::test]
async fn a_word_longer_than_a_message_is_sent_without_loss() {
    let mock = Mock::start(sending(|| {
        reply(200, r#"{"ok":true,"result":{"message_id":7}}"#)
    }));
    let provider = connected(&mock).await;

    // Cyrillic letters are two bytes each and occur nowhere in the JSON keys,
    // so counting them in the bodies counts exactly the text sent.
    let ids = send(&provider, &conversation(), &markdown(&"Ж".repeat(20_000)))
        .await
        .unwrap();

    assert!(ids.len() >= 2, "a word over 32 KiB needs several messages");
    let sent: usize = mock
        .requests()
        .iter()
        .filter(|(path, _)| path.ends_with("/sendRichMessage"))
        .map(|(_, body)| body.matches('Ж').count())
        .sum();
    assert_eq!(sent, 20_000);
}

/// The numbered words (`w0`, `w1`, …) in each body, in order. JSON keys in these
/// bodies never look like this, so the sequence is exactly the text that was sent.
fn numbered_words(bodies: &[String]) -> Vec<u64> {
    bodies
        .iter()
        .flat_map(|body| {
            body.split(|c: char| !c.is_ascii_alphanumeric())
                .filter_map(|token| token.strip_prefix('w')?.parse::<u64>().ok())
                .collect::<Vec<u64>>()
        })
        .collect()
}

fn bodies_at(mock: &Mock, suffix: &str) -> Vec<String> {
    mock.requests()
        .into_iter()
        .filter(|(path, _)| path.ends_with(suffix))
        .map(|(_, body)| body)
        .collect()
}

/// Rasagram's reply to a rich block type it does not support (verified on a test bot).
const RICH_UNSUPPORTED: &str = r#"{"ok":false,"error_code":500,"description":"Bad Request: rich block type \"detachd_unknown_probe\" is not supported"}"#;
const TOKEN_INVALID: &str = r#"{"ok":false,"error_code":500,"description":"rpc error: code = Code(400) desc = TOKEN_INVALID"}"#;
/// Standard Telegram's wording for an HTML parse failure.
const CANT_PARSE: &str = r#"{"ok":false,"error_code":400,"description":"Bad Request: can't parse entities: Can't find end tag corresponding to start tag \"b\""}"#;

fn accepted(message_id: u64) -> Reply {
    reply(
        200,
        &format!(r#"{{"ok":true,"result":{{"message_id":{message_id}}}}}"#),
    )
}

#[tokio::test]
async fn blank_content_is_sent_in_every_format_as_one_message() {
    for source in [
        ">",
        "---\n\ntext",
        "```\n```",
        "&nbsp;\n\nreal content",
        "- \n- ",
    ] {
        for format in [Format::Auto, Format::Rich, Format::Html, Format::Plain] {
            let mock = Mock::start(sending(|| accepted(7)));
            let provider = connected_with(&mock, format).await;

            let ids = send(&provider, &conversation(), &markdown(source))
                .await
                .unwrap();

            assert_eq!(ids.len(), 1, "{source:?} in {format:?}");
            let sends: Vec<String> = mock
                .requests()
                .into_iter()
                .filter(|(path, _)| {
                    path.ends_with("/sendMessage") || path.ends_with("/sendRichMessage")
                })
                .map(|(_, body)| body)
                .collect();
            assert_eq!(sends.len(), 1, "{source:?} in {format:?}");
            if source == ">" {
                // HTML escapes the marker, so either spelling shows it.
                assert!(
                    sends[0].contains('>') || sends[0].contains("&gt;"),
                    "{format:?}: {}",
                    sends[0]
                );
            }
        }
    }
}

#[tokio::test]
async fn an_unsupported_rich_format_falls_back_to_html_and_stays_there() {
    let sent_as_text = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&sent_as_text);
    let mock = Mock::start(move |path, _| {
        if path.ends_with("/sendRichMessage") {
            reply(200, RICH_UNSUPPORTED)
        } else if path.ends_with("/sendMessage") {
            let id = counter.fetch_add(1, Ordering::SeqCst) as u64 + 1;
            accepted(id)
        } else {
            healthy(path)
        }
    });
    let provider = connected(&mock).await;

    let ids = send(&provider, &conversation(), &markdown(&"word ".repeat(1500)))
        .await
        .unwrap();

    assert!(ids.len() > 1, "expected parts, got {}", ids.len());
    // Only the first part tried rich; the rest start in html.
    assert_eq!(mock.count("/sendRichMessage"), 1);
    assert_eq!(mock.count("/sendMessage"), ids.len());
    assert_eq!(mock.last_body("/sendMessage")["parse_mode"], "HTML");
}

#[tokio::test]
async fn an_explicit_html_format_refused_by_telegram_is_rejected_not_retried_as_plain() {
    let mock = Mock::start(sending(|| reply(200, CANT_PARSE)));
    let provider = connected_with(&mock, Format::Html).await;

    let error = send(&provider, &conversation(), &markdown("**open"))
        .await
        .unwrap_err();

    assert_eq!(kind(&error), "rejected", "{error}");
    assert_eq!(mock.count("/sendMessage"), 1);
    assert_eq!(mock.count("/sendRichMessage"), 0);
}

#[tokio::test]
async fn a_refused_token_pauses_without_trying_another_format() {
    let mock = Mock::start(sending(|| reply(200, TOKEN_INVALID)));
    let provider = connected(&mock).await;

    let error = send(&provider, &conversation(), &markdown("hello"))
        .await
        .unwrap_err();

    assert_eq!(kind(&error), "paused", "{error}");
    assert_redacted(&error);
    assert_eq!(mock.count("/sendMessage"), 0);
}

#[tokio::test]
async fn an_accepted_part_is_never_sent_again_after_a_later_failure() {
    let rich_calls = Arc::new(AtomicUsize::new(0));
    let calls = Arc::clone(&rich_calls);
    let mock = Mock::start(move |path, _| {
        if path.ends_with("/sendRichMessage") {
            // The second call fails transiently; every other call is accepted.
            match calls.fetch_add(1, Ordering::SeqCst) {
                1 => reply(
                    500,
                    r#"{"ok":false,"error_code":500,"description":"Internal"}"#,
                ),
                call => accepted(call as u64 + 1),
            }
        } else {
            healthy(path)
        }
    });
    let provider = connected(&mock).await;
    let plan = provider
        .plan(&markdown(&"word ".repeat(9000)))
        .expect("the fixture fits");

    let mut first_run = Vec::new();
    let (position, first) = deliver(
        &provider,
        &conversation(),
        &plan,
        provider.start(&plan),
        |step| {
            if let Ok(sent) = &step.outcome {
                first_run.push(sent.message_id.clone());
            }
        },
    )
    .await;
    assert!(
        matches!(first, Err(DeliveryError::Transient { .. })),
        "{first:?}"
    );

    // The position is kept as text, as a restart would keep it.
    let restored = Cursor::from_stored(position.as_stored().to_owned());
    let mut second_run = Vec::new();
    let (_, second) = deliver(&provider, &conversation(), &plan, restored, |step| {
        if let Ok(sent) = &step.outcome {
            second_run.push(sent.message_id.clone());
        }
    })
    .await;

    assert!(second.is_ok(), "{second:?}");
    assert_eq!(first_run.len(), 1);
    // One accepted part, one failed attempt, then each remaining part once.
    assert_eq!(mock.count("/sendRichMessage"), 2 + second_run.len());
}

#[tokio::test]
async fn a_refusal_after_accepted_parts_continues_in_html_without_resending_them() {
    let rich_calls = Arc::new(AtomicUsize::new(0));
    let rich_counter = Arc::clone(&rich_calls);
    let html_calls = Arc::new(AtomicUsize::new(0));
    let html_counter = Arc::clone(&html_calls);
    let mock = Mock::start(move |path, _| {
        if path.ends_with("/sendRichMessage") {
            // The first two parts are accepted; rich is refused from the third on.
            match rich_counter.fetch_add(1, Ordering::SeqCst) {
                call @ 0..=1 => accepted(call as u64 + 1),
                _ => reply(200, RICH_UNSUPPORTED),
            }
        } else if path.ends_with("/sendMessage") {
            accepted(100 + html_counter.fetch_add(1, Ordering::SeqCst) as u64)
        } else {
            healthy(path)
        }
    });
    let provider = connected(&mock).await;
    // About 130 KB: several rich messages, then html messages for the rest.
    let text: String = (0..20_000).map(|i| format!("w{i} ")).collect();

    let ids = send(&provider, &conversation(), &markdown(&text))
        .await
        .unwrap();

    assert!(
        ids.len() >= 4,
        "expected several messages, got {}",
        ids.len()
    );
    // Rich was tried for the two accepted messages and the refused third; the rest are html.
    assert_eq!(mock.count("/sendRichMessage"), 3);
    assert_eq!(mock.count("/sendMessage"), ids.len() - 2);
    // The accepted rich messages and then the html messages, in order, hold every
    // word exactly once: nothing accepted is sent again, and html starts where rich stopped.
    let accepted_rich: Vec<String> = bodies_at(&mock, "/sendRichMessage")
        .into_iter()
        .take(2)
        .collect();
    let mut sent = numbered_words(&accepted_rich);
    sent.extend(numbered_words(&bodies_at(&mock, "/sendMessage")));
    assert_eq!(sent, (0..20_000).collect::<Vec<u64>>());
}

#[tokio::test]
async fn a_restored_position_resumes_at_the_next_unit_in_the_fallback_format() {
    let html_calls = Arc::new(AtomicUsize::new(0));
    let html_counter = Arc::clone(&html_calls);
    let rich_calls = Arc::new(AtomicUsize::new(0));
    let rich_counter = Arc::clone(&rich_calls);
    let mock = Mock::start(move |path, _| {
        if path.ends_with("/sendRichMessage") {
            match rich_counter.fetch_add(1, Ordering::SeqCst) {
                call @ 0..=1 => accepted(call as u64 + 1),
                _ => reply(200, RICH_UNSUPPORTED),
            }
        } else if path.ends_with("/sendMessage") {
            // The first html attempt fails transiently; the rest are accepted.
            match html_counter.fetch_add(1, Ordering::SeqCst) {
                0 => reply(
                    500,
                    r#"{"ok":false,"error_code":500,"description":"Internal"}"#,
                ),
                call => accepted(100 + call as u64),
            }
        } else {
            healthy(path)
        }
    });
    let provider = connected(&mock).await;
    let text: String = (0..20_000).map(|i| format!("w{i} ")).collect();
    let plan = provider.plan(&markdown(&text)).expect("fits");

    let (position, first) = deliver(
        &provider,
        &conversation(),
        &plan,
        provider.start(&plan),
        |_| {},
    )
    .await;
    assert!(
        matches!(first, Err(DeliveryError::Transient { .. })),
        "{first:?}"
    );
    assert_eq!(mock.count("/sendRichMessage"), 3);

    // Stored as text and restored, the position resumes at the unit whose html
    // attempt failed, in html, and never tries rich again.
    let restored = Cursor::from_stored(position.as_stored().to_owned());
    let (_, second) = deliver(&provider, &conversation(), &plan, restored, |_| {}).await;
    assert!(second.is_ok(), "{second:?}");
    assert_eq!(mock.count("/sendRichMessage"), 3);
    assert_eq!(mock.last_body("/sendMessage")["parse_mode"], "HTML");

    // The failed html body was not accepted, so it is left out. Everything else,
    // rich then html, holds each word exactly once.
    let accepted_rich: Vec<String> = bodies_at(&mock, "/sendRichMessage")
        .into_iter()
        .take(2)
        .collect();
    let mut sent = numbered_words(&accepted_rich);
    sent.extend(numbered_words(
        &bodies_at(&mock, "/sendMessage")
            .into_iter()
            .skip(1)
            .collect::<Vec<_>>(),
    ));
    assert_eq!(sent, (0..20_000).collect::<Vec<u64>>());
}

#[tokio::test]
async fn a_failure_after_a_fallback_resumes_in_the_fallback_format() {
    let html_calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&html_calls);
    let mock = Mock::start(move |path, _| {
        if path.ends_with("/sendRichMessage") {
            reply(200, RICH_UNSUPPORTED)
        } else if path.ends_with("/sendMessage") {
            match counter.fetch_add(1, Ordering::SeqCst) {
                0 => reply(
                    500,
                    r#"{"ok":false,"error_code":500,"description":"Internal"}"#,
                ),
                call => accepted(call as u64 + 1),
            }
        } else {
            healthy(path)
        }
    });
    let provider = connected(&mock).await;
    let plan = provider.plan(&markdown("short text")).expect("fits");

    let (position, first) = deliver(
        &provider,
        &conversation(),
        &plan,
        provider.start(&plan),
        |_| {},
    )
    .await;
    assert!(
        matches!(first, Err(DeliveryError::Transient { .. })),
        "{first:?}"
    );
    assert_eq!(mock.count("/sendRichMessage"), 1);

    // Restored from its stored text, the position resumes in html: the fallback
    // is not undone by the failure.
    let restored = Cursor::from_stored(position.as_stored().to_owned());
    let (_, second) = deliver(&provider, &conversation(), &plan, restored, |_| {}).await;

    assert!(second.is_ok(), "{second:?}");
    assert_eq!(mock.count("/sendRichMessage"), 1);
    assert_eq!(mock.count("/sendMessage"), 2);
    assert_eq!(mock.last_body("/sendMessage")["parse_mode"], "HTML");
}

#[tokio::test]
async fn a_position_with_another_version_or_past_the_end_is_refused_without_sending() {
    let mock = Mock::start(sending(|| {
        reply(200, r#"{"ok":true,"result":{"message_id":7}}"#)
    }));
    let provider = connected(&mock).await;
    let plan = provider.plan(&markdown("one")).expect("fits");
    let conversation = conversation();
    let valid: Value = serde_json::from_str(provider.start(&plan).as_stored()).unwrap();

    let mut other_version = valid.clone();
    other_version["version"] = serde_json::json!(1);
    let mut past_the_end = valid.clone();
    past_the_end["next"] = serde_json::json!(99);
    for stored in [other_version, past_the_end] {
        let cursor = Cursor::from_stored(stored.to_string());
        let step = provider.send_next(&conversation, &plan, &cursor).await;
        assert!(
            matches!(step.outcome, Err(DeliveryError::Stale { .. })),
            "{:?}",
            step.outcome
        );
    }
    assert_eq!(
        mock.count("/sendRichMessage") + mock.count("/sendMessage"),
        0
    );
}

#[tokio::test]
async fn a_position_for_other_content_settings_or_text_is_refused_without_sending() {
    let mock = Mock::start(sending(|| {
        reply(200, r#"{"ok":true,"result":{"message_id":7}}"#)
    }));
    let provider = connected(&mock).await;
    let short = provider.plan(&markdown("one")).expect("fits");
    let long = provider
        .plan(&markdown(&"word ".repeat(1500)))
        .expect("fits");
    let cursor = provider.start(&short);
    let conversation = conversation();

    // A position from different content.
    let step = provider.send_next(&conversation, &long, &cursor).await;
    assert!(
        matches!(step.outcome, Err(DeliveryError::Stale { .. })),
        "{:?}",
        step.outcome
    );

    // Text that is not a position.
    let garbage = Cursor::from_stored("not a position".to_owned());
    assert!(!provider.is_complete(&short, &garbage));
    let step = provider.send_next(&conversation, &short, &garbage).await;
    assert!(
        matches!(step.outcome, Err(DeliveryError::Stale { .. })),
        "{:?}",
        step.outcome
    );

    // A position from another format setting.
    let plain = connected_with(&mock, Format::Plain).await;
    let plain_plan = plain.plan(&markdown("one")).expect("fits");
    let step = plain.send_next(&conversation, &plain_plan, &cursor).await;
    assert!(
        matches!(step.outcome, Err(DeliveryError::Stale { .. })),
        "{:?}",
        step.outcome
    );

    assert_eq!(
        mock.count("/sendRichMessage") + mock.count("/sendMessage"),
        0
    );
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

    #[test]
    fn a_bot_mismatch_is_shown_without_the_bot_ids_or_the_token() {
        let reason = ConnectError::BotMismatch {
            token_bot: 123_456,
            reported_bot: 123,
        }
        .status_reason();
        assert!(!reason.is_empty());
        assert!(!reason.chars().any(|c| c.is_ascii_digit()), "{reason}");
    }

    #[test]
    fn a_failed_request_is_shown_with_its_fixed_reason() {
        let reason = ConnectError::Identity(DeliveryError::Transient {
            reason: "could not connect to the API address".to_owned(),
        })
        .status_reason();
        assert_eq!(
            reason,
            "cannot reach the bot: temporary delivery failure: could not connect to the API address"
        );
    }
}

#[tokio::test]
async fn fetch_asks_from_the_offset_for_messages_only_and_maps_the_owner_message() {
    let mock = Mock::start(|path, _body| {
        if path.ends_with("/getUpdates") {
            reply(
                200,
                r#"{"ok":true,"result":[{"update_id":5,"message":{"message_id":3,"from":{"id":42,"is_bot":false},"chat":{"id":42,"type":"private"},"text":"hi"}}]}"#,
            )
        } else {
            healthy(path)
        }
    });
    let provider = connected(&mock).await;

    let updates = provider
        .fetch(5, std::time::Duration::ZERO, 10)
        .await
        .unwrap();

    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].id, 5);
    let body = mock.last_body("/getUpdates");
    assert_eq!(body["offset"], 5);
    assert_eq!(body["timeout"], 0);
    assert_eq!(body["limit"], 10);
    assert_eq!(body["allowed_updates"], serde_json::json!(["message"]));
}

#[tokio::test]
async fn a_rate_limited_poll_reports_the_retry_after_time() {
    let mock = Mock::start(|path, _body| {
        if path.ends_with("/getUpdates") {
            reply(429, RATE_LIMITED)
        } else {
            healthy(path)
        }
    });
    let provider = connected(&mock).await;

    let error = provider
        .fetch(0, std::time::Duration::ZERO, 10)
        .await
        .unwrap_err();

    assert!(
        matches!(&error, DeliveryError::RateLimited { retry_after: Some(after) } if *after == std::time::Duration::from_secs(3)),
        "{error:?}"
    );
}

#[tokio::test]
async fn an_unreadable_update_batch_is_a_transient_failure_that_is_never_confirmed() {
    let mock = Mock::start(|path, _body| {
        if path.ends_with("/getUpdates") {
            reply(200, r#"{"ok":true,"result":{"not":"a list"}}"#)
        } else {
            healthy(path)
        }
    });
    let provider = connected(&mock).await;

    let error = provider
        .fetch(0, std::time::Duration::ZERO, 10)
        .await
        .unwrap_err();

    assert_eq!(kind(&error), "transient");
}
