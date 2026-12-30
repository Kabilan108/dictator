//! What each key does while drawing. `capture.drawing_keys` in the settings
//! changes them one by one. Escape always puts the pen away, and undo works
//! with Ctrl as well.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::model::{InkColor, Tool};

/// What a key asks for while drawing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DrawingAction {
    Tool(Tool),
    Color(InkColor),
    Undo,
    Clear,
}

/// One letter or digit for each action, in lower case.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DrawingKeys {
    pub pen: char,
    pub pin: char,
    pub arrow: char,
    pub rectangle: char,
    pub undo: char,
    pub clear: char,
    pub red: char,
    pub yellow: char,
    pub green: char,
    pub blue: char,
    pub white: char,
}

/// Keys that differ from others, by the name of what they do.
pub type Changes = BTreeMap<String, char>;

impl Default for DrawingKeys {
    fn default() -> Self {
        Self {
            pen: 'q',
            pin: 'w',
            arrow: 'a',
            rectangle: 'r',
            undo: 'z',
            clear: 'c',
            red: '1',
            yellow: '2',
            green: '3',
            blue: '4',
            white: '5',
        }
    }
}

impl DrawingKeys {
    /// Every action's name in the settings, what it does and its key, in the
    /// order to show them.
    pub fn all(&self) -> [(&'static str, DrawingAction, char); 11] {
        use DrawingAction::{Clear, Color, Tool as Pick, Undo};
        [
            ("pen", Pick(Tool::Pen), self.pen),
            ("pin", Pick(Tool::Pin), self.pin),
            ("arrow", Pick(Tool::Arrow), self.arrow),
            ("rectangle", Pick(Tool::Rectangle), self.rectangle),
            ("undo", Undo, self.undo),
            ("clear", Clear, self.clear),
            ("red", Color(InkColor::Red), self.red),
            ("yellow", Color(InkColor::Yellow), self.yellow),
            ("green", Color(InkColor::Green), self.green),
            ("blue", Color(InkColor::Blue), self.blue),
            ("white", Color(InkColor::White), self.white),
        ]
    }

    /// The key for `action`, for a button's label.
    pub fn key(&self, action: DrawingAction) -> char {
        let all = self.all();
        let found = all.into_iter().find(|(_, known, _)| *known == action);
        found.map_or(' ', |(_, _, key)| key)
    }

    pub fn action(&self, key: char) -> Option<DrawingAction> {
        let key = key.to_ascii_lowercase();
        let all = self.all();
        let found = all.into_iter().find(|(_, _, known)| *known == key);
        found.map(|(_, action, _)| action)
    }

    /// The key of the action with this name in the settings.
    fn slot(&mut self, name: &str) -> Option<&mut char> {
        Some(match name {
            "pen" => &mut self.pen,
            "pin" => &mut self.pin,
            "arrow" => &mut self.arrow,
            "rectangle" => &mut self.rectangle,
            "undo" => &mut self.undo,
            "clear" => &mut self.clear,
            "red" => &mut self.red,
            "yellow" => &mut self.yellow,
            "green" => &mut self.green,
            "blue" => &mut self.blue,
            "white" => &mut self.white,
            _ => return None,
        })
    }

    pub fn set(&mut self, name: &str, key: char) {
        if let Some(slot) = self.slot(name) {
            *slot = key;
        }
    }

    pub fn apply(&mut self, changes: &Changes) {
        for (name, key) in changes {
            self.set(name, *key);
        }
    }

    /// What makes these keys out of `under`.
    pub fn changes_from(&self, under: &Self) -> Changes {
        let pairs = self.all().into_iter().zip(under.all());
        pairs
            .filter(|((.., wanted), (.., old))| wanted != old)
            .map(|((name, _, key), _)| (name.to_owned(), key))
            .collect()
    }

    /// Reads changes to these keys. One that cannot be is left out, and
    /// `problem` hears its name and why.
    pub fn read_changes(
        &self,
        map: &Map<String, Value>,
        mut problem: impl FnMut(&str, String),
    ) -> Changes {
        let mut changes = Changes::new();
        for (name, value) in map.iter().filter(|(_, value)| !value.is_null()) {
            if self.clone().slot(name).is_none() {
                problem(name, "drawing has no such key".into());
                continue;
            }
            let mut chars = value.as_str().unwrap_or_default().chars();
            match (chars.next(), chars.next()) {
                (Some(key), None) if key.is_ascii_alphanumeric() => {
                    changes.insert(name.clone(), key.to_ascii_lowercase());
                }
                _ => problem(name, "it must be one letter or digit".into()),
            }
        }
        // Only all of them together say which key is used twice: two actions
        // may swap theirs.
        loop {
            let mut keys = self.clone();
            keys.apply(&changes);
            let Some((first, second, key)) = keys.doubled() else {
                return changes;
            };
            let (dropped, taker) = if changes.contains_key(second) {
                (second, first)
            } else {
                (first, second)
            };
            problem(dropped, format!("{key} is the key for {taker}"));
            changes.remove(dropped);
        }
    }

    fn doubled(&self) -> Option<(&'static str, &'static str, char)> {
        let all = self.all();
        all.iter().enumerate().find_map(|(index, (name, _, key))| {
            let (first, ..) = all[..index].iter().find(|(.., used)| used == key)?;
            Some((*first, *name, *key))
        })
    }

    /// Ready to show.
    pub fn validate(&self) -> Result<(), String> {
        for (name, _, key) in self.all() {
            if !key.is_ascii_lowercase() && !key.is_ascii_digit() {
                return Err(format!("The key for {name} must be a letter or a digit"));
            }
        }
        match self.doubled() {
            Some((first, second, key)) => {
                Err(format!("{key} is the key for both {first} and {second}"))
            }
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_usual_keys_are_all_different_and_find_their_actions() {
        let keys = DrawingKeys::default();
        keys.validate().unwrap();
        for (_, action, key) in keys.all() {
            assert_eq!(keys.action(key), Some(action));
            assert_eq!(keys.action(key.to_ascii_uppercase()), Some(action));
            assert_eq!(keys.key(action), key);
        }
        assert_eq!(keys.action('x'), None);
    }

    #[test]
    fn a_key_can_be_changed_alone_but_not_used_twice() {
        let keys: DrawingKeys = serde_json::from_str(r#"{"pin":"n"}"#).unwrap();
        keys.validate().unwrap();
        assert_eq!((keys.pin, keys.pen), ('n', 'q'));
        let twice: DrawingKeys = serde_json::from_str(r#"{"pin":"q"}"#).unwrap();
        assert!(twice.validate().unwrap_err().contains("both pen and pin"));
        let not_a_key: DrawingKeys = serde_json::from_str(r#"{"pin":"!"}"#).unwrap();
        assert!(not_a_key.validate().is_err());
    }

    #[test]
    fn changes_are_read_together_and_a_bad_one_leaves_the_others() {
        let read = |changes: Value| {
            let mut problems = Vec::new();
            let map = changes.as_object().unwrap();
            let changes = DrawingKeys::default().read_changes(map, |name, why| {
                problems.push(format!("{name}: {why}"));
            });
            let mut keys = DrawingKeys::default();
            keys.apply(&changes);
            keys.validate().unwrap();
            assert_eq!(keys.changes_from(&DrawingKeys::default()), changes);
            (changes.into_iter().collect::<Vec<_>>(), problems)
        };
        let change = |name: &str, key| (name.to_owned(), key);

        let swapped = read(serde_json::json!({"pen": "w", "pin": "Q", "red": null}));
        assert_eq!(
            swapped,
            (vec![change("pen", 'w'), change("pin", 'q')], vec![])
        );

        let (changes, problems) = read(serde_json::json!({
            "pen": "w", "arrow": "x", "clear": "x", "undo": "zz", "blue": 4, "brush": "b"
        }));
        assert_eq!(changes, [change("arrow", 'x')]);
        assert_eq!(
            problems,
            [
                "blue: it must be one letter or digit",
                "brush: drawing has no such key",
                "undo: it must be one letter or digit",
                "pen: w is the key for pin",
                "clear: x is the key for arrow",
            ]
        );
    }
}
