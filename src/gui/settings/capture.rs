//! Screen capture's settings. They are read and written without the capture
//! service, which picks a change up by itself, so this works on a machine
//! where only the app is running.

use rune::{El, TextEdit, Tx, col, row, text};
use rune_kit::{ButtonVariant, SegmentedControl, State, TextInput};

use crate::capture::config::{CaptureSettings, Loaded, join_command, split_command};
use crate::capture::protocol::KeyDisplay;

use self::keys::{Listening, Slot};
use super::super::Ui;
use super::super::backend::Request;
use super::super::controls::{self, Paint, ROW_PX, Tone};

#[path = "capture_keys.rs"]
mod keys;

/// Showing typed text is missing on purpose: it can only be chosen for one
/// recording at a time.
const KEYS: [(KeyDisplay, &str); 2] = [
    (KeyDisplay::Shortcuts, "Shortcuts"),
    (KeyDisplay::Off, "Off"),
];
const HOLDS: [(u64, &str); 6] = [
    (650, "0.65 s"),
    (1_000, "1 s"),
    (2_000, "2 s"),
    (3_000, "3 s"),
    (5_000, "5 s"),
    (10_000, "10 s"),
];
const RATES: [(u32, &str); 3] = [(30, "30"), (60, "60"), (120, "120")];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Field {
    Directory,
    Meeting,
    Publish,
}

impl Field {
    const ALL: [Field; 3] = [Field::Directory, Field::Meeting, Field::Publish];

    fn shown(self, settings: &CaptureSettings) -> String {
        match self {
            Field::Directory => settings.directory.clone(),
            Field::Meeting => join_command(&settings.meeting_command),
            Field::Publish => join_command(&settings.publish_command),
        }
    }

    fn read(self, text: &str, settings: &mut CaptureSettings) -> Result<(), String> {
        match self {
            Field::Directory => settings.directory = text.trim().to_string(),
            Field::Meeting => settings.meeting_command = split_command(text)?,
            Field::Publish => settings.publish_command = split_command(text)?,
        }
        Ok(())
    }
}

pub(in crate::gui) struct Form {
    loaded: Option<Loaded>,
    pending: usize,
    error: String,
    directory: TextEdit,
    meeting: TextEdit,
    publish: TextEdit,
    listening: Listening,
}

impl Default for Form {
    fn default() -> Self {
        Self {
            loaded: None,
            pending: 0,
            error: String::new(),
            directory: TextEdit::new(""),
            meeting: TextEdit::new(""),
            publish: TextEdit::new(""),
            listening: Listening::default(),
        }
    }
}

impl Form {
    fn settings(&self) -> CaptureSettings {
        self.loaded
            .as_ref()
            .map(|loaded| loaded.settings.clone())
            .unwrap_or_default()
    }

    fn edit(&mut self, field: Field) -> &mut TextEdit {
        match field {
            Field::Directory => &mut self.directory,
            Field::Meeting => &mut self.meeting,
            Field::Publish => &mut self.publish,
        }
    }

    fn text(&self, field: Field) -> &str {
        match field {
            Field::Directory => &self.directory.text,
            Field::Meeting => &self.meeting.text,
            Field::Publish => &self.publish.text,
        }
    }

    fn edited(&self, field: Field) -> bool {
        self.loaded
            .as_ref()
            .is_some_and(|loaded| self.text(field) != field.shown(&loaded.settings))
    }

    /// Adopts stored settings, leaving alone what is being typed into the
    /// other fields.
    fn adopt(&mut self, new: Loaded) {
        for field in Field::ALL {
            let mut typed = new.settings.clone();
            let saved = field.read(self.text(field), &mut typed).is_ok() && typed == new.settings;
            if saved || !self.edited(field) {
                self.edit(field).replace_text(field.shown(&new.settings));
            }
        }
        self.loaded = Some(new);
        self.error.clear();
    }
}

impl Ui {
    pub(in crate::gui) fn request_capture(&mut self) {
        self.capture.pending += 1;
        self.backend.send(Request::Capture);
    }

    pub(in crate::gui) fn adopt_capture(&mut self, result: Result<Loaded, String>) {
        self.capture.pending = self.capture.pending.saturating_sub(1);
        match result {
            Ok(loaded) => self.capture.adopt(loaded),
            Err(error) => self.capture.error = error,
        }
    }

    fn save_capture(&mut self, change: impl FnOnce(&mut CaptureSettings) -> Result<(), String>) {
        if self.capture.pending > 0 || self.capture.loaded.is_none() {
            return;
        }
        let mut wanted = self.capture.settings();
        let checked = change(&mut wanted)
            .and_then(|()| wanted.validate().map_err(|error| format!("{error:#}")));
        if let Err(error) = checked {
            self.capture.error = error;
            return;
        }
        self.capture.error.clear();
        self.capture.pending += 1;
        self.backend.send(Request::SetCapture(Box::new(wanted)));
    }

    fn save_capture_field(&mut self, field: Field) {
        let text = self.capture.text(field).to_string();
        self.save_capture(|wanted| field.read(&text, wanted));
    }
}

pub(super) fn section(ui: &Ui, p: Paint) -> El {
    let settings = ui.capture.settings();
    let rows = vec![
        text_row(
            ui,
            p,
            Field::Directory,
            "Recordings folder",
            "Where finished movies are kept",
        ),
        keys::draw_key_row(ui, p),
        keys::drawing_keys_row(ui, p),
        controls::setting_row(
            p,
            "capture-ink-hold",
            "Drawings fade after",
            Some(
                "How long a drawing stays once you lift the pen. Drawing again before then keeps it",
            ),
            choice(
                ui,
                p,
                "Drawings fade after",
                &HOLDS.map(|(_, label)| label),
                HOLDS
                    .iter()
                    .position(|(hold, _)| *hold == settings.ink_hold_ms),
                |wanted, index| wanted.ink_hold_ms = HOLDS[index].0,
            ),
        ),
        controls::setting_row(
            p,
            "capture-keys",
            "Show keys",
            Some(
                "Shows shortcuts such as Ctrl+K in the recording. Typed text can only be shown by asking for it when a recording starts",
            ),
            choice(
                ui,
                p,
                "Show keys",
                &KEYS.map(|(_, label)| label),
                KEYS.iter().position(|(keys, _)| *keys == settings.keys),
                |wanted, index| wanted.keys = KEYS[index].0,
            ),
        ),
        controls::setting_row(
            p,
            "capture-fps",
            "Frames per second",
            None,
            choice(
                ui,
                p,
                "Frames per second",
                &RATES.map(|(_, label)| label),
                RATES.iter().position(|(rate, _)| *rate == settings.fps),
                |wanted, index| wanted.fps = RATES[index].0,
            ),
        ),
        text_row(
            ui,
            p,
            Field::Meeting,
            "Meeting command",
            "Runs when a meeting recording ends. {recording}, {title}, {started_at}, {duration_seconds} and {audio_tracks} are filled in",
        ),
        text_row(
            ui,
            p,
            Field::Publish,
            "Publish command",
            "Runs when you publish a recording. The link it prints is copied. {recording}, {title} and {bundle} are filled in",
        ),
    ];
    let mut body = col().children(controls::separated(p, rows));
    let problems = ui
        .capture
        .loaded
        .as_ref()
        .map(|loaded| loaded.problems.join("\n"))
        .unwrap_or_default();
    for (key, message, tone) in [
        ("capture-error", &ui.capture.error, Tone::Bad),
        ("capture-problems", &problems, Tone::Warn),
    ] {
        if !message.is_empty() {
            body = body.child(controls::note(p, key, message, tone).px(ROW_PX).pb(12.0));
        }
    }
    controls::section(p, "capture", "Screen capture", None, body)
}

fn choice(
    ui: &Ui,
    p: Paint,
    label: &str,
    labels: &[&str],
    selected: Option<usize>,
    set: fn(&mut CaptureSettings, usize),
) -> El {
    let mut control = SegmentedControl::new(labels, selected)
        .label(label)
        .fit()
        .on_pick(move |ui: &mut Ui, index: usize, tx: &mut Tx| {
            tx.instant();
            ui.save_capture(|wanted| {
                set(wanted, index);
                Ok(())
            });
        });
    if ui.capture.pending > 0 {
        for index in 0..labels.len() {
            control = control.segment_state(index, State::Disabled);
        }
    }
    control.build(p.k).key("choice")
}

/// Commands are long, so the field gets a line of its own under its title.
fn text_row(ui: &Ui, p: Paint, field: Field, title: &str, description: &str) -> El {
    let (key, edit, placeholder) = match field {
        Field::Directory => ("capture-directory", &ui.capture.directory, "~/Videos"),
        Field::Meeting => ("capture-meeting", &ui.capture.meeting, "No meeting command"),
        Field::Publish => ("capture-publish", &ui.capture.publish, "No publish command"),
    };
    let input = TextInput::new(edit)
        .placeholder(placeholder)
        .label(title)
        .width(None)
        .on_edit(move |ui: &mut Ui| ui.capture.edit(field))
        .on_submit(move |ui: &mut Ui, _: &mut Tx| ui.save_capture_field(field))
        .build(p.k)
        .key("input")
        .grow(1.0)
        .shrink();
    let save = ui.capture.edited(field).then(|| {
        controls::button(
            p,
            "save",
            "Save",
            ButtonVariant::Neutral,
            move |ui: &mut Ui, _: &mut Tx| ui.save_capture_field(field),
        )
    });
    col()
        .key(key)
        .px(ROW_PX)
        .py(10.0)
        .gap(8.0)
        .child(
            col()
                .gap(2.0)
                .child(text(title).font(p.k.ty.ui).color(p.text()))
                .child(
                    text(description)
                        .key("description")
                        .font(p.k.ty.small.lh(16.0))
                        .color(p.muted())
                        .wrap(),
                ),
        )
        .child(row().gap(8.0).center_y().child(input).children(save))
}

/// Fills the section for `--snap`, with one command being edited and one field
/// waiting for a key.
pub(in crate::gui) fn demo_edit(ui: &mut Ui) {
    ui.capture.listening.begin(Slot::Draw);
    ui.capture
        .publish
        .replace_text("publish-helper --title \"{title}\" {recording}");
}

pub(in crate::gui) fn demo_settings() -> CaptureSettings {
    let command = "meeting-minutes enqueue --recording {recording} --started-at {started_at}";
    CaptureSettings {
        directory: "~/media/recordings".to_string(),
        meeting_command: split_command(command).unwrap_or_default(),
        ..CaptureSettings::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings_ui() -> Ui {
        let mut ui = Ui::new(true);
        ui.set_pane(super::super::super::Pane::Settings);
        ui.settle();
        assert_eq!(ui.capture.pending, 0);
        ui
    }

    #[test]
    fn a_command_is_stored_as_arguments_and_keeps_other_drafts() {
        let mut ui = settings_ui();
        ui.capture.directory.replace_text("/half/typed");
        ui.capture
            .publish
            .replace_text("publish  '{title} (demo)' {recording}");
        assert!(ui.capture.edited(Field::Publish));
        ui.save_capture_field(Field::Publish);
        ui.settle();
        assert_eq!(
            ui.capture.settings().publish_command,
            ["publish", "{title} (demo)", "{recording}"]
        );
        assert!(!ui.capture.edited(Field::Publish));
        assert_eq!(ui.capture.text(Field::Directory), "/half/typed");
        assert_eq!(ui.capture.settings().directory, demo_settings().directory);
    }

    #[test]
    fn a_command_that_cannot_be_read_is_kept_to_be_corrected() {
        let mut ui = settings_ui();
        ui.capture.meeting.replace_text("tool 'open");
        ui.save_capture_field(Field::Meeting);
        assert_eq!(ui.capture.pending, 0);
        assert!(ui.capture.error.contains("quote"));
        assert_eq!(ui.capture.text(Field::Meeting), "tool 'open");
        assert_eq!(ui.capture.settings(), demo_settings());

        ui.capture.meeting.replace_text("");
        ui.save_capture_field(Field::Meeting);
        ui.settle();
        assert!(ui.capture.settings().meeting_command.is_empty());
        assert!(ui.capture.error.is_empty());
    }
}
