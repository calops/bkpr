//! What a client's tests see of a widget that has no process.

use super::*;

/// What a widget was last told, and up to when its time is counted.
#[derive(Clone, Debug)]
pub struct State {
    /// The numbered area.
    pub area: Option<(u64, Area)>,
    /// Whether it may draw.
    pub visible: bool,
    /// Visible widgets that share the pixel budget.
    pub sharing: u32,
    /// Theme colors.
    pub colors: Option<Arc<str>>,
    /// `None` before the script runs.
    pub counted: Option<Instant>,
}

impl<T: Send + 'static> Worker<T> {
    /// A widget whose host never answers.
    pub fn unanswered() -> Self {
        Self {
            shared: Arc::default(),
            wake: UnixStream::pair().unwrap().0,
            _cancel: CancellationToken::new().drop_guard(),
        }
    }

    /// What it was last told.
    pub fn state(&self) -> State {
        let shared = self.shared.0.lock().unwrap();
        State {
            area: shared.area,
            visible: shared.visible,
            sharing: shared.sharing,
            colors: shared.colors.clone(),
            counted: shared.counted,
        }
    }

    /// Count time as if the script had started then.
    pub fn count_from(&self, start: Instant) {
        self.shared.0.lock().unwrap().counted = Some(start);
    }

    /// Take the inputs that wait for the host.
    pub fn take_inputs(&self) -> Vec<Input> {
        let mut shared = self.shared.0.lock().unwrap();
        shared.inputs.drain(..).map(|(_, input)| input).collect()
    }

    /// Answer in place of the host.
    pub fn answer(&self, ready: Result<Update<T>>) {
        self.shared.0.lock().unwrap().ready = Some(ready);
    }

    /// Whether an answer wasn't taken yet.
    pub fn answered(&self) -> bool {
        self.shared.0.lock().unwrap().ready.is_some()
    }
}
