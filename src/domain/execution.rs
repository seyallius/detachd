use std::{fmt, str::FromStr};

use super::{DomainError, ExecutionId, SessionId};

/// Lifecycle of one prompt execution (Architecture §4). Independent of
/// notification delivery state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExecutionState {
    Queued,
    /// Reserved for a run whose process identity is not yet known. A crash here
    /// means the process may or may not have started, so it is uncertain.
    Claimed,
    Running,
    Completed,
    Failed,
    Cancelled,
    /// The outcome is unknown, e.g. the daemon crashed mid-run. Never replayed
    /// automatically. The owner resolves it to `Completed` or `Failed`, and until
    /// then it blocks its session.
    Uncertain,
}

impl ExecutionState {
    pub const ALL: [Self; 7] = [
        Self::Queued,
        Self::Claimed,
        Self::Running,
        Self::Completed,
        Self::Failed,
        Self::Cancelled,
        Self::Uncertain,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Claimed => "claimed",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Uncertain => "uncertain",
        }
    }

    /// Whether the state diagram has an edge from `self` to `next`.
    pub fn can_transition_to(&self, next: Self) -> bool {
        use ExecutionState::{Cancelled, Claimed, Completed, Failed, Queued, Running, Uncertain};
        matches!(
            (*self, next),
            (Queued, Claimed | Cancelled)
                | (Claimed, Running | Failed | Cancelled | Uncertain)
                | (Running, Completed | Failed | Cancelled | Uncertain)
                | (Uncertain, Completed | Failed)
        )
    }

    /// Returns `next` if the move is allowed.
    pub fn transition(&self, next: Self) -> Result<Self, DomainError> {
        if self.can_transition_to(next) {
            Ok(next)
        } else {
            Err(DomainError::InvalidTransition {
                from: *self,
                to: next,
            })
        }
    }
}

impl fmt::Display for ExecutionState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ExecutionState {
    type Err = DomainError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|state| state.as_str() == s)
            .ok_or_else(|| DomainError::UnknownValue {
                what: "execution state",
                value: s.to_owned(),
            })
    }
}

/// One prompt run against a session. State changes only along valid
/// transitions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Execution {
    pub id: ExecutionId,
    pub session_id: SessionId,
    pub prompt: String,
    state: ExecutionState,
}

impl Execution {
    /// A newly accepted prompt, waiting its turn.
    pub fn queued(session_id: SessionId, prompt: impl Into<String>) -> Self {
        Self {
            id: ExecutionId::random(),
            session_id,
            prompt: prompt.into(),
            state: ExecutionState::Queued,
        }
    }

    pub fn state(&self) -> ExecutionState {
        self.state
    }

    /// Moves to `next`, leaving the state unchanged if the move is invalid.
    pub fn advance(&mut self, next: ExecutionState) -> Result<(), DomainError> {
        self.state = self.state.transition(next)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type S = ExecutionState;

    #[test]
    fn transition_table_matches_the_architecture_diagram() {
        let allowed = [
            (S::Queued, S::Claimed),
            (S::Queued, S::Cancelled),
            (S::Claimed, S::Running),
            (S::Claimed, S::Failed),
            (S::Claimed, S::Cancelled),
            (S::Claimed, S::Uncertain),
            (S::Running, S::Completed),
            (S::Running, S::Failed),
            (S::Running, S::Cancelled),
            (S::Running, S::Uncertain),
            (S::Uncertain, S::Completed),
            (S::Uncertain, S::Failed),
        ];
        for from in ExecutionState::ALL {
            for to in ExecutionState::ALL {
                assert_eq!(
                    from.can_transition_to(to),
                    allowed.contains(&(from, to)),
                    "{from} -> {to}"
                );
            }
        }
    }

    #[test]
    fn invalid_transition_is_reported() {
        let expected = DomainError::InvalidTransition {
            from: S::Completed,
            to: S::Running,
        };
        assert_eq!(S::Completed.transition(S::Running), Err(expected));
        assert_eq!(S::Queued.transition(S::Claimed), Ok(S::Claimed));
        assert!(S::Queued.transition(S::Running).is_err());
    }

    #[test]
    fn states_round_trip_through_text() {
        for state in ExecutionState::ALL {
            assert_eq!(state.as_str().parse::<ExecutionState>().unwrap(), state);
        }
        assert!("paused".parse::<ExecutionState>().is_err());
    }

    #[test]
    fn execution_starts_queued_and_advances_in_order() {
        let mut execution = Execution::queued(SessionId::random(), "hello");
        assert_eq!(execution.state(), S::Queued);
        execution.advance(S::Claimed).unwrap();
        execution.advance(S::Running).unwrap();
        execution.advance(S::Completed).unwrap();
        assert_eq!(execution.state(), S::Completed);
    }

    #[test]
    fn a_rejected_advance_leaves_the_state_untouched() {
        let mut execution = Execution::queued(SessionId::random(), "hello");
        assert!(execution.advance(S::Completed).is_err());
        assert_eq!(execution.state(), S::Queued);
    }
}
