//! HTTP request tool.

use std::time::Duration;

use async_trait::async_trait;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::Method;
use serde_json::{json, Map, Value};

use crate::taskmemo::detailbook::DetailKind;
use crate::tools::{Tool, ToolConfig, ToolError, ToolOutput, ToolSpec};

pub struct HttpRequestTool {
    spec: ToolSpec,
    client: reqwest::Client,
    max_output_bytes: usize,
}

impl HttpRequestTool {
    pub fn new(config: ToolConfig) -> Result<Self, ToolError> {
        let client = reqwest::Client::builder()
            .timeout(config.timeout.max(Duration::from_secs(1)))
            .build()
            .map_err(|err| ToolError::failed("http_request", err.to_string()))?;
        Ok(Self {
            spec: ToolSpec {
                name: "http_request".into(),
                description: "Make an HTTP request. The response body is returned and stored in the DetailBook. Mutating requests require confirmation.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "method": { "type": "string", "description": "HTTP method, defaults to GET" },
                        "url": { "type": "string", "description": "Absolute http(s) URL" },
                        "headers": { "type": "object", "description": "Optional header name/value strings" },
                        "body": { "type": "string", "description": "Optional request body" }
                    },
                    "required": ["url"]
                }),
                idempotent: false,
            },
            client,
            max_output_bytes: config.max_output_bytes,
        })
    }
}

#[async_trait]
impl Tool for HttpRequestTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn needs_confirm(&self, _args: &Value) -> bool {
        true
    }

    async fn execute(&self, args: Value) -> Result<ToolOutput, ToolError> {
        let url = required_string(&args, "http_request", "url")?;
        let method_text = args
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or("GET")
            .to_uppercase();
        let method = Method::from_bytes(method_text.as_bytes()).map_err(|_| {
            ToolError::invalid(
                "http_request",
                format!("invalid HTTP method `{method_text}`"),
            )
        })?;

        let mut request = self.client.request(method.clone(), &url);
        if let Some(headers) = args.get("headers") {
            request = request.headers(headers_value(headers)?);
        }
        if let Some(body) = args.get("body").and_then(Value::as_str) {
            request = request.body(body.to_owned());
        }

        let response = request
            .send()
            .await
            .map_err(|err| ToolError::failed("http_request", err.to_string()))?;
        let status = response.status();
        let status_code = status.as_u16();
        let headers = headers_json(response.headers());
        let mut content = response
            .bytes()
            .await
            .map_err(|err| ToolError::failed("http_request", err.to_string()))?
            .to_vec();
        let truncated = content.len() > self.max_output_bytes;
        if truncated {
            content.truncate(self.max_output_bytes);
        }

        let summary = format!(
            "{} {} -> {}{}",
            method,
            url,
            status,
            if truncated { " (truncated)" } else { "" }
        );
        let output = ToolOutput {
            content,
            kind: DetailKind::HttpBody,
            is_error: !status.is_success(),
            summary,
            metadata: json!({
                "url": url,
                "method": method.as_str(),
                "status": status_code,
                "headers": headers,
                "truncated": truncated,
            }),
        };
        Ok(output)
    }
}

fn required_string(args: &Value, tool: &str, field: &str) -> Result<String, ToolError> {
    args.get(field)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ToolError::invalid(tool, format!("missing non-empty string `{field}`")))
}

fn headers_value(value: &Value) -> Result<HeaderMap, ToolError> {
    let object = value
        .as_object()
        .ok_or_else(|| ToolError::invalid("http_request", "`headers` must be an object"))?;
    let mut headers = HeaderMap::new();
    for (name, value) in object {
        let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| {
            ToolError::invalid("http_request", format!("invalid header name `{name}`"))
        })?;
        let value = value
            .as_str()
            .ok_or_else(|| ToolError::invalid("http_request", "header values must be strings"))?;
        let value = HeaderValue::from_str(value).map_err(|_| {
            ToolError::invalid("http_request", "header value contains invalid characters")
        })?;
        headers.insert(name, value);
    }
    Ok(headers)
}

fn headers_json(headers: &HeaderMap) -> Value {
    let mut object = Map::new();
    for (name, value) in headers {
        object.insert(
            name.as_str().to_owned(),
            Value::String(value.to_str().unwrap_or("<binary>").to_owned()),
        );
    }
    Value::Object(object)
}
