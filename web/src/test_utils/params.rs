//! Query strings into params, and the structured 400s their `compile` refuses with.

use std::fmt::Debug;

use axum::extract::Query;
use axum::http::Uri;
use serde::de::DeserializeOwned;

use crate::error::WebErrorKind;
use crate::params::Refusal;
use crate::Error;

/// `raw`, a query string with no leading `?`, deserialized as axum's `Query` would.
pub(crate) fn query<T: DeserializeOwned>(raw: &str) -> T {
    let uri: Uri = format!("/?{raw}").parse().expect("a valid uri");
    Query::<T>::try_from_uri(&uri)
        .expect("the query deserializes")
        .0
}

/// The `error` name of a structured 400, or a panic for any other outcome.
pub(crate) fn refusal_name<T: Debug>(result: Result<T, Error>) -> &'static str {
    match result {
        Err(Error::Web(WebErrorKind::InvalidParam { error, .. })) => error,
        other => panic!("expected a structured 400, got {other:?}"),
    }
}

/// The message of `refusal`'s 400, or a panic for any other outcome.
pub(crate) fn refusal_message<T: Debug>(refusal: Refusal, result: Result<T, Error>) -> String {
    match result {
        Err(Error::Web(WebErrorKind::InvalidParam { error, message })) if error == refusal.0 => {
            message
        }
        other => panic!("expected {}, got {other:?}", refusal.0),
    }
}
