use serde_json::{Map, Value};

const NOT_AN_OBJECT: &str = "Not run: the arguments of `{tool}` are not a JSON object: \
     {arguments}. Call it again with one JSON object.";

const UNKNOWN_ARGUMENT: &str = "Not run: `{tool}` does not take {unknown}. It takes {known}.";

const NO_ARGUMENTS: &str = "no arguments";

const MISFIT: &str = "Not run: the arguments of `{tool}` do not fit its schema: \
     {problems}. Call it again with arguments that fit.";

const SHOWN_PROBLEMS: usize = 5;

const TWO_TO_THE_63: f64 = 9_223_372_036_854_775_808.0;

const TWO_TO_THE_64: f64 = 18_446_744_073_709_551_616.0;

pub(crate) fn refusal(tool: &str, schema: &Value, arguments: &Value) -> Option<String> {
    let Value::Object(fields) = arguments else {
        let echoed = crate::agent::entries::echoed_arguments(arguments);
        return Some(NOT_AN_OBJECT.replace("{tool}", tool).replace("{arguments}", &echoed));
    };
    if let Some(declared) = closed_properties(schema) {
        let unknown: Vec<&String> = fields.keys().filter(|k| !declared.contains_key(*k)).collect();
        if !unknown.is_empty() {
            let known = match quoted(declared.keys()) {
                known if known.is_empty() => NO_ARGUMENTS.to_string(),
                known => known,
            };
            return Some(
                UNKNOWN_ARGUMENT
                    .replace("{tool}", tool)
                    .replace("{unknown}", &quoted(unknown.into_iter()))
                    .replace("{known}", &known),
            );
        }
    }
    let problems = problems(schema, arguments);
    if problems.is_empty() {
        return None;
    }
    let mut named: Vec<String> = problems.iter().take(SHOWN_PROBLEMS).cloned().collect();
    if problems.len() > SHOWN_PROBLEMS {
        named.push(format!("and {} more", problems.len() - SHOWN_PROBLEMS));
    }
    Some(MISFIT.replace("{tool}", tool).replace("{problems}", &named.join("; ")))
}

pub(crate) fn whole_numbers_as_integers(schema: &Value, value: &mut Value) {
    let Value::Object(schema) = schema else { return };
    match value {
        Value::Number(_) if schema.get("type") == Some(&Value::from("integer")) => {
            if let Some(integer) = as_integer(value) {
                *value = integer;
            }
        }
        Value::Object(fields) => {
            let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
                return;
            };
            for (key, field) in fields.iter_mut() {
                if let Some(property) = properties.get(key) {
                    whole_numbers_as_integers(property, field);
                }
            }
        }
        Value::Array(items) => {
            let Some(each) = schema.get("items") else { return };
            for item in items {
                whole_numbers_as_integers(each, item);
            }
        }
        _ => {}
    }
}

fn as_integer(value: &Value) -> Option<Value> {
    if value.is_i64() || value.is_u64() {
        return None;
    }
    let n = value.as_f64()?;
    if n.fract() != 0.0 || !(-TWO_TO_THE_63..TWO_TO_THE_64).contains(&n) {
        return None;
    }
    Some(if n < 0.0 { Value::from(n as i64) } else { Value::from(n as u64) })
}

fn closed_properties(schema: &Value) -> Option<&Map<String, Value>> {
    let open = schema.get("additionalProperties").is_some_and(|more| more != &Value::Bool(false));
    schema.get("properties").and_then(Value::as_object).filter(|_| !open)
}

fn quoted<'a>(names: impl Iterator<Item = &'a String>) -> String {
    names.map(|name| format!("`{name}`")).collect::<Vec<_>>().join(", ")
}

fn problems(schema: &Value, value: &Value) -> Vec<String> {
    let mut found = Vec::new();
    check(schema, value, "", &mut found);
    found
}

fn check(schema: &Value, value: &Value, at: &str, found: &mut Vec<String>) {
    let Value::Object(schema) = schema else { return };
    if let Some(Value::String(wanted)) = schema.get("type") {
        if !has_type(wanted, value) {
            found.push(format!("{} must be {}, not {}", place(at), article(wanted), kind(value)));
            return;
        }
    }
    match value {
        Value::Object(fields) => object(schema, fields, at, found),
        Value::Array(items) => array(schema, items, at, found),
        Value::Number(number) => {
            let bound = schema.get("minimum").and_then(Value::as_f64);
            if let (Some(bound), Some(n)) = (bound, number.as_f64()) {
                if n < bound {
                    let shown = &schema["minimum"];
                    found.push(format!("{} must be at least {shown}, not {number}", place(at)));
                }
            }
        }
        _ => {}
    }
}

fn object(
    schema: &Map<String, Value>,
    fields: &Map<String, Value>,
    at: &str,
    found: &mut Vec<String>,
) {
    let properties = schema.get("properties").and_then(Value::as_object);
    let required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|names| names.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let closed = schema.get("additionalProperties") == Some(&Value::Bool(false));
    for (key, field) in fields {
        let here = format!("{at}/{key}");
        match properties.and_then(|declared| declared.get(key)) {
            Some(_) if field.is_null() && !required.contains(&key.as_str()) => {}
            Some(property) => check(property, field, &here, found),
            None if closed => {
                let keys = quoted(properties.into_iter().flat_map(Map::keys));
                found.push(format!("{here} is not a key here; the keys are {keys}"));
            }
            None => {}
        }
    }
    for name in required {
        if !fields.contains_key(name) {
            found.push(format!("{at}/{name} is missing"));
        }
    }
}

fn array(schema: &Map<String, Value>, items: &[Value], at: &str, found: &mut Vec<String>) {
    if let Some(least) = schema.get("minItems").and_then(Value::as_u64) {
        if (items.len() as u64) < least {
            let unit = if least == 1 { "item" } else { "items" };
            found.push(format!(
                "{} must hold at least {least} {unit}, not {}",
                place(at),
                items.len()
            ));
        }
    }
    if let Some(each) = schema.get("items") {
        for (index, item) in items.iter().enumerate() {
            check(each, item, &format!("{at}/{index}"), found);
        }
    }
}

fn place(at: &str) -> &str {
    if at.is_empty() {
        "the arguments"
    } else {
        at
    }
}

fn has_type(wanted: &str, value: &Value) -> bool {
    match wanted {
        "string" => value.is_string(),
        "integer" => value.is_i64() || value.is_u64() || as_integer(value).is_some(),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        "null" => value.is_null(),
        _ => true,
    }
}

fn article(wanted: &str) -> String {
    match wanted {
        "integer" | "array" | "object" => format!("an {wanted}"),
        "null" => wanted.to_string(),
        _ => format!("a {wanted}"),
    }
}

fn kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn schema() -> Value {
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "path": {"type": "string"},
                "depth": {"type": "integer", "minimum": 0},
                "hidden": {"type": "boolean"},
                "edits": {
                    "type": "array",
                    "minItems": 1,
                    "items": {
                        "type": "object",
                        "additionalProperties": false,
                        "properties": {"old_text": {"type": "string"}, "new_text": {"type": "string"}},
                        "required": ["old_text", "new_text"]
                    }
                },
                "arguments": {"type": "object"}
            },
            "required": ["path"]
        })
    }

    #[test]
    fn each_problem_is_named_by_its_json_pointer_and_what_it_should_be() {
        let cases: &[(Value, &[&str])] = &[
            (json!({"path": "a"}), &[]),
            (json!({"path": "a", "depth": null, "hidden": null}), &[]),
            (json!({"path": "a", "arguments": {"anything": [1, {"nested": null}]}}), &[]),
            (json!({"path": 3}), &["/path must be a string, not a number"]),
            (json!({"path": null}), &["/path must be a string, not null"]),
            (json!({}), &["/path is missing"]),
            (json!({"path": "a", "depth": -1}), &["/depth must be at least 0, not -1"]),
            (json!({"path": "a", "depth": 1.5}), &["/depth must be an integer, not a number"]),
            (json!({"path": "a", "depth": 30.0}), &[]),
            (json!({"path": "a", "depth": 1e300}), &["/depth must be an integer, not a number"]),
            (json!({"path": "a", "depth": -2.0}), &["/depth must be at least 0, not -2.0"]),
            (json!({"path": "a", "hidden": "yes"}), &["/hidden must be a boolean, not a string"]),
            (json!({"path": "a", "edits": []}), &["/edits must hold at least 1 item, not 0"]),
            (
                json!({"path": "a", "arguments": "{}"}),
                &["/arguments must be an object, not a string"],
            ),
            (
                json!({"path": "a", "edits": [{"old_text": "x"}, 4]}),
                &["/edits/0/new_text is missing", "/edits/1 must be an object, not a number"],
            ),
            (
                json!({"path": "a", "edits": [{"old_text": "x", "new_text": "y", "all": true}]}),
                &["/edits/0/all is not a key here; the keys are `old_text`, `new_text`"],
            ),
        ];
        for (arguments, expected) in cases {
            assert_eq!(problems(&schema(), arguments), *expected, "{arguments}");
        }
    }

    #[test]
    fn arguments_that_are_not_an_object_are_refused_with_what_arrived() {
        let cases = [
            (Value::String(r#"{"path": a.rs"#.into()), r#"{"path": a.rs"#),
            (json!([1, 2]), "[1,2]"),
            (json!(null), "null"),
        ];
        for (arguments, echoed) in cases {
            let expected = NOT_AN_OBJECT.replace("{tool}", "read").replace("{arguments}", echoed);
            assert_eq!(refusal("read", &schema(), &arguments), Some(expected), "{arguments}");
        }
    }

    #[test]
    fn an_unknown_top_level_argument_is_refused_by_name_unless_the_schema_leaves_it_open() {
        let open = json!({"type": "object", "additionalProperties": true, "properties": {"a": {}}});
        let unstated = json!({"type": "object", "properties": {"a": {}, "b": {}}});
        let empty = json!({"type": "object", "properties": {}});
        let cases = [
            (&open, json!({"a": 1, "z": 2}), None),
            (&unstated, json!({"a": 1}), None),
            (
                &unstated,
                json!({"z": 1, "y": 2}),
                Some("Not run: `t` does not take `z`, `y`. It takes `a`, `b`."),
            ),
            (
                &empty,
                json!({"z": 1}),
                Some("Not run: `t` does not take `z`. It takes no arguments."),
            ),
        ];
        for (schema, arguments, expected) in cases {
            assert_eq!(refusal("t", schema, &arguments).as_deref(), expected, "{arguments}");
        }
    }

    #[test]
    fn a_misfit_names_at_most_five_problems_and_counts_the_rest() {
        let schema = json!({
            "type": "object",
            "properties": {"a": {"type": "string"}},
            "required": ["a", "b", "c", "d", "e", "f", "g"]
        });
        let got = refusal("t", &schema, &json!({})).expect("refused");
        assert_eq!(
            got,
            "Not run: the arguments of `t` do not fit its schema: /a is missing; /b is missing; \
             /c is missing; /d is missing; /e is missing; and 2 more. Call it again with \
             arguments that fit."
        );
    }

    #[test]
    fn a_whole_number_where_an_integer_is_declared_reaches_the_tool_as_an_integer() {
        let schema = json!({
            "type": "object",
            "properties": {
                "limit": {"type": "integer"},
                "ratio": {"type": "number"},
                "pages": {"type": "array", "items": {"type": "integer"}},
                "nested": {"type": "object", "properties": {"depth": {"type": "integer"}}}
            }
        });
        let cases = [
            (json!({"limit": 30.0}), json!({"limit": 30})),
            (json!({"limit": -4.0}), json!({"limit": -4})),
            (json!({"limit": 30}), json!({"limit": 30})),
            (json!({"limit": 30.5}), json!({"limit": 30.5})),
            (json!({"limit": 1e300}), json!({"limit": 1e300})),
            (json!({"limit": "30"}), json!({"limit": "30"})),
            (json!({"ratio": 2.0}), json!({"ratio": 2.0})),
            (json!({"pages": [1.0, 2.0, 2.5]}), json!({"pages": [1, 2, 2.5]})),
            (json!({"nested": {"depth": 3.0}}), json!({"nested": {"depth": 3}})),
            (json!({"other": 3.0}), json!({"other": 3.0})),
        ];
        for (arguments, expected) in cases {
            let mut got = arguments.clone();
            whole_numbers_as_integers(&schema, &mut got);
            assert_eq!(got, expected, "{arguments}");
            assert_eq!(got.to_string(), expected.to_string(), "{arguments}");
        }
    }

    #[test]
    fn a_whole_float_counts_as_an_integer_only_within_the_range_an_integer_can_hold() {
        let cases = [
            (json!(30.0), true),
            (json!(-30.0), true),
            (json!(0.0), true),
            (json!(-9_223_372_036_854_775_808.0), true),
            (json!(18_446_744_073_709_549_568.0), true),
            (json!(18_446_744_073_709_551_616.0), false),
            (json!(-9_223_372_036_854_777_856.0), false),
            (json!(30.5), false),
            (json!(30), true),
            (json!("30"), false),
        ];
        for (value, integer) in cases {
            assert_eq!(has_type("integer", &value), integer, "{value}");
        }
    }

    #[test]
    fn a_schema_without_a_type_or_with_one_outside_the_subset_admits_anything() {
        for schema in [json!({}), json!({"type": "whatever"}), json!(true)] {
            assert!(problems(&schema, &json!({"x": [1]})).is_empty(), "{schema}");
        }
    }
}
