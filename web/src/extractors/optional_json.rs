use axum::async_trait;
use axum::body::Bytes;
use axum::extract::{FromRequest, Request};
use serde::de::DeserializeOwned;

use crate::error::WebErrorKind;
use crate::Error;

/// A JSON body that may be absent; an empty body is `None`, a malformed one is a 400.
pub struct OptionalJson<T>(pub Option<T>);

#[async_trait]
impl<S, T> FromRequest<S> for OptionalJson<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    type Rejection = Error;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let bytes = Bytes::from_request(req, state)
            .await
            .map_err(|_| Error::Web(WebErrorKind::Input))?;
        Some(bytes)
            .filter(|b| !b.is_empty())
            .map(|b| serde_json::from_slice(&b))
            .transpose()
            .map(OptionalJson)
            .map_err(|_| Error::Web(WebErrorKind::Input))
    }
}
