//! Human and machine-readable command output.

use std::io::{self, Write};

pub use gitmonger::{CheckReport, Finding, Plan, Severity, Summary};
use serde_json::{Map, Value};

use crate::cli::Format;
use crate::error::ErrorCode;

/// Versioned result-envelope schema identifier.
pub const SCHEMA: &str = "gitmonger.result.v1";

#[derive(serde::Serialize)]
struct ResultEnvelope<'a> {
    schema: &'static str,
    command: &'a str,
    ok: bool,
    findings: &'a [Finding],
    summary: &'a Summary,
    #[serde(skip_serializing_if = "Option::is_none")]
    plan: Option<&'a Plan>,
}

/// Render a check report in the selected format.
///
/// # Errors
///
/// Returns an I/O error when the writer rejects output or a report value
/// cannot be serialized.
pub fn write_check(out: &mut impl Write, format: Format, report: &CheckReport) -> io::Result<()> {
    match format {
        Format::Human => write_human_check(out, report),
        Format::Json => write_json(out, "check", report, None),
    }
}

/// Render a generated plan and its check report in the selected format.
///
/// # Errors
///
/// Returns an I/O error when the writer rejects output or a plan/report value
/// cannot be serialized.
pub fn write_plan(
    out: &mut impl Write,
    format: Format,
    plan: &Plan,
    report: &CheckReport,
) -> io::Result<()> {
    write_named_plan(out, format, "plan", plan, report)
}

/// Render a generated plan with a command-specific result-envelope name.
///
/// # Errors
///
/// Returns an I/O error when the writer rejects output or a plan/report value
/// cannot be serialized.
pub fn write_named_plan(
    out: &mut impl Write,
    format: Format,
    command: &str,
    plan: &Plan,
    report: &CheckReport,
) -> io::Result<()> {
    match format {
        Format::Human => {
            let rendered = gitmonger::model::to_toml(plan).map_err(invalid_data)?;
            out.write_all(rendered.as_bytes())
        }
        Format::Json => write_json(out, command, report, Some(plan)),
    }
}

/// Render a syntax or usage failure as one result envelope.
///
/// # Errors
///
/// Returns an I/O error when the writer rejects output.
pub fn write_error(
    out: &mut impl Write,
    format: Format,
    command: &str,
    code: ErrorCode,
    message: &str,
) -> io::Result<()> {
    write_failure(out, format, command, code.as_str(), message)
}

/// Render a classified failure with its stable finding code.
///
/// # Errors
///
/// Returns an I/O error when the writer rejects output.
pub fn write_failure(
    out: &mut impl Write,
    format: Format,
    command: &str,
    finding_code: &str,
    message: &str,
) -> io::Result<()> {
    write_failure_with_findings(out, format, command, finding_code, message, &[], None)
}

/// Render a classified failure with structured findings and optional details.
///
/// # Errors
///
/// Returns an I/O error when the writer rejects output or a finding cannot be
/// serialized.
pub fn write_failure_with_findings(
    out: &mut impl Write,
    format: Format,
    command: &str,
    finding_code: &str,
    message: &str,
    findings: &[Finding],
    details: Option<&Value>,
) -> io::Result<()> {
    let mut record = error_record(command, finding_code, message);
    let primary = record
        .get("findings")
        .and_then(Value::as_array)
        .and_then(|findings| findings.first())
        .cloned();
    let merged_findings = failure_findings(primary, findings)?;
    match format {
        Format::Human => {
            writeln!(out, "error {finding_code}: {message}")?;
            write_human_findings_value(out, &findings_value(findings)?)?;
            if let Some(details) = details {
                write_human_details(out, details)?;
            }
            Ok(())
        }
        Format::Json => {
            if let Some(object) = record.as_object_mut() {
                object.insert("findings".into(), merged_findings);
                if let Some(details) = details {
                    object.insert("details".into(), details.clone());
                }
            }
            write_json_line(out, &record)
        }
    }
}

/// Render a serialized command report in the shared result envelope.
///
/// The report remains the source of command-specific fields. The envelope
/// always contains `schema`, `command`, `ok`, `findings`, and `summary`.
///
/// # Errors
///
/// Returns an I/O error when serialization or output fails.
pub fn write_report<T: serde::Serialize>(
    out: &mut impl Write,
    format: Format,
    command: &str,
    report: &T,
    status: u8,
) -> io::Result<u8> {
    let value = serde_json::to_value(report).map_err(invalid_data)?;
    match format {
        Format::Human => write_human_report(out, command, &value, status)?,
        Format::Json => write_json_line(out, &report_envelope(command, &value, status)?)?,
    }
    Ok(status)
}

/// Build the error envelope for callers that need to attach diagnostics.
#[must_use]
pub fn error_envelope(command: &str, code: ErrorCode, message: &str) -> serde_json::Value {
    error_record(command, code.as_str(), message)
}

fn error_record(command: &str, finding_code: &str, message: &str) -> Value {
    serde_json::json!({
        "schema": SCHEMA,
        "command": command,
        "ok": false,
        "findings": [{
            "code": finding_code,
            "severity": "error",
            "path": null,
            "unit": null,
            "message": message,
        }],
        "summary": {
            "units": 0,
            "paths": 0,
            "assigned": 0,
        },
    })
}

fn write_json(
    out: &mut impl Write,
    command: &str,
    report: &CheckReport,
    plan: Option<&Plan>,
) -> io::Result<()> {
    let envelope = ResultEnvelope {
        schema: SCHEMA,
        command,
        ok: report.ok(),
        findings: &report.findings,
        summary: &report.summary,
        plan,
    };
    write_json_line(out, &envelope)
}

fn report_envelope(command: &str, value: &Value, status: u8) -> io::Result<Value> {
    let object = value
        .as_object()
        .ok_or_else(|| invalid_data("command report must serialize to a JSON object"))?;
    let mut envelope = Map::new();
    envelope.insert("schema".into(), Value::String(SCHEMA.into()));
    envelope.insert("command".into(), Value::String(command.into()));
    envelope.insert("ok".into(), Value::Bool(status == 0));
    envelope.insert(
        "findings".into(),
        object
            .get("findings")
            .cloned()
            .unwrap_or_else(|| Value::Array(Vec::new())),
    );
    envelope.insert(
        "summary".into(),
        object.get("summary").cloned().unwrap_or_else(empty_summary),
    );
    for (key, value) in object {
        if !matches!(key.as_str(), "findings" | "summary" | "ok") {
            envelope.insert(key.clone(), value.clone());
        }
    }
    Ok(Value::Object(envelope))
}

fn write_human_report(
    out: &mut impl Write,
    command: &str,
    value: &Value,
    status: u8,
) -> io::Result<()> {
    writeln!(
        out,
        "{command}: {}",
        if status == 0 { "ok" } else { "failed" }
    )?;
    if let Some(findings) = value.get("findings") {
        write_human_findings_value(out, findings)?;
    }
    if let Some(summary) = value.get("summary") {
        write_human_summary(out, summary)?;
    }
    write_human_details(out, value)
}

fn write_human_findings_value(out: &mut impl Write, findings: &Value) -> io::Result<()> {
    let Some(findings) = findings.as_array() else {
        return Ok(());
    };
    for finding in findings {
        let code = finding
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("finding");
        let severity = finding
            .get("severity")
            .and_then(Value::as_str)
            .unwrap_or("error");
        write!(out, "{severity} {code}")?;
        if let Some(path) = finding.get("path").and_then(Value::as_str) {
            write!(out, " path={path}")?;
        }
        if let Some(unit) = finding.get("unit").and_then(Value::as_u64) {
            write!(out, " unit={unit}")?;
        }
        let message = finding
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unspecified finding");
        writeln!(out, ": {message}")?;
    }
    Ok(())
}

fn write_human_summary(out: &mut impl Write, summary: &Value) -> io::Result<()> {
    let Some(summary) = summary.as_object() else {
        return Ok(());
    };
    let units = summary.get("units").and_then(Value::as_u64);
    let paths = summary.get("paths").and_then(Value::as_u64);
    let assigned = summary.get("assigned").and_then(Value::as_u64);
    if let (Some(units), Some(paths), Some(assigned)) = (units, paths, assigned) {
        writeln!(
            out,
            "summary units={units} paths={paths} assigned={assigned}"
        )?;
    } else {
        let mut fields = Vec::new();
        for (key, value) in summary {
            if let Some(value) = value.as_u64() {
                fields.push(format!("{key}={value}"));
            }
        }
        if !fields.is_empty() {
            writeln!(out, "summary {}", fields.join(" "))?;
        }
    }
    Ok(())
}

fn write_human_details(out: &mut impl Write, value: &Value) -> io::Result<()> {
    let Some(object) = value.as_object() else {
        return Ok(());
    };
    for (key, value) in object {
        if matches!(key.as_str(), "findings" | "summary" | "exit_code" | "ok") {
            continue;
        }
        match value {
            Value::Array(values) if key == "units" => write_human_units(out, values)?,
            Value::Array(values) if key == "commits" => write_human_commits(out, values)?,
            Value::Array(values) if key == "commands" => write_human_commands(out, values)?,
            Value::Array(values) if key == "paths" => write_human_hunks(out, values)?,
            Value::Array(values) if key == "edges" => write_human_edges(out, values)?,
            Value::Array(values) if key == "cycles" => write_human_cycles(out, values)?,
            Value::Array(values) if key == "suggested_order" => {
                write_human_suggested_order(out, values)?;
            }
            Value::Array(values) if key == "refs" => {
                for reference in values {
                    let name = reference.get("name").and_then(Value::as_str).unwrap_or("?");
                    let oid = reference.get("oid").and_then(Value::as_str).unwrap_or("?");
                    writeln!(out, "ref {name} {oid}")?;
                }
            }
            Value::Array(values) if matches!(key.as_str(), "selected" | "removed") => {
                for reference in values.iter().filter_map(Value::as_str) {
                    writeln!(out, "{key} {reference}")?;
                }
            }
            Value::Object(_) if key == "partial" => {
                writeln!(out, "partial result:")?;
                write_human_details(out, value)?;
            }
            Value::Object(_) if key == "gate" => write_human_gate(out, value)?,
            Value::Bool(value) => writeln!(out, "{key}={value}")?,
            Value::Number(value) => writeln!(out, "{key}={value}")?,
            Value::String(value) => writeln!(out, "{key}={value}")?,
            Value::Array(values) => writeln!(out, "{key}_count={}", values.len())?,
            Value::Null | Value::Object(_) => {}
        }
    }
    Ok(())
}

fn write_human_commands(out: &mut impl Write, commands: &[Value]) -> io::Result<()> {
    for command in commands {
        if let Some(shell) = command.get("shell").and_then(Value::as_str) {
            writeln!(out, "command {shell}")?;
        }
    }
    Ok(())
}

fn write_human_gate(out: &mut impl Write, gate: &Value) -> io::Result<()> {
    let Some(gate) = gate.as_object() else {
        return Ok(());
    };
    if let Some(runs) = gate.get("runs").and_then(Value::as_array) {
        for (index, run) in runs.iter().enumerate() {
            write_human_gate_run(out, run, index)?;
        }
    }
    if let Some(findings) = gate.get("findings") {
        write_human_findings_value(out, findings)?;
    }
    if let Some(untracked) = gate.get("untracked").and_then(Value::as_array) {
        for path in untracked.iter().filter_map(Value::as_str) {
            writeln!(out, "gate untracked {path}")?;
        }
    }
    if let Some(restored) = gate.get("restored").and_then(Value::as_bool) {
        writeln!(out, "gate restored={restored}")?;
    }
    Ok(())
}

fn write_human_gate_run(out: &mut impl Write, run: &Value, index: usize) -> io::Result<()> {
    let Some(run) = run.as_object() else {
        return Ok(());
    };
    let stage = gate_stage(run.get("stage"), index);
    write!(out, "gate {stage}")?;
    if let Some(oid) = run.get("oid").and_then(Value::as_str) {
        write!(out, " oid={oid}")?;
    }
    if let Some(tree) = run.get("tree").and_then(Value::as_str) {
        write!(out, " tree={tree}")?;
    }
    if let Some(cached) = run.get("cached").and_then(Value::as_bool) {
        write!(out, " cached={cached}")?;
    }
    if run.get("result").is_none_or(Value::is_null) {
        writeln!(out, " result=unavailable")?;
        return Ok(());
    }
    writeln!(out)?;

    let Some(result) = run.get("result").and_then(Value::as_object) else {
        return Ok(());
    };
    write_human_gate_result(out, result)?;
    if let Some(results) = run.get("probe_results").and_then(Value::as_array) {
        for result in results.iter().filter_map(Value::as_object) {
            writeln!(out, "  probe:")?;
            write_human_gate_result(out, result)?;
        }
    }
    Ok(())
}

fn write_human_gate_result(
    out: &mut impl Write,
    result: &serde_json::Map<String, Value>,
) -> io::Result<()> {
    let status = result.get("status").and_then(Value::as_object);
    let success = status
        .and_then(|status| status.get("success"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    write!(out, "  result success={success}")?;
    if let Some(code) = status
        .and_then(|status| status.get("code"))
        .and_then(Value::as_i64)
    {
        write!(out, " code={code}")?;
    }
    if let Some(signal) = status
        .and_then(|status| status.get("signal"))
        .and_then(Value::as_i64)
    {
        write!(out, " signal={signal}")?;
    }
    writeln!(out)?;

    let stdout = result.get("stdout");
    let stderr = result.get("stderr");
    let has_stdout = stdout
        .and_then(raw_bytes)
        .is_some_and(|bytes| !bytes.is_empty());
    let has_stderr = stderr
        .and_then(raw_bytes)
        .is_some_and(|bytes| !bytes.is_empty());
    if !success || has_stdout {
        write_human_gate_stream(
            out,
            "stdout",
            stdout,
            result
                .get("stdout_truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        )?;
    }
    if !success || has_stderr {
        write_human_gate_stream(
            out,
            "stderr",
            stderr,
            result
                .get("stderr_truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        )?;
    }
    Ok(())
}

fn gate_stage(stage: Option<&Value>, index: usize) -> String {
    let Some(stage) = stage else {
        return format!("run {}", index.saturating_add(1));
    };
    if let Some(stage) = stage.as_object() {
        let kind = stage.get("kind").and_then(Value::as_str).unwrap_or("run");
        if kind == "unit"
            && let Some(unit) = stage.get("unit").and_then(Value::as_u64)
        {
            return format!("unit {unit}");
        }
        return kind.to_owned();
    }
    stage
        .as_str()
        .map_or_else(|| format!("run {}", index.saturating_add(1)), str::to_owned)
}

fn write_human_gate_stream(
    out: &mut impl Write,
    name: &str,
    value: Option<&Value>,
    truncated: bool,
) -> io::Result<()> {
    let Some(bytes) = value.and_then(raw_bytes) else {
        writeln!(out, "  {name}: <unavailable>")?;
        return Ok(());
    };
    let text = String::from_utf8_lossy(&bytes);
    writeln!(out, "  {name}:")?;
    if text.is_empty() {
        writeln!(out, "    <empty>")?;
    } else {
        for line in text.lines() {
            writeln!(out, "    {line}")?;
        }
    }
    if truncated {
        writeln!(out, "    [truncated]")?;
    }
    Ok(())
}

fn raw_bytes(value: &Value) -> Option<Vec<u8>> {
    let values = value.as_array()?;
    let mut bytes = Vec::with_capacity(values.len());
    for value in values {
        let byte = u8::try_from(value.as_u64()?).ok()?;
        bytes.push(byte);
    }
    Some(bytes)
}

fn write_human_commits(out: &mut impl Write, commits: &[Value]) -> io::Result<()> {
    for (index, commit) in commits.iter().enumerate() {
        let number = commit.get("unit").and_then(Value::as_u64).map_or_else(
            || index.saturating_add(1).to_string(),
            |unit| unit.to_string(),
        );
        let oid = commit.get("oid").and_then(Value::as_str).unwrap_or("?");
        write!(out, "commit {number}: {oid}")?;
        if let Some(signature) = commit.get("signature").and_then(Value::as_str) {
            write!(out, " signature={signature}")?;
        }
        writeln!(out)?;
        if let Some(message) = commit.get("message").and_then(Value::as_str) {
            for line in message.lines() {
                writeln!(out, "  {line}")?;
            }
        }
    }
    Ok(())
}

fn write_human_units(out: &mut impl Write, units: &[Value]) -> io::Result<()> {
    for (index, unit) in units.iter().enumerate() {
        let Some(unit) = unit.as_object() else {
            continue;
        };
        let number = unit.get("unit").and_then(Value::as_u64).map_or_else(
            || index.saturating_add(1).to_string(),
            |unit| unit.to_string(),
        );
        let message = unit.get("message").and_then(Value::as_str).unwrap_or("");
        writeln!(out, "unit {number}: {message}")?;
        if let Some(body) = unit.get("body").and_then(Value::as_str) {
            for line in body.lines() {
                writeln!(out, "  {line}")?;
            }
        }
        let Some(paths) = unit.get("paths").and_then(Value::as_array) else {
            continue;
        };
        for path in paths {
            let Some(path) = path.as_object() else {
                continue;
            };
            let name = path.get("path").and_then(Value::as_str).unwrap_or("?");
            let additions = path.get("additions").and_then(Value::as_u64);
            let deletions = path.get("deletions").and_then(Value::as_u64);
            match (additions, deletions) {
                (Some(additions), Some(deletions)) => {
                    writeln!(out, "  {name} +{additions} -{deletions}")?;
                }
                _ => writeln!(out, "  {name} line statistics unavailable")?,
            }
        }
    }
    Ok(())
}

fn write_human_edges(out: &mut impl Write, edges: &[Value]) -> io::Result<()> {
    for edge in edges {
        let before = edge.get("before").and_then(Value::as_u64).unwrap_or(0);
        let after = edge.get("after").and_then(Value::as_u64).unwrap_or(0);
        write!(out, "edge before={before} after={after}")?;
        if let Some(prerequisite) = edge.get("prerequisite").and_then(Value::as_str) {
            write!(out, " prerequisite={prerequisite}")?;
        }
        if let Some(consumer) = edge.get("consumer").and_then(Value::as_str) {
            write!(out, " consumer={consumer}")?;
        }
        if let Some(deletion) = edge.get("deletion").and_then(Value::as_bool) {
            write!(out, " deletion={deletion}")?;
        }
        writeln!(out)?;
    }
    Ok(())
}

fn write_human_cycles(out: &mut impl Write, cycles: &[Value]) -> io::Result<()> {
    for cycle in cycles {
        let members = cycle
            .as_array()
            .map(|members| {
                members
                    .iter()
                    .filter_map(Value::as_u64)
                    .map(|member| member.to_string())
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .unwrap_or_default();
        writeln!(out, "cycle [{members}]")?;
    }
    Ok(())
}

fn write_human_suggested_order(out: &mut impl Write, order: &[Value]) -> io::Result<()> {
    let members = order
        .iter()
        .filter_map(Value::as_u64)
        .map(|member| member.to_string())
        .collect::<Vec<_>>()
        .join(" ");
    writeln!(out, "suggested_order {members}")
}

fn write_human_hunks(out: &mut impl Write, paths: &[Value]) -> io::Result<()> {
    for path in paths {
        let Some(path) = path.as_object() else {
            continue;
        };
        let name = path.get("path").and_then(Value::as_str).unwrap_or("?");
        writeln!(out, "path {name}")?;
        if let Some(reason) = path.get("unavailable").and_then(Value::as_str) {
            writeln!(out, "  unavailable: {reason}")?;
            continue;
        }
        let Some(hunks) = path.get("hunks").and_then(Value::as_array) else {
            continue;
        };
        for hunk in hunks {
            let Some(hunk) = hunk.as_object() else {
                continue;
            };
            let index = hunk.get("index").and_then(Value::as_u64).unwrap_or(0);
            let fingerprint = hunk
                .get("fingerprint")
                .and_then(Value::as_str)
                .unwrap_or("?");
            let header = hunk.get("header").and_then(Value::as_str).unwrap_or("?");
            write!(out, "  hunk {index} {fingerprint} {header}")?;
            if let Some(symbol) = hunk.get("symbol").and_then(Value::as_str) {
                write!(out, " symbol={symbol}")?;
            }
            writeln!(out)?;
        }
    }
    Ok(())
}

fn findings_value(findings: &[Finding]) -> io::Result<Value> {
    serde_json::to_value(findings).map_err(invalid_data)
}

fn failure_findings(primary: Option<Value>, findings: &[Finding]) -> io::Result<Value> {
    let mut values = findings_value(findings)?
        .as_array()
        .cloned()
        .ok_or_else(|| invalid_data("findings must serialize to a JSON array"))?;
    let has_primary = primary
        .as_ref()
        .and_then(|finding| finding.get("code"))
        .and_then(Value::as_str)
        .is_some_and(|code| {
            values
                .iter()
                .any(|finding| finding.get("code").and_then(Value::as_str) == Some(code))
        });
    if !has_primary && let Some(primary) = primary {
        values.insert(0, primary);
    }
    Ok(Value::Array(values))
}

fn empty_summary() -> Value {
    serde_json::json!({"units": 0, "paths": 0, "assigned": 0})
}

fn write_json_line<T: serde::Serialize>(out: &mut impl Write, value: &T) -> io::Result<()> {
    serde_json::to_writer(&mut *out, value).map_err(invalid_data)?;
    out.write_all(b"\n")
}

fn write_human_check(out: &mut impl Write, report: &CheckReport) -> io::Result<()> {
    writeln!(out, "check: {}", if report.ok() { "ok" } else { "failed" })?;
    write_human_findings(out, report)
}

fn write_human_findings(out: &mut impl Write, report: &CheckReport) -> io::Result<()> {
    for finding in &report.findings {
        let severity = match &finding.severity {
            Severity::Error => "error",
            Severity::Warn => "warn",
        };
        let code = finding.code.as_str();
        let path = finding.path.as_deref();
        let unit = finding.unit.map(|unit| unit.to_string());
        let message = finding.message.as_str();
        write!(out, "{severity} {code}")?;
        if let Some(path) = path {
            write!(out, " path={path}")?;
        }
        if let Some(unit) = unit {
            write!(out, " unit={unit}")?;
        }
        writeln!(out, ": {message}")?;
    }

    writeln!(
        out,
        "summary units={} paths={} assigned={}",
        report.summary.units, report.summary.paths, report.summary.assigned
    )
}

fn invalid_data(error: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error.to_string())
}

#[cfg(test)]
mod tests {
    use std::io::{self, Write};

    use super::{SCHEMA, Value, write_failure, write_failure_with_findings, write_report};
    use crate::cli::Format;

    #[test]
    fn human_failure_reports_already_removed_refs() {
        let mut bytes = Vec::new();
        let partial = serde_json::json!({"partial": {
            "removed": ["refs/gitmonger/backup/main/1"], "applied": true,
        }});
        super::write_failure_with_findings(
            &mut bytes,
            Format::Human,
            "backups",
            "repo.ref_commit",
            "prune failed",
            &[],
            Some(&partial),
        )
        .expect("render error");
        let text = String::from_utf8(bytes).expect("UTF-8");
        assert!(text.contains("removed refs/gitmonger/backup/main/1"));
        assert_eq!(text.matches("prune failed").count(), 1);
    }

    #[test]
    fn failure_json_is_one_versioned_envelope() {
        let mut output = Vec::new();
        write_failure(
            &mut output,
            Format::Json,
            "check",
            "plan.schema",
            "missing meta.target",
        )
        .expect("vector writer accepts bytes");

        assert!(output.ends_with(b"\n"));
        let value: serde_json::Value =
            serde_json::from_slice(&output).expect("failure output is JSON");
        let object = value.as_object().expect("envelope is an object");
        assert_eq!(object.len(), 5);
        assert_eq!(value["schema"], SCHEMA);
        assert_eq!(value["command"], "check");
        assert_eq!(value["ok"], false);
        assert_eq!(value["findings"][0]["code"], "plan.schema");
    }

    #[test]
    fn writer_errors_are_returned() {
        let mut output = RejectWriter;
        let error = write_failure(&mut output, Format::Human, "check", "usage", "bad flag")
            .expect_err("rejecting writer must be observable");
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn gate_failure_human_output_includes_run_status_and_raw_streams() {
        let details = serde_json::json!({
            "gate": {
                "runs": [{
                    "stage": {"kind": "unit", "unit": 2},
                    "oid": "abc",
                    "tree": "def",
                    "cached": false,
                    "result": {
                        "status": {"code": 3, "success": false, "signal": null},
                        "stdout": [111, 117, 116, 10],
                        "stderr": [101, 114, 114, 10],
                        "stdout_truncated": false,
                        "stderr_truncated": false,
                    },
                    "probe_results": [{
                        "status": {"code": 6, "success": false, "signal": null},
                        "stdout": [], "stderr": [112, 114, 111, 98, 101, 10],
                        "stdout_truncated": false, "stderr_truncated": false,
                    }],
                }],
                "untracked": ["gate.log"],
                "restored": true,
            },
        });
        let mut output = Vec::new();
        write_failure_with_findings(
            &mut output,
            Format::Human,
            "apply",
            "gate.failed",
            "gate failed",
            &[],
            Some(&details),
        )
        .expect("human gate output");
        let text = String::from_utf8(output).expect("human output");
        assert!(text.contains("gate unit 2 oid=abc tree=def cached=false"));
        assert!(text.contains("stdout:\n    out"));
        assert!(text.contains("stderr:\n    err"));
        assert!(text.contains("probe:\n  result success=false code=6"));
        assert!(text.contains("stderr:\n    probe"));
        assert!(text.contains("gate untracked gate.log"));
        assert!(text.contains("gate restored=true"));
    }

    #[test]
    fn gate_failure_json_keeps_captured_streams_as_bytes() {
        let details = serde_json::json!({
            "gate": {
                "runs": [{
                    "stage": {"kind": "base"},
                    "cached": false,
                    "result": {
                        "status": {"code": 1, "success": false, "signal": null},
                        "stdout": [0, 255],
                        "stderr": [10],
                        "stdout_truncated": false,
                        "stderr_truncated": false,
                    },
                }],
                "untracked": [],
                "restored": true,
            },
        });
        let mut output = Vec::new();
        write_failure_with_findings(
            &mut output,
            Format::Json,
            "apply",
            "gate.base_failed",
            "gate failed",
            &[],
            Some(&details),
        )
        .expect("JSON gate output");
        let value: Value = serde_json::from_slice(&output).expect("JSON output");
        assert_eq!(
            value["details"]["gate"]["runs"][0]["result"]["stdout"],
            serde_json::json!([0, 255])
        );
        assert_eq!(
            value["details"]["gate"]["runs"][0]["result"]["stderr"],
            serde_json::json!([10])
        );
    }

    #[test]
    fn human_apply_report_keeps_descendant_count_and_endpoint_scope() {
        let report = serde_json::json!({
            "findings": [],
            "summary": {"units": 1, "paths": 1, "assigned": 1},
            "applied": false,
            "source": "source-oid",
            "base": "base-oid",
            "head": "head-oid",
            "tree": "head-tree",
            "commits": [],
            "descendants": [{"source_oid": "old-descendant", "oid": "new-descendant"}],
            "reparent_ref": null,
        });
        let mut output = Vec::new();
        write_report(&mut output, Format::Human, "apply", &report, 0).expect("human apply report");
        let text = String::from_utf8(output).expect("UTF-8 human report");
        assert!(text.contains("descendants_count=1"), "{text}");
        assert!(text.contains("source=source-oid"), "{text}");
        assert!(text.contains("head=head-oid"), "{text}");
    }

    struct RejectWriter;

    impl Write for RejectWriter {
        fn write(&mut self, _buffer: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "rejected"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
}
