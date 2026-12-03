//! DOI proxy checks.
//!
//! A DOI can be deprecated and redirect to a different canonical DOI. Before
//! creating a new item we ask `doi.org` where the DOI goes and refuse a
//! redirect to another DOI. Publisher redirects are normal and are not
//! treated as a canonicalisation.

use std::sync::OnceLock;
use std::time::Duration;

use reqwest::header::LOCATION;
use reqwest::redirect::Policy;
use reqwest::{Client, Url};

use crate::http_client::USER_AGENT;

const DEFAULT_DOI_BASE: &str = "https://doi.org/";
const TIMEOUT: Duration = Duration::from_secs(15);

/// What the DOI proxy says about a DOI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DoiResolution {
    /// The DOI resolves to itself, to a publisher, or is not redirecting.
    NotRedirected,
    /// The DOI redirects to another DOI.
    Redirected(String),
    /// The proxy could not be queried. Callers must treat this as "unknown",
    /// not as "not redirected".
    Unavailable(String),
}

/// Returns the canonical DOI if `doi` redirects to a different DOI.
///
/// `base_url` is normally [`DEFAULT_DOI_BASE`]; tests point it at a local
/// mock. Only redirects whose target is another `doi.org`/`dx.doi.org`
/// DOI are considered canonicalisations; a redirect to a publisher page is
/// ordinary DOI resolution.
pub async fn canonical_doi_redirect(doi: &str, base_url: &str) -> DoiResolution {
    let Some(client) = doi_client() else {
        return DoiResolution::Unavailable("could not build HTTP client".to_string());
    };
    let mut url = match Url::parse(base_url) {
        Ok(url) => url,
        Err(e) => return DoiResolution::Unavailable(format!("invalid DOI base URL: {e}")),
    };
    url.set_path(&format!("/{doi}"));
    let response = match client.get(url.clone()).send().await {
        Ok(response) => response,
        Err(e) => return DoiResolution::Unavailable(e.to_string()),
    };

    if !response.status().is_redirection() {
        return if response.status().is_success() {
            DoiResolution::NotRedirected
        } else {
            DoiResolution::Unavailable(format!("DOI proxy returned {}", response.status()))
        };
    }

    let Some(location) = response.headers().get(LOCATION) else {
        return DoiResolution::Unavailable("redirect without a Location header".to_string());
    };
    let Ok(location) = location.to_str() else {
        return DoiResolution::Unavailable("redirect Location is not valid text".to_string());
    };
    let target = match url.join(location) {
        Ok(target) => target,
        Err(e) => return DoiResolution::Unavailable(format!("invalid redirect target: {e}")),
    };

    if !target
        .host_str()
        .is_some_and(|host| matches!(host, "doi.org" | "www.doi.org" | "dx.doi.org"))
    {
        return DoiResolution::NotRedirected;
    }
    let target_doi = target.path().trim_start_matches('/');
    if !target_doi.starts_with("10.") {
        return DoiResolution::NotRedirected;
    }
    if target_doi.eq_ignore_ascii_case(doi) {
        DoiResolution::NotRedirected
    } else {
        DoiResolution::Redirected(target_doi.to_uppercase())
    }
}

fn doi_client() -> Option<&'static Client> {
    static CLIENT: OnceLock<Option<Client>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            Client::builder()
                .user_agent(USER_AGENT)
                .redirect(Policy::none())
                .timeout(TIMEOUT)
                .build()
                .ok()
        })
        .as_ref()
}

/// The production DOI proxy base. Kept public so callers can pass it
/// explicitly and tests can substitute a local base.
pub const DOI_BASE: &str = DEFAULT_DOI_BASE;

#[cfg(test)]
mod tests {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    async fn server_with(status: u16, location: Option<&str>) -> MockServer {
        let server = MockServer::start().await;
        let mut response = ResponseTemplate::new(status);
        if let Some(location) = location {
            response = response.insert_header("location", location);
        }
        Mock::given(method("GET"))
            .and(path("/10.9999/A"))
            .respond_with(response)
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn redirect_to_another_doi_is_reported() {
        let server = server_with(302, Some("https://doi.org/10.9999/b")).await;
        assert_eq!(
            canonical_doi_redirect("10.9999/A", &format!("{}/", server.uri())).await,
            DoiResolution::Redirected("10.9999/B".to_string())
        );
    }

    #[tokio::test]
    async fn redirect_to_same_doi_is_not_a_redirect() {
        let server = server_with(302, Some("https://doi.org/10.9999/a")).await;
        assert_eq!(
            canonical_doi_redirect("10.9999/A", &format!("{}/", server.uri())).await,
            DoiResolution::NotRedirected
        );
    }

    #[tokio::test]
    async fn redirect_to_publisher_is_not_a_canonicalisation() {
        let server = server_with(302, Some("https://example.org/article")).await;
        assert_eq!(
            canonical_doi_redirect("10.9999/A", &format!("{}/", server.uri())).await,
            DoiResolution::NotRedirected
        );
    }

    #[tokio::test]
    async fn success_is_not_a_redirect() {
        let server = server_with(200, None).await;
        assert_eq!(
            canonical_doi_redirect("10.9999/A", &format!("{}/", server.uri())).await,
            DoiResolution::NotRedirected
        );
    }

    #[tokio::test]
    async fn proxy_failure_is_unavailable() {
        let server = server_with(500, None).await;
        assert!(matches!(
            canonical_doi_redirect("10.9999/A", &format!("{}/", server.uri())).await,
            DoiResolution::Unavailable(_)
        ));
    }
}
