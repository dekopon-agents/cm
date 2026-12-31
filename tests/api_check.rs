//! `cm api check` against a stand-in API serving `/openapi.json`.

#![allow(clippy::disallowed_methods)]

mod common;

use common::{StandIn, cm, text};
use serde_json::{Value, json};

const DOCUMENT: &str = include_str!("../openapi/cm-api.json");

fn document() -> Value {
    serde_json::from_str(DOCUMENT).unwrap()
}

fn claim_view(document: &mut Value) -> &mut Value {
    &mut document["components"]["schemas"]["StateView_ClaimView"]
}

/// Runs `cm api check` against a stand-in serving `live`, with no token anywhere.
fn check(live: Value) -> (bool, String, StandIn) {
    let api = StandIn::start(move |req, _| match req.path.as_str() {
        "/openapi.json" => (200, live.to_string()),
        _ => (404, common::problem("no_path", "no such route")),
    });
    let tokens = tempfile::tempdir().unwrap();
    let out = cm(&api.url, tokens.path(), &["api", "check"]);
    let (stdout, stderr) = text(&out);
    (out.status.success(), format!("{stdout}{stderr}"), api)
}

fn accepted(live: Value) {
    let (ok, said, api) = check(live);
    assert!(ok, "{said}");
    let requests = api.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].header("authorization"), None);
}

/// The one line the check refuses with.
fn refused(live: Value) -> String {
    let (ok, said, _) = check(live);
    assert!(!ok, "{said}");
    assert_eq!(said.lines().count(), 1, "{said}");
    said
}

#[test]
fn the_vendored_document_with_moves_limbo_card_notes_and_run_provenance_is_accepted() {
    let live = document();
    let schemas = &live["components"]["schemas"];
    for (path, method, operation) in [
        ("archive", "post", "archive_cards"),
        ("unarchive", "post", "unarchive_cards"),
        ("ended", "get", "get_ended"),
    ] {
        let route = format!("/v1/epochs/{{epoch}}/{path}");
        assert_eq!(live["paths"][route][method]["operationId"], operation);
    }
    assert!(
        schemas["MoveWord"]["enum"]
            .as_array()
            .unwrap()
            .contains(&json!("replace"))
    );
    assert_eq!(
        schemas["MoveBody"]["properties"]["card"]["$ref"],
        "#/components/schemas/ChildBody"
    );
    assert_eq!(
        live["paths"]["/v1/moves"]["post"]["operationId"],
        "move_cards"
    );
    assert_eq!(
        live["paths"]["/v1/limbo"]["get"]["operationId"],
        "get_limbo"
    );
    assert_eq!(
        live["paths"]["/v1/epochs/{epoch}/cards/{card}/notes"]["post"]["operationId"],
        "add_card_note"
    );
    assert_eq!(
        live["paths"]["/v1/epochs/{epoch}/runs/{id}/provenance"]["get"]["operationId"],
        "get_run_provenance"
    );
    assert!(schemas["QuotaCredential"].is_object());
    assert_eq!(
        live["paths"]["/v1/epochs/{epoch}/quota/admit"]["post"]["operationId"],
        "admit_quota"
    );
    assert_eq!(
        schemas["CheckMade"]["properties"]["pins"]["items"]["$ref"],
        "#/components/schemas/RecipePin"
    );
    let codes = &live["components"]["schemas"]["Problem_Plain"]["properties"]["code"]["enum"];
    for code in [
        "archive_live",
        "archive_subject",
        "move_open",
        "move_split",
        "move_stale",
        "no_such_run",
        "lane_holds_cards",
        "lane_was_dropped",
        "source_full",
        "source_owned",
        "source_unavailable",
    ] {
        assert!(codes.as_array().unwrap().contains(&json!(code)));
    }
    accepted(live);
}

#[test]
fn a_document_that_differs_only_in_its_info_version_is_accepted() {
    let mut live = document();
    live["info"]["version"] = json!("99.0.0");
    accepted(live);
}

#[test]
fn a_property_the_client_requires_and_the_api_lacks_is_refused() {
    let mut live = document();
    let view = claim_view(&mut live);
    view["properties"].as_object_mut().unwrap().remove("launch");
    view["required"] = json!(["kind", "generation", "cut"]);
    let said = refused(live);
    assert!(
        said.contains("StateView_ClaimView: this cm requires `launch`"),
        "{said}"
    );
}

#[test]
fn a_property_the_api_sends_and_the_client_does_not_list_is_refused() {
    let mut live = document();
    claim_view(&mut live)["properties"]["unknown_field"] = json!({"type": "string"});
    let said = refused(live);
    assert!(
        said.contains("StateView_ClaimView: the API sends `unknown_field`"),
        "{said}"
    );
}

/// `named` is optional in the client's `StateView_ClaimView`.
#[test]
fn a_property_the_client_knows_as_optional_is_accepted_sent_or_not() {
    let mut lacking = document();
    let view = claim_view(&mut lacking);
    assert!(view["properties"].get("named").is_some());
    assert!(
        !view["required"]
            .as_array()
            .unwrap()
            .contains(&json!("named"))
    );
    view["properties"].as_object_mut().unwrap().remove("named");
    accepted(lacking);
    let mut required = document();
    let needed = claim_view(&mut required)["required"]
        .as_array_mut()
        .unwrap();
    needed.push(json!("named"));
    accepted(required);
}

#[test]
fn a_path_the_api_lacks_is_refused_by_name() {
    let mut live = document();
    live["paths"]
        .as_object_mut()
        .unwrap()
        .remove("/v1/epochs/{epoch}/board");
    let said = refused(live);
    assert!(said.contains("GET /v1/epochs/{epoch}/board"), "{said}");
}

#[test]
fn several_refusals_name_the_first_sorted_and_count_the_rest() {
    let mut live = document();
    claim_view(&mut live)["properties"]["unknown_field"] = json!({"type": "string"});
    live["paths"]
        .as_object_mut()
        .unwrap()
        .remove("/v1/epochs/{epoch}/board");
    let said = refused(live);
    assert!(said.contains("GET /v1/epochs/{epoch}/board"), "{said}");
    assert!(said.contains("(and 1 more)"), "{said}");
    assert!(!said.contains("StateView_ClaimView"), "{said}");
}

#[test]
fn no_document_is_no_answer() {
    let api = StandIn::start(|_, _| (404, common::problem("no_path", "no such route")));
    let tokens = tempfile::tempdir().unwrap();
    let out = cm(&api.url, tokens.path(), &["api", "check"]);
    let (_, stderr) = text(&out);
    assert!(!out.status.success());
    assert!(stderr.contains("GET /openapi.json"), "{stderr}");
    let out = cm("http://127.0.0.1:1", tokens.path(), &["api", "check"]);
    assert!(!out.status.success());
    assert!(text(&out).1.contains("did not answer"), "{:?}", text(&out));
}

#[test]
fn grant_format_must_be_present_numeric_and_match() {
    for value in [
        json!({}),
        json!({"format":null}),
        json!({"format":"1"}),
        json!({"format":2}),
    ] {
        let mut live = document();
        live["x-cm-grants"] = value;
        assert!(refused(live).contains("x-cm-grants.format"));
    }
    let mut live = document();
    live.as_object_mut().unwrap().remove("x-cm-grants");
    assert!(refused(live).contains("x-cm-grants.format"));
}

#[test]
fn parking_and_the_earlier_release_shapes_are_both_readable() {
    let mut before = document();
    let schemas = &mut before["components"]["schemas"];
    assert_eq!(
        schemas["EditBody_ParkBody"]["properties"]["change"]["enum"],
        json!(["park"])
    );
    assert_eq!(
        schemas["EditBody_UnparkBody"]["properties"]["change"]["enum"],
        json!(["unpark"])
    );
    assert_eq!(
        schemas["ReleaseBody"]["properties"]["until"]["$ref"],
        "#/components/schemas/UntilBody"
    );
    for name in ["parked", "at", "claim", "note", "pull"] {
        assert!(
            schemas["Outside"]["properties"]
                .as_object_mut()
                .unwrap()
                .remove(name)
                .is_some()
        );
    }
    schemas["ReleaseBody"]["required"] = json!(["reason"]);
    for name in ["ReleaseBody", "EventView_ReleaseView"] {
        for field in ["until", "note"] {
            schemas[name]["properties"]
                .as_object_mut()
                .unwrap()
                .remove(field);
        }
    }
    schemas["ReleaseFact"]["properties"]["kind"]["$ref"] =
        json!("#/components/schemas/ReleaseKind");
    schemas["ReleaseFact"]["required"]
        .as_array_mut()
        .unwrap()
        .push(json!("row"));
    accepted(before);
    accepted(document());
}

#[test]
fn full_facts_documents_before_and_after_the_queue_report_are_accepted() {
    // The full published contract, including both facts methods.
    let bytes = include_bytes!("fixtures/cm-api-0.12.0.json.gz");
    let mut old: Value = serde_json::from_reader(flate2::read::GzDecoder::new(&bytes[..])).unwrap();
    let new = document();
    assert_eq!(old["info"]["version"], "0.12.0");
    // Isolate queue compatibility from the new idle read.
    let wait = "/v1/epochs/{epoch}/events/wait";
    assert!(refused(old.clone()).contains(&format!("GET {wait}")));
    old["paths"][wait] = new["paths"][wait].clone();
    for property in [
        "/components/schemas/LaneQueue/properties/loop_report",
        "/components/schemas/FactPass/properties/report_pending",
        "/components/schemas/ReleaseRow/properties/pending_cards",
    ] {
        assert!(old.pointer(property).is_none());
        assert!(new.pointer(property).is_some());
    }
    for live in [old, new] {
        accepted(live.clone());
        for method in ["get", "put"] {
            let mut missing = live.clone();
            let route = "/v1/epochs/{epoch}/facts";
            missing["paths"][route]
                .as_object_mut()
                .unwrap()
                .remove(method);
            assert!(refused(missing).contains(&format!("{} {route}", method.to_uppercase())));
        }
    }
}
