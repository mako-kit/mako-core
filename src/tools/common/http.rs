//! HTTP request tool.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use async_trait::async_trait;
use ipnet::IpNet;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::{Method, Url};
use serde_json::{json, Map, Value};
use tokio::net::lookup_host;

use crate::taskmemo::detailbook::DetailKind;
use crate::tools::{Tool, ToolConfig, ToolEffect, ToolError, ToolOutput, ToolSpec};

pub struct HttpRequestTool {
    spec: ToolSpec,
    max_output_bytes: usize,
    timeout: Duration,
    allow_ips: Vec<IpNet>,
}

impl HttpRequestTool {
    pub fn new(config: ToolConfig) -> Result<Self, ToolError> {
        Self::new_confined(config, Vec::new())
    }

    /// Build the network tool used inside the HTTP worker. The allowlist is
    /// immutable for the worker and is applied after DNS resolution, before
    /// reqwest is allowed to connect.
    pub fn new_confined(config: ToolConfig, allow_ips: Vec<IpNet>) -> Result<Self, ToolError> {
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
            max_output_bytes: config.max_output_bytes,
            timeout: config.timeout.max(Duration::from_secs(1)),
            allow_ips,
        })
    }

    async fn client_for(&self, url: &Url) -> Result<reqwest::Client, ToolError> {
        let host = url
            .host_str()
            .ok_or_else(|| ToolError::invalid("http_request", "URL has no host"))?;
        let port = url
            .port_or_known_default()
            .ok_or_else(|| ToolError::invalid("http_request", "URL has no port"))?;

        let resolved = if let Ok(ip) = host.parse::<IpAddr>() {
            vec![ip]
        } else {
            lookup_host((host, port))
                .await
                .map_err(|err| {
                    ToolError::failed("http_request", format!("DNS resolution failed: {err}"))
                })?
                .map(|addr| addr.ip())
                .collect()
        };
        if resolved.is_empty() {
            return Err(ToolError::failed(
                "http_request",
                "DNS resolution returned no addresses",
            ));
        }
        if self.allow_ips.is_empty() {
            return Err(ToolError::PermissionDenied {
                tool: "http_request".into(),
                message: "http allowlist is empty".into(),
            });
        }
        for ip in &resolved {
            if !self.allow_ips.iter().any(|network| network.contains(ip)) {
                return Err(ToolError::PermissionDenied {
                    tool: "http_request".into(),
                    message: format!("resolved IP `{ip}` is not in http_allow_ips"),
                });
            }
        }

        let pinned = resolved[0];
        let builder = reqwest::Client::builder()
            .timeout(self.timeout)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy();
        let builder = if host.parse::<IpAddr>().is_ok() {
            builder
        } else {
            builder.resolve(host, SocketAddr::new(pinned, port))
        };
        builder
            .build()
            .map_err(|err| ToolError::failed("http_request", err.to_string()))
    }
}

#[async_trait]
impl Tool for HttpRequestTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::Network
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

        let parsed = Url::parse(&url)
            .map_err(|err| ToolError::invalid("http_request", format!("invalid URL: {err}")))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(ToolError::PermissionDenied {
                tool: "http_request".into(),
                message: "only http(s) URLs are allowed".into(),
            });
        }
        let client = self.client_for(&parsed).await?;
        let mut request = client.request(method.clone(), parsed);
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
            error_reason: (!status.is_success()).then_some(crate::event::ErrorReason::ToolFailed),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::Tool;
    use std::path::Path;
    use std::str::FromStr;
    use tempfile::tempdir;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn config(root: &Path) -> ToolConfig {
        ToolConfig {
            workspace_root: root.to_path_buf(),
            timeout: Duration::from_secs(5),
            max_output_bytes: 1024,
        }
    }

    #[tokio::test]
    async fn empty_allowlist_rejects_before_connect() {
        let dir = tempdir().unwrap();
        let tool = HttpRequestTool::new_confined(config(dir.path()), Vec::new()).unwrap();
        let err = tool
            .execute(json!({"url": "http://127.0.0.1:9/"}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("allowlist is empty"));
    }

    #[tokio::test]
    #[ignore = "requires permission to bind a loopback test server"]
    async fn allowlisted_resolved_ip_is_reachable() {
        let dir = tempdir().unwrap();
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/ok"))
            .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
            .mount(&server)
            .await;
        let allow = vec![IpNet::from_str("127.0.0.1/32").unwrap()];
        let tool = HttpRequestTool::new_confined(config(dir.path()), allow).unwrap();
        let output = tool
            .execute(json!({"url": format!("{}/ok", server.uri())}))
            .await
            .unwrap();
        assert!(!output.is_error);
        assert_eq!(output.content, b"ok");
    }

    #[tokio::test]
    #[ignore = "requires permission to bind a loopback test server"]
    async fn redirects_are_failures_and_are_not_followed() {
        let dir = tempdir().unwrap();
        let target = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/target"))
            .respond_with(ResponseTemplate::new(200).set_body_string("followed"))
            .mount(&target)
            .await;
        let redirector = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/start"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("Location", format!("{}/target", target.uri())),
            )
            .mount(&redirector)
            .await;
        let allow = vec![IpNet::from_str("127.0.0.1/32").unwrap()];
        let tool = HttpRequestTool::new_confined(config(dir.path()), allow).unwrap();
        let output = tool
            .execute(json!({"url": format!("{}/start", redirector.uri())}))
            .await
            .unwrap();
        assert!(output.is_error);
        assert_eq!(output.metadata["status"], 302);
        assert_ne!(output.content, b"followed");
    }
}
