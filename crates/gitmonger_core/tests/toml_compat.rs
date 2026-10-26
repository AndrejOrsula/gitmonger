//! Compatibility pins for TOML 1.1 plan input and plan error classes.
#![forbid(unsafe_code)]

use gitmonger_core::model;
use gitmonger_core::model::PlanFormat;

const EQUIVALENT_JSON: &str = r#"{
  "meta": {"target": "HEAD", "base": "auto"},
  "unit": [{
    "message": "fix(parser): accept A",
    "body": "escape \u001b stays verbatim",
    "hunks": [{"path": "src/lib.rs", "lines": "1-2"}]
  }]
}"#;

#[test]
fn toml_1_1_syntax_parses_to_the_same_plan() {
    // Newlines and a trailing comma inside inline tables, `\xHH` and `\e`
    // escapes are TOML 1.1 additions.
    let source = r#"meta = {
    target = "HEAD",
    base = "auto",
}

[[unit]]
message = "fix(parser): accept \x41"
body = "escape \e stays verbatim"
hunks = [
    {
        path = "src/lib.rs",
        lines = "1-2",
    },
]
"#;
    let plan = model::parse(source, PlanFormat::Toml).expect("TOML 1.1 plan parses");
    let expected =
        model::parse(EQUIVALENT_JSON, PlanFormat::Json).expect("equivalent JSON plan parses");
    assert_eq!(plan, expected);

    let canonical = model::to_toml(&plan).expect("plan renders as TOML");
    assert_eq!(
        model::parse(&canonical, PlanFormat::Toml).expect("canonical TOML parses"),
        plan
    );
}

#[test]
fn toml_syntax_and_schema_errors_keep_their_classes() {
    for (case, source) in [
        ("unclosed table header", "[meta"),
        ("unterminated string", "[meta]\ntarget = \"HEAD\n"),
        (
            "duplicate key",
            "[meta]\ntarget = \"HEAD\"\ntarget = \"main\"\n",
        ),
        ("bare value", "[meta]\ntarget = HEAD\n"),
        ("unknown escape", "[meta]\ntarget = \"\\q\"\n"),
    ] {
        let error = model::parse(source, PlanFormat::Toml).expect_err(case);
        assert!(error.is_syntax(), "{case}: {error}");
        assert!(!error.is_schema(), "{case}: {error}");
    }

    for (case, source) in [
        (
            "plural unit key",
            "[meta]\ntarget = \"HEAD\"\n\n[[units]]\nmessage = \"m\"\n",
        ),
        (
            "unknown meta field",
            "[meta]\ntarget = \"HEAD\"\nextra = 1\n",
        ),
        ("wrongly typed target", "[meta]\ntarget = 1\n"),
        ("missing meta", "[[unit]]\nmessage = \"m\"\n"),
        ("empty target", "[meta]\ntarget = \"\"\n"),
    ] {
        let error = model::parse(source, PlanFormat::Toml).expect_err(case);
        assert!(error.is_schema(), "{case}: {error}");
        assert!(!error.is_syntax(), "{case}: {error}");
    }
}
