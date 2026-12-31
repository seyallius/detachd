//! Bot commands and the replies that inbound messages get. Pure: no storage and
//! no provider, so the same text is sent whatever the messaging service is.

/// The longest prompt accepted, in bytes. Telegram accepts at most 4096 characters
/// in one text message, so a longer prompt is not expected; the bound keeps storage
/// bounded if one arrives anyway.
pub const MAX_PROMPT_BYTES: usize = 16 * 1024;

/// The most projects `/projects` lists. The rest are counted, not named.
pub const MAX_LISTED_PROJECTS: usize = 50;

/// A command sent to the bot. Text after the command word is kept as given, except
/// for surrounding whitespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command<'a> {
    Help,
    Projects,
    /// Starts a new session in `project` with `prompt` as its first prompt.
    New {
        project: &'a str,
        prompt: &'a str,
    },
    /// `/new` without a project name or without a prompt.
    NewUsage,
    /// Any other command word.
    Unknown,
}

/// Reads a command from a message that starts with a slash. Returns `None` for
/// ordinary text, which is routed by the message it replies to instead.
pub fn parse_command(text: &str) -> Option<Command<'_>> {
    let rest = text.trim_start().strip_prefix('/')?;
    let (word, args) = match rest.find(char::is_whitespace) {
        Some(index) => (&rest[..index], rest[index..].trim()),
        None => (rest, ""),
    };
    // Telegram appends the bot's name in groups. Only private chats are supported,
    // but the suffix is still removed so the same command works.
    let word = word.split('@').next().unwrap_or_default();
    Some(match word {
        "start" | "help" => Command::Help,
        "projects" => Command::Projects,
        "new" => match args.split_once(char::is_whitespace) {
            Some((project, prompt)) if !prompt.trim().is_empty() => Command::New {
                project,
                prompt: prompt.trim(),
            },
            _ => Command::NewUsage,
        },
        _ => Command::Unknown,
    })
}

/// A reply sent to the owner. The text comes from [`Reply::text`], so every reply
/// has one fixed wording.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    Help,
    /// Project names with whether each is enabled, at most `MAX_LISTED_PROJECTS`,
    /// and how many projects were left out of the list.
    Projects {
        listed: Vec<(String, bool)>,
        omitted: usize,
    },
    UnknownCommand,
    NewUsage,
    UnknownProject,
    ProjectDisabled {
        project: String,
    },
    /// A message that is not a text prompt, such as a photo.
    Unsupported,
    /// A plain message that does not reply to any message of a session.
    NoReference,
    /// A reply to a message that no session owns, so the prompt cannot be routed.
    UnknownReference,
    TooLong,
    /// The whole queue is full.
    QueueFull,
    /// The session's own queue is full.
    SessionFull {
        project: String,
    },
    /// The prompt was queued. `ahead` counts the prompts of its session that run
    /// before it.
    Queued {
        project: String,
        ahead: i64,
    },
    /// A new session was started with the prompt queued as its first.
    Started {
        project: String,
    },
}

impl Reply {
    /// The text of the reply. Never empty, and never contains a token or a path.
    pub fn text(&self) -> String {
        match self {
            Self::Help => concat!(
                "Reply to a message from a session to continue that session.\n",
                "/new PROJECT PROMPT starts a new session in an enabled project.\n",
                "/projects lists your projects.\n",
                "/help shows this message."
            )
            .to_owned(),
            Self::Projects { listed, omitted } => projects_text(listed, *omitted),
            Self::UnknownCommand => "Unknown command. Send /help for the list.".to_owned(),
            Self::NewUsage => {
                "Usage: /new PROJECT PROMPT, for example /new app Fix the failing test.".to_owned()
            }
            Self::UnknownProject => {
                "No project has that name. Send /projects for the list.".to_owned()
            }
            Self::ProjectDisabled { project } => format!(
                "Project {project} is disabled, so this prompt was not queued. Enable it, then send the prompt again."
            ),
            Self::Unsupported => {
                "Only text messages are supported. Send your prompt as text.".to_owned()
            }
            Self::NoReference => concat!(
                "Reply to a message from a session to continue it, or start one with ",
                "/new PROJECT PROMPT. Send /help for the list."
            )
            .to_owned(),
            Self::UnknownReference => concat!(
                "That message is not linked to a session, so the prompt was not sent. ",
                "Reply to a message from a session, or start one with /new PROJECT PROMPT."
            )
            .to_owned(),
            Self::TooLong => format!(
                "This message is longer than the {MAX_PROMPT_BYTES}-byte prompt limit, so it was not queued."
            ),
            Self::QueueFull => concat!(
                "The queue is full, so this prompt was not queued. ",
                "Try again once some prompts have finished."
            )
            .to_owned(),
            Self::SessionFull { project } => format!(
                "The queue for this session in project {project} is full, so this prompt was not queued. Try again once some prompts have finished."
            ),
            Self::Queued { project, ahead } => match ahead {
                0 => format!("Queued in project {project}. It will run next in this session."),
                1 => {
                    format!("Queued in project {project}. 1 prompt is ahead of it in this session.")
                }
                n => format!(
                    "Queued in project {project}. {n} prompts are ahead of it in this session."
                ),
            },
            Self::Started { project } => format!(
                "Started a new session in project {project}. Your prompt is queued and will run first."
            ),
        }
    }
}

fn projects_text(listed: &[(String, bool)], omitted: usize) -> String {
    if listed.is_empty() && omitted == 0 {
        return "No projects are registered on this machine.".to_owned();
    }
    let mut text = String::from("Projects:");
    for (name, enabled) in listed {
        let state = if *enabled { "enabled" } else { "disabled" };
        text.push_str(&format!("\n- {name} ({state})"));
    }
    if omitted > 0 {
        text.push_str(&format!("\n...and {omitted} more."));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_and_start_are_the_help_command_with_or_without_the_bot_name() {
        assert_eq!(parse_command("/help"), Some(Command::Help));
        assert_eq!(parse_command("/start"), Some(Command::Help));
        assert_eq!(parse_command("/help@detachd_bot"), Some(Command::Help));
        assert_eq!(parse_command("  /projects"), Some(Command::Projects));
    }

    #[test]
    fn new_takes_the_project_name_and_the_rest_as_the_prompt() {
        assert_eq!(
            parse_command("/new app Fix the failing test"),
            Some(Command::New {
                project: "app",
                prompt: "Fix the failing test",
            })
        );
        assert_eq!(
            parse_command("/new@detachd_bot app line one\nline two"),
            Some(Command::New {
                project: "app",
                prompt: "line one\nline two",
            })
        );
    }

    #[test]
    fn new_without_a_project_or_prompt_is_a_usage_error() {
        assert_eq!(parse_command("/new"), Some(Command::NewUsage));
        assert_eq!(parse_command("/new app"), Some(Command::NewUsage));
        assert_eq!(parse_command("/new app   "), Some(Command::NewUsage));
    }

    #[test]
    fn other_slash_words_are_unknown_and_plain_text_is_not_a_command() {
        assert_eq!(parse_command("/frobnicate now"), Some(Command::Unknown));
        assert_eq!(parse_command("/ alone"), Some(Command::Unknown));
        assert_eq!(parse_command("fix the test"), None);
        assert_eq!(parse_command("a / in the middle"), None);
    }

    #[test]
    fn every_reply_has_text() {
        let replies = [
            Reply::Help,
            Reply::Projects {
                listed: vec![],
                omitted: 0,
            },
            Reply::UnknownCommand,
            Reply::NewUsage,
            Reply::UnknownProject,
            Reply::ProjectDisabled {
                project: "app".to_owned(),
            },
            Reply::Unsupported,
            Reply::NoReference,
            Reply::UnknownReference,
            Reply::TooLong,
            Reply::QueueFull,
            Reply::SessionFull {
                project: "app".to_owned(),
            },
            Reply::Queued {
                project: "app".to_owned(),
                ahead: 2,
            },
            Reply::Started {
                project: "app".to_owned(),
            },
        ];
        for reply in replies {
            assert!(!reply.text().trim().is_empty(), "{reply:?}");
        }
    }

    #[test]
    fn the_project_list_names_each_project_and_counts_the_rest() {
        let text = Reply::Projects {
            listed: vec![("app".to_owned(), true), ("docs".to_owned(), false)],
            omitted: 3,
        }
        .text();

        assert_eq!(
            text,
            "Projects:\n- app (enabled)\n- docs (disabled)\n...and 3 more."
        );
    }

    #[test]
    fn queue_position_is_stated_in_words_for_the_next_prompt_and_for_a_queue() {
        let next = Reply::Queued {
            project: "app".to_owned(),
            ahead: 0,
        }
        .text();
        let behind = Reply::Queued {
            project: "app".to_owned(),
            ahead: 3,
        }
        .text();

        assert!(next.contains("run next"), "{next}");
        assert!(behind.contains("3 prompts are ahead"), "{behind}");
    }
}
