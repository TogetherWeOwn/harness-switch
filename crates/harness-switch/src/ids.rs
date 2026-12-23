use std::collections::HashSet;

/// The requests of one side that the other answers: the host's to the CLIs, or the CLIs' questions to the host. A side
/// may use an id again once it has the answer, and each new CLI starts its ids over. An answer under such an id could be
/// to either request. So every request goes to the other side under an id that no earlier one had, which is a new one
/// only when its own is used, and its own comes back with the answer.
#[derive(Default)]
pub struct Ids {
    used: HashSet<String>,
    made: u32,
    /// The requests without an answer: the id the other side knows each by, and the sender's own.
    open: Vec<(String, String)>,
}

impl Ids {
    /// Opens a request that its sender calls `own` and returns its id for the other side. `make` puts a number in an id.
    pub fn open(&mut self, own: &str, make: fn(&str, u32) -> String) -> String {
        let mut id = own.to_owned();
        while !self.used.insert(id.clone()) {
            self.made += 1;
            id = make(own, self.made);
        }
        self.open.push((id.clone(), own.to_owned()));
        id
    }

    /// Whether a request had this id. An answer under any other id is to nothing this side asked.
    pub fn used(&self, id: &str) -> bool {
        self.used.contains(id)
    }

    /// Whether the request `id` is over, so that nothing may answer it or ask about it any more.
    pub fn closed(&self, id: &str) -> bool {
        self.used(id) && self.own(id).is_none()
    }

    /// The sender's own id of the open request `id`.
    pub fn own(&self, id: &str) -> Option<&str> {
        let mut open = self.open.iter();
        open.find(|(open, _)| open == id)
            .map(|(_, own)| own.as_str())
    }

    /// The id of the latest open request that its sender calls `own`.
    pub fn latest(&self, own: &str) -> Option<&str> {
        let mut open = self.open.iter();
        open.rfind(|(_, sender)| sender == own)
            .map(|(id, _)| id.as_str())
    }

    /// Closes the open request `id`, which has its answer now, and returns the sender's own id.
    pub fn close(&mut self, id: &str) -> Option<String> {
        let at = self.open.iter().position(|(open, _)| open == id)?;
        Some(self.open.remove(at).1)
    }

    /// Closes every request, because the sender is gone, and returns their ids.
    pub fn close_all(&mut self) -> Vec<String> {
        self.open.drain(..).map(|(id, _)| id).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_used_id_gets_a_new_one_that_no_request_had_and_ends_with_the_answer() {
        let make = |_: &str, number| format!("new {number}");
        let mut ids = Ids::default();
        assert_eq!(ids.open("new 1", make), "new 1");
        assert_eq!(ids.open("a", make), "a");
        assert_eq!(ids.open("a", make), "new 2");
        assert_eq!(ids.open("a", make), "new 3");
        assert_eq!(ids.latest("a"), Some("new 3"));
        assert_eq!(ids.close("new 3").as_deref(), Some("a"));
        assert_eq!(ids.close("new 3"), None);
        assert!(ids.closed("new 3") && !ids.closed("new 2") && !ids.closed("b"));
        assert_eq!(ids.latest("a"), Some("new 2"));
        assert_eq!(ids.open("new 2", make), "new 4");
        assert_eq!(ids.close_all(), ["new 1", "a", "new 2", "new 4"]);
        assert!(ids.closed("a") && !ids.closed("b"));
    }
}
