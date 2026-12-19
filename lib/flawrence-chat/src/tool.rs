use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Tool definition for function calling by LLMs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tool {
    pub name: String,
    pub description: Option<String>,
    /// JSON Schema for the tool parameters.
    pub schema: Option<Value>,
    /// Enable grammar-constrained sampling for tool inputs (provider-dependent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strict: Option<bool>,
}

impl Tool {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: None,
            schema: None,
            strict: None,
        }
    }

    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    pub fn with_schema(mut self, parameters: Value) -> Self {
        self.schema = Some(parameters);
        self
    }

    pub fn with_strict(mut self, strict: bool) -> Self {
        self.strict = Some(strict);
        self
    }
}

/// A tool call returned by the model.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    /// Provider-assigned call ID (e.g. "functions.getWeather:0").
    pub call_id: String,
    /// Function name.
    pub fn_name: String,
    /// Parsed arguments as JSON value.
    pub fn_arguments: Value,
}

impl ToolCall {
    /// The arguments as the JSON object text a provider expects when the call
    /// is sent back as history.
    ///
    /// Arguments that did not parse are kept as a string, so the tool's error
    /// can quote them. Sent back like that, a server that renders them with a
    /// chat template (llama.cpp, for one) rejects every later request of the
    /// conversation. An object inside the string is sent as that object, and
    /// anything else as `{}`: the tool's error already says what was wrong.
    #[must_use]
    pub fn replay_arguments(&self) -> String {
        match &self.fn_arguments {
            Value::Object(_) => self.fn_arguments.to_string(),
            Value::String(text) if matches!(serde_json::from_str(text), Ok(Value::Object(_))) => {
                text.clone()
            }
            _ => "{}".to_string(),
        }
    }
}

/// A tool response sent back to the model.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolResponse {
    pub call_id: String,
    pub content: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn replay(arguments: Value) -> String {
        ToolCall {
            call_id: "call-1".to_string(),
            fn_name: "report_finding".to_string(),
            fn_arguments: arguments,
        }
        .replay_arguments()
    }

    #[test]
    fn replayed_arguments_are_always_a_json_object() {
        assert_eq!(replay(json!({"path": "a.rs"})), r#"{"path":"a.rs"}"#);
        // The whole object arrived as a string; tools accept that.
        assert_eq!(replay(json!(r#"{"path":"a.rs"}"#)), r#"{"path":"a.rs"}"#);
        // Cut off mid-string, as one run saw it.
        assert_eq!(
            replay(json!(r###"{"description":"## Summary\nThe eval"###)),
            "{}"
        );
        assert_eq!(replay(json!("[1]")), "{}");
        assert_eq!(replay(Value::Null), "{}");
    }
}
