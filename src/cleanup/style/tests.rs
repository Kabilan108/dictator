use super::*;

const STYLES: [CleanupStyle; 3] = [
    CleanupStyle::Prose,
    CleanupStyle::Casual,
    CleanupStyle::Notes,
];

/// The three styles' output for one dictation, in the order Prose, Casual,
/// Notes.
fn styled(text: &str, language: &str) -> [String; 3] {
    STYLES.map(|style| format(text, style, language))
}

#[test]
fn empty_dictations_stay_empty() {
    for style in STYLES {
        assert_eq!(format("", style, "en"), "");
        assert_eq!(format("  \n\t ", style, "en"), "");
    }
}

/// Ordinary short dictations read differently in each style.
#[test]
fn styles_differ_on_ordinary_short_dictation() {
    assert_eq!(
        styled("Sounds good, see you at 5.", "en"),
        [
            "Sounds good, see you at 5.",
            "sounds good, see you at 5",
            "Sounds good, see you at 5",
        ]
    );
    assert_eq!(
        styled("Um, buy milk. Call the dentist. Book the flights.", "en"),
        [
            "Buy milk. Call the dentist. Book the flights.",
            "buy milk. call the dentist. book the flights",
            "- Buy milk\n- Call the dentist\n- Book the flights",
        ]
    );
    assert_eq!(
        styled("I'll be there in 10.", "en"),
        [
            "I'll be there in 10.",
            "i'll be there in 10",
            "I'll be there in 10",
        ]
    );
    assert_eq!(
        styled("i'm running late start without me", "en"),
        [
            "I'm running late start without me.",
            "i'm running late start without me",
            "I'm running late start without me",
        ]
    );
}

/// Every style keeps an address whole: no capital after its
/// dots, none on it at a sentence start, and no full stop after an address
/// said alone.
#[test]
fn styles_keep_an_address_whole() {
    assert_eq!(
        format("john@gmail.com", CleanupStyle::Prose, "en"),
        "john@gmail.com"
    );
    assert_eq!(
        format("send it to john@gmail.com", CleanupStyle::Prose, "en"),
        "Send it to john@gmail.com."
    );
    assert_eq!(
        format("john@gmail.com is mine. call me", CleanupStyle::Prose, "en"),
        "john@gmail.com is mine. Call me."
    );
    assert_eq!(
        format("Mail john@gmail.com", CleanupStyle::Casual, "en"),
        "mail john@gmail.com"
    );
    assert_eq!(
        format(
            "bullet john@gmail.com bullet call Ravi",
            CleanupStyle::Notes,
            "en"
        ),
        "- john@gmail.com\n- Call Ravi"
    );
    assert_eq!(
        format("Hello. world! ok? yes", CleanupStyle::Prose, "en"),
        "Hello. World! Ok? Yes."
    );
}

/// The styles trim each language's own hesitation sounds, never a word ("e"
/// is "and" in Spanish, "eh" is "anyway" in German).
#[test]
fn styles_trim_spanish_and_german_hesitations() {
    assert_eq!(
        format(
            "Mmm, creo que sí, eh, pero no estoy seguro.",
            CleanupStyle::Prose,
            "es-ES"
        ),
        "Creo que sí, pero no estoy seguro."
    );
    assert_eq!(
        format("Eh, ¿qué tal? Padre e hijo.", CleanupStyle::Prose, "es-ES"),
        "¿Qué tal? Padre e hijo."
    );
    assert_eq!(
        format("Äh, das ist eh egal.", CleanupStyle::Prose, "de-DE"),
        "Das ist eh egal."
    );
}

/// "er" is Norwegian for "is"; English trims it as a filler, Norwegian must
/// not. Portuguese "um" is "a", and a language without a filler list trims
/// nothing.
#[test]
fn filler_trimming_follows_the_dictation_language() {
    assert_eq!(
        format("det er bra, eh, vi ses", CleanupStyle::Prose, "nb-NO"),
        "Det er bra, vi ses."
    );
    assert_eq!(
        format("er I think so", CleanupStyle::Prose, "en-US"),
        "I think so."
    );
    assert_eq!(
        format("um café, por favor", CleanupStyle::Casual, "pt-BR"),
        "um café, por favor"
    );
    assert_eq!(
        format("um let's go", CleanupStyle::Prose, "en"),
        "Let's go."
    );
    // "auto" and an empty language say nothing, so they are not English:
    // no fillers go, and the English-only rules stay out.
    for unknown in ["auto", "", "AUTO"] {
        assert_eq!(
            format("um let's go", CleanupStyle::Prose, unknown),
            "Um let's go.",
            "{unknown:?}"
        );
        assert_eq!(
            format("i think it's gonna work", CleanupStyle::Prose, unknown),
            "I think it's gonna work.",
            "{unknown:?}"
        );
    }
    assert!(is_english("en"));
    assert!(is_english("en-US"));
    assert!(is_english("en_GB"));
    assert!(!is_english("auto"));
    assert!(!is_english(""));
    assert!(!is_english("de"));
}

/// The filler patterns count every leading vowel, so a repeated one still
/// matches Hex's alternation.
#[test]
fn repeated_filler_vowels_are_trimmed() {
    assert_eq!(format("Eeh, hola.", CleanupStyle::Prose, "es-ES"), "Hola.");
    assert_eq!(format("Eem, hola.", CleanupStyle::Prose, "es-ES"), "Hola.");
    assert_eq!(
        format("Ääh, das ist gut.", CleanupStyle::Prose, "de-DE"),
        "Das ist gut."
    );
    assert_eq!(
        format("Øøh, det er bra.", CleanupStyle::Prose, "nb-NO"),
        "Det er bra."
    );
}

/// A bare apostrophe after "i" is no pronoun, so it is neither Prose's "I"
/// nor Casual's "i".
#[test]
fn a_bare_apostrophe_after_i_blocks_recasing() {
    assert_eq!(format("say i'", CleanupStyle::Prose, "en"), "Say i'.");
    assert_eq!(format("say I'", CleanupStyle::Casual, "en"), "say I'");
    assert_eq!(format("i'm ready", CleanupStyle::Prose, "en"), "I'm ready.");
}

/// Prose writes full sentences: "I", a capital and an ending for each
/// paragraph, in Chinese with "。" (never a second mark after one).
#[test]
fn polished_writes_full_sentences() {
    assert_eq!(
        format("erm i think i'll go, it's fine", CleanupStyle::Prose, "en"),
        "I think I'll go, it's fine."
    );
    assert_eq!(
        format("first line\nsecond line", CleanupStyle::Prose, "en"),
        "First line.\nSecond line."
    );
    assert_eq!(
        format("Shopping list:", CleanupStyle::Prose, "en"),
        "Shopping list:"
    );
    assert_eq!(
        format("好的，明天见。", CleanupStyle::Prose, "zh-CN"),
        "好的，明天见。"
    );
    assert_eq!(
        format("好的，明天见", CleanupStyle::Prose, "zh-CN"),
        "好的，明天见。"
    );
    // "i" is English only.
    assert_eq!(
        format("i ragazzi", CleanupStyle::Prose, "it-IT"),
        "I ragazzi."
    );
    assert_eq!(
        format("dimmi i nomi", CleanupStyle::Prose, "it-IT"),
        "Dimmi i nomi."
    );
}

/// Casual texts: sentences may start lowercase, "I" is "i", an opening
/// interjection loses its comma, and a short message its final full stop.
/// Acronyms, names inside a sentence and words with inner capitals keep
/// their case.
#[test]
fn casual_texts() {
    assert_eq!(
        format(
            "Yeah, I'll text John about the iPhone order tomorrow.",
            CleanupStyle::Casual,
            "en"
        ),
        "yeah i'll text John about the iPhone order tomorrow"
    );
    assert_eq!(
        format("I think I can, i.e. maybe.", CleanupStyle::Casual, "en"),
        "i think i can, i.e. maybe"
    );
    assert_eq!(
        format("OK, can you send me the deck?", CleanupStyle::Casual, "en"),
        "ok can you send me the deck?"
    );
    assert_eq!(
        format("NASA launched it. Wow!", CleanupStyle::Casual, "en"),
        "NASA launched it. wow!"
    );
    assert_eq!(
        format("iPhone is charged.", CleanupStyle::Casual, "en"),
        "iPhone is charged"
    );
    // Longer than a short message: four sentences, or more than one line,
    // keep the full stop.
    assert_eq!(
        format("One. Two. Three. Four.", CleanupStyle::Casual, "en"),
        "one. two. three. four."
    );
    assert_eq!(
        format("Hi.\nSee you.", CleanupStyle::Casual, "en"),
        "hi.\nsee you."
    );
    // Interjections are English; Chinese drops its final "。".
    assert_eq!(
        format("Sí, claro.", CleanupStyle::Casual, "es-ES"),
        "sí, claro"
    );
    assert_eq!(
        format("好的，明天见。", CleanupStyle::Casual, "zh-CN"),
        "好的，明天见"
    );
    assert_eq!(
        format("One. Two. Three.", CleanupStyle::Casual, "en"),
        "one. two. three"
    );
}

/// Notes writes concise lines, and a list when there are several items.
#[test]
fn notes_list_several_items_concisely() {
    assert_eq!(
        format("Call the dentist tomorrow at 9.", CleanupStyle::Notes, "en"),
        "Call the dentist tomorrow at 9"
    );
    assert_eq!(
        format("Can you send the deck?", CleanupStyle::Notes, "en"),
        "Can you send the deck?"
    );
    assert_eq!(
        format("Yeah, I'll call Ravi.", CleanupStyle::Notes, "en"),
        "I'll call Ravi"
    );
    assert_eq!(
        format(
            "So, first, buy milk. And then call the dentist.",
            CleanupStyle::Notes,
            "en"
        ),
        "- Buy milk\n- Call the dentist"
    );
    assert_eq!(
        format(
            "Shopping list: eggs, milk, and bread.",
            CleanupStyle::Notes,
            "en"
        ),
        "Shopping list:\n- Eggs\n- Milk\n- Bread"
    );
    // No list from an abbreviation's full stop or a colon before a sentence.
    assert_eq!(
        format(
            "Dr. Patel called. Call her back.",
            CleanupStyle::Notes,
            "en"
        ),
        "- Dr. Patel called\n- Call her back"
    );
    assert_eq!(
        format("Note: the build is green.", CleanupStyle::Notes, "en"),
        "Note: the build is green"
    );
    // Spoken markers decide the lines when there are any; Chinese splits at
    // "。".
    assert_eq!(
        format(
            "todo bullet ship it. Then tag it bullet tell Ravi",
            CleanupStyle::Notes,
            "en"
        ),
        "Todo\n- Ship it. Then tag it\n- Tell Ravi"
    );
    assert_eq!(
        format("买牛奶。给妈妈打电话。", CleanupStyle::Notes, "zh-CN"),
        "- 买牛奶\n- 给妈妈打电话"
    );
}

/// A colon list splits the last "and" and "or" by the separator's own
/// length, so "or" never eats a byte of the next item.
#[test]
fn notes_splits_a_colon_list_on_or_without_losing_bytes() {
    assert_eq!(
        format(
            "Shopping list: eggs, milk or bread.",
            CleanupStyle::Notes,
            "en"
        ),
        "Shopping list:\n- Eggs\n- Milk\n- Bread"
    );
    assert_eq!(
        format("List: a, b, x or é", CleanupStyle::Notes, "en"),
        "List:\n- A\n- B\n- X\n- É"
    );
}

/// Spoken "new line", "new paragraph", and "bullet" markers become lines in
/// Notes.
#[test]
fn notes_hears_spoken_line_and_bullet_markers() {
    assert_eq!(
        format(
            "Groceries new line milk new paragraph then eggs",
            CleanupStyle::Notes,
            "en"
        ),
        "Groceries\nMilk\n\nEggs"
    );
}

/// The first pass of the shared decision: every style leaves a dictation
/// that is already one clean sentence alone, apart from case and its final
/// stop.
#[test]
fn an_already_clean_sentence_only_changes_case_and_stop() {
    assert_eq!(
        styled("We meet at noon.", "en"),
        ["We meet at noon.", "we meet at noon", "We meet at noon",]
    );
}

/// A spoken bullet at the start leaves no blank line before the list.
#[test]
fn spoken_bullets_at_the_start_do_not_leave_a_blank_line() {
    assert_eq!(
        format("bullet ship it bullet tag it", CleanupStyle::Notes, "en"),
        "- Ship it\n- Tag it"
    );
}

/// All-caps acronyms like "ER" are not treated as hesitation fillers, while
/// lowercase and title-case fillers still are.
#[test]
fn all_caps_acronyms_are_not_stripped_as_fillers() {
    assert_eq!(
        styled("I went to the ER.", "en"),
        ["I went to the ER.", "i went to the ER", "I went to the ER",]
    );
    assert_eq!(
        format("Um, check the ER and UH alerts.", CleanupStyle::Prose, "en"),
        "Check the ER and UH alerts."
    );
}
