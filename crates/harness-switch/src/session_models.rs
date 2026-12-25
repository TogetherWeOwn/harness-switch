use std::collections::HashMap;

use crate::adapter::Choice;

/// Which model each open prompt of the current CLI runs on, for a CLI whose host keeps several sessions and gives each its
/// own. The CLI can work on several requests at once. So a prompt has a model here only if the CLI had accepted that one
/// before it got the prompt, and got no other for the session until it answered.
#[derive(Default)]
pub struct SessionModels {
    /// What the CLI accepted last for each session. One without is on the CLI's own default.
    chosen: HashMap<String, String>,
    /// The choices without an answer, by request.
    open: HashMap<String, Choice>,
    /// The prompts without an answer, by request.
    prompts: HashMap<String, Choice>,
}

impl SessionModels {
    /// The CLI gets `choice` in the request `id`.
    pub fn choose(&mut self, id: &str, mut choice: Choice) {
        for prompt in self.prompts.values_mut() {
            if prompt.session == choice.session {
                prompt.model = None;
            }
        }
        // Of two at once nobody knows which one lasts.
        for open in self.open.values_mut() {
            if open.session == choice.session {
                (open.model, choice.model) = (None, None);
            }
        }
        self.open.insert(id.to_owned(), choice);
    }

    /// The CLI gets a prompt for `session` in the request `id`.
    pub fn prompt(&mut self, id: &str, session: &str) {
        let session = Some(session.to_owned());
        let unsure = self.open.values().any(|open| open.session == session);
        let chosen = session.as_ref().and_then(|it| self.chosen.get(it));
        let model = chosen.filter(|_| !unsure).cloned();
        let prompt = Choice { session, model };
        self.prompts.insert(id.to_owned(), prompt);
    }

    /// The CLI answered the request `id`, which it `accepted` or not. Returns the model of a prompt.
    pub fn answer(&mut self, id: &str, accepted: bool) -> Option<String> {
        let choice = self.open.remove(id).filter(|_| accepted);
        if let Some(Choice {
            session: Some(session),
            model,
        }) = choice
        {
            match model {
                Some(model) => self.chosen.insert(session, model),
                None => self.chosen.remove(&session),
            };
        }
        self.prompts.remove(id)?.model
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn choice(model: &str) -> Choice {
        Choice {
            session: Some("s".to_owned()),
            model: Some(model.to_owned()),
        }
    }

    #[test]
    fn a_prompt_has_the_model_accepted_last_before_it() {
        let mut models = SessionModels::default();
        models.choose("1", choice("a"));
        models.answer("1", true);
        models.choose("2", choice("b"));
        models.answer("2", false);
        models.prompt("3", "s");
        models.prompt("4", "other");
        assert_eq!(models.answer("4", true), None);
        assert_eq!(models.answer("3", true).as_deref(), Some("a"));
        assert_eq!(models.answer("3", true), None);
    }

    #[test]
    fn a_choice_next_to_another_one_or_to_a_prompt_leaves_the_model_open() {
        for answers in [["1", "2"], ["2", "1"]] {
            let mut models = SessionModels::default();
            models.choose("1", choice("a"));
            models.choose("2", choice("b"));
            for id in answers {
                models.answer(id, true);
            }
            models.prompt("3", "s");
            assert_eq!(models.answer("3", true), None, "{answers:?}");

            models.choose("4", choice("a"));
            models.answer("4", true);
            models.prompt("5", "s");
            models.choose("6", choice("a"));
            models.prompt("7", "s");
            models.answer("6", true);
            assert_eq!(models.answer("5", true), None);
            assert_eq!(models.answer("7", true), None);
            models.prompt("8", "s");
            assert_eq!(models.answer("8", true).as_deref(), Some("a"));
        }
    }
}
