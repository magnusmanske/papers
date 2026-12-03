use std::{collections::HashMap, sync::Arc, time::SystemTime};

use wikibase::mediawiki::api::Api;

use crate::wikidata_interaction::WikidataInteraction;

const MAX_CACHE_SIZE_PER_PROPERTY: usize = 10000;

#[derive(Debug, Clone)]
struct WikidataStringValue {
    timestamp: SystemTime,
    key: Option<String>, // "Qxxx", or none
}

impl WikidataStringValue {
    pub fn new(key: Option<String>) -> Self {
        Self {
            key,
            timestamp: SystemTime::now(),
        }
    }

    pub fn key(&mut self) -> Option<String> {
        self.update_timestamp();
        self.key.to_owned()
    }

    pub fn timestamp(&self) -> SystemTime {
        self.timestamp
    }

    fn update_timestamp(&mut self) {
        self.timestamp = SystemTime::now();
    }
}

type WikidataStringHash = HashMap<String, WikidataStringValue>;

/// The result of looking up a property value in Wikidata.
///
/// "Not found" and "lookup failed" are deliberately distinct: callers must
/// not create a new item when the API was merely unavailable, and must not
/// pick an arbitrary item when the identifier is ambiguous.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lookup {
    /// Exactly one item matched.
    Unique(String),
    /// The search succeeded and returned no items.
    NotFound,
    /// Several items matched. For a unique identifier this is a data
    /// conflict, not a choice.
    Multiple(Vec<String>),
    /// The search itself failed. Do not cache, and do not create.
    Error(String),
}

impl Lookup {
    /// The item only if the lookup was unique.
    pub fn unique(self) -> Option<String> {
        match self {
            Lookup::Unique(q) => Some(q),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct WikidataStringCache {
    cache: Arc<tokio::sync::RwLock<HashMap<String, WikidataStringHash>>>,
    mw_api: Arc<tokio::sync::RwLock<Api>>,
    max_cache_size_per_property: usize,
}

impl WikidataInteraction for WikidataStringCache {}

impl WikidataStringCache {
    pub fn new(mw_api: Arc<tokio::sync::RwLock<Api>>) -> Self {
        Self {
            cache: Arc::new(tokio::sync::RwLock::new(HashMap::new())),
            mw_api,
            max_cache_size_per_property: MAX_CACHE_SIZE_PER_PROPERTY,
        }
    }

    /// Looks up an item ID for the property/key.
    ///
    /// Uses the cache when possible; otherwise searches Wikidata. Only
    /// `Unique` and `NotFound` results are cached. `Multiple` and `Error`
    /// are returned to the caller and never cached as a single item or as
    /// a negative result.
    pub async fn lookup(&self, property: &str, key: &str) -> Lookup {
        let key = self.fix_key(key);
        self.ensure_property(property).await;

        let cached = {
            let mut cache = self.cache.write().await;
            cache.get_mut(property).and_then(|hash| {
                hash.get_mut(&key).map(|value| {
                    value.update_timestamp();
                    value.key()
                })
            })
        };
        if let Some(key) = cached {
            return match key {
                Some(q) => Lookup::Unique(q),
                None => Lookup::NotFound,
            };
        }
        self.search(property, &key).await
    }

    /// Set the key/q tuple for a property
    pub async fn set(&self, property: &str, key: &str, q: Option<String>) {
        let key = self.fix_key(key);
        self.ensure_property(property).await;
        self.cache
            .write()
            .await
            .get_mut(property)
            .expect("wikidata_string_cache::set: property not found")
            .insert(key, WikidataStringValue::new(q));
        self.prune_property(property).await;
    }

    /// Convenience wrapper for ISSN → journal item.
    pub async fn issn2q(&self, issn: &str) -> Lookup {
        self.lookup("P236", issn).await
    }

    fn fix_key(&self, key: &str) -> String {
        key.trim().to_lowercase()
    }

    async fn property_needs_pruning(&self, property: &str) -> bool {
        match self.cache.read().await.get(&property.to_string()) {
            Some(hash) => hash.len() >= self.max_cache_size_per_property,
            None => false,
        }
    }

    async fn prune_property(&self, property: &str) {
        if !self.property_needs_pruning(property).await {
            return;
        }
        let mut cache = self.cache.write().await;
        let data = match cache.get_mut(&property.to_string()) {
            Some(data) => data,
            None => return,
        };

        // Do prune
        tracing::info!(property, "pruning cache property");
        let mut times: Vec<SystemTime> = data.values().map(|v| v.timestamp()).collect();
        if times.is_empty() {
            return;
        }
        // TODO: CPU work — sort+retain run while holding async write lock;
        // refactor to release the lock before sorting if this becomes a bottleneck
        times.sort();
        // Remove older half of cache
        let half_time = times[times.len() / 2];
        data.retain(|_k, v| v.timestamp() >= half_time);
        tracing::info!(property, remaining = data.len(), "pruned cache property");
    }

    /// Checks if a property has a key-value hash in the cache
    async fn has_property(&self, property: &str) -> bool {
        self.cache.read().await.get(&property.to_string()).is_some()
    }

    /// Creates a new cache for a specific property
    async fn ensure_property(&self, property: &str) {
        if !self.has_property(property).await {
            self.cache
                .write()
                .await
                .insert(property.to_string(), HashMap::new());
        }
    }

    /// Searches for items with a specific property/key.
    ///
    /// A successful zero/one result is cached. A multiple result is a data
    /// conflict and is not cached; an API error is not cached either, so a
    /// later call can retry instead of creating a duplicate item.
    async fn search(&self, property: &str, key: &str) -> Lookup {
        match self
            .search_wikibase(
                &format!("haswbstatement:{}={}", property, key),
                self.mw_api.clone(),
            )
            .await
        {
            Ok(mut items) => {
                items.sort();
                items.dedup();
                match items.len() {
                    0 => {
                        self.set(property, key, None).await;
                        Lookup::NotFound
                    }
                    1 => {
                        let q = items.remove(0);
                        self.set(property, key, Some(q.clone())).await;
                        Lookup::Unique(q)
                    }
                    _ => {
                        tracing::warn!(
                            property,
                            key,
                            candidates = ?items,
                            "identifier lookup returned multiple items; refusing to pick one"
                        );
                        Lookup::Multiple(items)
                    }
                }
            }
            Err(e) => {
                tracing::warn!(property, key, error = %e, "identifier lookup failed");
                Lookup::Error(e.to_string())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{thread, time::Duration};

    use wikibase::mediawiki::api::Api;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::test_helpers::{add_search_mock, start_mediawiki_mock_server as start_mock_server};

    const SEARCH_Q46664291: &str = include_str!("../test_data/search_found_q46664291.json");
    const SEARCH_Q15757256: &str = include_str!("../test_data/search_found_q15757256.json");
    const SEARCH_EMPTY: &str = include_str!("../test_data/search_empty.json");
    const SEARCH_MULTIPLE: &str =
        r#"{"batchcomplete":"","query":{"search":[{"title":"Q1"},{"title":"Q2"}]}}"#;

    /// Creates an `Api` connected to the mock server.
    async fn mock_api(mock_server: &MockServer) -> Arc<tokio::sync::RwLock<Api>> {
        Arc::new(tokio::sync::RwLock::new(
            Api::new(&mock_server.uri()).await.unwrap(),
        ))
    }

    #[test]
    fn wsv_new() {
        assert_eq!(
            WikidataStringValue::new(Some("foobar".to_string())).key(),
            Some("foobar".to_string())
        );
    }

    #[test]
    fn wsv_timestamp() {
        let mut wsv = WikidataStringValue::new(Some("foobar".to_string()));
        let ts1 = wsv.timestamp();
        thread::sleep(Duration::from_millis(100));
        let _tmp = wsv.key();
        let ts2 = wsv.timestamp();
        assert_ne!(ts1, ts2);
    }

    #[tokio::test]
    async fn fix_key() {
        let mock_server = start_mock_server().await;
        let wsc = WikidataStringCache::new(mock_api(&mock_server).await);
        assert_eq!(wsc.fix_key(" fOoBAr  "), "foobar".to_string());
    }

    #[tokio::test]
    async fn ensure_property() {
        let mock_server = start_mock_server().await;
        let wsc = WikidataStringCache::new(mock_api(&mock_server).await);
        assert!(!wsc.cache.read().await.contains_key("P123"));
        wsc.ensure_property("P123").await;
        assert!(wsc.cache.read().await.contains_key("P123"));
    }

    #[tokio::test]
    async fn search() {
        let mock_server = start_mock_server().await;
        add_search_mock(
            &mock_server,
            "haswbstatement:P698=16116339",
            SEARCH_Q46664291,
        )
        .await;
        add_search_mock(
            &mock_server,
            "haswbstatement:P698=not_a_valid_id",
            SEARCH_EMPTY,
        )
        .await;
        let wsc = WikidataStringCache::new(mock_api(&mock_server).await);
        assert_eq!(
            wsc.search("P698", "16116339").await,
            Lookup::Unique("Q46664291".to_string())
        );
        assert_eq!(wsc.search("P698", "not_a_valid_id").await, Lookup::NotFound);
    }

    #[tokio::test]
    async fn search_multiple_is_not_cached() {
        let mock_server = start_mock_server().await;
        add_search_mock(
            &mock_server,
            "haswbstatement:P236=0000-0000",
            SEARCH_MULTIPLE,
        )
        .await;
        let wsc = WikidataStringCache::new(mock_api(&mock_server).await);
        assert_eq!(
            wsc.lookup("P236", "0000-0000").await,
            Lookup::Multiple(vec!["Q1".to_string(), "Q2".to_string()])
        );
        assert!(
            !wsc.cache
                .read()
                .await
                .get("P236")
                .unwrap()
                .contains_key("0000-0000"),
            "a multiple result must not be cached as a single item"
        );
    }

    #[tokio::test]
    async fn search_error_is_not_cached() {
        let mock_server = start_mock_server().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500))
            .expect(1..)
            .mount(&mock_server)
            .await;
        let wsc = WikidataStringCache::new(mock_api(&mock_server).await);
        assert!(matches!(
            wsc.lookup("P236", "0000-0000").await,
            Lookup::Error(_)
        ));
        assert!(
            !wsc.cache
                .read()
                .await
                .get("P236")
                .unwrap()
                .contains_key("0000-0000"),
            "an API error must not be cached as not-found"
        );
    }

    #[tokio::test]
    async fn lookup_set() {
        let mock_server = start_mock_server().await;
        add_search_mock(
            &mock_server,
            "haswbstatement:P698=16116339",
            SEARCH_Q46664291,
        )
        .await;
        add_search_mock(
            &mock_server,
            "haswbstatement:P698=not_a_valid_id",
            SEARCH_EMPTY,
        )
        .await;
        let wsc = WikidataStringCache::new(mock_api(&mock_server).await);
        assert_eq!(
            wsc.lookup("P698", "16116339").await,
            Lookup::Unique("Q46664291".to_string())
        );
        assert_eq!(wsc.lookup("P698", "not_a_valid_id").await, Lookup::NotFound);
        wsc.set("P698", "16116339", Some("foobar".to_string()))
            .await;
        assert_eq!(
            wsc.lookup("P698", "16116339").await,
            Lookup::Unique("foobar".to_string())
        );
        wsc.set("P698", "16116339", None).await;
        assert_eq!(wsc.lookup("P698", "16116339").await, Lookup::NotFound);
    }

    #[tokio::test]
    async fn issn2q() {
        let mock_server = start_mock_server().await;
        add_search_mock(
            &mock_server,
            "haswbstatement:P236=1351-5101",
            SEARCH_Q15757256,
        )
        .await;
        add_search_mock(
            &mock_server,
            "haswbstatement:P236=nope-di-dope",
            SEARCH_EMPTY,
        )
        .await;
        let wsc = WikidataStringCache::new(mock_api(&mock_server).await);
        assert_eq!(
            wsc.issn2q("1351-5101").await,
            Lookup::Unique("Q15757256".to_string())
        );
        assert_eq!(wsc.issn2q("nope-di-dope").await, Lookup::NotFound);
    }

    #[tokio::test]
    async fn prune() {
        let mock_server = start_mock_server().await;
        let mut wsc = WikidataStringCache::new(mock_api(&mock_server).await);
        for num in 1..10 {
            wsc.set(
                "P123",
                &format!("Key #{}", num),
                Some(format!("Value #{}", num)),
            )
            .await;
            // tokio::time::sleep yields to the runtime instead of blocking the
            // worker thread (which thread::sleep would do inside a tokio::test).
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        wsc.max_cache_size_per_property = 5;
        wsc.prune_property("P123").await;
        assert_eq!(wsc.cache.read().await.get("P123").unwrap().len(), 5);
    }

    #[tokio::test]
    async fn property_needs_pruning() {
        let mock_server = start_mock_server().await;
        let mut wsc = WikidataStringCache::new(mock_api(&mock_server).await);
        assert!(!wsc.property_needs_pruning("P123").await);
        for num in 1..10 {
            wsc.set(
                "P123",
                &format!("Key #{}", num),
                Some(format!("Value #{}", num)),
            )
            .await;
        }
        wsc.max_cache_size_per_property = 5;
        assert!(wsc.property_needs_pruning("P123").await);
    }

    #[tokio::test]
    async fn prune_empty_property() {
        let mock_server = start_mock_server().await;
        let mut wsc = WikidataStringCache::new(mock_api(&mock_server).await);
        wsc.max_cache_size_per_property = 0; // Force pruning to trigger
        wsc.ensure_property("P999").await;
        // This should not panic even though the property has zero entries
        wsc.prune_property("P999").await;
        assert_eq!(wsc.cache.read().await.get("P999").unwrap().len(), 0);
    }

    #[tokio::test]
    async fn has_property() {
        let mock_server = start_mock_server().await;
        let wsc = WikidataStringCache::new(mock_api(&mock_server).await);
        assert!(!wsc.has_property("P123").await);
        wsc.ensure_property("P123").await;
        assert!(wsc.has_property("P123").await);
    }

    #[tokio::test]
    async fn search_wikibase() {
        let mock_server = start_mock_server().await;
        add_search_mock(
            &mock_server,
            "haswbstatement:P698=16116339",
            SEARCH_Q46664291,
        )
        .await;
        add_search_mock(
            &mock_server,
            "haswbstatement:P698=not_a_valid_id",
            SEARCH_EMPTY,
        )
        .await;
        let api = mock_api(&mock_server).await;
        let wsc = WikidataStringCache::new(api.clone());
        assert_eq!(
            wsc.search_wikibase("haswbstatement:P698=16116339", api.clone())
                .await
                .unwrap(),
            vec!["Q46664291".to_string()]
        );
        assert_eq!(
            wsc.search_wikibase("haswbstatement:P698=not_a_valid_id", api.clone())
                .await
                .unwrap()
                .len(),
            0
        );
    }
}
