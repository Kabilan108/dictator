//! The local alias editor. Search and the live example stay above the scrolling list.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use rune::{El, Key, KeyEvent, TextEdit, Tx, col, icon, row, text};
use rune_kit::{Button, ButtonVariant, SegmentedControl, TextInput};

use crate::cleanup::{NumberMode, format_text};
use crate::glossary::{Aliases, Entry, MAX_TERMS, suggestions};

use super::backend::{Glossary, Request};
use super::controls::{self, GUTTER, Paint, ROW_PX, Tone};
use super::{Pane, Ui, icons, logic};

#[derive(Default)]
pub(super) struct Form {
    pub(super) adding: bool,
    pub(super) expanded: Option<String>,
    pub(super) alias: TextEdit,
    search: TextEdit,
    filter: usize,
    sentence: TextEdit,
    aliases: Aliases,
    reserved: HashSet<String>,
    // Delay only clicks on the name. A second click edits without moving the row.
    pending_click: Option<(String, Instant)>,
    reveal_new: bool,
}

impl Form {
    pub(super) fn reveal(&mut self, added: Option<&Entry>) {
        self.pending_click = None;
        self.search.clear();
        self.filter = 0;
        self.expanded = added.map(|e| e.term.clone());
        self.alias.clear();
        self.reveal_new = true;
    }

    fn toggle(&mut self, term: &str) {
        self.pending_click = None;
        self.alias.clear();
        self.expanded = (self.expanded.as_deref() != Some(term)).then(|| term.to_owned());
    }

    fn matches(&self, entry: &Entry, proposed: &[String], query: &str) -> bool {
        (match self.filter {
            1 => !entry.aliases.is_empty(),
            2 => !proposed.is_empty(),
            _ => true,
        }) && (query.is_empty()
            || entry.term.to_lowercase().contains(query)
            || entry
                .aliases
                .iter()
                .any(|a| a.to_lowercase().contains(query)))
    }
}

impl Ui {
    pub(super) fn adopt_glossary(&mut self, result: Result<Glossary, String>) {
        match result {
            Ok(glossary) => {
                let form = &mut self.glossary_form;
                form.aliases = Aliases::new(&glossary.entries);
                // A suggested alias cannot claim any existing alias or preferred spelling.
                form.reserved = glossary
                    .entries
                    .iter()
                    .flat_map(|entry| std::iter::once(&entry.term).chain(&entry.aliases))
                    .map(|s| s.trim().to_lowercase())
                    .collect();
                if let Some(term) = &form.expanded
                    && !glossary.entries.iter().any(|e| &e.term == term)
                {
                    form.expanded = None;
                    form.alias.clear();
                }
                self.glossary = Some(glossary);
                self.glossary_error.clear();
            }
            Err(error) => self.glossary_error = error,
        }
    }

    fn toggle_entry(&mut self, term: &str) {
        self.term_edit = None;
        self.glossary_error.clear();
        self.glossary_form.toggle(term);
    }

    pub(super) fn poll_glossary(&mut self, tx: &mut Tx) -> bool {
        let form = &mut self.glossary_form;
        if self.pane != Pane::Glossary {
            form.pending_click = None;
            return false;
        }
        if std::mem::take(&mut form.reveal_new) {
            tx.scroll_into_view("alias-input");
            return true;
        }
        if let Some((term, deadline)) = form.pending_click.take() {
            if Instant::now() >= deadline {
                self.toggle_entry(&term);
                return true;
            }
            form.pending_click = Some((term, deadline));
        }
        false
    }

    fn add_alias(&self) {
        if self.glossary_form.alias.text.trim().is_empty() {
            return;
        }
        if let Some(term) = self.glossary_form.expanded.clone() {
            self.backend.send(Request::AddAlias {
                term,
                alias: self.glossary_form.alias.text.clone(),
            });
        }
    }
}

pub(super) fn pane(ui: &Ui, p: Paint) -> (Vec<El>, El) {
    let form = &ui.glossary_form;
    let entries = ui
        .glossary
        .as_ref()
        .map(|g| g.entries.as_slice())
        .unwrap_or_default();
    let count = text(format!("{} of {MAX_TERMS} terms", entries.len()))
        .font(p.numeric(p.k.ty.small))
        .color(p.muted());
    let add = controls::button(
        p,
        "new-term",
        if form.adding { "Cancel" } else { "+ Add term" },
        ButtonVariant::Contrast,
        |ui, tx| {
            ui.glossary_form.adding = !ui.glossary_form.adding;
            ui.glossary_error.clear();
            ui.term_edit = None;
            if ui.glossary_form.adding {
                tx.focus("glossary-input", false);
            }
        },
    );
    let search = TextInput::new(&form.search)
        .label("Search terms and aliases")
        .placeholder("Search terms and aliases")
        .leading_icon(&icons::SEARCH)
        .clear_button()
        .width(None)
        .on_edit(|ui: &mut Ui| &mut ui.glossary_form.search)
        .on_change(|ui: &mut Ui, _: &mut Tx| ui.term_edit = None)
        .build(p.k)
        .key("glossary-search")
        .grow(1.0)
        .shrink();
    let filter = SegmentedControl::new(
        &["All terms", "With aliases", "Suggestions"],
        Some(form.filter),
    )
    .label("Filter glossary")
    .fit()
    .on_pick(|ui: &mut Ui, i: usize, tx: &mut Tx| {
        tx.instant();
        ui.term_edit = None;
        ui.glossary_form.filter = i;
    })
    .build(p.k)
    .key("glossary-filter");
    let mut body = col()
        .key("glossary")
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .px(GUTTER)
        .pt(4.0)
        .pb(12.0)
        .gap(12.0)
        .child(row().gap(10.0).center_y().child(search).child(filter))
        .children(form.adding.then(|| add_term(ui, p)))
        .child(tester(ui, p));
    let managed = &ui.backend.managed_settings;
    let (send, provider) = ui
        .active_provider()
        .map_or((managed.send_vocabulary, managed.provider.as_str()), |p| {
            (p.send_vocabulary, p.name.as_str())
        });
    for (index, message) in logic::glossary_notes(ui.glossary.as_ref(), send, provider)
        .iter()
        .enumerate()
    {
        body = body.child(controls::note(
            p,
            &format!("note-{index}"),
            message,
            Tone::Neutral,
        ));
    }
    if !ui.glossary_error.is_empty() {
        body = body.child(controls::note(
            p,
            "glossary-error",
            &ui.glossary_error,
            Tone::Bad,
        ));
    }
    if !ui.number_error.is_empty() {
        body = body.child(controls::note(
            p,
            "number-error",
            &ui.number_error,
            Tone::Bad,
        ));
    }
    let query = form.search.text.trim().to_lowercase();
    let rows: Vec<_> = entries
        .iter()
        .filter_map(|entry| {
            let mut suggestions = suggestions(&entry.term);
            suggestions.retain(|s| !form.reserved.contains(s));
            form.matches(entry, &suggestions, &query)
                .then(|| entry_row(ui, p, entry, &suggestions))
        })
        .collect();
    if !rows.is_empty() {
        let terms = controls::raised(p, "terms")
            .role("list")
            .children(controls::separated(p, rows));
        body = body.child(controls::scroll_fill(
            p,
            "glossary-scroll",
            col().padding(2.0).pb(12.0).child(terms),
        ));
    } else if !entries.is_empty() {
        body = body.child(controls::empty_state(
            p,
            "no-match",
            &icons::SEARCH,
            "No matching terms",
            "Try another search or filter",
        ));
    }
    (vec![count, add], body)
}

fn add_term(ui: &Ui, p: Paint) -> El {
    let input = TextInput::new(&ui.glossary_input)
        .label("New glossary term")
        .placeholder("Preferred spelling")
        .width(None)
        .invalid(!ui.glossary_error.is_empty())
        .on_edit(|ui: &mut Ui| &mut ui.glossary_input)
        .on_change(|ui: &mut Ui, _: &mut Tx| {
            ui.glossary_error = logic::typing_glossary_error(&ui.glossary_input.text);
        })
        .on_submit(|ui: &mut Ui, _: &mut Tx| ui.add_glossary_term())
        .build(p.k)
        .key("glossary-input")
        .grow(1.0)
        .shrink();
    let save = Button::new("Add")
        .variant(ButtonVariant::Neutral)
        .disabled(ui.glossary_input.text.trim().is_empty())
        .on_press(|ui: &mut Ui| ui.add_glossary_term())
        .build(p.k)
        .key("glossary-add");
    row().gap(8.0).center_y().child(input).child(save)
}

fn tester(ui: &Ui, p: Paint) -> El {
    let form = &ui.glossary_form;
    let input = TextInput::new(&form.sentence)
        .label("Try a sentence")
        .clear_button()
        .placeholder("Open one password and review PR thirty.")
        .width(None)
        .on_edit(|ui: &mut Ui| &mut ui.glossary_form.sentence)
        .build(p.k)
        .key("example");
    let mode = match ui.number_mode {
        NumberMode::Original => "Original numbers",
        NumberMode::Technical => "Technical numbers",
        NumberMode::Always => "Always use digits",
    };
    let result = format_text(&form.sentence.text, &form.aliases, ui.number_mode);
    col()
        .gap(6.0)
        .pt(3.0)
        .child(
            row()
                .center_y()
                .child(
                    text("Try a sentence")
                        .font(p.k.ty.ui_medium)
                        .color(p.strong())
                        .grow(1.0),
                )
                .child(text(mode).font(p.k.ty.small).color(p.muted())),
        )
        .child(input)
        .child(
            row()
                .min_h(20.0)
                .gap(8.0)
                .center_y()
                .child(icon(&icons::CHEVRON_RIGHT, 14.0).color(p.muted()))
                .child(if result.is_empty() {
                    text("Preview local aliases and number formatting")
                        .color(p.muted())
                        .font(p.k.ty.small)
                } else {
                    text(result)
                        .color(p.accent())
                        .font(p.k.ty.ui_medium)
                        .wrap()
                        .max_lines(3)
                        .shrink()
                }),
        )
}

fn entry_row(ui: &Ui, p: Paint, entry: &Entry, suggestions: &[String]) -> El {
    let term = &entry.term;
    let open = ui.glossary_form.expanded.as_ref() == Some(term);
    let header = if ui.term_edit.as_ref() == Some(term) {
        rename(ui, p)
    } else {
        let label = if open {
            "Double-click name to rename".to_string()
        } else if !entry.aliases.is_empty() {
            entry.aliases.join(", ")
        } else {
            match suggestions.len() {
                0 => "No aliases".into(),
                1 => "1 suggestion".into(),
                n => format!("{n} suggestions"),
            }
        };
        let name = term.clone();
        let edit = term.clone();
        let term_label = text(term)
            .key("name")
            .font(p.k.ty.ui_medium)
            .color(p.strong())
            .truncate()
            .shrink()
            .cursor(rune::Cursor::Text)
            .help("Double-click to rename")
            .on_background_press(move |ui: &mut Ui, tx: &mut Tx| {
                if tx.press_clicks() == 1 {
                    let interval = Duration::from_secs_f64(tx.double_click_interval());
                    ui.glossary_form.pending_click =
                        Some((name.clone(), Instant::now() + interval));
                    tx.wake_after(interval);
                }
            })
            .on_double_press(move |ui: &mut Ui, tx: &mut Tx| {
                ui.glossary_form.pending_click = None;
                ui.begin_term_edit(&edit);
                tx.focus("term-edit", false);
            });
        let toggle = term.clone();
        let key_edit = term.clone();
        row()
            .key("summary")
            .h(44.0)
            .px(ROW_PX)
            .gap(12.0)
            .center_y()
            .label(term.clone())
            .expanded(open)
            .hover(p.k.c.hover)
            .focusable(true)
            .focus_on_press()
            .on_press(move |ui: &mut Ui, tx: &mut Tx| {
                ui.toggle_entry(&toggle);
                tx.focus_in(format!("term-{toggle}"), "summary", tx.by_keys());
            })
            .on_key(move |ui: &mut Ui, event: &KeyEvent, tx: &mut Tx| {
                if event.key != Key::Function(2) {
                    return false;
                }
                ui.glossary_form.pending_click = None;
                ui.begin_term_edit(&key_edit);
                tx.focus("term-edit", true);
                true
            })
            .child(term_label)
            .child(rune::spacer())
            .child(
                text(label)
                    .font(p.k.ty.small)
                    .color(p.muted())
                    .truncate()
                    .shrink(),
            )
            .child(
                icon(
                    if open {
                        &icons::CHEVRON_UP
                    } else {
                        &icons::CHEVRON_DOWN
                    },
                    14.0,
                )
                .color(p.muted()),
            )
    };
    col()
        .key(format!("term-{term}"))
        .role("listitem")
        .child(header)
        .children(open.then(|| editor(ui, p, entry, suggestions)))
}

fn rename(ui: &Ui, p: Paint) -> El {
    let input = TextInput::new(&ui.term_field)
        .label("Edit term")
        .width(None)
        .on_edit(|ui: &mut Ui| &mut ui.term_field)
        .on_submit(|ui: &mut Ui, _: &mut Tx| ui.commit_term_edit())
        .on_key(|ui: &mut Ui, event: &KeyEvent, _: &mut Tx| {
            if event.key != Key::Escape {
                return false;
            }
            ui.term_edit = None;
            ui.glossary_error.clear();
            true
        })
        .build(p.k)
        .key("term-edit")
        .grow(1.0)
        .shrink();
    row()
        .h(44.0)
        .px(ROW_PX)
        .gap(12.0)
        .center_y()
        .child(input)
        .child(
            text("Enter to save · Esc to cancel")
                .font(p.k.ty.small)
                .color(p.muted()),
        )
}

fn editor(ui: &Ui, p: Paint, entry: &Entry, suggestions: &[String]) -> El {
    let mut tags = row().flex_wrap().gaps(6.0, 6.0).center_y().child(
        text("Aliases")
            .font(p.k.ty.ui_medium)
            .color(p.strong())
            .pr(4.0),
    );
    if entry.aliases.is_empty() {
        tags = tags.child(text("None yet").font(p.k.ty.small).color(p.muted()));
    }
    for (i, alias) in entry.aliases.iter().enumerate() {
        let term = entry.term.clone();
        let removed = alias.clone();
        tags = tags.child(
            row()
                .key(format!("alias-{i}"))
                .center_y()
                .gap(3.0)
                .pl(9.0)
                .pr(2.0)
                .fill(p.k.c.layer_02)
                .radius(p.k.radius.md)
                .child(
                    text(alias)
                        .font(p.k.ty.small)
                        .color(p.text())
                        .truncate()
                        .shrink(),
                )
                .child(controls::icon_button(
                    p,
                    "remove-alias",
                    &icons::CLOSE,
                    &format!("Remove {alias}"),
                    move |ui, _| {
                        ui.backend.send(Request::RemoveAlias {
                            term: term.clone(),
                            alias: removed.clone(),
                        });
                    },
                )),
        );
    }
    let remove = entry.term.clone();
    let remove_term = controls::icon_button(
        p,
        "remove-term",
        &icons::TRASH,
        &format!("Remove {remove} and its aliases"),
        move |ui, _| {
            ui.term_edit = None;
            ui.backend.send(Request::RemoveGlossaryTerm(remove.clone()));
        },
    );
    let input = TextInput::new(&ui.glossary_form.alias)
        .label("New spoken alias")
        .placeholder("How do you say it?")
        .width(None)
        .on_edit(|ui: &mut Ui| &mut ui.glossary_form.alias)
        .on_submit(|ui: &mut Ui, _: &mut Tx| ui.add_alias())
        .build(p.k)
        .key("alias-input")
        .grow(1.0)
        .shrink();
    let add = Button::new("Add alias")
        .variant(ButtonVariant::Neutral)
        .disabled(ui.glossary_form.alias.text.trim().is_empty())
        .on_press(|ui: &mut Ui| ui.add_alias())
        .build(p.k)
        .key("add-alias");
    let mut body = col()
        .px(ROW_PX)
        .pb(16.0)
        .gap(10.0)
        .child(
            row()
                .center_y()
                .gap(8.0)
                .child(tags.grow(1.0).shrink().min_w(0.0))
                .child(remove_term),
        )
        .child(row().center_y().gap(8.0).child(input).child(add));
    if !suggestions.is_empty() {
        let picks = suggestions.iter().enumerate().map(|(i, alias)| {
            let target = entry.term.clone();
            let value = alias.clone();
            controls::small_button(
                p,
                &format!("suggestion-{i}"),
                &format!("+ {alias}"),
                ButtonVariant::Neutral,
                move |ui, _| {
                    ui.backend.send(Request::AddAlias {
                        term: target.clone(),
                        alias: value.clone(),
                    });
                },
            )
        });
        body = body.child(
            col()
                .gap(6.0)
                .child(
                    text("Suggestions · Select to accept")
                        .font(p.k.ty.small)
                        .color(p.muted()),
                )
                .child(row().flex_wrap().gaps(6.0, 6.0).children(picks)),
        );
    }
    body
}

pub(super) fn demo(ui: &mut Ui) {
    ui.set_pane(Pane::Glossary);
    ui.settle();
    ui.toggle_entry("1Password");
    ui.glossary_form.alias.replace_text("one password");
    ui.add_alias();
    ui.settle();
    ui.glossary_form
        .sentence
        .replace_text("Open one password and review PR thirty.");
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};

    #[test]
    fn row_expands_and_only_an_accepted_alias_changes_the_example() {
        let mut ui = Ui::new(true);
        ui.set_pane(Pane::Glossary);
        ui.settle();
        let sample = "Open one password and review PR thirty.";
        let result = |ui: &Ui| format_text(sample, &ui.glossary_form.aliases, ui.number_mode);
        assert_eq!(result(&ui), "Open one password and review PR 30.");

        ui.glossary_form.search.replace_text("1Password");
        let mut rt = Runtime::new(
            ui,
            super::super::view,
            super::super::MIN_SIZE,
            Env::new(true, 1.0),
        );
        rt.click("summary");
        assert_eq!(
            rt.state.glossary_form.expanded.as_deref(),
            Some("1Password")
        );
        rt.click("suggestion-0");
        rt.state.settle();
        assert_eq!(result(&rt.state), "Open 1Password and review PR 30.");
        rt.state.glossary_form.search.replace_text("one pass");
        rt.click("remove-alias");
        rt.state.settle();
        assert_eq!(result(&rt.state), "Open one password and review PR 30.");
    }

    #[test]
    fn double_click_edits_in_place_and_enter_commits() {
        let mut ui = Ui::new(true);
        demo(&mut ui);
        ui.glossary_form.search.replace_text("1Passwor");
        let mut rt = Runtime::new(
            ui,
            super::super::view,
            super::super::WINDOW_SIZE,
            Env::new(true, 1.0),
        );
        rt.click("name");
        rt.click("name");
        rt.frame(0.0);
        assert_eq!(rt.state.term_edit.as_deref(), Some("1Password"));
        rt.paste("1Password Pro");
        rt.frame(0.0);
        assert_eq!(rt.state.term_field.text, "1Password Pro");
        rt.key(Key::Enter.into());
        rt.frame(0.0);
        rt.state.settle();
        assert_eq!(
            rt.state.glossary_form.expanded.as_deref(),
            Some("1Password Pro")
        );
        assert_eq!(
            format_text(
                "one password",
                &rt.state.glossary_form.aliases,
                rt.state.number_mode
            ),
            "1Password Pro"
        );
        rt.click("summary");
        assert!(rt.state.glossary_form.expanded.is_none());
        rt.frame(0.0);
        rt.key(Key::Function(2).into());
        rt.frame(0.0);
        assert!(rt.state.term_edit.is_some());
        rt.key(Key::Escape.into());
        rt.frame(0.0);
        assert!(rt.state.term_edit.is_none());
    }

    #[test]
    fn number_choice_survives_pane_switches_with_cleanup_off() {
        let mut ui = Ui::new(true);
        ui.set_pane(Pane::Settings);
        ui.settle();
        let mut settings = ui.cleanup_settings();
        settings.enabled = false;
        ui.set_cleanup(settings);
        ui.backend.send(Request::SetNumberMode(NumberMode::Always));
        ui.set_pane(Pane::Glossary);
        ui.settle();
        assert!(!ui.cleanup_settings().enabled);
        assert_eq!(ui.number_mode, NumberMode::Always);
        assert_eq!(
            format_text("three examples", &ui.glossary_form.aliases, ui.number_mode),
            "3 examples"
        );
    }
}
