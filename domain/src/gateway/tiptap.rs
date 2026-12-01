use std::time::Duration;

use log::*;
use reqwest::{Method, RequestBuilder};
use serde_json::json;
use service::config::Config;

use crate::error::{DomainErrorKind, Error, ExternalErrorKind, InternalErrorKind};
use crate::gateway::auth::{Authenticator, SecretAuth};

// Calls run while a user waits, so a hung collab server fails the call instead of the request.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// HTTP client for making requests to Tiptap. Per-document operations
/// authenticate with the raw shared secret (`SecretAuth`).
pub(crate) async fn client(config: &Config) -> Result<reqwest::Client, Error> {
    let secret = config.tiptap_auth_key().ok_or_else(|| {
        warn!("Failed to get auth key from config");
        Error {
            source: None,
            error_kind: DomainErrorKind::Internal(InternalErrorKind::Config),
        }
    })?;
    let headers = SecretAuth::new(secret).headers()?;

    Ok(reqwest::Client::builder()
        .use_rustls_tls()
        .default_headers(headers)
        .timeout(REQUEST_TIMEOUT)
        .connect_timeout(CONNECT_TIMEOUT)
        .build()?)
}

pub struct TiptapDocument {
    client: reqwest::Client,
    base_url: String,
}

impl TiptapDocument {
    pub async fn new(config: &Config) -> Result<Self, Error> {
        let client = client(config).await?;
        let base_url = config.tiptap_url().ok_or_else(|| {
            warn!("Failed to get Tiptap URL from config");
            Error {
                source: None,
                error_kind: DomainErrorKind::Internal(InternalErrorKind::Config),
            }
        })?;
        Ok(Self { client, base_url })
    }

    pub async fn create(&self, document_name: &str) -> Result<(), Error> {
        let response = self
            .request(Method::POST, document_name)
            .json(&json!({"type": "doc", "content": []}))
            .send()
            .await
            .inspect_err(|e| warn!("Failed to send request: {e:?}"))?;

        if response.status().is_success() || response.status().as_u16() == 409 {
            Ok(())
        } else {
            let error_text = response.text().await.unwrap_or_default();
            warn!("Failed to create Tiptap document: {error_text}");
            Err(network_failure())
        }
    }

    pub async fn delete(&self, document_name: &str) -> Result<(), Error> {
        let response = self
            .request(Method::DELETE, document_name)
            .send()
            .await
            .inspect_err(|e| warn!("Failed to send request: {e:?}"))?;

        let status = response.status();
        if status.is_success() || status.as_u16() == 404 {
            Ok(())
        } else {
            warn!("Failed to delete Tiptap document: {document_name}, with status: {status}");
            Err(network_failure())
        }
    }

    /// Whether the document holds nothing a person wrote. Only the server saying so is `true`;
    /// any other answer is an error, so a document it can't vouch for is never taken as empty.
    pub async fn is_empty(&self, document_name: &str) -> Result<bool, Error> {
        let response = self
            .request(Method::GET, document_name)
            .send()
            .await
            .inspect_err(|e| warn!("Failed to send request: {e:?}"))?;
        let status = response.status();
        if !status.is_success() {
            warn!("Failed to read whether {document_name} is empty, with status: {status}");
            return Err(network_failure());
        }
        let body: Emptiness = response
            .json()
            .await
            .inspect_err(|e| warn!("Unreadable answer on whether {document_name} is empty: {e}"))?;
        Ok(body.empty)
    }

    /// Deletes the document only if it holds nothing a person wrote: `false` when it was kept
    /// because it holds something.
    pub async fn delete_if_empty(&self, document_name: &str) -> Result<bool, Error> {
        let response = self
            .request(Method::DELETE, document_name)
            .query(&[("if_empty", "true")])
            .send()
            .await
            .inspect_err(|e| warn!("Failed to send request: {e:?}"))?;
        // The server answers only these two; anything else, a 404 included, is misrouted.
        match response.status().as_u16() {
            204 => Ok(true),
            409 => Ok(false),
            status => {
                warn!("Failed to delete empty document {document_name}, with status: {status}");
                Err(network_failure())
            }
        }
    }

    fn request(&self, method: Method, document_name: &str) -> RequestBuilder {
        self.client
            .request(
                method,
                format!("{}/api/documents/{document_name}", self.base_url),
            )
            .query(&[("format", "json")])
    }
}

#[derive(serde::Deserialize)]
struct Emptiness {
    empty: bool,
}

fn network_failure() -> Error {
    Error {
        source: None,
        error_kind: DomainErrorKind::External(ExternalErrorKind::Network),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mockito::{Server, ServerGuard};
    use service::config::Config;

    fn test_config(url: &str) -> Config {
        Config::from_args([
            "test",
            "--tiptap-auth-key=test-auth-key",
            &format!("--tiptap-url={url}"),
        ])
    }

    /// A 409 from Tiptap means the document already exists. The gateway treats
    /// that as success so a retried hydration converges on the existing doc
    /// rather than erroring. This is the idempotency primitive the deferred-doc
    /// fix relies on: same name + already-created doc -> Ok.
    #[tokio::test]
    async fn create_treats_existing_document_409_as_success() {
        let mut server = Server::new_async().await;
        let _mock = server
            .mock("POST", mockito::Matcher::Any)
            .with_status(409)
            .create_async()
            .await;

        let tiptap = TiptapDocument::new(&test_config(&server.url()))
            .await
            .expect("client builds from test config");

        assert!(tiptap.create("test-org.test-slug.doc-v0").await.is_ok());
    }

    const DOC: &str = "test-org.test-slug.doc-v0";

    /// The gateway over a server that answers every `method` with `status` and `body`.
    async fn answering(method: &str, status: usize, body: &str) -> (ServerGuard, TiptapDocument) {
        let mut server = Server::new_async().await;
        server
            .mock(method, mockito::Matcher::Any)
            .with_status(status)
            .with_body(body)
            .create_async()
            .await;
        let tiptap = TiptapDocument::new(&test_config(&server.url()))
            .await
            .expect("client builds from test config");
        (server, tiptap)
    }

    #[tokio::test]
    async fn is_empty_is_the_servers_answer() {
        for answer in [true, false] {
            let (_server, tiptap) =
                answering("GET", 200, &format!(r#"{{"empty":{answer}}}"#)).await;
            assert_eq!(tiptap.is_empty(DOC).await.ok(), Some(answer));
        }
    }

    /// Anything but a 200 saying whether it is empty is an error, never an empty document.
    #[tokio::test]
    async fn is_empty_without_a_clear_answer_is_an_error() {
        for (status, body) in [
            (500, ""),
            (404, ""),
            (405, ""),
            (200, "not json"),
            (200, "{}"),
        ] {
            let (_server, tiptap) = answering("GET", status, body).await;
            assert!(tiptap.is_empty(DOC).await.is_err(), "{status} {body}");
        }
    }

    #[tokio::test]
    async fn delete_if_empty_reports_a_document_kept_for_its_content() {
        for (status, deleted) in [(204, true), (409, false)] {
            let (_server, tiptap) = answering("DELETE", status, "").await;
            assert_eq!(
                tiptap.delete_if_empty(DOC).await.ok(),
                Some(deleted),
                "{status}"
            );
        }
        for status in [404, 500] {
            let (_server, tiptap) = answering("DELETE", status, "").await;
            assert!(tiptap.delete_if_empty(DOC).await.is_err(), "{status}");
        }
    }

    #[tokio::test]
    async fn delete_if_empty_asks_for_a_conditional_delete() {
        let mut server = Server::new_async().await;
        let conditional = server
            .mock("DELETE", format!("/api/documents/{DOC}").as_str())
            .match_query(mockito::Matcher::UrlEncoded(
                "if_empty".into(),
                "true".into(),
            ))
            .with_status(204)
            .create_async()
            .await;
        let tiptap = TiptapDocument::new(&test_config(&server.url()))
            .await
            .expect("client builds from test config");

        tiptap.delete_if_empty(DOC).await.expect("deleted");

        conditional.assert_async().await;
    }
}
