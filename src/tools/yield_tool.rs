//! Structured `yield` tool and JSON Schema validator for sub-agents (ported from OMP `tools/yield.ts`).
//!
//! Sub-agents use `yield` to submit structured `data` (optionally validated against a caller
//! `output_schema`), incremental section payloads (`type: ["section"]`), or an explicit `error`.
//! Includes OMP's placeholder-error tolerance, string-encoded JSON recovery, bounded schema
//! retry budget (`MAX_SCHEMA_RETRIES`), and `schema_overridden` lockstep finalization.

use serde_json::{json, Map, Value};

pub const MAX_SCHEMA_RETRIES: usize = 2;

const PLACEHOLDER_YIELD_ERRORS: &[&str] = &[
    "ignore",
    "ignored",
    "n/a",
    "none",
    "not applicable",
    "null",
    "placeholder",
    "undefined",
    "unused",
];

pub fn yield_tool_definition() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "yield",
            "description": "Submit structured final output (`{\"data\": ...}`) or failure (`{\"error\": \"...\"}`), or record an incremental section (`{\"type\": [\"section\"], \"data\": ...}`). When `output_schema` is provided, `data` is validated against it.",
            "parameters": {
                "type": "object",
                "properties": {
                    "data": {
                        "description": "Structured result payload (must satisfy output_schema when provided)"
                    },
                    "error": {
                        "type": "string",
                        "description": "Failure reason when the task cannot succeed (omit when submitting data)"
                    },
                    "type": {
                        "anyOf": [
                            { "type": "string" },
                            {
                                "type": "array",
                                "minItems": 1,
                                "items": { "type": "string" }
                            }
                        ],
                        "description": "Optional section label array (incremental) or terminal string (finalizes submitted sections)"
                    }
                }
            }
        }
    })
}

#[derive(Debug, Clone, PartialEq)]
pub enum YieldOutcome {
    Success {
        data: Value,
        schema_overridden: bool,
    },
    Failed {
        error: String,
    },
}

#[derive(Debug, Clone)]
pub struct YieldState {
    pub output_schema: Option<Value>,
    pub retries_left: usize,
    pub sections: Map<String, Value>,
    pub final_yield: Option<YieldOutcome>,
}

impl YieldState {
    pub fn new(output_schema: Option<Value>) -> Self {
        Self {
            output_schema,
            retries_left: MAX_SCHEMA_RETRIES,
            sections: Map::new(),
            final_yield: None,
        }
    }

    pub fn is_finished(&self) -> bool {
        self.final_yield.is_some()
    }
}

enum YieldType {
    Terminal,
    Sections(Vec<String>),
}

fn parse_yield_type(val: Option<&Value>) -> Result<Option<YieldType>, String> {
    match val {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(YieldType::Terminal))
            }
        }
        Some(Value::Array(arr)) => {
            if arr.is_empty() {
                return Err("yield error: `type` array must not be empty.".to_string());
            }
            let mut labels = Vec::with_capacity(arr.len());
            for item in arr {
                let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                    return Err(
                        "yield error: `type` array entries must be non-empty strings.".to_string(),
                    );
                };
                labels.push(s.to_string());
            }
            Ok(Some(YieldType::Sections(labels)))
        }
        Some(_) => {
            Err("yield error: `type` must be a string or non-empty array of strings.".into())
        }
    }
}

fn is_placeholder_yield_error(value: &str) -> bool {
    let lower = value.trim().to_ascii_lowercase();
    PLACEHOLDER_YIELD_ERRORS.iter().any(|p| *p == lower)
}

fn parse_yield_error(val: Option<&Value>, has_data: bool) -> Result<Option<String>, String> {
    match val {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() || (has_data && is_placeholder_yield_error(trimmed)) {
                Ok(None)
            } else {
                Ok(Some(trimmed.to_string()))
            }
        }
        Some(_) => Err("yield error: `error` must be a string.".to_string()),
    }
}

/// Validates `val` against a JSON Schema subset matching OMP's yield/workpool schemas.
pub fn validate_json_schema(schema: &Value, val: &Value, path: &str, errs: &mut Vec<String>) {
    let Some(obj) = schema.as_object() else {
        return;
    };
    if let Some(const_val) = obj.get("const") {
        if val != const_val {
            errs.push(format!("{path}: expected constant {const_val}, got {val}"));
            return;
        }
    }
    if let Some(enum_vals) = obj.get("enum").and_then(Value::as_array) {
        if !enum_vals.iter().any(|e| e == val) {
            errs.push(format!("{path}: value {val} is not in enum {enum_vals:?}"));
            return;
        }
    }
    if let Some(any_of) = obj
        .get("anyOf")
        .or_else(|| obj.get("oneOf"))
        .and_then(Value::as_array)
    {
        if !any_of.is_empty() {
            let mut matched = false;
            for sub in any_of {
                let mut sub_errs = Vec::new();
                validate_json_schema(sub, val, path, &mut sub_errs);
                if sub_errs.is_empty() {
                    matched = true;
                    break;
                }
            }
            if !matched {
                errs.push(format!("{path}: did not match anyOf/oneOf schema"));
            }
        }
    }
    if let Some(all_of) = obj.get("allOf").and_then(Value::as_array) {
        for sub in all_of {
            validate_json_schema(sub, val, path, errs);
        }
    }
    if let Some(ty) = obj.get("type") {
        let allowed: Vec<&str> = match ty {
            Value::String(s) => vec![s.as_str()],
            Value::Array(arr) => arr.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };
        if !allowed.is_empty() && !allowed.iter().any(|t| value_matches_type(val, t)) {
            errs.push(format!(
                "{path}: expected type {}, got {}",
                allowed.join("|"),
                json_type_name(val)
            ));
            return;
        }
    }
    match val {
        Value::Object(map) => {
            if let Some(req) = obj.get("required").and_then(Value::as_array) {
                for r in req {
                    if let Some(k) = r.as_str() {
                        if !map.contains_key(k) {
                            errs.push(format!("{path}: missing required property `{k}`"));
                        }
                    }
                }
            }
            let props = obj.get("properties").and_then(Value::as_object);
            if let Some(props_map) = props {
                for (k, sub_schema) in props_map {
                    if let Some(v) = map.get(k) {
                        let child_path = if path == "$" {
                            format!("$.{k}")
                        } else {
                            format!("{path}.{k}")
                        };
                        validate_json_schema(sub_schema, v, &child_path, errs);
                    }
                }
            }
            if let Some(addl) = obj.get("additionalProperties") {
                if addl == &Value::Bool(false) {
                    for k in map.keys() {
                        let known = props.map(|p| p.contains_key(k)).unwrap_or(false);
                        if !known {
                            errs.push(format!("{path}: unexpected additional property `{k}`"));
                        }
                    }
                } else if addl.is_object() {
                    for (k, v) in map {
                        let known = props.map(|p| p.contains_key(k)).unwrap_or(false);
                        if !known {
                            let child_path = format!("{path}.{k}");
                            validate_json_schema(addl, v, &child_path, errs);
                        }
                    }
                }
            }
        }
        Value::Array(arr) => {
            if let Some(min_i) = obj.get("minItems").and_then(Value::as_u64) {
                if (arr.len() as u64) < min_i {
                    errs.push(format!(
                        "{path}: array length {} < minItems {min_i}",
                        arr.len()
                    ));
                }
            }
            if let Some(max_i) = obj.get("maxItems").and_then(Value::as_u64) {
                if (arr.len() as u64) > max_i {
                    errs.push(format!(
                        "{path}: array length {} > maxItems {max_i}",
                        arr.len()
                    ));
                }
            }
            if let Some(item_schema) = obj.get("items") {
                for (idx, item) in arr.iter().enumerate() {
                    let child_path = format!("{path}[{idx}]");
                    validate_json_schema(item_schema, item, &child_path, errs);
                }
            }
        }
        Value::String(s) => {
            let char_len = s.chars().count() as u64;
            if let Some(min_l) = obj.get("minLength").and_then(Value::as_u64) {
                if char_len < min_l {
                    errs.push(format!(
                        "{path}: string length {char_len} < minLength {min_l}"
                    ));
                }
            }
            if let Some(max_l) = obj.get("maxLength").and_then(Value::as_u64) {
                if char_len > max_l {
                    errs.push(format!(
                        "{path}: string length {char_len} > maxLength {max_l}"
                    ));
                }
            }
        }
        Value::Number(n) => {
            if let Some(f) = n.as_f64() {
                if let Some(min_n) = obj.get("minimum").and_then(Value::as_f64) {
                    if f < min_n {
                        errs.push(format!("{path}: {f} < minimum {min_n}"));
                    }
                }
                if let Some(max_n) = obj.get("maximum").and_then(Value::as_f64) {
                    if f > max_n {
                        errs.push(format!("{path}: {f} > maximum {max_n}"));
                    }
                }
            }
        }
        _ => {}
    }
}

fn value_matches_type(val: &Value, expected: &str) -> bool {
    match expected {
        "object" => val.is_object(),
        "array" => val.is_array(),
        "string" => val.is_string(),
        "boolean" => val.is_boolean(),
        "null" => val.is_null(),
        "number" => val.is_number(),
        "integer" => {
            val.as_i64().is_some()
                || val.as_u64().is_some()
                || val
                    .as_f64()
                    .map(|f| f.is_finite() && f.fract() == 0.0)
                    .unwrap_or(false)
        }
        _ => true,
    }
}

fn json_type_name(val: &Value) -> &'static str {
    match val {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn validate_with_string_recovery(schema: &Value, data: Value) -> Result<Value, Vec<String>> {
    let mut errs = Vec::new();
    validate_json_schema(schema, &data, "$", &mut errs);
    if errs.is_empty() {
        return Ok(data);
    }
    if let Value::String(ref raw) = data {
        if let Ok(parsed) = serde_json::from_str::<Value>(raw.trim()) {
            let mut parsed_errs = Vec::new();
            validate_json_schema(schema, &parsed, "$", &mut parsed_errs);
            if parsed_errs.is_empty() {
                return Ok(parsed);
            }
        }
    }
    Err(errs)
}

fn all_required_sections_present(schema: &Value, sections: &Map<String, Value>) -> bool {
    let Some(req) = schema.get("required").and_then(Value::as_array) else {
        return false;
    };
    !req.is_empty()
        && req
            .iter()
            .filter_map(Value::as_str)
            .all(|k| sections.contains_key(k))
}

pub fn handle_yield_call(state: &mut YieldState, args_json: &str) -> String {
    let args = match super::parse_args_resilient(args_json) {
        Ok(v) => v,
        Err(e) => {
            return format!(
                "yield error: malformed JSON ({e}). Submit success as {{\"data\":<your output>}} or failure as {{\"error\":\"message\"}}."
            );
        }
    };
    let ytype = match parse_yield_type(args.get("type")) {
        Ok(t) => t,
        Err(e) => return e,
    };

    let raw_data = args.get("data").filter(|v| !v.is_null()).cloned();
    let has_data = raw_data.is_some();
    let yerror = match parse_yield_error(args.get("error"), has_data) {
        Ok(e) => e,
        Err(e) => return e,
    };

    if has_data && yerror.is_some() {
        return format!(
            "yield error: cannot supply both `data` and `error` (got error={:?}). Submit either {{\"data\":...}} OR {{\"error\":\"...\"}}.",
            yerror.unwrap_or_default()
        );
    }

    if let Some(err_msg) = yerror {
        state.final_yield = Some(YieldOutcome::Failed {
            error: err_msg.clone(),
        });
        return format!("Yield failure recorded: {err_msg}");
    }

    match ytype {
        Some(YieldType::Sections(labels)) => {
            let Some(data) = raw_data else {
                return "yield error: incremental section yield requires `data`.".to_string();
            };
            if labels.len() == 1 {
                let label = &labels[0];
                if let Some(sub_schema) = state
                    .output_schema
                    .as_ref()
                    .and_then(|s| s.get("properties"))
                    .and_then(|p| p.get(label))
                {
                    match validate_with_string_recovery(sub_schema, data) {
                        Ok(valid) => {
                            state.sections.insert(label.clone(), valid);
                        }
                        Err(errs) => {
                            return format!(
                                "yield error for section `{label}`:\n- {}",
                                errs.join("\n- ")
                            );
                        }
                    }
                } else {
                    state.sections.insert(label.clone(), data);
                }
            } else if let Some(obj) = data.as_object() {
                for label in &labels {
                    if let Some(val) = obj.get(label) {
                        state.sections.insert(label.clone(), val.clone());
                    }
                }
            } else {
                for label in &labels {
                    state.sections.insert(label.clone(), data.clone());
                }
            }

            if let Some(schema) = state.output_schema.as_ref() {
                if all_required_sections_present(schema, &state.sections) {
                    let assembled = Value::Object(state.sections.clone());
                    match validate_with_string_recovery(schema, assembled.clone()) {
                        Ok(valid) => {
                            state.final_yield = Some(YieldOutcome::Success {
                                data: valid,
                                schema_overridden: false,
                            });
                            return format!(
                                "Recorded section(s) {}; all required sections complete — final yield accepted.",
                                labels.join(", ")
                            );
                        }
                        Err(errs) => {
                            return format!(
                                "Recorded section(s) {}, but assembled schema validation failed:\n- {}",
                                labels.join(", "),
                                errs.join("\n- ")
                            );
                        }
                    }
                }
            }
            format!(
                "Recorded section(s) {}. Call `yield` with remaining sections or a terminal `type` string to finalize.",
                labels.join(", ")
            )
        }
        Some(YieldType::Terminal) | None => {
            let payload = match raw_data {
                Some(d) => d,
                None if !state.sections.is_empty()
                    && matches!(ytype, Some(YieldType::Terminal)) =>
                {
                    Value::Object(state.sections.clone())
                }
                None => {
                    return "yield error: missing `data` or `error`. Submit {\"data\":<your output>} or {\"error\":\"message\"}.".to_string();
                }
            };

            if let Some(schema) = state.output_schema.as_ref() {
                match validate_with_string_recovery(schema, payload.clone()) {
                    Ok(valid) => {
                        state.final_yield = Some(YieldOutcome::Success {
                            data: valid,
                            schema_overridden: false,
                        });
                        "Yield accepted (schema validated).".to_string()
                    }
                    Err(errs) => {
                        if state.retries_left > 0 {
                            state.retries_left -= 1;
                            format!(
                                "yield schema validation failed ({} retries remaining):\n- {}\nFix `data` to match the required output_schema and call `yield` again.",
                                state.retries_left,
                                errs.join("\n- ")
                            )
                        } else {
                            state.final_yield = Some(YieldOutcome::Success {
                                data: payload,
                                schema_overridden: true,
                            });
                            "Yield accepted with schema override (retry budget exhausted)."
                                .to_string()
                        }
                    }
                }
            } else {
                state.final_yield = Some(YieldOutcome::Success {
                    data: payload,
                    schema_overridden: false,
                });
                "Yield accepted.".to_string()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn yield_validates_schema_recovers_string_json_and_overrides_after_budget() {
        let schema = json!({
            "type": "object",
            "properties": {
                "count": { "type": "integer", "minimum": 1 },
                "files": { "type": "array", "items": { "type": "string" } }
            },
            "required": ["count", "files"],
            "additionalProperties": false
        });
        let mut st = YieldState::new(Some(schema.clone()));

        // Placeholder error next to valid string-encoded JSON recovers cleanly.
        let ok = handle_yield_call(
            &mut st,
            &json!({
                "data": "{\"count\": 3, \"files\": [\"a.rs\"]}",
                "error": "none"
            })
            .to_string(),
        );
        assert!(ok.contains("accepted"), "{ok}");
        assert!(matches!(
            st.final_yield,
            Some(YieldOutcome::Success {
                schema_overridden: false,
                ..
            })
        ));

        // Invalid payload retries MAX_SCHEMA_RETRIES times, then overrides in lockstep.
        let mut st2 = YieldState::new(Some(schema));
        for expected_left in [1, 0] {
            let msg = handle_yield_call(&mut st2, &json!({"data": {"count": 0}}).to_string());
            assert!(msg.contains(&format!("{expected_left} retries")), "{msg}");
            assert!(!st2.is_finished());
        }
        let final_msg = handle_yield_call(&mut st2, &json!({"data": {"count": 0}}).to_string());
        assert!(final_msg.contains("schema override"), "{final_msg}");
        assert!(matches!(
            st2.final_yield,
            Some(YieldOutcome::Success {
                schema_overridden: true,
                ..
            })
        ));
    }

    #[test]
    fn yield_supports_incremental_workpool_sections_and_conflict_rejection() {
        let schema = json!({
            "type": "object",
            "properties": {
                "a": { "type": "integer" },
                "b": { "type": "string" }
            },
            "required": ["a", "b"],
            "additionalProperties": false
        });
        let mut st = YieldState::new(Some(schema));

        let conflict = handle_yield_call(
            &mut st,
            &json!({"data": {"a": 1}, "error": "boom"}).to_string(),
        );
        assert!(conflict.contains("cannot supply both"), "{conflict}");

        let s1 = handle_yield_call(&mut st, &json!({"type": ["a"], "data": 42}).to_string());
        assert!(s1.contains("Recorded section"), "{s1}");
        assert!(!st.is_finished());

        let s2 = handle_yield_call(&mut st, &json!({"type": ["b"], "data": "ok"}).to_string());
        assert!(s2.contains("final yield accepted"), "{s2}");
        assert_eq!(
            st.final_yield,
            Some(YieldOutcome::Success {
                data: json!({"a": 42, "b": "ok"}),
                schema_overridden: false
            })
        );
    }
}
