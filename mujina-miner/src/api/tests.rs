use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use http::Request;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::{CancellationToken, DropGuard};
use tower::ServiceExt;

use super::commands::SchedulerCommand;
use super::server::build_router;
use crate::api_client::types::{MinerTelemetry, SourceTelemetry};
use crate::config::{Configuration, Location};
use crate::regulator::fake::FakeChip;
use crate::regulator::{Constraints, Consumer, RampRate, Regulator, RegulatorAttributes};
use crate::systree::{Claim, Cursor, Fault, MemberStatus, Origin, Setting, Tree, within};
use crate::types::Voltage;

/// Test fixtures returned by the router builder.
struct TestFixtures {
    router: Router,
    /// Cursor on the root of the router's tree for attaching
    /// attributes a test reads or writes.
    systree: Cursor,
    /// Sender for publishing updated miner telemetry.
    _miner_tx: watch::Sender<MinerTelemetry>,
    /// Receiver for commands sent by PATCH handlers.
    _cmd_rx: mpsc::Receiver<SchedulerCommand>,
}

fn build_test_router(miner_state: MinerTelemetry) -> TestFixtures {
    let configuration = Configuration::load(Location::Defaults).expect("defaults need no file");
    build_test_router_with_config(miner_state, configuration)
}

fn build_test_router_with_config(
    miner_state: MinerTelemetry,
    configuration: std::sync::Arc<Configuration>,
) -> TestFixtures {
    let (miner_tx, miner_rx) = watch::channel(miner_state);
    let (cmd_tx, cmd_rx) = mpsc::channel::<SchedulerCommand>(16);
    let systree = Tree::new(configuration.clone());

    TestFixtures {
        router: build_router(miner_rx, cmd_tx, systree.clone(), configuration),
        systree: systree.root(),
        _miner_tx: miner_tx,
        _cmd_rx: cmd_rx,
    }
}

async fn get(app: Router, uri: &str) -> (http::StatusCode, String) {
    send(app, "GET", uri, None).await
}

/// Sends one request and returns its status and body.
async fn send(
    app: Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (http::StatusCode, String) {
    let (status, _content_type, body) = send_with_headers(app, method, uri, body).await;
    (status, body)
}

/// Sends one request and returns its status, content-type header,
/// and body.
async fn send_with_headers(
    app: Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (http::StatusCode, Option<String>, String) {
    let request = Request::builder().method(method).uri(uri);
    let request = match body {
        Some(body) => request
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body.to_string())),
        None => request.body(axum::body::Body::empty()),
    };
    let resp = app.oneshot(request.unwrap()).await.unwrap();
    let status = resp.status();
    let content_type = resp
        .headers()
        .get(http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        content_type,
        String::from_utf8(body.to_vec()).unwrap(),
    )
}

/// Extracts the `"error"` string from a JSON error envelope.
fn error_message(body: &str) -> String {
    let parsed: Value = serde_json::from_str(body)
        .unwrap_or_else(|e| panic!("expected JSON error body, got {body:?}: {e}"));
    parsed["error"]
        .as_str()
        .unwrap_or_else(|| panic!("expected string `error` field in {parsed}"))
        .to_string()
}

/// Attaches a board with one reported value and one setting.
fn attach_a_board(systree: &Cursor) -> Setting<Option<f64>> {
    let board = systree.child("boards").child("cpu-miner-0");
    board.report("model", "CPU Miner".to_string());
    let core = board.child("regulators").child("core");
    core.report("voltage_v", Some(1.15));
    core.setting_checked("target_voltage_v", None, within(1.0..=1.3))
}

#[tokio::test]
async fn the_collection_of_boards_comes_from_the_tree() {
    let fixtures = build_test_router(MinerTelemetry::default());
    attach_a_board(&fixtures.systree);

    let (status, body) = get(fixtures.router.clone(), "/api/v0/boards").await;

    assert_eq!(status, 200);
    let boards: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(boards["cpu-miner-0"]["model"], "CPU Miner");
}

#[tokio::test]
async fn a_collection_with_no_member_reads_as_an_empty_object() {
    let fixtures = build_test_router(MinerTelemetry::default());
    fixtures.systree.collection("boards");

    let (status, body) = get(fixtures.router.clone(), "/api/v0/boards").await;

    assert_eq!(status, 200);
    assert_eq!(body, "{}");
}

#[tokio::test]
async fn one_board_comes_from_the_tree() {
    let fixtures = build_test_router(MinerTelemetry::default());
    attach_a_board(&fixtures.systree);

    let (status, body) = get(fixtures.router.clone(), "/api/v0/boards/cpu-miner-0").await;

    assert_eq!(status, 200);
    let board: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        board,
        json!({
            "model": "CPU Miner",
            "regulators": {"core": {"voltage_v": 1.15, "target_voltage_v": null}},
        })
    );
}

#[tokio::test]
async fn a_url_names_the_subtree_it_reads() {
    let fixtures = build_test_router(MinerTelemetry::default());
    attach_a_board(&fixtures.systree);

    let (status, body) = get(
        fixtures.router.clone(),
        "/api/v0/boards/cpu-miner-0/regulators/core",
    )
    .await;

    assert_eq!(status, 200);
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap(),
        json!({"voltage_v": 1.15, "target_voltage_v": null})
    );
}

#[tokio::test]
async fn a_url_names_one_attribute_as_readily_as_a_subtree() {
    let fixtures = build_test_router(MinerTelemetry::default());
    attach_a_board(&fixtures.systree);

    let (status, body) = get(
        fixtures.router.clone(),
        "/api/v0/boards/cpu-miner-0/regulators/core/voltage_v",
    )
    .await;

    assert_eq!(status, 200);
    assert_eq!(body, "1.15");
}

#[tokio::test]
async fn the_root_reads_the_whole_miner() {
    let fixtures = build_test_router(MinerTelemetry::default());
    attach_a_board(&fixtures.systree);

    let (status, body) = get(fixtures.router.clone(), "/api/v0").await;

    assert_eq!(status, 200);
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap(),
        json!({"boards": {"cpu-miner-0": {
            "model": "CPU Miner",
            "regulators": {"core": {"voltage_v": 1.15, "target_voltage_v": null}},
        }}})
    );
}

#[tokio::test]
async fn reading_a_path_with_no_attribute_is_not_found() {
    let fixtures = build_test_router(MinerTelemetry::default());

    let (status, content_type, body) = send_with_headers(
        fixtures.router.clone(),
        "GET",
        "/api/v0/boards/cpu-miner-9/regulators",
        None,
    )
    .await;

    assert_eq!(status, 404);
    assert_eq!(content_type.as_deref(), Some("application/json"));
    assert!(error_message(&body).contains("no attribute at"));
}

#[tokio::test]
async fn a_write_reaches_the_setting() {
    let fixtures = build_test_router(MinerTelemetry::default());
    let target = attach_a_board(&fixtures.systree);

    let (status, _body) = send(
        fixtures.router.clone(),
        "PUT",
        "/api/v0/boards/cpu-miner-0/regulators/core/target_voltage_v",
        Some(json!(1.2)),
    )
    .await;

    assert_eq!(status, 200);
    assert_eq!(target.get(), Some(1.2));
    assert_eq!(target.origin(), Origin::Api);
}

#[tokio::test]
async fn a_write_the_attribute_refuses_leaves_the_value_alone() {
    let fixtures = build_test_router(MinerTelemetry::default());
    let target = attach_a_board(&fixtures.systree);

    let (status, content_type, body) = send_with_headers(
        fixtures.router.clone(),
        "PUT",
        "/api/v0/boards/cpu-miner-0/regulators/core/target_voltage_v",
        Some(json!(2.0)),
    )
    .await;

    assert_eq!(status, 400);
    assert_eq!(content_type.as_deref(), Some("application/json"));
    let msg = error_message(&body);
    assert!(
        msg.contains("/regulators/core/target_voltage_v refuses the value"),
        "{msg}"
    );
    assert!(msg.contains("lies outside"), "{msg}");
    assert_eq!(target.get(), None);
}

#[tokio::test]
async fn a_client_cannot_write_what_the_daemon_reports() {
    let fixtures = build_test_router(MinerTelemetry::default());
    attach_a_board(&fixtures.systree);

    let (status, body) = send(
        fixtures.router.clone(),
        "PUT",
        "/api/v0/boards/cpu-miner-0/regulators/core/voltage_v",
        Some(json!(1.4)),
    )
    .await;

    assert_eq!(status, 400);
    assert!(!error_message(&body).is_empty());
}

#[tokio::test]
async fn a_write_to_a_path_where_nothing_is_is_not_found() {
    let fixtures = build_test_router(MinerTelemetry::default());
    attach_a_board(&fixtures.systree);

    let (status, body) = send(
        fixtures.router.clone(),
        "PUT",
        "/api/v0/boards/cpu-miner-9/regulators/core/target_voltage_v",
        Some(json!(1.2)),
    )
    .await;

    assert_eq!(status, 404);
    assert!(error_message(&body).contains("no attribute at"), "{body}");
}

#[tokio::test]
async fn a_write_to_a_branch_is_a_bad_request_that_says_so() {
    let fixtures = build_test_router(MinerTelemetry::default());
    attach_a_board(&fixtures.systree);

    let (status, body) = send(
        fixtures.router.clone(),
        "PUT",
        "/api/v0/boards/cpu-miner-0/regulators/core",
        Some(json!(1.2)),
    )
    .await;

    assert_eq!(status, 400);
    assert!(error_message(&body).contains("branch"), "{body}");
}

#[tokio::test]
async fn a_partial_document_with_a_name_that_matches_nothing_is_a_bad_request() {
    let fixtures = build_test_router(MinerTelemetry::default());
    let target = attach_a_board(&fixtures.systree);

    let (status, body) = send(
        fixtures.router.clone(),
        "PATCH",
        "/api/v0/boards/cpu-miner-0/regulators/core",
        Some(json!({"target_voltage_v": 1.2, "target_voltag_v": 1.2})),
    )
    .await;

    assert_eq!(status, 400);
    assert!(
        error_message(&body).contains("/regulators/core/target_voltag_v"),
        "{body}"
    );
    assert_eq!(target.get(), None);
}

#[tokio::test]
async fn a_partial_document_writes_only_what_it_names() {
    let fixtures = build_test_router(MinerTelemetry::default());
    let target = attach_a_board(&fixtures.systree);

    let (status, body) = send(
        fixtures.router.clone(),
        "PATCH",
        "/api/v0/boards/cpu-miner-0/regulators/core",
        Some(json!({"target_voltage_v": 1.25})),
    )
    .await;

    assert_eq!(status, 200);
    assert_eq!(target.get(), Some(1.25));
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap(),
        json!({"voltage_v": 1.15, "target_voltage_v": 1.25})
    );
}

/// Attaches a second regulator beside the board's core rail.
fn attach_a_second_rail(systree: &Cursor) -> Setting<Option<f64>> {
    systree
        .child("boards")
        .child("cpu-miner-0")
        .child("regulators")
        .child("aux")
        .setting_checked("target_voltage_v", None, within(1.0..=1.3))
}

#[tokio::test]
async fn a_partial_document_with_a_refused_value_writes_nothing() {
    let fixtures = build_test_router(MinerTelemetry::default());
    let target = attach_a_board(&fixtures.systree);
    let aux = attach_a_second_rail(&fixtures.systree);

    let (status, body) = send(
        fixtures.router.clone(),
        "PATCH",
        "/api/v0/boards/cpu-miner-0/regulators",
        Some(json!({
            "aux": {"target_voltage_v": 1.1},
            "core": {"target_voltage_v": 2.0},
        })),
    )
    .await;

    assert_eq!(status, 400);
    assert!(
        error_message(&body).contains("/regulators/core/target_voltage_v"),
        "{body}"
    );
    assert_eq!(aux.get(), None);
    assert_eq!(target.get(), None);
}

#[tokio::test]
async fn a_refusal_lists_each_value_refused() {
    let fixtures = build_test_router(MinerTelemetry::default());
    attach_a_board(&fixtures.systree);
    attach_a_second_rail(&fixtures.systree);

    let (status, body) = send(
        fixtures.router.clone(),
        "PATCH",
        "/api/v0/boards/cpu-miner-0/regulators",
        Some(json!({
            "aux": {"target_voltage_v": 0.5},
            "core": {"target_voltage_v": 2.0},
        })),
    )
    .await;

    assert_eq!(status, 400);
    let msg = error_message(&body);
    let refused: Vec<_> = msg.lines().collect();
    assert_eq!(refused.len(), 2, "{msg}");
    assert!(
        refused[0].contains("/regulators/aux/target_voltage_v"),
        "{msg}"
    );
    assert!(
        refused[1].contains("/regulators/core/target_voltage_v"),
        "{msg}"
    );
}

#[tokio::test]
async fn a_partial_document_with_a_pair_out_of_order_writes_nothing() {
    let fixtures = build_test_router(MinerTelemetry::default());
    let (minimum, maximum) = crate::testing::limits::attach_limits(
        &fixtures
            .systree
            .child("boards")
            .child("cpu-miner-0")
            .child("regulators")
            .child("core"),
    );

    let (status, body) = send(
        fixtures.router.clone(),
        "PATCH",
        "/api/v0/boards/cpu-miner-0/regulators/core",
        Some(json!({"target_min_voltage_v": 1.25, "target_max_voltage_v": 1.1})),
    )
    .await;

    assert_eq!(status, 400);
    let msg = error_message(&body);
    assert!(
        msg.contains("the minimum, 1.25, is above the maximum, 1.1"),
        "{msg}"
    );
    assert!(
        msg.contains("/regulators/core/target_min_voltage_v"),
        "{msg}"
    );
    assert!(
        msg.contains("/regulators/core/target_max_voltage_v"),
        "{msg}"
    );
    assert_eq!((minimum.get(), maximum.get()), (None, None));
}

/// A board's core regulator over a fake chip, in the router's
/// tree, with the client's bounds followed.
struct CoreRail {
    /// The consumer that stands for the board's hash thread.
    thread: Consumer,
    _follower: DropGuard,
}

/// The URL of the core regulator that [`attach_a_core_rail`]
/// attaches.
const CORE_RAIL: &str = "/api/v0/boards/cpu-miner-0/regulators/core";

fn mv(mv: i32) -> Voltage {
    Voltage::from_mv(mv)
}

/// Attaches a core regulator supporting 1.0--1.3 V with a hash
/// thread that requires 1.1 V.
async fn attach_a_core_rail(systree: &Cursor) -> CoreRail {
    let constraints = Constraints {
        voltage: mv(1000)..=mv(1300),
        ramp_rate: RampRate::INSTANT,
        turn_on_time: Duration::ZERO,
    };
    let regulator = Regulator::new(Box::new(FakeChip::default()), constraints);
    let mut thread = regulator.consumer("thread");
    thread.set_voltage(mv(1100)..=mv(1300)).await.unwrap();

    let core = systree
        .child("boards")
        .child("cpu-miner-0")
        .child("regulators")
        .child("core");
    let (_attrs, client_request) = RegulatorAttributes::attach(&core, &regulator);
    let cancel = CancellationToken::new();
    tokio::spawn(client_request.follow(cancel.clone()));

    CoreRail {
        thread,
        _follower: cancel.drop_guard(),
    }
}

#[tokio::test(start_paused = true)]
async fn a_voltage_bound_the_regulator_refuses_is_a_400_that_gives_the_voltage() {
    let fixtures = build_test_router(MinerTelemetry::default());
    let mut rail = attach_a_core_rail(&fixtures.systree).await;
    rail.thread.set_voltage(mv(1200)..=mv(1300)).await.unwrap();

    let (status, body) = send(
        fixtures.router.clone(),
        "PUT",
        &format!("{CORE_RAIL}/target_max_voltage_v"),
        Some(json!(1.1)),
    )
    .await;

    assert_eq!(status, 400);
    assert!(error_message(&body).contains("1.200 V"), "{body}");
}

#[tokio::test]
async fn a_partial_document_sent_to_a_leaf_is_its_value() {
    let fixtures = build_test_router(MinerTelemetry::default());
    let target = attach_a_board(&fixtures.systree);

    let (status, body) = send(
        fixtures.router.clone(),
        "PATCH",
        "/api/v0/boards/cpu-miner-0/regulators/core/target_voltage_v",
        Some(json!(1.2)),
    )
    .await;

    assert_eq!(status, 200);
    assert_eq!(body, "1.2");
    assert_eq!(target.get(), Some(1.2));
}

#[tokio::test]
async fn a_partial_document_can_be_sent_to_the_root() {
    let fixtures = build_test_router(MinerTelemetry::default());
    let target = attach_a_board(&fixtures.systree);

    let (status, body) = send(
        fixtures.router.clone(),
        "PATCH",
        "/api/v0",
        Some(json!({
            "boards": {"cpu-miner-0": {"regulators": {"core": {"target_voltage_v": 1.2}}}},
        })),
    )
    .await;

    assert_eq!(status, 200);
    assert_eq!(target.get(), Some(1.2));
    let miner: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        miner["boards"]["cpu-miner-0"]["regulators"]["core"]["target_voltage_v"],
        1.2
    );
}

#[tokio::test]
async fn an_empty_document_changes_nothing() {
    let fixtures = build_test_router(MinerTelemetry::default());
    let target = attach_a_board(&fixtures.systree);

    let (status, body) = send(
        fixtures.router.clone(),
        "PATCH",
        "/api/v0/boards/cpu-miner-0/regulators",
        Some(json!({})),
    )
    .await;
    let (missing, _body) = send(
        fixtures.router.clone(),
        "PATCH",
        "/api/v0/boards/gone/regulators",
        Some(json!({})),
    )
    .await;

    assert_eq!(status, 200);
    let rails: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(rails["core"]["voltage_v"], 1.15);
    assert_eq!(target.get(), None);
    assert_eq!(missing, 404);
}

#[tokio::test]
async fn empty_nested_patch_object_for_unknown_key_is_refused() {
    let fixtures = build_test_router(MinerTelemetry::default());
    let target = attach_a_board(&fixtures.systree);

    let (status, body) = send(
        fixtures.router.clone(),
        "PATCH",
        "/api/v0/boards/cpu-miner-0/regulators",
        Some(json!({"bogus": {}})),
    )
    .await;
    assert_eq!(status, 400);
    assert!(error_message(&body).contains("/regulators/bogus"), "{body}");

    // Mixing a valid leaf write with an unknown empty nested object
    // refuses the entire request.
    let (mixed_status, _body) = send(
        fixtures.router.clone(),
        "PATCH",
        "/api/v0/boards/cpu-miner-0/regulators",
        Some(json!({"core": {"target_voltage_v": 1.2}, "bogus": {}})),
    )
    .await;
    assert_eq!(mixed_status, 400);
    assert_eq!(target.get(), None);

    // An empty nested object matching an existing branch is a no-op.
    let (known_status, _body) = send(
        fixtures.router.clone(),
        "PATCH",
        "/api/v0/boards/cpu-miner-0/regulators",
        Some(json!({"core": {}})),
    )
    .await;
    assert_eq!(known_status, 200);
}

#[tokio::test]
async fn wildcard_get_patch_and_delete_render_matched_subtrees() {
    let fixtures = build_test_router(MinerTelemetry::default());
    let boards = fixtures.systree.collection("boards");
    let (board, _claim) = boards.member("emberone-00-abcd");
    board.report("model", "EmberOne00".to_string());
    let core = board.child("regulators").child("core");
    core.report("voltage_v", Some(1.15));
    let target = core.setting_checked("target_voltage_v", None, within(1.0..=1.3));
    let thread = board.child("threads").child("0");
    thread.report("hashes_per_s", 500u64);

    // Wildcard GET on a collection member renders the full board
    // subtree.
    let (status, body) = get(fixtures.router.clone(), "/api/v0/boards/*").await;
    assert_eq!(status, 200);
    let matched: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(matched["/boards/emberone-00-abcd"]["model"], "EmberOne00");
    assert_eq!(
        matched["/boards/emberone-00-abcd"]["threads"]["0"]["hashes_per_s"],
        500
    );

    // Wildcard GET on nested branch paths renders each matched thread
    // subtree.
    let (status, body) = get(
        fixtures.router.clone(),
        "/api/v0/boards/emberone-00-*/threads/*",
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap(),
        json!({"/boards/emberone-00-abcd/threads/0": {"hashes_per_s": 500}})
    );

    // Wildcard PATCH writes the rule and returns the matched subtrees.
    let (status, body) = send(
        fixtures.router.clone(),
        "PATCH",
        "/api/v0/boards/*/regulators/core",
        Some(json!({"target_voltage_v": 1.2})),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(target.get(), Some(1.2));
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap(),
        json!({"/boards/emberone-00-abcd/regulators/core": {"voltage_v": 1.15, "target_voltage_v": 1.2}})
    );

    // Empty {} PATCH on a wildcard URL returns the matched subtrees
    // (200, not 404).
    let (status, body) = send(
        fixtures.router.clone(),
        "PATCH",
        "/api/v0/boards/*/regulators/core",
        Some(json!({})),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap(),
        json!({"/boards/emberone-00-abcd/regulators/core": {"voltage_v": 1.15, "target_voltage_v": 1.2}})
    );

    // Wildcard DELETE on a branch forgets the rule and returns matched
    // subtrees.
    let (status, body) = send(fixtures.router.clone(), "DELETE", "/api/v0/boards/*", None).await;
    assert_eq!(status, 200);
    assert_eq!(target.get(), None);
    let after: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        after["/boards/emberone-00-abcd"]["regulators"]["core"]["target_voltage_v"],
        Value::Null
    );
}

#[tokio::test]
async fn wildcard_descending_below_a_leaf_returns_400() {
    let fixtures = build_test_router(MinerTelemetry::default());
    attach_a_board(&fixtures.systree);

    let (status, body) = send(
        fixtures.router.clone(),
        "PUT",
        "/api/v0/boards/*/regulators/core/target_voltage_v/bogus",
        Some(json!(1.2)),
    )
    .await;

    assert_eq!(status, 400);
    assert!(error_message(&body).contains("not a branch"), "{body}");
}

#[tokio::test]
async fn delete_uncovering_a_pair_conflict_returns_400_and_preserves_state() {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "mujina-api-d7-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("config.yaml"),
        "boards:\n  \"*\":\n    regulators:\n      core:\n        \
         target_min_voltage_v: 1.25\n        target_max_voltage_v: 1.3\n",
    )
    .unwrap();

    let configuration = Configuration::load(Location::Directory(dir.clone())).unwrap();
    let fixtures = build_test_router_with_config(MinerTelemetry::default(), configuration);
    let (minimum, maximum) = crate::testing::limits::attach_limits(
        &fixtures
            .systree
            .child("boards")
            .child("cpu-miner-0")
            .child("regulators")
            .child("core"),
    );

    let (status, _) = send(
        fixtures.router.clone(),
        "PATCH",
        "/api/v0/boards/cpu-miner-0/regulators/core",
        Some(json!({"target_min_voltage_v": 1.0, "target_max_voltage_v": 1.15})),
    )
    .await;
    assert_eq!(status, 200);

    let (status, body) = send(
        fixtures.router.clone(),
        "DELETE",
        "/api/v0/boards/cpu-miner-0/regulators/core/target_min_voltage_v",
        None,
    )
    .await;
    assert_eq!(status, 400);
    assert!(error_message(&body).contains("above"), "{body}");
    assert_eq!((minimum.get(), maximum.get()), (Some(1.0), Some(1.15)));

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn openapi_spec_exposes_generic_systree_routes() {
    let fixtures = build_test_router(MinerTelemetry::default());

    let (status, body) = get(fixtures.router.clone(), "/api/v0/openapi.json").await;

    assert_eq!(status, 200);
    let spec: Value = serde_json::from_str(&body).unwrap();
    let paths = spec["paths"].as_object().expect("openapi paths object");
    assert!(
        paths.contains_key("/api/v0/") || paths.contains_key("/api/v0"),
        "missing root systree path in {paths:?}"
    );
    let tree_path = paths
        .get("/api/v0/{path}")
        .expect("missing /api/v0/{path} in openapi paths");
    for method in ["get", "put", "patch", "delete"] {
        assert!(
            tree_path.get(method).is_some(),
            "missing {method} on /api/v0/{{path}}"
        );
    }
}

/// Claims a board whose setting drops the claim, from another
/// thread, while a write to the setting is checked.
fn claim_a_board_that_leaves_during_a_write(systree: &Cursor) {
    let (board, claim) = systree.collection("boards").member("cpu-miner-0");
    let (checking, has_checked) = std::sync::mpsc::channel();
    board.child("regulators").child("core").setting_checked(
        "target_voltage_v",
        None::<f64>,
        move |_| {
            let _ = checking.send(());
            // Long enough for the claim to wait on the tree, so
            // it drops as soon as the check lets go.
            std::thread::sleep(Duration::from_millis(50));
            Ok(())
        },
    );
    std::thread::spawn(move || {
        if has_checked.recv().is_ok() {
            drop(claim);
        }
    });
}

#[tokio::test]
async fn a_write_keeps_a_board_that_leaves_during_the_transaction() {
    let put = build_test_router(MinerTelemetry::default());
    claim_a_board_that_leaves_during_a_write(&put.systree);
    let patch = build_test_router(MinerTelemetry::default());
    claim_a_board_that_leaves_during_a_write(&patch.systree);

    let put = send(
        put.router.clone(),
        "PUT",
        "/api/v0/boards/cpu-miner-0/regulators/core/target_voltage_v",
        Some(json!(1.2)),
    )
    .await;
    let patch = send(
        patch.router.clone(),
        "PATCH",
        "/api/v0/boards/cpu-miner-0/regulators",
        Some(json!({"core": {"target_voltage_v": 1.2}})),
    )
    .await;

    assert_eq!(put.0, 200);
    assert_eq!(put.1, "1.2");
    assert_eq!(patch.0, 200);
    assert_eq!(
        serde_json::from_str::<Value>(&patch.1).unwrap(),
        json!({"core": {"target_voltage_v": 1.2}})
    );
}

#[tokio::test]
async fn a_delete_returns_a_setting_to_the_layer_beneath() {
    let fixtures = build_test_router(MinerTelemetry::default());
    let target = attach_a_board(&fixtures.systree);
    let uri = "/api/v0/boards/cpu-miner-0/regulators/core/target_voltage_v";
    send(fixtures.router.clone(), "PUT", uri, Some(json!(1.2))).await;

    let (status, body) = send(fixtures.router.clone(), "DELETE", uri, None).await;

    assert_eq!(status, 200);
    assert_eq!(body, "null", "the answer is the value now in effect");
    assert_eq!(target.get(), None);
    assert_eq!(target.origin(), Origin::Builtin);
}

#[tokio::test]
async fn a_delete_on_a_branch_forgets_what_was_written_under_it() {
    let fixtures = build_test_router(MinerTelemetry::default());
    let target = attach_a_board(&fixtures.systree);
    let aux = attach_a_second_rail(&fixtures.systree);
    let rails = "/api/v0/boards/cpu-miner-0/regulators";
    send(
        fixtures.router.clone(),
        "PATCH",
        rails,
        Some(json!({
            "aux": {"target_voltage_v": 1.1},
            "core": {"target_voltage_v": 1.2},
        })),
    )
    .await;

    let (status, body) = send(fixtures.router.clone(), "DELETE", rails, None).await;

    assert_eq!(status, 200);
    assert_eq!((target.get(), aux.get()), (None, None));
    let now: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(now["core"]["target_voltage_v"], Value::Null);
    assert_eq!(now["core"]["voltage_v"], 1.15);
}

#[tokio::test]
async fn a_delete_on_a_branch_leaves_a_rule_over_it_in_place() {
    let fixtures = build_test_router(MinerTelemetry::default());
    let target = attach_a_board(&fixtures.systree);
    let rule = "/api/v0/boards/*/regulators/core/target_voltage_v";
    let own = "/api/v0/boards/cpu-miner-0/regulators/core/target_voltage_v";
    send(fixtures.router.clone(), "PUT", rule, Some(json!(1.1))).await;
    send(fixtures.router.clone(), "PUT", own, Some(json!(1.2))).await;

    let (status, _body) = send(
        fixtures.router.clone(),
        "DELETE",
        "/api/v0/boards/cpu-miner-0/regulators",
        None,
    )
    .await;

    assert_eq!(status, 200);
    assert_eq!(target.get(), Some(1.1));
}

#[tokio::test]
async fn a_delete_of_a_rule_answers_with_what_each_attribute_holds_now() {
    let fixtures = build_test_router(MinerTelemetry::default());
    let target = attach_a_board(&fixtures.systree);
    let rule = "/api/v0/boards/*/regulators/core/target_voltage_v";
    send(fixtures.router.clone(), "PUT", rule, Some(json!(1.1))).await;

    let (status, body) = send(fixtures.router.clone(), "DELETE", rule, None).await;

    assert_eq!(status, 200);
    assert_eq!(target.get(), None);
    let now: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        now,
        json!({"/boards/cpu-miner-0/regulators/core/target_voltage_v": null})
    );
}

#[tokio::test]
async fn a_delete_that_leaves_nothing_answers_with_no_content() {
    let fixtures = build_test_router(MinerTelemetry::default());
    let (rack, claim) = fixtures.systree.collection("racks").member("rack-0");
    rack.child("regulators").child("core").setting_checked(
        "target_voltage_v",
        None,
        within(1.0..=1.3),
    );
    let uri = "/api/v0/racks/rack-0";
    send(
        fixtures.router.clone(),
        "PUT",
        "/api/v0/racks/rack-0/regulators/core/target_voltage_v",
        Some(json!(1.2)),
    )
    .await;
    drop(claim);

    let (status, body) = send(fixtures.router.clone(), "DELETE", uri, None).await;
    let (after, _) = get(fixtures.router.clone(), uri).await;

    assert_eq!(status, 204);
    assert_eq!(body, "");
    assert_eq!(after, 404, "the member went with its last entry");
}

#[tokio::test]
async fn deleting_what_was_never_written_is_not_found() {
    let fixtures = build_test_router(MinerTelemetry::default());
    attach_a_board(&fixtures.systree);

    let (status, body) = send(
        fixtures.router.clone(),
        "DELETE",
        "/api/v0/boards/cpu-miner-0/regulators/core/target_voltage_v",
        None,
    )
    .await;

    assert_eq!(status, 404);
    assert!(error_message(&body).contains("nothing was saved"));
}

#[tokio::test]
async fn a_read_names_where_each_setting_came_from_when_asked() {
    let fixtures = build_test_router(MinerTelemetry::default());
    attach_a_board(&fixtures.systree);
    let path = "/boards/cpu-miner-0/regulators/core/target_voltage_v";
    send(
        fixtures.router.clone(),
        "PUT",
        &format!("/api/v0{path}"),
        Some(json!(1.2)),
    )
    .await;

    let (status, body) = get(
        fixtures.router.clone(),
        "/api/v0/boards/cpu-miner-0/regulators/core?origins=true",
    )
    .await;

    assert_eq!(status, 200);
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap(),
        json!({
            "values": {"voltage_v": 1.15, "target_voltage_v": 1.2},
            "origins": {path: "api"},
        })
    );
}

#[tokio::test]
async fn a_standing_rule_reaches_each_matching_attribute() {
    let fixtures = build_test_router(MinerTelemetry::default());
    let target = attach_a_board(&fixtures.systree);

    let (status, body) = send(
        fixtures.router.clone(),
        "PUT",
        "/api/v0/boards/*/regulators/core/target_voltage_v",
        Some(json!(1.1)),
    )
    .await;

    assert_eq!(status, 200);
    assert_eq!(target.get(), Some(1.1));
    let reached: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        reached,
        json!({"/boards/cpu-miner-0/regulators/core/target_voltage_v": 1.1})
    );
}

#[tokio::test]
async fn a_read_of_a_rule_answers_as_a_write_of_it_does() {
    let fixtures = build_test_router(MinerTelemetry::default());
    attach_a_board(&fixtures.systree);
    let rule = "/api/v0/boards/*/regulators/core/target_voltage_v";
    let (_status, written) = send(fixtures.router.clone(), "PUT", rule, Some(json!(1.1))).await;

    let (status, read) = get(fixtures.router.clone(), rule).await;
    let (_status, origins) = get(fixtures.router.clone(), &format!("{rule}?origins=true")).await;
    let (nothing, empty) = get(fixtures.router.clone(), "/api/v0/racks/*/model").await;

    assert_eq!(status, 200);
    assert_eq!(read, written);
    assert_eq!(
        serde_json::from_str::<Value>(&origins).unwrap(),
        json!({
            "values": {"/boards/cpu-miner-0/regulators/core/target_voltage_v": 1.1},
            "origins": {"/boards/cpu-miner-0/regulators/core/target_voltage_v": "api"},
        })
    );
    assert_eq!((nothing, empty.as_str()), (200.try_into().unwrap(), "{}"));
}

#[tokio::test]
async fn a_standing_rule_an_attribute_refuses_is_not_stored() {
    let fixtures = build_test_router(MinerTelemetry::default());
    let target = attach_a_board(&fixtures.systree);

    let (status, body) = send(
        fixtures.router.clone(),
        "PUT",
        "/api/v0/boards/*/regulators/core/target_voltage_v",
        Some(json!(2.0)),
    )
    .await;

    assert_eq!(status, 400);
    assert!(
        error_message(&body).contains("/boards/cpu-miner-0/regulators/core/target_voltage_v"),
        "the refusal says which attribute refused: {body}"
    );
    assert_eq!(target.get(), None);
    let later = fixtures
        .systree
        .child("boards")
        .child("cpu-miner-1")
        .child("regulators")
        .child("core")
        .setting("target_voltage_v", None::<f64>);
    assert_eq!(later.get(), None, "the rule was kept for later boards");
}

#[tokio::test]
async fn a_standing_rule_cannot_name_what_the_daemon_reports() {
    let fixtures = build_test_router(MinerTelemetry::default());
    attach_a_board(&fixtures.systree);

    let (status, body) = send(
        fixtures.router.clone(),
        "PUT",
        "/api/v0/boards/*/regulators/core/voltage_v",
        Some(json!(1.4)),
    )
    .await;

    assert_eq!(status, 400);
    assert!(!error_message(&body).is_empty());
}

#[tokio::test]
async fn a_standing_rule_that_reaches_nothing_says_so_and_waits() {
    let fixtures = build_test_router(MinerTelemetry::default());

    let (status, body) = send(
        fixtures.router.clone(),
        "PUT",
        "/api/v0/boards/*/regulators/core/target_voltage_v",
        Some(json!(1.1)),
    )
    .await;

    assert_eq!(status, 200);
    assert_eq!(body, "{}");
    assert_eq!(attach_a_board(&fixtures.systree).get(), Some(1.1));
}

#[tokio::test]
async fn a_put_of_a_mapping_is_refused_even_where_a_rule_matches_nothing() {
    let fixtures = build_test_router(MinerTelemetry::default());

    let (status, body) = send(
        fixtures.router.clone(),
        "PUT",
        "/api/v0/boards/*/regulators",
        Some(json!({"core": {"target_voltage_v": 1.1}})),
    )
    .await;

    let (under, _body) = send(
        fixtures.router.clone(),
        "PUT",
        "/api/v0/boards/*/regulators/core/target_voltage_v",
        Some(json!(1.1)),
    )
    .await;

    assert_eq!(status, 400);
    assert!(
        error_message(&body).contains("PATCH"),
        "the refusal points to PATCH: {body}"
    );
    assert_eq!(under, 200, "the saved mapping crosses the leaf");
}

#[tokio::test]
async fn a_standing_rule_that_matches_a_branch_is_refused() {
    let fixtures = build_test_router(MinerTelemetry::default());
    attach_a_board(&fixtures.systree);

    let (status, body) = send(
        fixtures.router.clone(),
        "PUT",
        "/api/v0/boards/*/regulators",
        Some(json!(5)),
    )
    .await;

    assert_eq!(status, 400);
    let msg = error_message(&body);
    assert!(msg.contains("/boards/cpu-miner-0/regulators"), "{msg}");
    assert!(msg.contains("branch"), "{msg}");
}

#[tokio::test]
async fn a_write_that_crosses_a_saved_entry_is_refused() {
    let fixtures = build_test_router(MinerTelemetry::default());
    let (status, _body) = send(
        fixtures.router.clone(),
        "PUT",
        "/api/v0/boards/*/regulators",
        Some(json!(5)),
    )
    .await;
    assert_eq!(status, 200, "a rule waits for what it names");
    let target = attach_a_board(&fixtures.systree);

    let (status, body) = send(
        fixtures.router.clone(),
        "PUT",
        "/api/v0/boards/*/regulators/core/target_voltage_v",
        Some(json!(1.1)),
    )
    .await;

    assert_eq!(status, 400);
    assert!(
        error_message(&body).contains("/boards/*/regulators"),
        "the refusal names the entry: {body}"
    );
    assert_eq!(target.get(), None);
}

/// A board that has failed, in the router's tree.
struct FaultedBoard {
    claim: Claim,
    fault: Fault<String>,
    target: Setting<Option<f64>>,
}

/// The URL of the board that [`claim_a_faulted_board`] claims.
const FAULTED_BOARD: &str = "/api/v0/boards/cpu-miner-0";

/// Error message returned when clearing a fault on a hot board.
const STILL_HOT: &str = "the chip is still at 90 C";

/// Claims a board with one setting and raises its fault.
///
/// When `still_hot` is true, clearing the fault is rejected.
fn claim_a_faulted_board(systree: &Cursor, still_hot: bool) -> FaultedBoard {
    let (board, claim) = systree.collection("boards").member("cpu-miner-0");
    let target = board.child("regulators").child("core").setting_checked(
        "target_voltage_v",
        None,
        within(1.0..=1.3),
    );
    let fault = board.fault_checked("fault", claim.status(), move || {
        if still_hot {
            Err(STILL_HOT.to_string())
        } else {
            Ok(())
        }
    });
    board.write().raise(&fault, "over_temperature".to_string());

    FaultedBoard {
        claim,
        fault,
        target,
    }
}

impl FaultedBoard {
    /// Returns the fault and the status together.
    fn state(&self) -> (Option<String>, MemberStatus) {
        (self.fault.get(), self.claim.status().get())
    }

    /// Returns the state the board was claimed in.
    fn faulted() -> (Option<String>, MemberStatus) {
        (Some("over_temperature".to_string()), MemberStatus::Faulted)
    }
}

#[tokio::test]
async fn a_board_that_failed_reads_faulted_with_the_reason() {
    let fixtures = build_test_router(MinerTelemetry::default());
    let _board = claim_a_faulted_board(&fixtures.systree, false);

    let (status, body) = get(fixtures.router.clone(), FAULTED_BOARD).await;

    assert_eq!(status, 200);
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap(),
        json!({
            "fault": "over_temperature",
            "status": "faulted",
            "regulators": {"core": {"target_voltage_v": null}},
        })
    );
}

#[tokio::test]
async fn a_put_of_null_clears_a_fault_and_the_board_reads_present() {
    let fixtures = build_test_router(MinerTelemetry::default());
    let board = claim_a_faulted_board(&fixtures.systree, false);

    let (status, body) = send(
        fixtures.router.clone(),
        "PUT",
        &format!("{FAULTED_BOARD}/fault"),
        Some(Value::Null),
    )
    .await;

    assert_eq!(status, 200);
    assert_eq!(body, "null");
    assert_eq!(board.state(), (None, MemberStatus::Present));
    let (_status, body) = get(fixtures.router.clone(), FAULTED_BOARD).await;
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap(),
        json!({
            "fault": null,
            "status": "present",
            "regulators": {"core": {"target_voltage_v": null}},
        })
    );
}

#[tokio::test]
async fn a_partial_document_writes_a_setting_and_clears_a_fault() {
    let fixtures = build_test_router(MinerTelemetry::default());
    let board = claim_a_faulted_board(&fixtures.systree, false);

    let (status, body) = send(
        fixtures.router.clone(),
        "PATCH",
        FAULTED_BOARD,
        Some(json!({
            "fault": null,
            "regulators": {"core": {"target_voltage_v": 1.2}},
        })),
    )
    .await;

    assert_eq!(status, 200);
    assert_eq!(board.target.get(), Some(1.2));
    assert_eq!(board.state(), (None, MemberStatus::Present));
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap(),
        json!({
            "fault": null,
            "status": "present",
            "regulators": {"core": {"target_voltage_v": 1.2}},
        })
    );
}

#[tokio::test]
async fn a_partial_document_with_a_refused_value_clears_nothing() {
    let fixtures = build_test_router(MinerTelemetry::default());
    let board = claim_a_faulted_board(&fixtures.systree, false);

    let (status, body) = send(
        fixtures.router.clone(),
        "PATCH",
        FAULTED_BOARD,
        Some(json!({
            "fault": null,
            "regulators": {"core": {"target_voltage_v": 2.0}},
        })),
    )
    .await;

    assert_eq!(status, 400);
    assert!(
        error_message(&body).contains("/regulators/core/target_voltage_v"),
        "{body}"
    );
    assert_eq!(board.state(), FaultedBoard::faulted());
    assert_eq!(board.target.get(), None);
}

#[tokio::test]
async fn a_partial_document_with_a_refused_clear_writes_nothing() {
    let fixtures = build_test_router(MinerTelemetry::default());
    let board = claim_a_faulted_board(&fixtures.systree, true);

    let (status, body) = send(
        fixtures.router.clone(),
        "PATCH",
        FAULTED_BOARD,
        Some(json!({
            "fault": null,
            "regulators": {"core": {"target_voltage_v": 1.2}},
        })),
    )
    .await;

    assert_eq!(status, 400);
    assert!(error_message(&body).contains(STILL_HOT), "{body}");
    assert_eq!(board.target.get(), None);
    assert_eq!(board.state(), FaultedBoard::faulted());
}

#[tokio::test]
async fn health_returns_ok() {
    let fixtures = build_test_router(MinerTelemetry::default());
    let (status, body) = get(fixtures.router.clone(), "/api/v0/health").await;
    assert_eq!(status, 200);
    assert_eq!(body, "OK");
}

#[tokio::test]
async fn the_miner_document_holds_the_scheduler_totals() {
    let miner_state = MinerTelemetry {
        uptime_secs: 42,
        hashrate: 1_000_000,
        shares_submitted: 5,
        sources: vec![SourceTelemetry {
            name: "pool".into(),
            url: Some("stratum+tcp://localhost:3333".into()),
            ..Default::default()
        }],
        ..Default::default()
    };
    let fixtures = build_test_router(miner_state);

    let (status, body) = get(fixtures.router.clone(), "/api/v0/miner").await;
    assert_eq!(status, 200);

    let state: MinerTelemetry = serde_json::from_str(&body).unwrap();
    assert_eq!(state.uptime_secs, 42);
    assert_eq!(state.hashrate, 1_000_000);
    assert_eq!(state.shares_submitted, 5);
    assert_eq!(state.sources.len(), 1);
    assert_eq!(state.sources[0].name, "pool");
}

#[tokio::test]
async fn sources_returns_list() {
    let miner_state = MinerTelemetry {
        sources: vec![
            SourceTelemetry {
                name: "pool-a".into(),
                url: Some("stratum+tcp://a:3333".into()),
                ..Default::default()
            },
            SourceTelemetry {
                name: "pool-b".into(),
                url: None,
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let fixtures = build_test_router(miner_state);

    let (status, body) = get(fixtures.router.clone(), "/api/v0/sources").await;
    assert_eq!(status, 200);

    let sources: Vec<SourceTelemetry> = serde_json::from_str(&body).unwrap();
    assert_eq!(sources.len(), 2);
    assert_eq!(sources[0].name, "pool-a");
    assert_eq!(sources[0].url.as_deref(), Some("stratum+tcp://a:3333"));
    assert_eq!(sources[1].name, "pool-b");
    assert_eq!(sources[1].url, None);
}

#[tokio::test]
async fn source_by_name_returns_match() {
    let miner_state = MinerTelemetry {
        sources: vec![SourceTelemetry {
            name: "my-pool".into(),
            url: Some("stratum+tcp://pool:3333".into()),
            ..Default::default()
        }],
        ..Default::default()
    };
    let fixtures = build_test_router(miner_state);

    let (status, body) = get(fixtures.router.clone(), "/api/v0/sources/my-pool").await;
    assert_eq!(status, 200);

    let source: SourceTelemetry = serde_json::from_str(&body).unwrap();
    assert_eq!(source.name, "my-pool");
    assert_eq!(source.url.as_deref(), Some("stratum+tcp://pool:3333"));
}

#[tokio::test]
async fn source_by_name_returns_404_with_json_error_when_missing() {
    let fixtures = build_test_router(MinerTelemetry::default());
    let (status, content_type, body) = send_with_headers(
        fixtures.router.clone(),
        "GET",
        "/api/v0/sources/nonexistent",
        None,
    )
    .await;
    assert_eq!(status, 404);
    assert_eq!(content_type.as_deref(), Some("application/json"));
    assert!(error_message(&body).contains("nonexistent"), "{body}");
}

#[tokio::test]
async fn source_difficulty_serializes_as_f64() {
    let miner_state = MinerTelemetry {
        sources: vec![SourceTelemetry {
            name: "pool".into(),
            difficulty: Some(2048.5),
            ..Default::default()
        }],
        ..Default::default()
    };
    let fixtures = build_test_router(miner_state);

    let (status, body) = get(fixtures.router.clone(), "/api/v0/sources/pool").await;
    assert_eq!(status, 200);

    let source: SourceTelemetry = serde_json::from_str(&body).unwrap();
    assert_eq!(source.difficulty, Some(2048.5));
}

#[tokio::test]
async fn unknown_route_returns_404() {
    let fixtures = build_test_router(MinerTelemetry::default());
    let (status, body) = get(fixtures.router.clone(), "/api/v0/nope").await;
    assert_eq!(status, 404);
    assert!(error_message(&body).contains("no attribute at"));
}
