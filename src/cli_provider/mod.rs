//! The subprocess provider: one agent CLI, spawned per invocation, anchored
//! to the pulse it speaks for.
//!
//! This module is vendor-blind. It stages the prompts in private files,
//! builds a command rooted in the pulse directory with `RECALL_ECHO_HOME`
//! set, feeds the prompt the way the adapter asks, enforces the timeout,
//! and hands the output back to the adapter to interpret. Which flags, which
//! output format, what a refusal looks like — all of that is the adapter's
//! ([`adapter::CliAdapter`]), and adapters live in [`adapters`].

pub mod adapter;
pub mod adapters;
pub mod sandbox;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use pulse_system_types::llm::{
    ContentBlock, LlmResponse, LlmResult, LmProvider, Message, MessageContent, MessageSource, Role,
    StopReason,
};
use tracing::warn;

use crate::errors::{CliError, QuotaError, RefusalError};
use crate::hidden_calls::{HiddenCalls, HiddenKind};
use crate::session::strip_system_prefixes;
use crate::streaming::{StreamEvent, StreamResult, StreamingProvider};
use crate::tool_surface::ToolSurface;

use adapter::{
    CliAdapter, ExitClass, Invocation, Observed, OutputMode, PromptDelivery, Reply, StreamLine,
    SystemPromptDelivery, ToolCall, Usage,
};
use sandbox::Sandbox;

/// Default timeout for a CLI subprocess.
///
/// This is not an API call — it is an agent that reads files, runs tools and
/// writes for as long as the task needs. Measured on the live pulse, a
/// thinking-loop cycle takes 3.8-4.4 minutes and grows with the size of the
/// memory it reasons over; at the old 300s ceiling roughly half of them were
/// killed mid-thought. Fifteen minutes leaves headroom for that growth while
/// still catching a genuinely wedged process. Override with
/// `PULSE_LLM_TIMEOUT_SECS` / `RECALL_LLM_TIMEOUT_SECS`.
const DEFAULT_SUBPROCESS_TIMEOUT_SECS: u64 = 900;

/// Timeout for a one-off capability probe.
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);

/// How much of the CLI's stderr the streaming path keeps for the log when a
/// turn fails. The pipe is drained in full so the child never blocks on it.
const STDERR_TAIL_BYTES: usize = 4096;

/// Environment variable recall-echo reads to locate the pulse root when a
/// hook or MCP invocation carries no explicit `--pulse-root`.
pub const RECALL_ECHO_HOME: &str = "RECALL_ECHO_HOME";

/// Environment variable naming the CLI binary when `[llm] cli_bin` is unset.
pub const CLI_BIN_ENV: &str = "PULSE_CLI_BIN";

/// Resolve the subprocess timeout, honouring an environment override.
pub(crate) fn subprocess_timeout() -> Duration {
    let secs = std::env::var("PULSE_LLM_TIMEOUT_SECS")
        .or_else(|_| std::env::var("RECALL_LLM_TIMEOUT_SECS"))
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(DEFAULT_SUBPROCESS_TIMEOUT_SECS);
    Duration::from_secs(secs)
}

/// One agent CLI, anchored to one pulse.
pub struct CliProvider {
    adapter: Box<dyn CliAdapter>,
    bin: String,
    model: String,
    /// `[llm] reasoning_effort`, handed to adapters whose CLI takes one.
    reasoning_effort: Option<String>,
    /// The pulse this provider speaks for. Every subprocess runs with this
    /// as its working directory and as `RECALL_ECHO_HOME`, so the CLI picks
    /// up the pulse's own instruction file, hooks and rules, and recall-echo
    /// resolves the pulse's memory — independent of the daemon's cwd and of
    /// the user's home. It is also consulted per invocation for the
    /// isolation marker: while isolated, the spawned CLI is restricted to
    /// read-only tools, because the in-process tool registry swap cannot
    /// reach a subprocess that brings its own tools. A non-owner turn gets
    /// no tools at all (see [`CliProvider::surface`]).
    pulse_root: PathBuf,
    /// Extra environment and an optional sandbox for every child. Empty for
    /// the live pulse; a probe sets both.
    overrides: SpawnOverrides,
    /// Where a model call made outside a conversation turn is counted as a
    /// hidden call. `None` (a probe) counts nothing.
    hidden_calls: Option<Arc<HiddenCalls>>,
}

/// What a probe changes about how a CLI child is spawned: environment that
/// redirects the CLI's own state into a scratch directory (applied after
/// [`child_env`], so it wins), and a Landlock sandbox. A sandbox that cannot
/// be built fails the spawn; it never degrades to an unsandboxed child.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpawnOverrides {
    pub env: Vec<(std::ffi::OsString, std::ffi::OsString)>,
    pub sandbox: Option<Sandbox>,
    /// Where the prompt files a child reads are staged. A sandboxed child
    /// can read only its own directories, so a probe stages them there;
    /// `None` is the system temp dir.
    pub stage_dir: Option<PathBuf>,
}

impl SpawnOverrides {
    /// The directory prompt files are staged in.
    fn stage_dir(&self) -> PathBuf {
        self.stage_dir.clone().unwrap_or_else(std::env::temp_dir)
    }
}

/// Everything one captured invocation produced: the reply, the raw output
/// (the receipt), and what the stream said about the run.
#[derive(Debug, Clone, PartialEq)]
pub struct CapturedRun {
    pub reply: String,
    /// The CLI's stdout, unmodified.
    pub raw: String,
    /// The model that actually served the turn, when the CLI said.
    pub served_model: Option<String>,
    /// Tool calls in stream order.
    pub tool_calls: Vec<ToolCall>,
    pub usage: Usage,
}

impl CliProvider {
    /// `bin` overrides the adapter's default binary; when `None`, the
    /// `PULSE_CLI_BIN` environment variable is consulted before the default.
    pub fn new(
        adapter: Box<dyn CliAdapter>,
        bin: Option<String>,
        model: String,
        pulse_root: PathBuf,
    ) -> Self {
        let bin = bin
            .or_else(|| std::env::var(CLI_BIN_ENV).ok())
            .unwrap_or_else(|| adapter.default_bin().to_string());
        Self {
            adapter,
            bin,
            model,
            reasoning_effort: None,
            pulse_root,
            overrides: SpawnOverrides::default(),
            hidden_calls: None,
        }
    }

    /// Spawn every child with these overrides (a probe's scratch env and
    /// sandbox).
    #[must_use]
    pub fn with_overrides(mut self, overrides: SpawnOverrides) -> Self {
        self.overrides = overrides;
        self
    }

    /// Reasoning-effort hint for adapters whose CLI takes one.
    #[must_use]
    pub fn with_reasoning_effort(mut self, effort: Option<String>) -> Self {
        self.reasoning_effort = effort;
        self
    }

    /// Count every model call made outside a conversation turn on `ledger`.
    #[must_use]
    pub fn with_hidden_calls(mut self, ledger: Arc<HiddenCalls>) -> Self {
        self.hidden_calls = Some(ledger);
        self
    }

    /// The ledger a model call built now counts its spawn on: none inside a
    /// conversation turn, whose own call it is. Read when the invocation is
    /// built, on the caller's task, as the tool surface is.
    fn background_ledger(&self) -> Option<&HiddenCalls> {
        self.hidden_calls
            .as_deref()
            .filter(|_| !crate::hidden_calls::inside_turn())
    }

    /// The tool surface this invocation gets: the turn's own
    /// ([`crate::tool_surface`]), narrowed while the pulse is isolated. Read
    /// when the invocation is built, on the turn's own task.
    fn surface(&self) -> ToolSurface {
        crate::tool_surface::effective(
            crate::tool_surface::current(),
            crate::server::isolation::is_active(&self.pulse_root),
        )
    }

    /// The adapter's config name.
    pub fn adapter_name(&self) -> &'static str {
        self.adapter.name()
    }

    #[cfg(test)]
    pub fn pulse_root(&self) -> &Path {
        &self.pulse_root
    }

    #[cfg(test)]
    pub fn bin(&self) -> &str {
        &self.bin
    }
}

/// Environment every CLI may see: locale, paths, proxies, terminal, and where
/// recall-echo finds its embedding model and whether it may download one.
/// Vendor credentials are not on this list — each adapter names the prefixes
/// its own CLI needs, and nothing else the daemon was started with leaks into
/// a child.
const BASE_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TERM",
    "TMPDIR",
    "TZ",
    "LANG",
    "LANGUAGE",
    "LC_ALL",
    "LC_CTYPE",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "XDG_RUNTIME_DIR",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "RUST_LOG",
    "RECALL_ECHO_MODELS_DIR",
    "HF_HOME",
    "HF_HUB_OFFLINE",
];

/// Does the daemon environment variable `key` pass to a child of `adapter`?
/// With no adapter — a CLI no adapter describes — only the base list does.
fn env_allowed(key: &str, adapter: Option<&dyn CliAdapter>) -> bool {
    let Some(adapter) = adapter else {
        return BASE_ENV.contains(&key) || key == RECALL_ECHO_HOME;
    };
    if adapter.env_remove().contains(&key) {
        return false;
    }
    BASE_ENV.contains(&key)
        || key == RECALL_ECHO_HOME
        || adapter
            .env_keep_prefixes()
            .iter()
            .any(|prefix| key.starts_with(prefix))
}

/// The complete environment a CLI child of this pulse runs with: the
/// allowlisted part of the daemon's environment, `RECALL_ECHO_HOME` pointing
/// at the pulse root, and whatever the adapter sets — in that order, so a
/// later entry wins. Every process pulse-null spawns for an agent CLI gets
/// exactly this, whether it answers a chat turn or extracts an archive.
pub fn child_env(
    pulse_root: &Path,
    adapter: Option<&dyn CliAdapter>,
) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    let mut env: Vec<(std::ffi::OsString, std::ffi::OsString)> = std::env::vars_os()
        .filter(|(key, _)| key.to_str().is_some_and(|k| env_allowed(k, adapter)))
        .filter(|(key, _)| key != RECALL_ECHO_HOME)
        .collect();
    env.push((RECALL_ECHO_HOME.into(), pulse_root.as_os_str().to_owned()));
    if let Some(adapter) = adapter {
        env.extend(
            adapter
                .env_set()
                .into_iter()
                .map(|(key, value)| (key.into(), value.into())),
        );
    }
    env
}

/// A command for `bin` anchored to `pulse_root`: cwd and `RECALL_ECHO_HOME`
/// point at the pulse root, and the child sees only [`child_env`] plus the
/// overrides' environment. With a sandbox in the overrides the ruleset is
/// built now and the child is spawned inside it ([`PulseCommand::spawn`]);
/// a sandbox that cannot be built is an error, never an unsandboxed child.
/// Free function so the spawn shape can be tested without spawning.
fn pulse_command(
    bin: &str,
    pulse_root: &Path,
    adapter: &dyn CliAdapter,
    overrides: &SpawnOverrides,
) -> Result<PulseCommand, CliError> {
    let mut cmd = tokio::process::Command::new(bin);
    cmd.current_dir(pulse_root)
        .env_clear()
        .envs(child_env(pulse_root, Some(adapter)))
        .envs(overrides.env.iter().map(|(k, v)| (k, v)));
    let sandbox = overrides
        .sandbox
        .as_ref()
        .map(Sandbox::prepare)
        .transpose()?;
    Ok(PulseCommand { cmd, sandbox })
}

/// A CLI command and the sandbox its child must start in, if any.
struct PulseCommand {
    cmd: tokio::process::Command,
    sandbox: Option<sandbox::PreparedSandbox>,
}

impl PulseCommand {
    /// Spawn the child, inside the sandbox when there is one.
    async fn spawn(self) -> std::io::Result<tokio::process::Child> {
        match self.sandbox {
            Some(sandbox) => sandbox.spawn(self.cmd).await,
            None => {
                let mut cmd = self.cmd;
                crate::process_state::during_fork(|| cmd.spawn())
            }
        }
    }

    /// Spawn the child of a model call. A `background` call is counted on
    /// that ledger once its child exists.
    async fn spawn_model_call(
        self,
        background: Option<&HiddenCalls>,
    ) -> std::io::Result<tokio::process::Child> {
        let child = self.spawn().await?;
        if let Some(ledger) = background {
            ledger.record(HiddenKind::BackgroundCli, 1);
        }
        Ok(child)
    }
}

/// A private on-disk file for a single invocation.
///
/// Prompts are staged in files rather than passed on argv: Linux caps a
/// single argv argument at `MAX_ARG_STRLEN` (128KB), and an oversized system
/// prompt made every spawn fail with E2BIG. The file is created with mode
/// 0600 and unlinked when this guard drops, which covers the success, error,
/// timeout and cancellation paths alike — every exit from the invocation
/// future drops its locals.
struct StagedFile {
    path: PathBuf,
}

impl StagedFile {
    /// Write `contents` to a uniquely named private file in `dir`.
    fn create(label: &str, contents: &str, dir: &Path) -> Result<Self, CliError> {
        let path = dir.join(format!("pulse-null-{label}-{}.md", uuid::Uuid::new_v4()));

        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }

        let staged = Self { path };
        let mut file = options
            .open(&staged.path)
            .map_err(|source| staged.error(source))?;
        {
            use std::io::Write;
            file.write_all(contents.as_bytes())
                .map_err(|source| staged.error(source))?;
        }
        Ok(staged)
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn error(&self, source: std::io::Error) -> CliError {
        CliError::StagedFile {
            path: self.path.display().to_string(),
            source,
        }
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        match std::fs::remove_file(&self.path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => warn!(
                "failed to remove staged file '{}': {}",
                self.path.display(),
                e
            ),
        }
    }
}

/// Everything staged for one invocation. Dropping it unlinks the files.
struct Staged {
    system_prompt_file: Option<StagedFile>,
    prompt_file: Option<StagedFile>,
    /// The text to feed on stdin when the adapter reads it there — possibly
    /// with the system prompt prepended.
    stdin_text: Option<String>,
}

/// Stage the prompts the way the adapter wants them delivered.
fn stage(
    adapter: &dyn CliAdapter,
    system_prompt: &str,
    prompt: &str,
    dir: &Path,
) -> Result<Staged, CliError> {
    let (system_prompt_file, effective_prompt) = match adapter.system_prompt_delivery() {
        SystemPromptDelivery::File => (
            Some(StagedFile::create("system-prompt", system_prompt, dir)?),
            prompt.to_string(),
        ),
        SystemPromptDelivery::Prepend => (None, format!("{system_prompt}\n\n{prompt}")),
    };
    let (prompt_file, stdin_text) = match adapter.prompt_delivery() {
        PromptDelivery::Stdin => (None, Some(effective_prompt)),
        PromptDelivery::File => (
            Some(StagedFile::create("prompt", &effective_prompt, dir)?),
            None,
        ),
    };
    Ok(Staged {
        system_prompt_file,
        prompt_file,
        stdin_text,
    })
}

/// Probe results, keyed by adapter name and resolved binary path.
fn probe_cache() -> &'static Mutex<HashMap<(String, String), bool>> {
    static CACHE: OnceLock<Mutex<HashMap<(String, String), bool>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Run the adapter's capability probe at most once per binary path. A CLI
/// that lacks the capability is a hard, named error — falling back silently
/// to a weaker transport is the failure mode this exists to prevent.
async fn ensure_capability(
    adapter: &dyn CliAdapter,
    bin: &str,
    pulse_root: &Path,
    overrides: &SpawnOverrides,
) -> Result<(), CliError> {
    let absent = overrides
        .stage_dir()
        .join(format!("pulse-null-probe-{}.md", uuid::Uuid::new_v4()));
    let Some(probe) = adapter.probe(&absent) else {
        return Ok(());
    };
    let key = (adapter.name().to_string(), bin.to_string());
    let cached = probe_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .copied();
    let supported = match cached {
        Some(supported) => supported,
        None => {
            let supported = run_probe(adapter, bin, pulse_root, overrides, &probe).await?;
            probe_cache()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(key, supported);
            supported
        }
    };
    if supported {
        Ok(())
    } else {
        Err(CliError::UnsupportedCapability {
            adapter: adapter.name(),
            bin: bin.to_string(),
            capability: probe.capability,
        })
    }
}

/// Run `probe` with the same cwd and environment as a real invocation: a
/// CLI that checks its working directory during argument parsing must
/// answer the probe the way it will answer the call.
async fn run_probe(
    adapter: &dyn CliAdapter,
    bin: &str,
    pulse_root: &Path,
    overrides: &SpawnOverrides,
    probe: &adapter::Probe,
) -> Result<bool, CliError> {
    let mut command = pulse_command(bin, pulse_root, adapter, overrides)?;
    command
        .cmd
        .args(&probe.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command.cmd.kill_on_drop(true);
    let sandboxed = command.sandbox.is_some();
    let child = command.spawn().await.map_err(|source| CliError::Probe {
        adapter: adapter.name(),
        bin: bin.to_string(),
        source,
    })?;
    let _group = sandboxed.then(|| sandbox::GroupGuard::of(&child));
    let waited = async {
        if sandboxed {
            sandbox::wait_bounded(child, SANDBOXED_STDERR_MAX, SANDBOXED_STDERR_MAX).await
        } else {
            child.wait_with_output().await
        }
    };
    let outcome = tokio::time::timeout(PROBE_TIMEOUT, waited).await;
    probe_verdict(outcome, adapter, bin, probe)
}

/// Whether the probe says the CLI has the capability: its output lacks the
/// unsupported marker. A failed wait is a probe error; a probe that timed
/// out had its flag accepted by the argument parser (an unknown option
/// exits at once), so it counts as support.
fn probe_verdict(
    outcome: Result<std::io::Result<std::process::Output>, tokio::time::error::Elapsed>,
    adapter: &dyn CliAdapter,
    bin: &str,
    probe: &adapter::Probe,
) -> Result<bool, CliError> {
    match outcome {
        Ok(Ok(output)) => {
            let mut combined = String::from_utf8_lossy(&output.stderr).into_owned();
            combined.push_str(&String::from_utf8_lossy(&output.stdout));
            Ok(!combined.contains(probe.unsupported_marker))
        }
        Ok(Err(source)) => Err(CliError::Probe {
            adapter: adapter.name(),
            bin: bin.to_string(),
            source,
        }),
        Err(_) => {
            warn!(
                "probe of '{}' ({}) for {} timed out after {}s; assuming supported",
                bin,
                adapter.name(),
                probe.capability,
                PROBE_TIMEOUT.as_secs()
            );
            Ok(true)
        }
    }
}

/// The reply an NDJSON body amounts to, once every line has been classified.
/// Shared by the buffered and streaming paths so both agree on precedence.
fn settle(
    adapter: &dyn CliAdapter,
    assembled: String,
    terminal: Option<(String, bool, Option<Usage>)>,
    usage_seen: Option<Usage>,
) -> Result<Reply, String> {
    let name = adapter.name();
    match terminal {
        // Some CLIs report failures in the terminal record rather than by
        // exiting non-zero; quota exhaustion and policy refusals both arrive
        // this way. Returned whole: the caller classifies, then bounds it.
        Some((text, true, _)) => Err(text),
        Some((text, false, usage)) => {
            let has_terminal = !text.trim().is_empty();
            let has_deltas = !assembled.trim().is_empty();
            let text = match (has_terminal, has_deltas) {
                (true, true) if adapter.prefers_terminal_text() => text,
                (true, true) => assembled,
                (true, false) => text,
                (false, true) => assembled,
                (false, false) => return Err(format!("{name} returned an empty result")),
            };
            Ok(Reply {
                text: text.trim().to_string(),
                usage: usage.or(usage_seen).unwrap_or_default(),
            })
        }
        None if !assembled.trim().is_empty() => Ok(Reply {
            text: assembled.trim().to_string(),
            usage: usage_seen.unwrap_or_default(),
        }),
        None => Err(format!("{name} stream ended without a result")),
    }
}

/// Close one assistant message.
///
/// A `tool: false` message whose text was not already yielded as deltas
/// gets that text first, so a stream with no token deltas is still
/// speakable. The same text already present in `deltas_since` is not
/// yielded again.
fn close_assistant_message(
    open: Option<(Option<String>, bool, String, String)>,
) -> Vec<StreamEvent> {
    let Some((_id, tool_use, text, deltas)) = open else {
        return Vec::new();
    };
    let mut events = Vec::new();
    if !tool_use {
        if let Some(say) = speech_not_yet_delta(&deltas, &text) {
            events.push(StreamEvent::TextDelta(say.to_string()));
        }
    }
    events.push(StreamEvent::SegmentEnd { tool_use });
    events
}

/// The part of `text` a speaker has not already heard as deltas.
fn speech_not_yet_delta<'a>(deltas_since: &str, text: &'a str) -> Option<&'a str> {
    if text.is_empty() || deltas_since == text {
        return None;
    }
    if deltas_since.is_empty() {
        return Some(text);
    }
    match text.strip_prefix(deltas_since) {
        Some(rest) if !rest.is_empty() => Some(rest),
        _ if deltas_since.contains(text) => None,
        _ => Some(text),
    }
}

/// Reduce a buffered NDJSON body to the reply.
fn reply_from_ndjson(adapter: &dyn CliAdapter, stdout: &str) -> Result<Reply, String> {
    let mut assembled = String::new();
    let mut terminal = None;
    let mut usage_seen = None;
    for line in stdout.lines() {
        match adapter.parse_stream_line(line) {
            StreamLine::Delta(text) => assembled.push_str(&text),
            StreamLine::Result {
                text,
                is_error,
                usage,
            } => terminal = Some((text, is_error, usage)),
            StreamLine::Usage(usage) => usage_seen = Some(usage),
            // A boundary carries no reply text. Folding the message body
            // in here would duplicate narration the terminal record already
            // excluded.
            StreamLine::MessageEnd { .. } | StreamLine::Other => {}
        }
    }
    settle(adapter, assembled, terminal, usage_seen)
}

fn response(reply: Reply, model: &str) -> LlmResponse {
    LlmResponse {
        content: vec![ContentBlock::Text { text: reply.text }],
        stop_reason: StopReason::EndTurn,
        model: model.to_string(),
        input_tokens: reply.usage.input_tokens,
        output_tokens: reply.usage.output_tokens,
    }
}

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// The reply in a streamed invocation's stdout, as the adapter's streaming
/// output mode carries it.
fn streamed_reply(adapter: &dyn CliAdapter, raw: &str) -> Result<Reply, String> {
    match adapter.output_mode(true) {
        OutputMode::SingleJson => adapter.parse_single(raw),
        OutputMode::Ndjson => reply_from_ndjson(adapter, raw),
    }
}

/// What the stream showed besides the reply: the model that served the
/// turn, and the tool calls in order, each with its result once it came.
fn observe_stream(adapter: &dyn CliAdapter, raw: &str) -> (Option<String>, Vec<ToolCall>) {
    let mut served_model = None;
    let mut tool_calls = Vec::new();
    for observed in raw.lines().flat_map(|line| adapter.observe_line(line)) {
        match observed {
            Observed::ServedModel(model) => served_model = Some(model),
            Observed::ToolCall(call) => tool_calls.push(call),
            Observed::ToolResult { tool_use_id, text } => {
                attach_result(&mut tool_calls, &tool_use_id, text);
            }
        }
    }
    (served_model, tool_calls)
}

/// Give the latest call with id `tool_use_id` its result (a result for no
/// call seen is dropped).
fn attach_result(tool_calls: &mut [ToolCall], tool_use_id: &str, text: String) {
    if let Some(call) = tool_calls
        .iter_mut()
        .rev()
        .find(|c| c.id.as_deref() == Some(tool_use_id))
    {
        call.result = Some(text);
    }
}

impl LmProvider for CliProvider {
    fn invoke(
        &self,
        system_prompt: &str,
        messages: &[Message],
        _max_tokens: u32,
        _tools: Option<&[serde_json::Value]>,
    ) -> LlmResult<'_> {
        let call = CliCall {
            adapter: self.adapter.as_ref(),
            model: self.model.clone(),
            bin: self.bin.clone(),
            pulse_root: self.pulse_root.clone(),
            reasoning_effort: self.reasoning_effort.clone(),
            surface: self.surface(),
            overrides: &self.overrides,
            background: self.background_ledger(),
            system_prompt: system_prompt.to_string(),
            messages: messages.to_vec(),
        };
        Box::pin(call.run())
    }

    fn name(&self) -> &str {
        "cli"
    }

    fn supports_tools(&self) -> bool {
        false
    }
}

/// One buffered (non-streaming) invocation of the agent CLI, with
/// everything it needs owned: the surface is read when the call is built,
/// on the turn's own task.
struct CliCall<'a> {
    adapter: &'a dyn CliAdapter,
    model: String,
    bin: String,
    pulse_root: PathBuf,
    reasoning_effort: Option<String>,
    surface: ToolSurface,
    /// Where prompts are staged and how the child is spawned (a probe's
    /// scratch environment and sandbox; empty for the live pulse).
    overrides: &'a SpawnOverrides,
    /// Where the spawn is counted when the call is not a turn's own.
    background: Option<&'a HiddenCalls>,
    system_prompt: String,
    messages: Vec<Message>,
}

impl CliCall<'_> {
    async fn run(self) -> Result<LlmResponse, BoxError> {
        let prompt = serialize_messages(&self.messages);
        ensure_capability(self.adapter, &self.bin, &self.pulse_root, self.overrides).await?;
        // Dropped on every exit from this future — success, error, timeout
        // and cancellation — which unlinks the staged prompts.
        let staged = stage(
            self.adapter,
            &self.system_prompt,
            &prompt,
            &self.overrides.stage_dir(),
        )?;
        let output = self.execute(&staged).await?;
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(exit_failure(
                self.adapter,
                &self.model,
                output.status,
                &stdout,
                &stderr,
            ));
        }
        // An exit-0 reply flagged as an error may be a policy refusal or a
        // spent quota; type it like the exit-non-zero path does.
        let reply = self
            .parse_reply(&stdout)
            .map_err(|e| typed_failure(self.adapter, &self.model, e))?;
        Ok(response(reply, &self.model))
    }

    /// Spawn the CLI (inside the overrides' sandbox, if any), hand it the
    /// prompt on stdin when the adapter takes it there, and collect its
    /// output ([`run_to_completion`]).
    async fn execute(&self, staged: &Staged) -> Result<std::process::Output, BoxError> {
        let args = self.adapter.invoke_args(&Invocation {
            model: &self.model,
            system_prompt_file: staged.system_prompt_file.as_ref().map(StagedFile::path),
            prompt_file: staged.prompt_file.as_ref().map(StagedFile::path),
            surface: self.surface,
            streaming: false,
            pulse_root: &self.pulse_root,
            reasoning_effort: self.reasoning_effort.as_deref(),
        });
        let cmd = pulse_command(&self.bin, &self.pulse_root, self.adapter, self.overrides)?;
        run_to_completion(
            cmd,
            self.adapter.name(),
            &self.bin,
            &args,
            staged,
            self.background,
        )
        .await
    }

    /// The reply, in the adapter's buffered output mode.
    fn parse_reply(&self, stdout: &str) -> Result<Reply, String> {
        match self.adapter.output_mode(false) {
            OutputMode::SingleJson => self.adapter.parse_single(stdout),
            OutputMode::Ndjson => reply_from_ndjson(self.adapter, stdout),
        }
    }
}

impl StreamingProvider for CliProvider {
    fn supports_streaming(&self) -> bool {
        true
    }

    fn invoke_streaming(
        &self,
        system_prompt: &str,
        messages: &[Message],
        _max_tokens: u32,
        _tools: Option<&[serde_json::Value]>,
    ) -> StreamResult<'_> {
        let system_prompt = system_prompt.to_string();
        let messages = messages.to_vec();
        let model = self.model.clone();
        let bin = self.bin.clone();
        let pulse_root = self.pulse_root.clone();
        let reasoning_effort = self.reasoning_effort.clone();
        let surface = self.surface();
        let background = self.background_ledger();
        let adapter: &dyn CliAdapter = self.adapter.as_ref();
        let overrides = &self.overrides;

        Box::pin(async_stream::stream! {
            let prompt = serialize_messages(&messages);
            let name = adapter.name();

            if let Err(e) = ensure_capability(adapter, &bin, &pulse_root, overrides).await {
                yield StreamEvent::Error(format!("{e}"));
                return;
            }
            // Dropped when this stream is dropped — success, error, or the
            // consumer walking away mid-reply — which unlinks the prompts.
            let staged = match stage(adapter, &system_prompt, &prompt, &overrides.stage_dir()) {
                Ok(staged) => staged,
                Err(e) => {
                    yield StreamEvent::Error(format!("{e}"));
                    return;
                }
            };

            let args = adapter.invoke_args(&Invocation {
                model: &model,
                system_prompt_file: staged.system_prompt_file.as_ref().map(StagedFile::path),
                prompt_file: staged.prompt_file.as_ref().map(StagedFile::path),
                surface,
                streaming: true,
                pulse_root: &pulse_root,
                reasoning_effort: reasoning_effort.as_deref(),
            });

            let mut command = match pulse_command(&bin, &pulse_root, adapter, overrides) {
                Ok(command) => command,
                Err(e) => {
                    yield StreamEvent::Error(format!("{e}"));
                    return;
                }
            };
            command.cmd.args(&args)
                .stdin(if staged.stdin_text.is_some() { Stdio::piped() } else { Stdio::null() })
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            // The caller hanging up must not leave a model running.
            command.cmd.kill_on_drop(true);

            let mut child = match command.spawn_model_call(background).await {
                Ok(child) => child,
                Err(e) => {
                    yield StreamEvent::Error(format!("failed to spawn {name} ({bin}): {e}"));
                    return;
                }
            };

            let stderr_tail = child.stderr.take().map(|err| tokio::spawn(drain_stderr(err)));

            // The idle bound: no single wait on the child — the prompt write,
            // each output line, the exit — may exceed it. A model that is
            // still talking is never cut off; one that has gone silent does
            // not hold the turn (and the session lock behind it) forever.
            let idle = subprocess_timeout();
            let timed_out = || StreamEvent::Error(format!("{name} timed out after {}s", idle.as_secs()));

            if let (Some(text), Some(mut stdin)) = (&staged.stdin_text, child.stdin.take()) {
                use tokio::io::AsyncWriteExt;
                match tokio::time::timeout(idle, stdin.write_all(text.as_bytes())).await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        yield StreamEvent::Error(format!("failed to write to {name} stdin: {e}"));
                        return;
                    }
                    Err(_) => {
                        let _ = child.start_kill();
                        yield timed_out();
                        return;
                    }
                }
            }

            let Some(stdout) = child.stdout.take() else {
                yield StreamEvent::Error(format!("{name} stdout was not captured"));
                return;
            };

            match adapter.output_mode(true) {
                OutputMode::Ndjson => {
                    use tokio::io::{AsyncBufReadExt, BufReader};
                    let mut lines = BufReader::new(stdout).lines();
                    let mut assembled = String::new();
                    let mut terminal: Option<(String, bool, Option<Usage>)> = None;
                    let mut usage_seen = None;
                    // Assistant records that share a message id are one
                    // message. The boundary waits until the id changes or
                    // the terminal result arrives, so an early text block
                    // cannot close the message before its tool call.
                    // (id, tool_use, text, deltas that arrived before this
                    // record). Deltas after the record stay in `unassigned`
                    // until the next record or the result claims them.
                    let mut open_message: Option<(Option<String>, bool, String, String)> = None;
                    let mut unassigned = String::new();

                    let mut failure: Option<StreamEvent> = None;
                    loop {
                        match tokio::time::timeout(idle, lines.next_line()).await {
                            Err(_) => {
                                let _ = child.start_kill();
                                failure = Some(timed_out());
                                break;
                            }
                            Ok(Ok(Some(line))) => match adapter.parse_stream_line(&line) {
                                StreamLine::Delta(text) => {
                                    assembled.push_str(&text);
                                    unassigned.push_str(&text);
                                    yield StreamEvent::TextDelta(text);
                                }
                                StreamLine::Result { text, is_error, usage } => {
                                    if let Some((_, _, _, deltas)) = open_message.as_mut() {
                                        deltas.push_str(&unassigned);
                                        unassigned.clear();
                                    }
                                    for event in close_assistant_message(open_message.take()) {
                                        if let StreamEvent::TextDelta(ref extra) = event {
                                            assembled.push_str(extra);
                                        }
                                        yield event;
                                    }
                                    terminal = Some((text, is_error, usage));
                                }
                                StreamLine::Usage(usage) => usage_seen = Some(usage),
                                StreamLine::MessageEnd { id, tool_use, text } => {
                                    let same = open_message.as_ref().is_some_and(|(open_id, _, _, _)| {
                                        match (open_id, &id) {
                                            (Some(open_id), Some(id)) => open_id == id,
                                            _ => false,
                                        }
                                    });
                                    if same {
                                        if let Some((_, open_tool, open_text, deltas)) =
                                            open_message.as_mut()
                                        {
                                            *open_tool |= tool_use;
                                            open_text.push_str(&text);
                                            deltas.push_str(&unassigned);
                                            unassigned.clear();
                                        }
                                    } else {
                                        for event in close_assistant_message(open_message.take()) {
                                            if let StreamEvent::TextDelta(ref extra) = event {
                                                assembled.push_str(extra);
                                            }
                                            yield event;
                                        }
                                        open_message = Some((id, tool_use, text, std::mem::take(&mut unassigned)));
                                    }
                                }
                                StreamLine::Other => {}
                            },
                            Ok(Ok(None)) => break,
                            Ok(Err(e)) => {
                                failure = Some(StreamEvent::Error(format!("reading {name} output: {e}")));
                                break;
                            }
                        }
                    }

                    let _ = tokio::time::timeout(idle, child.wait()).await;

                    // A message still open at end of stream (no terminal
                    // record) closes before the reply is settled, so its
                    // text counts as a delta.
                    if failure.is_none() {
                        if let Some((_, _, _, deltas)) = open_message.as_mut() {
                            deltas.push_str(&unassigned);
                        }
                        for event in close_assistant_message(open_message.take()) {
                            if let StreamEvent::TextDelta(ref extra) = event {
                                assembled.push_str(extra);
                            }
                            yield event;
                        }
                    }

                    // A terminal record flagged as an error: a policy refusal
                    // is a typed event (the chat handler falls back on it);
                    // anything else is a plain error.
                    let flagged = matches!(terminal, Some((_, true, _)));
                    let outcome = match failure {
                        Some(event) => Err(event),
                        None => match settle(adapter, assembled, terminal, usage_seen) {
                            Ok(reply) => Ok(reply),
                            Err(text) if flagged => Err(classify_stream_failure(adapter, &model, text)),
                            Err(text) => Err(StreamEvent::Error(truncate(&text, ERROR_TEXT_MAX).to_string())),
                        },
                    };
                    if outcome.is_err() {
                        log_stderr_tail(name, stderr_tail).await;
                    }
                    match outcome {
                        Ok(reply) => yield StreamEvent::Done(response(reply, &model)),
                        Err(event) => yield event,
                    }
                }
                OutputMode::SingleJson => {
                    // No token-level stream from this CLI: run to completion and
                    // deliver the reply in one piece.
                    use tokio::io::AsyncReadExt;
                    let mut stdout = stdout;
                    let mut body = String::new();
                    if let Err(e) = stdout.read_to_string(&mut body).await {
                        yield StreamEvent::Error(format!("reading {name} output: {e}"));
                        return;
                    }
                    let _ = tokio::time::timeout(idle, child.wait()).await;
                    match adapter.parse_single(&body) {
                        Ok(reply) => yield StreamEvent::Done(response(reply, &model)),
                        Err(e) => {
                            log_stderr_tail(name, stderr_tail).await;
                            yield match adapter.classify_terminal(&e) {
                                ExitClass::Refusal(detail) => StreamEvent::Refused {
                                    model: model.clone(),
                                    detail: truncate(&detail, ERROR_TEXT_MAX).to_string(),
                                },
                                ExitClass::QuotaExhausted => StreamEvent::QuotaExhausted {
                                    model: model.clone(),
                                    detail: truncate(&e, ERROR_TEXT_MAX).to_string(),
                                },
                                _ => StreamEvent::Error(truncate(&e, ERROR_TEXT_MAX).to_string()),
                            };
                        }
                    }
                }
            }
        })
    }
}

/// Spawn `cmd` with `args`, feed it the staged stdin text, and wait for it
/// to exit within [`subprocess_timeout`]. The child is killed if this future
/// is dropped (the timeout firing, or the caller walking away). A
/// `background` call is counted on that ledger once the child exists.
async fn run_to_completion(
    mut command: PulseCommand,
    name: &str,
    bin: &str,
    args: &[std::ffi::OsString],
    staged: &Staged,
    background: Option<&HiddenCalls>,
) -> Result<std::process::Output, BoxError> {
    command
        .cmd
        .args(args)
        .stdin(if staged.stdin_text.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command.cmd.kill_on_drop(true);

    let sandboxed = command.sandbox.is_some();
    let mut child = command.spawn_model_call(background).await.map_err(|e| {
        Box::new(std::io::Error::new(
            e.kind(),
            format!("failed to spawn {name} ({bin}): {e}"),
        )) as BoxError
    })?;
    // A sandboxed (probe) child leads its own group: whatever it leaves
    // running is killed on every way out of here, timeout included.
    let _group = sandboxed.then(|| sandbox::GroupGuard::of(&child));

    if let (Some(text), Some(mut stdin)) = (&staged.stdin_text, child.stdin.take()) {
        use tokio::io::AsyncWriteExt;
        stdin.write_all(text.as_bytes()).await.map_err(|e| {
            Box::new(std::io::Error::new(
                e.kind(),
                format!("failed to write to {name} stdin: {e}"),
            )) as BoxError
        })?;
        // Dropping stdin closes it and signals EOF.
    }

    let waited = async {
        if sandboxed {
            sandbox::wait_bounded(child, SANDBOXED_STDOUT_MAX, SANDBOXED_STDERR_MAX).await
        } else {
            child.wait_with_output().await
        }
    };
    tokio::time::timeout(subprocess_timeout(), waited)
        .await
        .map_err(|_| -> BoxError {
            format!("{name} timed out after {}s", subprocess_timeout().as_secs()).into()
        })?
        .map_err(|e| {
            Box::new(std::io::Error::new(
                e.kind(),
                format!("failed to wait for {name}: {e}"),
            )) as BoxError
        })
}

/// The most a sandboxed (probe) child may write to stdout: its whole
/// transcript, kept as a receipt. Past it the child is stopped.
const SANDBOXED_STDOUT_MAX: usize = 32 * 1024 * 1024;

/// The most a sandboxed child may write to stderr.
const SANDBOXED_STDERR_MAX: usize = 1024 * 1024;

impl CliProvider {
    /// `<bin> --version`, spawned exactly as a turn is (same cwd, env and
    /// sandbox): the CLI's own version line, for lineage and as a check that
    /// the CLI starts at all where a probe runs it. No model is called.
    pub async fn cli_version(&self) -> Result<String, BoxError> {
        let adapter = self.adapter.as_ref();
        let mut command = pulse_command(&self.bin, &self.pulse_root, adapter, &self.overrides)?;
        command
            .cmd
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let sandboxed = command.sandbox.is_some();
        let child = command.spawn().await?;
        let _group = sandboxed.then(|| sandbox::GroupGuard::of(&child));
        let output = tokio::time::timeout(
            VERSION_TIMEOUT,
            sandbox::wait_bounded(child, SANDBOXED_STDERR_MAX, SANDBOXED_STDERR_MAX),
        )
        .await
        .map_err(|_| -> BoxError { format!("{} --version timed out", adapter.name()).into() })??;
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).trim().to_string();
        if !output.status.success() {
            let stderr = text(&output.stderr);
            return Err(format!(
                "{} --version exited {}: {}",
                adapter.name(),
                output.status,
                truncate(&stderr, ERROR_TEXT_MAX)
            )
            .into());
        }
        let stdout = text(&output.stdout);
        let line = stdout.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
        Ok(truncate(line.trim(), VERSION_MAX_BYTES).to_string())
    }
}

/// How long `--version` may take.
const VERSION_TIMEOUT: Duration = Duration::from_secs(60);

/// Longest version line kept.
const VERSION_MAX_BYTES: usize = 120;

impl CliProvider {
    /// Run one turn and keep everything it produced: the reply, the raw
    /// output, the served model and the tool calls. It runs the adapter's
    /// streaming argv (the format that carries tool events) to completion,
    /// so the whole transcript is kept. Failures are typed as
    /// [`invoke`](LmProvider::invoke) types them: a spent quota is a
    /// [`QuotaError`], a refusal a [`RefusalError`]. Its tools are the
    /// surface of the scope it is called in, as for every invocation: a
    /// probe asks for the owner's ([`crate::tool_surface::owner_work`]).
    pub async fn invoke_captured(
        &self,
        system_prompt: &str,
        messages: &[Message],
    ) -> Result<CapturedRun, BoxError> {
        let adapter = self.adapter.as_ref();
        let name = adapter.name();
        let prompt = serialize_messages(messages);

        ensure_capability(adapter, &self.bin, &self.pulse_root, &self.overrides).await?;
        let staged = stage(adapter, system_prompt, &prompt, &self.overrides.stage_dir())?;
        let args = adapter.invoke_args(&Invocation {
            model: &self.model,
            system_prompt_file: staged.system_prompt_file.as_ref().map(StagedFile::path),
            prompt_file: staged.prompt_file.as_ref().map(StagedFile::path),
            surface: self.surface(),
            streaming: true,
            pulse_root: &self.pulse_root,
            reasoning_effort: self.reasoning_effort.as_deref(),
        });
        let cmd = pulse_command(&self.bin, &self.pulse_root, adapter, &self.overrides)?;
        let background = self.background_ledger();
        let output = run_to_completion(cmd, name, &self.bin, &args, &staged, background).await?;

        let raw = String::from_utf8_lossy(&output.stdout).into_owned();
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(exit_failure(
                adapter,
                &self.model,
                output.status,
                &raw,
                &stderr,
            ));
        }
        let reply =
            streamed_reply(adapter, &raw).map_err(|e| typed_failure(adapter, &self.model, e))?;
        let (served_model, tool_calls) = observe_stream(adapter, &raw);
        Ok(CapturedRun {
            reply: reply.text,
            raw,
            served_model,
            tool_calls,
            usage: reply.usage,
        })
    }
}

/// The error a non-zero exit amounts to. A policy refusal is a distinct,
/// recoverable signal: the chat handler falls back to another model on it.
/// A spent quota is typed too, so callers never re-derive it from text.
/// Everything else (network, timeout, empty) stays generic.
fn exit_failure(
    adapter: &dyn CliAdapter,
    model: &str,
    status: std::process::ExitStatus,
    stdout: &str,
    stderr: &str,
) -> BoxError {
    let name = adapter.name();
    let class = adapter.classify_exit(stdout, stderr);
    match &class {
        ExitClass::Refusal(detail) => {
            return Box::new(RefusalError {
                model: model.to_string(),
                detail: truncate(detail, ERROR_TEXT_MAX).to_string(),
            });
        }
        ExitClass::FlaggedButUnmatched => {
            warn!(
                model = %model,
                adapter = name,
                "CLI exited non-zero with a structured error that did not match \
                 the refusal signature — detection may have drifted"
            );
        }
        ExitClass::QuotaExhausted => {
            warn!(
                model = %model,
                adapter = name,
                "CLI exited non-zero: the provider's usage quota is exhausted"
            );
        }
        ExitClass::Plain => {}
    }

    // The detail is only what the CLI itself said about the failure — never
    // raw stdout, which for a streaming CLI is the model's own transcript
    // (R2-02).
    let full = failure_text(adapter, &class, stdout, stderr);
    let detail = truncate(&full, ERROR_TEXT_MAX).to_string();

    if class == ExitClass::QuotaExhausted {
        return Box::new(QuotaError {
            model: model.to_string(),
            detail,
        });
    }

    let msg = if detail.is_empty() {
        format!("{name} exited {status}")
    } else {
        format!("{name} exited {status}: {detail}")
    };
    msg.into()
}

/// The text a non-zero exit's error carries: what the CLI said about the
/// failure, never raw stdout. For a spent quota it is the text that was
/// classified as one (stderr if that is where the quota was named, else the
/// error record); otherwise stderr, then the error record, then a single
/// JSON document's `error` field. Empty when the CLI said nothing.
fn failure_text(adapter: &dyn CliAdapter, class: &ExitClass, stdout: &str, stderr: &str) -> String {
    let stderr = stderr.trim();
    let record = || {
        adapter
            .error_record_message(stdout)
            .filter(|s| !s.trim().is_empty())
    };
    if *class == ExitClass::QuotaExhausted && !adapter.is_quota_text(&stderr.to_lowercase()) {
        return record().unwrap_or_default();
    }
    if !stderr.is_empty() {
        return stderr.to_string();
    }
    record()
        .or_else(|| {
            serde_json::from_str::<serde_json::Value>(stdout.trim())
                .ok()
                .and_then(|doc| doc["error"].as_str().map(str::to_string))
        })
        .unwrap_or_default()
}

/// The error a buffered reply's failure text amounts to: a typed
/// [`RefusalError`] or [`QuotaError`] when the adapter recognises one, a
/// plain (bounded) error otherwise.
fn typed_failure(adapter: &dyn CliAdapter, model: &str, text: String) -> BoxError {
    match adapter.classify_terminal(&text) {
        ExitClass::Refusal(detail) => Box::new(RefusalError {
            model: model.to_string(),
            detail: truncate(&detail, ERROR_TEXT_MAX).to_string(),
        }),
        ExitClass::QuotaExhausted => Box::new(QuotaError {
            model: model.to_string(),
            detail: truncate(&text, ERROR_TEXT_MAX).to_string(),
        }),
        _ => truncate(&text, ERROR_TEXT_MAX).to_string().into(),
    }
}

/// Map a streamed terminal record flagged as an error to the event the chat
/// handler expects: a typed [`StreamEvent::Refused`] for a policy refusal
/// (so the refusal fallback fires for streamed turns too), a typed
/// [`StreamEvent::QuotaExhausted`] for a spent quota, a plain
/// [`StreamEvent::Error`] for everything else (timeout, empty). The adapter
/// owns the signatures, so buffered and streamed turns agree.
fn classify_stream_failure(adapter: &dyn CliAdapter, model: &str, text: String) -> StreamEvent {
    // Classify the whole text, then bound what is passed on.
    let class = adapter.classify_terminal(&text);
    let text = truncate(&text, ERROR_TEXT_MAX).to_string();
    match class {
        ExitClass::Refusal(detail) => StreamEvent::Refused {
            model: model.to_string(),
            detail: truncate(&detail, ERROR_TEXT_MAX).to_string(),
        },
        ExitClass::FlaggedButUnmatched => {
            warn!(
                model = %model,
                adapter = adapter.name(),
                "stream ended with an error-flagged result that did not match the \
                 refusal signature — detection may have drifted"
            );
            StreamEvent::Error(text)
        }
        ExitClass::QuotaExhausted => {
            warn!(
                model = %model,
                adapter = adapter.name(),
                "stream ended with an error: the provider's usage quota is exhausted"
            );
            StreamEvent::QuotaExhausted {
                model: model.to_string(),
                detail: text,
            }
        }
        ExitClass::Plain => StreamEvent::Error(text),
    }
}

/// Read a child's stderr to the end, keeping only the last
/// [`STDERR_TAIL_BYTES`]. Reading everything is the point: a pipe nobody
/// drains blocks the child once it fills.
async fn drain_stderr(mut err: tokio::process::ChildStderr) -> String {
    use tokio::io::AsyncReadExt;
    let mut tail: Vec<u8> = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match err.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                tail.extend_from_slice(&buf[..n]);
                if tail.len() > STDERR_TAIL_BYTES {
                    let cut = tail.len() - STDERR_TAIL_BYTES;
                    tail.drain(..cut);
                }
            }
        }
    }
    String::from_utf8_lossy(&tail).into_owned()
}

/// Diagnostics for the log, only when the turn did not succeed.
async fn log_stderr_tail(name: &str, tail: Option<tokio::task::JoinHandle<String>>) {
    if let Some(handle) = tail {
        if let Ok(Ok(tail)) = tokio::time::timeout(Duration::from_secs(2), handle).await {
            if !tail.trim().is_empty() {
                warn!("{name} stderr (tail): {}", tail.trim());
            }
        }
    }
}

/// Serialize a message history into a single prompt string.
///
/// User messages are passed through [`strip_system_prefixes`] to remove
/// internal metadata (trust tags, channel context, "User message:" prefix)
/// that should never reach the LLM.
///
/// The output always ends with a bare `[Assistant]:` stop boundary to signal
/// that only assistant content should be generated. This prevents an agentic
/// CLI from pattern-matching and reproducing internal tags in its output.
pub(crate) fn serialize_messages(messages: &[Message]) -> String {
    let mut parts = Vec::new();
    for msg in messages {
        let role = match msg.role {
            Role::User => {
                // Use [Task]: for scheduled task messages to break the
                // User/Assistant alternation pattern that trains hallucination.
                // Phase 5: Scheduled Task Isolation.
                if matches!(msg.source, Some(MessageSource::ScheduledTask { .. })) {
                    "Task"
                } else {
                    "User"
                }
            }
            Role::Assistant => "Assistant",
        };
        let text = match &msg.content {
            MessageContent::Text(s) => s.clone(),
            MessageContent::Blocks(blocks) => blocks
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    ContentBlock::ToolResult { content, .. } => Some(content.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
        };
        // Strip internal metadata from user messages before sending to LLM
        let text = if matches!(msg.role, Role::User) {
            strip_system_prefixes(&text)
        } else {
            text
        };
        parts.push(format!("[{}]: {}", role, text));
    }

    let mut output = parts.join("\n\n");

    // Append a stop boundary: a bare [Assistant]: marker signals that only
    // assistant content should follow. This prevents the CLI from
    // pattern-matching conversation structure and reproducing internal tags.
    output.push_str("\n\n[Assistant]:");

    output
}

/// Cap on any error text this provider returns or logs (SEC-007).
const ERROR_TEXT_MAX: usize = 500;

fn truncate(s: &str, max: usize) -> &str {
    crate::utils::safe_truncate(s, max)
}

#[cfg(test)]
pub(crate) mod fake_cli;
#[cfg(test)]
mod tests;
