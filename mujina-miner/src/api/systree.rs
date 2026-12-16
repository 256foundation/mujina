//! The API over the systree.
//!
//! MIP-0001 UR4 makes a URL below the version prefix the JSON
//! Pointer into the tree, so one mechanism serves a single
//! attribute, a whole board, or the entire miner.
//!
//! The documents the earlier API serves, `/miner` and `/sources`,
//! still answer at their own URLs. They are more specific routes,
//! so they shadow the tree at those two paths until they retire.

use axum::{
    Json,
    extract::{Path as UrlPath, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};
use utoipa::IntoParams;

use super::error::{ApiError, ErrorBody};
use super::server::SharedState;
use crate::systree::{Path, Selector, WriteError, leaves};

/// Query parameters for systree read requests.
#[derive(Debug, Default, Deserialize, IntoParams)]
pub struct ReadQuery {
    /// Whether to include the layer each setting's value came from.
    #[serde(default)]
    origins: bool,
}

/// Returns the subtree at a path.
///
/// With `?origins=true`, the response pairs values with the layer
/// each setting came from, per MIP-0001 UR7.
///
/// A path containing a `*` matches attributes or branches that share
/// no single subtree, so the answer is keyed by full matched path.
#[utoipa::path(
    get,
    path = "/{path}",
    tag = "systree",
    params(
        ("path" = String, Path, description = "Systree JSON Pointer path (supports '*' wildcards)"),
        ReadQuery,
    ),
    responses(
        (status = OK, description = "Attribute value, subtree, or matched map", body = Value),
        (status = BAD_REQUEST, description = "Invalid path", body = ErrorBody),
        (status = NOT_FOUND, description = "No attribute at path", body = ErrorBody),
    ),
)]
pub async fn read(
    State(state): State<SharedState>,
    UrlPath(pointer): UrlPath<String>,
    Query(query): Query<ReadQuery>,
) -> Result<Json<Value>, ApiError> {
    render(&state, &parse(&pointer)?, query)
}

/// Returns the whole miner.
///
/// The root is the miner itself and has no name, so it has a route
/// of its own rather than an empty wildcard.
#[utoipa::path(
    get,
    path = "/",
    tag = "systree",
    params(ReadQuery),
    responses(
        (status = OK, description = "Full systree document", body = Value),
        (status = NOT_FOUND, description = "Tree is empty", body = ErrorBody),
    ),
)]
pub async fn read_root(
    State(state): State<SharedState>,
    Query(query): Query<ReadQuery>,
) -> Result<Json<Value>, ApiError> {
    render(&state, &Path::root(), query)
}

/// Renders one subtree, or what a rule matches, with the origins
/// when asked.
fn render(state: &SharedState, path: &Path, query: ReadQuery) -> Result<Json<Value>, ApiError> {
    let missing = || ApiError::not_found(format!("no attribute at {path}"));

    let selector = Selector::from(path);
    if !selector.is_exact() {
        return Ok(Json(if query.origins {
            let (values, origins) = state.systree.render_matching_with_origins(&selector);
            json!({"values": values, "origins": origins})
        } else {
            state.systree.render_matching(&selector)
        }));
    }

    if query.origins {
        let (values, origins) = state
            .systree
            .render_with_origins(path)
            .ok_or_else(missing)?;
        Ok(Json(json!({"values": values, "origins": origins})))
    } else {
        state.systree.render(path).map(Json).ok_or_else(missing)
    }
}

/// Replaces the value at a path, and keeps it across restarts.
///
/// A fault takes only null, which clears it, and the daemon does
/// not keep that write.
///
/// A path containing a `*` is a standing rule that applies to all
/// matching attributes, including attributes created later. The
/// response lists the value at each attribute the rule matched,
/// keyed by full path, and is empty until an attribute matches.
///
/// A mapping is refused. An attribute cannot take one, and a rule
/// that matches nothing yet would save it as one entry, which a
/// restart reads back as the entries its leaves spell.
#[utoipa::path(
    put,
    path = "/{path}",
    tag = "systree",
    params(
        ("path" = String, Path, description = "Systree JSON Pointer path (supports '*' wildcards)"),
    ),
    request_body = Value,
    responses(
        (status = OK, description = "Effective value after write", body = Value),
        (status = NO_CONTENT, description = "Path no longer exists after write"),
        (status = BAD_REQUEST, description = "Invalid value or path", body = ErrorBody),
        (status = NOT_FOUND, description = "No attribute at path", body = ErrorBody),
    ),
)]
pub async fn replace(
    State(state): State<SharedState>,
    UrlPath(pointer): UrlPath<String>,
    Json(value): Json<Value>,
) -> Result<Response, ApiError> {
    if value.is_object() {
        return Err(ApiError::bad_request(
            "a PUT takes one value, not a mapping; send a partial document with PATCH",
        ));
    }
    let path = parse(&pointer)?;
    let rule = Selector::from(&path);
    store(&state, &path, vec![(rule.clone(), value)])?;

    Ok(answer(in_effect(&state, &path, &rule)))
}

/// Replaces the values specified in a partial document, leaving
/// other attributes unchanged.
///
/// Each scalar in the document targets one attribute under this
/// path, so `{"target_max_voltage_v": 1.2}` on a regulator writes
/// that one attribute. The document applies whole or not at all.
/// One refused value leaves all attributes unchanged, and the
/// error lists each refusal.
#[utoipa::path(
    patch,
    path = "/{path}",
    tag = "systree",
    params(
        ("path" = String, Path, description = "Systree JSON Pointer path (supports '*' wildcards)"),
    ),
    request_body = Value,
    responses(
        (status = OK, description = "Effective subtree or matched map after update", body = Value),
        (status = NO_CONTENT, description = "Path no longer exists after update"),
        (status = BAD_REQUEST, description = "Invalid value or path", body = ErrorBody),
        (status = NOT_FOUND, description = "No attribute at path", body = ErrorBody),
    ),
)]
pub async fn amend(
    State(state): State<SharedState>,
    UrlPath(pointer): UrlPath<String>,
    Json(document): Json<Value>,
) -> Result<Response, ApiError> {
    amend_at(&state, &parse(&pointer)?, &document)
}

/// Replaces the values specified in a partial document anywhere in
/// the miner.
#[utoipa::path(
    patch,
    path = "/",
    tag = "systree",
    request_body = Value,
    responses(
        (status = OK, description = "Updated systree document", body = Value),
        (status = NO_CONTENT, description = "Tree is empty after update"),
        (status = BAD_REQUEST, description = "Invalid value or path", body = ErrorBody),
    ),
)]
pub async fn amend_root(
    State(state): State<SharedState>,
    Json(document): Json<Value>,
) -> Result<Response, ApiError> {
    amend_at(&state, &Path::root(), &document)
}

/// Writes the values specified in `document` under `path` and
/// returns what is in effect at the URL.
fn amend_at(state: &SharedState, path: &Path, document: &Value) -> Result<Response, ApiError> {
    let selector = Selector::from(path);

    // Reject nested empty objects that do not match an existing
    // branch.
    let unknown_branches: Vec<_> = empty_branches(document, path)
        .into_iter()
        .filter(|branch| {
            let branch_selector = Selector::from(branch);
            if branch_selector.is_exact() {
                !state.systree.has_branch(branch)
            } else {
                !state.systree.has_branch_matching(&branch_selector)
            }
        })
        .map(|branch| format!("no branch at {branch}"))
        .collect();
    if !unknown_branches.is_empty() {
        let missing = selector.is_exact() && state.systree.render(path).is_none();
        let message = unknown_branches.join("\n");
        return Err(if missing {
            ApiError::not_found(message)
        } else {
            ApiError::bad_request(message)
        });
    }

    let writes: Vec<_> = leaves(document, path)
        .into_iter()
        .map(|(leaf_path, value)| (Selector::from(&leaf_path), value))
        .collect();

    // A document with no leaf writes changes nothing. An exact URL
    // must still exist; a wildcard URL returns whatever matches it
    // now.
    if writes.is_empty() {
        return match in_effect(state, path, &selector) {
            Some(values) => Ok(Json(values).into_response()),
            None => Err(ApiError::not_found(format!("no attribute at {path}"))),
        };
    }

    store(state, path, writes)?;
    Ok(answer(in_effect(state, path, &selector)))
}

/// Forgets what a client wrote at or under a path, uncovering the
/// layer below.
///
/// The answer is what a read of the same URL returns once the
/// entries are gone, so a client sees what took over.
#[utoipa::path(
    delete,
    path = "/{path}",
    tag = "systree",
    params(
        ("path" = String, Path, description = "Systree JSON Pointer path (supports '*' wildcards)"),
    ),
    responses(
        (status = OK, description = "Effective value or matched map after removing saved entries", body = Value),
        (status = NO_CONTENT, description = "Path no longer exists after delete"),
        (status = BAD_REQUEST, description = "Delete conflicts with pair constraint", body = ErrorBody),
        (status = NOT_FOUND, description = "Nothing was saved at or under path", body = ErrorBody),
    ),
)]
pub async fn forget(
    State(state): State<SharedState>,
    UrlPath(pointer): UrlPath<String>,
) -> Result<Response, ApiError> {
    let path = parse(&pointer)?;
    let selector = Selector::from(&path);

    match state.configuration.forget(&state.systree, &selector) {
        Ok(true) => Ok(answer(in_effect(&state, &path, &selector))),
        Ok(false) => Err(ApiError::not_found(format!(
            "nothing was saved at or under {path}"
        ))),
        Err(refusals) => {
            let reasons: Vec<_> = refusals.iter().map(ToString::to_string).collect();
            Err(ApiError::bad_request(reasons.join("\n")))
        }
    }
}

/// Collects the paths of nested empty JSON objects below `prefix`.
fn empty_branches(document: &Value, prefix: &Path) -> Vec<Path> {
    let mut found = Vec::new();
    collect_empty_branches(document, prefix, true, &mut found);
    found
}

fn collect_empty_branches(value: &Value, path: &Path, is_root: bool, found: &mut Vec<Path>) {
    let Value::Object(members) = value else {
        return;
    };
    if members.is_empty() {
        if !is_root {
            found.push(path.clone());
        }
        return;
    }
    for (name, child) in members {
        collect_empty_branches(child, &path.child(name), false, found);
    }
}

/// Returns what a write or a delete left in effect at a URL.
///
/// An exact path renders a subtree, or `None` when no attribute lies
/// at or under it. A path containing a `*` matches attributes or
/// branches that share no single subtree, so the result is keyed by
/// full matched path.
fn in_effect(state: &SharedState, path: &Path, selector: &Selector) -> Option<Value> {
    if selector.is_exact() {
        state.systree.render(path)
    } else {
        Some(state.systree.render_matching(selector))
    }
}

/// Answers with what a request left in effect at a URL.
///
/// A write or a delete can leave nothing there, as when the last
/// entry of a board that is not plugged in goes, or the board
/// leaves while the request runs. The answer is then no content,
/// as RESTCONF gives.
fn answer(in_effect: Option<Value>) -> Response {
    match in_effect {
        Some(values) => Json(values).into_response(),
        None => StatusCode::NO_CONTENT.into_response(),
    }
}

/// Stores the writes a request sent to a URL, or reports why it
/// refuses them.
///
/// The answer lists each refusal on a line of its own. It is not
/// found when nothing lies at or under the URL, and a bad request
/// otherwise, such as a name in a document that matches no
/// attribute under a URL that exists.
fn store(state: &SharedState, url: &Path, writes: Vec<(Selector, Value)>) -> Result<(), ApiError> {
    state
        .configuration
        .store(&state.systree, writes)
        .map_err(|refusals| {
            let missing = refusals
                .iter()
                .all(|refusal| matches!(refusal, WriteError::NoSuchAttribute(_)))
                && state.systree.render(url).is_none();
            let reasons: Vec<_> = refusals.iter().map(ToString::to_string).collect();
            let message = reasons.join("\n");
            if missing {
                ApiError::not_found(message)
            } else {
                ApiError::bad_request(message)
            }
        })
}

/// Parses the systree path from a URL path segment string.
///
/// Axum strips the leading slash, which a JSON Pointer requires. An
/// empty URL represents the root, which is the miner itself, rather
/// than a segment with an empty name.
fn parse(pointer: &str) -> Result<Path, ApiError> {
    if pointer.is_empty() {
        return Ok(Path::root());
    }

    format!("/{pointer}")
        .parse()
        .map_err(|e| ApiError::bad_request(format!("{e}")))
}
