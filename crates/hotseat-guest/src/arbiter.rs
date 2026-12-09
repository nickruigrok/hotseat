//! The takeover arbiter: the one place that decides who drives a Seat.
//!
//! Hot-path checks are a single atomic load. Mode changes and mutating
//! agent actions take the same lock, so a takeover never lands in the
//! middle of an agent's click or keystroke: `set_mode` waits for the
//! in-flight action to finish, and every action after it sees the new mode.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Mutex, PoisonError};

use hotseat_proto::{ControlAction, SeatEvent, SeatMode};
use thiserror::Error;

/// Why an agent action was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ArbiterError {
    /// A person drives the Seat.
    #[error("seat_in_human_mode")]
    SeatInHumanMode,
    /// The Seat is read-only.
    #[error("seat_in_observe_mode")]
    SeatInObserveMode,
}

impl ArbiterError {
    /// The error code the API returns (`409 Conflict`).
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::SeatInHumanMode => "seat_in_human_mode",
            Self::SeatInObserveMode => "seat_in_observe_mode",
        }
    }
}

/// A mode change that happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModeTransition {
    /// The previous mode.
    pub from: SeatMode,
    /// The new mode.
    pub to: SeatMode,
    /// Who switched it.
    pub actor_id: String,
    /// What the person left for the agent on hand back.
    pub note: Option<String>,
}

impl ModeTransition {
    /// The `mode_changed` event to publish.
    #[must_use]
    pub fn into_event(self) -> SeatEvent {
        SeatEvent::ModeChanged {
            from: self.from,
            to: self.to,
            actor_id: self.actor_id,
            note: self.note,
        }
    }
}

/// Who drives the Seat, enforced atomically.
#[derive(Debug)]
pub struct Arbiter {
    mode: AtomicU8,
    /// Serializes mode changes with mutating agent actions.
    gate: Mutex<()>,
}

impl Default for Arbiter {
    fn default() -> Self {
        Self::new(SeatMode::default())
    }
}

impl Arbiter {
    /// An arbiter starting in `mode`.
    #[must_use]
    pub const fn new(mode: SeatMode) -> Self {
        Self {
            mode: AtomicU8::new(encode(mode)),
            gate: Mutex::new(()),
        }
    }

    /// Who drives now.
    #[must_use]
    pub fn mode(&self) -> SeatMode {
        decode(self.mode.load(Ordering::Acquire))
    }

    /// Whether viewer input reaches the desktop: only while a person
    /// drives.
    #[must_use]
    pub fn accepts_viewer_input(&self) -> bool {
        self.mode() == SeatMode::Human
    }

    /// Whether the agent may run `action` now. Reading the screen, the
    /// accessibility tree, the window list or the clipboard, waiting, and
    /// asking for a person, are allowed in every mode.
    ///
    /// # Errors
    ///
    /// [`ArbiterError::SeatInHumanMode`] or
    /// [`ArbiterError::SeatInObserveMode`] for an action that changes the
    /// desktop while the agent doesn't drive.
    pub fn check_agent_action(&self, action: &ControlAction) -> Result<(), ArbiterError> {
        if is_read_only(action) {
            return Ok(());
        }
        match self.mode() {
            SeatMode::Agent => Ok(()),
            SeatMode::Human => Err(ArbiterError::SeatInHumanMode),
            SeatMode::Observe => Err(ArbiterError::SeatInObserveMode),
        }
    }

    /// Runs the agent's `action` through `run` if the agent may, holding
    /// the takeover lock for a mutating action so a mode change waits for
    /// it. Read-only actions run without the lock.
    ///
    /// `run` must not call [`Arbiter::set_mode`] for a mutating action:
    /// the lock is not reentrant.
    ///
    /// # Errors
    ///
    /// As [`Arbiter::check_agent_action`]; `run` is not called then.
    pub fn dispatch_agent_action<T>(
        &self,
        action: &ControlAction,
        run: impl FnOnce() -> T,
    ) -> Result<T, ArbiterError> {
        if is_read_only(action) {
            return Ok(run());
        }
        let _gate = self.gate.lock().unwrap_or_else(PoisonError::into_inner);
        self.check_agent_action(action)?;
        Ok(run())
    }

    /// Switches to `to`, after any in-flight mutating agent action. Returns
    /// the transition, or `None` when the Seat was already in `to`.
    pub fn set_mode(
        &self,
        to: SeatMode,
        actor_id: impl Into<String>,
        note: Option<String>,
    ) -> Option<ModeTransition> {
        let _gate = self.gate.lock().unwrap_or_else(PoisonError::into_inner);
        let from = decode(self.mode.swap(encode(to), Ordering::AcqRel));
        (from != to).then(|| ModeTransition {
            from,
            to,
            actor_id: actor_id.into(),
            note,
        })
    }

    /// The agent asks for a person: the Seat switches to
    /// [`SeatMode::Human`] if the agent drives, and stays there if a person
    /// already does. Returns the transition, or `None` when nothing
    /// changed.
    ///
    /// # Errors
    ///
    /// [`ArbiterError::SeatInObserveMode`] when the Seat is read-only:
    /// nobody drives it, and the agent can't hand it to anyone.
    pub fn request_human(
        &self,
        actor_id: impl Into<String>,
        note: Option<String>,
    ) -> Result<Option<ModeTransition>, ArbiterError> {
        let _gate = self.gate.lock().unwrap_or_else(PoisonError::into_inner);
        match self.mode() {
            SeatMode::Agent => {
                self.mode.store(encode(SeatMode::Human), Ordering::Release);
                Ok(Some(ModeTransition {
                    from: SeatMode::Agent,
                    to: SeatMode::Human,
                    actor_id: actor_id.into(),
                    note,
                }))
            }
            SeatMode::Human => Ok(None),
            SeatMode::Observe => Err(ArbiterError::SeatInObserveMode),
        }
    }
}

/// Actions that don't change the desktop.
const fn is_read_only(action: &ControlAction) -> bool {
    matches!(
        action,
        ControlAction::Screenshot
            | ControlAction::A11yTree { .. }
            | ControlAction::Wait { .. }
            | ControlAction::Windows
            | ControlAction::ClipboardGet
            | ControlAction::RequestHuman { .. }
    )
}

const fn encode(mode: SeatMode) -> u8 {
    match mode {
        SeatMode::Agent => 0,
        SeatMode::Human => 1,
        SeatMode::Observe => 2,
    }
}

const fn decode(value: u8) -> SeatMode {
    match value {
        0 => SeatMode::Agent,
        1 => SeatMode::Human,
        _ => SeatMode::Observe,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::thread;
    use std::time::Duration;

    use hotseat_proto::{SecretString, WaitMs};

    use super::*;

    fn click() -> ControlAction {
        ControlAction::Type {
            text: "x".to_owned(),
            expected_window_id: None,
        }
    }

    #[test]
    fn mutating_actions_follow_the_mode_and_reads_always_pass() {
        let arbiter = Arbiter::default();
        assert_eq!(arbiter.check_agent_action(&click()), Ok(()));
        assert!(!arbiter.accepts_viewer_input());

        arbiter.set_mode(SeatMode::Human, "person", None);
        assert_eq!(
            arbiter.dispatch_agent_action(&click(), || ()),
            Err(ArbiterError::SeatInHumanMode)
        );
        assert_eq!(
            ArbiterError::SeatInHumanMode.to_string(),
            "seat_in_human_mode"
        );
        assert!(arbiter.accepts_viewer_input());

        arbiter.set_mode(SeatMode::Observe, "host", None);
        assert_eq!(
            arbiter.check_agent_action(&click()),
            Err(ArbiterError::SeatInObserveMode)
        );
        assert!(!arbiter.accepts_viewer_input());

        let secret = ControlAction::TypeSecret {
            secret: SecretString::new("hunter2"),
            expected_window_id: None,
        };
        assert_eq!(
            arbiter.check_agent_action(&secret),
            Err(ArbiterError::SeatInObserveMode)
        );
        arbiter.set_mode(SeatMode::Human, "person", None);
        assert_eq!(
            arbiter.check_agent_action(&secret),
            Err(ArbiterError::SeatInHumanMode)
        );

        for read in [
            ControlAction::Screenshot,
            ControlAction::A11yTree {
                window_id: None,
                max_depth: None,
                roles: None,
            },
            ControlAction::Wait {
                ms: WaitMs::try_from(1).expect("valid"),
            },
            ControlAction::Windows,
            ControlAction::ClipboardGet,
            ControlAction::RequestHuman {
                reason: "captcha".to_owned(),
            },
        ] {
            assert_eq!(arbiter.dispatch_agent_action(&read, || 7), Ok(7));
        }
    }

    #[test]
    fn a_transition_becomes_a_mode_changed_event_once() {
        let arbiter = Arbiter::default();
        let transition = arbiter
            .set_mode(SeatMode::Human, "user_1", None)
            .expect("mode changed");
        assert_eq!(
            arbiter.set_mode(SeatMode::Human, "user_1", None),
            None,
            "no event when nothing changed"
        );
        let back = arbiter
            .set_mode(SeatMode::Agent, "user_1", Some("logged in".to_owned()))
            .expect("mode changed");
        assert_eq!(
            transition.into_event(),
            SeatEvent::ModeChanged {
                from: SeatMode::Agent,
                to: SeatMode::Human,
                actor_id: "user_1".to_owned(),
                note: None,
            }
        );
        assert_eq!(
            back.into_event(),
            SeatEvent::ModeChanged {
                from: SeatMode::Human,
                to: SeatMode::Agent,
                actor_id: "user_1".to_owned(),
                note: Some("logged in".to_owned()),
            }
        );
    }

    #[test]
    fn only_a_driving_agent_hands_over_to_a_person() {
        let arbiter = Arbiter::default();
        let transition = arbiter
            .request_human("agent", None)
            .expect("allowed")
            .expect("mode changed");
        assert_eq!(
            (transition.from, transition.to),
            (SeatMode::Agent, SeatMode::Human)
        );
        assert_eq!(arbiter.request_human("agent", None), Ok(None));
        assert_eq!(arbiter.mode(), SeatMode::Human);

        arbiter.set_mode(SeatMode::Observe, "host", None);
        assert_eq!(
            arbiter.request_human("agent", None),
            Err(ArbiterError::SeatInObserveMode)
        );
        assert_eq!(arbiter.mode(), SeatMode::Observe);
    }

    /// Agents hammer the Seat from several threads while a person takes
    /// over. No action may run while the person drives, and once
    /// `set_mode` returns, every later action is refused.
    #[test]
    fn takeover_never_interleaves_with_an_agent_action() {
        let arbiter = Arc::new(Arbiter::default());
        let taken_over = Arc::new(AtomicBool::new(false));
        let violations = Arc::new(AtomicUsize::new(0));
        let ran = Arc::new(AtomicUsize::new(0));

        let agents: Vec<_> = (0..4)
            .map(|_| {
                let arbiter = Arc::clone(&arbiter);
                let taken_over = Arc::clone(&taken_over);
                let violations = Arc::clone(&violations);
                let ran = Arc::clone(&ran);
                thread::spawn(move || {
                    let mut refused = 0;
                    while refused < 100 {
                        let result = arbiter.dispatch_agent_action(&click(), || {
                            if taken_over.load(Ordering::SeqCst)
                                || arbiter.mode() != SeatMode::Agent
                            {
                                violations.fetch_add(1, Ordering::SeqCst);
                            }
                            ran.fetch_add(1, Ordering::SeqCst);
                            // Hold the action open so the takeover races it.
                            thread::sleep(Duration::from_micros(50));
                        });
                        if result == Err(ArbiterError::SeatInHumanMode) {
                            refused += 1;
                        }
                    }
                })
            })
            .collect();

        while ran.load(Ordering::SeqCst) < 20 {
            thread::yield_now();
        }
        let transition = arbiter.set_mode(SeatMode::Human, "person", None);
        taken_over.store(true, Ordering::SeqCst);
        assert!(transition.is_some());

        for agent in agents {
            agent.join().expect("agent thread");
        }
        assert_eq!(violations.load(Ordering::SeqCst), 0);
    }
}
