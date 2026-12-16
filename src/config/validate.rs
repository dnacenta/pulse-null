use super::Config;
use crate::errors::ConfigError;

fn validate_threshold(name: &str, soft: usize, hard: usize) -> Result<(), ConfigError> {
    if soft == 0 || hard == 0 {
        return Err(ConfigError::Validation(format!(
            "Pipeline {name} thresholds must be > 0"
        )));
    }
    if soft >= hard {
        return Err(ConfigError::Validation(format!(
            "Pipeline {name} soft limit ({soft}) must be < hard limit ({hard})"
        )));
    }
    Ok(())
}

pub fn validate(config: &Config) -> Result<(), ConfigError> {
    validate_pulse(&config.pulse)?;
    if config.server.port == 0 {
        return Err(ConfigError::Validation("Server port must be > 0".into()));
    }
    validate_llm(&config.llm)?;
    validate_pipeline(&config.pipeline)?;
    validate_monitoring(&config.monitoring)?;
    validate_liveness(&config.scheduler.liveness)?;
    if config
        .security
        .voice_secret
        .as_deref()
        .is_some_and(|secret| !secret.trim().is_empty())
        && config.security.voice_credential().is_none()
    {
        return Err(ConfigError::Validation(
            "[security] voice_secret must differ from secret".into(),
        ));
    }
    validate_probe(&config.probe)?;
    validate_receipts(&config.receipts)?;
    validate_compaction(&config.compaction)?;
    validate_graph(&config.graph)
}

/// `[compaction] mode` is `summary` or `trim`. The refusal names the key and
/// never the value.
fn validate_compaction(compaction: &super::CompactionConfig) -> Result<(), ConfigError> {
    if !compaction.mode_is_known() {
        return Err(ConfigError::Validation(
            "[compaction] mode must be \"summary\" or \"trim\"".into(),
        ));
    }
    Ok(())
}

/// `[graph] server` is `spawn` or `system`. A set `surreal_bin` is absolute.
fn validate_graph(graph: &super::GraphConfig) -> Result<(), ConfigError> {
    if graph.server != "spawn" && graph.server != "system" {
        return Err(ConfigError::Validation(format!(
            "[graph] server must be \"spawn\" or \"system\" (got {})",
            brief_value(&graph.server)
        )));
    }
    if graph.surreal_bin.is_empty() {
        return Ok(());
    }
    if graph.surreal_bin.contains('\0') {
        return Err(ConfigError::Validation(
            "[graph] surreal_bin must not contain a NUL byte".into(),
        ));
    }
    if graph.surreal_bin.trim().is_empty() {
        return Err(ConfigError::Validation(
            "[graph] surreal_bin must not be empty".into(),
        ));
    }
    if !std::path::Path::new(&graph.surreal_bin).is_absolute() {
        return Err(ConfigError::Validation(
            "[graph] surreal_bin must be an absolute path".into(),
        ));
    }
    Ok(())
}

/// A short single-line rendering of a rejected config value.
fn brief_value(value: &str) -> String {
    let mut flat = String::new();
    for ch in value.chars() {
        if flat.len() >= 32 {
            flat.push_str("...");
            break;
        }
        if ch.is_control() {
            flat.push(' ');
        } else {
            flat.push(ch);
        }
    }
    format!("\"{flat}\"")
}

/// `[receipts]`: `content` is `digest`, and a set path is a file path.
///
/// The path is opened only when receipts are on and protection is not
/// required (`require_protected` is false and `PULSE_NULL_RECEIPTS` is not
/// `required`). It must then resolve under the pulse directory or
/// `/var/lib/pulse-null/<pulse>/`. A `..` component is refused here; the
/// directory check happens when the daemon opens the file.
fn validate_receipts(receipts: &super::ReceiptsConfig) -> Result<(), ConfigError> {
    if receipts.content != "digest" {
        return Err(ConfigError::Validation(format!(
            "[receipts] content must be \"digest\" (got {})",
            receipts.content
        )));
    }
    if receipts.path.contains('\0') {
        return Err(ConfigError::Validation(
            "[receipts] path must not contain a NUL byte".into(),
        ));
    }
    if receipts.path.split(['/', '\\']).any(|part| part == "..") {
        return Err(ConfigError::Validation(
            "[receipts] path must not contain a .. component".into(),
        ));
    }
    Ok(())
}

/// A pulse name safe as one path component: letters, digits, `-` or `_`,
/// not empty, and not hidden. The same rule as a probe database name.
#[must_use]
pub(crate) fn is_plain_pulse_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// The pulse's name, its owner's, and its rules directory (when set).
fn validate_pulse(pulse: &super::PulseConfig) -> Result<(), ConfigError> {
    if pulse.name.is_empty() {
        return Err(ConfigError::Validation("Pulse name cannot be empty".into()));
    }
    if !is_plain_pulse_name(&pulse.name) {
        return Err(ConfigError::Validation(format!(
            "'{}' is not a plain pulse name (letters, digits, - or _)",
            pulse.name
        )));
    }
    if pulse.owner_name.is_empty() {
        return Err(ConfigError::Validation("Owner name cannot be empty".into()));
    }
    if let Some(ref rules_dir) = pulse.rules_dir {
        validate_rules_dir(rules_dir)?;
    }
    Ok(())
}

fn validate_rules_dir(rules_dir: &str) -> Result<(), ConfigError> {
    let path = std::path::Path::new(rules_dir);
    if !path.exists() {
        return Err(ConfigError::Validation(format!(
            "rules_dir '{}' does not exist. Create it or remove the config entry.",
            rules_dir
        )));
    }
    if !path.is_dir() {
        return Err(ConfigError::Validation(format!(
            "rules_dir '{}' is not a directory",
            rules_dir
        )));
    }
    Ok(())
}

/// A known provider, and for a CLI pulse a known adapter.
fn validate_llm(llm: &super::LlmConfig) -> Result<(), ConfigError> {
    // Pre-PN-106 spellings are folded by `LlmConfig::normalize` at load time;
    // a struct built by hand may still carry them, so accept both here.
    let valid_providers = ["cli", "anthropic", "ollama", "claude-code", "claude"]; // vendor-ok: legacy aliases
    if !valid_providers.contains(&llm.provider.as_str()) {
        return Err(ConfigError::Validation(format!(
            "Unknown LLM provider: {}. Valid: cli, anthropic, ollama",
            llm.provider
        )));
    }
    if llm.provider == "cli" {
        validate_cli_adapter(llm.adapter.as_deref())?;
    }
    Ok(())
}

fn validate_cli_adapter(adapter: Option<&str>) -> Result<(), ConfigError> {
    let adapters = crate::cli_provider::adapters::NAMES;
    match adapter {
        Some(name) if adapters.contains(&name) => Ok(()),
        Some(name) => Err(ConfigError::Validation(format!(
            "Unknown [llm] adapter: {name}. Valid: {}",
            adapters.join(", ")
        ))),
        None => Err(ConfigError::Validation(format!(
            "[llm] provider = \"cli\" needs an adapter. Valid: {}",
            adapters.join(", ")
        ))),
    }
}

/// Each document's thresholds, when the pipeline is on.
fn validate_pipeline(pipeline: &super::PipelineConfig) -> Result<(), ConfigError> {
    if !pipeline.enabled {
        return Ok(());
    }
    for (name, soft, hard) in [
        ("learning", pipeline.learning_soft, pipeline.learning_hard),
        ("thoughts", pipeline.thoughts_soft, pipeline.thoughts_hard),
        (
            "curiosity",
            pipeline.curiosity_soft,
            pipeline.curiosity_hard,
        ),
        (
            "reflections",
            pipeline.reflections_soft,
            pipeline.reflections_hard,
        ),
        ("praxis", pipeline.praxis_soft, pipeline.praxis_hard),
    ] {
        validate_threshold(name, soft, hard)?;
    }
    Ok(())
}

fn validate_monitoring(monitoring: &super::MonitoringConfig) -> Result<(), ConfigError> {
    if monitoring.enabled && monitoring.window_size == 0 {
        return Err(ConfigError::Validation(
            "Monitoring window_size must be > 0".into(),
        ));
    }
    Ok(())
}

/// A disabled section never stops the daemon from booting; the probe gate
/// validates it again before any run.
fn validate_probe(probe: &super::ProbeConfig) -> Result<(), ConfigError> {
    if probe.enabled {
        probe.validate().map_err(ConfigError::Validation)?;
    }
    Ok(())
}

/// Upper bound for liveness hour knobs — a year, which keeps every
/// `chrono::Duration::hours` conversion far from overflow.
const MAX_LIVENESS_HOURS: u64 = 8760;

fn validate_liveness(liveness: &super::LivenessConfig) -> Result<(), ConfigError> {
    if !liveness.enabled {
        return Ok(());
    }
    if liveness.alert_after_consecutive_failures == 0 {
        return Err(ConfigError::Validation(
            "Scheduler liveness alert_after_consecutive_failures must be > 0".into(),
        ));
    }
    for (name, hours) in [
        (
            "global_silence_alert_hours",
            liveness.global_silence_alert_hours,
        ),
        ("alert_backoff_hours", liveness.alert_backoff_hours),
        ("flap_window_hours", liveness.flap_window_hours),
    ] {
        if hours == 0 || hours > MAX_LIVENESS_HOURS {
            return Err(ConfigError::Validation(format!(
                "Scheduler liveness {name} must be between 1 and {MAX_LIVENESS_HOURS}"
            )));
        }
    }
    validate_flap(liveness)
}

/// The flap rule needs a sample big enough to mean something and a threshold
/// that can actually be crossed — a one-cycle sample or a 100% floor would
/// turn every isolated failure into an alert.
fn validate_flap(liveness: &super::LivenessConfig) -> Result<(), ConfigError> {
    if !liveness.flap_enabled {
        return Ok(());
    }
    let max_window = super::MAX_FLAP_WINDOW_SIZE;
    if liveness.flap_min_samples < 2 {
        return Err(ConfigError::Validation(
            "Scheduler liveness flap_min_samples must be >= 2".into(),
        ));
    }
    if liveness.flap_window_size < liveness.flap_min_samples
        || liveness.flap_window_size > max_window
    {
        return Err(ConfigError::Validation(format!(
            "Scheduler liveness flap_window_size must be between flap_min_samples ({}) and {max_window}",
            liveness.flap_min_samples
        )));
    }
    if !(1..=99).contains(&liveness.flap_min_success_percent) {
        return Err(ConfigError::Validation(
            "Scheduler liveness flap_min_success_percent must be between 1 and 99".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::LivenessConfig;
    use super::validate_liveness;

    fn liveness(mutate: impl FnOnce(&mut LivenessConfig)) -> LivenessConfig {
        let mut config = LivenessConfig::default();
        mutate(&mut config);
        config
    }

    /// Each refusal of `validate`, with its message, in the order checked.
    #[test]
    fn every_config_refusal_says_what_is_wrong() {
        use super::super::test_support::minimal_config;
        use super::super::Config;
        let error = |mutate: &dyn Fn(&mut Config)| {
            let mut config = minimal_config();
            mutate(&mut config);
            super::validate(&config).unwrap_err().to_string()
        };
        assert!(super::validate(&minimal_config()).is_ok());
        assert!(error(&|c| c.pulse.name.clear()).ends_with("Pulse name cannot be empty"));
        assert!(error(&|c| c.pulse.name = "my pulse".into())
            .ends_with("'my pulse' is not a plain pulse name (letters, digits, - or _)"));
        let mut hyphen = minimal_config();
        hyphen.pulse.name = "my-pulse".into();
        assert!(super::validate(&hyphen).is_ok(), "a hyphen is a plain name");
        assert!(error(&|c| c.pulse.owner_name.clear()).ends_with("Owner name cannot be empty"));
        assert!(error(&|c| c.pulse.rules_dir = Some("/nonexistent/rules".into()))
            .ends_with("rules_dir '/nonexistent/rules' does not exist. Create it or remove the config entry."));
        assert!(error(&|c| c.pulse.rules_dir = Some("/etc/hosts".into()))
            .ends_with("rules_dir '/etc/hosts' is not a directory"));
        let mut with_rules = minimal_config();
        with_rules.pulse.rules_dir = Some("/etc".into());
        assert!(
            super::validate(&with_rules).is_ok(),
            "a rules dir that exists"
        );
        assert!(error(&|c| c.server.port = 0).ends_with("Server port must be > 0"));
        assert!(error(&|c| c.llm.provider = "nonesuch".into())
            .ends_with("Unknown LLM provider: nonesuch. Valid: cli, anthropic, ollama"));
        let thresholds = error(&|c| {
            c.pipeline.enabled = true;
            c.pipeline.curiosity_soft = 0;
        });
        assert!(
            thresholds.ends_with("Pipeline curiosity thresholds must be > 0"),
            "{thresholds}"
        );
        let order = error(&|c| {
            c.pipeline.enabled = true;
            c.pipeline.praxis_soft = c.pipeline.praxis_hard;
        });
        assert!(order.contains("Pipeline praxis soft limit ("), "{order}");
        let mut off = minimal_config();
        off.pipeline.enabled = false;
        off.pipeline.learning_soft = 0;
        assert!(
            super::validate(&off).is_ok(),
            "a disabled pipeline is not checked"
        );
        assert!(error(&|c| {
            c.monitoring.enabled = true;
            c.monitoring.window_size = 0;
        })
        .ends_with("Monitoring window_size must be > 0"));
        let mut probe = minimal_config();
        probe.probe.enabled = true;
        probe.probe.quiet_start = "not a time".into();
        assert!(
            super::validate(&probe).is_err(),
            "an enabled probe section is checked"
        );
        probe.probe.enabled = false;
        assert!(super::validate(&probe).is_ok(), "a disabled one is not");
        assert!(error(&|c| c.receipts.content = "full".into())
            .ends_with("[receipts] content must be \"digest\" (got full)"));
        assert!(
            error(&|c| c.receipts.path = "/var/lib/pulse-null/p/../receipts.jsonl".into())
                .ends_with("[receipts] path must not contain a .. component")
        );
        assert!(error(&|c| c.receipts.path = "/tmp/receipts\0.jsonl".into())
            .ends_with("[receipts] path must not contain a NUL byte"));
        let mut receipts = minimal_config();
        receipts.receipts.enabled = true;
        receipts.receipts.path = "/var/lib/pulse-null/echo/receipts.jsonl".into();
        receipts.receipts.require_protected = false;
        assert!(
            super::validate(&receipts).is_ok(),
            "digest and a plain path"
        );
    }

    #[test]
    fn graph_server_rejects_an_unknown_value() {
        use super::super::test_support::minimal_config;
        let mut config = minimal_config();
        assert_eq!(config.graph.server, "spawn");
        config.graph.server = "embedded".into();
        let message = super::validate(&config).unwrap_err().to_string();
        assert!(message.contains("[graph] server"), "{message}");
        assert!(message.contains("spawn"), "{message}");
        assert!(message.contains("system"), "{message}");
        assert!(message.contains("embedded"), "{message}");

        config.graph.server = "system".into();
        assert!(super::validate(&config).is_ok());

        let long = "x".repeat(80);
        config.graph.server = format!("nope\n{long}");
        let message = super::validate(&config).unwrap_err().to_string();
        assert!(!message.contains('\n'), "{message}");
        assert!(message.contains("..."), "{message}");
        assert!(!message.contains(&long), "{message}");
    }

    #[test]
    fn an_unknown_compaction_mode_names_the_key_not_the_value() {
        use super::super::test_support::minimal_config;
        let mut config = minimal_config();
        assert_eq!(config.compaction.mode, "summary");
        config.compaction.mode = "summarise-secret-value".into();
        let message = super::validate(&config).unwrap_err().to_string();
        assert!(
            message.ends_with("[compaction] mode must be \"summary\" or \"trim\""),
            "{message}"
        );
        assert!(!message.contains("summarise-secret-value"), "{message}");

        config.compaction.mode = "trim".into();
        assert!(super::validate(&config).is_ok());
    }

    #[test]
    fn a_pulse_toml_with_an_unknown_compaction_mode_is_refused() {
        let body = "[pulse]\nname = \"Echo\"\nowner_name = \"D\"\nowner_alias = \"D\"\n\
                    [server]\nport = 3200\n[llm]\n[security]\n\
                    [compaction]\nmode = \"hunter2\"\n";
        let config = super::super::Config::from_toml_str(body).unwrap();
        let message = super::validate(&config).unwrap_err().to_string();
        assert!(message.contains("[compaction] mode"), "{message}");
        assert!(!message.contains("hunter2"), "{message}");

        let trim = body.replace("hunter2", "trim");
        let config = super::super::Config::from_toml_str(&trim).unwrap();
        assert!(super::validate(&config).is_ok());
        assert_eq!(config.compaction.mode, "trim");
        assert_eq!(config.compaction.max_summaries_per_session, 8);
        assert_eq!(config.compaction.max_summary_input_tokens, 32_000);

        let absent = body.replace("[compaction]\nmode = \"hunter2\"\n", "");
        let config = super::super::Config::from_toml_str(&absent).unwrap();
        assert_eq!(config.compaction, super::super::CompactionConfig::default());
    }

    #[test]
    fn surreal_bin_rejects_a_relative_path() {
        use super::super::test_support::minimal_config;
        let mut config = minimal_config();
        config.graph.surreal_bin.clear();
        assert!(super::validate(&config).is_ok());
        config.graph.surreal_bin = "bin/surreal".into();
        let message = super::validate(&config).unwrap_err().to_string();
        assert!(
            message.contains("[graph] surreal_bin must be an absolute path"),
            "{message}"
        );
        config.graph.surreal_bin = "/usr/local/bin/surreal".into();
        assert!(super::validate(&config).is_ok());
    }

    #[test]
    fn surreal_bin_rejects_nul_empty_and_directory() {
        use super::super::test_support::minimal_config;
        let mut config = minimal_config();
        config.graph.surreal_bin = "/usr/bin/surreal\0".into();
        let message = super::validate(&config).unwrap_err().to_string();
        assert!(message.contains("NUL"), "{message}");
        assert!(!message.contains('\0'), "{message}");

        config.graph.surreal_bin = "   ".into();
        let message = super::validate(&config).unwrap_err().to_string();
        assert!(message.contains("must not be empty"), "{message}");

        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("surreal");
        std::fs::create_dir(&folder).unwrap();
        let directory =
            crate::surrealdb_manager::find_binary(folder.to_str().unwrap()).unwrap_err();
        assert!(
            directory.to_string().contains("not a regular file"),
            "{directory}"
        );

        let empty = dir.path().join("empty-surreal");
        std::fs::write(&empty, "").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&empty, std::fs::Permissions::from_mode(0o644)).unwrap();
        let missing_exec =
            crate::surrealdb_manager::find_binary(empty.to_str().unwrap()).unwrap_err();
        assert!(
            missing_exec.to_string().contains("not executable"),
            "{missing_exec}"
        );
    }

    #[test]
    fn missing_graph_server_defaults_to_spawn() {
        let graph: super::super::GraphConfig = toml::from_str("enabled = true\n").unwrap();
        assert_eq!(graph.server, "spawn");
        assert!(graph.surreal_bin.is_empty());
    }

    #[test]
    fn defaults_validate() {
        assert!(validate_liveness(&LivenessConfig::default()).is_ok());
    }

    #[test]
    fn voice_secret_must_differ_from_the_owner_secret() {
        let mut config = super::super::test_support::minimal_config();
        config.security.secret = Some("same-value".into());
        config.security.voice_secret = Some("same-value".into());
        let message = super::validate(&config).unwrap_err().to_string();
        assert!(message.contains("voice_secret"), "{message}");
        assert!(!message.contains("same-value"), "{message}");

        config.security.voice_secret = Some("other-value".into());
        assert!(super::validate(&config).is_ok());
    }

    #[test]
    fn flap_knobs_must_describe_a_usable_sample() {
        let rejected = [
            liveness(|c| c.flap_min_samples = 1),
            liveness(|c| c.flap_window_size = 4),
            liveness(|c| c.flap_window_size = super::super::MAX_FLAP_WINDOW_SIZE + 1),
            liveness(|c| c.flap_min_success_percent = 0),
            liveness(|c| c.flap_min_success_percent = 100),
            liveness(|c| c.flap_window_hours = 0),
        ];
        for config in rejected {
            assert!(
                validate_liveness(&config).is_err(),
                "expected rejection for {config:?}"
            );
        }
    }

    #[test]
    fn disarmed_flap_rule_skips_its_own_knobs() {
        let config = liveness(|c| {
            c.flap_enabled = false;
            c.flap_min_samples = 0;
            c.flap_window_size = 0;
        });
        assert!(validate_liveness(&config).is_ok());
    }
}
