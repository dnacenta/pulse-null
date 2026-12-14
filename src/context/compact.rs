use std::path::Path;

use pulse_system_types::llm::{
    ContentBlock, LmProvider, Message, MessageContent, MessageSource, Role,
};

use super::micro_compact::micro_compact;
use super::tokens::{
    estimate_conversation_tokens, estimate_message_tokens, CHARS_PER_TOKEN,
    COMPACTION_CIRCUIT_BREAKER_THRESHOLD, DEFAULT_CONTEXT_BUDGET, KEEP_RECENT,
    MAX_REINJECTION_FILES, MAX_REINJECTION_TOKENS_PER_FILE, MIN_KEPT_MESSAGES,
    MIN_MESSAGES_FOR_COMPACTION, TRIM_TARGET_DEN, TRIM_TARGET_NUM,
};
use crate::config::CompactionConfig;
use crate::hidden_calls::{HiddenCalls, HiddenKind};
use crate::session_store::{CompactionMetrics, RecentFile};

/// Result of a Tier 2 AutoCompact pass.
#[derive(Debug, Clone, Default)]
#[allow(dead_code)]
pub struct CompactionResult {
    /// Whether compaction actually occurred.
    pub compacted: bool,
    /// Estimated tokens before compaction.
    pub tokens_before: usize,
    /// Estimated tokens after compaction.
    pub tokens_after: usize,
    /// Number of messages that were summarized.
    pub messages_summarized: usize,
    /// Whether the circuit breaker fired (3 consecutive failures).
    pub circuit_breaker_fired: bool,
    /// Number of files re-injected after compaction.
    pub files_reinjected: usize,
}

/// The structured summarization prompt for Tier 2 AutoCompact.
///
/// This replaces the generic "summarize concisely" prompt with a structured format
/// that preserves task state, decisions, open threads, and explicitly tracks what
/// context was lost during compaction.
const STRUCTURED_SUMMARY_SYSTEM_PROMPT: &str = "\
You are summarizing a conversation for context continuity. The pulse will continue \
this conversation with ONLY your summary as history. Anything you don't include is gone.

Produce a structured summary with these sections:

1. CURRENT TASK: What is the pulse currently working on? What did the user last ask for?
2. KEY DECISIONS: What was agreed, decided, or established? Include any code context, \
   file paths, or technical specifics that were settled.
3. OPEN THREADS: What questions are pending? What was promised but not yet delivered?
4. CONTEXT LOST: List topics that were discussed but you're compressing away. \
   Be specific — \"earlier discussion about database schema\" not \"some technical topics.\"
5. RELATIONAL CONTEXT: Note any emotional tone, relationship dynamics, or conversation \
   style that should carry forward.

Be concise but never sacrifice task state for brevity. The pulse MUST know what \
it's supposed to be doing right now.";

/// Build the structured summarization prompt from messages being compacted.
fn build_structured_summary_prompt(messages: &[Message]) -> String {
    let lines: Vec<String> = messages.iter().filter_map(summary_line).collect();
    format!(
        "Summarize this conversation using the structured format described in your instructions.\n\n{}",
        lines.join("\n")
    )
}

/// One message as the summarization prompt shows it, or `None` when it has
/// no text.
fn summary_line(msg: &Message) -> Option<String> {
    let role = match msg.role {
        Role::User => "User",
        Role::Assistant => "Assistant",
    };
    let text = message_to_text(msg);
    if text.is_empty() {
        return None;
    }
    // Truncate extremely long messages in the summarization input
    let truncated = if text.len() > crate::utils::CONTENT_TRUNCATE_LEN {
        format!(
            "{}...",
            crate::utils::safe_truncate(&text, crate::utils::CONTENT_TRUNCATE_LEN - 3)
        )
    } else {
        text
    };
    Some(format!("{}: {}", role, truncated))
}

/// How many of the newest `older` messages fit `max_tokens` of summary
/// input, measured as the prompt shows them (chars / 4). `0` is no cap.
fn newest_that_fit(older: &[Message], max_tokens: usize) -> usize {
    if max_tokens == 0 {
        return older.len();
    }
    let max_chars = max_tokens.saturating_mul(CHARS_PER_TOKEN);
    let mut used = 0usize;
    older
        .iter()
        .rev()
        .take_while(|msg| {
            used += summary_line(msg).map_or(0, |line| line.len() + 1);
            used <= max_chars
        })
        .count()
}

/// Build file re-injection content from recently accessed files.
///
/// Selects the most recently accessed files (up to `MAX_REINJECTION_FILES`),
/// caps each at `MAX_REINJECTION_TOKENS_PER_FILE` estimated tokens, and
/// formats them for insertion into the post-compaction context.
fn build_file_reinjection(recent_files: &[RecentFile]) -> Option<String> {
    if recent_files.is_empty() {
        return None;
    }

    // Sort by access time descending, take most recent
    let mut sorted: Vec<&RecentFile> = recent_files.iter().collect();
    sorted.sort_by_key(|f| std::cmp::Reverse(f.accessed_at));
    let selected: Vec<&RecentFile> = sorted.into_iter().take(MAX_REINJECTION_FILES).collect();

    if selected.is_empty() {
        return None;
    }

    let mut parts = Vec::new();
    parts.push("[Recently accessed files — re-injected after compaction]".to_string());

    for file in &selected {
        let max_chars = MAX_REINJECTION_TOKENS_PER_FILE * CHARS_PER_TOKEN;
        let snippet = if file.snippet.len() > max_chars {
            format!(
                "{}...\n[truncated — {} total bytes]",
                crate::utils::safe_truncate(&file.snippet, max_chars),
                file.snippet.len()
            )
        } else {
            file.snippet.clone()
        };
        parts.push(format!("--- {} ---\n{}", file.path, snippet));
    }

    parts.push("[End recently accessed files]".to_string());
    Some(parts.join("\n\n"))
}

/// Extract recently accessed file paths from conversation messages.
///
/// Scans tool use blocks for `file_read` and `grep` tool invocations and
/// pairs them with their corresponding tool result content. Returns pairs
/// of (path, content) suitable for `SessionData::record_file_access`.
pub fn extract_file_accesses(messages: &[Message]) -> Vec<(String, String)> {
    let mut accesses = Vec::new();

    // Build a map of tool_use_id -> path from ToolUse blocks
    let mut tool_paths: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();

    for msg in messages {
        if let MessageContent::Blocks(blocks) = &msg.content {
            for block in blocks {
                match block {
                    ContentBlock::ToolUse { id, name, input } => {
                        if name == "file_read" || name == "grep" {
                            if let Some(path) = input.get("path").and_then(|v| v.as_str()) {
                                tool_paths.insert(id.clone(), path.to_string());
                            }
                        }
                    }
                    ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        is_error,
                    } => {
                        if matches!(is_error, Some(true)) {
                            continue;
                        }
                        if let Some(path) = tool_paths.get(tool_use_id) {
                            if !content.is_empty() && !content.starts_with("[Tool output processed")
                            {
                                accesses.push((path.clone(), content.clone()));
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    accesses
}

/// Extract text content from a message for summarization purposes.
fn message_to_text(msg: &Message) -> String {
    match &msg.content {
        MessageContent::Text(s) => s.clone(),
        MessageContent::Blocks(blocks) => blocks
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text } => Some(text.as_str()),
                ContentBlock::ToolUse { name, .. } => Some(name.as_str()),
                ContentBlock::ToolResult { content, .. } => {
                    // Truncate large tool results in the summary input
                    if content.len() > 500 {
                        None
                    } else {
                        Some(content.as_str())
                    }
                }
            })
            .collect::<Vec<_>>()
            .join(" "),
    }
}

/// Parameters for a compaction pass, bundled to reduce argument count.
pub struct CompactionParams<'a> {
    /// LLM provider for generating the summary.
    pub provider: &'a dyn LmProvider,
    /// Token budget; compaction triggers when exceeded.
    pub context_budget: usize,
    /// Max output tokens for the summarization call.
    pub max_tokens: u32,
    /// Root directory for archiving compacted messages.
    pub root_dir: &'a Path,
    /// Pulse name for archive metadata.
    pub pulse_name: &'a str,
    /// Channel name for archive metadata.
    pub channel: &'a str,
    /// Session key for archive metadata.
    pub session_key: Option<&'a str>,
    /// Files to consider for re-injection after compaction.
    pub recently_accessed_files: &'a [RecentFile],
    /// Active plan to re-inject after compaction (survives summarization).
    pub active_plan: Option<&'a str>,
    /// Where the summary invoke is counted as a hidden call.
    pub hidden_calls: &'a HiddenCalls,
    /// `[compaction]`: the mode, and the caps on summaries and their input.
    pub policy: &'a CompactionConfig,
}

/// Bring a conversation that is over its token budget back under it, with
/// at most one model call.
///
/// If the conversation is under the token budget or too short, returns a default
/// `CompactionResult` with `compacted = false`. Otherwise it does one of two things:
///
/// - **Trim** when `[compaction] mode = "trim"`, the circuit breaker is open,
///   or the session has used up its summaries: archive and drop the oldest
///   messages until the conversation is at or under the trim target (3/4 of
///   the budget), keeping at least the last two. No model call.
/// - **Summary** otherwise: summarize the newest older messages that fit the
///   summary input cap (older ones are archived and dropped unread), keep the
///   most recent ones, re-inject the active plan and recently accessed files,
///   then trim the oldest kept messages down to the trim target, so the next
///   turn does not compact again. A failed summary trims instead.
///
/// No cut leaves the kept part opening on a tool result whose call was
/// dropped.
///
/// The pass updates the session's `compaction_count` and
/// `compaction_failures` in `metrics` itself, before it awaits the model, so
/// a pass cut short at the await still counts against the summary cap and
/// the circuit breaker. The conversation and the archives are touched only
/// after the reply is in. The breaker opens once `compaction_failures`
/// reaches 3; the pass then trims and returns with
/// `circuit_breaker_fired = true`.
pub async fn compact_if_needed(
    conversation: &mut Vec<Message>,
    metrics: &mut CompactionMetrics,
    params: CompactionParams<'_>,
) -> CompactionResult {
    let budget = if params.context_budget > 0 {
        params.context_budget
    } else {
        DEFAULT_CONTEXT_BUDGET
    };

    // Don't compact small conversations
    if conversation.len() < MIN_MESSAGES_FOR_COMPACTION {
        return CompactionResult::default();
    }

    let total_tokens = estimate_conversation_tokens(conversation);
    if total_tokens <= budget {
        return CompactionResult::default();
    }

    let may_summarize = params.policy.may_summarize(metrics.compaction_count);
    metrics.compaction_count += 1;

    // Circuit breaker: if too many consecutive failures, freeze summaries
    if metrics.compaction_failures >= COMPACTION_CIRCUIT_BREAKER_THRESHOLD {
        tracing::error!(
            "[auto-compact] circuit breaker OPEN: {} consecutive failures. \
             Compaction frozen for session {}. Falling back to micro-compact and trim.",
            metrics.compaction_failures,
            params.session_key.unwrap_or("unknown"),
        );
        let _ = micro_compact(conversation);
        return CompactionResult {
            circuit_breaker_fired: true,
            ..trim_to_target(conversation, &params, budget, total_tokens)
        };
    }

    if !may_summarize {
        tracing::info!(
            "[auto-compact] trimming without a model call: ~{} tokens (budget {}), {} messages, \
             compaction {} this session",
            total_tokens,
            budget,
            conversation.len(),
            metrics.compaction_count,
        );
        return trim_to_target(conversation, &params, budget, total_tokens);
    }

    tracing::info!(
        "[auto-compact] triggered: ~{} tokens (budget {}), {} messages",
        total_tokens,
        budget,
        conversation.len()
    );
    summarize(conversation, metrics, &params, budget, total_tokens).await
}

/// Summary mode: one model call over the newest older messages that fit the
/// input cap, re-injection, then a trim of the oldest kept messages down to
/// the trim target.
async fn summarize(
    conversation: &mut Vec<Message>,
    metrics: &mut CompactionMetrics,
    params: &CompactionParams<'_>,
    budget: usize,
    total_tokens: usize,
) -> CompactionResult {
    // Split: older messages to summarize, recent messages to keep. The kept
    // window never opens on a tool result whose call would be summarized away.
    let split_at = pair_safe_cut(
        conversation,
        conversation.len().saturating_sub(KEEP_RECENT),
        0,
        conversation.len().saturating_sub(MIN_KEPT_MESSAGES),
    );
    let summarized = newest_that_fit(
        &conversation[..split_at],
        params.policy.max_summary_input_tokens,
    );
    if split_at < 2 || summarized == 0 {
        // Nothing worth a call within the input cap — trim instead
        return trim_to_target(conversation, params, budget, total_tokens);
    }
    let summarize_from = split_at - summarized;

    let summary_messages = vec![system_text(build_structured_summary_prompt(
        &conversation[summarize_from..split_at],
    ))];

    // The call counts as a failure until it succeeds, so a pass cut short at
    // the await (a client that hung up) still counts toward the breaker. The
    // invoke is a hidden call whether or not it succeeds.
    metrics.compaction_failures += 1;
    params.hidden_calls.record(HiddenKind::Compaction, 1);
    let reply = params
        .provider
        .invoke(
            STRUCTURED_SUMMARY_SYSTEM_PROMPT,
            &summary_messages,
            params.max_tokens.min(2048),
            None,
        )
        .await;
    let summary_text = match reply {
        Ok(result) => result.text(),
        Err(e) => {
            tracing::warn!(
                "[auto-compact] summarization failed ({} consecutive): {}. Falling back to trim.",
                metrics.compaction_failures,
                e
            );
            return trim_to_target(conversation, params, budget, total_tokens);
        }
    };
    metrics.compaction_failures = 0;

    // Replace old messages with the structured summary. Everything before
    // the recent window goes: the part too old for the input cap unread,
    // the rest as the summary.
    let mut dropped: Vec<Message> = conversation.drain(..split_at).collect();
    conversation.insert(0, summary_message(&summary_text));

    // [0: summary, plan (maybe), files (maybe), ...recent window]
    let plan_injected = inject_plan(conversation, params.active_plan, budget);
    let files_at = 1 + usize::from(plan_injected);
    let files_reinjected = inject_files(
        conversation,
        files_at,
        params.recently_accessed_files,
        budget,
    );
    let head = files_at + usize::from(files_reinjected > 0);

    // A summary that leaves the conversation near the budget would compact
    // again within a turn or two: trim the oldest kept messages now.
    let cut = trim_cut(conversation, head, trim_target(budget));
    dropped.extend(conversation.drain(head..cut));
    let post_trimmed = cut - head;
    archive_dropped(&dropped, params);

    let tokens_after = estimate_conversation_tokens(conversation);
    tracing::info!(
        "[auto-compact] compacted {} messages into structured summary ({} unread for the input cap), \
         post-trimmed {}. ~{} → ~{} tokens, {} files re-injected",
        split_at,
        summarize_from,
        post_trimmed,
        total_tokens,
        tokens_after,
        files_reinjected,
    );

    CompactionResult {
        compacted: true,
        tokens_before: total_tokens,
        tokens_after,
        messages_summarized: split_at,
        circuit_breaker_fired: false,
        files_reinjected,
    }
}

/// Re-inject the active plan right after the summary when it fits the
/// budget. The plan is the highest-priority re-injection — the pulse must
/// know what it's supposed to be doing after compaction. Returns whether it
/// went in.
fn inject_plan(conversation: &mut Vec<Message>, plan: Option<&str>, budget: usize) -> bool {
    let Some(plan) = plan else {
        return false;
    };
    let plan_msg = format!(
        "[Active plan — re-injected after compaction]\n\n{}\n\n[End active plan]",
        plan
    );
    let plan_tokens = plan_msg.len() / CHARS_PER_TOKEN;
    if estimate_conversation_tokens(conversation) + plan_tokens >= budget {
        return false;
    }
    conversation.insert(1, system_text(plan_msg));
    true
}

/// Re-inject recently accessed files at `at` when they fit the budget.
/// Returns how many files went in.
fn inject_files(
    conversation: &mut Vec<Message>,
    at: usize,
    recently_accessed_files: &[RecentFile],
    budget: usize,
) -> usize {
    let Some(file_content) = build_file_reinjection(recently_accessed_files) else {
        return 0;
    };
    let file_tokens = file_content.len() / CHARS_PER_TOKEN;
    // Only re-inject if it won't blow the budget
    let current_tokens = estimate_conversation_tokens(conversation);
    if current_tokens + file_tokens >= budget {
        tracing::info!(
            "[auto-compact] skipping file re-injection: would exceed budget ({} + {} > {})",
            current_tokens,
            file_tokens,
            budget
        );
        return 0;
    }
    conversation.insert(at.min(conversation.len()), system_text(file_content));
    recently_accessed_files.len().min(MAX_REINJECTION_FILES)
}

/// Archive and drop the oldest messages until the conversation is at or
/// under the trim target, keeping at least the last `MIN_KEPT_MESSAGES`. No
/// model call.
fn trim_to_target(
    conversation: &mut Vec<Message>,
    params: &CompactionParams<'_>,
    budget: usize,
    tokens_before: usize,
) -> CompactionResult {
    let dropped = trim_cut(conversation, 0, trim_target(budget));
    archive_dropped(&conversation[..dropped], params);
    conversation.drain(..dropped);
    let tokens_after = estimate_conversation_tokens(conversation);
    tracing::info!(
        "[auto-compact] trimmed {} messages. ~{} → ~{} tokens",
        dropped,
        tokens_before,
        tokens_after,
    );
    CompactionResult {
        compacted: true,
        tokens_before,
        tokens_after,
        messages_summarized: dropped,
        circuit_breaker_fired: false,
        files_reinjected: 0,
    }
}

/// What a trim drops to: `TRIM_TARGET_NUM / TRIM_TARGET_DEN` of the budget.
fn trim_target(budget: usize) -> usize {
    budget / TRIM_TARGET_DEN * TRIM_TARGET_NUM
}

/// The first index to keep when the oldest messages from `start` on go
/// until the conversation is at or under `target`, at least
/// `MIN_KEPT_MESSAGES` stay, and the kept part does not open on a tool
/// result. Messages before `start` stay; `start` means nothing goes.
fn trim_cut(conversation: &[Message], start: usize, target: usize) -> usize {
    let start = start.min(conversation.len());
    let last = conversation
        .len()
        .saturating_sub(MIN_KEPT_MESSAGES)
        .max(start);
    let mut tokens = estimate_conversation_tokens(conversation);
    let mut cut = start;
    while tokens > target && cut < last {
        tokens -= estimate_message_tokens(&conversation[cut]);
        cut += 1;
    }
    if cut == start {
        return start;
    }
    pair_safe_cut(conversation, cut, start, last)
}

/// `cut` moved forward (no further than `last`), or else back (no further
/// than `floor`), to the nearest message that carries no tool result, so
/// the part kept from there never holds a result whose tool call is gone.
/// `floor` when there is none: nothing goes.
fn pair_safe_cut(conversation: &[Message], cut: usize, floor: usize, last: usize) -> usize {
    (cut..=last)
        .chain((floor..cut).rev())
        .find(|&at| at == floor || !has_tool_result(&conversation[at]))
        .unwrap_or(floor)
}

/// Whether `msg` is, or contains, a tool result.
fn has_tool_result(msg: &Message) -> bool {
    match &msg.content {
        MessageContent::Text(_) => false,
        MessageContent::Blocks(blocks) => blocks
            .iter()
            .any(|block| matches!(block, ContentBlock::ToolResult { .. })),
    }
}

/// Archive messages that are leaving the conversation. A failed write is
/// logged; the messages are dropped either way.
fn archive_dropped(messages: &[Message], params: &CompactionParams<'_>) {
    if messages.is_empty() {
        return;
    }
    let meta = crate::session::ArchiveMeta {
        trigger: "compaction".to_string(),
        channel: params.channel.to_string(),
        pulse_name: params.pulse_name.to_string(),
        session_key: params.session_key.map(|s| s.to_string()),
    };
    if let Err(e) = crate::session::archive_conversation(params.root_dir, messages, &meta) {
        tracing::warn!("Failed to archive compacted messages: {}", e);
    }
}

/// The message that stands in for the summarized older messages.
fn summary_message(summary_text: &str) -> Message {
    system_text(format!(
        "[Structured context summary of earlier conversation]\n\n{}",
        summary_text
    ))
}

/// A system-sourced user message carrying `text`.
fn system_text(text: String) -> Message {
    Message {
        role: Role::User,
        content: MessageContent::Text(text),
        source: Some(MessageSource::System),
    }
}

#[cfg(test)]
mod tests {
    use super::super::tokens::MAX_REINJECTION_FILES;
    use super::*;

    /// Helper: create a simple text message.
    fn text_msg(role: Role, text: &str, source: Option<MessageSource>) -> Message {
        Message {
            role,
            content: MessageContent::Text(text.to_string()),
            source,
        }
    }

    // === SessionData micro_compact_savings field tests ===

    #[test]
    fn session_data_includes_micro_compact_savings() {
        let json = r#"{
            "key": "test:user",
            "channel": "test",
            "sender": "user",
            "messages": [],
            "created_at": "2026-03-31T00:00:00Z",
            "last_active": "2026-03-31T00:00:00Z",
            "message_count": 0
        }"#;
        let data: crate::session_store::SessionData = serde_json::from_str(json).unwrap();
        assert_eq!(data.compaction.micro_compact_savings, 0); // defaults to 0 for legacy
    }

    #[test]
    fn session_data_serializes_micro_compact_savings() {
        let json = r#"{
            "key": "test:user",
            "channel": "test",
            "sender": "user",
            "messages": [],
            "created_at": "2026-03-31T00:00:00Z",
            "last_active": "2026-03-31T00:00:00Z",
            "message_count": 0,
            "micro_compact_savings": 5000
        }"#;
        let data: crate::session_store::SessionData = serde_json::from_str(json).unwrap();
        assert_eq!(data.compaction.micro_compact_savings, 5000);
    }

    // === Phase 3: Structured AutoCompact (Tier 2) tests ===

    /// A provider whose every invoke fails.
    struct Unreachable;

    impl LmProvider for Unreachable {
        fn invoke(
            &self,
            _system_prompt: &str,
            _messages: &[Message],
            _max_tokens: u32,
            _tools: Option<&[serde_json::Value]>,
        ) -> pulse_system_types::llm::LlmResult<'_> {
            Box::pin(async { Err("offline".into()) })
        }

        fn name(&self) -> &str {
            "unreachable"
        }
    }

    async fn compact_on(
        conversation: &mut Vec<Message>,
        metrics: &mut CompactionMetrics,
        ledger: &HiddenCalls,
    ) -> CompactionResult {
        let root = tempfile::tempdir().unwrap();
        let policy = CompactionConfig::default();
        compact_if_needed(
            conversation,
            metrics,
            params(&Unreachable, root.path(), ledger, &policy, 1),
        )
        .await
    }

    /// A pass over `budget` with no plan or files.
    fn params<'a>(
        provider: &'a dyn LmProvider,
        root_dir: &'a Path,
        hidden_calls: &'a HiddenCalls,
        policy: &'a CompactionConfig,
        context_budget: usize,
    ) -> CompactionParams<'a> {
        CompactionParams {
            provider,
            context_budget,
            max_tokens: 1024,
            root_dir,
            pulse_name: "TestPulse",
            channel: "chat",
            session_key: None,
            recently_accessed_files: &[],
            active_plan: None,
            hidden_calls,
            policy,
        }
    }

    /// Answers every invoke with a short summary and keeps the request text
    /// it was sent, so a test can count calls and see the summary input.
    #[derive(Default)]
    struct Summarizer {
        requests: std::sync::Mutex<Vec<String>>,
    }

    impl Summarizer {
        fn calls(&self) -> usize {
            self.requests.lock().unwrap().len()
        }

        fn request(&self, n: usize) -> String {
            self.requests.lock().unwrap()[n].clone()
        }
    }

    impl LmProvider for Summarizer {
        fn invoke(
            &self,
            _system_prompt: &str,
            messages: &[Message],
            _max_tokens: u32,
            _tools: Option<&[serde_json::Value]>,
        ) -> pulse_system_types::llm::LlmResult<'_> {
            let request = messages
                .iter()
                .map(message_to_text)
                .collect::<Vec<_>>()
                .join("\n");
            self.requests.lock().unwrap().push(request);
            Box::pin(async {
                Ok(pulse_system_types::llm::LlmResponse {
                    content: vec![ContentBlock::Text {
                        text: "summary".to_string(),
                    }],
                    stop_reason: pulse_system_types::llm::StopReason::EndTurn,
                    model: "summarizer".to_string(),
                    input_tokens: Some(1),
                    output_tokens: Some(1),
                })
            })
        }

        fn name(&self) -> &str {
            "summarizer"
        }
    }

    /// `count` user messages `"{prefix} 00"`, `"{prefix} 01"`, ...
    fn numbered(prefix: &str, count: usize) -> Vec<Message> {
        (0..count)
            .map(|i| text_msg(Role::User, &format!("{prefix} {i:02}"), None))
            .collect()
    }

    fn texts(conversation: &[Message]) -> Vec<String> {
        conversation.iter().map(message_to_text).collect()
    }

    /// Every archive the pass wrote under `root`, as one string.
    fn archived(root: &Path) -> String {
        let dir = crate::session::conversations_dir(root);
        let Ok(entries) = std::fs::read_dir(dir) else {
            return String::new();
        };
        entries
            .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn trim_policy() -> CompactionConfig {
        toml::from_str("mode = \"trim\"\n").unwrap()
    }

    #[tokio::test]
    async fn trim_mode_reaches_budget_without_provider_call() {
        let root = tempfile::tempdir().unwrap();
        let ledger = HiddenCalls::default();
        let provider = Summarizer::default();
        let mut metrics = CompactionMetrics::default();
        let policy = trim_policy();
        let mut conversation = numbered("message", 40);
        let budget = 200;
        assert!(estimate_conversation_tokens(&conversation) > budget);

        let result = compact_if_needed(
            &mut conversation,
            &mut metrics,
            params(&provider, root.path(), &ledger, &policy, budget),
        )
        .await;

        assert!(result.compacted);
        assert!(!result.circuit_breaker_fired);
        assert!(estimate_conversation_tokens(&conversation) <= budget);
        assert_eq!(
            result.tokens_after,
            estimate_conversation_tokens(&conversation)
        );
        assert_eq!(result.messages_summarized, 40 - conversation.len());
        assert_eq!(texts(&conversation).last().unwrap(), "message 39");
        assert_eq!(provider.calls(), 0);
        assert_eq!(
            ledger.take(),
            crate::hidden_calls::HiddenCallCounts::default()
        );
        let archive = archived(root.path());
        assert!(
            archive.contains("message 00"),
            "the dropped part is archived"
        );
        assert!(!archive.contains("message 39"), "the kept part is not");
    }

    #[tokio::test]
    async fn trim_keeps_at_least_two_messages() {
        let root = tempfile::tempdir().unwrap();
        let ledger = HiddenCalls::default();
        let provider = Summarizer::default();
        let mut metrics = CompactionMetrics::default();
        let policy = trim_policy();
        let mut conversation = numbered("message", 40);

        let result = compact_if_needed(
            &mut conversation,
            &mut metrics,
            params(&provider, root.path(), &ledger, &policy, 1),
        )
        .await;

        assert!(result.compacted);
        assert_eq!(texts(&conversation), ["message 38", "message 39"]);
        assert!(
            result.tokens_after > 1,
            "two messages still exceed the budget"
        );
        assert_eq!(provider.calls(), 0);
    }

    #[tokio::test]
    async fn summary_cap_falls_back_to_trim() {
        let root = tempfile::tempdir().unwrap();
        let ledger = HiddenCalls::default();
        let provider = Summarizer::default();
        let mut metrics = CompactionMetrics::default();
        let policy = CompactionConfig {
            max_summaries_per_session: 1,
            ..CompactionConfig::default()
        };
        let budget = 500;
        let mut conversation = numbered("first", 40);

        let first = compact_if_needed(
            &mut conversation,
            &mut metrics,
            params(&provider, root.path(), &ledger, &policy, budget),
        )
        .await;
        assert!(first.compacted);
        assert_eq!(provider.calls(), 1);
        assert_eq!(ledger.take().compaction, 1);

        // The pass counted itself on the session; it overflows again.
        assert_eq!(metrics.compaction_count, 1);
        conversation.extend(numbered("second", 40));
        let second = compact_if_needed(
            &mut conversation,
            &mut metrics,
            params(&provider, root.path(), &ledger, &policy, budget),
        )
        .await;

        assert!(second.compacted);
        assert_eq!(provider.calls(), 1, "the capped overflow makes no call");
        assert_eq!(
            ledger.take(),
            crate::hidden_calls::HiddenCallCounts::default()
        );
        assert!(estimate_conversation_tokens(&conversation) <= budget);
        assert_eq!(texts(&conversation).last().unwrap(), "second 39");
    }

    #[tokio::test]
    async fn input_cap_keeps_the_newest() {
        let root = tempfile::tempdir().unwrap();
        let ledger = HiddenCalls::default();
        let provider = Summarizer::default();
        let mut metrics = CompactionMetrics::default();
        // Each older message renders as "User: older NN" plus a newline: 15
        // chars. 15 tokens are 60 chars, so the newest four fit.
        let policy = CompactionConfig {
            max_summary_input_tokens: 15,
            ..CompactionConfig::default()
        };
        let mut conversation = numbered("older", KEEP_RECENT);
        conversation.extend(numbered("recent", KEEP_RECENT));

        // The summary and the recent window (~475 tokens) fit the trim
        // target of a 640 budget, so no post-trim shortens the kept window.
        let result = compact_if_needed(
            &mut conversation,
            &mut metrics,
            params(&provider, root.path(), &ledger, &policy, 640),
        )
        .await;

        assert!(result.compacted);
        assert_eq!(provider.calls(), 1);
        let request = provider.request(0);
        for kept in ["older 16", "older 17", "older 18", "older 19"] {
            assert!(request.contains(kept), "{kept} is summarised: {request}");
        }
        for unread in ["older 00", "older 15"] {
            assert!(!request.contains(unread), "{unread} is not: {request}");
        }
        assert!(
            archived(root.path()).contains("older 00"),
            "an unread message is still archived"
        );
        let after = texts(&conversation);
        assert!(after[0].starts_with("[Structured context summary"));
        assert!(after.iter().all(|text| !text.starts_with("older")));
        assert_eq!(after.len(), 1 + KEEP_RECENT);
    }

    #[tokio::test]
    async fn no_input_cap_summarises_every_older_message() {
        let root = tempfile::tempdir().unwrap();
        let ledger = HiddenCalls::default();
        let provider = Summarizer::default();
        let mut metrics = CompactionMetrics::default();
        let policy = CompactionConfig {
            max_summary_input_tokens: 0,
            ..CompactionConfig::default()
        };
        let mut conversation = numbered("older", KEEP_RECENT);
        conversation.extend(numbered("recent", KEEP_RECENT));

        compact_if_needed(
            &mut conversation,
            &mut metrics,
            params(&provider, root.path(), &ledger, &policy, 500),
        )
        .await;

        let request = provider.request(0);
        assert!(request.contains("older 00"), "{request}");
        assert!(request.contains("older 19"), "{request}");
    }

    #[tokio::test]
    async fn nothing_within_the_input_cap_trims_without_a_call() {
        let root = tempfile::tempdir().unwrap();
        let ledger = HiddenCalls::default();
        let provider = Summarizer::default();
        let mut metrics = CompactionMetrics::default();
        let policy = CompactionConfig {
            max_summary_input_tokens: 1,
            ..CompactionConfig::default()
        };
        let mut conversation = numbered("message", 40);

        let result = compact_if_needed(
            &mut conversation,
            &mut metrics,
            params(&provider, root.path(), &ledger, &policy, 200),
        )
        .await;

        assert!(result.compacted);
        assert_eq!(provider.calls(), 0);
        assert_eq!(ledger.take().compaction, 0);
        assert!(estimate_conversation_tokens(&conversation) <= 200);
    }

    #[tokio::test]
    async fn post_trim_prevents_compaction_next_turn() {
        let root = tempfile::tempdir().unwrap();
        let ledger = HiddenCalls::default();
        let provider = Summarizer::default();
        let mut metrics = CompactionMetrics::default();
        let policy = CompactionConfig::default();
        let budget = 10_000;
        let mut conversation = numbered("older", KEEP_RECENT);
        conversation.extend((0..KEEP_RECENT).map(|i| {
            text_msg(
                Role::Assistant,
                &format!("recent {i:02} {}", "x".repeat(4000)),
                None,
            )
        }));
        let window: usize = conversation[KEEP_RECENT..]
            .iter()
            .map(estimate_message_tokens)
            .sum();
        assert!(window > budget, "the kept window alone is over budget");

        let first = compact_if_needed(
            &mut conversation,
            &mut metrics,
            params(&provider, root.path(), &ledger, &policy, budget),
        )
        .await;

        assert!(first.compacted);
        assert_eq!(provider.calls(), 1);
        assert!(estimate_conversation_tokens(&conversation) <= budget);
        assert!(conversation.len() > 1 + MIN_KEPT_MESSAGES);
        let after = texts(&conversation);
        assert!(after[0].starts_with("[Structured context summary"));
        assert!(after.last().unwrap().starts_with("recent 19"));
        assert!(
            archived(root.path()).contains("recent 00"),
            "a post-trimmed message is archived"
        );

        // Small turns bring the session back to the message trigger while
        // it stays within the budget the post-trim left room for.
        while conversation.len() < MIN_MESSAGES_FOR_COMPACTION {
            conversation.push(text_msg(Role::User, "ok", None));
        }
        assert!(estimate_conversation_tokens(&conversation) <= budget);
        let next = compact_if_needed(
            &mut conversation,
            &mut metrics,
            params(&provider, root.path(), &ledger, &policy, budget),
        )
        .await;

        assert!(!next.compacted);
        assert_eq!(provider.calls(), 1);
        assert_eq!(ledger.take().compaction, 1);
    }

    #[tokio::test]
    async fn post_trim_keeps_two_messages_after_the_summary() {
        let root = tempfile::tempdir().unwrap();
        let ledger = HiddenCalls::default();
        let provider = Summarizer::default();
        let mut metrics = CompactionMetrics::default();
        let policy = CompactionConfig::default();
        let mut conversation = numbered("message", 40);

        let result = compact_if_needed(
            &mut conversation,
            &mut metrics,
            params(&provider, root.path(), &ledger, &policy, 1),
        )
        .await;

        assert!(result.compacted);
        assert_eq!(provider.calls(), 1);
        let after = texts(&conversation);
        assert_eq!(after.len(), 1 + MIN_KEPT_MESSAGES);
        assert_eq!(after[1..], ["message 38", "message 39"]);
    }

    #[tokio::test]
    async fn an_open_breaker_trims_without_a_call() {
        let root = tempfile::tempdir().unwrap();
        let ledger = HiddenCalls::default();
        let provider = Summarizer::default();
        let mut metrics = CompactionMetrics::default();
        let policy = CompactionConfig::default();
        let mut conversation = numbered("message", 40);
        metrics.compaction_failures = COMPACTION_CIRCUIT_BREAKER_THRESHOLD;

        let result = compact_if_needed(
            &mut conversation,
            &mut metrics,
            params(&provider, root.path(), &ledger, &policy, 200),
        )
        .await;

        assert!(result.compacted);
        assert!(result.circuit_breaker_fired);
        assert_eq!(
            metrics.compaction_failures,
            COMPACTION_CIRCUIT_BREAKER_THRESHOLD
        );
        assert_eq!(metrics.compaction_count, 1);
        assert!(estimate_conversation_tokens(&conversation) <= 200);
        assert_eq!(provider.calls(), 0);
        assert_eq!(
            ledger.take(),
            crate::hidden_calls::HiddenCallCounts::default()
        );
    }

    #[tokio::test]
    async fn hidden_calls_count_one_per_summary_and_none_per_trim() {
        let root = tempfile::tempdir().unwrap();
        let ledger = HiddenCalls::default();
        let provider = Summarizer::default();
        let mut metrics = CompactionMetrics::default();
        let summary = CompactionConfig::default();
        let trim = trim_policy();

        let mut conversation = numbered("message", 40);
        let result = compact_if_needed(
            &mut conversation,
            &mut metrics,
            params(&provider, root.path(), &ledger, &summary, 200),
        )
        .await;
        assert!(result.compacted);
        assert_eq!(metrics.compaction_failures, 0);
        let counts = ledger.take();
        assert_eq!(counts.compaction, 1);
        assert_eq!(counts.total, 1);

        let mut conversation = numbered("message", 40);
        let result = compact_if_needed(
            &mut conversation,
            &mut metrics,
            params(&provider, root.path(), &ledger, &trim, 200),
        )
        .await;
        assert!(result.compacted);
        assert_eq!(
            ledger.take(),
            crate::hidden_calls::HiddenCallCounts::default()
        );
        assert_eq!(provider.calls(), 1);
    }

    #[tokio::test]
    async fn a_plan_that_does_not_fit_leaves_files_right_after_the_summary() {
        let root = tempfile::tempdir().unwrap();
        let ledger = HiddenCalls::default();
        let provider = Summarizer::default();
        let mut metrics = CompactionMetrics::default();
        let policy = CompactionConfig::default();
        let plan = "p".repeat(4000);
        let files = [RecentFile {
            path: "/src/lib.rs".to_string(),
            snippet: "pub fn lib() {}".to_string(),
            accessed_at: chrono::Utc::now(),
        }];
        let mut conversation = numbered("message", 40);

        let result = compact_if_needed(
            &mut conversation,
            &mut metrics,
            CompactionParams {
                active_plan: Some(&plan),
                recently_accessed_files: &files,
                ..params(&provider, root.path(), &ledger, &policy, 800)
            },
        )
        .await;

        assert_eq!(result.files_reinjected, 1);
        let after = texts(&conversation);
        assert!(after[0].starts_with("[Structured context summary"));
        assert!(
            after[1].starts_with("[Recently accessed files"),
            "{after:?}"
        );
        assert!(after.iter().all(|text| !text.starts_with("[Active plan")));
        assert_eq!(after.last().unwrap(), "message 39");
    }

    fn tool_use(id: &str) -> Message {
        Message {
            role: Role::Assistant,
            content: MessageContent::Blocks(vec![ContentBlock::ToolUse {
                id: id.to_string(),
                name: "file_read".to_string(),
                input: serde_json::json!({"path": "src/main.rs"}),
            }]),
            source: Some(MessageSource::Assistant),
        }
    }

    fn tool_result(id: &str) -> Message {
        Message {
            role: Role::User,
            content: MessageContent::Blocks(vec![ContentBlock::ToolResult {
                tool_use_id: id.to_string(),
                content: format!("result {id}"),
                is_error: None,
            }]),
            source: Some(MessageSource::ToolResult {
                tool_use_id: id.to_string(),
            }),
        }
    }

    /// `rounds` rounds of question, tool call, tool result, answer: the
    /// results sit at 2, 6, 10, ...
    fn tool_rounds(rounds: usize, filler: &str) -> Vec<Message> {
        (0..rounds)
            .flat_map(|i| {
                [
                    text_msg(Role::User, &format!("question {i:02}{filler}"), None),
                    tool_use(&format!("t{i:02}")),
                    tool_result(&format!("t{i:02}")),
                    text_msg(Role::Assistant, &format!("answer {i:02}{filler}"), None),
                ]
            })
            .collect()
    }

    /// Every tool result in `kept` answers a tool call also in `kept`.
    fn assert_no_orphan_results(kept: &[Message]) {
        let mut calls = std::collections::HashSet::new();
        for msg in kept {
            let MessageContent::Blocks(blocks) = &msg.content else {
                continue;
            };
            for block in blocks {
                match block {
                    ContentBlock::ToolUse { id, .. } => {
                        calls.insert(id.clone());
                    }
                    ContentBlock::ToolResult { tool_use_id, .. } => {
                        assert!(calls.contains(tool_use_id), "orphan {tool_use_id}");
                    }
                    ContentBlock::Text { .. } => {}
                }
            }
        }
    }

    /// The smallest budget whose trim target is at least `target`.
    fn budget_for_target(target: usize) -> usize {
        (target..).find(|&b| trim_target(b) >= target).unwrap()
    }

    /// Where a cut from `start` would land if it ignored tool pairs.
    fn naive_cut(conversation: &[Message], start: usize, target: usize) -> usize {
        let head = estimate_conversation_tokens(&conversation[..start]);
        (start..conversation.len())
            .find(|&at| head + estimate_conversation_tokens(&conversation[at..]) <= target)
            .unwrap()
    }

    /// How many conversation archives were written under `root`.
    fn archive_count(root: &Path) -> usize {
        std::fs::read_dir(crate::session::conversations_dir(root)).map_or(0, |entries| {
            entries
                .filter(|entry| entry.as_ref().unwrap().file_name() != "INDEX.md")
                .count()
        })
    }

    #[tokio::test]
    async fn trim_never_cuts_between_a_tool_call_and_its_result() {
        let root = tempfile::tempdir().unwrap();
        let ledger = HiddenCalls::default();
        let provider = Summarizer::default();
        let mut metrics = CompactionMetrics::default();
        let policy = trim_policy();
        let mut conversation = tool_rounds(10, "");
        // A cut that ignored tool pairs would keep from the result at 22 on.
        let budget = budget_for_target(estimate_conversation_tokens(&conversation[22..]));
        assert_eq!(naive_cut(&conversation, 0, trim_target(budget)), 22);
        assert!(has_tool_result(&conversation[22]));
        let expected = texts(&conversation[23..]);

        let result = compact_if_needed(
            &mut conversation,
            &mut metrics,
            params(&provider, root.path(), &ledger, &policy, budget),
        )
        .await;

        assert!(result.compacted);
        assert_eq!(texts(&conversation), expected, "the cut moved past it");
        assert_no_orphan_results(&conversation);
    }

    #[tokio::test]
    async fn post_trim_never_cuts_between_a_tool_call_and_its_result() {
        let root = tempfile::tempdir().unwrap();
        let ledger = HiddenCalls::default();
        let provider = Summarizer::default();
        let mut metrics = CompactionMetrics::default();
        let policy = CompactionConfig::default();
        let mut conversation = numbered("older", KEEP_RECENT);
        conversation.extend(tool_rounds(5, &" pad".repeat(100)));
        // After the summary: [summary, window...], the window's result at 6
        // now at 7. A post-trim that ignored tool pairs would keep from it.
        let mut after_summary = vec![summary_message("summary")];
        after_summary.extend_from_slice(&conversation[KEEP_RECENT..]);
        let budget = budget_for_target(
            estimate_message_tokens(&after_summary[0])
                + estimate_conversation_tokens(&after_summary[7..]),
        );
        assert_eq!(naive_cut(&after_summary, 1, trim_target(budget)), 7);
        assert!(has_tool_result(&after_summary[7]));
        assert!(estimate_conversation_tokens(&conversation) > budget);
        let expected = texts(&after_summary[8..]);

        let result = compact_if_needed(
            &mut conversation,
            &mut metrics,
            params(&provider, root.path(), &ledger, &policy, budget),
        )
        .await;

        assert!(result.compacted);
        assert_eq!(provider.calls(), 1);
        let after = texts(&conversation);
        assert!(after[0].starts_with("[Structured context summary"));
        assert_eq!(after[1..], expected[..], "the post-trim moved past it");
        assert_no_orphan_results(&conversation);
    }

    #[tokio::test]
    async fn the_summary_split_never_opens_on_a_tool_result() {
        let root = tempfile::tempdir().unwrap();
        let ledger = HiddenCalls::default();
        let provider = Summarizer::default();
        let mut metrics = CompactionMetrics::default();
        let policy = CompactionConfig::default();
        let mut conversation = tool_rounds(10, "");
        conversation.extend(numbered("tail", 2));
        let split = conversation.len() - KEEP_RECENT;
        assert!(has_tool_result(&conversation[split]), "the plain split");
        let expected = texts(&conversation[split + 1..]);
        let budget = 700;
        assert!(estimate_conversation_tokens(&conversation) > budget);

        let result = compact_if_needed(
            &mut conversation,
            &mut metrics,
            params(&provider, root.path(), &ledger, &policy, budget),
        )
        .await;

        assert!(result.compacted);
        assert!(
            provider.request(0).contains("result t05"),
            "the result went into the summary with its call"
        );
        let after = texts(&conversation);
        assert!(after[0].starts_with("[Structured context summary"));
        assert_eq!(after[1..], expected[..]);
        assert_no_orphan_results(&conversation);
    }

    #[tokio::test]
    async fn trim_steps_back_to_keep_a_tool_pair_whole() {
        let root = tempfile::tempdir().unwrap();
        let ledger = HiddenCalls::default();
        let provider = Summarizer::default();
        let mut metrics = CompactionMetrics::default();
        let policy = trim_policy();
        let mut conversation = numbered("message", 38);
        conversation.extend([
            tool_use("t99"),
            tool_result("t99"),
            text_msg(Role::Assistant, "done", None),
        ]);

        // The last two alone would open on the result: keep the call too.
        compact_if_needed(
            &mut conversation,
            &mut metrics,
            params(&provider, root.path(), &ledger, &policy, 1),
        )
        .await;

        assert_eq!(texts(&conversation), ["file_read", "result t99", "done"]);
        assert_no_orphan_results(&conversation);
    }

    #[tokio::test]
    async fn a_trim_leaves_room_for_the_next_turns() {
        let root = tempfile::tempdir().unwrap();
        let ledger = HiddenCalls::default();
        let provider = Summarizer::default();
        let mut metrics = CompactionMetrics::default();
        let policy = trim_policy();
        let budget = 150_000;
        let turn = |i: usize| {
            let role = if i.is_multiple_of(2) {
                Role::User
            } else {
                Role::Assistant
            };
            text_msg(role, &format!("turn {i:03} {}", "x".repeat(4000)), None)
        };
        let mut conversation: Vec<Message> = (0..150).map(turn).collect();
        assert!(estimate_conversation_tokens(&conversation) > budget);

        let first = compact_if_needed(
            &mut conversation,
            &mut metrics,
            params(&provider, root.path(), &ledger, &policy, budget),
        )
        .await;
        assert!(first.compacted);
        assert!(estimate_conversation_tokens(&conversation) <= trim_target(budget));
        assert_eq!(archive_count(root.path()), 1);

        conversation.extend([turn(150), turn(151)]);
        let second = compact_if_needed(
            &mut conversation,
            &mut metrics,
            params(&provider, root.path(), &ledger, &policy, budget),
        )
        .await;

        assert!(!second.compacted, "the next turn fits under the budget");
        assert_eq!(metrics.compaction_count, 1);
        assert_eq!(archive_count(root.path()), 1);
    }

    /// Never answers: its invoke stays pending until the pass is dropped.
    struct Silent;

    impl LmProvider for Silent {
        fn invoke(
            &self,
            _system_prompt: &str,
            _messages: &[Message],
            _max_tokens: u32,
            _tools: Option<&[serde_json::Value]>,
        ) -> pulse_system_types::llm::LlmResult<'_> {
            Box::pin(std::future::pending())
        }

        fn name(&self) -> &str {
            "silent"
        }
    }

    #[tokio::test]
    async fn a_cancelled_summary_still_counts_and_changes_nothing() {
        let root = tempfile::tempdir().unwrap();
        let ledger = HiddenCalls::default();
        let mut metrics = CompactionMetrics::default();
        let policy = CompactionConfig {
            max_summaries_per_session: 1,
            ..CompactionConfig::default()
        };
        let mut conversation = numbered("message", 40);
        let before = texts(&conversation);

        // A client that hangs up drops the turn at the summary call.
        let cut_short = tokio::time::timeout(
            std::time::Duration::from_millis(20),
            compact_if_needed(
                &mut conversation,
                &mut metrics,
                params(&Silent, root.path(), &ledger, &policy, 200),
            ),
        )
        .await;

        assert!(cut_short.is_err(), "the summary call never returned");
        assert_eq!(metrics.compaction_count, 1);
        assert_eq!(metrics.compaction_failures, 1);
        assert_eq!(texts(&conversation), before, "the trunk is untouched");
        assert_eq!(archive_count(root.path()), 0);
        assert_eq!(ledger.take().compaction, 1);

        // The next turn finds the cap used: it trims and makes no call.
        let provider = Summarizer::default();
        let next = compact_if_needed(
            &mut conversation,
            &mut metrics,
            params(&provider, root.path(), &ledger, &policy, 200),
        )
        .await;
        assert!(next.compacted);
        assert_eq!(provider.calls(), 0);
        assert_eq!(
            ledger.take(),
            crate::hidden_calls::HiddenCallCounts::default()
        );
        assert_eq!(archive_count(root.path()), 1);
    }

    #[tokio::test]
    async fn a_failed_summary_trims_to_the_target() {
        let root = tempfile::tempdir().unwrap();
        let ledger = HiddenCalls::default();
        let mut metrics = CompactionMetrics::default();
        let policy = CompactionConfig::default();
        let budget = 1_000;
        let mut conversation = numbered("older", KEEP_RECENT);
        conversation.extend((0..KEEP_RECENT).map(|i| {
            text_msg(
                Role::Assistant,
                &format!("recent {i:02} {}", "x".repeat(400)),
                None,
            )
        }));
        let window = estimate_conversation_tokens(&conversation[KEEP_RECENT..]);
        assert!(window > budget, "keeping the last 20 stays over budget");

        let result = compact_if_needed(
            &mut conversation,
            &mut metrics,
            params(&Unreachable, root.path(), &ledger, &policy, budget),
        )
        .await;

        assert!(result.compacted);
        assert_eq!(metrics.compaction_failures, 1);
        assert_eq!(metrics.compaction_count, 1);
        assert_eq!(ledger.take().compaction, 1);
        assert!(estimate_conversation_tokens(&conversation) <= trim_target(budget));
        assert!(texts(&conversation)
            .last()
            .unwrap()
            .starts_with("recent 19"));
        assert_eq!(archive_count(root.path()), 1, "one archive of the drop");
    }

    #[tokio::test]
    async fn a_pass_that_does_not_compact_leaves_the_session_counters() {
        let root = tempfile::tempdir().unwrap();
        let ledger = HiddenCalls::default();
        let provider = Summarizer::default();
        let mut metrics = CompactionMetrics {
            compaction_count: 5,
            compaction_failures: 2,
            ..CompactionMetrics::default()
        };
        let policy = CompactionConfig {
            max_summaries_per_session: 0,
            ..CompactionConfig::default()
        };

        // Too short to compact, then long enough but within the budget.
        for (messages, budget) in [(10, 100), (40, 10_000)] {
            let mut conversation = numbered("message", messages);
            let result = compact_if_needed(
                &mut conversation,
                &mut metrics,
                params(&provider, root.path(), &ledger, &policy, budget),
            )
            .await;
            assert!(!result.compacted);
        }

        assert_eq!(metrics.compaction_count, 5);
        assert_eq!(metrics.compaction_failures, 2, "the breaker count holds");
        assert_eq!(provider.calls(), 0);
    }

    #[tokio::test]
    async fn a_failed_summary_invoke_is_still_a_hidden_call() {
        let ledger = HiddenCalls::default();
        let mut conversation: Vec<Message> = (0..=MIN_MESSAGES_FOR_COMPACTION)
            .map(|i| text_msg(Role::User, &format!("message {i}"), None))
            .collect();

        let mut metrics = CompactionMetrics::default();
        let result = compact_on(&mut conversation, &mut metrics, &ledger).await;
        assert!(result.compacted);
        assert_eq!(metrics.compaction_failures, 1);
        assert_eq!(metrics.compaction_count, 1);
        assert_eq!(ledger.take().compaction, 1);
    }

    #[tokio::test]
    async fn no_summary_invoke_is_no_hidden_call() {
        let ledger = HiddenCalls::default();
        let mut conversation = vec![text_msg(Role::User, "short", None)];

        let result = compact_on(
            &mut conversation,
            &mut CompactionMetrics::default(),
            &ledger,
        )
        .await;
        assert!(!result.compacted);
        assert_eq!(
            ledger.take(),
            crate::hidden_calls::HiddenCallCounts::default()
        );
    }

    #[test]
    fn compaction_result_default_is_not_compacted() {
        let result = CompactionResult::default();
        assert!(!result.compacted);
        assert_eq!(result.tokens_before, 0);
        assert_eq!(result.tokens_after, 0);
        assert_eq!(result.messages_summarized, 0);
        assert!(!result.circuit_breaker_fired);
        assert_eq!(result.files_reinjected, 0);
    }

    #[test]
    fn structured_summary_prompt_includes_sections_instruction() {
        let messages = vec![
            text_msg(
                Role::User,
                "fix the login bug",
                Some(MessageSource::Human {
                    channel: "test".into(),
                    sender: "user".into(),
                }),
            ),
            text_msg(
                Role::Assistant,
                "I'll look at the auth module.",
                Some(MessageSource::Assistant),
            ),
        ];
        let prompt = build_structured_summary_prompt(&messages);
        assert!(
            prompt.contains("Summarize this conversation"),
            "Should contain summarization instruction"
        );
        assert!(
            prompt.contains("User: fix the login bug"),
            "Should contain user message"
        );
        assert!(
            prompt.contains("Assistant: I'll look at the auth module"),
            "Should contain assistant message"
        );
    }

    #[test]
    fn structured_summary_prompt_truncates_long_messages() {
        let long_message = "x".repeat(5000);
        let messages = vec![text_msg(Role::User, &long_message, None)];
        let prompt = build_structured_summary_prompt(&messages);
        // Should be truncated, not the full 5000-char string
        assert!(
            prompt.len() < 5000,
            "Long messages should be truncated in summary prompt"
        );
        assert!(
            prompt.contains("..."),
            "Truncated messages should have ... suffix"
        );
    }

    #[test]
    fn file_reinjection_empty_returns_none() {
        let files: Vec<RecentFile> = Vec::new();
        assert!(build_file_reinjection(&files).is_none());
    }

    #[test]
    fn file_reinjection_builds_content() {
        let files = vec![RecentFile {
            path: "/path/to/main.rs".to_string(),
            snippet: "fn main() { println!(\"hello\"); }".to_string(),
            accessed_at: chrono::Utc::now(),
        }];
        let content = build_file_reinjection(&files).unwrap();
        assert!(
            content.contains("[Recently accessed files"),
            "Should have header"
        );
        assert!(
            content.contains("/path/to/main.rs"),
            "Should contain file path"
        );
        assert!(content.contains("fn main()"), "Should contain snippet");
        assert!(
            content.contains("[End recently accessed files]"),
            "Should have footer"
        );
    }

    #[test]
    fn file_reinjection_caps_at_max_files() {
        let now = chrono::Utc::now();
        let files: Vec<RecentFile> = (0..10)
            .map(|i| RecentFile {
                path: format!("/path/to/file_{}.rs", i),
                snippet: format!("content {}", i),
                accessed_at: now + chrono::Duration::seconds(i as i64),
            })
            .collect();
        let content = build_file_reinjection(&files).unwrap();
        // Should only include MAX_REINJECTION_FILES (3) most recent files
        let file_count = content.matches("---").count() / 2; // Each file has "--- path ---"
        assert!(
            file_count <= MAX_REINJECTION_FILES,
            "Should cap at {} files, got {}",
            MAX_REINJECTION_FILES,
            file_count
        );
        // Most recent files (highest index) should be included
        assert!(
            content.contains("file_9.rs"),
            "Should include most recent file"
        );
    }

    #[test]
    fn file_reinjection_truncates_large_snippets() {
        let large_snippet = "x".repeat(100_000); // Way over 20K char cap
        let files = vec![RecentFile {
            path: "/path/to/huge.rs".to_string(),
            snippet: large_snippet,
            accessed_at: chrono::Utc::now(),
        }];
        let content = build_file_reinjection(&files).unwrap();
        assert!(content.len() < 100_000, "Should truncate large snippets");
        assert!(content.contains("truncated"), "Should indicate truncation");
    }

    #[test]
    fn extract_file_accesses_from_tool_blocks() {
        let messages = vec![
            // Assistant requests file_read
            Message {
                role: Role::Assistant,
                content: MessageContent::Blocks(vec![
                    ContentBlock::Text {
                        text: "Let me read that.".to_string(),
                    },
                    ContentBlock::ToolUse {
                        id: "t1".to_string(),
                        name: "file_read".to_string(),
                        input: serde_json::json!({"path": "src/main.rs"}),
                    },
                ]),
                source: Some(MessageSource::Assistant),
            },
            // Tool result
            Message {
                role: Role::User,
                content: MessageContent::Blocks(vec![ContentBlock::ToolResult {
                    tool_use_id: "t1".to_string(),
                    content: "fn main() {}".to_string(),
                    is_error: None,
                }]),
                source: Some(MessageSource::ToolResult {
                    tool_use_id: "t1".to_string(),
                }),
            },
        ];

        let accesses = extract_file_accesses(&messages);
        assert_eq!(accesses.len(), 1);
        assert_eq!(accesses[0].0, "src/main.rs");
        assert_eq!(accesses[0].1, "fn main() {}");
    }

    #[test]
    fn extract_file_accesses_skips_errors() {
        let messages = vec![
            Message {
                role: Role::Assistant,
                content: MessageContent::Blocks(vec![ContentBlock::ToolUse {
                    id: "t1".to_string(),
                    name: "file_read".to_string(),
                    input: serde_json::json!({"path": "nonexistent.rs"}),
                }]),
                source: Some(MessageSource::Assistant),
            },
            Message {
                role: Role::User,
                content: MessageContent::Blocks(vec![ContentBlock::ToolResult {
                    tool_use_id: "t1".to_string(),
                    content: "Error: file not found".to_string(),
                    is_error: Some(true),
                }]),
                source: Some(MessageSource::ToolResult {
                    tool_use_id: "t1".to_string(),
                }),
            },
        ];

        let accesses = extract_file_accesses(&messages);
        assert_eq!(accesses.len(), 0, "Should skip error results");
    }

    #[test]
    fn extract_file_accesses_skips_already_stripped() {
        let messages = vec![
            Message {
                role: Role::Assistant,
                content: MessageContent::Blocks(vec![ContentBlock::ToolUse {
                    id: "t1".to_string(),
                    name: "file_read".to_string(),
                    input: serde_json::json!({"path": "old.rs"}),
                }]),
                source: Some(MessageSource::Assistant),
            },
            Message {
                role: Role::User,
                content: MessageContent::Blocks(vec![ContentBlock::ToolResult {
                    tool_use_id: "t1".to_string(),
                    content: "[Tool output processed — 5000 bytes]".to_string(),
                    is_error: None,
                }]),
                source: Some(MessageSource::ToolResult {
                    tool_use_id: "t1".to_string(),
                }),
            },
        ];

        let accesses = extract_file_accesses(&messages);
        assert_eq!(
            accesses.len(),
            0,
            "Should skip already-stripped tool outputs"
        );
    }

    #[test]
    fn extract_file_accesses_captures_grep_tool() {
        let messages = vec![
            Message {
                role: Role::Assistant,
                content: MessageContent::Blocks(vec![ContentBlock::ToolUse {
                    id: "t1".to_string(),
                    name: "grep".to_string(),
                    input: serde_json::json!({"path": "src/lib.rs", "pattern": "struct"}),
                }]),
                source: Some(MessageSource::Assistant),
            },
            Message {
                role: Role::User,
                content: MessageContent::Blocks(vec![ContentBlock::ToolResult {
                    tool_use_id: "t1".to_string(),
                    content: "line 5: pub struct Foo {}".to_string(),
                    is_error: None,
                }]),
                source: Some(MessageSource::ToolResult {
                    tool_use_id: "t1".to_string(),
                }),
            },
        ];

        let accesses = extract_file_accesses(&messages);
        assert_eq!(accesses.len(), 1);
        assert_eq!(accesses[0].0, "src/lib.rs");
    }

    // === SessionData Phase 3 field tests ===

    #[test]
    fn session_data_phase3_fields_default_to_zero() {
        let json = r#"{
            "key": "test:user",
            "channel": "test",
            "sender": "user",
            "messages": [],
            "created_at": "2026-03-31T00:00:00Z",
            "last_active": "2026-03-31T00:00:00Z",
            "message_count": 0
        }"#;
        let data: crate::session_store::SessionData = serde_json::from_str(json).unwrap();
        assert_eq!(data.compaction.total_tokens_recovered_compact, 0);
        assert!(data.compaction.last_compaction_at.is_none());
        assert_eq!(data.compaction.compaction_failures, 0);
        assert!(data.compaction.recently_accessed_files.is_empty());
    }

    #[test]
    fn session_data_phase3_fields_roundtrip() {
        let json = r#"{
            "key": "test:user",
            "channel": "test",
            "sender": "user",
            "messages": [],
            "created_at": "2026-03-31T00:00:00Z",
            "last_active": "2026-03-31T00:00:00Z",
            "message_count": 0,
            "total_tokens_recovered_compact": 15000,
            "compaction_failures": 2,
            "recently_accessed_files": [
                {"path": "/tmp/test.rs", "snippet": "fn test() {}", "accessed_at": "2026-04-01T00:00:00Z"}
            ]
        }"#;
        let data: crate::session_store::SessionData = serde_json::from_str(json).unwrap();
        assert_eq!(data.compaction.total_tokens_recovered_compact, 15000);
        assert_eq!(data.compaction.compaction_failures, 2);
        assert_eq!(data.compaction.recently_accessed_files.len(), 1);
        assert_eq!(
            data.compaction.recently_accessed_files[0].path,
            "/tmp/test.rs"
        );
        assert_eq!(
            data.compaction.recently_accessed_files[0].snippet,
            "fn test() {}"
        );

        // Verify serialization roundtrip
        let serialized = serde_json::to_string(&data).unwrap();
        assert!(serialized.contains("total_tokens_recovered_compact"));
        assert!(serialized.contains("compaction_failures"));
        assert!(serialized.contains("recently_accessed_files"));
    }

    #[test]
    fn record_file_access_adds_new_file() {
        let mut data = make_session_data();
        data.record_file_access("/tmp/test.rs", "fn main() {}");
        assert_eq!(data.compaction.recently_accessed_files.len(), 1);
        assert_eq!(
            data.compaction.recently_accessed_files[0].path,
            "/tmp/test.rs"
        );
    }

    #[test]
    fn record_file_access_updates_existing_file() {
        let mut data = make_session_data();
        data.record_file_access("/tmp/test.rs", "old content");
        data.record_file_access("/tmp/test.rs", "new content");
        assert_eq!(data.compaction.recently_accessed_files.len(), 1);
        assert_eq!(
            data.compaction.recently_accessed_files[0].snippet,
            "new content"
        );
    }

    #[test]
    fn record_file_access_evicts_oldest_at_capacity() {
        let mut data = make_session_data();
        for i in 0..crate::session_store::MAX_RECENT_FILES {
            data.record_file_access(&format!("/file_{}.rs", i), &format!("content {}", i));
        }
        assert_eq!(
            data.compaction.recently_accessed_files.len(),
            crate::session_store::MAX_RECENT_FILES
        );

        // Add one more — should evict the oldest
        data.record_file_access("/new_file.rs", "new content");
        assert_eq!(
            data.compaction.recently_accessed_files.len(),
            crate::session_store::MAX_RECENT_FILES
        );
        assert!(
            data.compaction
                .recently_accessed_files
                .iter()
                .any(|f| f.path == "/new_file.rs"),
            "New file should be present"
        );
    }

    #[test]
    fn record_file_access_truncates_large_content() {
        let mut data = make_session_data();
        let large_content = "x".repeat(100_000);
        data.record_file_access("/big.rs", &large_content);
        assert!(
            data.compaction.recently_accessed_files[0].snippet.len()
                <= crate::session_store::MAX_REINJECTION_FILE_BYTES,
            "Snippet should be capped at MAX_REINJECTION_FILE_BYTES"
        );
    }

    /// Helper to create a minimal SessionData for testing.
    fn make_session_data() -> crate::session_store::SessionData {
        crate::session_store::SessionData {
            key: "test:user".to_string(),
            channel: "test".to_string(),
            sender: "user".to_string(),
            messages: Vec::new(),
            created_at: chrono::Utc::now(),
            last_active: chrono::Utc::now(),
            message_count: 0,
            wal: crate::session_store::WalState::default(),
            health: crate::session_store::HealthCounters::default(),
            compaction: crate::session_store::CompactionMetrics::default(),
            isolation_ephemeral_from: None,
            isolation_quarantine_from: None,
            quarantine: Vec::new(),
        }
    }

    // === Structured summary prompt content test ===

    #[test]
    fn structured_summary_system_prompt_has_required_sections() {
        // Verify the system prompt asks for all required sections
        assert!(
            STRUCTURED_SUMMARY_SYSTEM_PROMPT.contains("CURRENT TASK"),
            "Missing CURRENT TASK section"
        );
        assert!(
            STRUCTURED_SUMMARY_SYSTEM_PROMPT.contains("KEY DECISIONS"),
            "Missing KEY DECISIONS section"
        );
        assert!(
            STRUCTURED_SUMMARY_SYSTEM_PROMPT.contains("OPEN THREADS"),
            "Missing OPEN THREADS section"
        );
        assert!(
            STRUCTURED_SUMMARY_SYSTEM_PROMPT.contains("CONTEXT LOST"),
            "Missing CONTEXT LOST section"
        );
        assert!(
            STRUCTURED_SUMMARY_SYSTEM_PROMPT.contains("RELATIONAL CONTEXT"),
            "Missing RELATIONAL CONTEXT section"
        );
    }
}
