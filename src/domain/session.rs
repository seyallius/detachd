use std::fmt;
use std::str::FromStr;

use super::{AbsolutePath, DomainError, NativeSessionId, ProjectId, SessionId};

/// A supported coding agent integration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AgentKind {
    Claude,
}

impl AgentKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Claude => "claude",
        }
    }
}

impl fmt::Display for AgentKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AgentKind {
    type Err = DomainError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "claude" => Ok(Self::Claude),
            _ => Err(DomainError::UnknownValue {
                what: "agent",
                value: s.to_owned(),
            }),
        }
    }
}

/// A native session identity. Native ids are only unique within their agent
/// integration, so the two always travel together.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct NativeSession {
    pub agent: AgentKind,
    pub id: NativeSessionId,
}

/// A native agent conversation, tied to one project and the directory it
/// actually ran in (which may be a descendant of the project directory).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub id: SessionId,
    pub project_id: ProjectId,
    pub native: NativeSession,
    pub working_dir: AbsolutePath,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_kind_round_trips_through_text() {
        assert_eq!(AgentKind::Claude.to_string(), "claude");
        assert_eq!("claude".parse::<AgentKind>().unwrap(), AgentKind::Claude);
    }

    #[test]
    fn unknown_agents_are_rejected() {
        let expected = DomainError::UnknownValue {
            what: "agent",
            value: "codex".to_owned(),
        };
        assert_eq!("codex".parse::<AgentKind>(), Err(expected));
    }
}
