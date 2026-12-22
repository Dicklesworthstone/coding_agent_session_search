use coding_agent_search::search::query::{FieldMask, SearchClient, SearchFilters};
use coding_agent_search::search::tantivy::TantivyIndex;
use tempfile::TempDir;

mod util;

#[test]
fn search_client_caches_repeated_queries() {
    let dir = TempDir::new().unwrap();
    let mut index = TantivyIndex::open_or_create(dir.path()).unwrap();

    // Seed index
    let conv = util::ConversationFixtureBuilder::new("tester")
        .title("cache test")
        .source_path(dir.path().join("log.jsonl"))
        .base_ts(1000)
        .messages(1)
        .with_content(0, "unique_term_for_cache_test")
        .build_normalized();

    index.add_conversation(&conv).unwrap();
    index.commit().unwrap();

    let client = SearchClient::open(dir.path(), None)
        .unwrap()
        .expect("client");
    let filters = SearchFilters::default();

    // First search: Miss
    let hits1 = client
        .search("unique_term", filters.clone(), 1, 0, FieldMask::FULL)
        .unwrap();
    assert_eq!(hits1.len(), 1);

    let stats1 = client.cache_stats();
    assert_eq!(stats1.cache_hits, 0);
    // We expect a miss (and maybe a shortfall if it was partial, but here it's full search)
    // Actually, for prefix "unique_term", if we typed it...
    // The client.search() logic checks cache for "unique_term" first. It's empty. Miss.
    // Then it runs Tantivy. Then it puts result in cache.

    // Second search: Hit
    // We use limit 1 so the single cached result satisfies the requirement
    let hits2 = client
        .search("unique_term", filters.clone(), 1, 0, FieldMask::FULL)
        .unwrap();
    assert_eq!(hits2.len(), 1);

    let stats2 = client.cache_stats();
    assert!(
        stats2.cache_hits >= 1,
        "Should have at least 1 cache hit (stats: {stats2:?})"
    );
}

/// The best hit for a short query need not match a longer one, and even if it
/// does, a better hit may exist. Only the same query is answered from the cache.
#[test]
fn a_longer_query_is_not_answered_from_a_shorter_ones_cache() {
    let dir = TempDir::new().unwrap();
    let mut index = TantivyIndex::open_or_create(dir.path()).unwrap();
    for (name, content) in [("fruit", "apple banana"), ("kitchen", "appliance cherry")] {
        let conv = util::ConversationFixtureBuilder::new("tester")
            .title(name)
            .source_path(dir.path().join(format!("{name}.jsonl")))
            .base_ts(1000)
            .messages(1)
            .with_content(0, content)
            .build_normalized();
        index.add_conversation(&conv).unwrap();
    }
    index.commit().unwrap();

    let client = SearchClient::open(dir.path(), None)
        .unwrap()
        .expect("client");
    let search = |query: &str| {
        let hits = client
            .search(query, SearchFilters::default(), 1, 0, FieldMask::FULL)
            .unwrap();
        assert_eq!(hits.len(), 1, "one hit for {query}");
        hits[0].content.clone()
    };

    // The cache now holds one of the two messages for "app". Whichever it is,
    // one of the longer queries wants the other.
    let first = search("app");
    assert_eq!(search("apple"), "apple banana");
    assert_eq!(search("appli"), "appliance cherry");
    let stats = client.cache_stats();
    assert_eq!(stats.cache_hits, 0, "no query was repeated yet: {stats:?}");

    assert_eq!(search("app"), first);
    let stats = client.cache_stats();
    assert_eq!(stats.cache_hits, 1, "the repeated query: {stats:?}");
}
