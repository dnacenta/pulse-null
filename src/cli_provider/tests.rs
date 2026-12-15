//! Tests of the vendor-blind runner. The adapter used is the Claude one
//! because its wire format is the simplest to fake; nothing here depends on
//! Claude beyond that.

use std::path::{Path, PathBuf};

use pulse_system_types::llm::{LmProvider, Message, MessageContent, MessageSource, Role};

use super::adapter::{CliAdapter, Invocation};
use super::adapters::claude::Claude;
use super::adapters::codex::Codex;
use super::adapters::grok::Grok;
use super::*;
use crate::session_key::SessionKey;
use crate::streaming::{StreamEvent, StreamingProvider};
use tokio_stream::StreamExt;

fn user(text: &str) -> Message {
    Message {
        role: Role::User,
        content: MessageContent::Text(text.into()),
        source: None,
    }
}

// --- serialize_messages ---

#[test]
fn serialize_single_user_message() {
    let out = serialize_messages(&[user("hello")]);
    assert!(out.starts_with("[User]: hello"), "{out}");
    assert!(out.ends_with("\n\n[Assistant]:"));
}

#[test]
fn serialize_alternates_roles() {
    let msgs = [
        user("q1"),
        Message {
            role: Role::Assistant,
            content: MessageContent::Text("a1".into()),
            source: None,
        },
        user("q2"),
    ];
    let out = serialize_messages(&msgs);
    assert!(
        out.contains("[User]: q1\n\n[Assistant]: a1\n\n[User]: q2"),
        "{out}"
    );
}

#[test]
fn serialize_marks_scheduled_tasks() {
    let msg = Message {
        role: Role::User,
        content: MessageContent::Text("run".into()),
        source: Some(MessageSource::ScheduledTask {
            task_name: "t".into(),
        }),
    };
    assert!(serialize_messages(&[msg]).starts_with("[Task]: run"));
}

// --- command anchoring ---

#[test]
fn pulse_command_sets_cwd_env_and_scrubs() {
    let root = tempfile::tempdir().unwrap();
    let cmd = pulse_command(
        "/usr/bin/true",
        root.path(),
        &Claude,
        &SpawnOverrides::default(),
    )
    .unwrap();
    let std_cmd = cmd.cmd.as_std();
    assert_eq!(std_cmd.get_current_dir(), Some(root.path()));
    let envs: std::collections::HashMap<_, _> = std_cmd.get_envs().collect();
    assert_eq!(
        envs.get(std::ffi::OsStr::new(RECALL_ECHO_HOME)),
        Some(&Some(root.path().as_os_str()))
    );
    // The child starts from a cleared environment; a vendor variable that
    // is not this adapter's never appears, and CLAUDECODE is scrubbed even
    // though it carries this adapter's prefix.
    assert!(!envs.contains_key(std::ffi::OsStr::new("CLAUDECODE")));
    assert!(cmd
        .cmd
        .as_std()
        .get_envs()
        .all(|(k, _)| k != "GROK_REASONING_EFFORT"));
}

/// Every CLI child, whatever its adapter, gets recall-echo's embedding model
/// location and offline switch, so its recall-echo loads the same model the
/// daemon does instead of downloading one. Only those names: the model hub's
/// token and endpoint stay out.
#[test]
fn embedding_model_variables_reach_every_child() {
    let names = ["RECALL_ECHO_MODELS_DIR", "HF_HOME", "HF_HUB_OFFLINE"];
    for key in names {
        assert!(env_allowed(key, None), "{key} without an adapter");
        for name in adapters::NAMES {
            let adapter = adapters::by_name(name).unwrap();
            assert!(env_allowed(key, Some(adapter.as_ref())), "{key} for {name}");
        }
    }
    for key in ["HF_TOKEN", "HF_ENDPOINT"] {
        assert!(!env_allowed(key, None), "{key} without an adapter");
        for name in adapters::NAMES {
            let adapter = adapters::by_name(name).unwrap();
            assert!(
                !env_allowed(key, Some(adapter.as_ref())),
                "{key} for {name}"
            );
        }
    }
}

#[test]
fn provider_resolves_bin_from_override_then_default() {
    let root = tempfile::tempdir().unwrap();
    let p = CliProvider::new(
        Box::new(Claude),
        Some("/x/claude".into()),
        "m".into(),
        root.path().into(),
    );
    assert_eq!(p.bin(), "/x/claude");
    assert_eq!(p.pulse_root(), root.path());
    assert_eq!(p.adapter_name(), "claude");
    assert_eq!(p.name(), "cli");
    assert!(!p.supports_tools());
}

// --- staging ---

#[test]
fn staged_file_is_private_and_self_cleaning() {
    let f = StagedFile::create("t", "hello", &std::env::temp_dir()).unwrap();
    let path = f.path().to_path_buf();
    assert!(path.exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    drop(f);
    assert!(!path.exists(), "guard must unlink the file when dropped");
}

#[test]
fn stage_prepends_when_the_cli_has_no_system_prompt_channel() {
    struct Prepending;
    impl CliAdapter for Prepending {
        fn name(&self) -> &'static str {
            "prep"
        }
        fn default_bin(&self) -> &'static str {
            "prep"
        }
        fn default_model(&self) -> &'static str {
            ""
        }
        fn prompt_delivery(&self) -> adapter::PromptDelivery {
            adapter::PromptDelivery::Stdin
        }
        fn system_prompt_delivery(&self) -> adapter::SystemPromptDelivery {
            adapter::SystemPromptDelivery::Prepend
        }
        fn output_mode(&self, _: bool) -> adapter::OutputMode {
            adapter::OutputMode::SingleJson
        }
        fn invoke_args(&self, _: &Invocation<'_>) -> Vec<std::ffi::OsString> {
            vec![]
        }
        fn parse_single(&self, _: &str) -> Result<adapter::Reply, String> {
            Err("n/a".into())
        }
        fn parse_stream_line(&self, _: &str) -> adapter::StreamLine {
            adapter::StreamLine::Other
        }
        fn classify_exit(&self, _: &str, _: &str) -> adapter::ExitClass {
            adapter::ExitClass::Plain
        }
        fn integration(&self) -> &dyn adapter::AgentIntegration {
            unimplemented!()
        }
    }
    let staged = stage(&Prepending, "SYS", "USER", &std::env::temp_dir()).unwrap();
    assert!(staged.system_prompt_file.is_none());
    assert_eq!(staged.stdin_text.as_deref(), Some("SYS\n\nUSER"));
}

// --- NDJSON reduction ---

#[test]
fn ndjson_precedence_follows_the_adapter() {
    let body = concat!(
        r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"text":"na"}}}"#,
        "\n",
        r#"{"type":"result","result":"narration","is_error":false}"#,
        "\n",
        r#"{"type":"result","result":"final","is_error":false,"usage":{"input_tokens":1,"output_tokens":2}}"#,
        "\n",
    );
    // Grok's deltas span every turn: the last record is the answer.
    let reply = reply_from_ndjson(&Grok, body).unwrap();
    assert_eq!(reply.text, "final");
    assert_eq!(reply.usage.output_tokens, Some(2));
    // Claude keeps its pre-PN-106 behaviour: assembled deltas first.
    assert_eq!(reply_from_ndjson(&Claude, body).unwrap().text, "na");

    let deltas_only =
        r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"text":"only"}}}"#;
    assert_eq!(reply_from_ndjson(&Grok, deltas_only).unwrap().text, "only");

    let err = r#"{"type":"result","result":"quota","is_error":true}"#;
    assert_eq!(reply_from_ndjson(&Claude, err).unwrap_err(), "quota");
    assert!(reply_from_ndjson(&Claude, "").is_err());
}

// --- end to end against a fake CLI ---

/// A stand-in binary: records argv and the prompt it received, answers with
/// a fixed JSON document.
struct MockCli {
    _dir: tempfile::TempDir,
    bin: PathBuf,
    argv_log: PathBuf,
    prompt_copy: PathBuf,
}

impl MockCli {
    fn new(reply_cmd: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("fake-cli");
        let argv_log = dir.path().join("argv.log");
        let prompt_copy = dir.path().join("prompt.txt");
        let script = format!(
            "printf '%s\\n' \"$@\" > '{}'\ncat > '{}'\n{}",
            argv_log.display(),
            prompt_copy.display(),
            reply_cmd
        );
        super::fake_cli::write_script(&bin, &script);
        Self {
            _dir: dir,
            bin,
            argv_log,
            prompt_copy,
        }
    }

    fn succeeding() -> Self {
        Self::new("printf '{\"result\":\"mock ok\",\"session_id\":\"mock\"}'")
    }

    fn provider(&self, model: &str) -> CliProvider {
        self.provider_for(Box::new(Claude), model)
    }

    fn provider_for(&self, adapter: Box<dyn CliAdapter>, model: &str) -> CliProvider {
        CliProvider::new(
            adapter,
            Some(self.bin.display().to_string()),
            model.into(),
            self._dir.path().to_path_buf(),
        )
    }

    fn argv(&self) -> Vec<String> {
        std::fs::read_to_string(&self.argv_log)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect()
    }
}

#[tokio::test]
async fn system_prompt_goes_to_a_file_not_argv_and_is_removed_after() {
    let mock = MockCli::succeeding();
    let big = "S".repeat(200_000);
    let out = mock
        .provider("m")
        .invoke(&big, &[user("hi")], 10, None)
        .await
        .expect("mock succeeds");
    assert!(
        matches!(&out.content[0], pulse_system_types::llm::ContentBlock::Text { text } if text == "mock ok")
    );
    let argv = mock.argv();
    let idx = argv
        .iter()
        .position(|a| a == "--system-prompt-file")
        .unwrap();
    let path = Path::new(&argv[idx + 1]);
    assert!(
        !argv.iter().any(|a| a.len() > 10_000),
        "prompt never on argv"
    );
    assert!(!path.exists(), "staged file unlinked after invocation");
    assert!(std::fs::read_to_string(&mock.prompt_copy)
        .unwrap()
        .contains("[User]: hi"));
}

#[tokio::test]
async fn staged_file_is_removed_when_the_cli_fails() {
    let mock = MockCli::new("echo boom >&2; exit 3");
    let err = mock
        .provider("m")
        .invoke("sys", &[user("x")], 10, None)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("boom"), "{err}");
    let argv = mock.argv();
    let idx = argv
        .iter()
        .position(|a| a == "--system-prompt-file")
        .unwrap();
    assert!(!Path::new(&argv[idx + 1]).exists());
}

#[tokio::test]
async fn unsupported_cli_fails_with_a_named_error() {
    // A CLI that does not know --system-prompt-file says so during parsing.
    let mock = MockCli::new("echo \"error: unknown option '--system-prompt-file'\" >&2; exit 1");
    let err = mock
        .provider("m")
        .invoke("sys", &[user("x")], 10, None)
        .await
        .unwrap_err();
    let text = err.to_string();
    assert!(
        text.contains("claude") && text.contains("--system-prompt-file"),
        "{text}"
    );
}

mod timeout_tests {
    use super::super::subprocess_timeout;

    #[test]
    fn default_timeout_is_fifteen_minutes() {
        let _hold = crate::process_state::Hold::acquire();
        let saved = [
            (
                "PULSE_LLM_TIMEOUT_SECS",
                std::env::var("PULSE_LLM_TIMEOUT_SECS").ok(),
            ),
            (
                "RECALL_LLM_TIMEOUT_SECS",
                std::env::var("RECALL_LLM_TIMEOUT_SECS").ok(),
            ),
        ];
        struct Restore {
            saved: [(&'static str, Option<String>); 2],
        }
        impl Drop for Restore {
            fn drop(&mut self) {
                for (key, value) in &self.saved {
                    match value {
                        Some(value) => std::env::set_var(key, value),
                        None => std::env::remove_var(key),
                    }
                }
            }
        }
        let _restore = Restore { saved };
        std::env::remove_var("PULSE_LLM_TIMEOUT_SECS");
        std::env::remove_var("RECALL_LLM_TIMEOUT_SECS");
        assert_eq!(subprocess_timeout().as_secs(), 900);
    }
}

// --- streaming precedence and non-default deliveries, end to end ---

/// Feeding a recorded tool-call stream through the runner yields a boundary
/// after the narration and a closing boundary with no tool call. The reply
/// text stays the adapter's existing choice: assembled deltas, or the
/// terminal record when the adapter prefers it.
#[tokio::test]
async fn runner_yields_segment_end() {
    let claude_fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/claude-code/stream-json-tool-call.ndjson");
    let claude = MockCli::new(&format!("cat '{}'", claude_fixture.display()));
    let provider = claude.provider_for(Box::new(Claude), "m");
    let claude_events = collect_stream(&provider).await;
    assert_eq!(
        segment_ends(&claude_events),
        vec![true, false],
        "{claude_events:?}"
    );
    assert_eq!(
        text_deltas(&claude_events),
        vec!["I'll list the files. ", "three"],
        "deltas that already arrived are not spoken again: {claude_events:?}"
    );
    let done = done_text(&claude_events);
    assert_eq!(done, "I'll list the files. three");

    let grok_fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/grok-build/probe-streaming-messages.ndjson");
    let grok = MockCli::new(&format!("cat '{}'", grok_fixture.display()));
    let provider = grok.provider_for(Box::new(Grok), "grok-x");
    let grok_events = collect_stream(&provider).await;
    assert_eq!(
        segment_ends(&grok_events),
        vec![true, false],
        "{grok_events:?}"
    );
    assert_eq!(
        text_deltas(&grok_events),
        vec!["three"],
        "a finished message with no token deltas is spoken before its segment: {grok_events:?}"
    );
    let spoken = grok_events
        .iter()
        .position(|event| matches!(event, StreamEvent::TextDelta(_)))
        .expect("missing spoken text");
    let closed = grok_events
        .iter()
        .rposition(|event| matches!(event, StreamEvent::SegmentEnd { tool_use: false }))
        .expect("missing closing segment");
    assert!(spoken < closed, "{grok_events:?}");
    assert_eq!(done_text(&grok_events), "three");
}

/// One assistant message split into a text record and a tool record that
/// share an id is a single `tool: true` boundary, not a `tool: false`
/// boundary followed by another.
#[tokio::test]
async fn per_block_records_sharing_an_id_emit_one_tool_segment() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/cli/per-block-assistant.ndjson");
    let mock = MockCli::new(&format!("cat '{}'", fixture.display()));
    let provider = mock.provider_for(Box::new(Claude), "m");
    let events = collect_stream(&provider).await;
    assert_eq!(segment_ends(&events), vec![true], "{events:?}");
}

async fn collect_stream(provider: &CliProvider) -> Vec<StreamEvent> {
    let mut stream = provider.invoke_streaming("sys", &[user("hi")], 10, None);
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        events.push(event);
    }
    events
}

fn text_deltas(events: &[StreamEvent]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|event| match event {
            StreamEvent::TextDelta(text) => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn segment_ends(events: &[StreamEvent]) -> Vec<bool> {
    events
        .iter()
        .filter_map(|event| match event {
            StreamEvent::SegmentEnd { tool_use } => Some(*tool_use),
            _ => None,
        })
        .collect()
}

fn done_text(events: &[StreamEvent]) -> String {
    let Some(StreamEvent::Done(reply)) = events.last() else {
        panic!("stream did not end in Done: {events:?}");
    };
    match &reply.content[0] {
        pulse_system_types::llm::ContentBlock::Text { text } => text.clone(),
        other => panic!("unexpected content {other:?}"),
    }
}

/// A CLI whose stream carries narration deltas and two result records; the
/// grok adapter must answer with the last record, never the deltas.
#[tokio::test]
async fn streaming_prefers_the_terminal_record_when_the_adapter_says_so() {
    let mock = MockCli::new(concat!(
        "printf '%s\\n' ",
        "'{\"type\":\"stream_event\",\"event\":{\"type\":\"content_block_delta\",\"delta\":{\"text\":\"I will check\"}}}' ",
        "'{\"type\":\"result\",\"result\":\"narration\",\"is_error\":false}' ",
        "'{\"type\":\"result\",\"result\":\"final answer\",\"is_error\":false,\"usage\":{\"input_tokens\":7,\"output_tokens\":3}}'"
    ));
    let provider = mock.provider_for(Box::new(Grok), "grok-x");
    let mut stream = provider.invoke_streaming("sys", &[user("hi")], 10, None);
    let mut done = None;
    while let Some(event) = stream.next().await {
        if let StreamEvent::Done(reply) = event {
            done = Some(reply);
        }
    }
    let reply = done.expect("stream completes");
    assert!(
        matches!(&reply.content[0], pulse_system_types::llm::ContentBlock::Text { text } if text == "final answer"),
        "{reply:?}"
    );
    assert_eq!(reply.output_tokens, Some(3));
    let argv = mock.argv();
    assert!(argv.contains(&"--prompt-file".to_string()));
    assert!(
        !argv
            .iter()
            .any(|a| a == "--system-prompt-override" || a == "sys"),
        "the system prompt is staged in the prompt file, not on argv: {argv:?}"
    );
    assert!(!argv.iter().any(|a| a == "-"), "grok never reads stdin");
    // The buffered path agrees.
    let out = mock
        .provider_for(Box::new(Grok), "grok-x")
        .invoke("sys", &[user("hi")], 10, None)
        .await
        .unwrap();
    assert!(
        matches!(&out.content[0], pulse_system_types::llm::ContentBlock::Text { text } if text == "final answer")
    );
}

/// Codex takes the prompt on stdin with the system prompt prepended and
/// reports usage on a separate line.
#[tokio::test]
async fn codex_gets_a_prepended_stdin_prompt_and_usage_is_folded() {
    let mock = MockCli::new(concat!(
        "printf '%s\\n' ",
        "'{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"codex says hi\"}}' ",
        "'{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":11,\"output_tokens\":2}}'"
    ));
    let out = mock
        .provider_for(Box::new(Codex), "")
        .invoke("SYSTEM RULES", &[user("hello")], 10, None)
        .await
        .unwrap();
    assert!(
        matches!(&out.content[0], pulse_system_types::llm::ContentBlock::Text { text } if text == "codex says hi")
    );
    assert_eq!(out.input_tokens, Some(11));
    let prompt = std::fs::read_to_string(&mock.prompt_copy).unwrap();
    assert!(prompt.starts_with("SYSTEM RULES\n\n"), "{prompt}");
    assert!(prompt.contains("[User]: hello"));
    let argv = mock.argv();
    assert_eq!(argv[0], "exec");
    assert!(!argv.iter().any(|a| a == "-m"), "empty model omits -m");
}

/// A policy refusal surfaces as a downcastable `RefusalError`.
#[tokio::test]
async fn refusal_is_a_typed_error() {
    let mock = MockCli::new(
        "printf '{\"type\":\"result\",\"is_error\":true,\"result\":\"This violates the Usage Policy\"}'; exit 1",
    );
    let err = mock
        .provider("m")
        .invoke("sys", &[user("x")], 10, None)
        .await
        .unwrap_err();
    assert!(
        err.downcast_ref::<crate::errors::RefusalError>().is_some(),
        "{err}"
    );
}

/// An exit-0 `is_error` document carrying the refusal signature is the same
/// typed refusal as a non-zero exit, so the refusal fallback still fires.
#[tokio::test]
async fn is_error_refusal_document_is_a_typed_refusal() {
    let mock = MockCli::new(
        "printf '{\"type\":\"result\",\"is_error\":true,\"result\":\"This violates the Usage Policy\"}'; exit 0",
    );
    let err = mock
        .provider("m")
        .invoke("sys", &[user("x")], 10, None)
        .await
        .unwrap_err();
    let refusal = err
        .downcast_ref::<crate::errors::RefusalError>()
        .unwrap_or_else(|| panic!("expected RefusalError, got {err}"));
    assert_eq!(refusal.model, "m");
    assert!(refusal.detail.contains("Usage Policy"));
}

/// Q-H4: quota is decided once, by the adapter, and reaches the caller
/// typed. Unrelated noise on stderr (which wins the error text) no longer
/// hides the quota the error document states, on either exit path.
#[tokio::test]
async fn spent_quota_is_a_typed_quota_error_whatever_stderr_says() {
    for exit in ["exit 1", "exit 0"] {
        let mock = MockCli::new(&format!(
            "echo 'warning: telemetry flag ignored' >&2; \
             printf '{{\"type\":\"result\",\"is_error\":true,\"result\":\"You are out of extra usage\",\"session_id\":\"s\"}}'; {exit}"
        ));
        let err = mock
            .provider("m")
            .invoke("sys", &[user("x")], 10, None)
            .await
            .unwrap_err();
        let quota = err
            .downcast_ref::<crate::errors::QuotaError>()
            .unwrap_or_else(|| panic!("{exit}: expected QuotaError, got {err}"));
        assert_eq!(quota.model, "m");
        // The detail is the text that was classified, not the stderr noise.
        assert_eq!(quota.detail, "You are out of extra usage", "{exit}");

        let mut status = crate::provider_status::ProviderStatus::default();
        status.record_failure(
            &err.to_string(),
            crate::provider_status::classify_failure(err.as_ref()),
        );
        assert_eq!(
            status.state,
            crate::provider_status::ProviderState::Offline,
            "{exit}"
        );
        assert_eq!(
            status.error_kind,
            Some(crate::provider_status::ErrorKind::QuotaExhausted),
            "{exit}"
        );
    }
}

/// R2-02: on a non-zero exit with nothing on stderr, the error text is never
/// the raw transcript. Billing words, a 402 and the runtime's own quota
/// phrase in the model's deltas neither reach the error nor flip the
/// provider to quota or auth.
#[tokio::test]
async fn model_text_in_a_failed_transcript_is_not_the_error() {
    let mock = MockCli::new(
        "printf '%s\n' '{\"type\":\"stream_event\",\"event\":{\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"credit balance 402 payment required usage quota exhausted auth expired MODEL-SAID-THIS\"}}}'; exit 1",
    );
    let err = mock
        .provider_for(Box::new(Grok), "m")
        .invoke("sys", &[user("x")], 10, None)
        .await
        .unwrap_err();
    let kind = crate::provider_status::classify_failure(err.as_ref());
    assert_ne!(
        kind,
        crate::provider_status::ErrorKind::QuotaExhausted,
        "{err}"
    );
    assert_ne!(
        kind,
        crate::provider_status::ErrorKind::AuthExpired,
        "{err}"
    );
    assert!(!err.to_string().contains("MODEL-SAID-THIS"), "{err}");
    assert!(err.to_string().starts_with("grok exited"), "{err}");
}

/// SEC-007: error text from a failing CLI is bounded.
#[tokio::test]
async fn failure_text_is_bounded() {
    let mock = MockCli::new(
        "printf '{\"type\":\"result\",\"is_error\":true,\"result\":\"%s\"}' \"$(head -c 5000 /dev/zero | tr '\\0' x)\"; exit 1",
    );
    let err = mock
        .provider("m")
        .invoke("sys", &[user("x")], 10, None)
        .await
        .unwrap_err();
    assert!(
        err.to_string().len() < 700,
        "{} bytes",
        err.to_string().len()
    );
}

#[test]
fn env_set_reaches_the_child() {
    let root = tempfile::tempdir().unwrap();
    let cmd = pulse_command(
        "/usr/bin/true",
        root.path(),
        &Grok,
        &SpawnOverrides::default(),
    )
    .unwrap();
    let envs: std::collections::HashMap<_, _> = cmd.cmd.as_std().get_envs().collect();
    assert_eq!(
        envs.get(std::ffi::OsStr::new("RUST_LOG")),
        Some(&Some(std::ffi::OsStr::new("warn")))
    );
}

/// A streamed terminal record flagged as an error becomes a typed refusal
/// when it carries the adapter's refusal signature, and a plain error
/// otherwise — the same classifier the buffered path uses, so the fallback
/// fires for streamed turns too.
#[test]
fn stream_failure_with_policy_text_is_a_typed_refusal() {
    match classify_stream_failure(
        &Claude,
        "m",
        "This request violates our Usage Policy.".into(),
    ) {
        StreamEvent::Refused { model, detail } => {
            assert_eq!(model, "m");
            assert!(detail.contains("Usage Policy"));
        }
        other => panic!("expected Refused, got {other:?}"),
    }
    assert!(matches!(
        classify_stream_failure(&Claude, "m", "You're out of extra usage".into()),
        StreamEvent::QuotaExhausted { .. }
    ));
    assert!(matches!(
        classify_stream_failure(&Claude, "m", "socket hang up".into()),
        StreamEvent::Error(_)
    ));
}

/// PN-110 audit P1, R2-1, R2-2: every principal × isolation reaches the
/// argv of a real adapter as the right surface, on the buffered and the
/// streaming path. Owner: full, or the read-only allowlist while isolated.
/// Guests and peers: no tools, isolated or not. No scope at all: no tools.
#[tokio::test]
async fn every_principal_and_isolation_state_reaches_the_argv() {
    use crate::tool_surface::{scope, ToolSurface};

    /// What the argv says about the surface.
    fn tools_arg(argv: &[String]) -> Option<String> {
        let pos = argv.iter().position(|a| a == "--tools")?;
        Some(argv[pos + 1].clone())
    }

    struct Case {
        principal: &'static str,
        turn: Option<ToolSurface>,
        isolated: bool,
        claude: Option<&'static str>,
        grok: Option<&'static str>,
    }
    const RESTRICTED_GROK: &str = "read_file,list_dir,grep,todo_write";
    let cases = [
        Case {
            principal: "owner",
            turn: Some(ToolSurface::for_principal(&SessionKey::owner())),
            isolated: false,
            claude: None,
            grok: None,
        },
        Case {
            principal: "owner",
            turn: Some(ToolSurface::for_principal(&SessionKey::owner())),
            isolated: true,
            claude: Some("Read,Grep,Glob"),
            grok: Some(RESTRICTED_GROK),
        },
        Case {
            principal: "guest",
            turn: Some(ToolSurface::for_principal(&SessionKey::guest("2002"))),
            isolated: false,
            claude: Some(""),
            grok: Some("todo_write"),
        },
        Case {
            principal: "guest",
            turn: Some(ToolSurface::for_principal(&SessionKey::guest("2002"))),
            isolated: true,
            claude: Some(""),
            grok: Some("todo_write"),
        },
        Case {
            principal: "peer",
            turn: Some(ToolSurface::for_principal(&SessionKey::peer("Synth"))),
            isolated: false,
            claude: Some(""),
            grok: Some("todo_write"),
        },
        Case {
            principal: "peer",
            turn: Some(ToolSurface::for_principal(&SessionKey::peer("Synth"))),
            isolated: true,
            claude: Some(""),
            grok: Some("todo_write"),
        },
        // Fails closed (R2-11): a call outside any scope gets no tools.
        Case {
            principal: "unscoped",
            turn: None,
            isolated: false,
            claude: Some(""),
            grok: Some("todo_write"),
        },
        Case {
            principal: "unscoped",
            turn: None,
            isolated: true,
            claude: Some(""),
            grok: Some("todo_write"),
        },
        // Owner work outside a turn (scheduler, intents, farms) asks for
        // the full surface explicitly.
        Case {
            principal: "owner work",
            turn: Some(ToolSurface::Full),
            isolated: false,
            claude: None,
            grok: None,
        },
    ];

    for adapter in ["claude", "grok"] {
        for case in &cases {
            // One reply every adapter and both paths read as a result.
            let mock = MockCli::new(
                "printf '{\"type\":\"result\",\"result\":\"mock ok\",\"is_error\":false}'",
            );
            let provider = match adapter {
                "claude" => mock.provider("m"),
                _ => mock.provider_for(Box::new(Grok), "m"),
            };
            if case.isolated {
                crate::server::isolation::enter(mock._dir.path(), "test", None).unwrap();
            }
            let expected = match adapter {
                "claude" => case.claude,
                _ => case.grok,
            };
            let label = format!("{adapter}, {}, isolated={}", case.principal, case.isolated);

            // Every call must succeed: a failed spawn would otherwise leave
            // no argv log, and the assertion below would fail on that
            // instead of on the real cause.
            let invoke = async {
                provider
                    .invoke("sys", &[user("hi")], 10, None)
                    .await
                    .unwrap_or_else(|e| panic!("{label}: {e}"));
            };
            match case.turn {
                Some(surface) => scope(surface, invoke).await,
                None => invoke.await,
            }
            assert_eq!(tools_arg(&mock.argv()).as_deref(), expected, "{label}");

            let stream = async {
                let mut stream = provider.invoke_streaming("sys", &[user("hi")], 10, None);
                let mut done = false;
                while let Some(event) = stream.next().await {
                    match event {
                        StreamEvent::Error(e) => panic!("{label}, streamed: {e}"),
                        StreamEvent::Done(_) => done = true,
                        _ => {}
                    }
                }
                assert!(done, "{label}, streamed: no result");
            };
            match case.turn {
                Some(surface) => scope(surface, stream).await,
                None => stream.await,
            }
            assert_eq!(
                tools_arg(&mock.argv()).as_deref(),
                expected,
                "{label}, streamed"
            );
        }
    }
}

// --- capability probe verdict, stream observation ---

fn output(stdout: &str, stderr: &str) -> std::process::Output {
    use std::os::unix::process::ExitStatusExt;
    std::process::Output {
        status: std::process::ExitStatus::from_raw(0),
        stdout: stdout.as_bytes().to_vec(),
        stderr: stderr.as_bytes().to_vec(),
    }
}

#[tokio::test]
async fn a_probe_is_supported_unless_its_output_names_the_flag_unknown() {
    let probe = adapter::Probe {
        args: Vec::new(),
        unsupported_marker: "unknown option",
        capability: "--system-prompt-file",
    };
    let verdict = |outcome| probe_verdict(outcome, &Claude, "/bin/claude", &probe);
    assert!(verdict(Ok(Ok(output("usage: …", "")))).unwrap());
    assert!(!verdict(Ok(Ok(output("", "error: unknown option")))).unwrap());
    assert!(!verdict(Ok(Ok(output("unknown option", "")))).unwrap());
    let failed = verdict(Ok(Err(std::io::Error::other("wait failed")))).unwrap_err();
    assert!(matches!(failed, CliError::Probe { .. }), "{failed}");
    let elapsed = tokio::time::timeout(Duration::ZERO, std::future::pending::<()>())
        .await
        .unwrap_err();
    assert!(
        verdict(Err(elapsed)).unwrap(),
        "a probe that outlived the parser counts as support"
    );
}

#[test]
fn the_stream_shows_the_served_model_and_each_call_with_its_result() {
    let raw = [
        r#"{"type":"system","subtype":"init","model":"claude-opus-5-5"}"#,
        r#"{"type":"assistant","message":{"model":"claude-opus-5-5","content":[{"type":"tool_use","id":"t1","name":"Read","input":{"file_path":"a"}}]}}"#,
        r#"{"type":"assistant","message":{"model":"claude-opus-5-5","content":[{"type":"tool_use","id":"t2","name":"Read","input":{"file_path":"b"}}]}}"#,
        r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t2","content":[{"type":"text","text":"bee"}]}]}}"#,
        r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t9","content":[{"type":"text","text":"orphan"}]}]}}"#,
    ]
    .join("\n");
    let (served, calls) = observe_stream(&Claude, &raw);
    assert_eq!(served.as_deref(), Some("claude-opus-5-5"));
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].result, None, "no result came for t1");
    assert_eq!(calls[1].result.as_deref(), Some("bee"));
}

#[test]
fn a_result_goes_to_the_latest_call_with_its_id() {
    let call = |id: &str| ToolCall {
        name: "Read".into(),
        input: serde_json::json!({}),
        id: Some(id.into()),
        result: None,
    };
    let mut calls = vec![call("t1"), call("t1")];
    attach_result(&mut calls, "t1", "second".into());
    assert_eq!(calls[0].result, None);
    assert_eq!(calls[1].result.as_deref(), Some("second"));
    attach_result(&mut calls, "t7", "nobody".into());
    assert!(calls.iter().all(|c| c.result.as_deref() != Some("nobody")));
}

/// PN-110 × PN-144: a captured run outside any turn gets no tools (it fails
/// closed, as every invocation does); the probe's own turns ask for the
/// owner's surface, as the probe always ran them, and isolation of the
/// copy they run in still narrows it.
#[tokio::test]
async fn the_probes_turns_get_the_owners_surface_and_nothing_else_does() {
    fn tools_arg(argv: &[String]) -> Option<String> {
        let pos = argv.iter().position(|a| a == "--tools")?;
        Some(argv[pos + 1].clone())
    }
    let mock =
        MockCli::new("printf '%s\\n' '{\"type\":\"result\",\"result\":\"ok\",\"is_error\":false}'");
    let provider = mock.provider("m");
    let messages = [user("hi")];

    provider.invoke_captured("sys", &messages).await.unwrap();
    assert_eq!(
        tools_arg(&mock.argv()).as_deref(),
        Some(""),
        "outside any scope: no tools"
    );

    crate::vigil::probe::probe_turn(&provider, "sys", &messages)
        .await
        .unwrap();
    assert_eq!(
        tools_arg(&mock.argv()),
        None,
        "a probe turn: the owner's full surface"
    );

    crate::server::isolation::enter(mock._dir.path(), "test", None).unwrap();
    crate::vigil::probe::probe_turn(&provider, "sys", &messages)
        .await
        .unwrap();
    assert_eq!(
        tools_arg(&mock.argv()).as_deref(),
        Some("Read,Grep,Glob"),
        "an isolated copy narrows it"
    );
}
