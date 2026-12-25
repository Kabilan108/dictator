//! Groups shown keys into items: repeated chords count up, typed text grows
//! into a run and closes after a pause.

use std::fmt;

use crate::capture::model::Event;

use super::keys::Shown;
use super::log::Log;

const MS: u64 = 1_000_000;
/// The same chord again within this time counts up instead of starting anew.
const REPEAT_GAP_NS: u64 = 1_000 * MS;
/// Typing that stops for this long ends its run.
pub(super) const RUN_GAP_NS: u64 = 1_500 * MS;
/// Typing that never stops still starts a new run after this many keys.
const RUN_LENGTH: usize = 80;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyItemKind {
    /// `Ctrl+Shift+P`, or a named key such as `Enter`.
    Chord,
    /// Typed text; only in `KeyDisplay::All`.
    Text,
}

/// One thing the key display shows. A later version has the same `id`.
#[derive(Clone, PartialEq, Eq)]
pub struct KeyItem {
    pub id: u64,
    pub kind: KeyItemKind,
    /// Without the repeat count. Empty once Backspace took back a whole run:
    /// remove the item.
    pub text: String,
    /// How many times a chord was pressed, from 1.
    pub count: u32,
    pub first_ns: u64,
    pub last_ns: u64,
    /// No newer version of this item will follow.
    pub closed: bool,
}

impl KeyItem {
    /// Ready to draw: `Ctrl+Z ×3`.
    pub fn label(&self) -> String {
        labelled(&self.text, self.count as usize)
    }
}

/// Typed text can be a password, so it never reaches a log through `{:?}`.
impl fmt::Debug for KeyItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeyItem")
            .field("id", &self.id)
            .field("kind", &self.kind)
            .field("count", &self.count)
            .field("closed", &self.closed)
            .finish_non_exhaustive()
    }
}

fn labelled(text: &str, count: usize) -> String {
    if count > 1 {
        format!("{text} ×{count}")
    } else {
        text.to_owned()
    }
}

#[derive(Clone)]
enum Content {
    /// The label and when it was pressed.
    Chord(String, Vec<u64>),
    /// What each key typed and when.
    Text(Vec<(u64, String)>),
}

#[derive(Clone)]
struct Entry {
    id: u64,
    content: Content,
    last_ns: u64,
    closed: bool,
}

impl Entry {
    fn item(&self) -> KeyItem {
        let (kind, text, count, first_ns) = match &self.content {
            Content::Chord(label, times) => (
                KeyItemKind::Chord,
                label.clone(),
                times.len() as u32,
                times.first().copied(),
            ),
            Content::Text(steps) => (
                KeyItemKind::Text,
                steps.iter().map(|(_, text)| text.as_str()).collect(),
                1,
                steps.first().map(|(at, _)| *at),
            ),
        };
        KeyItem {
            id: self.id,
            kind,
            text,
            count,
            first_ns: first_ns.unwrap_or(self.last_ns),
            last_ns: self.last_ns,
            closed: self.closed,
        }
    }

    /// Each press is checked by itself, so a run that spans a pause keeps
    /// only what was typed outside it.
    fn event(&self, kept: &dyn Fn(u64) -> Option<u64>) -> Option<Event> {
        let ms = |at_ns| Some(kept(at_ns)? / MS);
        let (times, text): (Vec<u64>, String) = match &self.content {
            Content::Chord(label, times) => {
                let kept: Vec<u64> = times.iter().filter_map(|&at| ms(at)).collect();
                let text = labelled(label, kept.len());
                (kept, text)
            }
            Content::Text(steps) => steps
                .iter()
                .filter_map(|(at, text)| Some((ms(*at)?, text.as_str())))
                .unzip(),
        };
        Some(Event::Keys {
            t: *times.first()?,
            t1: *times.last()?,
            text,
        })
    }
}

#[derive(Clone, Default)]
pub(super) struct KeyLog {
    entries: Log<Entry>,
    next_id: u64,
}

impl KeyLog {
    /// The items `shown` changed, oldest first.
    pub(super) fn show(&mut self, shown: Shown, at_ns: u64) -> Vec<KeyItem> {
        let mut changed: Vec<KeyItem> = self.expire(at_ns).into_iter().collect();
        match shown {
            Shown::Chord(label) => {
                if let Some(entry) = self.open()
                    && let Content::Chord(last, times) = &mut entry.content
                    && *last == label
                {
                    times.push(at_ns);
                    entry.last_ns = at_ns;
                    changed.push(entry.item());
                } else {
                    changed.extend(self.close());
                    changed.push(self.begin(Content::Chord(label, vec![at_ns]), at_ns));
                }
            }
            Shown::Text(text) => {
                if let Some(entry) = self.open()
                    && let Content::Text(steps) = &mut entry.content
                    && steps.len() < RUN_LENGTH
                {
                    steps.push((at_ns, text));
                    entry.last_ns = at_ns;
                    changed.push(entry.item());
                } else {
                    changed.extend(self.close());
                    changed.push(self.begin(Content::Text(vec![(at_ns, text)]), at_ns));
                }
            }
            Shown::Erase => {
                let Some(entry) = self.open() else {
                    changed.extend(self.show(Shown::Chord("Backspace".into()), at_ns));
                    return changed;
                };
                let Content::Text(steps) = &mut entry.content else {
                    changed.extend(self.show(Shown::Chord("Backspace".into()), at_ns));
                    return changed;
                };
                steps.pop();
                entry.last_ns = at_ns;
                if steps.is_empty() {
                    entry.closed = true;
                    changed.push(entry.item());
                    self.entries.pop();
                } else {
                    changed.push(entry.item());
                }
            }
        }
        changed
    }

    fn open(&mut self) -> Option<&mut Entry> {
        self.entries.last_mut().filter(|entry| !entry.closed)
    }

    fn begin(&mut self, content: Content, at_ns: u64) -> KeyItem {
        self.next_id += 1;
        let entry = Entry {
            id: self.next_id,
            content,
            last_ns: at_ns,
            closed: false,
        };
        let item = entry.item();
        self.entries.push(entry);
        item
    }

    /// Ends the open item, and takes back what came after `last_ns` from any,
    /// as at a pause. Returns what is left of the items that changes; the text
    /// is empty where that is nothing.
    pub(super) fn cut(&mut self, last_ns: u64) -> Vec<KeyItem> {
        let mut changed = Vec::new();
        while let Some(entry) = self.entries.last_mut()
            && (!entry.closed || entry.last_ns > last_ns)
        {
            let left = match &mut entry.content {
                Content::Chord(_, times) => {
                    times.retain(|at| *at <= last_ns);
                    times.last().copied()
                }
                Content::Text(steps) => {
                    steps.retain(|(at, _)| *at <= last_ns);
                    steps.last().map(|(at, _)| *at)
                }
            };
            entry.last_ns = left.unwrap_or(last_ns);
            entry.closed = true;
            let mut item = entry.item();
            if left.is_none() {
                item.text.clear();
                self.entries.pop();
            }
            changed.push(item);
        }
        changed
    }

    /// Ends the open item.
    fn close(&mut self) -> Option<KeyItem> {
        let entry = self.open()?;
        entry.closed = true;
        Some(entry.item())
    }

    /// When the open item closes if no key follows.
    pub(super) fn deadline_ns(&self) -> Option<u64> {
        let entry = self.entries.last().filter(|entry| !entry.closed)?;
        let gap = match entry.content {
            Content::Chord(..) => REPEAT_GAP_NS,
            Content::Text(_) => RUN_GAP_NS,
        };
        Some(entry.last_ns + gap)
    }

    pub(super) fn expire(&mut self, now_ns: u64) -> Option<KeyItem> {
        if now_ns < self.deadline_ns()? {
            return None;
        }
        self.close()
    }

    /// `kept` gives the capture time of what counts, in nanoseconds.
    pub(super) fn events(&self, kept: &dyn Fn(u64) -> Option<u64>) -> Vec<Event> {
        self.entries
            .iter()
            .filter_map(|entry| entry.event(kept))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::clock::CaptureClock;

    fn chord(label: &str) -> Shown {
        Shown::Chord(label.into())
    }

    fn typed(log: &mut KeyLog, text: &str, from_ms: u64) {
        for (index, c) in text.chars().enumerate() {
            log.show(Shown::Text(c.into()), (from_ms + index as u64 * 100) * MS);
        }
    }

    fn texts(log: &KeyLog, clock: &CaptureClock) -> Vec<(u64, u64, String)> {
        log.events(&|at_ns| clock.at_ns(at_ns))
            .into_iter()
            .map(|event| match event {
                Event::Keys { t, t1, text } => (t, t1, text),
                _ => unreachable!(),
            })
            .collect()
    }

    #[test]
    fn a_repeated_chord_counts_up_under_one_id() {
        let mut log = KeyLog::default();
        let first = log.show(chord("Ctrl+Z"), 0);
        log.show(chord("Ctrl+Z"), 300 * MS);
        let third = log.show(chord("Ctrl+Z"), 600 * MS);
        assert_eq!(third.len(), 1);
        assert_eq!(third[0].id, first[0].id);
        assert_eq!(third[0].label(), "Ctrl+Z ×3");
        let later = log.show(chord("Ctrl+Z"), 1_700 * MS);
        assert!(later[0].closed && later[0].id == first[0].id);
        assert_ne!(later[1].id, first[0].id);
        assert_eq!(
            texts(&log, &CaptureClock::new(0)),
            [
                (0, 600, "Ctrl+Z ×3".into()),
                (1_700, 1_700, "Ctrl+Z".into())
            ]
        );
    }

    #[test]
    fn typing_grows_one_run_and_a_pause_or_a_chord_ends_it() {
        let mut log = KeyLog::default();
        typed(&mut log, "ab", 0);
        assert_eq!(log.deadline_ns(), Some(100 * MS + RUN_GAP_NS));
        assert_eq!(log.expire(1_599 * MS), None);
        assert!(log.expire(1_600 * MS).is_some_and(|item| item.closed));
        typed(&mut log, "cd", 2_000);
        let changed = log.show(chord("Enter"), 2_200 * MS);
        assert!(changed[0].closed && changed[0].text == "cd");
        assert_eq!(changed[1].text, "Enter");
        typed(&mut log, "e", 2_300);
        let all: Vec<_> = texts(&log, &CaptureClock::new(0))
            .into_iter()
            .map(|(_, _, text)| text)
            .collect();
        assert_eq!(all, ["ab", "cd", "Enter", "e"]);
    }

    #[test]
    fn backspace_takes_back_typed_text_then_shows_itself() {
        let mut log = KeyLog::default();
        typed(&mut log, "ab", 0);
        assert_eq!(log.show(Shown::Erase, 200 * MS)[0].text, "a");
        let emptied = log.show(Shown::Erase, 300 * MS);
        assert!(emptied[0].text.is_empty() && emptied[0].closed);
        assert_eq!(log.show(Shown::Erase, 400 * MS)[0].text, "Backspace");
        assert_eq!(log.show(Shown::Erase, 500 * MS)[0].label(), "Backspace ×2");
        assert_eq!(
            texts(&log, &CaptureClock::new(0)),
            [(400, 500, "Backspace ×2".into())]
        );
    }

    #[test]
    fn text_typed_in_a_pause_is_cut_out_of_its_run() {
        let mut clock = CaptureClock::new(0);
        clock.pause(150 * MS);
        clock.resume(450 * MS);
        let mut log = KeyLog::default();
        typed(&mut log, "abSECxy", 0);
        assert_eq!(texts(&log, &clock), [(0, 300, "abxy".into())]);
    }

    #[test]
    fn typing_without_a_pause_is_cut_into_bounded_runs() {
        let mut log = KeyLog::default();
        for n in 0..1_000 {
            log.show(Shown::Text("a".into()), n * 50 * MS);
        }
        let all = texts(&log, &CaptureClock::new(0));
        assert_eq!(
            all.iter().map(|(_, _, text)| text.len()).sum::<usize>(),
            1_000
        );
        assert!(all.iter().all(|(_, _, text)| text.len() <= 100));
    }

    #[test]
    fn debug_output_has_no_text() {
        let mut log = KeyLog::default();
        let items = log.show(Shown::Text("hunter2".into()), 0);
        assert!(!format!("{items:?}").contains("hunter2"));
    }
}
