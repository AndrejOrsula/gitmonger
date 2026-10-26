//! Compatibility coverage for the two version-one hunk address forms.
#![forbid(unsafe_code)]

use gitmonger_core::model::{self, PlanFormat};
#[cfg(feature = "schema")]
use serde_json::Value;
use serde_json::json;

const INDEXED: &str = r#"{"meta":{"target":"target"},"unit":[{"message":"m","hunks":[{"path":"src/lib.rs","index":2,"fingerprint":"deadbeef"}]}]}"#;
const LINES: &str = r#"{"meta":{"target":"target"},"unit":[{"message":"m","hunks":[{"path":"src/lib.rs","lines":"12-14"}]}]}"#;

#[test]
fn both_v1_hunk_forms_round_trip_through_json_and_toml() {
    for (text, expected) in [
        (
            INDEXED,
            json!({"path":"src/lib.rs","index":2,"fingerprint":"deadbeef"}),
        ),
        (LINES, json!({"path":"src/lib.rs","lines":"12-14"})),
    ] {
        let plan = model::parse(text, PlanFormat::Json).expect("v1 JSON form parses");
        assert_eq!(
            serde_json::to_value(&plan.units[0].hunks[0]).expect("hunk serializes"),
            expected
        );

        let json_text = model::to_json(&plan).expect("plan serializes to JSON");
        assert_eq!(
            model::parse(&json_text, PlanFormat::Json).expect("JSON round trip"),
            plan
        );

        let toml_text = model::to_toml(&plan).expect("plan serializes to TOML");
        assert_eq!(
            model::parse(&toml_text, PlanFormat::Toml).expect("TOML round trip"),
            plan
        );
    }
}

#[test]
fn toml_accepts_both_v1_hunk_forms_together() {
    let text = r#"
[meta]
target = "target"

[[unit]]
message = "m"
hunks = [
  { path = "src/lib.rs", index = 2, fingerprint = "deadbeef" },
  { path = "src/lib.rs", lines = "12-14" },
]
"#;
    let plan = model::parse(text, PlanFormat::Toml).expect("both forms parse in TOML");
    assert_eq!(
        plan.units[0].hunks.len(),
        2,
        "TOML parsing should preserve both v1 hunk forms"
    );
    assert_eq!(
        plan.units[0].hunks[0].index, 2,
        "the indexed TOML hunk should retain its index"
    );
    assert_eq!(
        plan.units[0].hunks[1].lines.as_deref(),
        Some("12-14"),
        "the line-addressed TOML hunk should retain its range"
    );
}

#[test]
fn invalid_or_mixed_hunk_fields_are_rejected_in_json_and_toml() {
    let invalid_json = [
        r#"{"path":"a","index":1}"#,
        r#"{"path":"a","fingerprint":"deadbeef"}"#,
        r#"{"path":"a","index":0,"fingerprint":"deadbeef"}"#,
        r#"{"path":"a","index":1,"fingerprint":"DEADBEEF"}"#,
        r#"{"path":"a","lines":"0-2"}"#,
        r#"{"path":"a","lines":"1-2","index":1,"fingerprint":"deadbeef"}"#,
        r#"{"path":"a","lines":"1-2","index":null}"#,
        r#"{"path":"a","lines":"1-2","extra":true}"#,
        r#"{"path":"","lines":"1-2"}"#,
    ];
    for hunk in invalid_json {
        let text = format!(
            r#"{{"meta":{{"target":"target"}},"unit":[{{"message":"m","hunks":[{hunk}]}}]}}"#
        );
        let error = model::parse(&text, PlanFormat::Json).expect_err("invalid JSON hunk rejected");
        assert!(error.is_schema(), "{hunk}: {error}");
    }

    let invalid_toml = [
        r#"{ path = "a", index = 1 }"#,
        r#"{ path = "a", index = 0, fingerprint = "deadbeef" }"#,
        r#"{ path = "a", lines = "1-2", fingerprint = "deadbeef" }"#,
        r#"{ path = "a", lines = "1-2", extra = true }"#,
        r#"{ path = "a", lines = "1-2-3" }"#,
    ];
    for hunk in invalid_toml {
        let text =
            format!("[meta]\ntarget = \"target\"\n\n[[unit]]\nmessage = \"m\"\nhunks = [{hunk}]\n");
        let error = model::parse(&text, PlanFormat::Toml).expect_err("invalid TOML hunk rejected");
        assert!(error.is_schema(), "{hunk}: {error}");
    }
}

#[cfg(feature = "schema")]
#[test]
fn generated_v1_schema_keeps_both_strict_untagged_forms() {
    let v1: Value = serde_json::from_str(include_str!("../../../schemas/plan.v1.json"))
        .expect("checked-in v1 plan schema");
    let hunk = &v1["$defs"]["Hunk"];
    assert_eq!(hunk["anyOf"].as_array().expect("v1 anyOf").len(), 2);
    assert_eq!(
        v1["$defs"]["IndexedHunkSchema"]["required"],
        json!(["path", "index", "fingerprint"])
    );
    assert_eq!(
        v1["$defs"]["LinesHunkSchema"]["required"],
        json!(["path", "lines"])
    );

    let schema: Value = serde_json::from_value(
        serde_json::to_value(schemars::schema_for!(gitmonger_core::Hunk)).expect("Hunk schema"),
    )
    .expect("schema value");
    let variants = schema["anyOf"].as_array().expect("untagged anyOf");
    assert_eq!(variants.len(), 2);
    let definitions = schema["$defs"].as_object().expect("definitions");
    assert_eq!(
        definitions["IndexedHunkSchema"]["required"],
        json!(["path", "index", "fingerprint"])
    );
    assert_eq!(
        definitions["IndexedHunkSchema"]["properties"]["index"]["minimum"],
        1
    );
    assert_eq!(
        definitions["IndexedHunkSchema"]["properties"]["fingerprint"]["pattern"],
        "^[0-9a-f]{8}$"
    );
    assert_eq!(
        definitions["LinesHunkSchema"]["required"],
        json!(["path", "lines"])
    );
    assert_eq!(
        definitions["LinesHunkSchema"]["properties"]["lines"]["pattern"],
        r"^[1-9][0-9]*-[1-9][0-9]*(?![\s\S])"
    );
    for name in ["IndexedHunkSchema", "LinesHunkSchema"] {
        assert_eq!(
            definitions[name]["additionalProperties"], false,
            "{name} should reject unknown properties"
        );
    }
}
