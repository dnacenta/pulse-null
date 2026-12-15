mod compaction;
mod probe;
pub(crate) mod validate;

pub use compaction::CompactionConfig;
pub use probe::{ProbeCadence, ProbeConfig};

use std::cell::Cell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

const CONFIG_FILENAME: &str = "pulse-null.toml";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// The pulse's identity. `[entity]` is the pre-rename spelling (PN-115).
    #[serde(alias = "entity")]
    pub pulse: PulseConfig,
    pub server: ServerConfig,
    pub llm: LlmConfig,
    pub security: SecurityConfig,
    #[serde(default)]
    pub trust: TrustConfig,
    #[serde(default)]
    pub owner: OwnerConfig,
    #[serde(default)]
    pub memory: MemoryConfig,
    #[serde(default)]
    pub scheduler: SchedulerConfig,
    #[serde(default)]
    pub pipeline: PipelineConfig,
    #[serde(default)]
    pub monitoring: MonitoringConfig,
    #[serde(default)]
    pub autonomy: AutonomyConfig,
    #[serde(default)]
    pub caliber: CaliberConfig,
    /// Terminal UI look and motion (PN-102).
    #[serde(default)]
    pub tui: TuiConfig,
    #[serde(default)]
    pub graph: GraphConfig,
    #[serde(default)]
    pub prediction: PredictionConfig,
    #[serde(default)]
    pub tension: TensionConfig,
    #[serde(default)]
    pub outreach: OutreachConfig,
    #[serde(default)]
    pub sessions: SessionConfig,
    #[serde(default)]
    pub context_buffer: crate::context_buffer::ContextBufferConfig,
    #[serde(default)]
    pub session_health: crate::session_health::SessionHealthConfig,
    #[serde(default)]
    pub platform: PlatformConfig,
    #[serde(default)]
    pub system_prompt_budget: SystemPromptBudgetConfig,
    /// What a session over its context budget may spend (PN-183).
    #[serde(default)]
    pub compaction: CompactionConfig,
    /// Growth-record probes (PN-144); off by default.
    #[serde(default)]
    pub probe: ProbeConfig,
    /// Receipt file. Off unless `enabled` or `PULSE_NULL_RECEIPTS=required`.
    /// `receipts verify` and `show` read `path` either way.
    #[serde(default, skip_serializing_if = "ReceiptsConfig::is_unset")]
    pub receipts: ReceiptsConfig,
    #[serde(default)]
    pub peers: HashMap<String, PeerConfig>,
    #[serde(default)]
    pub plugins: HashMap<String, toml::Value>,
    /// Caps on the turns plugins run for guests (PN-110 audit R2-5).
    #[serde(default)]
    pub plugin_turns: PluginTurnsConfig,
}

/// `[receipts]`: whether the daemon writes a receipt file, and where.
///
/// Off by default. `PULSE_NULL_RECEIPTS=required` forces `enabled` and
/// `require_protected` on; the file cannot turn that off.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReceiptsConfig {
    /// The daemon opens the store only when this is true, or when the
    /// environment requires receipts.
    #[serde(default)]
    pub enabled: bool,
    /// Empty uses `/var/lib/pulse-null/<pulse>/receipts.jsonl`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub path: String,
    /// Refuse to write unless the protection probe passes. Default true.
    #[serde(default = "default_require_protected")]
    pub require_protected: bool,
    /// What a row records. `digest` hashes the text and does not store it.
    #[serde(default = "default_receipt_content")]
    pub content: String,
}

fn default_require_protected() -> bool {
    true
}

fn default_receipt_content() -> String {
    "digest".to_string()
}

impl Default for ReceiptsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            path: String::new(),
            require_protected: true,
            content: default_receipt_content(),
        }
    }
}

impl ReceiptsConfig {
    fn is_unset(&self) -> bool {
        !self.enabled && self.path.is_empty() && self.require_protected && self.content == "digest"
    }
}

/// Environment variable that forces receipts on, with protection required.
pub(crate) const RECEIPTS_ENV: &str = "PULSE_NULL_RECEIPTS";

thread_local! {
    static RECEIPTS_ENV_LOCK_HELD: Cell<bool> = const { Cell::new(false) };
}
static RECEIPTS_ENV_LOCK: Mutex<()> = Mutex::new(());

struct ReceiptsEnvHold {
    release: bool,
    _guard: Option<std::sync::MutexGuard<'static, ()>>,
    /// Same lock as a test that forks or changes the dumpable flag.
    #[cfg(test)]
    _process: Option<crate::process_state::Hold>,
}

impl Drop for ReceiptsEnvHold {
    fn drop(&mut self) {
        if self.release {
            RECEIPTS_ENV_LOCK_HELD.with(|held| held.set(false));
        }
    }
}

/// Serialize reads of [`RECEIPTS_ENV`] with a test that sets it.
/// Re-entrant on the thread that already holds it.
fn hold_receipts_env() -> ReceiptsEnvHold {
    if RECEIPTS_ENV_LOCK_HELD.with(|held| held.get()) {
        return ReceiptsEnvHold {
            release: false,
            _guard: None,
            #[cfg(test)]
            _process: None,
        };
    }
    #[cfg(test)]
    let process = crate::process_state::Hold::acquire();
    let guard = RECEIPTS_ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    RECEIPTS_ENV_LOCK_HELD.with(|held| held.set(true));
    ReceiptsEnvHold {
        release: true,
        _guard: Some(guard),
        #[cfg(test)]
        _process: Some(process),
    }
}

/// Run `body` while this thread holds the receipts environment lock.
///
/// A holder must not wait on a worker that needs the same lock. The process
/// lock under this one panics after its wait instead of hanging.
#[cfg(test)]
pub(crate) fn with_receipts_env<T>(body: impl FnOnce() -> T) -> T {
    let _hold = hold_receipts_env();
    body()
}

/// Whether the daemon writes receipts, after the environment override.
///
/// `PULSE_NULL_RECEIPTS=required` (case-insensitive, trimmed) forces
/// receipts on and protection required. Any other non-empty value is
/// warned once and ignored. The decision is [`effective_receipts`].
pub(crate) fn receipts_mode(config: &ReceiptsConfig) -> ReceiptsMode {
    let _hold = hold_receipts_env();
    let raw = std::env::var(RECEIPTS_ENV).ok();
    log_receipts_env(raw.as_deref());
    effective_receipts(config, raw.as_deref())
}

/// Receipts after the environment override: on or off, and whether a write
/// requires the protection probe to pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ReceiptsMode {
    pub enabled: bool,
    pub require_protected: bool,
}

enum ReceiptsEnvClass {
    Unset,
    Required,
    Other,
}

fn receipts_env_class(env: Option<&str>) -> ReceiptsEnvClass {
    let Some(raw) = env else {
        return ReceiptsEnvClass::Unset;
    };
    let value = raw.trim();
    if value.is_empty() {
        return ReceiptsEnvClass::Unset;
    }
    if value.eq_ignore_ascii_case("required") {
        return ReceiptsEnvClass::Required;
    }
    ReceiptsEnvClass::Other
}

fn log_receipts_env(env: Option<&str>) {
    match receipts_env_class(env) {
        ReceiptsEnvClass::Required => {
            static LOGGED: AtomicBool = AtomicBool::new(false);
            if !LOGGED.swap(true, Ordering::Relaxed) {
                tracing::info!("receipts are required by the environment");
            }
        }
        ReceiptsEnvClass::Other => {
            static LOGGED: AtomicBool = AtomicBool::new(false);
            if !LOGGED.swap(true, Ordering::Relaxed) {
                tracing::warn!(
                    "PULSE_NULL_RECEIPTS is not a recognized value; receipts follow the config file"
                );
            }
        }
        ReceiptsEnvClass::Unset => {}
    }
}

/// Receipts mode after applying `PULSE_NULL_RECEIPTS` to the config keys.
///
/// `env` is the raw value, or `None` when the variable is unset. `required`
/// forces both keys on. Anything else leaves the file's values.
#[must_use]
pub(crate) fn effective_receipts(config: &ReceiptsConfig, env: Option<&str>) -> ReceiptsMode {
    match receipts_env_class(env) {
        ReceiptsEnvClass::Required => ReceiptsMode {
            enabled: true,
            require_protected: true,
        },
        ReceiptsEnvClass::Unset | ReceiptsEnvClass::Other => ReceiptsMode {
            enabled: config.enabled,
            require_protected: config.require_protected,
        },
    }
}

/// `[plugin_turns]`: what a plugin's guests may cost (PN-110 audit R2-5).
///
/// A plugin fed from outside — a phone line, a Discord guild — runs paid
/// turns for anyone who reaches it. On top of the per-plugin pool and rate
/// bucket, these cap the guests; the owner's turns are never counted. `0`
/// turns a cap off.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PluginTurnsConfig {
    /// Guest turns one plugin may run per UTC day. Counted in memory: a
    /// restart starts the day's count again.
    pub daily_turns: u32,
    /// Turns one voice call may take.
    pub voice_turns_per_call: u32,
    /// Turns one guest sender on a text channel (a Discord user) may take
    /// in a burst...
    pub guest_burst: u32,
    /// ...and then per minute.
    pub guest_per_minute: f64,
}

impl Default for PluginTurnsConfig {
    fn default() -> Self {
        Self {
            daily_turns: 150,
            voice_turns_per_call: 20,
            guest_burst: 5,
            guest_per_minute: 6.0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PulseConfig {
    pub name: String,
    pub owner_name: String,
    pub owner_alias: String,
    /// Path to shared rule/protocol files (*.md). Loaded into system prompt.
    #[serde(default)]
    pub rules_dir: Option<String>,
    /// When true, the pulse's own rules load only from root-owned files, and
    /// only when every directory below the pulse root, through that rules
    /// directory, is root-owned and not group- or world-writable. The pulse
    /// root itself is not checked, because the pulse owns its home. The rule file
    /// itself must not be group- or world-writable either, so strict mode
    /// enforces mode 0644. Strict mode also rejects a rules path on a FUSE
    /// filesystem. Where the pulse user
    /// can still mount filesystems, deny that too (`NoNewPrivileges=yes`,
    /// `PrivateDevices=yes` or no `/dev/fuse`, no setuid fusermount for the
    /// pulse user): the loader can only check what it can see. False reads
    /// a file the running user or root owns.
    ///
    /// The environment variable is the guarantee, and it is decided before
    /// this file is trusted. `PULSE_NULL_RULES_REQUIRE_ROOT` set to `1`,
    /// `true`, or `yes` forces strict mode; `0` and `false` leave this key;
    /// any other value is ignored and warned once. When strict mode is in
    /// effect, `pulse-null.toml` must itself be root-owned, one link, not
    /// group- or world-writable, and not on FUSE, or the pulse is skipped
    /// and no key (`rules_dir`, the CLI adapter, this one) is taken from it.
    /// This key counts only after that check passes. A strict deployment
    /// keeps the file `root:pulse` `0644`. The pulse root is not required to
    /// be root-owned, so the file must be immutable (`chattr +i`) or
    /// otherwise non-renamable; that is an operator step and is not verified
    /// here. A rename inside the pulse-owned directory can replace the file,
    /// and the replacement fails this check, so the pulse is skipped
    /// (unloadable) rather than run from the replacement.
    #[serde(default)]
    pub rules_require_root: bool,
}

/// Environment variable that forces strict pulse-rule checks.
pub(crate) const RULES_REQUIRE_ROOT_ENV: &str = "PULSE_NULL_RULES_REQUIRE_ROOT";

thread_local! {
    static RULES_ENV_LOCK_HELD: Cell<bool> = const { Cell::new(false) };
}
static RULES_ENV_LOCK: Mutex<()> = Mutex::new(());

struct RulesEnvHold {
    release: bool,
    _guard: Option<std::sync::MutexGuard<'static, ()>>,
    /// Same lock as a test that forks or changes the dumpable flag.
    #[cfg(test)]
    _process: Option<crate::process_state::Hold>,
}

impl Drop for RulesEnvHold {
    fn drop(&mut self) {
        if self.release {
            RULES_ENV_LOCK_HELD.with(|held| held.set(false));
        }
    }
}

/// Serialize reads of [`RULES_REQUIRE_ROOT_ENV`] with a test that sets it.
/// Re-entrant on the thread that already holds it, so the test can call back
/// into [`rules_require_root`].
fn hold_rules_env() -> RulesEnvHold {
    if RULES_ENV_LOCK_HELD.with(|held| held.get()) {
        return RulesEnvHold {
            release: false,
            _guard: None,
            #[cfg(test)]
            _process: None,
        };
    }
    #[cfg(test)]
    let process = crate::process_state::Hold::acquire();
    let guard = RULES_ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    RULES_ENV_LOCK_HELD.with(|held| held.set(true));
    RulesEnvHold {
        release: true,
        _guard: Some(guard),
        #[cfg(test)]
        _process: Some(process),
    }
}

/// Run `body` while this thread holds the environment lock.
#[cfg(test)]
pub(crate) fn with_rules_require_root_env<T>(body: impl FnOnce() -> T) -> T {
    let _hold = hold_rules_env();
    body()
}

/// Whether pulse rules are under strict checks.
///
/// `PULSE_NULL_RULES_REQUIRE_ROOT` set to `1`, `true`, or `yes`
/// (case-insensitive) forces strict mode, and the config file cannot turn
/// it off. `0` and `false` leave the config value. Any other non-empty value
/// is treated as unset and warned once. The decision is
/// [`effective_rules_require_root`].
pub(crate) fn rules_require_root(pulse: &PulseConfig) -> bool {
    let _hold = hold_rules_env();
    let raw = std::env::var(RULES_REQUIRE_ROOT_ENV).ok();
    log_rules_require_root_env(raw.as_deref());
    effective_rules_require_root(pulse.rules_require_root, raw.as_deref())
}

enum RulesEnvClass {
    Unset,
    Force,
    LeaveConfig,
    Unparseable,
}

fn rules_env_class(env: Option<&str>) -> RulesEnvClass {
    let Some(raw) = env else {
        return RulesEnvClass::Unset;
    };
    let value = raw.trim();
    if value.is_empty() {
        return RulesEnvClass::Unset;
    }
    if ["1", "true", "yes"]
        .iter()
        .any(|token| value.eq_ignore_ascii_case(token))
    {
        return RulesEnvClass::Force;
    }
    if ["0", "false"]
        .iter()
        .any(|token| value.eq_ignore_ascii_case(token))
    {
        return RulesEnvClass::LeaveConfig;
    }
    RulesEnvClass::Unparseable
}

fn log_rules_require_root_env(env: Option<&str>) {
    match rules_env_class(env) {
        RulesEnvClass::Force => {
            static LOGGED: AtomicBool = AtomicBool::new(false);
            if !LOGGED.swap(true, Ordering::Relaxed) {
                tracing::info!("strict mode is forced by the environment");
            }
        }
        RulesEnvClass::Unparseable => {
            static LOGGED: AtomicBool = AtomicBool::new(false);
            if !LOGGED.swap(true, Ordering::Relaxed) {
                tracing::warn!(
                    "PULSE_NULL_RULES_REQUIRE_ROOT is not a recognized value; strict mode follows the config file"
                );
            }
        }
        RulesEnvClass::Unset | RulesEnvClass::LeaveConfig => {}
    }
}

/// Strict mode after applying the environment override to the config key.
///
/// `env` is the raw `PULSE_NULL_RULES_REQUIRE_ROOT` value, or `None` when
/// the variable is unset.
#[must_use]
pub(crate) fn effective_rules_require_root(config_value: bool, env: Option<&str>) -> bool {
    match rules_env_class(env) {
        RulesEnvClass::Force => true,
        RulesEnvClass::Unset | RulesEnvClass::LeaveConfig | RulesEnvClass::Unparseable => {
            config_value
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    #[serde(default = "default_host")]
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmConfig {
    #[serde(default = "default_provider")]
    pub provider: String,
    pub api_key: Option<String>,
    #[serde(default = "default_model")]
    pub model: String,
    #[serde(default = "default_max_tokens")]
    pub max_tokens: u32,
    /// Base URL for the LLM API (used by Ollama; defaults to http://localhost:11434).
    #[serde(default)]
    pub base_url: Option<String>,
    /// Which agent CLI the `cli` provider drives: `"claude"`, `"grok"` or
    /// `"codex"`. Required when `provider = "cli"`.
    #[serde(default)]
    pub adapter: Option<String>,
    /// Path to the agent CLI binary; defaults to the adapter's own name on
    /// `PATH`. `claude_bin` is the pre-PN-106 spelling and still loads.
    #[serde(default, alias = "claude_bin")] // vendor-ok: pre-PN-106 key
    pub cli_bin: Option<String>,
    /// Reasoning effort hint for CLIs that take one (the grok adapter maps it
    /// to `--reasoning-effort`; default "low" — high cost ~20s of hidden
    /// thinking per chat turn on the live entity).
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    /// Maximum estimated tokens in conversation before compaction triggers (0 = default 150k).
    #[serde(default)]
    pub context_budget: usize,
    /// Model to fall back to when the default `model` refuses a turn on an
    /// Anthropic Usage-Policy (AUP) refusal. Empty/absent disables the
    /// fallback. Typically `"claude-opus-5"` — matches the scheduled-task pins.
    #[serde(default)]
    pub fallback_model: Option<String>,
    /// Master switch for the reactive refusal fallback (default true). When
    /// false, a refusal returns the normal error path (with turn rollback).
    #[serde(default = "default_fallback_on_refusal")]
    pub fallback_on_refusal: bool,
}

impl LlmConfig {
    /// Fold pre-PN-106 provider spellings into the current vocabulary,
    /// returning one deprecation notice per rewrite. `"claude-code"` was the
    /// name of the subprocess provider before it became `cli` + an adapter;
    /// `"claude"` was the Anthropic HTTP API.
    pub fn normalize(&mut self) -> Vec<String> {
        let mut notices = Vec::new();
        match self.provider.as_str() {
            "claude-code" => {
                // vendor-ok: pre-PN-106 alias
                self.provider = "cli".into();
                if self.adapter.is_none() {
                    self.adapter = Some("claude".into()); // vendor-ok: what claude-code meant
                }
                notices.push(
                    "[llm] provider = \"claude-code\" is deprecated — use provider = \"cli\" with adapter = \"claude\"" // vendor-ok: alias notice
                        .into(),
                );
            }
            "claude" => {
                // vendor-ok: pre-PN-106 alias
                self.provider = "anthropic".into();
                notices.push(
                    "[llm] provider = \"claude\" is deprecated — use provider = \"anthropic\"" // vendor-ok: alias notice
                        .into(),
                );
            }
            _ => {}
        }
        notices
    }

    /// The adapter name when this config drives an agent CLI.
    pub fn cli_adapter(&self) -> Option<&str> {
        match self.provider.as_str() {
            "cli" => self.adapter.as_deref(),
            "claude-code" => self.adapter.as_deref().or(Some("claude")), // vendor-ok: pre-PN-106 alias
            _ => None,
        }
    }

    /// The model to retry a refused turn on, or `None` when the fallback is
    /// disabled or unconfigured.
    ///
    /// Returns `Some(model)` only when `fallback_on_refusal` is true **and**
    /// `fallback_model` is a non-empty, non-whitespace string.
    #[must_use]
    pub fn fallback_target(&self) -> Option<&str> {
        if !self.fallback_on_refusal {
            return None;
        }
        self.fallback_model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SecurityConfig {
    pub secret: Option<String>,
    /// Credential for the HTTP voice stream pool, sent as `X-Echo-Secret`.
    /// Must differ from [`Self::secret`] when both are set. Absent means
    /// there is no voice credential: the owner secret never selects that pool.
    #[serde(default)]
    pub voice_secret: Option<String>,
    #[serde(default = "default_true")]
    pub injection_detection: bool,
}

impl SecurityConfig {
    /// The voice-stream credential, when one is set and it is not the same
    /// string as [`Self::secret`].
    ///
    /// An equal pair is not a voice credential, so the owner secret cannot
    /// select the voice pool. Startup validation rejects that pair; this
    /// still returns `None` for a config built by hand.
    #[must_use]
    pub fn voice_credential(&self) -> Option<&str> {
        let voice = self
            .voice_secret
            .as_deref()
            .filter(|secret| !secret.trim().is_empty())?;
        let collides = self
            .secret
            .as_deref()
            .is_some_and(|owner| !owner.trim().is_empty() && owner == voice);
        if collides {
            None
        } else {
            Some(voice)
        }
    }
}

/// Owner identity configuration for sender resolution.
///
/// Maps known owner identities (Discord ID, phone number, name) so that
/// messages from any of these senders are resolved to the "owner" identity
/// class regardless of the channel they arrive on.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct OwnerConfig {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub discord_id: Option<String>,
    #[serde(default)]
    pub phone: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TrustConfig {
    #[serde(default)]
    pub trusted: Vec<String>,
    #[serde(default)]
    pub verified: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryConfig {
    #[serde(default = "default_memory_limit")]
    pub memory_max_lines: usize,
    #[serde(default = "default_archive_max")]
    pub archive_max_logs: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchedulerConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_timezone")]
    pub timezone: String,
    #[serde(default)]
    pub output: OutputConfig,
    #[serde(default)]
    pub liveness: LivenessConfig,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            timezone: default_timezone(),
            output: OutputConfig::default(),
            liveness: LivenessConfig::default(),
        }
    }
}

/// Hard cap on the rolling outcome window kept per task.
///
/// This bounds `task_health.json`, so it is a constant rather than a knob:
/// `flap_window_size` may narrow the sample the flap rule looks at, never
/// widen what is stored.
pub const MAX_FLAP_WINDOW_SIZE: u32 = 20;

/// Scheduler liveness alarm — turns a silent task outage into a webhook alert.
///
/// Three rules watch three failure shapes:
///
/// * **Sustained** — a task alerts after `alert_after_consecutive_failures`
///   failures in a row, then repeats on a backoff ladder
///   (`alert_backoff_hours`, then 4× that).
/// * **Intermittent** — a task alerts when fewer than
///   `flap_min_success_percent` of its last `flap_window_size` cycles
///   succeeded, over at least `flap_min_samples` cycles no older than
///   `flap_window_hours`. This is the half-broken task that never strings
///   enough failures together to trip the sustained rule.
/// * **Global** — nothing at all has succeeded for
///   `global_silence_alert_hours` while tasks are enabled. Set it above the
///   longest interval in your schedule.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LivenessConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Consecutive failures of one task before the first [ALERT].
    #[serde(default = "default_alert_after_consecutive_failures")]
    pub alert_after_consecutive_failures: u32,
    /// Hours without a success on *any* task before the global [ALERT].
    #[serde(default = "default_global_silence_alert_hours")]
    pub global_silence_alert_hours: u64,
    /// Hours before the first repeat of a still-unresolved alert.
    #[serde(default = "default_alert_backoff_hours")]
    pub alert_backoff_hours: u64,
    /// Whether the intermittent-failure (flap) rule is armed.
    #[serde(default = "default_true")]
    pub flap_enabled: bool,
    /// Recent cycles the flap rule judges, at most [`MAX_FLAP_WINDOW_SIZE`].
    #[serde(default = "default_flap_window_size")]
    pub flap_window_size: u32,
    /// Cycles older than this are ignored by the flap rule. Keeps the count
    /// window from letting month-old failures speak for a slow task.
    #[serde(default = "default_flap_window_hours")]
    pub flap_window_hours: u64,
    /// Cycles required in the window before the flap rule may fire at all.
    #[serde(default = "default_flap_min_samples")]
    pub flap_min_samples: u32,
    /// Success rate (percent) below which the window counts as flapping.
    #[serde(default = "default_flap_min_success_percent")]
    pub flap_min_success_percent: u32,
}

impl Default for LivenessConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            alert_after_consecutive_failures: default_alert_after_consecutive_failures(),
            global_silence_alert_hours: default_global_silence_alert_hours(),
            alert_backoff_hours: default_alert_backoff_hours(),
            flap_enabled: true,
            flap_window_size: default_flap_window_size(),
            flap_window_hours: default_flap_window_hours(),
            flap_min_samples: default_flap_min_samples(),
            flap_min_success_percent: default_flap_min_success_percent(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct OutputConfig {
    /// Webhook URL for [SHARE:] output (Discord, Slack, etc.)
    #[serde(default)]
    pub share_webhook: Option<String>,
    /// Endpoint for [CALL:] output (voice plugin)
    #[serde(default)]
    pub call_endpoint: Option<String>,
    /// Webhook URL for per-failure task diagnostics (`[task-error]` lines).
    ///
    /// These carry the full error text at the moment of failure and exist to
    /// *diagnose*, not to alarm — the alarm is
    /// [`LivenessConfig`]'s `[ALERT]` / `[RESOLVED]`. Point this at a
    /// different channel than `share_webhook` so the alarm channel contains
    /// nothing that looks like an alarm.
    ///
    /// Unset falls back to `share_webhook` with plain, un-alarming framing —
    /// silence would lose the only full error text there is. See
    /// [`crate::scheduler::diagnostics`].
    #[serde(default)]
    pub diagnostics_webhook: Option<String>,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            memory_max_lines: 200,
            archive_max_logs: 100,
        }
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: default_host(),
            port: default_port(),
        }
    }
}

impl Config {
    /// Load config from pulse-null.toml in the current directory
    pub fn load() -> Result<Self, crate::errors::ConfigError> {
        let path = Self::find_config()?;
        Self::load_path(&path)
    }

    /// Load config from a specific directory
    pub fn load_from(dir: &std::path::Path) -> Result<Self, crate::errors::ConfigError> {
        Self::load_path(&dir.join(CONFIG_FILENAME))
    }

    fn load_path(path: &std::path::Path) -> Result<Self, crate::errors::ConfigError> {
        // The environment is the guarantee: it is decided before the file is
        // trusted. The file's own key counts only after the file passes.
        if env_forces_strict_rules() {
            let content = read_strict_config(path)?;
            return finish_load(path, &content);
        }
        let content = std::fs::read_to_string(path)?;
        let mut config = Self::from_toml_str(&content)?;
        if config.pulse.rules_require_root {
            let checked = read_strict_config(path)?;
            return finish_load(path, &checked);
        }
        for notice in config.llm.normalize() {
            tracing::warn!("{}: {}", path.display(), notice);
        }
        validate::validate(&config)?;
        Ok(config)
    }

    /// Parse a `pulse-null.toml` body (unvalidated), accepting the
    /// pre-PN-115 layout: `[entity]` is read as `[pulse]`, and the
    /// caliber-echo `[pulse]` table it used to sit beside as `[caliber]`.
    pub fn from_toml_str(content: &str) -> Result<Self, crate::errors::ConfigError> {
        let mut doc: toml::Table = toml::from_str(content)?;
        if !doc.contains_key(LEGACY_IDENTITY_SECTION) {
            // Parse the text itself so errors keep their line numbers.
            return Ok(toml::from_str(content)?);
        }
        migrate_legacy_sections(&mut doc).map_err(crate::errors::ConfigError::Validation)?;
        tracing::warn!(
            "pulse-null.toml uses the pre-PN-115 [{LEGACY_IDENTITY_SECTION}] section — \
             still accepted; rename it to [pulse]"
        );
        Ok(toml::Value::Table(doc).try_into()?)
    }

    /// Find pulse-null.toml by walking up from current directory
    pub fn find_config() -> Result<PathBuf, crate::errors::ConfigError> {
        let mut dir = std::env::current_dir()?;
        loop {
            let candidate = dir.join(CONFIG_FILENAME);
            if candidate.exists() {
                return Ok(candidate);
            }
            if !dir.pop() {
                return Err(crate::errors::ConfigError::NotFound(format!(
                    "No {} found. Run `pulse-null init` first.",
                    CONFIG_FILENAME
                )));
            }
        }
    }

    /// Get the pulse root directory (where pulse-null.toml lives)
    pub fn root_dir(&self) -> Result<PathBuf, crate::errors::ConfigError> {
        let path = Self::find_config()?;
        Ok(path
            .parent()
            .ok_or_else(|| crate::errors::ConfigError::Validation("Invalid config path".into()))?
            .to_path_buf())
    }

    /// Resolve the API key from config or environment
    pub fn resolve_api_key(&self) -> Option<String> {
        self.llm
            .api_key
            .clone()
            .or_else(|| std::env::var("ANTHROPIC_API_KEY").ok())
            .or_else(|| std::env::var("PULSE_NULL_API_KEY").ok())
    }
}

fn finish_load(
    path: &std::path::Path,
    content: &str,
) -> Result<Config, crate::errors::ConfigError> {
    let mut config = Config::from_toml_str(content)?;
    for notice in config.llm.normalize() {
        tracing::warn!("{}: {}", path.display(), notice);
    }
    validate::validate(&config)?;
    Ok(config)
}

/// `PULSE_NULL_RULES_REQUIRE_ROOT` forces strict mode. Logged once, same as
/// [`rules_require_root`]. The file is not consulted.
fn env_forces_strict_rules() -> bool {
    let _hold = hold_rules_env();
    let raw = std::env::var(RULES_REQUIRE_ROOT_ENV).ok();
    log_rules_require_root_env(raw.as_deref());
    matches!(rules_env_class(raw.as_deref()), RulesEnvClass::Force)
}

/// Read `path` only when it passes the strict file check, and every
/// directory strictly below the pulse root and above the file passes the
/// same directory walk as the rules loader. The pulse root itself is not
/// checked: the pulse owns its home, so a strict deployment must make the
/// file non-renamable. Bytes come from the opened descriptor.
fn read_strict_config(path: &std::path::Path) -> Result<String, crate::errors::ConfigError> {
    use std::io::Read;
    let pulse_root = path.parent().unwrap_or(path);
    if let Some((blocked, reason)) =
        crate::server::prompt::strict_config_dir_block(pulse_root, path)
    {
        return Err(refuse_strict_config(&blocked, &reason));
    }
    let opened = crate::fs_safe::open_regular(path)?;
    let Some((mut file, meta)) = opened else {
        return Err(crate::errors::ConfigError::NotFound(format!(
            "No {} found. Run `pulse-null init` first.",
            CONFIG_FILENAME
        )));
    };
    if let Some(reason) = crate::server::prompt::strict_config_file_block(&file, &meta) {
        return Err(refuse_strict_config(path, &reason));
    }
    let mut content = String::new();
    file.read_to_string(&mut content)?;
    Ok(content)
}

fn refuse_strict_config(path: &std::path::Path, reason: &str) -> crate::errors::ConfigError {
    tracing::warn!("Skipping pulse config: {}: {reason}", path.display());
    crate::errors::ConfigError::Validation(format!("{}: {reason}", path.display()))
}

fn default_host() -> String {
    "127.0.0.1".to_string()
}

fn default_port() -> u16 {
    3100
}

fn default_provider() -> String {
    "anthropic".to_string()
}

fn default_model() -> String {
    crate::anthropic_provider::DEFAULT_MODEL.to_string()
}

fn default_max_tokens() -> u32 {
    4096
}

fn default_true() -> bool {
    true
}

fn default_fallback_on_refusal() -> bool {
    true
}

fn default_memory_limit() -> usize {
    200
}

fn default_archive_max() -> usize {
    100
}

fn default_timezone() -> String {
    "UTC".to_string()
}

fn default_alert_after_consecutive_failures() -> u32 {
    3
}

fn default_global_silence_alert_hours() -> u64 {
    6
}

fn default_alert_backoff_hours() -> u64 {
    6
}

fn default_flap_window_size() -> u32 {
    MAX_FLAP_WINDOW_SIZE
}

fn default_flap_window_hours() -> u64 {
    168
}

fn default_flap_min_samples() -> u32 {
    5
}

fn default_flap_min_success_percent() -> u32 {
    70
}

// Identity-class session limit defaults

fn default_owner_message_cap() -> usize {
    200
}

fn default_owner_time_cap() -> u64 {
    28800 // 8 hours
}

fn default_peer_message_cap() -> usize {
    30
}

fn default_peer_time_cap() -> u64 {
    3600 // 1 hour
}

fn default_guest_message_cap() -> usize {
    20
}

fn default_guest_time_cap() -> u64 {
    1800 // 30 minutes
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PipelineConfig {
    pub enabled: bool,
    pub learning_soft: usize,
    pub learning_hard: usize,
    pub thoughts_soft: usize,
    pub thoughts_hard: usize,
    pub curiosity_soft: usize,
    pub curiosity_hard: usize,
    pub reflections_soft: usize,
    pub reflections_hard: usize,
    pub praxis_soft: usize,
    pub praxis_hard: usize,
    pub thoughts_staleness_days: u32,
    pub curiosity_staleness_days: u32,
    pub freeze_threshold: u32,
}

impl PipelineConfig {
    /// Convert to shared pipeline thresholds.
    pub fn to_thresholds(&self) -> pulse_system_types::monitoring::PipelineThresholds {
        pulse_system_types::monitoring::PipelineThresholds {
            learning_soft: self.learning_soft,
            learning_hard: self.learning_hard,
            thoughts_soft: self.thoughts_soft,
            thoughts_hard: self.thoughts_hard,
            curiosity_soft: self.curiosity_soft,
            curiosity_hard: self.curiosity_hard,
            reflections_soft: self.reflections_soft,
            reflections_hard: self.reflections_hard,
            praxis_soft: self.praxis_soft,
            praxis_hard: self.praxis_hard,
        }
    }
}

impl Default for PipelineConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            learning_soft: 5,
            learning_hard: 8,
            thoughts_soft: 5,
            thoughts_hard: 10,
            curiosity_soft: 3,
            curiosity_hard: 7,
            reflections_soft: 15,
            reflections_hard: 20,
            praxis_soft: 5,
            praxis_hard: 10,
            thoughts_staleness_days: 7,
            curiosity_staleness_days: 14,
            freeze_threshold: 3,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MonitoringConfig {
    pub enabled: bool,
    pub window_size: usize,
    pub min_samples: usize,
}

impl Default for MonitoringConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            window_size: 10,
            min_samples: 5,
        }
    }
}

/// Configuration for the self-initiation / autonomy system
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AutonomyConfig {
    /// Enable tools for scheduled tasks and the intent queue
    pub enabled: bool,
    /// Maximum tool execution rounds for autonomous sessions (lower than chat's 25)
    pub max_tool_rounds: u32,
    /// How often to check the intent queue (seconds)
    pub intent_poll_interval: u64,
    /// Maximum intents that can be queued at once
    pub max_queue_size: usize,
    /// Maximum intents processed per hour (sliding window)
    pub max_intents_per_hour: u32,
    /// Maximum chain depth (prevents infinite A→B→C chains)
    pub max_chain_depth: u32,
    /// Event-driven intent configuration
    #[serde(default)]
    pub events: EventsConfig,
}

impl Default for AutonomyConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_tool_rounds: 15,
            intent_poll_interval: 60,
            max_queue_size: 20,
            max_intents_per_hour: 10,
            max_chain_depth: 5,
            events: EventsConfig::default(),
        }
    }
}

/// Event-driven behaviour under `[autonomy.events]`.
///
/// The five switches that let the pulse's own activity queue intents
/// (`post_conversation`, `pipeline_alert`, `pipeline_frozen`,
/// `cognitive_decline`, `pipeline_conversion_low`) were removed in PN-133:
/// those events never become intents now. Old configs that still set them
/// parse fine; unknown keys are ignored.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EventsConfig {
    /// Send a `[task-error]` diagnostic when a scheduled task fails.
    ///
    /// The diagnostic is state-aware: one per failure streak plus one per
    /// change of error text. Turning this off leaves the liveness alarm as
    /// the only failure signal.
    pub provider_error: bool,
}

impl Default for EventsConfig {
    fn default() -> Self {
        Self {
            provider_error: true,
        }
    }
}

fn default_graph_server() -> String {
    "spawn".to_string()
}

/// Configuration for recall-graph knowledge graph integration
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GraphConfig {
    /// Enable graph memory
    pub enabled: bool,
    /// Auto-ingest conversation archives into the graph
    pub auto_ingest: bool,
    /// Sync pipeline documents to graph after task/intent execution
    pub pipeline_sync: bool,
    /// Connection mode: "embedded" or "server"
    pub mode: String,
    /// Who runs SurrealDB when `mode` is `"server"`. `"spawn"` starts it.
    /// `"system"` uses `surrealdb.service` and never starts or stops it.
    #[serde(default = "default_graph_server")]
    pub server: String,
    /// Absolute path of the `surreal` binary. Empty uses `PATH`, then
    /// `/usr/local/bin/surreal`.
    #[serde(default)]
    pub surreal_bin: String,
    /// Shared data directory for SurrealDB server (default: /opt/pulse-null)
    pub data_dir: Option<String>,
    /// Endpoint used by tests instead of `127.0.0.1:8787`.
    #[cfg(test)]
    #[serde(skip)]
    pub test_addr: Option<String>,
    /// Recall the episodes closest to each owner's `/chat` message, from
    /// the owner's sessions, the pulse's own work and authenticated local
    /// peers only, and put them in a block before it in the current user
    /// message, for that provider call only. Never stored: the session
    /// keeps the message without the block. A turn waits for recall at most
    /// 2 s.
    pub context_injection: bool,
    /// Recall for a guest's or a peer's turn too, from its own earlier
    /// sessions only.
    pub context_injection_guests: bool,
    /// Size cap of the recalled-memory block, header and footer included,
    /// in tokens of 4 bytes.
    pub context_max_tokens: usize,
    /// Extract entities and relationships from each archive right after it
    /// is ingested, in the background, one archive at a time. Uses the
    /// provider `memory/.recall-echo.toml` configures, spawned with this
    /// pulse's allowlisted CLI environment.
    pub extract: bool,
    /// Tokens extraction may spend per UTC day; 0 means no cap. Checked
    /// before each archive, so a day can overrun by at most one archive.
    /// Spend is recorded in `<pulse>/graph_extraction.json`.
    pub extract_daily_token_budget: u64,
    /// Let the graph fetch its embedding model when the local cache lacks a
    /// file. Off, everything that embeds needs the model already cached:
    /// ingest, recall, the pipeline and vigil syncs, `graph_query`
    /// search/episodes, extraction and outreach novelty are refused with one
    /// warning each, and nothing is downloaded.
    pub allow_model_download: bool,
}

impl Default for GraphConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            auto_ingest: true,
            pipeline_sync: true,
            mode: "embedded".to_string(),
            server: default_graph_server(),
            surreal_bin: String::new(),
            #[cfg(test)]
            test_addr: None,
            data_dir: None,
            context_injection: false,
            context_injection_guests: false,
            context_max_tokens: 500,
            extract: true,
            extract_daily_token_budget: 2_000_000,
            allow_model_download: false,
        }
    }
}

/// `[prediction]` — what is left of the prediction store (PN-133).
///
/// Free-form predictions were retired in Phase 0: nothing writes
/// `predictions.json` except the boot migration that voids open ones, which
/// runs regardless of this section. `enabled` now only decides whether the
/// tension substrate reads the store's recorded prediction errors and opens
/// threads for those above `surprise_threshold`. The other keys older
/// configs carry (`cycle_predictions`, `session_predictions`,
/// `weekly_predictions`, `importance_threshold`, `max_unresolved`,
/// `max_errors`) are ignored.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PredictionConfig {
    /// Let the tension substrate ingest recorded prediction errors.
    pub enabled: bool,
    /// Surprise above which a recorded prediction error opens a tension
    /// thread. Surprise is the LLM's own 0.0–1.0 self-assessment.
    pub surprise_threshold: f64,
}

impl Default for PredictionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            surprise_threshold: 0.3,
        }
    }
}

/// Configuration for the tension store (Persistent Cognition Substrate).
/// See `persistent-cognition-substrate-spec.md` §5.
///
/// The tick period the accrual constants are quoted against is
/// [`crate::tension::TICK_INTERVAL_MINUTES`], not a knob: accrual is
/// integrated over wall-clock time so that a restart neither loses nor
/// double-counts pressure, which makes the sampling period an
/// implementation detail rather than a tuning surface.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TensionConfig {
    /// Enable the tension store: per-tick accrual, salience gating and
    /// top-k thread injection into cycle prompts.
    pub enabled: bool,

    // INITIAL GUESS — calibration pending. All four constants below are
    // unfounded until 100 cycles of data exist. Do not cite them as tuned.
    /// Tension added per tick to a live thread.
    pub base_rate: f64,
    /// Hours; accrual doubles per this interval untouched.
    pub age_weight_half: f64,
    /// Discharge for a thread actually worked.
    pub work_credit: f64,
    /// Tension above which a cycle is worth spending.
    pub cycle_threshold: f64,

    /// STARVATION GUARD — run regardless below this rate.
    ///
    /// Without it a quiet period silently becomes a period of no cognition,
    /// and the system looks healthy from inside because nothing is
    /// reporting. Setting this to 0 disarms the guard and is never correct.
    pub floor_interval_hours: u64,
    /// Beyond this, forced triage, NOT silent eviction.
    ///
    /// The store admits the thread and raises a [`crate::tension::TriageDemand`]
    /// the pulse has to answer. Dropping at the cap is the defect in the
    /// intent queue's `push()` and in the `predictions.json` prune; this is
    /// the third store and it does not reproduce it.
    pub max_live_threads: usize,
    /// Threads injected into each cycle prompt, highest tension first.
    pub top_k_injected: usize,
}

impl Default for TensionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            base_rate: 0.05,
            age_weight_half: 72.0,
            work_credit: 1.0,
            cycle_threshold: 2.0,
            floor_interval_hours: 6,
            max_live_threads: 40,
            top_k_injected: 5,
        }
    }
}

/// Configuration for interest-triggered outreach (PN-94).
///
/// See `interest-triggered-outreach-spec.md` §5. The caps are deliberately
/// tighter than feels necessary: under-firing this channel is recoverable,
/// over-firing it is not — once D starts skimming past unprompted messages,
/// no config change brings the channel back (spec §6.4).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct OutreachConfig {
    /// Master switch. When false no salience candidate is ever admitted.
    pub enabled: bool,
    /// Discord channel key the outreach lands on.
    pub channel: String,
    /// First hour of the quiet window, in `scheduler.timezone` local time.
    pub quiet_hours_start: u32,
    /// First hour *after* the quiet window.
    pub quiet_hours_end: u32,
    /// Daily cap for `Finding`.
    pub cap_finding: u32,
    /// Daily cap for `Development` — the kind most likely to become slop.
    pub cap_development: u32,
    /// Daily cap for `Callback`.
    pub cap_callback: u32,
    /// Messages per kind the rolling response rate is measured over.
    pub feedback_window: usize,
    /// Response rate below which the daily cap is halved and D is told.
    pub response_rate_floor: f64,
    /// Cosine similarity at or above which a headline is a restatement.
    pub novelty_similarity_max: f64,
    /// Automatic `Call` routing. Stays off until the Discord channel has a
    /// track record — an unprompted phone call has a wildly different cost
    /// profile (spec §2.5).
    pub allow_call_routing: bool,
}

impl OutreachConfig {
    /// Daily cap configured for `kind`, or `None` when the kind is uncapped.
    ///
    /// `Blocking` is uncapped by design: its failure mode is under-firing,
    /// which stalls D's work silently (spec §2.2).
    #[must_use]
    pub fn cap_for(&self, kind: crate::events::SalienceKind) -> Option<u32> {
        use crate::events::SalienceKind;
        match kind {
            SalienceKind::Finding => Some(self.cap_finding),
            SalienceKind::Development => Some(self.cap_development),
            SalienceKind::Callback => Some(self.cap_callback),
            SalienceKind::Blocking => None,
        }
    }
}

impl Default for OutreachConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            channel: "echo".to_string(),
            quiet_hours_start: 23,
            quiet_hours_end: 8,
            cap_finding: 2,
            cap_development: 1,
            cap_callback: 2,
            feedback_window: 20,
            response_rate_floor: 0.3,
            novelty_similarity_max: 0.85,
            allow_call_routing: false,
        }
    }
}

/// Configuration for session persistence
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionConfig {
    /// Time-to-live for inactive sessions in seconds (default: 24h)
    pub ttl_seconds: u64,
    /// Maximum number of concurrent sessions (LRU eviction)
    pub max_sessions: usize,
    /// Background cleanup interval in seconds
    pub cleanup_interval_seconds: u64,
    /// Whether to persist sessions to disk
    pub persist: bool,
    /// Enable write-ahead logging for crash resilience
    pub wal_enabled: bool,
    /// Fsync policy for WAL writes: "user_only", "all", or "none"
    pub wal_fsync: crate::wal::WalFsync,
    /// Enable incremental checkpoints during long conversations
    pub checkpoint_enabled: bool,
    /// Messages between checkpoints (default: 20)
    pub checkpoint_interval: u64,
    /// Seconds between checkpoints (default: 600 = 10 min)
    pub checkpoint_time: u64,
    /// Max WAL size in bytes before forced checkpoint (default: 512KB)
    pub wal_max_size: u64,
    /// Default message cap for channels without specific limits (0 = no limit).
    pub default_message_cap: usize,
    /// Default session time limit in seconds for channels without specific limits (0 = no limit).
    pub default_time_cap_seconds: u64,
    /// Per-channel overrides for session limits.
    /// Built-in defaults exist for "discord" (50 msgs / 2h), "voice" (30 msgs / 30min),
    /// and "comms" (30 msgs / 1h). Explicit config here overrides built-in defaults.
    pub channel_limits: HashMap<String, ChannelLimits>,

    // --- Identity-class session limits (Phase 1: Unified Session) ---
    /// Session limits for the owner (unified across all channels).
    #[serde(default = "default_owner_message_cap")]
    pub owner_message_cap: usize,
    /// Owner session time limit in seconds (default: 8h).
    #[serde(default = "default_owner_time_cap")]
    pub owner_time_cap_seconds: u64,
    /// Session limits for peer pulses.
    #[serde(default = "default_peer_message_cap")]
    pub peer_message_cap: usize,
    /// Peer session time limit in seconds (default: 1h).
    #[serde(default = "default_peer_time_cap")]
    pub peer_time_cap_seconds: u64,
    /// Session limits for unknown/guest senders.
    #[serde(default = "default_guest_message_cap")]
    pub guest_message_cap: usize,
    /// Guest session time limit in seconds (default: 30min).
    #[serde(default = "default_guest_time_cap")]
    pub guest_time_cap_seconds: u64,
}

impl SessionConfig {
    /// Get session limits based on resolved identity class.
    ///
    /// Identity classes:
    /// - owner → generous limits (200 msgs / 8h)
    /// - `peer:*` → moderate limits (30 msgs / 1h)
    /// - `guest:*` → tight limits (20 msgs / 30min)
    pub fn get_identity_limits(
        &self,
        resolved_key: &crate::session_key::SessionKey,
    ) -> ChannelLimits {
        use crate::session_key::Principal;
        let (message_cap, time_cap_seconds) = match resolved_key.principal() {
            Principal::Owner => (self.owner_message_cap, self.owner_time_cap_seconds),
            Principal::Peer(_) => (self.peer_message_cap, self.peer_time_cap_seconds),
            Principal::Guest(_) => (self.guest_message_cap, self.guest_time_cap_seconds),
        };
        ChannelLimits {
            message_cap,
            time_cap_seconds,
        }
    }

    /// Get channel limits for a given channel, with built-in defaults for known channel types.
    ///
    /// Lookup order:
    /// 1. Explicit `channel_limits` from TOML config
    /// 2. Built-in defaults for known channels (discord, voice, comms)
    /// 3. `default_message_cap` / `default_time_cap_seconds`
    ///
    /// Retained for backward compatibility. New code should use
    /// `get_identity_limits()` with a resolved identity key.
    #[allow(dead_code)]
    pub fn get_channel_limits(&self, channel: &str) -> ChannelLimits {
        // Explicit config takes priority
        if let Some(limits) = self.channel_limits.get(channel) {
            return limits.clone();
        }
        // Built-in defaults for known channel types
        match channel {
            "discord" => ChannelLimits {
                message_cap: 50,
                time_cap_seconds: 7200,
            },
            "voice" => ChannelLimits {
                message_cap: 30,
                time_cap_seconds: 1800,
            },
            "comms" => ChannelLimits {
                message_cap: 30,
                time_cap_seconds: 3600,
            },
            _ => ChannelLimits {
                message_cap: self.default_message_cap,
                time_cap_seconds: self.default_time_cap_seconds,
            },
        }
    }
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            ttl_seconds: 86400,
            max_sessions: 50,
            cleanup_interval_seconds: 300,
            persist: true,
            wal_enabled: true,
            wal_fsync: crate::wal::WalFsync::UserOnly,
            checkpoint_enabled: true,
            checkpoint_interval: 20,
            checkpoint_time: 600,
            wal_max_size: 524288,
            default_message_cap: 100,
            default_time_cap_seconds: 14400,
            channel_limits: HashMap::new(),
            owner_message_cap: default_owner_message_cap(),
            owner_time_cap_seconds: default_owner_time_cap(),
            peer_message_cap: default_peer_message_cap(),
            peer_time_cap_seconds: default_peer_time_cap(),
            guest_message_cap: default_guest_message_cap(),
            guest_time_cap_seconds: default_guest_time_cap(),
        }
    }
}

/// Awareness document generation mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AwarenessMode {
    /// Full mode: conceptual framing template + capabilities manifest.
    Full,
    /// Compact mode: capabilities manifest only (saves ~2k tokens).
    Compact,
}

impl std::fmt::Display for AwarenessMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Full => write!(f, "full"),
            Self::Compact => write!(f, "compact"),
        }
    }
}

/// Configuration for platform awareness (AWARENESS.md generation)
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PlatformConfig {
    /// Platform awareness mode.
    pub mode: AwarenessMode,
}

impl Default for PlatformConfig {
    fn default() -> Self {
        Self {
            mode: AwarenessMode::Full,
        }
    }
}

/// Configuration for a remote peer pulse
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerConfig {
    pub host: String,
    pub port: u16,
    #[serde(default)]
    pub secret: Option<String>,
}

/// Per-channel session limits for automatic reset.
///
/// When a session exceeds its message cap or time cap, the session is
/// automatically reset: the current conversation is archived, a structured
/// handoff summary is created, and a fresh session starts.
///
/// Configure in TOML as:
/// ```toml
/// [sessions.channel_limits.discord]
/// message_cap = 50
/// time_cap_seconds = 7200
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ChannelLimits {
    /// Maximum messages before session auto-reset (0 = no limit).
    pub message_cap: usize,
    /// Maximum session duration in seconds before auto-reset (0 = no limit).
    pub time_cap_seconds: u64,
}

impl Default for ChannelLimits {
    fn default() -> Self {
        Self {
            message_cap: 100,
            time_cap_seconds: 14400, // 4 hours
        }
    }
}

/// Configuration for system prompt budgeting (Phase 6: Context Management).
///
/// Controls the maximum token budget for the system prompt and per-component
/// caps. When the assembled system prompt exceeds the budget, lower-priority
/// components are progressively trimmed.
///
/// Priority tiers (highest to lowest):
/// 1. The instruction file + rules/protocol files (essential — never trimmed)
/// 2. SELF.md, MEMORY.md, EPHEMERAL.md, AWARENESS.md, THOUGHT_STACK.md
///    (high priority — truncated only as last resort, THOUGHT_STACK.md first)
/// 3. FINDINGS.md, graph awareness (trimmable)
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SystemPromptBudgetConfig {
    /// Enable system prompt budgeting. When false, the prompt is assembled
    /// without any size limits (legacy behavior).
    pub enabled: bool,
    /// Maximum estimated tokens for the entire system prompt.
    pub token_budget: usize,
    /// Per-component token caps, applied while `enabled` is true. Components
    /// exceeding their cap are truncated. 0 means no cap for that component.
    #[serde(alias = "claude_md_cap")] // vendor-ok: pre-PN-106 key
    pub instructions_cap: usize,
    pub rules_cap: usize,
    pub self_md_cap: usize,
    pub memory_cap: usize,
    pub ephemeral_cap: usize,
    pub findings_cap: usize,
    /// Token cap for THOUGHT_STACK.md in the **chat** prompt only.
    ///
    /// The stack is the autonomous loop's working memory: scheduled tasks
    /// and intents carry it whole (bounded by `thought_stack_max_bytes`),
    /// because there it is the work. In a conversation it is background,
    /// and without its own cap it is the one High-tier block that can grow
    /// to the byte ceiling (~12K tokens) and crowd everything else out of
    /// the budget. The head is kept: the stack is written kernel-first,
    /// newest-first.
    pub thought_stack_chat_cap: usize,
    /// Hard byte ceiling for THOUGHT_STACK.md content.
    ///
    /// The `*_max_bytes` ceilings are safety limits, not budgeting: they are
    /// enforced even when `enabled` is false. Line counts do not bound bytes —
    /// a 60-line THOUGHT_STACK of 3KB lines is 180KB — and an oversized prompt
    /// is what killed every subprocess spawn for seven weeks.
    pub thought_stack_max_bytes: usize,
    /// Hard byte ceiling for AWARENESS.md content (API/Ollama providers only).
    pub awareness_max_bytes: usize,
    /// Hard byte ceiling for MEMORY.md content, complementing
    /// `memory.memory_max_lines`.
    pub memory_max_bytes: usize,
}

impl Default for SystemPromptBudgetConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            token_budget: 17_000,
            instructions_cap: 5_000,
            rules_cap: 3_000,
            self_md_cap: 4_000,
            memory_cap: 4_000,
            ephemeral_cap: 2_000,
            findings_cap: 1_500,
            thought_stack_chat_cap: 4_000,
            thought_stack_max_bytes: 48 * 1024,
            awareness_max_bytes: 16 * 1024,
            memory_max_bytes: 32 * 1024,
        }
    }
}

/// Terminal UI configuration (PN-102).
///
/// ```toml
/// [tui]
/// theme = "gruvbox"     # a built-in name, or "system" to follow Omarchy
/// motion = "full"       # full | reduced | off
/// nerd_font = "auto"    # auto | on | off
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TuiConfig {
    /// A built-in palette name (default `gruvbox`), or `"system"` to read the
    /// Omarchy current theme (falling back to Gruvbox dark).
    pub theme: String,
    /// `"full"`, `"reduced"` or `"off"`.
    pub motion: String,
    /// `"auto"`, `"on"` or `"off"` — whether to draw Nerd Font glyphs.
    pub nerd_font: String,
}

impl Default for TuiConfig {
    fn default() -> Self {
        Self {
            theme: "gruvbox".to_string(),
            motion: "full".to_string(),
            nerd_font: "auto".to_string(),
        }
    }
}

/// The section that held the pulse's identity before PN-115 (now `[pulse]`).
const LEGACY_IDENTITY_SECTION: &str = "entity";

/// Keys of the `[pulse]` identity table. Before PN-115 a `[pulse]` table
/// held caliber-echo settings instead (now `[caliber]`); one carrying none of
/// these keys next to an `[entity]` table is that legacy section.
const PULSE_IDENTITY_KEYS: [&str; 4] = ["name", "owner_name", "owner_alias", "rules_dir"];

/// Rewrite the pre-PN-115 layout in place: `[entity]` becomes `[pulse]`, and
/// the legacy caliber `[pulse]` it would collide with becomes `[caliber]`.
/// Ambiguous mixes of old and new names are refused, never guessed at.
fn migrate_legacy_sections(doc: &mut toml::Table) -> Result<(), String> {
    let Some(identity) = doc.remove(LEGACY_IDENTITY_SECTION) else {
        return Ok(());
    };
    if let Some(existing) = doc.remove("pulse") {
        let Some(table) = existing.as_table() else {
            return Err("[pulse] must be a table".into());
        };
        if PULSE_IDENTITY_KEYS.iter().any(|k| table.contains_key(*k)) {
            return Err(
                "both [entity] and [pulse] name the pulse — keep [pulse] and remove [entity]"
                    .into(),
            );
        }
        if doc.contains_key("caliber") {
            return Err(
                "both [pulse] (the pre-PN-115 caliber settings) and [caliber] are \
                 present — merge them into [caliber]"
                    .into(),
            );
        }
        doc.insert("caliber".into(), existing);
    }
    doc.insert("pulse".into(), identity);
    Ok(())
}

/// Configuration for caliber-echo outcome tracking (`[caliber]`; `[pulse]`
/// before PN-115).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CaliberConfig {
    /// Enable outcome recording after task/intent execution
    pub enabled: bool,
    /// Maximum outcomes to keep (rolling window)
    pub max_outcomes: usize,
}

impl Default for CaliberConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_outcomes: 200,
        }
    }
}

#[cfg(test)]
pub mod test_support {
    use super::*;

    /// A `Config` with every required field filled in and everything else at
    /// its default — the starting point for tests that need to vary one knob.
    pub fn minimal_config() -> Config {
        Config {
            pulse: PulseConfig {
                name: "Test".into(),
                owner_name: "Owner".into(),
                owner_alias: "O".into(),
                rules_dir: None,
                rules_require_root: false,
            },
            server: ServerConfig::default(),
            llm: LlmConfig {
                provider: default_provider(),
                api_key: Some("test-key".into()),
                model: default_model(),
                max_tokens: default_max_tokens(),
                base_url: None,
                adapter: None,
                cli_bin: None,
                reasoning_effort: None,
                context_budget: 0,
                fallback_model: None,
                fallback_on_refusal: true,
            },
            security: SecurityConfig {
                secret: None,
                voice_secret: None,
                injection_detection: true,
            },
            trust: TrustConfig::default(),
            owner: OwnerConfig::default(),
            memory: MemoryConfig::default(),
            scheduler: SchedulerConfig::default(),
            pipeline: PipelineConfig::default(),
            monitoring: MonitoringConfig::default(),
            autonomy: AutonomyConfig::default(),
            caliber: CaliberConfig::default(),
            graph: GraphConfig::default(),
            prediction: PredictionConfig::default(),
            tension: TensionConfig::default(),
            outreach: OutreachConfig::default(),
            sessions: SessionConfig::default(),
            context_buffer: crate::context_buffer::ContextBufferConfig::default(),
            session_health: crate::session_health::SessionHealthConfig::default(),
            platform: PlatformConfig::default(),
            system_prompt_budget: SystemPromptBudgetConfig::default(),
            compaction: CompactionConfig::default(),
            probe: ProbeConfig::default(),
            receipts: ReceiptsConfig::default(),
            peers: HashMap::new(),
            plugins: HashMap::new(),
            tui: TuiConfig::default(),
            plugin_turns: PluginTurnsConfig::default(),
        }
    }

    /// A pulse that boots without the network: an Ollama provider on a
    /// closed local port that nothing calls, no graph, no autonomy, no
    /// scheduler, and an ephemeral loopback port.
    pub fn offline_config() -> Config {
        let mut config = minimal_config();
        config.llm.provider = "ollama".to_string();
        config.llm.base_url = Some("http://127.0.0.1:9".to_string());
        config.graph.enabled = false;
        config.autonomy.enabled = false;
        config.scheduler.enabled = false;
        config.server.host = "127.0.0.1".to_string();
        config.server.port = 0;
        config
    }
}

#[cfg(test)]
mod outreach_config_tests {
    use super::*;
    use crate::events::SalienceKind;

    #[test]
    fn defaults_match_the_spec() {
        let cfg = OutreachConfig::default();
        assert!(cfg.enabled);
        assert_eq!(cfg.channel, "echo");
        assert_eq!(cfg.quiet_hours_start, 23);
        assert_eq!(cfg.quiet_hours_end, 8);
        assert_eq!(cfg.cap_finding, 2);
        assert_eq!(cfg.cap_development, 1);
        assert_eq!(cfg.cap_callback, 2);
        assert_eq!(cfg.feedback_window, 20);
        assert!((cfg.response_rate_floor - 0.3).abs() < f64::EPSILON);
        assert!((cfg.novelty_similarity_max - 0.85).abs() < f64::EPSILON);
        assert!(!cfg.allow_call_routing);
    }

    #[test]
    fn blocking_is_uncapped_every_other_kind_is_not() {
        let cfg = OutreachConfig::default();
        assert_eq!(cfg.cap_for(SalienceKind::Blocking), None);
        assert_eq!(cfg.cap_for(SalienceKind::Finding), Some(2));
        assert_eq!(cfg.cap_for(SalienceKind::Development), Some(1));
        assert_eq!(cfg.cap_for(SalienceKind::Callback), Some(2));
    }

    #[test]
    fn absent_section_deserializes_to_defaults() {
        let cfg: OutreachConfig = toml::from_str("").unwrap();
        assert_eq!(cfg.cap_development, 1);
        assert!(!cfg.allow_call_routing);
    }

    #[test]
    fn partial_section_keeps_unspecified_defaults() {
        let cfg: OutreachConfig = toml::from_str("cap_development = 0\nenabled = false\n").unwrap();
        assert_eq!(cfg.cap_development, 0);
        assert!(!cfg.enabled);
        assert_eq!(cfg.quiet_hours_start, 23);
    }
}

#[cfg(test)]
mod graph_config_tests {
    use super::*;

    #[test]
    fn model_download_is_off_unless_the_section_turns_it_on() {
        assert!(!GraphConfig::default().allow_model_download);
        let absent: GraphConfig = toml::from_str("extract = false\n").unwrap();
        assert!(!absent.allow_model_download);
        let on: GraphConfig = toml::from_str("allow_model_download = true\n").unwrap();
        assert!(on.allow_model_download);
        assert!(on.extract, "the other keys keep their defaults");
    }

    #[test]
    fn recall_injection_is_off_for_everyone_unless_turned_on() {
        let default = GraphConfig::default();
        assert!(!default.context_injection);
        assert!(!default.context_injection_guests);
        assert_eq!(default.context_max_tokens, 500);
        let absent: GraphConfig = toml::from_str("extract = false\n").unwrap();
        assert!(!absent.context_injection);
        assert!(!absent.context_injection_guests);
        let on: GraphConfig =
            toml::from_str("context_injection = true\ncontext_injection_guests = true\n").unwrap();
        assert!(on.context_injection);
        assert!(on.context_injection_guests);
    }
}

#[cfg(test)]
mod fallback_tests {
    use super::*;

    fn llm(model: Option<&str>, on: bool) -> LlmConfig {
        LlmConfig {
            provider: default_provider(),
            api_key: None,
            model: default_model(),
            max_tokens: default_max_tokens(),
            base_url: None,
            adapter: None,
            cli_bin: None,
            reasoning_effort: None,
            context_budget: 0,
            fallback_model: model.map(str::to_string),
            fallback_on_refusal: on,
        }
    }

    #[test]
    fn enabled_with_model_returns_target() {
        assert_eq!(
            llm(Some("claude-opus-5"), true).fallback_target(),
            Some("claude-opus-5")
        );
    }

    #[test]
    fn disabled_returns_none_even_with_model() {
        assert_eq!(llm(Some("claude-opus-5"), false).fallback_target(), None);
    }

    #[test]
    fn enabled_without_model_returns_none() {
        assert_eq!(llm(None, true).fallback_target(), None);
    }

    #[test]
    fn enabled_with_empty_model_returns_none() {
        assert_eq!(llm(Some(""), true).fallback_target(), None);
    }

    #[test]
    fn enabled_with_whitespace_model_returns_none() {
        assert_eq!(llm(Some("   "), true).fallback_target(), None);
    }

    #[test]
    fn target_is_trimmed() {
        assert_eq!(
            llm(Some("  claude-opus-5  "), true).fallback_target(),
            Some("claude-opus-5")
        );
    }

    #[test]
    fn serde_defaults_disable_fallback_when_absent() {
        // A [llm] block without the new fields: fallback_on_refusal defaults
        // true but no model ⇒ fallback disabled.
        let toml = r#"
            provider = "claude-code"
            model = "claude-fable-5"
        "#;
        let cfg: LlmConfig = toml::from_str(toml).unwrap();
        assert!(cfg.fallback_on_refusal);
        assert_eq!(cfg.fallback_model, None);
        assert_eq!(cfg.fallback_target(), None);
    }
    // --- PN-106: provider vocabulary and its deprecated spellings ---

    fn llm_cfg(provider: &str, adapter: Option<&str>) -> LlmConfig {
        LlmConfig {
            provider: provider.into(),
            api_key: None,
            model: "m".into(),
            max_tokens: 100,
            base_url: None,
            adapter: adapter.map(str::to_string),
            cli_bin: None,
            reasoning_effort: None,
            context_budget: 0,
            fallback_model: None,
            fallback_on_refusal: true,
        }
    }

    #[test]
    fn normalize_folds_deprecated_provider_spellings() {
        let mut legacy_cli = llm_cfg("claude-code", None); // vendor-ok: alias under test
        let notices = legacy_cli.normalize();
        assert_eq!(legacy_cli.provider, "cli");
        assert_eq!(legacy_cli.adapter.as_deref(), Some("claude")); // vendor-ok: what the alias meant
        assert_eq!(notices.len(), 1);
        assert!(notices[0].contains("deprecated"));

        let mut legacy_http = llm_cfg("claude", None); // vendor-ok: alias under test
        assert_eq!(legacy_http.normalize().len(), 1);
        assert_eq!(legacy_http.provider, "anthropic");

        let mut current = llm_cfg("cli", Some("grok")); // vendor-ok: adapter under test
        assert!(current.normalize().is_empty());
        assert_eq!(current.cli_adapter(), Some("grok")); // vendor-ok: adapter under test
        assert_eq!(llm_cfg("ollama", None).cli_adapter(), None);
        assert_eq!(llm_cfg("cli", None).cli_adapter(), None);
    }

    #[test]
    fn config_aliases_load_from_toml() {
        let llm: LlmConfig = toml::from_str(
            "provider = \"cli\"\nadapter = \"codex\"\nmodel = \"m\"\nclaude_bin = \"/opt/bin/codex\"\n", // vendor-ok: aliases under test
        )
        .unwrap();
        assert_eq!(llm.cli_bin.as_deref(), Some("/opt/bin/codex")); // vendor-ok: alias under test
        let budget: SystemPromptBudgetConfig = toml::from_str("claude_md_cap = 1234\n").unwrap(); // vendor-ok: alias under test
        assert_eq!(budget.instructions_cap, 1234);
        // An explicit adapter survives the legacy provider spelling, folded or not.
        let mut legacy_grok = llm_cfg("claude-code", Some("grok")); // vendor-ok: alias under test
        assert_eq!(legacy_grok.cli_adapter(), Some("grok")); // vendor-ok: adapter under test
        legacy_grok.normalize();
        assert_eq!(legacy_grok.cli_adapter(), Some("grok")); // vendor-ok: adapter under test
    }

    #[test]
    fn validate_requires_a_known_adapter_for_cli() {
        let mut config = test_support::minimal_config();
        config.llm = llm_cfg("cli", None);
        let err = validate::validate(&config).unwrap_err().to_string();
        assert!(err.contains("needs an adapter"), "{err}");

        config.llm = llm_cfg("cli", Some("nonesuch"));
        let err = validate::validate(&config).unwrap_err().to_string();
        assert!(err.contains("Unknown [llm] adapter"), "{err}");

        config.llm = llm_cfg("cli", Some("grok")); // vendor-ok: adapter under test
        validate::validate(&config).unwrap();
        config.llm = llm_cfg("nonesuch", None);
        assert!(validate::validate(&config).is_err());
    }
}

/// PN-115: the `[entity]` → `[pulse]` rename keeps pre-rename configs booting.
#[cfg(test)]
mod pulse_rename_tests {
    use super::*;

    const REST: &str = "[server]\nport = 3200\n[llm]\nprovider = \"claude-code\"\n\
                        [security]\n";

    fn identity(section: &str) -> String {
        format!("[{section}]\nname = \"Echo\"\nowner_name = \"D\"\nowner_alias = \"D\"\n")
    }

    /// The five `[autonomy.events]` switches PN-133 removed still parse in a
    /// live config; they are ignored, and the one switch left is honoured.
    #[test]
    fn removed_autonomy_event_keys_still_parse() {
        let text = format!(
            "{}{REST}[autonomy.events]\npost_conversation = true\npipeline_alert = true\n\
             pipeline_frozen = false\ncognitive_decline = true\n\
             pipeline_conversion_low = true\nprovider_error = false\n",
            identity("pulse")
        );
        let cfg = Config::from_toml_str(&text).unwrap();
        assert!(!cfg.autonomy.events.provider_error);
    }

    /// The `[prediction]` keys PN-133 retired still parse in a live config;
    /// the two that remain are honoured.
    #[test]
    fn removed_prediction_keys_still_parse() {
        let text = format!(
            "{}{REST}[prediction]\nenabled = false\ncycle_predictions = true\n\
             session_predictions = true\nweekly_predictions = true\n\
             surprise_threshold = 0.5\nimportance_threshold = 3.0\n\
             max_unresolved = 20\nmax_errors = 50\n",
            identity("pulse")
        );
        let cfg = Config::from_toml_str(&text).unwrap();
        assert!(!cfg.prediction.enabled);
        assert!((cfg.prediction.surprise_threshold - 0.5).abs() < f64::EPSILON);
    }

    #[test]
    fn pulse_section_parses() {
        let cfg = Config::from_toml_str(&format!("{}{REST}", identity("pulse"))).unwrap();
        assert_eq!(cfg.pulse.name, "Echo");
        assert!(cfg.caliber.enabled);
    }

    #[test]
    fn legacy_entity_section_still_parses() {
        let text = format!("{}{REST}", identity("entity"));
        let cfg = Config::from_toml_str(&text).unwrap();
        assert_eq!(cfg.pulse.name, "Echo");
        assert_eq!(cfg.pulse.owner_alias, "D");
        // The serde alias alone also accepts it, for direct deserialisers.
        let direct: Config = toml::from_str(&text).unwrap();
        assert_eq!(direct.pulse.name, "Echo");
    }

    #[test]
    fn legacy_caliber_pulse_section_moves_to_caliber() {
        let text = format!(
            "{}[pulse]\nenabled = false\nmax_outcomes = 7\n{REST}",
            identity("entity")
        );
        let cfg = Config::from_toml_str(&text).unwrap();
        assert_eq!(cfg.pulse.name, "Echo");
        assert!(!cfg.caliber.enabled);
        assert_eq!(cfg.caliber.max_outcomes, 7);
    }

    #[test]
    fn new_caliber_section_parses() {
        let text = format!("{}[caliber]\nenabled = false\n{REST}", identity("pulse"));
        let cfg = Config::from_toml_str(&text).unwrap();
        assert!(!cfg.caliber.enabled);
        assert_eq!(cfg.caliber.max_outcomes, 200);
    }

    #[test]
    fn ambiguous_mixes_are_refused() {
        let both = format!("{}{}{REST}", identity("entity"), identity("pulse"));
        assert!(Config::from_toml_str(&both).is_err());
        let two_calibers = format!(
            "{}[pulse]\nenabled = false\n[caliber]\nenabled = true\n{REST}",
            identity("entity")
        );
        assert!(Config::from_toml_str(&two_calibers).is_err());
    }

    #[test]
    fn context_buffer_entity_filter_is_an_alias() {
        for key in ["entity_filter", "pulse_filter"] {
            let text = format!(
                "{}[context_buffer]\n{key} = false\n{REST}",
                identity("pulse")
            );
            let cfg = Config::from_toml_str(&text).unwrap();
            assert!(!cfg.context_buffer.pulse_filter, "{key}");
        }
    }

    #[test]
    fn rules_require_root_defaults_false_and_can_be_set() {
        let cfg = Config::from_toml_str(&format!("{}{REST}", identity("pulse"))).unwrap();
        assert!(!cfg.pulse.rules_require_root);
        let cfg = Config::from_toml_str(&format!(
            "{}rules_require_root = true\n{REST}",
            identity("pulse")
        ))
        .unwrap();
        assert!(cfg.pulse.rules_require_root);
    }

    #[test]
    fn effective_rules_require_root_follows_the_env_matrix() {
        for config_value in [false, true] {
            assert_eq!(
                effective_rules_require_root(config_value, None),
                config_value,
                "unset"
            );
            assert!(effective_rules_require_root(config_value, Some("1")));
            assert!(
                effective_rules_require_root(config_value, Some(" 1 ")),
                "trimmed 1"
            );
            assert!(effective_rules_require_root(config_value, Some("true")));
            assert!(effective_rules_require_root(config_value, Some("YES")));
            assert_eq!(
                effective_rules_require_root(config_value, Some("0")),
                config_value,
                "0"
            );
            assert_eq!(
                effective_rules_require_root(config_value, Some("false")),
                config_value,
                "false"
            );
            assert_eq!(
                effective_rules_require_root(config_value, Some("garbage")),
                config_value,
                "garbage"
            );
        }
    }

    #[test]
    fn strict_config_file_accepts_root_owned_0644() {
        // ext4, not FUSE. No chown: the metadata is injected.
        assert!(
            crate::server::prompt::strict_config_file_reject(0, 0o644, 1, Ok(0xef53)).is_none()
        );
        assert_eq!(
            crate::server::prompt::strict_config_file_reject(4_242, 0o644, 1, Ok(0xef53))
                .as_deref(),
            Some("strict mode wants root")
        );
        let r = crate::server::prompt::strict_config_file_reject;
        assert_eq!(
            r(0, 0o664, 1, Ok(0xef53)).as_deref(),
            Some("group- or world-writable")
        );
        assert_eq!(
            r(0, 0o644, 2, Ok(0xef53)).as_deref(),
            Some("has more than one link")
        );
        assert_eq!(
            r(0, 0o644, 1, Ok(0x6573_5546)).as_deref(),
            Some("on a FUSE filesystem")
        );
        assert_eq!(r(0, 0o644, 1, Err("EIO".into())).as_deref(), Some("EIO"));
    }

    #[test]
    fn receipts_path_defaults_empty_and_can_be_set() {
        let bare = Config::from_toml_str(&format!("{}{REST}", identity("pulse"))).unwrap();
        assert!(bare.receipts.path.is_empty());
        assert!(!bare.receipts.enabled);
        assert!(bare.receipts.require_protected);
        assert_eq!(bare.receipts.content, "digest");
        assert!(bare.receipts.is_unset());
        let set = Config::from_toml_str(&format!(
            "{}{REST}[receipts]\npath = \"/tmp/receipts.jsonl\"\nenabled = true\nrequire_protected = false\n",
            identity("pulse")
        ))
        .unwrap();
        assert_eq!(set.receipts.path, "/tmp/receipts.jsonl");
        assert!(set.receipts.enabled);
        assert!(!set.receipts.require_protected);
        assert_eq!(set.receipts.content, "digest");
        assert!(!set.receipts.is_unset());
    }

    #[test]
    fn required_env_forces_receipts_and_the_file_cannot_turn_them_off() {
        let off = ReceiptsConfig {
            enabled: false,
            require_protected: false,
            ..ReceiptsConfig::default()
        };
        assert_eq!(
            effective_receipts(&off, Some("required")),
            ReceiptsMode {
                enabled: true,
                require_protected: true,
            }
        );
        assert_eq!(
            effective_receipts(&off, Some("  Required  ")),
            ReceiptsMode {
                enabled: true,
                require_protected: true,
            }
        );
        assert_eq!(
            effective_receipts(&off, None),
            ReceiptsMode {
                enabled: false,
                require_protected: false,
            }
        );
        assert_eq!(
            effective_receipts(&off, Some("false")),
            effective_receipts(&off, None)
        );
        let on = ReceiptsConfig {
            enabled: true,
            require_protected: false,
            path: "/tmp/receipts.jsonl".into(),
            content: "digest".into(),
        };
        assert_eq!(
            effective_receipts(&on, Some("required")),
            ReceiptsMode {
                enabled: true,
                require_protected: true,
            }
        );
    }

    #[test]
    fn serialises_the_new_names() {
        let cfg = Config::from_toml_str(&format!("{}{REST}", identity("entity"))).unwrap();
        let text = toml::to_string(&cfg).unwrap();
        assert!(text.contains("[pulse]"), "{text}");
        assert!(text.contains("[caliber]"), "{text}");
        assert!(!text.contains("[entity]"), "{text}");
        assert!(text.contains("pulse_filter"), "{text}");
    }
}

#[cfg(test)]
mod strict_config_load_tests {
    use super::*;

    fn body(rules_require_root: bool) -> String {
        format!(
            "[pulse]\nname = \"Echo\"\nowner_name = \"D\"\nowner_alias = \"D\"\n\
             rules_require_root = {rules_require_root}\n\
             [server]\nport = 3200\n[llm]\nprovider = \"claude-code\"\n[security]\n" // vendor-ok: legacy provider under test
        )
    }

    fn write_pulse(dir: &std::path::Path, rules_require_root: bool) -> std::path::PathBuf {
        let path = dir.join("pulse-null.toml");
        std::fs::write(&path, body(rules_require_root)).unwrap();
        path
    }

    fn warnings_from(run: impl FnOnce()) -> String {
        let buf = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
        let sink = std::sync::Arc::clone(&buf);
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .without_time()
            .with_target(false)
            .with_writer(move || LogSink(std::sync::Arc::clone(&sink)))
            .finish();
        tracing::subscriber::with_default(subscriber, run);
        let guard = buf.lock().unwrap();
        String::from_utf8(guard.clone()).unwrap()
    }

    struct LogSink(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for LogSink {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn assert_refused(dir: &std::path::Path) {
        let path = dir.join("pulse-null.toml");
        let err = Config::load_from(dir).unwrap_err().to_string();
        assert!(err.contains(&path.display().to_string()), "{err}");
        assert!(err.contains("strict mode wants root"), "{err}");
    }

    #[test]
    fn unrecognised_rules_require_root_env_warns_once() {
        if !crate::process_state::isolated_test("unrecognised_rules_require_root_env_warns_once") {
            return;
        }
        let pulse = PulseConfig {
            name: "Echo".into(),
            owner_name: "D".into(),
            owner_alias: "D".into(),
            rules_dir: None,
            rules_require_root: false,
        };
        let log = warnings_from(|| {
            with_rules_require_root_env(|| {
                std::env::set_var(RULES_REQUIRE_ROOT_ENV, "garbage");
                struct Clear;
                impl Drop for Clear {
                    fn drop(&mut self) {
                        std::env::remove_var(RULES_REQUIRE_ROOT_ENV);
                    }
                }
                let _clear = Clear;
                assert!(!rules_require_root(&pulse));
                assert!(!rules_require_root(&pulse));
            });
        });
        assert_eq!(log.matches("not a recognized value").count(), 1, "{log}");
    }

    #[test]
    fn strict_load_refuses_a_pulse_owned_config() {
        if !crate::process_state::isolated_test("strict_load_refuses_a_pulse_owned_config") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = write_pulse(dir.path(), true);
        let log = warnings_from(|| assert_refused(dir.path()));
        assert!(
            log.contains("Skipping pulse config:")
                && log.contains(&path.display().to_string())
                && log.contains("strict mode wants root"),
            "{log}"
        );
    }

    #[test]
    fn non_strict_load_accepts_a_pulse_owned_config() {
        let dir = tempfile::tempdir().unwrap();
        write_pulse(dir.path(), false);
        let config = Config::load_from(dir.path()).unwrap();
        assert_eq!(config.pulse.name, "Echo");
        assert!(!config.pulse.rules_require_root);
    }

    #[test]
    fn env_forces_strict_load_of_a_pulse_owned_config() {
        if !crate::process_state::isolated_test("env_forces_strict_load_of_a_pulse_owned_config") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = write_pulse(dir.path(), false);
        let log = warnings_from(|| {
            with_rules_require_root_env(|| {
                std::env::set_var(RULES_REQUIRE_ROOT_ENV, "1");
                struct Clear;
                impl Drop for Clear {
                    fn drop(&mut self) {
                        std::env::remove_var(RULES_REQUIRE_ROOT_ENV);
                    }
                }
                let _clear = Clear;
                assert_refused(dir.path());
            });
        });
        assert!(
            log.contains("Skipping pulse config:")
                && log.contains(&path.display().to_string())
                && log.contains("strict mode wants root"),
            "{log}"
        );
    }

    #[test]
    fn unrecognised_receipts_env_warns_once_and_follows_the_file() {
        if !crate::process_state::isolated_test(
            "unrecognised_receipts_env_warns_once_and_follows_the_file",
        ) {
            return;
        }
        let off = ReceiptsConfig {
            enabled: false,
            require_protected: false,
            ..ReceiptsConfig::default()
        };
        let log = warnings_from(|| {
            with_receipts_env(|| {
                std::env::set_var(RECEIPTS_ENV, "yes");
                struct Clear;
                impl Drop for Clear {
                    fn drop(&mut self) {
                        std::env::remove_var(RECEIPTS_ENV);
                    }
                }
                let _clear = Clear;
                let mode = receipts_mode(&off);
                assert!(!mode.enabled);
                assert!(!mode.require_protected);
                let again = receipts_mode(&off);
                assert!(!again.enabled);
            });
        });
        assert_eq!(log.matches("not a recognized value").count(), 1, "{log}");
    }
}

#[cfg(test)]
mod plugin_turns_config_tests {
    use super::*;

    #[test]
    fn a_missing_section_takes_the_defaults() {
        let cfg: PluginTurnsConfig = toml::from_str("").unwrap();
        assert_eq!(cfg, PluginTurnsConfig::default());
        assert_eq!(cfg.daily_turns, 150);
        assert_eq!(cfg.voice_turns_per_call, 20);
        assert_eq!(cfg.guest_burst, 5);
        assert!((cfg.guest_per_minute - 6.0).abs() < f64::EPSILON);
    }

    #[test]
    fn one_key_overrides_and_the_rest_default() {
        let cfg: PluginTurnsConfig = toml::from_str("daily_turns = 0\n").unwrap();
        assert_eq!(cfg.daily_turns, 0);
        assert_eq!(cfg.voice_turns_per_call, 20);
    }

    #[test]
    fn the_section_parses_in_a_full_config() {
        let mut config = test_support::minimal_config();
        assert_eq!(config.plugin_turns, PluginTurnsConfig::default());
        let table: toml::Value = toml::from_str("voice_turns_per_call = 12\n").unwrap();
        config.plugin_turns = table.try_into().unwrap();
        assert_eq!(config.plugin_turns.voice_turns_per_call, 12);
    }
}
