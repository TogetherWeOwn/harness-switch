use crate::adapter::Opens;

/// A request of the host that every later CLI gets again, such as its model, settings or MCP servers.
pub struct SetupRequest {
    pub slot: String,
    pub merges: bool,
    pub request_id: String,
    pub line: Vec<u8>,
    pub opens: Opens,
    pub answered: bool,
    /// The MCP servers its answer left out.
    pub left_out: Vec<String>,
}

/// The setup requests in the order the host sent them. A later one can undo an earlier one, so another order gives the next
/// CLI other settings. Hence nothing here moves a request or puts another in its place.
#[derive(Default)]
pub struct SetupLog(Vec<SetupRequest>);

impl SetupLog {
    pub fn push(&mut self, request: SetupRequest) {
        self.0.push(request);
    }

    pub fn iter(&self) -> impl Iterator<Item = &SetupRequest> {
        self.0.iter()
    }

    pub fn retain(&mut self, keep: impl FnMut(&SetupRequest) -> bool) {
        self.0.retain(keep);
    }

    /// The request an answer to `id` belongs to, unless it has one.
    pub fn open(&self, id: &str) -> Option<&SetupRequest> {
        self.open_at(id).map(|at| &self.0[at])
    }

    /// Notes that the CLI accepted the open request `id`. `session` is the one its answer names.
    pub fn accept(&mut self, id: &str, session: Option<String>, left_out: Vec<String>) {
        if let Some(at) = self.open_at(id) {
            let request = &mut self.0[at];
            request.answered = true;
            let session = request.opens.session(session);
            request.opens = session.map_or(Opens::Nothing, Opens::Session);
            request.left_out = left_out;
        }
    }

    /// Takes out the open request `id`, which the CLI refused.
    pub fn refuse(&mut self, id: &str) {
        if let Some(at) = self.open_at(id) {
            self.0.remove(at);
        }
    }

    fn open_at(&self, id: &str) -> Option<usize> {
        self.iter()
            .position(|request| !request.answered && request.request_id == id)
    }
}
