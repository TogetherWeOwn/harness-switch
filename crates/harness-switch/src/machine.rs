use std::collections::HashMap;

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
    /// The answer to a replayed request, which the host already has from the old CLI.
    Accepted,
    /// The new CLI did not take the setup the old one had, so no turn may run on it.
    Refused,
    /// `held` is every line withheld from the host so far, including the triggering one.
    Switch {
        held: Vec<Vec<u8>>,
        cause: Signal,
    },
}

/// Decides, line by line, what the host gets to see of the child's stdout.
pub struct Machine {
    phase: Phase,
    /// The replayed requests the new CLI has yet to accept, each with the MCP servers the old one left out.
    setup: HashMap<String, Vec<String>>,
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
            setup: HashMap::new(),
        }
    }

    /// A new CLI gets these requests again. The host already has the old CLI's answers to them.
    pub fn replayed(&mut self, setup: HashMap<String, Vec<String>>) {
        self.setup = setup;
    }

    /// Whether the new CLI has yet to accept some of the replayed setup.
    pub fn setting_up(&self) -> bool {
        !self.setup.is_empty()
    }

    pub fn step(&mut self, signal: Signal, line: Vec<u8>) -> Step {
        match &signal {
            Signal::Response {
                id,
                refused,
                left_out,
                ..
            } if self.setup.contains_key(id) => {
                let before = self.setup.remove(id).unwrap_or_default();
                let lost = left_out.iter().any(|server| !before.contains(server));
                return if *refused || lost {
                    Step::Refused
                } else {
                    Step::Accepted
                };
            }
            // No turn runs yet, so this one tells of a start that failed.
            Signal::TurnEnd if self.setting_up() => return Step::Refused,
            _ => {}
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

    fn answer(refused: bool, left_out: &[&str]) -> Signal {
        Signal::Response {
            id: "mcp".to_owned(),
            session: None,
            refused,
            left_out: left_out.iter().map(|&name| name.to_owned()).collect(),
        }
    }

    /// A new CLI that has yet to take one request, of which the old one left out the MCP server `old`.
    fn setting_up() -> Machine {
        let mut machine = Machine::new();
        machine.replayed([("mcp".to_owned(), vec!["old".to_owned()])].into());
        machine
    }

    #[test]
    fn only_a_first_answer_that_takes_all_the_old_cli_took_accepts_a_replayed_request() {
        for (refused, left_out, expected) in [
            (false, &[][..], Step::Accepted),
            (false, &["old"][..], Step::Accepted),
            (false, &["old", "new"][..], Step::Refused),
            (true, &[][..], Step::Refused),
        ] {
            assert_eq!(
                setting_up().step(answer(refused, left_out), line("x")),
                expected
            );
        }
        let mut machine = setting_up();
        assert_eq!(
            machine.step(Signal::TurnEnd, line("failed start")),
            Step::Refused
        );
        assert!(machine.setting_up());
        machine.step(answer(false, &[]), line("x"));
        assert!(!machine.setting_up());
        for signal in [answer(true, &[]), Signal::TurnEnd] {
            assert_eq!(
                machine.step(signal, line("y")),
                Step::Forward(vec![line("y")])
            );
        }
    }

    #[test]
    fn an_accepted_replayed_request_does_not_release_held_lines() {
        let mut machine = setting_up();
        machine.step(rejected(), line("r"));
        assert_eq!(machine.step(answer(false, &[]), line("x")), Step::Accepted);
        assert_eq!(
            machine.step(limit(), line("l")),
            Step::Switch {
                held: vec![line("r"), line("l")],
                cause: limit()
            }
        );
    }
}
