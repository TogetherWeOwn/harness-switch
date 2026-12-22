use std::collections::{HashMap, HashSet};

/// Gives every request of the host an id that no earlier one had. A host may use an id again once it has the answer, and
/// a CLI that repeats an old answer would then answer the new request without having read it. So a request with a used id
/// goes to the CLIs under a new one. The host gets its answer, and every question about it, under the host's own.
#[derive(Default)]
pub struct Ids {
    used: HashSet<String>,
    made: u32,
    /// The host's own id of each request that has a new one. It stays after the answer, because the next CLI can get an
    /// accepted request again and ask the host about it.
    own: HashMap<String, String>,
    /// The new ids of the requests the host still waits on.
    open: Vec<String>,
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
                self.own.insert(new.clone(), id.to_owned());
                self.open.push(new.clone());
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
        let mut open = self.open.iter();
        open.rfind(|new| self.own(new) == Some(id)).cloned()
    }

    /// Whether every request has the id the host gave it.
    pub fn all_own(&self) -> bool {
        self.own.is_empty()
    }

    /// The host's own id of the request `id`, when that is not the same.
    pub fn own(&self, id: &str) -> Option<&str> {
        self.own.get(id).map(String::as_str)
    }

    /// Closes the request `id`, whose answer the host gets now.
    pub fn close(&mut self, id: &str) {
        self.open.retain(|open| open != id);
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
        ids.close("new 3");
        assert_eq!(ids.renamed("a").as_deref(), Some("new 2"));
        assert_eq!(ids.own("new 3"), Some("a"));
        assert_eq!(ids.assign("new 2", make).as_deref(), Some("new 4"));
    }
}
