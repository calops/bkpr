//! The widgets a reader started in one chat: which run, which may draw, and what is said about
//! the others.
//!
//! Nothing here reads or runs a script. The app loads the one [`Widgets::start`] asks for and
//! runs what [`Widgets::take_loaded`] returns, for as long as [`Widgets::has`] it.

use crate::chat_images::Cancellation;
use bkpr_protocol::channels::AttachmentDescriptor;
use bkpr_widget_client::{Programs, Support, runnable};
use std::{
    collections::HashSet,
    hash::{Hash, Hasher},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

/// Most widgets running at once in one app.
pub const MAX_RUNNING: usize = 8;
/// Narrowest layout a script gets, in points. A narrower column shows it scaled down.
pub const LAYOUT_WIDTH: f32 = 400.0;
/// Widest widget in a chat, in points.
pub const MAX_WIDTH: f32 = 640.0;
/// Tallest widget in a chat, in points. Taller content is scaled down.
pub const MAX_HEIGHT: f32 = 432.0;

/// One reference to a widget in a post.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct Key {
    /// Message ID.
    pub post: String,
    /// The block's `image_slot`.
    pub slot: i32,
}

/// How far a started widget is.
#[derive(Clone, Debug, Eq, PartialEq)]
enum Phase {
    /// Its script is being read.
    Loading,
    /// Its script was read and nobody runs it yet.
    Loaded(String),
    Running,
    Failed(String),
}

#[derive(Debug)]
struct Run {
    id: u64,
    key: Key,
    phase: Phase,
    /// Whether the transcript shows any of it.
    seen: bool,
    cancel: Cancellation,
}

impl Run {
    fn live(&self) -> bool {
        !matches!(self.phase, Phase::Failed(_))
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// A script to read for one start.
#[derive(Clone, Debug)]
pub struct ScriptRequest {
    /// This start, unlike any other of this process.
    pub run: u64,
    /// The file in the post, which the read one must still be.
    pub posted: AttachmentDescriptor,
    /// What would run it. Check them before the read, as they can have changed since they
    /// were found.
    pub programs: Arc<Programs>,
    /// Set when the widget is no longer wanted.
    pub cancel: Cancellation,
}

/// Which widgets are in sight.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Sight {
    /// None: something covers the chat, or it isn't open.
    None,
    /// Those the transcript shows.
    Transcript,
    /// Only the one that fills the screen.
    Maximized,
}

/// The widgets started in one chat.
#[derive(Debug, Default)]
pub struct Widgets {
    runs: Vec<Run>,
    maximized: Option<u64>,
}

impl Widgets {
    /// Start `posted` at `key`, again if it already runs there. Call only for the reader's own
    /// press of Run. `None` when it can't run.
    pub fn start(
        &mut self,
        key: Key,
        posted: &AttachmentDescriptor,
        support: &Support,
    ) -> Option<ScriptRequest> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        self.stop(&key);
        let Support::Ready(programs) = support else {
            return None;
        };
        if !runnable(posted) || !self.has_room() {
            return None;
        }
        if self.runs.len() >= MAX_RUNNING
            && let Some(failed) = self.runs.iter().position(|run| !run.live())
        {
            // Only its message is lost.
            self.runs.remove(failed);
        }
        let run = Run {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            key,
            phase: Phase::Loading,
            seen: false,
            cancel: Cancellation::new(),
        };
        let request = ScriptRequest {
            run: run.id,
            posted: posted.clone(),
            programs: programs.clone(),
            cancel: run.cancel.clone(),
        };
        self.runs.push(run);
        Some(request)
    }

    /// Take the script read for `run`, or why there is none.
    pub fn loaded(&mut self, run: u64, script: Result<String, String>) {
        if let Some(run) = self.find(run)
            && run.phase == Phase::Loading
        {
            run.phase = script.map_or_else(|error| Phase::Failed(line(&error)), Phase::Loaded);
        }
    }

    /// A script to run now. It counts as running from here on.
    pub fn take_loaded(&mut self) -> Option<(u64, String)> {
        self.runs.iter_mut().find_map(|run| {
            if !matches!(run.phase, Phase::Loaded(_)) {
                return None;
            }
            match std::mem::replace(&mut run.phase, Phase::Running) {
                Phase::Loaded(script) => Some((run.id, script)),
                _ => None,
            }
        })
    }

    /// `run` ended by itself.
    pub fn failed(&mut self, run: u64, error: &str) {
        if let Some(run) = self.find(run) {
            run.phase = Phase::Failed(line(error));
        }
    }

    /// End the widget at `key` and forget its failure.
    pub fn stop(&mut self, key: &Key) {
        self.runs.retain(|run| run.key != *key);
    }

    /// End every widget.
    pub fn clear(&mut self) {
        self.runs.clear();
    }

    /// End the widgets of every post that isn't in `present`.
    pub fn retain_posts(&mut self, present: &HashSet<String>) {
        self.runs.retain(|run| present.contains(&run.key.post));
    }

    /// The transcript began or stopped showing part of `run`.
    pub fn seen(&mut self, run: u64, seen: bool) {
        if let Some(run) = self.find(run) {
            run.seen = seen;
        }
    }

    /// Let a running widget fill the screen.
    pub fn maximize(&mut self, run: u64) {
        self.maximized = Some(run);
    }

    /// Put the maximized widget back in its post.
    pub fn restore(&mut self) {
        self.maximized = None;
    }

    /// The widget that fills the screen, and where its post has it.
    pub fn maximized(&self) -> Option<(u64, &Key)> {
        let run = self
            .runs
            .iter()
            .find(|run| Some(run.id) == self.maximized)?;
        (run.phase == Phase::Running).then_some((run.id, &run.key))
    }

    /// Whether `run` still runs, or is about to.
    pub fn has(&self, run: u64) -> bool {
        self.runs.iter().any(|own| own.id == run && own.live())
    }

    /// The start of the widget at `key`, unless it failed.
    pub fn run(&self, key: &Key) -> Option<u64> {
        Some(self.at(key).filter(|run| run.live())?.id)
    }

    /// Where the post of `run` has it.
    pub fn key(&self, run: u64) -> Option<&Key> {
        Some(&self.runs.iter().find(|own| own.id == run)?.key)
    }

    /// Whether `run` may draw while `sight` is what the reader sees.
    pub fn draws(&self, run: u64, sight: Sight) -> bool {
        match sight {
            Sight::None => false,
            Sight::Transcript => self.runs.iter().any(|own| own.id == run && own.seen),
            Sight::Maximized => self.maximized().is_some_and(|(own, _)| own == run),
        }
    }

    /// Whether to offer Run for `posted` at `key`.
    pub fn offers(&self, key: &Key, posted: &AttachmentDescriptor, support: &Support) -> bool {
        self.run(key).is_none()
            && matches!(support, Support::Ready(_))
            && runnable(posted)
            && self.has_room()
    }

    /// What to say below the label; `drawn` once the widget shows a picture.
    pub fn note(
        &self,
        key: &Key,
        posted: &AttachmentDescriptor,
        support: &Support,
        drawn: bool,
    ) -> String {
        if let Some(run) = self.at(key) {
            return match &run.phase {
                Phase::Failed(error) => format!("Widget stopped: {error}"),
                _ if self.maximized == Some(run.id) => "Filling the screen".into(),
                _ if drawn => "Running".into(),
                _ => "Starting…".into(),
            };
        }
        if !runnable(posted) {
            "Widget: too large to run, or empty".into()
        } else {
            match support {
                Support::Unknown => "Widget".into(),
                Support::Off => "Widget off (set BKPR_WIDGETS=1)".into(),
                Support::Missing => "Widget: can't run on this device".into(),
                Support::Ready(_) if !self.has_room() => {
                    format!("Widget: stop one first, {MAX_RUNNING} are open")
                }
                Support::Ready(_) => "Tap Run to open this widget.".into(),
            }
        }
    }

    fn has_room(&self) -> bool {
        self.runs.iter().filter(|run| run.live()).count() < MAX_RUNNING
    }

    fn at(&self, key: &Key) -> Option<&Run> {
        self.runs.iter().find(|run| run.key == *key)
    }

    fn find(&mut self, id: u64) -> Option<&mut Run> {
        self.runs.iter_mut().find(|run| run.id == id)
    }

    /// Hash everything that [`Self::note`] and the controls of `key` depend on, besides the post
    /// and what is drawn.
    pub fn hash_view(&self, key: &Key, support: &Support, state: &mut impl Hasher) {
        std::mem::discriminant(support).hash(state);
        self.has_room().hash(state);
        if let Some(run) = self.at(key) {
            run.id.hash(state);
            std::mem::discriminant(&run.phase).hash(state);
            (self.maximized == Some(run.id)).hash(state);
            if let Phase::Failed(error) = &run.phase {
                error.hash(state);
            }
        }
    }
}

/// A script picks its own error text, so it gets one plain line.
fn line(error: &str) -> String {
    error
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(300)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use bkpr_protocol::channels::{AttachmentFile, AttachmentId, AttachmentMediaType};
    use bkpr_widget_client::WIDGET_MIME;

    fn posted() -> AttachmentDescriptor {
        AttachmentDescriptor {
            id: AttachmentId("card".into()),
            media_type: AttachmentMediaType::File,
            alt_text: None,
            byte_len: 1,
            file: Some(AttachmentFile {
                session_id: "session".into(),
                host_path: Default::default(),
                display_name: "card.psychoscript".into(),
                mime_type: WIDGET_MIME.into(),
                sha256: "0".repeat(64),
                download_only: false,
            }),
        }
    }

    fn ready() -> Support {
        Support::Ready(Arc::new(Programs::new("/host".into(), None, None)))
    }

    fn key(post: &str) -> Key {
        Key {
            post: post.into(),
            slot: 0,
        }
    }

    fn started(widgets: &mut Widgets, post: &str) -> ScriptRequest {
        let request = widgets.start(key(post), &posted(), &ready()).unwrap();
        widgets.loaded(request.run, Ok("x".into()));
        assert_eq!(widgets.take_loaded(), Some((request.run, "x".into())));
        assert_eq!(widgets.take_loaded(), None);
        request
    }

    #[test]
    fn nothing_starts_where_widgets_cannot_run() {
        for support in [Support::Unknown, Support::Off, Support::Missing] {
            let mut widgets = Widgets::default();
            assert!(!widgets.offers(&key("a"), &posted(), &support));
            assert!(widgets.start(key("a"), &posted(), &support).is_none());
            assert_eq!(widgets.run(&key("a")), None);
            let note = widgets.note(&key("a"), &posted(), &support, false);
            assert!(note.starts_with("Widget"));
        }
        let mut empty = posted();
        empty.byte_len = 0;
        assert!(
            Widgets::default()
                .start(key("a"), &empty, &ready())
                .is_none()
        );
    }

    #[test]
    fn whatever_ends_a_widget_also_cancels_its_read() {
        let ends: [fn(&mut Widgets); 4] = [
            |widgets| widgets.stop(&key("a")),
            Widgets::clear,
            |widgets| widgets.retain_posts(&HashSet::from(["b".to_owned()])),
            |widgets| drop(std::mem::take(widgets)),
        ];
        for end in ends {
            let mut widgets = Widgets::default();
            let request = widgets.start(key("a"), &posted(), &ready()).unwrap();
            assert!(!request.cancel.is_cancelled());
            end(&mut widgets);
            assert!(request.cancel.is_cancelled());
            // A late answer brings nothing back.
            widgets.loaded(request.run, Ok("x".into()));
            assert_eq!(widgets.take_loaded(), None);
            assert!(!widgets.has(request.run));
        }
    }

    #[test]
    fn an_answer_reaches_only_its_own_start() {
        let mut widgets = Widgets::default();
        let old = widgets.start(key("a"), &posted(), &ready()).unwrap();
        let new = widgets.start(key("a"), &posted(), &ready()).unwrap();
        widgets.loaded(old.run, Ok("old".into()));
        assert_eq!(widgets.take_loaded(), None);
        widgets.loaded(new.run, Ok("new".into()));
        assert_eq!(widgets.take_loaded(), Some((new.run, "new".into())));
    }

    #[test]
    fn a_failure_makes_room_and_says_why_until_the_next_start() {
        let mut widgets = Widgets::default();
        let runs: Vec<_> = (0..MAX_RUNNING)
            .map(|post| started(&mut widgets, &post.to_string()).run)
            .collect();
        assert!(!widgets.offers(&key("more"), &posted(), &ready()));
        assert!(widgets.start(key("more"), &posted(), &ready()).is_none());
        widgets.maximize(runs[0]);
        widgets.failed(runs[0], "one\ntwo");
        assert_eq!(widgets.maximized(), None);
        assert!(!widgets.has(runs[0]));
        let note = widgets.note(&key("0"), &posted(), &ready(), true);
        assert_eq!(note, "Widget stopped: one two");
        started(&mut widgets, "more");
        assert_eq!(widgets.runs.len(), MAX_RUNNING);
    }

    #[test]
    fn only_what_the_reader_sees_may_draw() {
        let mut widgets = Widgets::default();
        let (a, b) = (
            started(&mut widgets, "a").run,
            started(&mut widgets, "b").run,
        );
        widgets.seen(a, true);
        let drawing = |widgets: &Widgets, sight| [a, b].map(|run| widgets.draws(run, sight));
        assert_eq!(drawing(&widgets, Sight::Transcript), [true, false]);
        assert_eq!(drawing(&widgets, Sight::None), [false, false]);
        widgets.maximize(b);
        assert_eq!(drawing(&widgets, Sight::Maximized), [false, true]);
        widgets.seen(a, false);
        assert_eq!(drawing(&widgets, Sight::Transcript), [false, false]);
    }
}
