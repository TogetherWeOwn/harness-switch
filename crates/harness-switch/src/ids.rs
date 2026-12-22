use std::collections::HashSet;

/// Gives every request of the host an id that no earlier one had. A host may use an id again once it has the answer, and
/// a CLI that repeats an old answer would then answer the new request without having read it. So a request with a used id
/// goes to the CLIs under a new one, and its answer goes to the host under the host's own.
#[derive(Default)]
pub struct Ids {
    used: HashSet<String>,
    made: u32,
    /// The new id and the host's own, until the host has the answer.
    renamed: Vec<(String, String)>,
}

impl Ids {
    /// The new id for the host's next request, or `None` when no earlier one had `id`. `make` puts a number in an id.
    pub fn assign(&mut self, id: &str, make: fn(&str, u32) -> String) -> Option<String> {
        if self.used.insert(id.to_owned()) {
            return None;
        }
        loop {
            self.made += 1;
            let new = make(id, self.made);
            if self.used.insert(new.clone()) {
                self.renamed.push((new.clone(), id.to_owned()));
                return Some(new);
            }
        }
    }

    /// Whether a request had this id. An answer under any other id is to nothing the host asked.
    pub fn used(&self, id: &str) -> bool {
        self.used.contains(id)
    }

    /// The id under which the CLIs have the open request the host calls `id`, when that is not the same.
    pub fn renamed(&self, id: &str) -> Option<String> {
        let (new, _) = self.renamed.iter().rfind(|(_, own)| own == id)?;
        Some(new.clone())
    }

    /// Whether every open request has the id the host gave it.
    pub fn all_own(&self) -> bool {
        self.renamed.is_empty()
    }

    /// The host's own id for the request `id`, whose answer the host gets now, when that is not the same.
    pub fn restore(&mut self, id: &str) -> Option<String> {
        let at = self.renamed.iter().position(|(new, _)| new == id)?;
        Some(self.renamed.remove(at).1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_used_id_gets_a_new_one_that_no_request_had() {
        let make = |_: &str, number| format!("new {number}");
        let mut ids = Ids::default();
        assert_eq!(ids.assign("new 1", make), None);
        assert_eq!(ids.assign("a", make), None);
        assert_eq!(ids.assign("a", make).as_deref(), Some("new 2"));
        assert_eq!(ids.assign("a", make).as_deref(), Some("new 3"));
        assert_eq!(ids.renamed("a").as_deref(), Some("new 3"));
        assert_eq!(ids.restore("new 3").as_deref(), Some("a"));
        assert_eq!(ids.restore("new 3"), None);
        assert_eq!(ids.renamed("a").as_deref(), Some("new 2"));
        assert_eq!(ids.assign("new 2", make).as_deref(), Some("new 4"));
    }
}
