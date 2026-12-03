use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use tokio::sync::RwLock;
use wikibase::{entity_diff::*, mediawiki::api::Api, *};
use wikimisc::wikidata::Wikidata;

use crate::{
    error::{Error, Result},
    http_client::{http_client, USER_AGENT},
};

/// How many items a search returns: the API's default.
const SEARCH_LIMIT: usize = 10;

/// The process-wide Wikidata client, for read-only API calls over plain HTTP.
/// It uses the shared [`http_client`], so its calls share that connection
/// pool (its own 60 s per-request timeout still applies).
pub fn wikidata() -> &'static Wikidata {
    static WIKIDATA: OnceLock<Wikidata> = OnceLock::new();
    WIKIDATA.get_or_init(|| Wikidata::with_client(USER_AGENT, http_client().clone()))
}

#[async_trait]
pub trait WikidataInteraction {
    /// The items (Q-ids) a full-text search on the wiki of `mw_api` finds,
    /// best match first, at most [`SEARCH_LIMIT`].
    async fn search_wikibase(&self, query: &str, mw_api: Arc<RwLock<Api>>) -> Result<Vec<String>> {
        let mut wikidata = wikidata().clone();
        wikidata.set_api_url(mw_api.read().await.api_url());
        let items = wikidata.search_items(query, SEARCH_LIMIT).await?;
        Ok(items.iter().map(ToString::to_string).collect())
    }

    /// Creates a new Wikidata entity from `item`'s diff against an empty
    /// item. Returns `Ok(None)` if the diff is empty (nothing to write);
    /// `Err(_)` if the underlying API call fails so callers can mark the
    /// command failed instead of silently dropping the write.
    async fn create_item(&self, item: &Entity, mw_api: Arc<RwLock<Api>>) -> Result<Option<String>> {
        self.create_item_with_tags(item, mw_api, &[]).await
    }

    /// Like [`Self::create_item`], but applies the given change tags.
    /// The tag must already exist on the target wiki.
    async fn create_item_with_tags(
        &self,
        item: &Entity,
        mw_api: Arc<RwLock<Api>>,
        tags: &[String],
    ) -> Result<Option<String>> {
        let params = EntityDiffParams::all();
        let mut diff = EntityDiff::new(&Entity::new_empty_item(), item, &params);
        diff.set_edit_summary(Some("(automated edit by SourceMD)".to_string()));
        if diff.is_empty() {
            return Ok(None);
        }
        // `EntityDiff::apply_diff` needs `&mut Api` for the CSRF token. We
        // implement the POST locally so we can pass `tags`; upstream does
        // not expose tags on `apply_diff`.
        let new_json = {
            let mut mw_api = mw_api.write().await;
            apply_diff_with_tags(&mut mw_api, &diff, None, None, tags).await?
        };
        Ok(EntityDiff::get_entity_id(&new_json))
    }
}

/// Parameters for one `wbeditentity` call.
///
/// Kept separate from the HTTP call so the tag/id/new/summary wiring is
/// unit-testable without a MediaWiki server.
pub(crate) fn build_edit_params(
    diff_json: &str,
    summary: Option<&str>,
    entity_id: Option<&str>,
    baserevid: Option<u64>,
    tags: &[String],
    token: &str,
) -> HashMap<String, String> {
    let mut params = HashMap::from([
        ("action".to_string(), "wbeditentity".to_string()),
        ("data".to_string(), diff_json.to_string()),
        ("token".to_string(), token.to_string()),
        // Never let a session expire into an anonymous edit.
        ("assert".to_string(), "user".to_string()),
    ]);
    if let Some(summary) = summary {
        params.insert("summary".to_string(), summary.to_string());
    }
    match entity_id {
        Some(id) => {
            params.insert("id".to_string(), id.to_string());
            // MediaWiki rejects the edit if the item changed since this
            // revision, instead of silently merging into someone else's edit.
            if let Some(revid) = baserevid {
                params.insert("baserevid".to_string(), revid.to_string());
            }
        }
        None => {
            params.insert("new".to_string(), "item".to_string());
        }
    }
    if !tags.is_empty() {
        params.insert("tags".to_string(), tags.join("|"));
    }
    params
}

/// The current revision of `entity_id`, for `baserevid`.
///
/// Returns `None` when the API has no revision for the page (for example a
/// missing item); callers that are about to edit an existing item should
/// treat a query error as fatal and not write.
pub(crate) async fn latest_revision(api: &Api, entity_id: &str) -> Result<Option<u64>> {
    let params = HashMap::from([
        ("action".to_string(), "query".to_string()),
        ("prop".to_string(), "revisions".to_string()),
        ("titles".to_string(), entity_id.to_string()),
        ("rvprop".to_string(), "ids".to_string()),
        ("rvlimit".to_string(), "1".to_string()),
        ("format".to_string(), "json".to_string()),
    ]);
    let res = api.get_query_api_json(&params).await?;
    let revid = res["query"]["pages"]
        .as_object()
        .and_then(|pages| pages.values().next())
        .and_then(|page| page["revisions"].get(0))
        .and_then(|revision| revision["revid"].as_u64());
    Ok(revid)
}

/// Applies `diff` with change tags.
///
/// `entity_id` is `Some(q)` for an existing item and `None` for a new one.
/// The request asserts a logged-in user, so an expired session fails rather
/// than writing anonymously. This mirrors `EntityDiff::apply_diff` plus
/// `tags`; keep the success
/// parsing in sync with the upstream implementation.
pub(crate) async fn apply_diff_with_tags(
    mw_api: &mut Api,
    diff: &EntityDiff,
    entity_id: Option<&str>,
    baserevid: Option<u64>,
    tags: &[String],
) -> Result<serde_json::Value> {
    let json = diff.as_str().map_err(|e| {
        Error::Wikibase(WikibaseError::Diff(format!(
            "Failed to serialize diff: {e}"
        )))
    })?;
    let token = mw_api.get_edit_token().await?;
    let params = build_edit_params(
        &json,
        diff.edit_summary().as_deref(),
        entity_id,
        baserevid,
        tags,
        &token,
    );
    let res = mw_api.post_query_api_json(&params).await?;
    if res["success"].as_i64() == Some(1) {
        return Ok(match &res["entity"] {
            serde_json::Value::Null => res,
            entity => entity.clone(),
        });
    }
    Err(Error::Wikibase(WikibaseError::Diff(format!(
        "Failed to apply diff, result: {res:?}"
    ))))
}

#[cfg(test)]
mod tests {
    use wiremock::MockServer;

    use super::*;
    use crate::test_helpers::{add_search_mock, start_mediawiki_mock_server as start_mock_server};

    const SEARCH_Q46664291: &str = include_str!("../test_data/search_found_q46664291.json");
    const SEARCH_EMPTY: &str = include_str!("../test_data/search_empty.json");

    /// Bare trait implementor for unit-testing the default trait methods.
    struct DummyInteractor;
    impl WikidataInteraction for DummyInteractor {}

    async fn mock_api(mock_server: &MockServer) -> Arc<RwLock<Api>> {
        Arc::new(RwLock::new(Api::new(&mock_server.uri()).await.unwrap()))
    }

    #[tokio::test]
    async fn search_wikibase_returns_titles_when_search_has_hits() {
        let mock_server = start_mock_server().await;
        add_search_mock(
            &mock_server,
            "haswbstatement:P698=16116339",
            SEARCH_Q46664291,
        )
        .await;
        let api = mock_api(&mock_server).await;
        let d = DummyInteractor;
        let result = d
            .search_wikibase("haswbstatement:P698=16116339", api)
            .await
            .unwrap();
        assert_eq!(result, vec!["Q46664291".to_string()]);
    }

    #[tokio::test]
    async fn search_wikibase_returns_empty_vec_when_no_hits() {
        let mock_server = start_mock_server().await;
        add_search_mock(&mock_server, "haswbstatement:P698=missing", SEARCH_EMPTY).await;
        let api = mock_api(&mock_server).await;
        let d = DummyInteractor;
        let result = d
            .search_wikibase("haswbstatement:P698=missing", api)
            .await
            .unwrap();
        assert!(result.is_empty());
    }

    #[tokio::test]
    async fn create_item_returns_ok_none_for_empty_diff() {
        // Two identical empty items produce an empty diff, so create_item should
        // bail out early without performing any HTTP write — Ok(None), not Err.
        let mock_server = start_mock_server().await;
        let api = mock_api(&mock_server).await;
        let d = DummyInteractor;
        let empty = Entity::new_empty_item();
        let r = d.create_item(&empty, api).await;
        assert!(
            matches!(r, Ok(None)),
            "expected Ok(None), got {:?}",
            r.as_ref().err()
        );
    }

    #[test]
    fn edit_params_new_item_with_tags() {
        let params = build_edit_params(
            "{}",
            Some("test summary"),
            None,
            None,
            &["sourcemd".to_string(), "test".to_string()],
            "token",
        );
        assert_eq!(params["action"], "wbeditentity");
        assert_eq!(params["assert"], "user");
        assert_eq!(params["new"], "item");
        assert_eq!(params["tags"], "sourcemd|test");
        assert_eq!(params["summary"], "test summary");
        assert!(!params.contains_key("id"));
        assert!(!params.contains_key("baserevid"));
    }

    #[test]
    fn edit_params_existing_item_without_tags() {
        let params = build_edit_params("{}", None, Some("Q42"), None, &[], "token");
        assert_eq!(params["id"], "Q42");
        assert!(!params.contains_key("new"));
        assert!(!params.contains_key("tags"));
        assert!(!params.contains_key("summary"));
        assert!(!params.contains_key("baserevid"));
    }

    #[test]
    fn edit_params_existing_item_carries_baserevid() {
        let params = build_edit_params("{}", None, Some("Q42"), Some(123456), &[], "token");
        assert_eq!(params["baserevid"], "123456");
    }
}
