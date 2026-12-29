//! Turns the narration into words with times, whatever the provider supports.
//!
//! `spread_words` and `segments_from_words` are ported from Hex cf8a0e942
//! `crates/capture/src/transcribe.rs` (MIT; see `LICENSE`).

use std::path::Path;

use tokio_util::sync::CancellationToken;
use tracing::warn;

use super::speech::Narration;
use super::text::{ends_sentence, format_clock, join_words, normalized};
use crate::audio::{TimedSpan, TimedTranscription, TranscriptionRequest, WhisperClient};
use crate::capture::model::{TimedText, Transcript};

/// One failure may be a blip; two in a row mean the provider is gone, and
/// every further piece would wait out the same timeout.
const GIVE_UP_AFTER: usize = 2;

const SEGMENT_DRIFT_MS: u64 = 300;

/// Bounds the memory a reply can ask for. Five minutes of fast speech is a
/// tenth of it.
const MAX_ALIGNMENT: usize = 10_000_000;

/// The speech-to-text provider a capture uses.
pub struct Narrator {
    client: WhisperClient,
    provider: String,
}

impl Narrator {
    pub fn new(client: WhisperClient, provider: String) -> Self {
        Self { client, provider }
    }

    /// Transcribes a WAV file. Never fails: what went wrong is in
    /// `Transcript::missing`, beside whatever could be transcribed.
    /// `progress` gets the fraction done.
    pub async fn transcribe(
        &self,
        wav: &Path,
        cancel: &CancellationToken,
        progress: &(dyn Fn(f32) + Sync),
    ) -> Transcript {
        match Narration::read(wav) {
            Ok(narration) => self.transcribe_audio(&narration, cancel, progress).await,
            Err(error) => missing(&self.provider, format!("{error:#}")),
        }
    }

    async fn transcribe_audio(
        &self,
        narration: &Narration,
        cancel: &CancellationToken,
        progress: &(dyn Fn(f32) + Sync),
    ) -> Transcript {
        let speech = narration.speech();
        // A model asked to transcribe silence tends to invent words.
        let chunks: Vec<(u64, u64)> = narration
            .chunks()
            .into_iter()
            .filter(|&chunk| !clip(&speech, chunk).is_empty())
            .collect();
        if chunks.is_empty() {
            return Transcript::default();
        }
        let mut out = Transcript {
            source: self.provider.clone(),
            ..Transcript::default()
        };
        let mut texts = Vec::new();
        let mut failures: Vec<((u64, u64), String)> = Vec::new();
        let mut in_a_row = 0;
        for (index, &(from, to)) in chunks.iter().enumerate() {
            progress(index as f32 / chunks.len() as f32);
            let reply = match narration.wav(from, to) {
                Ok(audio) => {
                    let request = TranscriptionRequest {
                        audio_data: audio.into(),
                        filename: "narration.wav".into(),
                        provider: self.provider.clone(),
                        ..TranscriptionRequest::default()
                    };
                    self.client.transcribe_timed(cancel, &request).await
                }
                Err(error) => Err(error),
            };
            match reply {
                Ok(reply) => {
                    in_a_row = 0;
                    let piece = timed(reply, (from, to), &clip(&speech, (from, to)));
                    texts.push(piece.text);
                    out.words.extend(piece.words);
                    out.segments.extend(piece.segments);
                    out.estimated |= piece.estimated;
                }
                Err(error) => {
                    warn!(err = %format!("{error:#}"), from, to, "narration was not transcribed");
                    in_a_row += 1;
                    let rest = if in_a_row >= GIVE_UP_AFTER || cancel.is_cancelled() {
                        chunks[chunks.len() - 1].1
                    } else {
                        to
                    };
                    failures.push(((from, rest), format!("{error:#}")));
                    if rest != to {
                        break;
                    }
                }
            }
        }
        progress(1.0);
        texts.retain(|text| !text.is_empty());
        out.text = texts.join(" ");
        out.missing = match failures.as_slice() {
            [] => None,
            [.., (_, why)] if out.text.is_empty() => Some(why.clone()),
            [.., (_, why)] => {
                let spans: Vec<String> = failures
                    .iter()
                    .map(|((from, to), _)| format!("{}–{}", format_clock(*from), format_clock(*to)))
                    .collect();
                Some(format!("{} is not transcribed: {why}", spans.join(", ")))
            }
        };
        out
    }
}

pub(super) fn missing(provider: &str, reason: String) -> Transcript {
    Transcript {
        source: provider.to_owned(),
        missing: Some(reason),
        ..Transcript::default()
    }
}

fn clip(speech: &[(u64, u64)], (from, to): (u64, u64)) -> Vec<(u64, u64)> {
    speech
        .iter()
        .map(|&(start, end)| (start.max(from), end.min(to)))
        .filter(|(start, end)| end > start)
        .collect()
}

/// A provider's reply for one chunk, on the capture's clock.
fn timed(reply: TimedTranscription, chunk: (u64, u64), speech: &[(u64, u64)]) -> Transcript {
    let text = reply.text.trim().to_owned();
    let listed = on_clock(&reply.words, chunk);
    let mut tokens = Vec::new();
    let mut heard: Vec<Heard> = Vec::new();
    for (index, segment) in reply.segments.iter().enumerate() {
        if let Some(span) = on_clock(std::slice::from_ref(&segment.span), chunk).pop() {
            tokens.extend(tokens_of(&span.text, index, (span.t0, span.t1)));
        }
        if listed.is_empty() {
            let nested = on_clock(&segment.words, chunk);
            heard.extend(nested.into_iter().map(|word| Heard::new(word, Some(index))));
        }
    }
    heard.extend(listed.into_iter().map(|word| Heard::new(word, None)));
    let (words, estimated) = if heard.is_empty() && tokens.is_empty() {
        let words = spread_words(&text, speech);
        let estimated = !words.is_empty();
        (words, estimated)
    } else {
        let (words, missing) = align(&tokens, heard);
        // The whole text may say more than the segments, or there are none.
        let heard = words.into_iter().map(|word| Heard::new(word, None));
        let (words, more) = align(&tokens_of(&text, 0, chunk), heard.collect());
        (words, missing || more)
    };
    Transcript {
        text: if text.is_empty() {
            join_words(&words)
        } else {
            text
        },
        estimated,
        segments: segments_from_words(&words),
        words,
        ..Transcript::default()
    }
}

/// A word of the text, with the segment it is in.
struct Token {
    text: String,
    normalized: String,
    segment: usize,
    span: (u64, u64),
}

/// A word with its time, and the segment it came in if the provider said.
struct Heard {
    word: TimedText,
    normalized: String,
    segment: Option<usize>,
}

impl Heard {
    fn new(word: TimedText, segment: Option<usize>) -> Self {
        Self {
            normalized: normalized(&word.text),
            word,
            segment,
        }
    }

    fn middle(&self) -> u64 {
        (self.word.t0 + self.word.t1) / 2
    }

    /// Whether this can be a word of the token's segment. Word and segment
    /// times drift apart a little.
    fn fits(&self, token: &Token) -> bool {
        let (from, to) = token.span;
        self.segment.map_or_else(
            || {
                (from.saturating_sub(SEGMENT_DRIFT_MS)..=to + SEGMENT_DRIFT_MS)
                    .contains(&self.middle())
            },
            |segment| segment == token.segment,
        )
    }

    fn is(&self, token: &Token) -> bool {
        self.normalized == token.normalized && self.fits(token)
    }
}

/// Punctuation on its own stays with the word before it.
fn tokens_of(text: &str, segment: usize, span: (u64, u64)) -> Vec<Token> {
    let mut tokens: Vec<Token> = Vec::new();
    for word in text.split_whitespace() {
        let normalized = normalized(word);
        match tokens.last_mut() {
            Some(last) if normalized.is_empty() => {
                last.text.push(' ');
                last.text.push_str(word);
            }
            _ => tokens.push(Token {
                text: word.to_owned(),
                normalized,
                segment,
                span,
            }),
        }
    }
    tokens
}

/// Gives every word of the text a time, and says whether some had to be
/// estimated. The text is what the provider means: its words drop punctuation
/// and glossary spellings, and sometimes whole words, and an instruction
/// without its "not" is the opposite one. Words only the times have are kept.
fn align(tokens: &[Token], mut heard: Vec<Heard>) -> (Vec<TimedText>, bool) {
    heard.sort_by_key(|heard| heard.word.t0);
    let (rows, columns) = (heard.len() + 1, tokens.len() + 1);
    if tokens.is_empty() || rows.saturating_mul(columns) > MAX_ALIGNMENT {
        return (heard.into_iter().map(|heard| heard.word).collect(), false);
    }
    // The most words in common from each pair of places to the end.
    let mut common = vec![0_u32; rows * columns];
    for row in (0..heard.len()).rev() {
        for column in (0..tokens.len()).rev() {
            let at = row * columns + column;
            common[at] = if heard[row].is(&tokens[column]) {
                common[at + columns + 1] + 1
            } else {
                common[at + columns].max(common[at + 1])
            };
        }
    }

    let mut out: Vec<TimedText> = Vec::new();
    let mut estimated = false;
    let (mut row, mut column) = (0, 0);
    loop {
        let (from_row, from_column) = (row, column);
        while row < heard.len() && column < tokens.len() && !heard[row].is(&tokens[column]) {
            let at = row * columns + column;
            if common[at + columns] >= common[at + 1] {
                row += 1;
            } else {
                column += 1;
            }
        }
        let matched = row < heard.len() && column < tokens.len();
        if !matched {
            (row, column) = (heard.len(), tokens.len());
        }
        let next = heard.get(row).map(|heard| heard.word.t0);
        estimated |= fill(
            &tokens[from_column..column],
            &heard[from_row..row],
            next,
            &mut out,
        );
        if !matched {
            return (out, estimated);
        }
        out.push(TimedText {
            text: tokens[column].text.clone(),
            ..heard[row].word
        });
        (row, column) = (row + 1, column + 1);
    }
}

/// Adds what lies between two words that match. Where text and times say
/// different things, the text takes those times; where there are no times, it
/// is spread over what is left of its segment, which gives `true`.
fn fill(tokens: &[Token], heard: &[Heard], next: Option<u64>, out: &mut Vec<TimedText>) -> bool {
    let previous = out.last().map_or(0, |word| word.t1);
    let mut used = vec![false; heard.len()];
    let mut between: Vec<TimedText> = Vec::new();
    let mut estimated = false;
    for run in tokens.chunk_by(|a, b| a.segment == b.segment) {
        let text = run
            .iter()
            .map(|token| token.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        let mut times: Option<(u64, u64)> = None;
        for (heard, used) in heard.iter().zip(&mut used) {
            if !*used && heard.fits(&run[0]) {
                *used = true;
                let (from, to) = times.unwrap_or((heard.word.t0, heard.word.t1));
                times = Some((from, to.max(heard.word.t1)));
            }
        }
        let span = times.unwrap_or_else(|| {
            estimated = true;
            let (from, to) = run[0].span;
            // The next word can start before the last one ends.
            let from = from.max(previous).min(next.unwrap_or(u64::MAX));
            (from, to.min(next.unwrap_or(to)).max(from))
        });
        between.extend(spread_words(&text, &[span]));
    }
    let extra = heard.iter().zip(used).filter(|(_, used)| !used);
    between.extend(extra.map(|(heard, _)| heard.word.clone()));
    between.sort_by_key(|word| word.t0);
    out.extend(between);
    estimated
}

/// Spans in seconds from the chunk's start, as capture time inside the chunk.
fn on_clock(spans: &[TimedSpan], (from, to): (u64, u64)) -> Vec<TimedText> {
    let at = |seconds: f64| (from + (seconds.max(0.0) * 1_000.0).round() as u64).min(to);
    let mut out: Vec<TimedText> = spans
        .iter()
        .filter(|span| span.start.is_finite() && span.end.is_finite())
        .filter(|span| !span.text.trim().is_empty())
        .map(|span| TimedText {
            t0: at(span.start),
            t1: at(span.end.max(span.start)),
            text: span.text.trim().to_owned(),
        })
        .collect();
    out.sort_by_key(|span| span.t0);
    out
}

/// Spreads `text` over the spans of speech, each word's share weighted by its
/// length. No word starts in the silence between spans.
pub fn spread_words(text: &str, speech: &[(u64, u64)]) -> Vec<TimedText> {
    let tokens: Vec<&str> = text.split_whitespace().collect();
    let spoken: u64 = speech.iter().map(|(start, end)| end - start).sum();
    let weight = |token: &str| token.chars().count().max(1) as u64;
    let total: u64 = tokens.iter().map(|token| weight(token)).sum();
    if total == 0 || speech.is_empty() {
        return Vec::new();
    }
    let at = |weight: u64, ends: bool| {
        let mut into = (u128::from(spoken) * u128::from(weight) / u128::from(total)) as u64;
        for &(start, end) in speech {
            let length = end - start;
            if into < length || (ends && into == length) {
                return start + into;
            }
            into -= length;
        }
        speech[speech.len() - 1].1
    };
    let mut before = 0;
    tokens
        .into_iter()
        .map(|token| {
            let t0 = at(before, false);
            before += weight(token);
            TimedText {
                t0,
                t1: at(before, true).max(t0),
                text: token.to_owned(),
            }
        })
        .collect()
}

pub fn segments_from_words(words: &[TimedText]) -> Vec<TimedText> {
    let mut segments = Vec::new();
    let mut start = 0;
    for (index, word) in words.iter().enumerate() {
        if ends_sentence(&word.text) || index + 1 == words.len() {
            let phrase = &words[start..=index];
            segments.push(TimedText {
                t0: phrase[0].t0,
                t1: word.t1,
                text: join_words(phrase),
            });
            start = index + 1;
        }
    }
    segments
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::super::mock::{Provider, Reply};
    use super::super::speech::tests::wav;
    use super::*;

    async fn transcribe(provider: &Provider, wav: &[u8]) -> Transcript {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audio.wav");
        std::fs::write(&path, wav).unwrap();
        provider
            .narrator()
            .transcribe(&path, &CancellationToken::new(), &|_| {})
            .await
    }

    fn spans(words: &[TimedText]) -> Vec<(u64, u64, &str)> {
        words
            .iter()
            .map(|word| (word.t0, word.t1, word.text.as_str()))
            .collect()
    }

    #[tokio::test]
    async fn siren_words_come_nested_in_segments() {
        let provider = Provider::start(vec![Reply::ok(
            r#"{"task":"transcribe","language":"en","duration":2.0,"text":"Move this. Here.",
            "segments":[{"id":0,"start":0.2,"end":0.9,"text":"Move this.","words":[
              {"start":0.2,"end":0.4,"word":"Move"},{"start":0.5,"end":0.9,"word":"this."}]},
              {"id":1,"start":1.2,"end":1.5,"text":"Here.","words":[
              {"start":1.2,"end":1.5,"word":"Here."}]}]}"#,
        )]);
        let transcript = transcribe(&provider, &wav(2_000, &[(200, 1_500)])).await;
        assert_eq!(transcript.source, "mock");
        assert!(!transcript.estimated);
        assert_eq!(
            spans(&transcript.words),
            [
                (200, 400, "Move"),
                (500, 900, "this."),
                (1_200, 1_500, "Here.")
            ]
        );
        assert_eq!(
            spans(&transcript.segments),
            [(200, 900, "Move this."), (1_200, 1_500, "Here.")]
        );
        let sent = provider.requests();
        assert_eq!(sent.len(), 1);
        for (field, value) in [
            ("response_format", "verbose_json"),
            ("timestamp_granularities[]", "word"),
            ("vocabulary", r#"["Dictator"]"#),
        ] {
            assert_eq!(sent[0].field(field).as_deref(), Some(value), "{field}");
        }
        assert_eq!(sent[0].authorization, "Bearer test-key");
    }

    #[tokio::test]
    async fn openai_words_get_their_punctuation_back() {
        let provider = Provider::start(vec![Reply::ok(
            r#"{"text":"No, the e-mail link.","words":[
              {"word":"No","start":0.0,"end":0.2},{"word":"the","start":0.3,"end":0.4},
              {"word":"e","start":0.4,"end":0.5},{"word":"mail","start":0.5,"end":0.8},
              {"word":"link","start":0.8,"end":1.0}]}"#,
        )]);
        let transcript = transcribe(&provider, &wav(1_000, &[(0, 1_000)])).await;
        assert_eq!(
            spans(&transcript.words),
            [
                (0, 200, "No,"),
                (300, 400, "the"),
                (400, 800, "e-mail"),
                (800, 1_000, "link.")
            ]
        );
    }

    #[test]
    fn the_text_corrects_words_and_words_it_lacks_are_kept() {
        let said = |text: &str, words: &str| {
            let heard = spread_words(words, &[(0, 1_000)])
                .into_iter()
                .map(|word| Heard::new(word, None))
                .collect();
            let (words, estimated) = align(&tokens_of(text, 0, (0, 1_000)), heard);
            assert!(words.is_sorted_by_key(|word| word.t0), "{words:?}");
            (join_words(&words), estimated)
        };
        for (text, words, expected) in [
            (
                "Open Dictator now.",
                "open dictate her now",
                "Open Dictator now.",
            ),
            ("Delete it.", "do not delete it", "do not Delete it."),
            ("Wait — stop.", "wait stop", "Wait — stop."),
            ("", "as heard", "as heard"),
        ] {
            assert_eq!(said(text, words), (expected.to_owned(), false), "{text}");
        }
        assert_eq!(said("Never do it.", "do it"), ("Never do it.".into(), true));
        assert_eq!(said("Do it, not.", "do it"), ("Do it, not.".into(), true));
    }

    #[tokio::test]
    async fn a_refusal_falls_back_to_text_spread_over_the_speech() {
        let provider = Provider::start(vec![
            Reply::status(
                400,
                r#"{"error":{"message":"verbose_json is not supported"}}"#,
            ),
            Reply::ok(r#"{"text":"make it blue now"}"#),
        ]);
        let transcript = transcribe(&provider, &wav(4_000, &[(500, 1_000), (3_000, 3_500)])).await;
        assert!(transcript.estimated);
        assert_eq!(transcript.missing, None);
        let words = spans(&transcript.words);
        assert_eq!(words.len(), 4);
        assert_eq!(words[0].0, 500);
        assert_eq!(words[3].1, 3_500);
        assert!(
            words
                .iter()
                .all(|(t0, _, _)| (500..1_000).contains(t0) || (3_000..3_500).contains(t0)),
            "{words:?}"
        );
        let sent = provider.requests();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[1].field("response_format"), None);
    }

    #[tokio::test]
    async fn segment_times_are_used_when_there_are_no_word_times() {
        let provider = Provider::start(vec![Reply::ok(
            r#"{"text":"One. Two.","segments":[{"start":0.0,"end":0.5,"text":" One."},
              {"start":1.5,"end":2.0,"text":" Two."}]}"#,
        )]);
        let transcript = transcribe(&provider, &wav(2_000, &[(0, 2_000)])).await;
        assert!(transcript.estimated);
        assert_eq!(
            spans(&transcript.words),
            [(0, 500, "One."), (1_500, 2_000, "Two.")]
        );
    }

    #[tokio::test]
    async fn a_refused_key_says_why_and_is_not_tried_twice() {
        let provider = Provider::start(vec![Reply::status(401, r#"{"detail":"Invalid token."}"#)]);
        let transcript = transcribe(&provider, &wav(1_000, &[(0, 1_000)])).await;
        assert_eq!(
            transcript.missing.as_deref(),
            Some("the provider refused the API key (status 401)")
        );
        assert!(transcript.words.is_empty());
        assert_eq!(provider.requests().len(), 1);
    }

    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Log {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().write(bytes)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn what_a_provider_says_about_the_key_is_repeated_nowhere() {
        const SECRET: &str = "sk-live-4242";
        let quoting = format!(r#"{{"detail":"Incorrect API key provided: {SECRET}"}}"#);
        let bare = format!(r#""{SECRET}""#);
        let log = Log::default();
        let writer = log.clone();
        let _guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_writer(move || writer.clone())
                .finish(),
        );
        for (replies, expected) in [
            (
                vec![Reply::status(401, &quoting)],
                "the provider refused the API key (status 401)",
            ),
            (
                vec![Reply::status(429, &quoting)],
                "the provider's rate limit or quota is used up (status 429)",
            ),
            (
                vec![Reply::status(400, &quoting), Reply::status(403, &quoting)],
                "the provider refused the API key (status 403)",
            ),
            (
                vec![Reply::status(400, &quoting), Reply::ok(&bare)],
                "the provider's answer could not be read",
            ),
            (
                vec![Reply::ok(&bare)],
                "the provider's answer could not be read",
            ),
        ] {
            let provider = Provider::start(replies);
            let transcript = transcribe(&provider, &wav(1_000, &[(0, 1_000)])).await;
            assert_eq!(transcript.missing.as_deref(), Some(expected));
        }
        let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        assert!(log.contains("not transcribed"), "{log}");
        assert!(!log.contains(SECRET), "{log}");
    }

    #[tokio::test]
    async fn a_segment_without_word_times_keeps_its_words() {
        for (reply, expected) in [
            (
                r#"{"text":"Move this. Not that. Here.","segments":[
                {"start":0.0,"end":0.5,"text":"Move this.","words":[
                  {"start":0.1,"end":0.2,"word":"Move"},{"start":0.3,"end":0.5,"word":"this."}]},
                {"start":1.0,"end":1.8,"text":"Not that."},
                {"start":2.0,"end":2.5,"text":"Here.","words":[
                  {"start":2.1,"end":2.4,"word":"Here."}]}]}"#,
                [100, 300, 1_000, 1_300, 2_100],
            ),
            (
                r#"{"text":"Move this. Not that. Here.","words":[
                {"start":0.1,"end":0.2,"word":"Move"},{"start":0.3,"end":0.5,"word":"this"},
                {"start":2.1,"end":2.4,"word":"Here"}],"segments":[
                {"start":0.0,"end":0.5,"text":"Move this."},
                {"start":1.0,"end":1.8,"text":"Not that."},
                {"start":2.0,"end":2.5,"text":"Here."}]}"#,
                [100, 300, 1_000, 1_300, 2_100],
            ),
        ] {
            let provider = Provider::start(vec![Reply::ok(reply)]);
            let transcript = transcribe(&provider, &wav(3_000, &[(0, 3_000)])).await;
            let words = spans(&transcript.words);
            assert_eq!(
                words.iter().map(|word| word.2).collect::<Vec<_>>(),
                ["Move", "this.", "Not", "that.", "Here."]
            );
            assert_eq!(
                words.iter().map(|word| word.0).collect::<Vec<_>>(),
                expected
            );
            assert!(transcript.estimated);
        }
    }

    #[tokio::test]
    async fn a_word_missing_from_the_times_is_never_lost() {
        let nested = r#"{"text":"Do not delete it.","segments":[
            {"start":0.0,"end":2.0,"text":"Do not delete it.","words":[
              {"start":0.1,"end":0.3,"word":"Do"},{"start":0.9,"end":1.3,"word":"delete"},
              {"start":1.4,"end":1.6,"word":"it."}]}]}"#;
        let listed = r#"{"text":"Do not delete it.","words":[
            {"start":0.1,"end":0.3,"word":"Do"},{"start":0.9,"end":1.3,"word":"delete"},
            {"start":1.4,"end":1.6,"word":"it"}],
            "segments":[{"start":0.0,"end":2.0,"text":"Do not delete it."}]}"#;
        let no_segments = r#"{"text":"Do not delete it.","words":[
            {"start":0.1,"end":0.3,"word":"Do"},{"start":0.9,"end":1.3,"word":"delete"},
            {"start":1.4,"end":1.6,"word":"it"}]}"#;
        for reply in [nested, listed, no_segments] {
            let provider = Provider::start(vec![Reply::ok(reply)]);
            let transcript = transcribe(&provider, &wav(2_000, &[(0, 2_000)])).await;
            assert_eq!(
                spans(&transcript.words),
                [
                    (100, 300, "Do"),
                    (300, 900, "not"),
                    (900, 1_300, "delete"),
                    (1_400, 1_600, "it.")
                ]
            );
            assert!(transcript.estimated);
            assert_eq!(transcript.segments[0].text, "Do not delete it.");
        }
    }

    #[tokio::test]
    async fn a_missing_word_keeps_its_place_when_there_is_no_gap_for_it() {
        let provider = Provider::start(vec![Reply::ok(
            r#"{"text":"Do not delete.","segments":[{"start":0.0,"end":1.0,"text":"Do not delete.",
            "words":[{"start":0.0,"end":0.4,"word":"Do"},{"start":0.4,"end":1.0,"word":"delete."}]}]}"#,
        )]);
        let transcript = transcribe(&provider, &wav(1_000, &[(0, 1_000)])).await;
        assert_eq!(join_words(&transcript.words), "Do not delete.");
    }

    #[tokio::test]
    async fn a_missing_word_keeps_its_place_where_the_words_around_it_overlap() {
        let words =
            r#"[{"start":0.0,"end":0.6,"word":"Do"},{"start":0.55,"end":0.9,"word":"delete"}]"#;
        let alone = format!(r#"{{"text":"Do not delete","words":{words}}}"#);
        let segment = r#"[{"start":0.0,"end":1.0,"text":"Do not delete"}]"#;
        let both = format!(r#"{{"text":"Do not delete","words":{words},"segments":{segment}}}"#);
        for reply in [&alone, &both] {
            let provider = Provider::start(vec![Reply::ok(reply)]);
            let transcript = transcribe(&provider, &wav(1_000, &[(0, 1_000)])).await;
            assert_eq!(join_words(&transcript.words), "Do not delete", "{reply}");
        }
    }

    #[tokio::test]
    async fn a_phrase_said_twice_is_kept_twice_where_it_was_said() {
        for words in [
            r#""words":[{"start":2.0,"end":2.4,"word":"Stop"},{"start":2.5,"end":2.8,"word":"it"}],"segments":[
              {"start":0.0,"end":0.7,"text":"Stop it."},{"start":2.0,"end":3.0,"text":"Stop it."}]"#,
            r#""segments":[{"start":0.0,"end":0.7,"text":"Stop it."},{"start":2.0,"end":3.0,"text":"Stop it.",
              "words":[{"start":2.0,"end":2.4,"word":"Stop"},{"start":2.5,"end":2.8,"word":"it."}]}]"#,
        ] {
            let reply = format!(r#"{{"text":"Stop it. Stop it.",{words}}}"#);
            let provider = Provider::start(vec![Reply::ok(&reply)]);
            let transcript = transcribe(&provider, &wav(3_000, &[(0, 3_000)])).await;
            assert_eq!(
                spans(&transcript.words),
                [
                    (0, 400, "Stop"),
                    (400, 700, "it."),
                    (2_000, 2_400, "Stop"),
                    (2_500, 2_800, "it.")
                ]
            );
        }
    }

    #[tokio::test]
    async fn silence_is_not_sent() {
        let provider = Provider::start(Vec::new());
        let transcript = transcribe(&provider, &wav(2_000, &[])).await;
        assert_eq!(transcript, Transcript::default());
        assert!(provider.requests().is_empty());
    }

    #[tokio::test]
    async fn long_narration_keeps_its_times_and_survives_a_failed_piece() {
        let word = |text: &str| {
            Reply::ok(&format!(
                r#"{{"text":"{text}","words":[{{"word":"{text}","start":1.0,"end":2.0}}]}}"#
            ))
        };
        let provider = Provider::start(vec![
            word("first."),
            Reply::status(503, r#"{"detail":"busy"}"#),
            word("third."),
        ]);
        let total = 12 * 60_000;
        let audio = wav(total, &[(0, 200_000), (201_000, 450_000), (451_000, total)]);
        let seen = Mutex::new(Vec::new());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audio.wav");
        std::fs::write(&path, audio).unwrap();
        let transcript = provider
            .narrator()
            .transcribe(&path, &CancellationToken::new(), &|done| {
                seen.lock().unwrap().push(done);
            })
            .await;
        assert_eq!(transcript.text, "first. third.");
        assert_eq!(transcript.words.len(), 2);
        assert_eq!(transcript.words[0].t0, 1_000);
        assert!(transcript.words[1].t0 > 450_000, "{:?}", transcript.words);
        let missing = transcript.missing.unwrap();
        assert!(
            missing.starts_with("3:20–7:30 is not transcribed"),
            "{missing}"
        );
        assert!(missing.ends_with("(status 503)"), "{missing}");
        let seen = seen.into_inner().unwrap();
        assert!(seen.is_sorted() && seen.last() == Some(&1.0), "{seen:?}");
    }
}
