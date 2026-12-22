use std::collections::HashSet;

use crate::adapter::Signal;

enum Phase {
    Forwarding,
    Holding { held: Vec<Vec<u8>> },
}

/// What the supervisor must do with the line it just fed in.
#[derive(Debug, PartialEq)]
pub enum Step {
    Forward(Vec<Vec<u8>>),
    Hold,
    Drop,
    /// `held` is every line withheld from the host so far, including the triggering one.
    Switch {
        held: Vec<Vec<u8>>,
        cause: Signal,
    },
}

/// Decides, line by line, what the host gets to see of the child's stdout.
pub struct Machine {
    phase: Phase,
    swallow: HashSet<String>,
}

impl Default for Machine {
    fn default() -> Self {
        Self::new()
    }
}

impl Machine {
    pub fn new() -> Self {
        Self {
            phase: Phase::Forwarding,
            swallow: HashSet::new(),
        }
    }

    /// Responses to these request ids answer replayed requests the host already got answers to.
    pub fn swallow(&mut self, request_ids: impl IntoIterator<Item = String>) {
        self.swallow.extend(request_ids);
    }

    pub fn step(&mut self, signal: Signal, line: Vec<u8>) -> Step {
        if let Signal::Response { id, .. } = &signal
            && self.swallow.remove(id)
        {
            return Step::Drop;
        }
        match std::mem::replace(&mut self.phase, Phase::Forwarding) {
            Phase::Forwarding => match signal {
                Signal::Rejected(_) => {
                    self.phase = Phase::Holding { held: vec![line] };
                    Step::Hold
                }
                Signal::LimitReached { .. }
                | Signal::ModelLimitReached { .. }
                | Signal::Disabled { .. } => Step::Switch {
                    held: vec![line],
                    cause: signal,
                },
                _ => Step::Forward(vec![line]),
            },
            Phase::Holding { mut held } => {
                held.push(line);
                match signal {
                    Signal::Rejected(_) => {
                        self.phase = Phase::Holding { held };
                        Step::Hold
                    }
                    Signal::LimitReached { .. }
                    | Signal::ModelLimitReached { .. }
                    | Signal::Disabled { .. } => Step::Switch {
                        held,
                        cause: signal,
                    },
                    _ => Step::Forward(held),
                }
            }
        }
    }

    /// Lines still withheld when the child's output ends.
    pub fn take_held(&mut self) -> Vec<Vec<u8>> {
        match std::mem::replace(&mut self.phase, Phase::Forwarding) {
            Phase::Forwarding => Vec::new(),
            Phase::Holding { held } => held,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::UsageUpdate;

    fn line(text: &str) -> Vec<u8> {
        text.as_bytes().to_vec()
    }

    fn rejected() -> Signal {
        Signal::Rejected(UsageUpdate::default())
    }

    fn limit() -> Signal {
        Signal::LimitReached {
            resets_at: Some(7),
            session: None,
        }
    }

    #[test]
    fn ordinary_lines_are_forwarded_at_once() {
        let mut machine = Machine::new();
        assert_eq!(
            machine.step(Signal::Pass, line("a")),
            Step::Forward(vec![line("a")])
        );
        assert_eq!(
            machine.step(Signal::Usage(UsageUpdate::default()), line("b")),
            Step::Forward(vec![line("b")])
        );
    }

    #[test]
    fn rejected_then_limit_switches_with_both_lines_held() {
        let mut machine = Machine::new();
        assert_eq!(machine.step(rejected(), line("r")), Step::Hold);
        assert_eq!(
            machine.step(limit(), line("l")),
            Step::Switch {
                held: vec![line("r"), line("l")],
                cause: limit()
            }
        );
        assert_eq!(
            machine.step(Signal::Pass, line("after")),
            Step::Forward(vec![line("after")])
        );
    }

    #[test]
    fn limit_without_a_rejected_event_still_switches() {
        let mut machine = Machine::new();
        assert_eq!(
            machine.step(limit(), line("l")),
            Step::Switch {
                held: vec![line("l")],
                cause: limit()
            }
        );
    }

    #[test]
    fn rejected_that_is_not_followed_by_a_limit_is_released_in_order() {
        let mut machine = Machine::new();
        assert_eq!(machine.step(rejected(), line("r")), Step::Hold);
        assert_eq!(
            machine.step(Signal::Pass, line("served")),
            Step::Forward(vec![line("r"), line("served")])
        );
        assert!(machine.take_held().is_empty());
    }

    #[test]
    fn several_rejected_events_are_held_together() {
        let mut machine = Machine::new();
        assert_eq!(machine.step(rejected(), line("r1")), Step::Hold);
        assert_eq!(machine.step(rejected(), line("r2")), Step::Hold);
        assert_eq!(
            machine.step(limit(), line("l")),
            Step::Switch {
                held: vec![line("r1"), line("r2"), line("l")],
                cause: limit()
            }
        );
    }

    #[test]
    fn output_ending_while_holding_releases_the_held_lines() {
        let mut machine = Machine::new();
        machine.step(rejected(), line("r"));
        assert_eq!(machine.take_held(), vec![line("r")]);
        assert!(machine.take_held().is_empty());
    }

    #[test]
    fn responses_to_replayed_requests_are_dropped_once() {
        let mut machine = Machine::new();
        machine.swallow(["init-1".to_owned()]);
        let response = || Signal::Response {
            id: "init-1".to_owned(),
            session: None,
            refused: false,
        };
        assert_eq!(machine.step(response(), line("x")), Step::Drop);
        assert_eq!(
            machine.step(response(), line("y")),
            Step::Forward(vec![line("y")])
        );
    }

    #[test]
    fn a_dropped_response_does_not_release_held_lines() {
        let mut machine = Machine::new();
        machine.swallow(["init-1".to_owned()]);
        machine.step(rejected(), line("r"));
        assert_eq!(
            machine.step(
                Signal::Response {
                    id: "init-1".to_owned(),
                    session: None,
                    refused: false
                },
                line("x")
            ),
            Step::Drop
        );
        assert_eq!(
            machine.step(limit(), line("l")),
            Step::Switch {
                held: vec![line("r"), line("l")],
                cause: limit()
            }
        );
    }
}
