//! Anthropic Messages 协议 Adapter（总案 §4，M3）。
//!
//! 请求映射要点：
//! - system 独立于 messages；max_tokens 必填（缺省 4096）
//! - ToolResult → user 消息内的 `tool_result` 块
//! - Reasoning 统一档位 → `thinking.budget_tokens`（仅在显式非默认档位时发送）
//! - Reasoning.provider_payload 存放 thinking 的 `signature`；
//!   多轮回放时重组为 `{"type":"thinking","thinking":…,"signature":…}` 原样回传
//!   （总案 §19.1：签名不回传，Provider 会拒绝多轮工具调用）
//! - 块级 `cache_control` → 显式缓存断点（总案 §20）
//!
//! 流解析要点：SSE 带事件名（message_start / content_block_* / message_delta /
//! message_stop / ping / error），signature_delta 累积不产生事件。

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::json;
use umber_core::content::ContentBlock;
use umber_core::error::{ErrorDetail, ModelError};
use umber_core::event::ModelEvent;
use umber_core::ids::{BlockId, CallId};
use umber_core::message::Role;
use umber_core::request::{
    CacheMode, GenerateRequest, ReasoningEffort, ResponseFormat, ToolChoice,
};
use umber_core::response::{GenerateResponse, ProviderContext, StopReason};
use umber_core::usage::Usage;
use umber_credential::{CredentialRef, CredentialStore};
use umber_engine::{CancelToken, ProviderStream, StreamAssembler};
use umber_model::deployment::{Deployment, Endpoint, ProtocolKind};
use umber_provider::{AdapterDescriptor, DiscoveredModel, ProviderAdapter};

use crate::errors::{extract_code_message, map_status_with_retry, map_stream_error, refine};
use crate::join_url;
use crate::jsonh;
use crate::sse::SseAssembler;
use crate::transport::{retry_after_ms, Headers, HttpResponse, HttpTransport};
use crate::worker::ChannelStream;

pub struct AnthropicAdapter {
    transport: Arc<dyn HttpTransport>,
}

/// 统一推理档位 → budget_tokens 映射（总案 §21.1）。
pub fn effort_to_budget(effort: ReasoningEffort) -> u32 {
    umber_model::effort::anthropic_budget_tokens(effort)
}

impl AnthropicAdapter {
    pub fn new(transport: Arc<dyn HttpTransport>) -> Self {
        Self { transport }
    }

    pub fn messages_url(endpoint: &Endpoint) -> String {
        join_url(&endpoint.url, "v1/messages")
    }

    pub fn models_url(endpoint: &Endpoint) -> String {
        join_url(&endpoint.url, "v1/models")
    }

    fn headers(credentials: &dyn CredentialStore, credential_ref: &CredentialRef) -> Headers {
        let mut headers: Headers = vec![
            ("content-type".into(), "application/json".into()),
            ("anthropic-version".into(), "2023-06-01".into()),
        ];
        if let Ok(Some(secret)) = credentials.get(credential_ref) {
            if !secret.expose().is_empty() {
                // 两个鉴权头都发，因为「Anthropic 兼容」在实践中分两派：
                // - Anthropic 官方（以及 DeepSeek/智谱/小米 MiMo 等）用 `x-api-key`；
                // - 但大量网关的官方文档用的是 `Authorization: Bearer` /
                //   `ANTHROPIC_AUTH_TOKEN`：美团 LongCat、讯飞星火、华为云盘古、
                //   京东云言犀、无问芯穹、摩尔线程夸娥云、云知声、有道子曰……
                // 只发 x-api-key 时后者会直接鉴权失败。两个头带的是同一个密钥，
                // 官方端点会忽略多余的那个，所以这是安全的（总案 §16：不假定
                // "OpenAI/Anthropic Compatible" 就等于同一种鉴权）。
                headers.push(("x-api-key".into(), secret.expose().to_string()));
                headers.push((
                    "authorization".into(),
                    format!("Bearer {}", secret.expose()),
                ));
            }
        }
        headers
    }

    fn map_error(status: u16, body: &serde_json::Value, headers: &Headers) -> ModelError {
        let (code, message) = extract_code_message(body);
        let base = if status == 529 {
            ModelError::Overloaded(ErrorDetail {
                provider_code: code.clone(),
                provider_message: Some(message.clone()),
                ..ErrorDetail::new(message.clone())
            })
        } else {
            map_status_with_retry(
                status,
                code.clone(),
                message.clone(),
                retry_after_ms(headers),
            )
        };
        refine(base, code.as_deref(), &message)
    }
}

impl ProviderAdapter for AnthropicAdapter {
    fn describe(&self) -> AdapterDescriptor {
        AdapterDescriptor {
            provider_id: "anthropic".into(),
            display_name: "Anthropic Messages".into(),
            protocols: vec![ProtocolKind::AnthropicMessages],
        }
    }

    fn discover_models(
        &self,
        endpoint: &Endpoint,
        credentials: &dyn CredentialStore,
        credential_ref: &CredentialRef,
    ) -> Result<Vec<DiscoveredModel>, ModelError> {
        let url = Self::models_url(endpoint);
        match self
            .transport
            .get(&url, &Self::headers(credentials, credential_ref))?
        {
            HttpResponse::Json {
                status,
                body,
                headers,
            } if (200..300).contains(&status) => {
                let _ = headers;
                let mut models = Vec::new();
                if let Some(items) = jsonh::as_array(&body, "data") {
                    for item in items {
                        if let Some(id) = jsonh::as_str(item, "id") {
                            models.push(DiscoveredModel {
                                model_id: id.to_string(),
                                display_name: jsonh::as_str(item, "display_name")
                                    .map(str::to_string),
                            });
                        }
                    }
                }
                Ok(models)
            }
            HttpResponse::Json {
                status,
                body,
                headers,
            } => Err(Self::map_error(status, &body, &headers)),
            HttpResponse::Text {
                status,
                body,
                headers,
            } => Err(map_status_with_retry(
                status,
                None,
                body,
                retry_after_ms(&headers),
            )),
            HttpResponse::Sse { .. } => Err(ModelError::InvalidRequest(ErrorDetail::new(
                "discovery returned an event stream",
            ))),
        }
    }

    fn execute(
        &self,
        request: &GenerateRequest,
        endpoint: &Endpoint,
        deployment: &Deployment,
        credentials: &dyn CredentialStore,
        credential_ref: &CredentialRef,
    ) -> Result<Box<dyn ProviderStream>, ModelError> {
        let body = build_request_body(request, &deployment.model_id)?;
        let url = Self::messages_url(endpoint);
        match self.transport.post_stream(
            &url,
            &Self::headers(credentials, credential_ref),
            body.to_string(),
        )? {
            HttpResponse::Sse { lines } => {
                let cancel = CancelToken::new();
                let mut sse = SseAssembler::new();
                let mut parser = AnthropicStreamParser::new(request.reasoning.exclude);
                // 流 EOF 哨兵：冲刷最后一个未以空行结尾的 SSE 事件
                const EOF_SENTINEL: &str = "\u{0}umer-eof";
                let mut eof_sent = false;
                let mut lines = lines;
                let chained = std::iter::from_fn(move || match lines.next() {
                    Some(l) => Some(l),
                    None => {
                        if eof_sent {
                            None
                        } else {
                            eof_sent = true;
                            Some(Ok(EOF_SENTINEL.to_string()))
                        }
                    }
                });
                Ok(Box::new(ChannelStream::spawn(
                    cancel,
                    Box::new(chained),
                    move |line, out| {
                        if line == EOF_SENTINEL {
                            return match sse.finish() {
                                Some(event) => parser.line(event.name.as_deref(), &event.data, out),
                                None => false,
                            };
                        }
                        match sse.feed_line(line) {
                            Some(event) => parser.line(event.name.as_deref(), &event.data, out),
                            None => true,
                        }
                    },
                )))
            }
            HttpResponse::Json {
                status,
                body,
                headers,
            } => Err(Self::map_error(status, &body, &headers)),
            HttpResponse::Text {
                status,
                body,
                headers,
            } => Err(map_status_with_retry(
                status,
                None,
                body,
                retry_after_ms(&headers),
            )),
        }
    }
}

/// 请求体构造（纯函数，fixtures 直接断言）。
pub fn build_request_body(
    request: &GenerateRequest,
    model_id: &str,
) -> Result<serde_json::Value, ModelError> {
    request
        .validate()
        .map_err(|e| ModelError::InvalidRequest(ErrorDetail::new(e.to_string())))?;
    crate::reject_unsupported_media(request)?;

    let mut system_parts: Vec<String> = Vec::new();
    let mut messages: Vec<serde_json::Value> = Vec::new();
    // 只有 Manual 模式才发送显式缓存断点；Auto 交给 Provider 自动缓存（§20）
    let manual_cache = request.caching.mode == CacheMode::Manual;

    for message in &request.messages {
        match message.role {
            Role::System => {
                for b in &message.content {
                    if let ContentBlock::Text(t) = b {
                        // 块级缓存断点：System 部分是最佳缓存前缀（总案 §20）
                        system_parts
                            .push(serde_json::to_string(&text_block(t, manual_cache)).unwrap());
                    }
                }
            }
            Role::User | Role::Tool => {
                // Tool 结果在 Anthropic 里是 user 消息内的 tool_result 块
                let mut content: Vec<serde_json::Value> = Vec::new();
                for b in &message.content {
                    match b {
                        ContentBlock::Text(t) => content.push(text_block(t, manual_cache)),
                        ContentBlock::Image(i) => {
                            content.push(image_block(i, manual_cache));
                        }
                        ContentBlock::ToolResult(r) => {
                            let inner: Vec<serde_json::Value> = r
                                .content
                                .iter()
                                .filter_map(|b| {
                                    b.as_text().map(|t| json!({"type": "text", "text": t}))
                                })
                                .collect();
                            content.push(json!({
                                "type": "tool_result",
                                "tool_use_id": r.call_id.as_ref(),
                                "is_error": r.is_error,
                                "content": inner
                            }));
                        }
                        _ => {}
                    }
                }
                if !content.is_empty() {
                    messages.push(json!({"role": "user", "content": content}));
                }
            }
            Role::Assistant => {
                let mut content: Vec<serde_json::Value> = Vec::new();
                for b in &message.content {
                    match b {
                        ContentBlock::Text(t) => content.push(text_block(t, manual_cache)),
                        // thinking + signature 必须原样回传，否则多轮工具调用被拒（§19.1）
                        ContentBlock::Reasoning(r) => {
                            if !r.text.is_empty() {
                                let signature = r
                                    .provider_payload
                                    .as_ref()
                                    .and_then(|p| p.get("signature"))
                                    .and_then(|s| s.as_str())
                                    .unwrap_or("");
                                content.push(json!({
                                    "type": "thinking",
                                    "thinking": r.text,
                                    "signature": signature
                                }));
                            }
                        }
                        ContentBlock::ToolCall(c) => {
                            // Anthropic 要求 input 是对象；解析失败回退 `{}`（与 Gemini 一致）
                            let arguments: serde_json::Value =
                                serde_json::from_str(&c.arguments_json)
                                    .unwrap_or_else(|_| json!({}));
                            content.push(json!({
                                "type": "tool_use",
                                "id": c.call_id.as_ref(),
                                "name": c.name,
                                "input": arguments
                            }));
                        }
                        _ => {}
                    }
                }
                if !content.is_empty() {
                    messages.push(json!({"role": "assistant", "content": content}));
                }
            }
        }
    }

    let mut body = serde_json::Map::new();
    body.insert("model".into(), json!(model_id));
    // Anthropic 要求 max_tokens > thinking.budget_tokens：
    // 未显式指定时自动抬高；显式指定但不超过预算时返回 InvalidRequest。
    let thinking_budget = (request.reasoning.effort != ReasoningEffort::Medium)
        .then(|| effort_to_budget(request.reasoning.effort));
    let max_tokens = match (request.generation.max_output_tokens, thinking_budget) {
        (Some(m), Some(b)) if m <= b => {
            return Err(ModelError::InvalidRequest(ErrorDetail::new(format!(
                "max_output_tokens ({m}) must be greater than thinking budget ({b})"
            ))));
        }
        (Some(m), _) => m,
        (None, Some(b)) => 4096.max(b + 1024),
        (None, None) => 4096,
    };
    body.insert("max_tokens".into(), json!(max_tokens));
    if !system_parts.is_empty() {
        let blocks: Vec<serde_json::Value> = system_parts
            .iter()
            .map(|s| serde_json::from_str(s).unwrap_or(serde_json::Value::Null))
            .collect();
        body.insert("system".into(), json!(blocks));
    }
    body.insert("messages".into(), json!(messages));
    // Anthropic 没有 `tool_choice: none`：要真正禁止调工具，只能不发 tools
    // （只发 tools 而不发 tool_choice 时模型仍可自由调用）。
    if !request.tools.is_empty() && request.tool_choice != ToolChoice::None {
        body.insert(
            "tools".into(),
            json!(request
                .tools
                .iter()
                .map(|t| json!({
                    "name": t.name,
                    "description": t.description,
                    "input_schema": t.input_schema
                }))
                .collect::<Vec<_>>()),
        );
    }
    match &request.tool_choice {
        ToolChoice::Auto | ToolChoice::None => {}
        ToolChoice::Required => {
            body.insert("tool_choice".into(), json!({"type": "any"}));
        }
        ToolChoice::Specific { name } => {
            body.insert("tool_choice".into(), json!({"type": "tool", "name": name}));
        }
    }
    if let Some(budget) = thinking_budget {
        body.insert(
            "thinking".into(),
            json!({
                "type": "enabled",
                "budget_tokens": budget
            }),
        );
    }
    let g = &request.generation;
    // Anthropic 扩展思考与 temperature / top_p 不兼容：开启 thinking 时省略
    if thinking_budget.is_none() {
        if let Some(v) = g.temperature {
            body.insert("temperature".into(), json!(v));
        }
        if let Some(v) = g.top_p {
            body.insert("top_p".into(), json!(v));
        }
    }
    if !g.stop_sequences.is_empty() {
        body.insert("stop_sequences".into(), json!(g.stop_sequences));
    }
    match &request.response_format {
        ResponseFormat::Text => {}
        // Anthropic 无原生结构化输出；由 Adapter 合成内部工具承载 schema（§18.1）
        ResponseFormat::JsonObject | ResponseFormat::JsonSchema { .. } => {
            return Err(ModelError::Unsupported(ErrorDetail::new(
                "structured output requires the internal tool synthesis path (not yet enabled for anthropic)",
            )));
        }
    }
    body.insert("stream".into(), json!(true));

    Ok(serde_json::Value::Object(body))
}

fn text_block(t: &umber_core::content::TextBlock, manual_cache: bool) -> serde_json::Value {
    let mut block = json!({"type": "text", "text": t.text});
    if manual_cache {
        if let Some(umber_core::content::CacheControl::Ephemeral) = t.cache_control {
            block["cache_control"] = json!({"type": "ephemeral"});
        }
    }
    block
}

fn image_block(i: &umber_core::content::ImageBlock, manual_cache: bool) -> serde_json::Value {
    let mut block = match &i.source {
        umber_core::content::MediaSource::Url { url } => {
            json!({"type": "image", "source": {"type": "url", "url": url}})
        }
        umber_core::content::MediaSource::Base64 { media_type, data } => {
            json!({"type": "image", "source": {"type": "base64", "media_type": media_type, "data": data}})
        }
    };
    if manual_cache {
        if let Some(umber_core::content::CacheControl::Ephemeral) = i.cache_control {
            block["cache_control"] = json!({"type": "ephemeral"});
        }
    }
    block
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum BlockKind {
    Text,
    Reasoning,
    ToolCall,
}

/// 流解析状态机（Anthropic SSE 按事件名 + index 双归属）。
struct AnthropicStreamParser {
    assembler: StreamAssembler,
    blocks: BTreeMap<u64, (BlockKind, BlockId, Option<CallId>)>,
    signatures: BTreeMap<u64, String>,
    input_tokens: u64,
    output_tokens: u64,
    finish: Option<StopReason>,
    /// `ReasoningConfig.exclude = true`：不返回推理内容（§21.1）。
    exclude_reasoning: bool,
}

impl AnthropicStreamParser {
    fn new(exclude_reasoning: bool) -> Self {
        Self {
            assembler: StreamAssembler::new(),
            blocks: BTreeMap::new(),
            signatures: BTreeMap::new(),
            input_tokens: 0,
            output_tokens: 0,
            finish: None,
            exclude_reasoning,
        }
    }

    fn emit(&mut self, out: &mut Vec<ModelEvent>, event: ModelEvent) {
        self.assembler.absorb(&event);
        out.push(event);
    }

    fn block_id(index: u64) -> BlockId {
        BlockId::from(format!("b{index}"))
    }

    fn line(&mut self, name: Option<&str>, data: &str, out: &mut Vec<ModelEvent>) -> bool {
        let Ok(event_value) = serde_json::from_str::<serde_json::Value>(data) else {
            return true;
        };
        match name.unwrap_or("") {
            "message_start" => {
                self.input_tokens =
                    jsonh::at_u64(&event_value, &["message", "usage", "input_tokens"]).unwrap_or(0);
            }
            "content_block_start" => {
                let index = jsonh::as_u64(&event_value, "index").unwrap_or(0);
                let kind = jsonh::at_str(&event_value, &["content_block", "type"]).unwrap_or("");
                let block_id = Self::block_id(index);
                match kind {
                    "text" => {
                        self.blocks
                            .insert(index, (BlockKind::Text, block_id.clone(), None));
                        self.emit(out, ModelEvent::TextStarted { block_id });
                    }
                    "thinking" => {
                        self.blocks
                            .insert(index, (BlockKind::Reasoning, block_id.clone(), None));
                        if !self.exclude_reasoning {
                            self.emit(out, ModelEvent::ReasoningStarted { block_id });
                        }
                    }
                    "tool_use" => {
                        let call_id = jsonh::at_str(&event_value, &["content_block", "id"])
                            .map(CallId::from)
                            .unwrap_or_else(|| CallId::from(format!("call-{index}")));
                        let tool_name = jsonh::at_str(&event_value, &["content_block", "name"])
                            .unwrap_or_default();
                        self.blocks.insert(
                            index,
                            (BlockKind::ToolCall, block_id.clone(), Some(call_id.clone())),
                        );
                        self.emit(
                            out,
                            ModelEvent::ToolCallStarted {
                                call_id,
                                name: tool_name.to_string(),
                            },
                        );
                    }
                    _ => {}
                }
            }
            "content_block_delta" => {
                let index = jsonh::as_u64(&event_value, "index").unwrap_or(0);
                let delta_type = jsonh::at_str(&event_value, &["delta", "type"]).unwrap_or("");
                match delta_type {
                    "text_delta" => {
                        if let Some(text) = jsonh::at_str(&event_value, &["delta", "text"]) {
                            self.emit(
                                out,
                                ModelEvent::TextDelta {
                                    block_id: Self::block_id(index),
                                    delta: text.to_string(),
                                },
                            );
                        }
                    }
                    "thinking_delta" => {
                        if !self.exclude_reasoning {
                            if let Some(t) = jsonh::at_str(&event_value, &["delta", "thinking"]) {
                                self.emit(
                                    out,
                                    ModelEvent::ReasoningDelta {
                                        block_id: Self::block_id(index),
                                        delta: t.to_string(),
                                    },
                                );
                            }
                        }
                    }
                    "signature_delta" => {
                        if !self.exclude_reasoning {
                            if let Some(sig) = jsonh::at_str(&event_value, &["delta", "signature"])
                            {
                                self.signatures
                                    .entry(index)
                                    .and_modify(|s| s.push_str(sig))
                                    .or_insert_with(|| sig.to_string());
                            }
                        }
                    }
                    "input_json_delta" => {
                        if let Some(args) = jsonh::at_str(&event_value, &["delta", "partial_json"])
                        {
                            if let Some((_, _, Some(call_id))) = self.blocks.get(&index) {
                                self.emit(
                                    out,
                                    ModelEvent::ToolCallDelta {
                                        call_id: call_id.clone(),
                                        arguments_json_delta: args.to_string(),
                                    },
                                );
                            }
                        }
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                let index = jsonh::as_u64(&event_value, "index").unwrap_or(0);
                let block_id = Self::block_id(index);
                match self.blocks.get(&index).map(|(k, _, c)| (*k, c.clone())) {
                    Some((BlockKind::Text, _)) => {
                        self.emit(out, ModelEvent::TextEnded { block_id });
                    }
                    Some((BlockKind::Reasoning, _)) => {
                        if !self.exclude_reasoning {
                            // thinking + signature 组装为 opaque 载荷（§19.1）
                            if let Some(sig) = self.signatures.get(&index) {
                                self.assembler
                                    .attach_reasoning_payload(&block_id, json!({"signature": sig}));
                            }
                            self.emit(out, ModelEvent::ReasoningEnded { block_id });
                        }
                    }
                    Some((BlockKind::ToolCall, Some(call_id))) => {
                        self.emit(out, ModelEvent::ToolCallFinished { call_id });
                    }
                    _ => {}
                }
            }
            "message_delta" => {
                if let Some(sr) = jsonh::at_str(&event_value, &["delta", "stop_reason"]) {
                    self.finish = Some(match sr {
                        "max_tokens" => StopReason::MaxTokens,
                        "tool_use" => StopReason::ToolUse,
                        "refusal" => StopReason::Refusal,
                        _ => StopReason::EndTurn,
                    });
                }
                if let Some(o) = jsonh::at_u64(&event_value, &["usage", "output_tokens"]) {
                    self.output_tokens = o;
                    self.emit(
                        out,
                        ModelEvent::UsageUpdated {
                            usage: Usage::new(self.input_tokens, self.output_tokens, 0, 0),
                        },
                    );
                }
            }
            "message_stop" => {
                let response = GenerateResponse {
                    invocation_id: umber_core::ids::InvocationId::from("engine-owned"),
                    content: self.assembler.to_partial(None).content,
                    stop_reason: self.finish.unwrap_or(StopReason::EndTurn),
                    usage: Usage::new(self.input_tokens, self.output_tokens, 0, 0),
                    provider_context: ProviderContext::default(),
                };
                out.push(ModelEvent::Completed {
                    response: Box::new(response),
                });
                return false;
            }
            "error" => {
                let (code, message) = extract_code_message(&event_value);
                out.push(ModelEvent::Failed {
                    error: map_stream_error(code.as_deref(), message),
                });
                return false;
            }
            _ => {} // ping 等
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use umber_credential::{InMemoryCredentialStore, SecretString};

    fn header_value(headers: &Headers, name: &str) -> Option<String> {
        headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.clone())
    }

    /// 回归：只要有一家「Anthropic 兼容」网关用 Bearer（美团 LongCat、讯飞、
    /// 华为、京东、无问芯穹、摩尔线程、云知声的官方文档都是 Bearer/AUTH_TOKEN），
    /// 只发 x-api-key 就会鉴权失败——所以两个头都要发。
    #[test]
    fn sends_both_the_api_key_and_bearer_headers() {
        let store = InMemoryCredentialStore::new();
        let reference = CredentialRef::from("test/api_key");
        store
            .set(&reference, SecretString::new("sk-test"))
            .expect("in-memory store accepts writes");

        let headers = AnthropicAdapter::headers(&store, &reference);
        assert_eq!(
            header_value(&headers, "x-api-key").as_deref(),
            Some("sk-test")
        );
        assert_eq!(
            header_value(&headers, "authorization").as_deref(),
            Some("Bearer sk-test")
        );
        assert_eq!(
            header_value(&headers, "anthropic-version").as_deref(),
            Some("2023-06-01")
        );
    }

    /// 没有存密钥时不得发空头（那会让 provider 报"无效密钥"而不是"缺少密钥"）。
    #[test]
    fn omits_auth_headers_without_a_stored_credential() {
        let store = InMemoryCredentialStore::new();
        let reference = CredentialRef::from("test/api_key");

        let headers = AnthropicAdapter::headers(&store, &reference);
        assert!(header_value(&headers, "x-api-key").is_none());
        assert!(header_value(&headers, "authorization").is_none());
    }
}
