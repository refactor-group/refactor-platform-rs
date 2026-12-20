use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::Router;
use domain::test_utils::sqlite::Caller;
use regex::Regex;
use sea_orm::DatabaseConnection;
use serde_json::Value;
use service::config::Config;
use tower::ServiceExt;
use utoipa::OpenApi;

use super::{define_routes, magic_link_routes, password_reset_routes, user_session_routes, ApiDoc};
use crate::middleware::throttle::ThrottlePolicy;
use crate::test_utils::sqlite::TestApp;
use crate::AppState;

const ROLE_PATH: &str = "/organizations/{organization_id}/users/{user_id}/role";
const TRANSCRIPT_PATH: &str =
    "/coaching_sessions/{coaching_session_id}/transcriptions/{transcription_id}";

fn spec() -> Value {
    serde_json::to_value(ApiDoc::openapi()).expect("the derived spec must serialize")
}

/// Every `$ref` reachable from `value`, as bare schema names.
fn schema_refs(value: &Value, found: &mut Vec<String>) {
    match value {
        Value::Object(members) => {
            members
                .iter()
                .for_each(|(key, member)| match (key.as_str(), member.as_str()) {
                    ("$ref", Some(reference)) => found.push(
                        reference
                            .trim_start_matches("#/components/schemas/")
                            .to_string(),
                    ),
                    _ => schema_refs(member, found),
                })
        }
        Value::Array(items) => items.iter().for_each(|item| schema_refs(item, found)),
        _ => {}
    }
}

/// A handler absent from `paths(...)` is silently missing from the served spec and
/// produces no compile error, so the registration is worth pinning.
#[test]
fn the_role_path_serves_all_four_operations() {
    let spec = spec();
    let operations = spec["paths"][ROLE_PATH]
        .as_object()
        .expect("the role path must be in the served spec");

    ["get", "post", "put", "delete"]
        .iter()
        .for_each(|method| assert!(operations.contains_key(*method), "missing {method}"));
}

/// `Role` is the one that matters here. It is the field these endpoints exist to
/// convey, and an unresolvable reference leaves a consumer unable to see that the
/// permitted values are `User`, `Admin` and `SuperAdmin`. Deriving `ToSchema` is not
/// enough on its own; utoipa serves only what is registered.
#[test]
fn the_schemas_the_role_endpoints_publish_are_defined() {
    let spec = spec();
    let schemas = spec["components"]["schemas"]
        .as_object()
        .expect("the spec must define schemas");

    let missing: Vec<&str> = ["UpdateRoleParams", "domain.user_roles.Model", "Role"]
        .into_iter()
        .filter(|name| !schemas.contains_key(*name))
        .collect();

    assert!(
        missing.is_empty(),
        "the role endpoints publish schemas the spec does not define: {missing:?}"
    );
}

/// Guards the test above against becoming vacuous: it checks that `Role` is defined,
/// which is only worth checking while something still points at it.
#[test]
fn the_membership_schema_references_the_role_enum() {
    let mut referenced = Vec::new();
    schema_refs(
        &spec()["components"]["schemas"]["domain.user_roles.Model"],
        &mut referenced,
    );

    assert!(
        referenced.iter().any(|name| name == "Role"),
        "the membership must reference the Role enum: {referenced:?}"
    );
}

/// The transcript download is the one operation whose two representations are only
/// visible in the spec: a consumer cannot discover the `text/plain` file or the
/// `speaker` values from the route alone.
#[test]
fn the_transcript_download_operation_is_served_with_its_schemas() {
    let spec = spec();
    let operation = &spec["paths"][TRANSCRIPT_PATH]["get"];
    assert!(
        operation.is_object(),
        "the transcript path must serve a get"
    );

    let content = &operation["responses"]["200"]["content"];
    ["application/json", "text/plain"].iter().for_each(|media| {
        assert!(
            content.get(*media).is_some(),
            "the 200 must offer {media}: {content}"
        );
    });

    let speaker = operation["parameters"]
        .as_array()
        .expect("the operation must declare parameters")
        .iter()
        .find(|parameter| parameter["name"] == "speaker")
        .expect("the speaker query parameter must be declared");

    let mut speaker_refs = Vec::new();
    schema_refs(speaker, &mut speaker_refs);
    assert_eq!(speaker_refs, ["domain.coaching_relationship_kind.Role"]);

    let schemas = spec["components"]["schemas"]
        .as_object()
        .expect("the spec must define schemas");

    assert_eq!(
        schemas["domain.coaching_relationship_kind.Role"]["enum"],
        serde_json::json!(["coach", "coachee", "colleague"])
    );
    assert!(
        !spec.to_string().contains("SpeakerRole"),
        "the spec still names SpeakerRole"
    );
    ["Speaker", "domain.transcription.WithSpeakers"]
        .iter()
        .for_each(|name| assert!(schemas.contains_key(*name), "missing schema {name}"));

    // Sweep the operation and the three schemas it publishes: an unresolvable ref
    // leaves a consumer unable to render the download at all.
    let mut referenced = Vec::new();
    schema_refs(operation, &mut referenced);
    [
        "domain.coaching_relationship_kind.Role",
        "Speaker",
        "domain.transcription.WithSpeakers",
    ]
    .iter()
    .for_each(|name| schema_refs(&schemas[*name], &mut referenced));

    let dangling: Vec<&String> = referenced
        .iter()
        .filter(|name| !schemas.contains_key(name.as_str()))
        .collect();

    assert!(
        dangling.is_empty(),
        "the transcript download references schemas the spec does not define: {dangling:?}"
    );
}

#[test]
fn the_nearest_sessions_operation_declares_its_query_parameters() {
    let spec = spec();
    let operation = &spec["paths"]["/users/{user_id}/coaching_sessions/nearest"]["get"];
    let query_names: Vec<&str> = operation["parameters"]
        .as_array()
        .expect("the nearest read must declare parameters")
        .iter()
        .filter(|p| p["in"] == "query")
        .filter_map(|p| p["name"].as_str())
        .collect();

    assert_eq!(
        query_names,
        [
            "coaching_relationship_ids",
            "coaching_relationship_id",
            "around",
            "before",
            "after",
            "include"
        ]
    );
    assert!(
        operation["responses"].get("400").is_some(),
        "the nearest read must document its invalid_nearest_window 400"
    );
    assert!(
        operation["responses"].get("422").is_some(),
        "the nearest read must document the 422 for `organization` without `relationship`"
    );
}

/// Every `$ref` in the spec must point at a schema that is actually defined.
/// utoipa 4 silently emitted refs to unregistered types; this guards the regression.
#[test]
fn the_suggestion_list_and_scan_operations_declare_their_query_parameters() {
    let spec = spec();
    let query_names = |path: &str, method: &str| -> Vec<String> {
        spec["paths"][path][method]["parameters"]
            .as_array()
            .unwrap_or_else(|| panic!("{method} {path} must declare parameters"))
            .iter()
            .filter(|p| p["in"] == "query")
            .filter_map(|p| p["name"].as_str().map(str::to_string))
            .collect()
    };
    let list = "/coaching_sessions/{coaching_session_id}/transcript_suggestions";
    let scan = "/coaching_sessions/{coaching_session_id}/transcript_suggestions/scan";

    assert_eq!(query_names(list, "get"), ["target", "status"]);
    assert_eq!(query_names(scan, "get"), ["target"]);
    assert_eq!(query_names(scan, "post"), ["target"]);
    assert!(
        spec["paths"][list]["get"]["responses"].get("403").is_some(),
        "the list must document the 403 its access check returns"
    );
}

#[test]
fn openapi_spec_has_no_dangling_refs() {
    let spec = ApiDoc::openapi().to_pretty_json().expect("spec serializes");
    let defined: Vec<String> = serde_json::from_str::<serde_json::Value>(&spec)
        .expect("spec parses")["components"]["schemas"]
        .as_object()
        .expect("schemas object")
        .keys()
        .cloned()
        .collect();

    let dangling: Vec<&str> = spec
        .match_indices("#/components/schemas/")
        .map(|(i, m)| {
            let rest = &spec[i + m.len()..];
            &rest[..rest.find('"').unwrap_or(0)]
        })
        .filter(|name| !defined.iter().any(|d| d == name))
        .collect();

    assert!(dangling.is_empty(), "dangling $refs: {dangling:?}");
}

/// A declared `request_body` must correspond to a handler that actually extracts one,
/// and a handler that extracts one must declare it. Drift here publishes a request
/// contract that the endpoint neither accepts nor requires.
#[test]
fn request_body_annotations_match_handler_signatures() {
    let declares_body = Regex::new(r"request_body\s*[=(]").expect("valid regex");

    let problems: Vec<String> = sources_under(&["web/src/controller"])
        .iter()
        .flat_map(|file| {
            let src = fs::read_to_string(file).expect("controller source readable");
            annotated_handlers(&src)
                .into_iter()
                .filter_map(|handler| {
                    let Some((name, sig)) = handler.signature else {
                        return Some(format!(
                            "{}: a #[utoipa::path] annotation has no handler after it",
                            file.display()
                        ));
                    };
                    let declared = declares_body.is_match(handler.annotation);
                    let extracts = ["Json(", "Form(", "Multipart"]
                        .iter()
                        .any(|extractor| sig.contains(extractor));
                    match (declared, extracts) {
                        (true, false) => Some(format!(
                            "{}::{name} declares a request_body but extracts no body",
                            file.display()
                        )),
                        (false, true) => Some(format!(
                            "{}::{name} extracts a body but declares no request_body",
                            file.display()
                        )),
                        _ => None,
                    }
                })
                .collect::<Vec<_>>()
        })
        .collect();

    assert!(
        problems.is_empty(),
        "request_body drift:\n{}",
        problems.join("\n")
    );
}

/// utoipa keys `components/schemas` by the type's bare name unless `#[schema(as = ...)]`
/// overrides it, so two types sharing a name silently publish one schema for both.
#[test]
fn schema_names_are_unique_across_the_workspace() {
    let item = Regex::new(
        r"((?:\s*(?:#\[(?:[^\[\]]|\[(?:[^\[\]]|\[[^\[\]]*\])*\])*\]|//[^\n]*))*)\s*pub(?:\([a-z]+\))? (?:struct|enum) (\w+)",
    )
    .expect("valid regex");
    let derives_schema = Regex::new(r"derive\([^)]*\bToSchema\b").expect("valid regex");
    let schema_as = Regex::new(r"#\[schema\(as = ([\w:]+)").expect("valid regex");

    let mut names: Vec<(String, String)> = sources_under(&crate_source_dirs())
        .iter()
        .flat_map(|file| {
            let src = fs::read_to_string(file).expect("source readable");
            item.captures_iter(&src)
                .filter(|caps| derives_schema.is_match(&caps[1]))
                .map(|caps| {
                    let name = schema_as
                        .captures(&caps[1])
                        .map_or_else(|| caps[2].to_string(), |c| c[1].to_string());
                    (name, file.display().to_string())
                })
                .collect::<Vec<_>>()
        })
        .collect();
    names.sort();

    let collisions: Vec<String> = names
        .windows(2)
        .filter(|pair| pair[0].0 == pair[1].0)
        .map(|pair| format!("{} in {} and {}", pair[0].0, pair[0].1, pair[1].1))
        .collect();

    assert!(
        collisions.is_empty(),
        "schema names shared by more than one type:\n{}",
        collisions.join("\n")
    );
}

/// Every `{param}` in a path template must be declared on each of its operations.
#[test]
fn every_path_template_parameter_is_declared() {
    let template = Regex::new(r"\{(\w+)\}").expect("valid regex");
    let spec = spec();

    let undeclared: Vec<String> = spec["paths"]
        .as_object()
        .expect("paths object")
        .iter()
        .flat_map(|(path, operations)| {
            let wanted: Vec<&str> = template
                .captures_iter(path)
                .map(|c| c.get(1).expect("group 1").as_str())
                .collect();
            operations
                .as_object()
                .expect("operations object")
                .iter()
                .flat_map(move |(method, operation)| {
                    let declared: Vec<&str> = operation["parameters"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|p| p["in"] == "path")
                        .filter_map(|p| p["name"].as_str())
                        .collect();
                    wanted
                        .clone()
                        .into_iter()
                        .filter(move |name| !declared.contains(name))
                        .map(move |name| format!("{method} {path}: {{{name}}}"))
                })
                .collect::<Vec<_>>()
        })
        .collect();

    assert!(
        undeclared.is_empty(),
        "undeclared path parameters:\n{}",
        undeclared.join("\n")
    );
}

/// One `#[utoipa::path]` annotation and the handler that follows it, if any.
struct AnnotatedHandler<'a> {
    annotation: &'a str,
    signature: Option<(&'a str, &'a str)>,
}

/// Pairs each annotation with the next `async fn`, provided no other annotation opens first.
fn annotated_handlers(src: &str) -> Vec<AnnotatedHandler<'_>> {
    let starts: Vec<usize> = src
        .match_indices("#[utoipa::path(")
        .map(|(i, _)| i)
        .collect();
    starts
        .iter()
        .enumerate()
        .map(|(n, &start)| {
            let end = starts.get(n + 1).copied().unwrap_or(src.len());
            let Some(fn_at) = src[start..end].find("async fn ").map(|i| start + i) else {
                return AnnotatedHandler {
                    annotation: &src[start..end],
                    signature: None,
                };
            };
            let name_start = fn_at + "async fn ".len();
            let open = name_start
                + src[name_start..]
                    .find('(')
                    .expect("fn has a parameter list");
            AnnotatedHandler {
                annotation: &src[start..fn_at],
                signature: Some((&src[name_start..open], parameter_list(src, open))),
            }
        })
        .collect()
}

/// The text between the `(` at `open` and its matching `)`.
fn parameter_list(src: &str, open: usize) -> &str {
    let close = src[open..]
        .char_indices()
        .scan(0i32, |depth, (i, c)| {
            *depth += match c {
                '(' => 1,
                ')' => -1,
                _ => 0,
            };
            Some((i, *depth))
        })
        .find(|&(_, depth)| depth == 0)
        .map(|(i, _)| open + i)
        .expect("balanced parameter list");
    &src[open + 1..close]
}

/// The `src` directory of every crate in the workspace, so new crates are scanned too.
fn crate_source_dirs() -> Vec<String> {
    let mut dirs: Vec<String> = fs::read_dir(workspace_root())
        .expect("workspace readable")
        .flatten()
        .filter(|entry| entry.path().join("src").is_dir())
        .map(|entry| format!("{}/src", entry.file_name().to_string_lossy()))
        .collect();
    dirs.push("src".to_string());
    dirs
}

fn workspace_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("web lives in the workspace")
}

/// Every `.rs` file under the given workspace-relative directories.
fn sources_under<S: AsRef<str>>(dirs: &[S]) -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(dir).expect("source dir readable").flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }
    let mut out = Vec::new();
    dirs.iter()
        .for_each(|dir| walk(&workspace_root().join(dir.as_ref()), &mut out));
    out
}

/// The session read documents `organization_id` beside the session's own fields, so a
/// consumer can find the field from the spec alone.
#[test]
fn the_session_read_documents_its_organization() {
    let spec = spec();
    let response = &spec["paths"]["/coaching_sessions/{id}"]["get"]["responses"]["200"];
    let mut referenced = Vec::new();
    schema_refs(response, &mut referenced);
    assert_eq!(referenced, ["SessionWithOrganization"], "{response}");

    let schema = &spec["components"]["schemas"]["SessionWithOrganization"];
    let mut parts = Vec::new();
    schema_refs(schema, &mut parts);
    assert!(
        parts
            .iter()
            .any(|name| name == "domain.coaching_sessions.Model"),
        "the session's fields are flattened in: {schema}"
    );
    assert!(
        schema.to_string().contains("\"organization_id\""),
        "the new field is documented: {schema}"
    );
}

/// A function building one group of routes.
type Routes = fn(AppState) -> Router;

/// An app state with a disconnected database and no providers.
fn test_state() -> AppState {
    AppState::new(
        service::AppState::new(Config::default(), &Arc::new(DatabaseConnection::default())),
        Arc::new(sse::Manager::default()),
        domain::events::EventPublisher::default(),
        None,
        None,
        None,
    )
}

/// The statuses of `policy.burst + 1` requests to `method uri` from one address, over a
/// fresh `routes`.
async fn statuses_past_the_burst(
    routes: Routes,
    policy: ThrottlePolicy,
    method: &str,
    uri: &str,
) -> Vec<StatusCode> {
    let app = routes(test_state());
    let mut statuses = Vec::new();
    for _ in 0..=policy.burst {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header("X-Forwarded-For", "203.0.113.7")
            .body(Body::empty())
            .expect("the request builds");
        let response = app
            .clone()
            .oneshot(request)
            .await
            .expect("the router answers");
        statuses.push(response.status());
    }
    statuses
}

/// Only the request past the burst is refused with 429.
fn throttled_past_the_burst(statuses: &[StatusCode]) -> bool {
    statuses.split_last().is_some_and(|(last, within)| {
        *last == StatusCode::TOO_MANY_REQUESTS
            && within
                .iter()
                .all(|status| *status != StatusCode::TOO_MANY_REQUESTS)
    })
}

#[tokio::test]
async fn the_unauthenticated_token_routes_are_throttled_per_address() {
    let auth = ThrottlePolicy::AUTH_ENDPOINT;
    let groups: [(Routes, ThrottlePolicy, &str, &str); 5] = [
        (magic_link_routes, auth, "GET", "/magic-link/validate"),
        (
            magic_link_routes,
            auth,
            "POST",
            "/magic-link/complete-setup",
        ),
        (
            password_reset_routes,
            auth,
            "POST",
            "/password-reset/request",
        ),
        (
            password_reset_routes,
            auth,
            "POST",
            "/password-reset/validate",
        ),
        (
            user_session_routes,
            ThrottlePolicy::LOGIN_ENDPOINT,
            "POST",
            "/login",
        ),
    ];

    for (routes, policy, method, uri) in groups {
        let statuses = statuses_past_the_burst(routes, policy, method, uri).await;
        assert!(
            throttled_past_the_burst(&statuses),
            "{method} {uri}: {statuses:?}"
        );
    }
}

/// An unknown path is a 404 for every method, and no file is served.
#[tokio::test]
async fn an_unknown_path_is_not_found_for_any_method_and_serves_no_files() {
    let app = define_routes(test_state());
    // The crate dir holds Cargo.toml; a file fallback would serve it.
    let requests = [
        (Method::GET, "/Cargo.toml"),
        (Method::GET, "/no-such-route-xyz"),
        (Method::POST, "/no-such-route-xyz"),
    ];

    for (method, uri) in requests {
        let request = Request::builder()
            .method(&method)
            .uri(uri)
            .body(Body::empty())
            .expect("the request builds");
        let response = app
            .clone()
            .oneshot(request)
            .await
            .expect("the router answers");
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{method} {uri}");
    }
}

#[tokio::test]
async fn a_malformed_path_id_is_a_bad_request() {
    let mut app = TestApp::new().await;

    let parsed_by_an_access_check = app
        .send(
            Caller::Coach,
            Method::GET,
            "/coaching_sessions/not-a-uuid",
            None,
        )
        .await;
    let parsed_by_the_handler = app
        .send(
            Caller::Super,
            Method::DELETE,
            "/organizations/not-a-uuid",
            None,
        )
        .await;

    assert_eq!(parsed_by_an_access_check.status, StatusCode::BAD_REQUEST);
    assert_eq!(parsed_by_the_handler.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_malformed_query_value_is_a_bad_request() {
    let mut app = TestApp::new().await;
    let path = format!(
        "/coaching_sessions?coaching_relationship_id={}&from_date=not-a-date&to_date=2026-12-31",
        app.fixture.r1
    );

    let reply = app.send(Caller::Coach, Method::GET, &path, None).await;

    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_json_body_without_a_content_type_is_unsupported() {
    let mut app = TestApp::new().await;
    let path = format!("/coaching_sessions/{}", app.fixture.s1);

    let reply = app
        .send_with(Caller::Coach, Method::PUT, &path, &[], Body::from("{}"))
        .await;

    assert_eq!(reply.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
}
