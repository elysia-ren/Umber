//! 状态码 → `ModelError` 的通用映射（总案 §28）。
//!
//! 各协议先从错误体提取 provider_code / provider_message 细化，
//! 再落到本表；表本身是协议无关的兜底。

use umber_core::error::{ErrorDetail, ModelError};

pub fn detail(message: impl Into<String>) -> ErrorDetail {
    ErrorDetail::new(message)
}

/// 通用 HTTP 状态兜底映射。`provider_code` / `provider_message` 已由
/// 协议层从错误体提取。
pub fn map_status(status: u16, provider_code: Option<String>, message: String) -> ModelError {
    map_status_with_retry(status, provider_code, message, None)
}

/// 同 `map_status`，额外携带从响应头解析出的 `Retry-After`（总案 §29）。
pub fn map_status_with_retry(
    status: u16,
    provider_code: Option<String>,
    message: String,
    retry_after_ms: Option<u64>,
) -> ModelError {
    let mut d = detail(message.clone());
    d.provider_code = provider_code;
    d.provider_message = Some(message);
    // 保留 HTTP 状态供上层区分"没有 /models（404）"与真实请求错误（§28）
    d.raw_context = Some(serde_json::json!({ "http_status": status }));
    match status {
        401 => ModelError::AuthenticationFailed(d),
        402 | 403 => ModelError::AuthorizationFailed(d),
        404 => ModelError::InvalidRequest(d),
        408 => ModelError::Timeout {
            kind: umber_core::error::TimeoutKind::Connect,
            detail: d,
        },
        409 => ModelError::InvalidRequest(d),
        413 => ModelError::ContextExceeded(d),
        422 | 400 => ModelError::InvalidRequest(d),
        429 => ModelError::RateLimited {
            detail: d,
            retry_after_ms,
        },
        s if (500..600).contains(&s) => ModelError::ProviderError {
            status: Some(s),
            detail: d,
        },
        _ => ModelError::Unknown(d),
    }
}

/// 流内错误（HTTP 200 的 SSE error 事件）按 provider 错误码映射到 Canonical 错误。
///
/// 不能一律按 500 处理：那会把 `invalid_request_error` / `authentication_error`
/// 等不可重试错误标成可重试的 `ProviderError`。未知码才回落到 500。
pub fn map_stream_error(code: Option<&str>, message: String) -> ModelError {
    let lower = code.unwrap_or("").to_lowercase();
    // 有些厂商（如 Gemini）在流内错误里给的是数字 HTTP 状态码
    if let Ok(status) = lower.parse::<u16>() {
        if (400..600).contains(&status) {
            return refine(
                map_status_with_retry(status, code.map(str::to_string), message.clone(), None),
                code,
                &message,
            );
        }
    }
    let mut d = detail(message.clone());
    d.provider_code = code.map(str::to_string);
    d.provider_message = Some(message.clone());
    let error = match lower.as_str() {
        "invalid_request_error"
        | "invalid_request"
        | "invalid_prompt"
        | "not_found_error"
        | "request_too_large"
        | "invalid_value" => ModelError::InvalidRequest(d),
        "authentication_error" | "invalid_api_key" | "unauthorized" => {
            ModelError::AuthenticationFailed(d)
        }
        "permission_error"
        | "permission_denied"
        | "insufficient_quota"
        | "insufficient_balance"
        | "billing_error" => ModelError::AuthorizationFailed(d),
        "rate_limit_error" | "rate_limit_exceeded" | "too_many_requests" => {
            ModelError::RateLimited {
                detail: d,
                retry_after_ms: None,
            }
        }
        "overloaded_error" | "overloaded" => ModelError::Overloaded(d),
        "context_length_exceeded" | "context_length" => ModelError::ContextExceeded(d),
        _ => ModelError::ProviderError {
            status: Some(500),
            detail: d,
        },
    };
    refine(error, code, &message)
}

/// 从错误 JSON 体提取 (code, message)。兼容多种常见形状：
/// `{"error":{...}}` / `{"error":"str"}` / 顶层 `message` / `{"code":..}`。
pub fn extract_code_message(body: &serde_json::Value) -> (Option<String>, String) {
    let mut code = None;
    let mut message = String::new();

    let err = body.get("error");
    match err {
        Some(serde_json::Value::Object(o)) => {
            code = o.get("code").and_then(|v| {
                v.as_str()
                    .map(str::to_string)
                    .or_else(|| v.as_u64().map(|u| u.to_string()))
            });
            if let Some(t) = o.get("type").and_then(|v| v.as_str()) {
                code = code.or_else(|| Some(t.to_string()));
            }
            // Gemini 的 error.status（如 RESOURCE_EXHAUSTED）
            if let Some(s) = o.get("status").and_then(|v| v.as_str()) {
                code = code.or_else(|| Some(s.to_string()));
            }
            if let Some(m) = o.get("message").and_then(|v| v.as_str()) {
                message = m.to_string();
            }
        }
        Some(serde_json::Value::String(s)) => {
            message = s.clone();
        }
        _ => {}
    }
    if message.is_empty() {
        if let Some(m) = body.get("message").and_then(|v| v.as_str()) {
            message = m.to_string();
        }
    }
    if code.is_none() {
        code = body.get("code").and_then(|v| {
            v.as_str()
                .map(str::to_string)
                .or_else(|| v.as_u64().map(|u| u.to_string()))
        });
    }
    if message.is_empty() {
        message = format!("provider returned error body: {body}");
    }
    (code, message)
}

/// 已知 provider_code / message 子串的语义修正（在 map_status 之后调用）。
pub fn refine(error: ModelError, provider_code: Option<&str>, message: &str) -> ModelError {
    let lower = message.to_lowercase();
    let code = provider_code.unwrap_or("");
    // 上下文超长的各种说法
    if lower.contains("context length")
        || lower.contains("context_length")
        || lower.contains("prompt is too long")
        || lower.contains("maximum context length")
        || code.contains("context_length")
    {
        let mut d = error.detail().cloned().unwrap_or_else(|| detail(message));
        if d.provider_code.is_none() {
            d.provider_code = provider_code.map(str::to_string);
        }
        if d.provider_message.is_none() {
            d.provider_message = Some(message.to_string());
        }
        return ModelError::ContextExceeded(d);
    }
    match error {
        // 配额耗尽是授权/余额问题，不是限速
        ModelError::RateLimited { detail: d, .. }
            if code == "insufficient_quota" || code == "insufficient_balance" =>
        {
            ModelError::AuthorizationFailed(d)
        }
        // Anthropic 529 overloaded_error
        ModelError::ProviderError { detail: d, .. } if code == "overloaded_error" => {
            ModelError::Overloaded(d)
        }
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_table() {
        assert!(matches!(
            map_status(401, None, "no key".into()),
            ModelError::AuthenticationFailed(_)
        ));
        assert!(matches!(
            map_status(429, None, "slow".into()),
            ModelError::RateLimited { .. }
        ));
        assert!(matches!(
            map_status(503, None, "down".into()),
            ModelError::ProviderError {
                status: Some(503),
                ..
            }
        ));
    }

    #[test]
    fn retry_after_is_carried_into_rate_limited() {
        let err = map_status_with_retry(429, None, "slow".into(), Some(1500));
        match err {
            ModelError::RateLimited { retry_after_ms, .. } => {
                assert_eq!(retry_after_ms, Some(1500))
            }
            other => panic!("expected RateLimited, got {other:?}"),
        }
    }

    #[test]
    fn extracts_from_openai_and_anthropic_shapes() {
        let (code, msg) = extract_code_message(&serde_json::json!({
            "error": {"message": "boom", "type": "invalid_request_error", "code": "ctx"}
        }));
        assert_eq!(code.as_deref(), Some("ctx"));
        assert_eq!(msg, "boom");

        let (code, msg) = extract_code_message(&serde_json::json!({
            "error": {"type": "overloaded_error", "message": "overloaded"}
        }));
        assert_eq!(code.as_deref(), Some("overloaded_error"));
        assert_eq!(msg, "overloaded");
    }

    #[test]
    fn extracts_top_level_code_and_gemini_status() {
        let (code, msg) = extract_code_message(&serde_json::json!({
            "code": 429, "message": "quota"
        }));
        assert_eq!(code.as_deref(), Some("429"));
        assert_eq!(msg, "quota");

        let (code, msg) = extract_code_message(&serde_json::json!({
            "error": {"code": 429, "status": "RESOURCE_EXHAUSTED", "message": "quota"}
        }));
        assert_eq!(code.as_deref(), Some("429"));
        assert_eq!(msg, "quota");

        let (code, msg) = extract_code_message(&serde_json::json!({
            "error": {"status": "RESOURCE_EXHAUSTED", "message": "quota"}
        }));
        assert_eq!(code.as_deref(), Some("RESOURCE_EXHAUSTED"));
        assert_eq!(msg, "quota");
    }

    #[test]
    fn refine_detects_context_overflow() {
        let base = map_status(
            400,
            Some("bad".into()),
            "maximum context length exceeded".into(),
        );
        let refined = refine(base, Some("bad"), "maximum context length exceeded");
        assert!(matches!(refined, ModelError::ContextExceeded(_)));
        // provider_code 不因 refine 丢失
        assert_eq!(
            refined.detail().and_then(|d| d.provider_code.as_deref()),
            Some("bad")
        );
    }

    #[test]
    fn refine_quota_to_authorization() {
        let base = map_status(429, Some("insufficient_quota".into()), "quota".into());
        assert!(matches!(
            refine(base, Some("insufficient_quota"), "quota"),
            ModelError::AuthorizationFailed(_)
        ));
    }

    #[test]
    fn stream_errors_map_by_provider_code_not_always_500() {
        assert!(matches!(
            map_stream_error(Some("invalid_request_error"), "bad".into()),
            ModelError::InvalidRequest(_)
        ));
        assert!(matches!(
            map_stream_error(Some("authentication_error"), "bad key".into()),
            ModelError::AuthenticationFailed(_)
        ));
        assert!(matches!(
            map_stream_error(Some("permission_error"), "denied".into()),
            ModelError::AuthorizationFailed(_)
        ));
        assert!(matches!(
            map_stream_error(Some("rate_limit_error"), "slow".into()),
            ModelError::RateLimited { .. }
        ));
        assert!(matches!(
            map_stream_error(Some("overloaded_error"), "busy".into()),
            ModelError::Overloaded(_)
        ));
        assert!(matches!(
            map_stream_error(Some("server_error"), "boom".into()),
            ModelError::ProviderError {
                status: Some(500),
                ..
            }
        ));
        assert!(matches!(
            map_stream_error(None, "unknown".into()),
            ModelError::ProviderError {
                status: Some(500),
                ..
            }
        ));
    }
}
