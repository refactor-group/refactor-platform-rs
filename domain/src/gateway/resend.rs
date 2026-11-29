use std::time::Duration;

use async_trait::async_trait;
use log::*;
use reqwest::StatusCode;
use serde::Serialize;
use service::config::Config;

use crate::email_outbox::{
    Attachment as OutboxAttachment, Mailbox, Mailer, OutgoingEmail, Receipt,
};
use crate::error::{DomainErrorKind, Error, InternalErrorKind};

/// Path appended to the configured base URL when sending emails.
const SEND_EMAIL_PATH: &str = "/emails";
const IDEMPOTENCY_KEY_HEADER: &str = "Idempotency-Key";
/// Resend's 409 `name` for a reused idempotency key whose request body changed.
const INVALID_IDEMPOTENT_REQUEST: &str = "invalid_idempotent_request";
/// Resend's 409 `name` for a request under a key whose first request is still in flight.
const CONCURRENT_IDEMPOTENT_REQUESTS: &str = "concurrent_idempotent_requests";

// A hung Resend fails the send, which the outbox retries. A timeout can follow an accepted
// send, so every send carries an idempotency key.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Resend API client for sending transactional emails
pub struct Client {
    client: reqwest::Client,
    base_url: String,
}

/// `mailbox` as an RFC 5322 mailbox string: the address alone when it has no name, else the
/// name as a quoted-string with its `\` and `"` backslash-escaped, then the address.
///
/// Names come from user-supplied first/last name fields and may contain "specials" (comma,
/// quote, angle brackets, etc.); quoting unconditionally is always valid and avoids brittle
/// specials-detection.
fn mailbox(mailbox: &Mailbox) -> String {
    mailbox
        .name
        .as_deref()
        .filter(|name| !name.is_empty())
        .map_or_else(
            || mailbox.email.clone(),
            |name| {
                let escaped = name.replace('\\', "\\\\").replace('"', "\\\"");
                format!("\"{escaped}\" <{}>", mailbox.email)
            },
        )
}

impl Client {
    /// Create a new Resend client with authentication headers preconfigured.
    pub async fn new(config: &Config) -> Result<Self, Error> {
        let client = build_client(config).await?;
        let base_url = config.resend_base_url().to_string();
        Ok(Self { client, base_url })
    }

    /// Posts `email` to `POST /emails` under `key` and reads Resend's answer.
    async fn post(&self, email: &OutgoingEmail, key: &str) -> Result<Posted, reqwest::Error> {
        let url = format!("{}{SEND_EMAIL_PATH}", self.base_url);
        let response = self
            .client
            .post(&url)
            .json(&RenderedRequest::from(email))
            .header(IDEMPOTENCY_KEY_HEADER, key)
            .send()
            .await?;

        let status = response.status();
        if status.is_success() {
            return Ok(Posted::Sent);
        }
        let retry_after = retry_after_from(response.headers());
        let body = response.text().await.unwrap_or_default();
        // Resend refuses a reused key whose body changed, but only because it already
        // sent an email under that key, so the send this retry stands for happened.
        Ok(
            if status == StatusCode::CONFLICT && body.contains(INVALID_IDEMPOTENT_REQUEST) {
                Posted::AlreadySent
            } else {
                Posted::Refused {
                    status,
                    retry_after,
                    body,
                }
            },
        )
    }
}

/// Sends a rendered email under the outbox row's key.
#[async_trait]
impl Mailer for Client {
    async fn deliver(&self, key: &str, email: &OutgoingEmail) -> Receipt {
        match self.post(email, key).await {
            Ok(Posted::Sent | Posted::AlreadySent) => Receipt::Accepted,
            Ok(Posted::Refused {
                status,
                retry_after,
                body,
            }) => receipt_for(status, retry_after, &body),
            // Unanswered, so Resend may or may not have it; the key makes a repeat safe.
            Err(e) => Receipt::Retry {
                after: None,
                error: e.to_string(),
            },
        }
    }
}

/// Resend's send fields for an email rendered here.
#[derive(Serialize)]
struct RenderedRequest<'a> {
    from: String,
    to: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reply_to: Option<String>,
    subject: &'a str,
    html: &'a str,
    text: &'a str,
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    attachments: &'a [OutboxAttachment],
}

impl<'a> From<&'a OutgoingEmail> for RenderedRequest<'a> {
    fn from(email: &'a OutgoingEmail) -> Self {
        Self {
            from: mailbox(&email.from),
            to: email.to.iter().map(mailbox).collect(),
            reply_to: email.reply_to.as_ref().map(mailbox),
            subject: &email.subject,
            html: &email.html,
            text: &email.text,
            attachments: &email.attachments,
        }
    }
}

/// What came of one `POST /emails` that got an answer.
enum Posted {
    /// Accepted.
    Sent,
    /// Refused only because an email was already sent under this key.
    AlreadySent,
    Refused {
        status: StatusCode,
        retry_after: Option<Duration>,
        body: String,
    },
}

/// Build HTTP client with Resend authentication headers preconfigured.
async fn build_client(config: &Config) -> Result<reqwest::Client, Error> {
    let headers = build_auth_headers(config).await?;

    Ok(reqwest::Client::builder()
        .use_rustls_tls()
        .default_headers(headers)
        .timeout(REQUEST_TIMEOUT)
        .connect_timeout(CONNECT_TIMEOUT)
        .build()?)
}

/// Whether a failed status means "came at a bad time" rather than "this request is wrong".
fn is_transient(status: StatusCode) -> bool {
    // 408 and 425 come from intermediaries rather than Resend, but mean the same.
    matches!(status, StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_EARLY)
        || status.is_server_error()
}

/// The outbox's reading of a refusal: a 409 for a key still in flight is retried too.
fn receipt_for(status: StatusCode, retry_after: Option<Duration>, body: &str) -> Receipt {
    let in_flight = status == StatusCode::CONFLICT && body.contains(CONCURRENT_IDEMPOTENT_REQUESTS);
    if status == StatusCode::TOO_MANY_REQUESTS || is_transient(status) || in_flight {
        Receipt::Retry {
            after: retry_after,
            error: format!("{status} - {body}"),
        }
    } else {
        Receipt::Rejected(format!("{status} - {body}"))
    }
}

/// Reads `retry-after` seconds. The HTTP-date form is ignored rather than guessed at.
fn retry_after_from(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
        .map(Duration::from_secs)
}

/// Build authentication headers for the Resend API.
async fn build_auth_headers(config: &Config) -> Result<reqwest::header::HeaderMap, Error> {
    let api_key = config.resend_api_key().ok_or_else(|| {
        warn!("Failed to get Resend API key from config");
        Error {
            source: None,
            error_kind: DomainErrorKind::Internal(InternalErrorKind::Config),
        }
    })?;

    let mut headers = reqwest::header::HeaderMap::new();
    let auth_value = format!("Bearer {api_key}");
    let mut auth_header = reqwest::header::HeaderValue::from_str(&auth_value).map_err(|err| {
        warn!("Failed to create authorization header value: {err:?}");
        Error {
            source: Some(Box::new(err)),
            error_kind: DomainErrorKind::Internal(InternalErrorKind::Other(
                "Failed to create authorization header value".to_string(),
            )),
        }
    })?;
    auth_header.set_sensitive(true);
    headers.insert(reqwest::header::AUTHORIZATION, auth_header);

    headers.insert(
        reqwest::header::CONTENT_TYPE,
        reqwest::header::HeaderValue::from_static("application/json"),
    );

    Ok(headers)
}

#[cfg(test)]
mod tests {
    use service::config::Config;

    use super::*;

    #[tokio::test]
    async fn test_client_creation_fails_without_api_key() {
        let config = Config::default();
        assert!(config.resend_api_key().is_none(), "API key should be None");

        let result = Client::new(&config).await;
        assert!(result.is_err());
    }

    #[test]
    fn test_mailbox_quotes_and_escapes_specials() {
        let named = |name: &str, email: &str| {
            mailbox(&Mailbox {
                email: email.to_string(),
                name: Some(name.to_string()),
            })
        };
        // A comma would split into two malformed mailboxes if left unquoted.
        assert_eq!(
            named("Smith, Jr.", "jr@example.com"),
            r#""Smith, Jr." <jr@example.com>"#
        );
        // Literal backslash and quote must be backslash-escaped inside the
        // quoted-string. Input name is: He said "hi"\
        assert_eq!(
            named(r#"He said "hi"\"#, "x@example.com"),
            r#""He said \"hi\"\\" <x@example.com>"#
        );
        // An empty name is no name.
        assert_eq!(named("", "x@example.com"), "x@example.com");
    }

    /// A `Client` pointed at a mockito server.
    async fn client(server_url: &str) -> Client {
        let config = Config::from_args([
            "test",
            "--resend-api-key=test_key",
            &format!("--resend-base-url={server_url}"),
        ]);
        Client::new(&config).await.unwrap()
    }

    /// The wait Resend names is carried through, so a caller can honour it instead of
    /// inventing a delay.
    #[test]
    fn retry_after_reads_the_seconds_resend_sent() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(reqwest::header::RETRY_AFTER, "7".parse().unwrap());
        assert_eq!(retry_after_from(&headers), Some(Duration::from_secs(7)));

        // An HTTP-date is ignored rather than guessed at.
        headers.insert(
            reqwest::header::RETRY_AFTER,
            "Wed, 21 Oct 2026 07:28:00 GMT".parse().unwrap(),
        );
        assert_eq!(retry_after_from(&headers), None);
        assert_eq!(retry_after_from(&reqwest::header::HeaderMap::new()), None);
    }

    // ── Mailer for the outbox ──────────────────────────────────────────

    const OUTBOX_KEY: &str = "email-outbox/1";

    fn outgoing_email() -> OutgoingEmail {
        OutgoingEmail {
            from: Mailbox {
                email: "sender@example.com".to_string(),
                name: Some("Refactor".to_string()),
            },
            to: vec![
                Mailbox {
                    email: "ada@example.com".to_string(),
                    name: Some("Ada \"The\" Countess".to_string()),
                },
                Mailbox {
                    email: "grace@example.com".to_string(),
                    name: None,
                },
            ],
            reply_to: Some(Mailbox {
                email: "hello@example.com".to_string(),
                name: None,
            }),
            subject: "Your session moved".to_string(),
            html: "<p>Moved</p>".to_string(),
            text: "Moved".to_string(),
            attachments: vec![OutboxAttachment {
                filename: "invite.ics".to_string(),
                content_type: "text/calendar; method=REQUEST; charset=UTF-8".to_string(),
                content: "QkVHSU4=".to_string(),
            }],
        }
    }

    /// The exact body Resend must receive for `outgoing_email`.
    fn rendered_body() -> serde_json::Value {
        serde_json::json!({
            "from": "\"Refactor\" <sender@example.com>",
            "to": ["\"Ada \\\"The\\\" Countess\" <ada@example.com>", "grace@example.com"],
            "reply_to": "hello@example.com",
            "subject": "Your session moved",
            "html": "<p>Moved</p>",
            "text": "Moved",
            "attachments": [{
                "filename": "invite.ics",
                "content_type": "text/calendar; method=REQUEST; charset=UTF-8",
                "content": "QkVHSU4=",
            }],
        })
    }

    #[test]
    fn a_rendered_email_omits_the_optional_fields_it_lacks() {
        let email = OutgoingEmail {
            reply_to: None,
            attachments: Vec::new(),
            ..outgoing_email()
        };

        let body = serde_json::to_value(RenderedRequest::from(&email)).unwrap();

        assert!(body.get("attachments").is_none(), "{body}");
        assert!(body.get("reply_to").is_none(), "{body}");
    }

    /// Delivers a stored body against a server answering `status` with `body` and
    /// `headers`; returns the receipt and the mock, to check what was sent.
    async fn deliver_against(
        status: usize,
        body: &str,
        headers: &[(&str, &str)],
    ) -> (Receipt, mockito::Mock, mockito::ServerGuard) {
        let mut server = mockito::Server::new_async().await;
        let email = outgoing_email();
        let mock = headers
            .iter()
            .fold(
                server
                    .mock("POST", "/emails")
                    .match_header("authorization", "Bearer test_key")
                    .match_header("idempotency-key", OUTBOX_KEY)
                    .match_body(mockito::Matcher::Json(rendered_body()))
                    .with_status(status)
                    .with_body(body),
                |mock, (name, value)| mock.with_header(*name, value),
            )
            .expect(1)
            .create_async()
            .await;
        let receipt = client(&server.url())
            .await
            .deliver(OUTBOX_KEY, &email)
            .await;
        (receipt, mock, server)
    }

    #[tokio::test]
    async fn deliver_sends_the_rendered_email_under_the_key() {
        let (receipt, mock, _server) = deliver_against(200, r#"{"id":"email_abc"}"#, &[]).await;

        assert_eq!(receipt, Receipt::Accepted);
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn deliver_counts_a_changed_body_under_a_used_key_as_accepted() {
        let (receipt, _, _server) = deliver_against(
            409,
            r#"{"statusCode":409,"name":"invalid_idempotent_request"}"#,
            &[],
        )
        .await;

        assert_eq!(receipt, Receipt::Accepted);
    }

    #[tokio::test]
    async fn deliver_retries_while_the_key_is_in_flight() {
        let (receipt, _, _server) = deliver_against(
            409,
            r#"{"statusCode":409,"name":"concurrent_idempotent_requests"}"#,
            &[],
        )
        .await;

        assert!(
            matches!(receipt, Receipt::Retry { after: None, .. }),
            "{receipt:?}"
        );
    }

    #[tokio::test]
    async fn deliver_retries_a_rate_limit_after_the_wait_resend_named() {
        let (receipt, _, _server) = deliver_against(
            429,
            r#"{"name":"rate_limit_exceeded"}"#,
            &[("retry-after", "4")],
        )
        .await;

        assert!(
            matches!(receipt, Receipt::Retry { after: Some(after), .. } if after == Duration::from_secs(4)),
            "{receipt:?}"
        );
    }

    #[tokio::test]
    async fn deliver_retries_a_server_error() {
        let (receipt, _, _server) = deliver_against(500, r#"{"name":"internal"}"#, &[]).await;

        assert!(matches!(receipt, Receipt::Retry { .. }), "{receipt:?}");
    }

    #[tokio::test]
    async fn deliver_rejects_a_refused_request_with_resends_reason() {
        let (receipt, _, _server) =
            deliver_against(422, r#"{"message":"validation failed"}"#, &[]).await;

        assert!(
            matches!(&receipt, Receipt::Rejected(error) if error.contains("validation failed")),
            "{receipt:?}"
        );
    }
}
