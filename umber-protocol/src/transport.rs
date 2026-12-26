//! HTTP 传输抽象（总案 §39.4：协议转换归 Adapter，I/O 细节归传输层）。
//!
//! 真实网络实现（TLS、代理、读超时）在具备联网与凭据的环境接入；
//! 本 trait 同时是 conformance 的接缝——`ScriptedTransport` 实现它，
//! 所有协议 Adapter 的 fixtures 都经由同一契约。

use std::time::{SystemTime, UNIX_EPOCH};

use umber_core::error::ModelError;

pub type Headers = Vec<(String, String)>;

/// 一次 HTTP 调用的结果。
pub enum HttpResponse {
    /// 2xx 且为事件流（SSE）。按行迭代；行尾不含换行符。
    Sse {
        lines: Box<dyn Iterator<Item = Result<String, ModelError>> + Send>,
    },
    /// 非 2xx 或普通 JSON 响应。
    Json {
        status: u16,
        body: serde_json::Value,
        headers: Headers,
    },
    /// 非 2xx 且非 JSON（罕见），保留原文供诊断（已脱敏责任在传输层）。
    Text {
        status: u16,
        body: String,
        headers: Headers,
    },
}

impl HttpResponse {
    /// 响应头（仅 Json/Text 携带；SSE 为 2xx 流，不需要）。
    pub fn headers(&self) -> &[(String, String)] {
        match self {
            HttpResponse::Json { headers, .. } | HttpResponse::Text { headers, .. } => {
                headers.as_slice()
            }
            HttpResponse::Sse { .. } => &[],
        }
    }

    /// 解析 `Retry-After`（delta-seconds 或 HTTP-date）为毫秒（总案 §29）。
    pub fn retry_after_ms(&self) -> Option<u64> {
        retry_after_ms(self.headers())
    }
}

/// SSE 行迭代器不可格式化，Debug 只呈现形状与状态码（诊断够用）。
impl std::fmt::Debug for HttpResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HttpResponse::Sse { .. } => f.write_str("HttpResponse::Sse { .. }"),
            HttpResponse::Json {
                status,
                body,
                headers,
            } => f
                .debug_struct("HttpResponse::Json")
                .field("status", status)
                .field("body", body)
                .field("headers", headers)
                .finish(),
            HttpResponse::Text {
                status,
                body,
                headers,
            } => f
                .debug_struct("HttpResponse::Text")
                .field("status", status)
                .field("body_len", &body.len())
                .field("headers", headers)
                .finish(),
        }
    }
}

/// 阻塞式 HTTP 传输。
pub trait HttpTransport: Send + Sync {
    /// POST 并期待事件流。
    fn post_stream(
        &self,
        url: &str,
        headers: &Headers,
        body: String,
    ) -> Result<HttpResponse, ModelError>;

    /// GET 资源（模型发现等）。
    fn get(&self, url: &str, headers: &Headers) -> Result<HttpResponse, ModelError>;
}

/// 从响应头解析 `Retry-After`（总案 §29）。
pub fn retry_after_ms(headers: &[(String, String)]) -> Option<u64> {
    let value = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("retry-after"))
        .map(|(_, v)| v.trim())?;
    parse_retry_after(value, now_unix())
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// `Retry-After` 值解析：纯数字为秒；HTTP-date 按当前时间换算。
pub fn parse_retry_after(value: &str, now_unix: u64) -> Option<u64> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    if let Ok(secs) = value.parse::<u64>() {
        return Some(secs.saturating_mul(1000));
    }
    let ts = parse_http_date(value)?;
    Some(ts.saturating_sub(now_unix).saturating_mul(1000))
}

/// IMF-fixdate（`Sun, 06 Nov 1994 08:49:37 GMT`）→ Unix 秒。
fn parse_http_date(value: &str) -> Option<u64> {
    let rest = value
        .split_once(',')
        .map(|(_, r)| r.trim())
        .unwrap_or_else(|| value.trim());
    let mut parts = rest.split_whitespace();
    let day: u32 = parts.next()?.parse().ok()?;
    let month = match parts.next()? {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year: i64 = parts.next()?.parse().ok()?;
    let mut hms = parts.next()?.split(':');
    let hour: i64 = hms.next()?.parse().ok()?;
    let minute: i64 = hms.next()?.parse().ok()?;
    let second: i64 = hms.next()?.parse().ok()?;
    if !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let secs = days * 86400 + hour * 3600 + minute * 60 + second;
    u64::try_from(secs).ok()
}

/// 公历日期 → 1970-01-01 起的天数（Howard Hinnant 算法）。
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = month as i64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_accepts_delta_seconds() {
        assert_eq!(parse_retry_after("2", 1000), Some(2000));
        assert_eq!(parse_retry_after(" 0 ", 1000), Some(0));
        assert_eq!(parse_retry_after("", 1000), None);
        assert_eq!(parse_retry_after("soon", 1000), None);
    }

    #[test]
    fn retry_after_accepts_http_date() {
        // Sun, 06 Nov 1994 08:49:37 GMT = 784111777
        assert_eq!(
            parse_retry_after("Sun, 06 Nov 1994 08:49:37 GMT", 0),
            Some(784_111_777_000)
        );
        assert_eq!(
            parse_retry_after("Sun, 06 Nov 1994 08:49:37 GMT", 784111777),
            Some(0)
        );
        // 过去的日期按 0 处理，不返回负数
        assert_eq!(
            parse_retry_after("Sun, 06 Nov 1994 08:49:37 GMT", 784111777 + 10),
            Some(0)
        );
    }

    #[test]
    fn retry_after_header_is_case_insensitive() {
        let headers: Headers = vec![("Retry-After".into(), "3".into())];
        assert_eq!(retry_after_ms(&headers), Some(3000));
        let headers: Headers = vec![("retry-after".into(), "4".into())];
        assert_eq!(retry_after_ms(&headers), Some(4000));
        assert_eq!(retry_after_ms(&[]), None);
    }
}
