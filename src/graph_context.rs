//! Graph context — cached stats for prompt awareness + future async retrieval.
//!
//! The prompt builder runs in a sync (spawn_blocking) context and cannot do async
//! graph queries. Instead, we cache graph stats to a JSON file during the async
//! boot sequence, then read the cached file synchronously in the prompt builder.

use std::path::Path;

use crate::graph_service::GraphHandle;

const STATS_CACHE_FILE: &str = "memory/graph/stats-cache.json";

/// Cache graph stats to a JSON file. Called during async boot sequence.
pub async fn cache_graph_stats(graph: &GraphHandle, root_dir: &Path) {
    match graph.stats().await {
        Ok(stats) => {
            let cache = serde_json::json!({
                "entity_count": stats.entities,
                "relationship_count": stats.relationships,
                "episode_count": stats.episodes,
            });
            let cache_path = root_dir.join(STATS_CACHE_FILE);
            if let Err(e) = std::fs::write(&cache_path, cache.to_string()) {
                tracing::warn!("Failed to cache graph stats: {e}");
            }
        }
        Err(e) if e.is_reported() => tracing::debug!("graph stats not cached: {e}"),
        Err(e) => tracing::warn!("Failed to query graph stats: {e}"),
    }
}

/// Read cached graph stats synchronously. Returns a formatted awareness hint
/// for the system prompt, or None if stats aren't available.
///
/// `query_tool` says whether the pulse can call the in-process `graph_query`
/// tool; only then is it told to use it.
pub fn graph_awareness_hint(root_dir: &Path, query_tool: bool) -> Option<String> {
    let cache_path = root_dir.join(STATS_CACHE_FILE);
    let content = std::fs::read_to_string(&cache_path).ok()?;
    let stats: serde_json::Value = serde_json::from_str(&content).ok()?;

    let entities = stats["entity_count"].as_u64().unwrap_or(0);
    let relationships = stats["relationship_count"].as_u64().unwrap_or(0);
    let episodes = stats["episode_count"].as_u64().unwrap_or(0);

    if entities == 0 && episodes == 0 {
        return None;
    }

    let counts = format!(
        "Your knowledge graph contains {entities} entities, {relationships} relationships, \
        and {episodes} conversation episodes."
    );
    if !query_tool {
        return Some(format!("<graph-awareness>\n{counts}\n</graph-awareness>"));
    }
    Some(format!(
        "<graph-awareness>\n\
        {counts} Use the graph_query tool when:\n\
        - You need to recall past conversations or decisions\n\
        - You want relationships between people, projects, or concepts\n\
        - You're looking for specific knowledge on a topic\n\
        Available modes: search, entity, relationships, episodes, stats, pipeline\n\
        </graph-awareness>"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph_service::testing::fake_graph;
    use crate::graph_service::StoreFailure;

    fn pulse_root() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("memory").join("graph")).unwrap();
        dir
    }

    #[tokio::test]
    async fn stats_are_cached_through_the_graph_service() {
        let root = pulse_root();
        let (graph, fake) = fake_graph();

        cache_graph_stats(&graph, root.path()).await;

        assert_eq!(fake.calls(), ["stats"]);
        let cached: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(root.path().join(STATS_CACHE_FILE)).unwrap(),
        )
        .unwrap();
        assert_eq!(cached["episode_count"], 0);
        assert_eq!(cached["entity_count"], 0);
    }

    #[tokio::test]
    async fn an_unavailable_store_leaves_no_cache() {
        let root = pulse_root();
        let (graph, fake) = fake_graph();
        fake.fail_opens([StoreFailure::Locked]);

        cache_graph_stats(&graph, root.path()).await;

        assert!(!root.path().join(STATS_CACHE_FILE).exists());
    }
}
