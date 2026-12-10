//! The schema-3 bundle loaded from its folder: tokenizer, decode config and
//! the ONNX graph, warmed by one run before the first dictation needs it.
use super::super::Skip;
use super::super::bpe::Bpe;
use super::super::onnx;
use super::{
    Logits,
    config::{Asr, Config},
};
use std::{path::Path, sync::Arc, time::Instant};

pub(in crate::cleanup) const RUNTIME: &str = "runtime.json";
pub(in crate::cleanup) const TOKENIZER: &str = "tokenizer.json";
pub(in crate::cleanup) const MODEL: &str = "cleanup_tagger_v3.int8.onnx";

/// The words of the run that warms a loaded model.
const WARM_UP: &str =
    "Um, so I was going to send the notes at two thirty, actually let's meet tomorrow.";

/// Tract's CPU latency grows with the window; Hex reads 256 tokens at a time
/// off macOS, with overlap between windows supplying context.
const MAX_WINDOW_TOKENS: usize = 256;
const WINDOW_OVERLAP: usize = 16;

pub(in crate::cleanup) struct Runtime {
    tokenizer: Bpe,
    pub config: Arc<Config>,
    model: onnx::Loaded,
}

impl Runtime {
    pub fn load(folder: &Path) -> Result<Self, Skip> {
        if [RUNTIME, TOKENIZER, MODEL]
            .iter()
            .any(|name| !folder.join(name).is_file())
        {
            return Err(Skip::NotInstalled);
        }
        let read = |name: &str| {
            std::fs::read_to_string(folder.join(name))
                .map_err(|error| Skip::Failed(format!("could not read cleanup {name}: {error}")))
        };
        let config = Config::parse(&read(RUNTIME)?).map_err(Skip::Failed)?;
        let tokenizer = Bpe::from_json(&read(TOKENIZER)?).map_err(Skip::Failed)?;
        if config.prefix_tokens {
            for token in [
                "<asr:qwen3>",
                "<asr:parakeet>",
                "<style:prose>",
                "<style:casual>",
            ] {
                tokenizer.prefix_id(token).map_err(Skip::Failed)?;
            }
        }
        let model = onnx::Loaded::with_heads(
            &folder.join(MODEL),
            &super::config::OUTPUTS,
            Some(config.expected_folded_matmuls),
        )
        .map_err(Skip::Failed)?;
        let loaded = Self {
            tokenizer,
            config: Arc::new(config),
            model,
        };
        let words: Vec<_> = WARM_UP.split_whitespace().map(str::to_owned).collect();
        loaded
            .score(&words, Asr::Qwen3, false, None)
            .map_err(Skip::Failed)?;
        Ok(loaded)
    }

    pub fn score(
        &self,
        words: &[String],
        asr: Asr,
        casual: bool,
        deadline: Option<Instant>,
    ) -> Result<Vec<Logits>, String> {
        let prefix = if self.config.prefix_tokens {
            vec![
                self.tokenizer.prefix_id(&format!("<asr:{}>", asr.name()))?,
                self.tokenizer.prefix_id(if casual {
                    "<style:casual>"
                } else {
                    "<style:prose>"
                })?,
            ]
        } else {
            Vec::new()
        };
        let max = self.config.max_seq_len.min(MAX_WINDOW_TOKENS);
        let mut logits = vec![Logits::default(); words.len()];
        let mut margins = vec![0; words.len()];
        for window in self
            .tokenizer
            .overlapping(words, max, &prefix, WINDOW_OVERLAP)
        {
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Err("cleanup deadline expired".into());
            }
            let heads = onnx::run_heads(&self.model, &window.input_ids, &super::config::WIDTHS)?;
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Err("cleanup deadline expired".into());
            }
            let token_logits = Logits::from_heads(&heads, window.input_ids.len())?;
            for (local, &at) in window.first.iter().enumerate() {
                let i = window.words.start + local;
                let margin = local.min(window.first.len() - 1 - local) + 1;
                if margin > margins[i] {
                    logits[i] = token_logits[at].clone();
                    margins[i] = margin;
                }
            }
        }
        if margins.contains(&0) {
            return Err("cleanup v3 missing atom scores".into());
        }
        Ok(logits)
    }
}
