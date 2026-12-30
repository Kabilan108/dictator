//! What each key does while drawing. `capture.drawing_keys` in the settings
//! changes them one by one. Escape always puts the pen away, and undo works
//! with Ctrl as well.

use serde::{Deserialize, Serialize};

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

    /// Ready to show.
    pub fn validate(&self) -> Result<(), String> {
        let all = self.all();
        for (index, (name, _, key)) in all.iter().enumerate() {
            if !key.is_ascii_lowercase() && !key.is_ascii_digit() {
                return Err(format!("The key for {name} must be a letter or a digit"));
            }
            if let Some((other, ..)) = all[..index].iter().find(|(_, _, used)| used == key) {
                return Err(format!("{key} is the key for both {other} and {name}"));
            }
        }
        Ok(())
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
}
