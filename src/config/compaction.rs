use serde::{Deserialize, Serialize};

/// `[compaction]`: what a session over its `[llm] context_budget` may spend
/// to get back under it (PN-183). The trigger itself is unchanged: at least
/// 30 messages and over the budget.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CompactionConfig {
    /// `"summary"` (one model call, then a trim to the budget) or `"trim"`
    /// (archive and drop the oldest messages, no model call). Kept as text
    /// so an unknown value is refused by validation, which names the key and
    /// not the value.
    pub mode: String,
    /// Summaries one session may make before it only trims (`0` = no cap).
    /// Checked against the session's `compaction_count`, which every
    /// compaction raises, a trim included.
    pub max_summaries_per_session: u32,
    /// Estimated tokens (chars / 4) of older messages one summary reads.
    /// The newest that fit are summarised; the rest are archived and
    /// dropped unread (`0` = no cap).
    pub max_summary_input_tokens: usize,
}

impl Default for CompactionConfig {
    fn default() -> Self {
        Self {
            mode: "summary".to_string(),
            max_summaries_per_session: 8,
            max_summary_input_tokens: 32_000,
        }
    }
}

impl CompactionConfig {
    /// Whether `mode` is `"summary"` or `"trim"`.
    #[must_use]
    pub fn mode_is_known(&self) -> bool {
        matches!(self.mode.as_str(), "summary" | "trim")
    }

    /// Whether a session that has compacted `compaction_count` times may
    /// make a summary call. Only `mode = "summary"` under its cap does;
    /// everything else trims.
    #[must_use]
    pub fn may_summarize(&self, compaction_count: u32) -> bool {
        self.mode == "summary"
            && (self.max_summaries_per_session == 0
                || compaction_count < self.max_summaries_per_session)
    }
}

#[cfg(test)]
mod tests {
    use super::CompactionConfig;

    #[test]
    fn an_absent_section_is_summary_with_both_caps() {
        let config: CompactionConfig = toml::from_str("").unwrap();
        assert_eq!(config, CompactionConfig::default());
        assert_eq!(config.mode, "summary");
        assert_eq!(config.max_summaries_per_session, 8);
        assert_eq!(config.max_summary_input_tokens, 32_000);
        assert!(config.mode_is_known());
    }

    #[test]
    fn a_partial_section_keeps_the_other_defaults() {
        let config: CompactionConfig = toml::from_str("mode = \"trim\"\n").unwrap();
        assert_eq!(config.mode, "trim");
        assert!(config.mode_is_known());
        assert_eq!(config.max_summaries_per_session, 8);
        assert_eq!(config.max_summary_input_tokens, 32_000);

        let config: CompactionConfig =
            toml::from_str("max_summaries_per_session = 0\nmax_summary_input_tokens = 0\n")
                .unwrap();
        assert_eq!(config.mode, "summary");
        assert_eq!(config.max_summaries_per_session, 0);
        assert_eq!(config.max_summary_input_tokens, 0);
    }

    #[test]
    fn only_summary_mode_under_its_cap_may_summarize() {
        let capped = CompactionConfig {
            max_summaries_per_session: 2,
            ..CompactionConfig::default()
        };
        assert!(capped.may_summarize(0));
        assert!(capped.may_summarize(1));
        assert!(!capped.may_summarize(2));
        assert!(!capped.may_summarize(3));

        let uncapped = CompactionConfig {
            max_summaries_per_session: 0,
            ..CompactionConfig::default()
        };
        assert!(uncapped.may_summarize(u32::MAX));

        let trim = CompactionConfig {
            mode: "trim".into(),
            ..CompactionConfig::default()
        };
        assert!(!trim.may_summarize(0));

        let unknown = CompactionConfig {
            mode: "Summary".into(),
            ..CompactionConfig::default()
        };
        assert!(!unknown.mode_is_known());
        assert!(!unknown.may_summarize(0), "an unknown mode never calls");
    }
}
