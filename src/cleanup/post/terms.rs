//! Word lists that keep vocabulary joins to technical identifiers: common
//! short English words never join, and only kebab-case slugs that read as
//! technical (react-query, date-fns) join their spoken halves.

/// Known 3-4 character technical identifiers, CLI commands, and file/protocol
/// tokens that are unambiguous in developer contexts even when written in
/// lowercase. Kept sorted for binary search.
const KNOWN_SHORT_TECH_TERMS: &[&str] = &[
    "abi", "aot", "api", "asr", "ast", "awk", "cdn", "cli", "cpp", "cpu", "cuda", "deno", "dns",
    "dom", "env", "eof", "ffi", "gguf", "git", "gpu", "grpc", "hmac", "hpp", "ide", "ipc", "itn",
    "jest", "jit", "json", "jsx", "jwt", "lldb", "llm", "lua", "mcp", "mdx", "nan", "nix", "npm",
    "nvim", "nvme", "oidc", "onnx", "orm", "pnpm", "rgba", "rocm", "rpc", "saml", "scp", "sdk",
    "sed", "simd", "sql", "srgb", "ssh", "ssl", "tcp", "tdt", "tls", "tmux", "toml", "totp",
    "trpc", "tsx", "udp", "ulid", "uri", "url", "utf8", "uuid", "vad", "vite", "wasm", "wer",
    "wgsl", "yaml", "yml", "zer", "zig", "zod", "zsh", "zstd",
];

/// Common 1-4 letter English prose words that must never enter fuzzy short-term
/// acoustic biasing without an explicit `sounds_like` spelling. Kept sorted.
const SHORT_ENGLISH_STOPWORDS: &[&str] = &[
    "a", "act", "add", "age", "ago", "aid", "aim", "air", "all", "also", "am", "an", "and", "any",
    "are", "area", "arm", "army", "art", "as", "ask", "at", "away", "baby", "back", "bad", "bag",
    "ball", "band", "bank", "bar", "base", "bath", "be", "bear", "beat", "bed", "been", "bell",
    "belt", "best", "bet", "bid", "big", "bill", "bird", "bit", "blow", "blue", "boat", "body",
    "bond", "bone", "book", "born", "boss", "both", "bowl", "box", "boy", "bug", "burn", "bus",
    "busy", "but", "buy", "by", "cab", "call", "calm", "came", "camp", "can", "cap", "car", "card",
    "care", "case", "cash", "cast", "cat", "cell", "chat", "chip", "city", "club", "coal", "coat",
    "code", "cold", "come", "cook", "cool", "cope", "copy", "core", "cost", "cow", "crew", "crop",
    "cry", "cup", "cut", "dad", "dark", "data", "date", "dawn", "day", "days", "dead", "deal",
    "dear", "debt", "deep", "deny", "desk", "dial", "did", "die", "diet", "dig", "dim", "dip",
    "dirt", "disc", "disk", "do", "does", "dog", "done", "door", "dose", "dot", "down", "draw",
    "drew", "drop", "dry", "dual", "due", "dust", "duty", "each", "ear", "earn", "ease", "east",
    "easy", "eat", "edge", "edit", "egg", "else", "end", "era", "even", "ever", "exit", "eye",
    "face", "fact", "fail", "fair", "fall", "fan", "far", "farm", "fast", "fat", "fate", "fear",
    "fed", "fee", "feed", "feel", "feet", "fell", "felt", "few", "file", "fill", "film", "find",
    "fine", "fire", "firm", "fish", "fit", "five", "fix", "flat", "flew", "flow", "fly", "fog",
    "folk", "food", "foot", "for", "form", "fort", "four", "fox", "free", "from", "fuel", "full",
    "fun", "fund", "fur", "gain", "game", "gap", "gas", "gate", "gave", "gear", "gene", "get",
    "gift", "girl", "give", "glad", "go", "goal", "goes", "gold", "gone", "good", "got", "gray",
    "grew", "grey", "grow", "gulf", "gum", "gun", "guy", "gym", "had", "hair", "half", "hall",
    "ham", "hand", "hang", "hard", "harm", "has", "hat", "hate", "have", "he", "head", "hear",
    "heat", "held", "help", "hen", "her", "here", "hero", "hey", "hi", "high", "hill", "him",
    "hip", "hire", "his", "hit", "hold", "hole", "home", "hop", "hope", "host", "hot", "hour",
    "how", "hug", "huge", "hung", "hunt", "hurt", "hut", "i", "iam", "ice", "idea", "if", "ill",
    "in", "inch", "info", "ink", "inn", "into", "iron", "is", "it", "item", "its", "jam", "jar",
    "jaw", "jet", "job", "join", "joy", "jug", "jump", "jury", "just", "keen", "keep", "kept",
    "key", "kick", "kid", "kind", "king", "knee", "knew", "know", "lack", "lady", "laid", "lake",
    "land", "lane", "last", "late", "law", "lay", "lead", "left", "leg", "less", "let", "lie",
    "life", "lift", "like", "line", "link", "lip", "list", "live", "load", "loan", "lock", "log",
    "long", "look", "lose", "loss", "lost", "lot", "love", "low", "luck", "mad", "made", "mail",
    "main", "make", "male", "man", "many", "map", "mass", "may", "me", "meal", "mean", "meat",
    "meet", "men", "menu", "mere", "mile", "milk", "mill", "mind", "mine", "miss", "mix", "mode",
    "mom", "mood", "moon", "more", "most", "move", "much", "mud", "must", "my", "name", "navy",
    "near", "neck", "need", "net", "new", "news", "next", "nice", "nine", "no", "none", "noon",
    "nor", "nose", "not", "note", "now", "of", "off", "oil", "ok", "okay", "old", "on", "once",
    "one", "only", "onto", "open", "or", "oral", "our", "out", "over", "own", "pace", "pack",
    "pad", "page", "paid", "pain", "pair", "palm", "pan", "park", "part", "pass", "past", "path",
    "pay", "peak", "pen", "per", "pet", "pick", "pie", "pig", "pin", "pink", "pipe", "pit", "plan",
    "play", "plot", "plug", "plus", "poem", "poet", "poll", "pool", "poor", "pop", "port", "post",
    "pot", "pull", "pure", "push", "put", "quit", "race", "rail", "rain", "rank", "rare", "rate",
    "raw", "read", "real", "rear", "red", "rely", "rent", "rest", "rice", "rich", "rid", "ride",
    "ring", "rise", "risk", "road", "rock", "rod", "role", "roll", "roof", "room", "root", "rope",
    "rose", "row", "rub", "rule", "run", "rush", "sad", "safe", "said", "sake", "sale", "salt",
    "same", "sand", "save", "say", "sea", "seat", "see", "seed", "seek", "seem", "seen", "self",
    "sell", "send", "sent", "set", "she", "ship", "shop", "shot", "show", "shut", "sick", "side",
    "sign", "sir", "sit", "site", "six", "size", "skin", "sky", "slip", "slow", "snow", "so",
    "soft", "soil", "sold", "sole", "some", "son", "song", "soon", "sort", "soul", "spot", "star",
    "stay", "step", "stop", "such", "suit", "sum", "sun", "sure", "sync", "tab", "tabs", "tail",
    "take", "tale", "talk", "tall", "tank", "tap", "tape", "task", "tax", "tea", "team", "tell",
    "ten", "tend", "term", "test", "text", "than", "that", "the", "them", "then", "they", "thin",
    "this", "thus", "tide", "tie", "tier", "till", "time", "tiny", "tip", "to", "toe", "told",
    "toll", "ton", "tone", "too", "took", "tool", "top", "tour", "town", "toy", "tree", "trip",
    "true", "try", "tune", "turn", "twin", "two", "type", "unit", "up", "upon", "us", "use",
    "used", "user", "uses", "van", "vary", "vast", "very", "via", "view", "vote", "wage", "wait",
    "wake", "walk", "wall", "want", "war", "ward", "warm", "warn", "was", "wash", "wave", "way",
    "ways", "we", "weak", "wear", "week", "well", "went", "were", "west", "wet", "what", "when",
    "who", "whom", "why", "wide", "wife", "wild", "will", "win", "wind", "wine", "wing", "wire",
    "wise", "wish", "with", "won", "wood", "word", "wore", "work", "worn", "wrap", "yard", "yeah",
    "year", "yes", "yet", "you", "your", "zero", "zip", "zone",
];

/// Lowercase ASCII letters, digits and non-ASCII characters of `text`.
fn vocabulary_letters(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_ascii_alphabetic() {
            out.push(ch.to_ascii_lowercase());
        } else if ch.is_ascii_digit() || !ch.is_ascii() {
            out.push(ch);
        }
    }
    out
}

/// Whether `word` is a common 1-4 letter English prose word that must not
/// participate in short fuzzy biasing.
pub(super) fn is_short_english_stopword(word: &str) -> bool {
    let trimmed = word.trim();
    if trimmed.is_empty() {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    if SHORT_ENGLISH_STOPWORDS
        .binary_search(&lower.as_str())
        .is_ok()
    {
        return true;
    }
    let letters = vocabulary_letters(trimmed);
    letters.chars().count() <= 1
        || SHORT_ENGLISH_STOPWORDS
            .binary_search(&letters.as_str())
            .is_ok()
}

/// Whether `word` is a known 3-4 character technical identifier that can be
/// extracted or biased even when written in lowercase.
fn is_known_short_tech_term(word: &str) -> bool {
    let trimmed = word.trim();
    if !(3..=4).contains(&trimmed.len())
        || !trimmed.bytes().all(|b| b.is_ascii_alphanumeric())
        || !trimmed.bytes().any(|b| b.is_ascii_alphabetic())
    {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    KNOWN_SHORT_TECH_TERMS
        .binary_search(&lower.as_str())
        .is_ok()
}

/// Whether a 3-4 character glossary `term` is a technical identifier that may
/// join spoken pieces: never a common English stopword, and always one with
/// an explicit technical shape: a known short tech token, mixed case (`NaN`,
/// `iOS`, `gRPC`), an all-caps acronym (`SQL`, `SSH`, `JWT`), or a
/// non-hex/non-unit identifier mixing letters and digits (`GPT4`, `B2B`,
/// `utf8`).
pub(super) fn is_corroborated_short_identifier(term: &str) -> bool {
    let trimmed = term.trim();
    if trimmed.is_empty() || trimmed.contains(char::is_whitespace) {
        return false;
    }
    let letters = vocabulary_letters(trimmed);
    let len = letters.chars().count();
    let alpha_count = trimmed.chars().filter(|ch| ch.is_alphabetic()).count();
    if !(3..=4).contains(&len) || alpha_count == 0 || is_short_english_stopword(trimmed) {
        return false;
    }
    if is_known_short_tech_term(trimmed) {
        return true;
    }
    let has_upper = trimmed.chars().any(char::is_uppercase);
    let has_lower = trimmed.chars().any(char::is_lowercase);
    let inner_upper = trimmed.chars().skip(1).any(char::is_uppercase);
    // Mixed-case (NaN, iOS, gRPC, PyPI) or all-caps acronym (SQL, SSH, JWT).
    if (inner_upper && has_lower) || (has_upper && !has_lower && alpha_count >= 3) {
        return true;
    }
    // Identifiers mixing letters and digits (GPT4, B2B, utf8, sha2, h264),
    // excluding pure hex tokens, ordinals, clock times, and unit suffixes.
    if trimmed.chars().any(|ch| ch.is_ascii_digit()) {
        return plausible_short_alnum(&letters);
    }
    false
}

fn plausible_short_alnum(lower_letters: &str) -> bool {
    if lower_letters.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return false;
    }
    let strip_num = |suffix: &str| {
        lower_letters
            .strip_suffix(suffix)
            .is_some_and(|pre| !pre.is_empty() && pre.chars().all(|ch| ch.is_ascii_digit()))
    };
    let excluded_suffixes = [
        "st", "nd", "rd", "th", "am", "pm", "ms", "hz", "db", "px", "kb", "mb", "gb", "tb", "cm",
        "mm", "km", "kg", "mg", "ml", "ns", "us", "ps", "s", "x", "p", "m", "g", "h", "w", "v",
        "k", "b",
    ];
    !excluded_suffixes.iter().any(|suffix| strip_num(suffix))
}

const KEBAB_PREFIX_STOPLIST: &[&str] = &[
    "re", "pre", "post", "non", "sub", "co", "de", "un", "anti", "auto", "bi", "inter", "intra",
    "macro", "micro", "mid", "mini", "multi", "over", "under", "out", "self", "cross", "semi",
    "super", "ultra", "hyper", "meta", "pseudo", "quasi", "vice", "ex", "pro", "all", "well",
    "ill", "high", "low", "long", "short", "full", "part", "real", "end", "one", "two", "three",
    "four", "five", "six", "seven", "eight", "nine", "ten", "twenty", "thirty", "forty", "fifty",
    "sixty", "seventy", "eighty", "ninety", "first", "second", "third", "next", "last", "old",
    "new", "good", "bad", "hard", "soft", "fast", "slow", "open", "closed", "free", "read",
    "write", "opt", "log", "sign", "check", "set", "follow", "stand", "start", "break", "roll",
    "drop", "pick", "pop", "pull", "push", "put", "cut", "run", "hand", "hands", "side", "step",
    "day", "year", "time", "user", "client", "server", "fine", "top", "bottom", "left", "right",
    "front", "back", "in", "on", "up", "off", "by", "to", "for", "of", "at", "no", "so", "as",
];

const KEBAB_SUFFIX_STOPLIST: &[&str] = &[
    "in", "out", "up", "down", "on", "off", "by", "to", "for", "of", "at", "into", "onto", "over",
    "under", "away", "back", "through", "around", "along", "apart", "aside", "ahead", "only",
    "free", "safe", "wise", "like", "wide", "based", "driven", "oriented", "aware", "friendly",
    "ready", "specific", "related", "bound", "first", "last", "most", "less", "more", "known",
    "made", "built", "born", "grown", "held", "kept", "left", "sent", "seen", "done", "gone",
    "run", "set", "cut", "put", "led", "fed", "paid", "said", "read", "time", "term", "scale",
    "level", "grade", "style", "type", "kind", "side", "hand", "way", "day", "days", "week",
    "weeks", "month", "months", "year", "years", "hour", "hours", "minute", "minutes", "second",
    "seconds", "old", "new", "offs", "ups", "ins", "outs", "ons",
];

const KEBAB_NUMBER_WORDS: &[&str] = &[
    "zero",
    "one",
    "two",
    "three",
    "four",
    "five",
    "six",
    "seven",
    "eight",
    "nine",
    "ten",
    "eleven",
    "twelve",
    "thirteen",
    "fourteen",
    "fifteen",
    "sixteen",
    "seventeen",
    "eighteen",
    "nineteen",
    "twenty",
    "thirty",
    "forty",
    "fifty",
    "sixty",
    "seventy",
    "eighty",
    "ninety",
    "hundred",
    "thousand",
    "half",
    "quarter",
    "first",
    "second",
    "third",
    "fourth",
    "fifth",
];

const MAX_KEBAB_CHARS: usize = 32;

/// Whether text is a lowercase kebab-case technical identifier (react-query,
/// date-fns, cargo-nextest, tree-sitter) rather than an ordinary English
/// hyphenated modifier (well-known, up-to-date, real-time, set-up).
pub(super) fn is_technical_kebab(text: &str) -> bool {
    if !(5..=MAX_KEBAB_CHARS).contains(&text.len()) || !text.contains('-') {
        return false;
    }
    let parts: Vec<&str> = text.split('-').collect();
    if !(2..=3).contains(&parts.len()) {
        return false;
    }
    if !parts
        .iter()
        .all(|part| part.len() >= 2 && part.bytes().all(|b| b.is_ascii_lowercase()))
    {
        return false;
    }
    if !parts.iter().any(|part| part.len() >= 3) {
        return false;
    }
    if parts.iter().any(|part| KEBAB_NUMBER_WORDS.contains(part)) {
        return false;
    }
    if KEBAB_PREFIX_STOPLIST.contains(&parts[0])
        || KEBAB_SUFFIX_STOPLIST.contains(parts.last().expect("2..=3 parts"))
    {
        return false;
    }
    if parts.len() == 3
        && matches!(
            parts[1],
            "to" | "by"
                | "of"
                | "in"
                | "on"
                | "or"
                | "and"
                | "for"
                | "the"
                | "a"
                | "an"
                | "as"
                | "at"
        )
    {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn word_lists_are_sorted_unique_and_disjoint() {
        for window in KNOWN_SHORT_TECH_TERMS.windows(2) {
            assert!(window[0] < window[1], "unsorted tech term: {window:?}");
        }
        for window in SHORT_ENGLISH_STOPWORDS.windows(2) {
            assert!(window[0] < window[1], "unsorted stopword: {window:?}");
        }
        for &tech in KNOWN_SHORT_TECH_TERMS {
            assert!(
                !is_short_english_stopword(tech),
                "tech term {tech:?} collided with stopword list"
            );
        }
    }

    #[test]
    fn prompt_tech_identifiers_qualify_and_all_stopwords_are_blocked() {
        for tech in [
            "git", "tsx", "ssh", "sql", "NaN", "npm", "cpu", "gpu", "jwt", "orm", "cli", "sdk",
            "mcp", "dom", "ast", "gRPC", "iOS", "GPT4", "SQL", "UTF8",
        ] {
            assert!(
                is_corroborated_short_identifier(tech),
                "expected {tech} to qualify from the glossary"
            );
        }

        let prompt_stopwords = [
            "the", "and", "for", "not", "are", "was", "has", "had", "can", "all", "one", "two",
            "use", "run", "set", "get", "let", "new", "now", "out", "off", "end", "add", "put",
            "cut", "top", "way", "day", "may", "say", "see", "try", "ask", "own", "few", "big",
            "old", "red", "hot", "far", "yes", "too", "any", "how", "who", "why", "her", "his",
            "its", "our", "she", "you", "him", "man", "men", "bit", "box", "car", "cat", "dog",
            "job", "key", "law", "lot", "map", "pay", "row", "son", "sun", "tax", "war", "win",
            "bar", "bus", "cup", "ear", "eye", "fat", "fly", "fun", "gas", "gun", "hat", "hit",
            "ice", "ill", "kid", "lay", "leg", "lie", "lip", "log", "low", "mad", "mix", "mom",
            "mud", "net", "nor", "oil", "pad", "pan", "pen", "per", "pet", "pie", "pig", "pin",
            "pit", "pop", "pot", "raw", "rid", "rod", "rub", "sad", "sea", "sir", "sit", "six",
            "sky", "sum", "tap", "tea", "ten", "tie", "tip", "toe", "ton", "toy", "van", "via",
            "wet", "won", "yet", "zip",
        ];
        for stop in prompt_stopwords {
            assert!(is_short_english_stopword(stop), "missing stopword: {stop}");
            assert!(
                !is_corroborated_short_identifier(stop),
                "stopword {stop} must not qualify from the glossary"
            );
            let upper = stop.to_ascii_uppercase();
            assert!(
                !is_corroborated_short_identifier(&upper),
                "uppercase stopword {upper} must not qualify"
            );
        }

        // A plain title-case name is not a technical identifier.
        assert!(!is_corroborated_short_identifier("Rune"));
    }

    #[test]
    fn technical_kebab_case_is_kept_and_english_hyphenation_is_dropped() {
        for technical in ["react-query", "date-fns", "tree-sitter", "cargo-nextest"] {
            assert!(is_technical_kebab(technical), "{technical}");
        }
        for prose in [
            "well-known",
            "up-to-date",
            "real-time",
            "set-up",
            "end-to-end",
            "long-term",
            "high-level",
            "read-only",
            "follow-up",
            "twenty-five",
            "self-hosted",
            "non-blocking",
            "client-side",
            "type-safe",
        ] {
            assert!(!is_technical_kebab(prose), "{prose}");
        }
    }
}
