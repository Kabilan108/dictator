//! Which marks a keyframe shows, what they are called, and finding one again.
//!
//! Ported from Hex cf8a0e942 `crates/capture/src/{sketch,agent_context}.rs`
//! (MIT; see `LICENSE`).

use serde_json::{Value, json};

use super::text::format_clock;
use crate::capture::model::{Annotation, InkColor, Keyframe, Mark, Shape};

/// The circled number for the `n`th mark, from 1.
pub fn circled(n: usize) -> String {
    match u32::try_from(n) {
        Ok(n @ 1..=20) => char::from_u32(0x2460 + n - 1).map(String::from),
        _ => None,
    }
    .unwrap_or_else(|| format!("({n})"))
}

/// The marks a keyframe shows, in the order they were drawn.
pub fn marks_on<'a>(keyframe: &Keyframe, marks: &'a [Mark]) -> Vec<&'a Mark> {
    let mut shown: Vec<&Mark> = marks
        .iter()
        .filter(|mark| {
            keyframe.mark_id.as_ref() == Some(&mark.id)
                || (!keyframe.file.is_empty() && mark.frame.as_ref() == Some(&keyframe.file))
        })
        .collect();
    shown.sort_by_key(|mark| mark.t0);
    shown
}

/// The marks on a keyframe with the number each is shown by. Only frames with
/// several marks number them, and a pin keeps the number drawn on it: a second
/// number beside it would be read as the pin's.
pub fn numbered<'a>(keyframe: &Keyframe, marks: &'a [Mark]) -> Vec<(&'a Mark, Option<usize>)> {
    let shown = marks_on(keyframe, marks);
    let several = shown.iter().filter(|mark| mark.pin.is_none()).count() > 1;
    let mut next = 0;
    shown
        .into_iter()
        .map(|mark| {
            if mark.pin.is_some() || !several {
                return (mark, None);
            }
            next += 1;
            (mark, Some(next))
        })
        .collect()
}

pub fn color_name(color: InkColor) -> &'static str {
    match color {
        InkColor::Red => "red",
        InkColor::Yellow => "yellow",
        InkColor::Green => "green",
        InkColor::Blue => "blue",
        InkColor::White => "white",
    }
}

/// What a mark is, as the analysis described it.
pub fn mark_text(mark: &Mark) -> String {
    if !mark.description.trim().is_empty() {
        return mark.description.trim().to_owned();
    }
    let [x0, y0, x1, y1] = mark.box_norm;
    let color = color_name(mark.color);
    let at = |[x, y]: [f32; 2]| format!("(x {x:.2}, y {y:.2})");
    let region = format!("x {x0:.2}–{x1:.2}, y {y0:.2}–{y1:.2}");
    let ends = || {
        format!(
            "from {} to {}",
            at(mark.from.unwrap_or([x0, y0])),
            at(mark.to.unwrap_or([x1, y1]))
        )
    };
    let middle = at([(x0 + x1) / 2.0, (y0 + y1) / 2.0]);
    match mark.shape {
        Shape::Circle => format!("{color} circle around {region}"),
        Shape::Rectangle => format!("{color} rectangle around {region}"),
        Shape::Underline => format!("{color} underline at {region}"),
        Shape::Line => format!("{color} line {}", ends()),
        Shape::Arrow => format!("{color} arrow {}", ends()),
        Shape::Tap => format!("{color} dot at {middle}"),
        Shape::Mark => format!("{color} mark over {region}"),
        Shape::Pin => match mark.pin {
            Some(pin) => format!("{color} pin {pin} at {middle}"),
            None => format!("{color} pin at {middle}"),
        },
    }
}

/// `✎② 0:09 blue arrow from … to …`
pub fn mark_label(mark: &Mark, number: Option<usize>) -> String {
    format!(
        "✎{} {} {}",
        number.map(circled).unwrap_or_default(),
        format_clock(mark.t0),
        mark_text(mark)
    )
}

/// A mark as the summary names it.
#[derive(Clone, Debug)]
pub struct MarkEntry<'a> {
    pub mark: &'a Mark,
    /// The number of the keyframe that shows it.
    pub keyframe: Option<usize>,
    pub number: Option<usize>,
}

impl MarkEntry<'_> {
    /// `#2 ✎② 0:09 blue arrow from … to … · m2`
    pub fn line(&self) -> String {
        let frame = self
            .keyframe
            .map_or_else(|| "#-".to_owned(), |k| format!("#{k}"));
        format!(
            "{frame} {} · {}",
            mark_label(self.mark, self.number),
            self.mark.id
        )
    }

    pub fn json(&self) -> Value {
        json!({
            "id": self.mark.id,
            "keyframe": self.keyframe,
            "number": self.number,
            "pin": self.mark.pin,
            "t0": self.mark.t0,
            "t1": self.mark.t1,
            "time": format_clock(self.mark.t0),
            "shape": self.mark.shape,
            "color": self.mark.color,
            "box": self.mark.box_norm,
            "from": self.mark.from,
            "to": self.mark.to,
            "strokes": self.mark.strokes.len(),
            "text": mark_text(self.mark),
            "frame": self.mark.frame,
        })
    }
}

/// Every mark in time order, numbered as the summary numbers them.
pub fn mark_entries(annotation: &Annotation) -> Vec<MarkEntry<'_>> {
    let mut entries: Vec<MarkEntry> = annotation
        .marks
        .iter()
        .map(|mark| {
            let shown = annotation.keyframes.iter().find_map(|keyframe| {
                numbered(keyframe, &annotation.marks)
                    .into_iter()
                    .find(|(shown, _)| shown.id == mark.id)
                    .map(|(_, number)| (keyframe.index, number))
            });
            MarkEntry {
                mark,
                keyframe: shown.map(|(index, _)| index),
                number: shown.and_then(|(_, number)| number),
            }
        })
        .collect();
    entries.sort_by_key(|entry| entry.mark.t0);
    entries
}

/// The mark `query` names: its id (`m2`), `pin 3`, or its number in the
/// summary (`2` or `②`), on `keyframe` when given.
pub fn find_mark<'a>(
    annotation: &'a Annotation,
    query: &str,
    keyframe: Option<usize>,
) -> Result<MarkEntry<'a>, String> {
    let entries = mark_entries(annotation);
    let query = query.trim().trim_start_matches('✎');
    if let Some(entry) = entries.iter().find(|entry| entry.mark.id == query) {
        return Ok(entry.clone());
    }
    let on_frame = |entry: &&MarkEntry| keyframe.is_none_or(|k| entry.keyframe == Some(k));
    let pick = |found: Vec<&MarkEntry<'a>>, name: &str| match found.as_slice() {
        [one] => Ok((*one).clone()),
        [] => Err(match keyframe {
            Some(k) => format!("keyframe #{k} has no {name}"),
            None => format!("this capture has no {name}"),
        }),
        many => Err(format!(
            "{name} is on several keyframes ({}); name the keyframe too, or use the mark's id",
            many.iter()
                .map(|entry| entry.line())
                .collect::<Vec<_>>()
                .join("; ")
        )),
    };
    let pin = query
        .to_ascii_lowercase()
        .strip_prefix("pin")
        .and_then(|rest| rest.trim().trim_start_matches('#').parse::<u32>().ok());
    if let Some(pin) = pin {
        let found = entries
            .iter()
            .filter(|entry| entry.mark.pin == Some(pin))
            .filter(on_frame)
            .collect();
        return pick(found, &format!("pin {pin}"));
    }
    let number = query
        .parse::<usize>()
        .ok()
        .or_else(|| (1..=20).find(|&n| circled(n) == query))
        .ok_or_else(|| format!("“{query}” is neither a mark's number nor its id"))?;
    let shown: Vec<&MarkEntry> = entries
        .iter()
        .filter(|entry| entry.number == Some(number))
        .filter(on_frame)
        .collect();
    if !shown.is_empty() {
        return pick(shown, &format!("mark {}", circled(number)));
    }
    // A keyframe's only mark has no number on it, but is still its first; and
    // someone asking for mark 3 of a capture of pins means pin 3.
    let unnumbered = entries
        .iter()
        .filter(on_frame)
        .filter(|entry| match entry.mark.pin {
            Some(pin) => pin as usize == number,
            None => number == 1 && entry.number.is_none(),
        })
        .collect();
    pick(unnumbered, &format!("mark {number}"))
}

#[cfg(test)]
mod tests {
    use super::super::fixture;
    use super::*;

    #[test]
    fn marks_are_found_by_every_name_the_summary_gives_them() {
        let annotation = fixture::annotation();
        for (query, keyframe, id) in [
            ("m1", None, "m1"),
            ("1", None, "m1"),
            ("②", None, "m2"),
            ("✎②", Some(1), "m2"),
            ("pin 1", None, "m3"),
            ("Pin #1", None, "m3"),
            ("1", Some(4), "m3"),
        ] {
            let found = find_mark(&annotation, query, keyframe);
            assert_eq!(found.map(|e| e.mark.id.as_str()), Ok(id), "{query}");
        }
        for (query, why) in [
            ("7", "this capture has no mark 7"),
            ("pin 4", "this capture has no pin 4"),
            ("arrow", "“arrow” is neither a mark's number nor its id"),
        ] {
            assert_eq!(find_mark(&annotation, query, None).unwrap_err(), why);
        }
    }

    #[test]
    fn a_number_on_two_keyframes_needs_the_keyframe() {
        let mut annotation = fixture::annotation();
        for (id, t0) in [("m4", 6_100), ("m5", 6_200)] {
            let mut mark = annotation.marks[0].clone();
            mark.id = id.into();
            mark.t0 = t0;
            mark.frame = Some(annotation.keyframes[1].file.clone());
            annotation.marks.push(mark);
        }
        let error = find_mark(&annotation, "2", None).unwrap_err();
        assert!(
            error.contains("several keyframes") && error.contains("· m5"),
            "{error}"
        );
        assert_eq!(find_mark(&annotation, "2", Some(2)).unwrap().mark.id, "m5");
    }

    #[test]
    fn numbers_past_twenty_are_still_readable() {
        assert_eq!(circled(1), "①");
        assert_eq!(circled(20), "⑳");
        assert_eq!(circled(21), "(21)");
    }
}
