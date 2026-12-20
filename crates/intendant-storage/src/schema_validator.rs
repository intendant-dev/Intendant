use crate::live_audio_types::{FieldType, QuarantinePayload, ResponseSchema};

/// A single validation error found during schema validation.
#[derive(Debug, Clone)]
pub struct ValidationError {
    pub field: String,
    pub message: String,
}

impl std::fmt::Display for ValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.field, self.message)
    }
}

/// Callback for quarantining oversized or rejected string content.
/// Returns the quarantine payload reference (without the content itself).
#[allow(dead_code)]
type QuarantineFn<'a> = &'a mut dyn FnMut(&str, &str, &str) -> QuarantinePayload;

/// Validate a JSON value against a ResponseSchema.
///
/// Returns the cleaned value (with tainted annotations) on success,
/// or a list of validation errors on failure. Oversized strings are
/// truncated in the returned value and the full content is quarantined
/// via the provided callback.
pub fn validate(
    schema: &ResponseSchema,
    value: &serde_json::Value,
    quarantine_fn: &mut dyn FnMut(&str, &str, &str) -> QuarantinePayload,
) -> Result<(serde_json::Value, Vec<QuarantinePayload>), Vec<ValidationError>> {
    let obj = match value.as_object() {
        Some(o) => o,
        None => {
            return Err(vec![ValidationError {
                field: "<root>".into(),
                message: "expected JSON object".into(),
            }]);
        }
    };

    let mut errors = Vec::new();
    let mut result = serde_json::Map::new();
    let mut quarantined = Vec::new();

    for field_spec in &schema.fields {
        let field_value = obj.get(&field_spec.name);

        if field_spec.required {
            let is_missing = field_value.is_none()
                || field_value == Some(&serde_json::Value::Null)
                || field_value.and_then(|v| v.as_str()) == Some("");
            if is_missing {
                errors.push(ValidationError {
                    field: field_spec.name.clone(),
                    message: "required field missing or empty".into(),
                });
                continue;
            }
        }

        if let Some(val) = field_value {
            match validate_field(&field_spec.name, &field_spec.field_type, val, quarantine_fn) {
                Ok((cleaned, mut q)) => {
                    result.insert(field_spec.name.clone(), cleaned);
                    quarantined.append(&mut q);
                }
                Err(mut errs) => {
                    errors.append(&mut errs);
                }
            }
        }
    }

    // The advertised JSON Schema says `additionalProperties: false` — honor
    // it. This input comes from an untrusted voice model mid-call, so an
    // unknown field is a hard reject, not a silent drop: the caller's error
    // path quarantines the raw payload, and nothing undeclared ever passes
    // through unexamined.
    for key in obj.keys() {
        if !schema.fields.iter().any(|f| &f.name == key) {
            errors.push(ValidationError {
                field: key.clone(),
                message: "unknown field (the schema is additionalProperties: false)".into(),
            });
        }
    }

    if errors.is_empty() {
        Ok((serde_json::Value::Object(result), quarantined))
    } else {
        Err(errors)
    }
}

fn validate_field(
    name: &str,
    field_type: &FieldType,
    value: &serde_json::Value,
    quarantine_fn: &mut dyn FnMut(&str, &str, &str) -> QuarantinePayload,
) -> Result<(serde_json::Value, Vec<QuarantinePayload>), Vec<ValidationError>> {
    let mut quarantined = Vec::new();

    match field_type {
        FieldType::Boolean => {
            if value.is_boolean() {
                Ok((value.clone(), quarantined))
            } else {
                Err(vec![ValidationError {
                    field: name.into(),
                    message: format!("expected boolean, got {}", value_type_name(value)),
                }])
            }
        }
        FieldType::Integer { min, max } => {
            let n = match value.as_i64() {
                Some(n) => n,
                None => {
                    return Err(vec![ValidationError {
                        field: name.into(),
                        message: format!("expected integer, got {}", value_type_name(value)),
                    }]);
                }
            };
            if let Some(lo) = min {
                if n < *lo {
                    return Err(vec![ValidationError {
                        field: name.into(),
                        message: format!("value {} below minimum {}", n, lo),
                    }]);
                }
            }
            if let Some(hi) = max {
                if n > *hi {
                    return Err(vec![ValidationError {
                        field: name.into(),
                        message: format!("value {} above maximum {}", n, hi),
                    }]);
                }
            }
            Ok((value.clone(), quarantined))
        }
        FieldType::String {
            max_length,
            allowed_values,
            tainted,
        } => {
            let s = match value.as_str() {
                Some(s) => s,
                None => {
                    return Err(vec![ValidationError {
                        field: name.into(),
                        message: format!("expected string, got {}", value_type_name(value)),
                    }]);
                }
            };

            // Check allowed values (enum constraint)
            if let Some(allowed) = allowed_values {
                if !allowed.iter().any(|a| a == s) {
                    return Err(vec![ValidationError {
                        field: name.into(),
                        message: format!("value {:?} not in allowed values: {:?}", s, allowed),
                    }]);
                }
            }

            // Check max length — truncate and quarantine if exceeded
            let result_str = if let Some(max_len) = max_length {
                if s.chars().count() > *max_len {
                    let payload = quarantine_fn(name, "string_overflow", s);
                    quarantined.push(payload);
                    // Truncate to max_length
                    s.chars().take(*max_len).collect::<String>()
                } else {
                    s.to_string()
                }
            } else {
                s.to_string()
            };

            if *tainted {
                // Wrap tainted strings in an object with the __tainted marker
                let wrapped = serde_json::json!({
                    "value": result_str,
                    "__tainted": true,
                });
                Ok((wrapped, quarantined))
            } else {
                Ok((serde_json::Value::String(result_str), quarantined))
            }
        }
        FieldType::Array {
            element_type,
            max_items,
        } => {
            let arr = match value.as_array() {
                Some(a) => a,
                None => {
                    return Err(vec![ValidationError {
                        field: name.into(),
                        message: format!("expected array, got {}", value_type_name(value)),
                    }]);
                }
            };

            if let Some(max) = max_items {
                if arr.len() > *max {
                    return Err(vec![ValidationError {
                        field: name.into(),
                        message: format!("array has {} items, maximum is {}", arr.len(), max),
                    }]);
                }
            }

            let mut result_arr = Vec::new();
            let mut errors = Vec::new();
            for (i, item) in arr.iter().enumerate() {
                let elem_name = format!("{}[{}]", name, i);
                match validate_field(&elem_name, element_type, item, quarantine_fn) {
                    Ok((cleaned, mut q)) => {
                        result_arr.push(cleaned);
                        quarantined.append(&mut q);
                    }
                    Err(mut errs) => {
                        errors.append(&mut errs);
                    }
                }
            }

            if errors.is_empty() {
                Ok((serde_json::Value::Array(result_arr), quarantined))
            } else {
                Err(errors)
            }
        }
    }
}

fn value_type_name(v: &serde_json::Value) -> &'static str {
    match v {
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "boolean",
        serde_json::Value::Number(_) => "number",
        serde_json::Value::String(_) => "string",
        serde_json::Value::Array(_) => "array",
        serde_json::Value::Object(_) => "object",
    }
}

/// Convert a ResponseSchema to a standard JSON Schema object.
/// This is included in the live model's system prompt so it knows what to produce.
pub fn to_json_schema(schema: &ResponseSchema) -> serde_json::Value {
    let mut properties = serde_json::Map::new();
    let mut required = Vec::new();

    for field in &schema.fields {
        let mut prop = field_type_to_json_schema(&field.field_type);
        if let Some(desc) = &field.description {
            prop.as_object_mut().unwrap().insert(
                "description".into(),
                serde_json::Value::String(desc.clone()),
            );
        }
        properties.insert(field.name.clone(), prop);
        if field.required {
            required.push(serde_json::Value::String(field.name.clone()));
        }
    }

    serde_json::json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

fn field_type_to_json_schema(ft: &FieldType) -> serde_json::Value {
    match ft {
        FieldType::Boolean => serde_json::json!({"type": "boolean"}),
        FieldType::Integer { min, max } => {
            let mut schema = serde_json::json!({"type": "integer"});
            if let Some(lo) = min {
                schema["minimum"] = serde_json::json!(lo);
            }
            if let Some(hi) = max {
                schema["maximum"] = serde_json::json!(hi);
            }
            schema
        }
        FieldType::String {
            max_length,
            allowed_values,
            ..
        } => {
            let mut schema = serde_json::json!({"type": "string"});
            if let Some(max) = max_length {
                schema["maxLength"] = serde_json::json!(max);
            }
            if let Some(vals) = allowed_values {
                schema["enum"] = serde_json::json!(vals);
            }
            schema
        }
        FieldType::Array {
            element_type,
            max_items,
        } => {
            let mut schema = serde_json::json!({
                "type": "array",
                "items": field_type_to_json_schema(element_type),
            });
            if let Some(max) = max_items {
                schema["maxItems"] = serde_json::json!(max);
            }
            schema
        }
    }
}

/// Convert a ResponseSchema to Gemini's generation_config.response_schema format.
/// Gemini uses a subset of JSON Schema with some differences.
#[allow(dead_code)]
pub fn to_gemini_response_schema(schema: &ResponseSchema) -> serde_json::Value {
    // Gemini uses the same JSON Schema subset, so delegate to the standard conversion.
    to_json_schema(schema)
}
