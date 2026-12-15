//! Graph query tool — gives pulses the ability to search their knowledge graph.

use std::path::PathBuf;
use std::time::Duration;

use recall_echo::graph::GraphMemory;

use super::{Tool, ToolError, ToolResult};
use crate::graph_service::GraphHandle;

/// Longest a turn waits for the graph to answer a query: the request may sit
/// behind whole-archive ingests on the graph thread.
const QUERY_WAIT: Duration = Duration::from_secs(30);

pub struct GraphQueryTool {
    pulse_root: PathBuf,
    graph: GraphHandle,
}

impl GraphQueryTool {
    pub fn new(pulse_root: PathBuf, graph: GraphHandle) -> Self {
        Self { pulse_root, graph }
    }

    fn graph_dir(&self) -> PathBuf {
        self.pulse_root.join("memory").join("graph")
    }
}

impl Tool for GraphQueryTool {
    fn name(&self) -> &str {
        "graph_query"
    }

    fn description(&self) -> &str {
        "Search your knowledge graph for entities, relationships, and past conversations. \
        Modes: 'search' (semantic search), 'entity' (lookup by name), \
        'relationships' (find connections), 'episodes' (search conversation history), \
        'stats' (graph overview), 'pipeline' (pipeline document stats)."
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Search query or entity name (not needed for 'stats' or 'pipeline' modes)"
                },
                "mode": {
                    "type": "string",
                    "enum": ["search", "entity", "relationships", "episodes", "stats", "pipeline"],
                    "description": "Query mode: search (semantic), entity (by name), relationships (connections), episodes (conversations), stats (overview), pipeline (document stats)"
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum results to return (default: 10)"
                }
            },
            "required": ["mode"]
        })
    }

    fn execute(&self, input: serde_json::Value) -> ToolResult<'_> {
        let pulse_root = self.pulse_root.clone();
        let graph_dir = self.graph_dir();
        // Capture correlation_id from the task-local here: the query is
        // served on the graph thread, where it does not propagate. See
        // utility-feedback-loop-spec.md.
        let correlation_id = crate::task_context::current();

        Box::pin(async move {
            let mode = input["mode"]
                .as_str()
                .ok_or_else(|| ToolError::ExecutionFailed("Missing 'mode' parameter".into()))?;
            let mode = GraphQueryMode::parse(mode).map_err(ToolError::ExecutionFailed)?;

            let query = input["query"].as_str().unwrap_or("").to_string();
            let limit = usize::try_from(input["limit"].as_u64().unwrap_or(10)).unwrap_or(10);

            if !graph_dir.exists() {
                return Err(ToolError::NotFound(
                    "Knowledge graph not initialized. No graph/ directory found.".into(),
                ));
            }

            let (output, retrieved_ids) =
                tokio::time::timeout(QUERY_WAIT, self.graph.query(mode, query, limit))
                    .await
                    .map_err(|_| {
                        ToolError::ExecutionFailed(format!(
                            "the knowledge graph did not answer within {}s",
                            QUERY_WAIT.as_secs()
                        ))
                    })?
                    .map_err(|e| ToolError::ExecutionFailed(e.to_string()))?;
            // Emit retrieval manifest for the utility feedback loop.
            // Best-effort, no-op for non-retrieval modes (empty ids).
            // The write goes through `spawn_blocking` so it never
            // stalls the async runtime.
            // Shed while isolated: the retrieval manifest is a write
            // into archives/ — and the graph is a likely suspect.
            if !crate::server::isolation::is_active(&pulse_root) {
                crate::graph_feedback::emit_manifest(pulse_root, correlation_id, retrieved_ids)
                    .await;
            }
            Ok(output)
        })
    }
}

/// What a `graph_query` call asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GraphQueryMode {
    Search,
    Entity,
    Relationships,
    Episodes,
    Stats,
    Pipeline,
}

impl GraphQueryMode {
    pub fn parse(mode: &str) -> Result<Self, String> {
        match mode {
            "search" => Ok(Self::Search),
            "entity" => Ok(Self::Entity),
            "relationships" => Ok(Self::Relationships),
            "episodes" => Ok(Self::Episodes),
            "stats" => Ok(Self::Stats),
            "pipeline" => Ok(Self::Pipeline),
            other => Err(format!(
                "Unknown mode: '{}'. Valid: search, entity, relationships, episodes, stats, pipeline",
                other
            )),
        }
    }

    /// Whether the mode embeds the query text, so needs the embedding model.
    #[must_use]
    pub fn embeds(self) -> bool {
        matches!(self, Self::Search | Self::Episodes)
    }
}

/// Answer `mode` from an open store. Runs on the graph service's thread.
pub(crate) async fn run_mode(
    gm: &GraphMemory,
    mode: GraphQueryMode,
    query: &str,
    limit: usize,
) -> Result<(String, Vec<String>), String> {
    match mode {
        GraphQueryMode::Search => execute_search(gm, query, limit).await,
        GraphQueryMode::Entity => execute_entity_lookup(gm, query).await,
        GraphQueryMode::Relationships => execute_relationships(gm, query).await,
        GraphQueryMode::Episodes => execute_episode_search(gm, query, limit).await,
        GraphQueryMode::Stats => execute_stats(gm).await,
        GraphQueryMode::Pipeline => execute_pipeline_stats(gm).await,
    }
}

// ---------------------------------------------------------------------------
// Mode implementations
// ---------------------------------------------------------------------------
// Each helper returns (formatted_output, retrieved_entity_ids). The IDs are
// fed to graph_feedback::emit_manifest for the utility feedback loop. Modes
// that don't surface retrievable entities (stats, pipeline, relationships)
// return an empty Vec.

async fn execute_search(
    gm: &GraphMemory,
    query: &str,
    limit: usize,
) -> Result<(String, Vec<String>), String> {
    if query.is_empty() {
        return Err("'query' is required for search mode".into());
    }

    let results = gm
        .search(query, limit)
        .await
        .map_err(|e| format!("Search failed: {}", e))?;

    if results.is_empty() {
        return Ok((format!("No results found for: {}", query), Vec::new()));
    }

    let retrieved_ids: Vec<String> = results.iter().map(|r| r.entity.id_string()).collect();

    let mut output = format!("Found {} result(s) for \"{}\":\n\n", results.len(), query);
    for (i, r) in results.iter().enumerate() {
        output.push_str(&format!(
            "{}. **{}** ({})\n   {}\n   Score: {:.2}\n\n",
            i + 1,
            r.entity.name,
            r.entity.entity_type,
            r.entity.abstract_text,
            r.score,
        ));
    }
    Ok((output, retrieved_ids))
}

async fn execute_entity_lookup(
    gm: &GraphMemory,
    name: &str,
) -> Result<(String, Vec<String>), String> {
    if name.is_empty() {
        return Err("'query' (entity name) is required for entity mode".into());
    }

    let entity = gm
        .get_entity(name)
        .await
        .map_err(|e| format!("Lookup failed: {}", e))?;

    match entity {
        Some(e) => {
            let retrieved_ids = vec![e.id_string()];
            let mut output = format!(
                "**{}** ({})\n\nAbstract: {}\n\nOverview: {}\n",
                e.name, e.entity_type, e.abstract_text, e.overview,
            );
            if let Some(ref content) = e.content {
                let display = if content.len() > crate::utils::CONTENT_TRUNCATE_LEN {
                    format!(
                        "{}...",
                        crate::utils::safe_truncate(content, crate::utils::CONTENT_TRUNCATE_LEN)
                    )
                } else {
                    content.clone()
                };
                output.push_str(&format!("\nContent:\n{}\n", display));
            }
            if let Some(ref attrs) = e.attributes {
                output.push_str(&format!("\nAttributes: {}\n", attrs));
            }
            Ok((output, retrieved_ids))
        }
        None => Ok((format!("No entity found with name: {}", name), Vec::new())),
    }
}

async fn execute_relationships(
    gm: &GraphMemory,
    name: &str,
) -> Result<(String, Vec<String>), String> {
    if name.is_empty() {
        return Err("'query' (entity name) is required for relationships mode".into());
    }

    let rels = gm
        .get_relationships(name, recall_echo::graph::types::Direction::Both)
        .await
        .map_err(|e| format!("Relationship query failed: {}", e))?;

    if rels.is_empty() {
        return Ok((format!("No relationships found for: {}", name), Vec::new()));
    }

    let mut output = format!("{} relationship(s) for \"{}\":\n\n", rels.len(), name);
    for r in &rels {
        let from = serde_json::to_string(&r.from_id).unwrap_or_default();
        let to = serde_json::to_string(&r.to_id).unwrap_or_default();
        output.push_str(&format!("- {} —[{}]→ {}\n", from, r.rel_type, to,));
        if let Some(ref desc) = r.description {
            output.push_str(&format!("  {}\n", desc));
        }
    }
    // Relationships mode surfaces edges, not retrievable entity records.
    Ok((output, Vec::new()))
}

async fn execute_episode_search(
    gm: &GraphMemory,
    query: &str,
    limit: usize,
) -> Result<(String, Vec<String>), String> {
    if query.is_empty() {
        return Err("'query' is required for episodes mode".into());
    }

    let results = gm
        .search_episodes(query, limit)
        .await
        .map_err(|e| format!("Episode search failed: {}", e))?;

    if results.is_empty() {
        return Ok((format!("No episodes found matching: {}", query), Vec::new()));
    }

    let retrieved_ids: Vec<String> = results
        .iter()
        .map(|r| match &r.episode.id {
            serde_json::Value::String(s) => s.clone(),
            other => other.to_string(),
        })
        .collect();

    let mut output = format!(
        "Found {} episode(s) matching \"{}\":\n\n",
        results.len(),
        query
    );
    for (i, r) in results.iter().enumerate() {
        let log_info = r
            .episode
            .log_number
            .map(|n| format!(" (log #{})", n))
            .unwrap_or_default();
        output.push_str(&format!(
            "{}. Session: {}{}\n   {}\n   Score: {:.2}\n\n",
            i + 1,
            r.episode.session_id,
            log_info,
            r.episode.abstract_text,
            r.score,
        ));
    }
    Ok((output, retrieved_ids))
}

async fn execute_stats(gm: &GraphMemory) -> Result<(String, Vec<String>), String> {
    let stats = gm
        .stats()
        .await
        .map_err(|e| format!("Stats query failed: {}", e))?;

    let mut output = format!(
        "Knowledge Graph Overview:\n\n\
        Entities: {}\n\
        Relationships: {}\n\
        Episodes: {}\n\n",
        stats.entity_count, stats.relationship_count, stats.episode_count,
    );

    if !stats.entity_type_counts.is_empty() {
        output.push_str("Entity types:\n");
        let mut types: Vec<_> = stats.entity_type_counts.iter().collect();
        types.sort_by(|a, b| b.1.cmp(a.1));
        for (type_name, count) in types {
            output.push_str(&format!("  {}: {}\n", type_name, count));
        }
    }
    Ok((output, Vec::new()))
}

async fn execute_pipeline_stats(gm: &GraphMemory) -> Result<(String, Vec<String>), String> {
    let stats = gm
        .pipeline_stats(7)
        .await
        .map_err(|e| format!("Pipeline stats failed: {}", e))?;

    let mut output = format!(
        "Pipeline Graph Stats:\n\nTotal entities: {}\n",
        stats.total_entities
    );

    if let Some(ref last) = stats.last_movement {
        output.push_str(&format!("Last movement: {}\n", last));
    }

    if !stats.by_stage.is_empty() {
        output.push_str("\nBy stage:\n");
        for (stage, status_counts) in &stats.by_stage {
            let total: u64 = status_counts.values().sum();
            output.push_str(&format!("  {}: {} total", stage, total));
            let details: Vec<String> = status_counts
                .iter()
                .map(|(s, c)| format!("{}: {}", s, c))
                .collect();
            if !details.is_empty() {
                output.push_str(&format!(" ({})", details.join(", ")));
            }
            output.push('\n');
        }
    }

    if !stats.stale_thoughts.is_empty() {
        output.push_str(&format!(
            "\nStale thoughts ({}): ",
            stats.stale_thoughts.len()
        ));
        let names: Vec<&str> = stats
            .stale_thoughts
            .iter()
            .take(5)
            .map(|e| e.name.as_str())
            .collect();
        output.push_str(&names.join(", "));
        output.push('\n');
    }

    if !stats.stale_questions.is_empty() {
        output.push_str(&format!(
            "Stale questions ({}): ",
            stats.stale_questions.len()
        ));
        let names: Vec<&str> = stats
            .stale_questions
            .iter()
            .take(5)
            .map(|e| e.name.as_str())
            .collect();
        output.push_str(&names.join(", "));
        output.push('\n');
    }

    Ok((output, Vec::new()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_mode_in_the_schema_parses_and_only_the_semantic_ones_embed() {
        let embedding: Vec<&str> = [
            "search",
            "entity",
            "relationships",
            "episodes",
            "stats",
            "pipeline",
        ]
        .into_iter()
        .filter(|mode| GraphQueryMode::parse(mode).unwrap().embeds())
        .collect();
        assert_eq!(embedding, ["search", "episodes"]);
        assert!(GraphQueryMode::parse("Search")
            .unwrap_err()
            .contains("Unknown mode"));
    }

    #[tokio::test]
    async fn a_query_is_answered_by_the_graph_service() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("memory").join("graph")).unwrap();
        let (graph, fake) = crate::graph_service::testing::fake_graph();
        let tool = GraphQueryTool::new(dir.path().to_path_buf(), graph);

        tool.execute(serde_json::json!({"mode": "entity", "query": "Atlas"}))
            .await
            .unwrap();
        let unknown = tool.execute(serde_json::json!({"mode": "nope"})).await;

        assert_eq!(fake.calls(), ["query Entity Atlas"]);
        assert!(
            matches!(unknown, Err(ToolError::ExecutionFailed(e)) if e.contains("Unknown mode"))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_query_waits_for_the_graph_at_most_the_query_wait() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("memory").join("graph")).unwrap();
        let (graph, fake) = crate::graph_service::testing::fake_graph();
        fake.hold_stats();
        let held = tokio::spawn({
            let graph = graph.clone();
            async move { graph.stats().await }
        });
        fake.stats_started().await;
        let tool = GraphQueryTool::new(dir.path().to_path_buf(), graph);

        let waited = tool
            .execute(serde_json::json!({"mode": "entity", "query": "Atlas"}))
            .await;

        assert!(
            matches!(&waited, Err(ToolError::ExecutionFailed(e)) if e.contains("did not answer within 30s")),
            "{waited:?}"
        );
        fake.release();
        held.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_locked_store_is_explained_to_the_model() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("memory").join("graph")).unwrap();
        let (graph, fake) = crate::graph_service::testing::fake_graph();
        fake.fail_opens([crate::graph_service::StoreFailure::Locked]);
        let tool = GraphQueryTool::new(dir.path().to_path_buf(), graph);

        let answer = tool.execute(serde_json::json!({"mode": "stats"})).await;

        match answer {
            Err(ToolError::ExecutionFailed(told)) => {
                assert!(told.contains("recall-echo's CLI, MCP and hooks"), "{told}");
                assert!(told.contains("memory/.recall-echo.toml"), "{told}");
            }
            other => panic!("expected the lock explained, got {other:?}"),
        }
    }
}
