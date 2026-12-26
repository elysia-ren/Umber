//! settings-demo：设置窗口的完整宿主接线（真实后端）。
//!
//! 数据来源：
//! - **模型知识**：由 `model-data build` 产出的 Canonical Catalog
//!   （实测：4052 个模型，含能力/上下文/价格/档位/证据）。
//!   用环境变量 `UMER_DEMO_CATALOG` 指定路径；未提供时退回"全未知"，
//!   界面会如实显示"该模型无目录数据"而不是编造。
//! - **协议与网络**：`umber-protocol` 的真实适配器。
//! - URL 预览直接调用适配器的 URL 构造函数——**预览与实际请求不可能漂移**。
//!
//! 只做 Passive 动作（GET /models），不消耗 Token（总案 §17.1）。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use umber_core::error::{ErrorDetail, ModelError};
use umber_credential::{CredentialRef, CredentialStore, InMemoryCredentialStore, SecretString};
use umber_credential_os::{CredentialTier, EncryptedFileStore, FallbackChain, OsKeystore};
use umber_data::{LocalDb, StoredDeployment, UserOverride};
use umber_model::capability::{CapabilityKind, CapabilityStatus};
use umber_model::deployment::{Endpoint, ProtocolKind};
use umber_model::model::Modality;
use umber_model::Catalog;
use umber_protocol::{
    AnthropicAdapter, GeminiAdapter, HttpConfig, HttpTransport, OpenAiChatAdapter,
    OpenAiResponsesAdapter, RealHttpTransport,
};
use umber_provider::{DiscoveredModel, ProviderAdapter};
use umber_ui::{
    BackendError, ConnectionReport, SaveReport, SavedSettings, SettingsBackend, SettingsDraft,
    UiModelEntry, UiModelInfo,
};
use umber_ui_egui::{open_settings_window, Density, SettingsWindowParams, ThemeMode};

/// 凭据引用按厂商隔离：A 厂商的密钥绝不会被发给 B 厂商。
fn credential_ref_for(provider: &str) -> CredentialRef {
    let provider = provider.trim();
    let provider = if provider.is_empty() {
        "custom"
    } else {
        provider
    };
    CredentialRef::from(format!("settings/{provider}/api_key"))
}

/// `--selftest` 专用：与正式配置**完全隔离**的钥匙串服务名。
/// 自检不得读到 / 覆盖 / 删除用户已保存的密钥。
const SELFTEST_SERVICE: &str = "UmberTest";

/// 取 URL 的 `scheme://host[:port]`。模型发现的回退候选要用它——
/// 不引入 url crate，只按第一个 `/` 切。
fn origin_of(url: &str) -> Option<String> {
    let sep = url.find("://")?;
    let rest = &url[sep + 3..];
    let host_end = rest.find('/').unwrap_or(rest.len());
    let host = &rest[..host_end];
    if host.is_empty() {
        return None;
    }
    Some(format!("{}://{}", &url[..sep], host))
}

/// 这个错误是否表示"主机可达、只是这家服务没有模型列表端点"。
///
/// **"没有模型列表" ≠ "连不上"**：模型列表是厂商级的可选能力（§36 Discovery
/// 回退：无 `/models` 不阻断）。请求已到达服务端并按路径被拒（404 / 不支持），
/// 说明网络与鉴权都过了；真正该判失败的只有认证 / 限流 / 超时 / 网络错误。
fn means_no_model_list(err: &ModelError) -> bool {
    match err {
        ModelError::Unsupported(_) => true,
        ModelError::ProviderError {
            status: Some(404 | 405 | 501),
            ..
        } => true,
        // 只有 HTTP 404 才是"没有这个端点"；400/409/422 同样是 InvalidRequest，
        // 但它们是真实错误，不能当成"连接成功"。
        ModelError::InvalidRequest(d) => {
            d.raw_context
                .as_ref()
                .and_then(|c| c.get("http_status"))
                .and_then(|v| v.as_u64())
                == Some(404)
        }
        _ => false,
    }
}

/// 模型发现失败的原因。分开是为了让连接测试能区分
/// "配置不全" / "所有候选都拿不到模型列表"，而后者里还要再分
/// "服务没有这个端点（不算失败）" 与 "认证/网络失败（算失败）"。
enum DiscoverError {
    Config(BackendError),
    NoModelList(ModelError),
}

/// 目录里的一条部署：provider 侧暴露的模型 + 该 provider 自己的生命周期信息。
#[derive(Debug, Clone)]
struct CatalogDeploymentInfo {
    model_id: String,
    /// 该 provider 已下线这个模型（官方 `status: deprecated` 或已到期的下线日期）。
    deprecated: bool,
    /// 该 provider 自己声明的发布日期；中转通常不声明。
    release_date: Option<String>,
}

/// 真实的设置后端。
struct RealBackend {
    transport: Arc<dyn HttpTransport>,
    /// 模型知识：canonical_id（规范化小写）→ 展示用知识。
    catalog: HashMap<String, UiModelInfo>,
    /// provider → 该 provider 暴露的部署（规格 X.18 的 Deployment 表）。
    /// 推荐模型据此得出——**查表，不是硬编码模型名**。
    provider_models: HashMap<String, Vec<CatalogDeploymentInfo>>,
    /// 非文本模型（输入/输出模态已知且不含 text）的规范化 id。
    /// 设置界面只推荐对话模型：视频、语音、纯图像模型不进推荐列表。
    non_text_models: HashSet<String>,
    /// canonical_id（规范化）→ 发布日期（ISO-8601）。
    ///
    /// 只在厂商自己没声明日期时兜底（如只有 LiteLLM 数据的厂商），
    /// 以及给没有部署日期的候选排序。
    release_dates: HashMap<String, String>,
    /// 运行时本地库（配置落盘）与凭据回退链（密钥进系统钥匙串）。
    store: std::sync::Mutex<Option<StoreBundle>>,
}

/// 本地持久化：Local DB + 凭据回退链。
///
/// 打开失败（权限、磁盘）不致命：内存态仍可用，只是保存会返回错误。
struct StoreBundle {
    db: LocalDb,
    credentials: FallbackChain,
}

/// 数据目录：Windows 用 `%APPDATA%`，其他平台用 `$XDG_DATA_HOME` / `~/.local/share`。
fn data_dir() -> std::path::PathBuf {
    if let Ok(appdata) = std::env::var("APPDATA") {
        return std::path::PathBuf::from(appdata).join("Umber");
    }
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
        return std::path::PathBuf::from(xdg).join("umber");
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    std::path::PathBuf::from(home).join(".local/share/umber")
}

impl StoreBundle {
    fn open() -> Option<Self> {
        Self::open_in(&data_dir(), None)
    }

    /// `service = None` → 正式钥匙串服务名；`Some` 用于 `--selftest` 隔离。
    fn open_in(dir: &std::path::Path, service: Option<&str>) -> Option<Self> {
        let db = LocalDb::open(dir).ok()?;
        let credentials_dir = dir.join("credentials");
        let mut tiers: Vec<(CredentialTier, Arc<dyn CredentialStore>)> = Vec::new();
        // 回退顺序（§32.1）：宿主实现 → 系统钥匙串 → 加密文件
        let keystore = match service {
            Some(name) => OsKeystore::with_service(name),
            None => OsKeystore::new(),
        };
        if keystore.is_available() {
            tiers.push((CredentialTier::OsKeystore, Arc::new(keystore)));
        }
        if let Ok(encrypted) = EncryptedFileStore::open(&credentials_dir) {
            tiers.push((CredentialTier::EncryptedFile, Arc::new(encrypted)));
        }
        if tiers.is_empty() {
            return None;
        }
        Some(Self {
            db,
            credentials: FallbackChain::new(tiers),
        })
    }
}

impl RealBackend {
    fn new() -> Self {
        Self::build(StoreBundle::open())
    }

    /// `--selftest` 用：换成隔离存储，其余（目录 / 传输）与正式启动一致。
    fn with_store(store: StoreBundle) -> Self {
        Self::build(Some(store))
    }

    fn build(store: Option<StoreBundle>) -> Self {
        let bundle = load_catalog_bundle_from_env();
        if bundle.catalog.is_empty() {
            eprintln!(
                "[demo] 未加载到模型目录：设置 UMER_DEMO_CATALOG 指向 `model-data build` 的产物，\n\
                 [demo] 例如：set UMER_DEMO_CATALOG=umber-data\\out\\catalog.json"
            );
        } else {
            eprintln!("[demo] 模型目录已加载：{} 条", bundle.catalog.len());
        }
        Self {
            transport: Arc::new(RealHttpTransport::new(HttpConfig::default())),
            catalog: bundle.catalog,
            provider_models: bundle.provider_models,
            non_text_models: bundle.non_text_models,
            release_dates: bundle.release_dates,
            store: std::sync::Mutex::new(store),
        }
    }

    fn endpoint_of(draft: &SettingsDraft) -> Result<Endpoint, BackendError> {
        let url = draft.values.get("endpoint").cloned().unwrap_or_default();
        if url.trim().is_empty() {
            return Err(BackendError::new(
                "validation.endpoint.required",
                "endpoint empty",
            ));
        }
        Ok(Endpoint {
            id: "settings".into(),
            provider_id: draft
                .values
                .get("provider")
                .cloned()
                .unwrap_or_else(|| "custom".into()),
            url,
        })
    }

    fn protocol_of(draft: &SettingsDraft) -> ProtocolKind {
        match draft.values.get("protocol").map(String::as_str) {
            Some("openai_responses") => ProtocolKind::OpenAiResponses,
            Some("anthropic_messages") => ProtocolKind::AnthropicMessages,
            Some("gemini") => ProtocolKind::Gemini,
            _ => ProtocolKind::OpenAiChat,
        }
    }

    /// 本次会话的凭据：优先用用户刚输入的 `api_key`，否则回落到该厂商已保存的（§32）。
    ///
    /// 只读回内存供本次调用使用，密钥不进入任何配置文件。
    fn credentials_for(&self, api_key: Option<&str>, provider: &str) -> InMemoryCredentialStore {
        let store = InMemoryCredentialStore::new();
        let reference = credential_ref_for(provider);
        let provided = api_key
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .map(str::to_string);
        let key = provided.or_else(|| {
            let guard = self.store.lock().ok()?;
            let bundle = guard.as_ref()?;
            bundle
                .credentials
                .get(&reference)
                .ok()
                .flatten()
                .map(|secret| secret.expose().to_string())
        });
        if let Some(key) = key {
            let _ = store.set(&reference, SecretString::new(key));
        }
        store
    }

    /// 对错误原文做脱敏：把本次会话/已保存的密钥替换成 `[REDACTED]`（§28）。
    fn redact_detail(&self, text: &str, api_key: Option<&str>, provider: &str) -> String {
        let mut secrets: Vec<String> = Vec::new();
        if let Some(key) = api_key.map(str::trim).filter(|k| !k.is_empty()) {
            secrets.push(key.to_string());
        }
        if let Ok(guard) = self.store.lock() {
            if let Some(bundle) = guard.as_ref() {
                if let Ok(Some(secret)) = bundle.credentials.get(&credential_ref_for(provider)) {
                    secrets.push(secret.expose().to_string());
                }
            }
        }
        umber_credential::redact::redact_text(text, &secrets)
    }

    /// 协议 → 适配器：全项目只留这一处映射。
    fn adapter_for(
        kind: ProtocolKind,
        transport: Arc<dyn HttpTransport>,
    ) -> Arc<dyn ProviderAdapter> {
        match kind {
            ProtocolKind::OpenAiResponses => Arc::new(OpenAiResponsesAdapter::new(transport)),
            ProtocolKind::AnthropicMessages => Arc::new(AnthropicAdapter::new(transport)),
            ProtocolKind::Gemini => Arc::new(GeminiAdapter::new(transport)),
            ProtocolKind::OpenAiChat | ProtocolKind::ProviderNative => {
                Arc::new(OpenAiChatAdapter::new(transport))
            }
        }
    }
}

impl RealBackend {
    /// 模型发现候选：(协议, 端点)，按尝试顺序。
    ///
    /// **模型列表是厂商级能力，不是协议级能力**：多数厂商的 Anthropic / Gemini
    /// 兼容层只实现对话端点。例如 DeepSeek 官方端点支持表里 Anthropic 兼容只有
    /// `/messages`，没有 `/models`；而模型列表在同一主机的 OpenAI 兼容端点
    /// `/v1/models` 上。只用「当前协议 + /models」判断连通性，会把完全可用的
    /// 配置报成"连接失败"。
    ///
    /// 顺序：当前协议自己的端点 → 厂商预置里的 OpenAI 兼容端点 →
    /// 同源 `{origin}/v1` → 同源 `{origin}`。
    fn discovery_candidates(
        draft: &SettingsDraft,
        endpoint: &Endpoint,
    ) -> Vec<(ProtocolKind, Endpoint)> {
        let mut out: Vec<(ProtocolKind, Endpoint)> = Vec::new();
        let mut push = |kind: ProtocolKind, url: &str| {
            let url = url.trim();
            if url.is_empty() || out.iter().any(|(_, e)| e.url == url) {
                return;
            }
            out.push((
                kind,
                Endpoint {
                    id: endpoint.id.clone(),
                    provider_id: endpoint.provider_id.clone(),
                    url: url.to_string(),
                },
            ));
        };

        push(Self::protocol_of(draft), &endpoint.url);

        let provider_id = draft.values.get("provider").cloned().unwrap_or_default();
        if let Some(preset) = umber_ui::preset_by_id(&provider_id) {
            for offering in preset.offerings {
                if offering.protocol == ProtocolKind::OpenAiChat {
                    push(ProtocolKind::OpenAiChat, offering.default_endpoint);
                }
            }
        }

        if let Some(origin) = origin_of(&endpoint.url) {
            push(ProtocolKind::OpenAiChat, &format!("{origin}/v1"));
            push(ProtocolKind::OpenAiChat, &origin);
        }

        out
    }

    /// 按 (协议, 端点) 取模型列表。
    fn discover_with(
        &self,
        kind: ProtocolKind,
        endpoint: &Endpoint,
        credentials: &InMemoryCredentialStore,
        provider: &str,
    ) -> Result<Vec<DiscoveredModel>, ModelError> {
        Self::adapter_for(kind, self.transport.clone()).discover_models(
            endpoint,
            credentials,
            &credential_ref_for(provider),
        )
    }

    /// 按候选顺序发现模型，第一个成功即返回；全失败时返回**最有诊断价值**的
    /// 错误（认证/网络/超时优先于"没有 /models"），避免首个 404 掩盖真实 401。
    fn discover_any(
        &self,
        draft: &SettingsDraft,
        credentials: &InMemoryCredentialStore,
    ) -> Result<Vec<DiscoveredModel>, DiscoverError> {
        let endpoint = Self::endpoint_of(draft).map_err(DiscoverError::Config)?;
        let provider = draft.values.get("provider").cloned().unwrap_or_default();
        let mut best: Option<ModelError> = None;
        for (kind, candidate) in Self::discovery_candidates(draft, &endpoint) {
            match self.discover_with(kind, &candidate, credentials, &provider) {
                Ok(models) => return Ok(models),
                Err(err) => {
                    let replace = match &best {
                        None => true,
                        Some(current) => error_priority(&err) > error_priority(current),
                    };
                    if replace {
                        best = Some(err);
                    }
                }
            }
        }
        Err(DiscoverError::NoModelList(best.unwrap_or_else(|| {
            ModelError::Unknown(ErrorDetail::new("no discovery endpoint candidate"))
        })))
    }
}

/// 发现候选错误的优先级：认证/网络/超时最能解释"为什么连不上"。
fn error_priority(err: &ModelError) -> u8 {
    match err {
        ModelError::AuthenticationFailed(_) | ModelError::AuthorizationFailed(_) => 4,
        ModelError::NetworkError(_) | ModelError::Timeout { .. } => 3,
        ModelError::RateLimited { .. }
        | ModelError::Overloaded(_)
        | ModelError::ProviderError { .. } => 2,
        ModelError::InvalidRequest(_) | ModelError::Unsupported(_) => 1,
        _ => 0,
    }
}

impl SettingsBackend for RealBackend {
    fn test_connection(
        &self,
        draft: &SettingsDraft,
        api_key: Option<&str>,
    ) -> Result<ConnectionReport, BackendError> {
        // 关键：用户刚输入的密钥必须送到这里，否则请求没带 key，
        // 只会拿到 provider 的 "Authentication Fails"
        let provider = draft.values.get("provider").cloned().unwrap_or_default();
        let credentials = self.credentials_for(api_key, &provider);
        let started = std::time::Instant::now();
        // 连接测试 = GET /models（Passive；§17.1）。
        // 但**拿不到模型列表不等于连不上**：见 discovery_candidates 与
        // means_no_model_list 的说明。
        match self.discover_any(draft, &credentials) {
            Ok(_) => {}
            Err(DiscoverError::Config(err)) => return Err(err),
            Err(DiscoverError::NoModelList(err)) => {
                if !means_no_model_list(&err) {
                    let detail = self.redact_detail(&err.to_string(), api_key, &provider);
                    return Err(BackendError::new("connection.failed", detail));
                }
            }
        }
        Ok(ConnectionReport {
            latency_ms: started.elapsed().as_millis() as u64,
        })
    }

    fn discover(
        &self,
        draft: &SettingsDraft,
        api_key: Option<&str>,
    ) -> Result<Vec<UiModelEntry>, BackendError> {
        let provider = draft.values.get("provider").cloned().unwrap_or_default();
        let credentials = self.credentials_for(api_key, &provider);
        let models = match self.discover_any(draft, &credentials) {
            Ok(models) => models,
            Err(DiscoverError::Config(err)) => return Err(err),
            Err(DiscoverError::NoModelList(err)) => {
                let detail = self.redact_detail(&err.to_string(), api_key, &provider);
                return Err(BackendError::new("discovery.no_model_list", detail));
            }
        };
        Ok(models
            .into_iter()
            .map(|m| UiModelEntry {
                model_id: m.model_id,
                display_name: m.display_name,
            })
            .collect())
    }

    fn model_info(&self, model_id: &str) -> Option<UiModelInfo> {
        lookup(&self.catalog, model_id).cloned()
    }

    /// 按厂商**查随包目录**取推荐模型（不是硬编码模型名）。
    ///
    /// 目录里没有该厂商（如百度千帆尚未收录）时返回空，
    /// 界面会提示"刷新模型列表"或让用户手填，而不是显示过时型号。
    fn recommend_models(&self, catalog_provider_ids: &[String], limit: usize) -> Vec<UiModelEntry> {
        if catalog_provider_ids.is_empty() || limit == 0 {
            return Vec::new();
        }
        let normalize = umber_model::normalize_model_id;

        // 0) 只推荐「这家厂商当前在卖的那一批」：
        //    · 该 provider 已下线的部署不推荐（官方 `status: deprecated` /
        //      已到期的下线日期）——中转挂着旧型号不代表官方还在卖；
        //    · 非文本模型（视频/语音/纯图像）不推荐；
        //    · 发布日期用**该 provider 自己的**记录；只有这家厂商完全没有日期
        //      （如仅 LiteLLM 数据）时才退回身份级日期；
        //    · 按该厂商最新发布日期往前 6 个月截断；
        //    · 没有日期的型号，在这家有 >=3 条带日期部署时不推荐（数据够用就别猜）。
        //    不按 family 折叠：厂商仍在售的旧版本（如智谱 GLM-5.3 / GLM-5.3-Flash
        //    与 GLM-5.4 同时在卖）必须留在列表里，下线与否以厂商自己的弃用标记为准。
        //    目录本身仍然保留全部历史（手填旧 ID 时能查到上下文/价格）。
        let mut candidates: HashMap<String, Option<String>> = HashMap::new();
        let mut dated_deployments = 0usize;
        for provider in catalog_provider_ids {
            let Some(deployments) = self.provider_models.get(&provider.to_lowercase()) else {
                continue;
            };
            let provider_dated = deployments
                .iter()
                .filter(|d| d.release_date.is_some())
                .count();
            dated_deployments += provider_dated;
            for deployment in deployments {
                if deployment.deprecated {
                    continue;
                }
                let key = normalize(&deployment.model_id);
                if self.non_text_models.contains(&key) {
                    continue;
                }
                let mut date = deployment.release_date.clone();
                if date.is_none() && provider_dated == 0 {
                    date = self.release_dates.get(&key).cloned();
                }
                let slot = candidates
                    .entry(deployment.model_id.clone())
                    .or_insert(None);
                if date.is_some() && (slot.is_none() || date > *slot) {
                    *slot = date;
                }
            }
        }
        let mut ids: Vec<String> = candidates.keys().cloned().collect();
        ids.sort();
        let date_of = |id: &str| candidates.get(id).cloned().flatten();

        if let Some(newest) = ids.iter().filter_map(|id| date_of(id)).max() {
            let cutoff = months_before(&newest, 6);
            ids.retain(|id| {
                let Some(date) = date_of(id) else {
                    return dated_deployments < 3;
                };
                match &cutoff {
                    Some(cutoff) => date >= *cutoff,
                    None => true,
                }
            });
        }

        // 排序：**先按发布日期倒序**（新的在前），同日期再比上下文窗口，最后按名字。
        ids.sort_by(|a, b| {
            let date = |id: &str| date_of(id).unwrap_or_default();
            let ctx = |id: &str| {
                crate::lookup(&self.catalog, id)
                    .and_then(|info| info.limits.context_window)
                    .unwrap_or(0)
            };
            date(b)
                .cmp(&date(a))
                .then_with(|| ctx(b).cmp(&ctx(a)))
                .then_with(|| a.cmp(b))
        });

        ids.into_iter()
            .take(limit)
            .map(|model_id| {
                let display_name = crate::lookup(&self.catalog, &model_id)
                    .and_then(|info| info.display_name.clone());
                UiModelEntry {
                    model_id,
                    display_name,
                }
            })
            .collect()
    }

    /// 读上次保存的配置。密钥只回"有没有"，不回值（§32）。
    ///
    /// 多模型：最新一条部署决定（厂商, 端点, 协议），该组的全部模型
    /// 就是勾选清单。`model_id` 优先取保存时显式记录的展示选中项
    /// （上下文覆盖挂在它上面），旧记录回退到组内最后一个模型。
    fn load_settings(&self) -> Option<SavedSettings> {
        let guard = self.store.lock().ok()?;
        let bundle = guard.as_ref()?;
        let deployments = bundle.db.deployments().ok()?;
        let newest = deployments.iter().max_by_key(|d| {
            (
                d.saved_at_ms,
                d.created_at_unix,
                d.selected_model.clone().unwrap_or_default(),
                d.model_id.clone(),
            )
        })?;
        let mut group: Vec<&StoredDeployment> = deployments
            .iter()
            .filter(|d| {
                d.provider == newest.provider
                    && d.endpoint == newest.endpoint
                    && d.protocol == newest.protocol
            })
            .collect();
        group.sort_by_key(|d| (d.created_at_unix, d.model_id.clone()));
        let mut models: Vec<String> = Vec::new();
        for deployment in group {
            if !models.contains(&deployment.model_id) {
                models.push(deployment.model_id.clone());
            }
        }
        let model_id = newest
            .selected_model
            .clone()
            .or_else(|| models.last().cloned());
        let override_model = model_id.as_deref().unwrap_or(&newest.model_id);
        let context_window = bundle
            .db
            .override_for(override_model, "context_window")
            .ok()
            .flatten()
            .and_then(|o| o.value.parse::<u64>().ok());
        let has_api_key = bundle
            .credentials
            .exists(&credential_ref_for(&newest.provider))
            .unwrap_or(false);
        Some(SavedSettings {
            provider: newest.provider.clone(),
            protocol: newest.protocol.clone(),
            endpoint: newest.endpoint.clone(),
            models,
            model_id,
            plan: newest.plan.clone(),
            context_window,
            has_api_key,
        })
    }

    /// 保存配置：配置项进 Local DB，密钥进凭据存储（**绝不写进配置**）。
    fn save_settings(
        &self,
        draft: &SettingsDraft,
        api_key: &str,
    ) -> Result<SaveReport, BackendError> {
        let guard = self
            .store
            .lock()
            .map_err(|_| BackendError::new("settings.save_failed", "store lock poisoned"))?;
        let bundle = guard.as_ref().ok_or_else(|| {
            BackendError::new(
                "settings.save_failed",
                format!("cannot open data dir: {}", data_dir().display()),
            )
        })?;

        let provider = draft.values.get("provider").cloned().unwrap_or_default();
        let protocol = draft.values.get("protocol").cloned().unwrap_or_default();
        let endpoint = draft.values.get("endpoint").cloned().unwrap_or_default();
        // 计费方式（按量 / 订阅套餐）：重启后要能恢复，否则界面显示按量、
        // 端点却是订阅端点（两者不可混用）。
        let plan = draft.values.get("plan").cloned();
        // 勾选启用的模型清单（逗号分隔；缺 `models` 的老宿主回退单 `model`）。
        // 去重必须彻底而不是只去相邻：清单不归我们保证有序、无重复。
        let mut models: Vec<String> = Vec::new();
        if let Some(list) = draft.values.get("models") {
            for id in list.split(',') {
                let id = id.trim();
                if !id.is_empty() && !models.iter().any(|m| m == id) {
                    models.push(id.to_string());
                }
            }
        }
        if models.is_empty() {
            if let Some(id) = draft.values.get("model").map(|s| s.trim()) {
                if !id.is_empty() {
                    models.push(id.to_string());
                }
            }
        }
        if endpoint.trim().is_empty() {
            return Err(BackendError::new(
                "validation.endpoint.required",
                "endpoint is required before saving",
            ));
        }
        if !(endpoint.starts_with("http://") || endpoint.starts_with("https://")) {
            return Err(BackendError::new(
                "validation.endpoint.scheme",
                "endpoint must start with http:// or https://",
            ));
        }
        if models.is_empty() {
            return Err(BackendError::new(
                "validation.model.required",
                "at least one model is required before saving",
            ));
        }

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let selected_model = draft
            .values
            .get("model")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let credential_ref = credential_ref_for(&provider);
        // 每个勾选的模型一条部署（共享同一端点/协议/凭据引用）。
        // 部署 id 带 model_id，重复保存同一模型 = 原地更新。
        for model_id in &models {
            bundle
                .db
                .upsert_deployment(&StoredDeployment {
                    id: format!("{provider}/{model_id}").into(),
                    provider: provider.clone(),
                    endpoint: endpoint.clone(),
                    protocol: protocol.clone(),
                    model_id: model_id.clone(),
                    plan: plan.clone(),
                    selected_model: selected_model.clone(),
                    saved_at_ms: now_ms,
                    // 存引用，不存密钥本身
                    credential_ref: Some(credential_ref.0.clone()),
                    created_at_unix: now,
                })
                .map_err(|e| BackendError::new("settings.save_failed", e.to_string()))?;
        }

        // 用户取消勾选的模型要从清单里删掉——否则下次读回时会复活。
        // 只清理同一（厂商, 端点, 协议）组：别的端点/协议的部署不属于这份配置。
        let stale: Vec<String> = bundle
            .db
            .deployments()
            .map_err(|e| BackendError::new("settings.save_failed", e.to_string()))?
            .into_iter()
            .filter(|d| {
                d.provider == provider
                    && d.endpoint == endpoint
                    && d.protocol == protocol
                    && !models.contains(&d.model_id)
            })
            .map(|d| d.id.0)
            .collect();
        for id in stale {
            bundle
                .db
                .remove_deployment(&id)
                .map_err(|e| BackendError::new("settings.save_failed", e.to_string()))?;
        }

        // 上下文覆盖走 User Override（用户覆盖不删原始知识，§X.22）。
        // 覆盖值挂在展示选中的模型上（draft 的 `model`），不是整份清单。
        // 清空输入后保存 = 取消覆盖（否则旧覆盖值会在下次启动时复活）。
        if let Some(model_id) = draft.values.get("model") {
            let context = draft
                .values
                .get("context_window")
                .map(|s| s.trim())
                .unwrap_or("");
            if !context.is_empty() && context != "0" {
                bundle
                    .db
                    .set_override(&UserOverride {
                        model_id: model_id.clone(),
                        field: "context_window".into(),
                        value: context.to_string(),
                        created_at_unix: now,
                    })
                    .map_err(|e| BackendError::new("settings.save_failed", e.to_string()))?;
            } else {
                bundle
                    .db
                    .clear_override(model_id, "context_window")
                    .map_err(|e| BackendError::new("settings.save_failed", e.to_string()))?;
            }
        }

        // 密钥：只有用户这次填了才写（空 = 不改动已保存的密钥）
        let mut saved_credential = false;
        let mut warning = None;
        if !api_key.trim().is_empty() {
            bundle
                .credentials
                .set(&credential_ref, SecretString::new(api_key.trim()))
                .map_err(|e| BackendError::new("settings.save_failed", e.to_string()))?;
            saved_credential = true;
            // 落到加密文件层必须提示用户（§32.1：这不是可选的美化）
            if let Some(tier) = bundle.credentials.probe() {
                if tier.requires_user_warning() {
                    warning = Some(tier.label_key().to_string());
                }
            }
        }

        Ok(SaveReport {
            saved_config: true,
            saved_credential,
            credential_warning_key: warning,
        })
    }

    /// URL 预览直接调用 Adapter 的 URL 函数——与真实请求同源，不会漂移。
    fn preview_request_url(&self, draft: &SettingsDraft) -> Option<String> {
        let endpoint = Self::endpoint_of(draft).ok()?;
        let model_id = draft.values.get("model").cloned().unwrap_or_default();
        Some(match Self::protocol_of(draft) {
            ProtocolKind::OpenAiChat => OpenAiChatAdapter::chat_completions_url(&endpoint),
            ProtocolKind::OpenAiResponses => OpenAiResponsesAdapter::responses_url(&endpoint),
            ProtocolKind::AnthropicMessages => AnthropicAdapter::messages_url(&endpoint),
            ProtocolKind::Gemini => GeminiAdapter::stream_url(&endpoint, &model_id),
            ProtocolKind::ProviderNative => endpoint.url.clone(),
        })
    }
}

/// 目录查找：规范化 + 去 provider 前缀 + 逐段回退匹配。
///
/// 用户的模型 ID 形态很杂（`deepseek-chat` / `deepseek/deepseek-chat` /
/// `deepseek-ai/DeepSeek-V3`），而目录键是规范化的 canonical_id。
fn lookup<'a>(
    catalog: &'a HashMap<String, UiModelInfo>,
    model_id: &str,
) -> Option<&'a UiModelInfo> {
    let normalized = umber_model::normalize_model_id(model_id);
    if let Some(hit) = catalog.get(&normalized) {
        return Some(hit);
    }
    // 去掉 provider 前缀再试
    if let Some((_, bare)) = normalized.rsplit_once('/') {
        if let Some(hit) = catalog.get(bare) {
            return Some(hit);
        }
    }
    // 后缀匹配：目录键以 `/给定 ID` 结尾（处理 `accounts/fireworks/models/xxx`
    // 这类带命名空间的 ID）。要求路径边界，避免 `flash` 命中无关模型；
    // 多命中时按 key 排序取首个，保证结果确定。
    if normalized.is_empty() {
        return None;
    }
    let suffix = format!("/{normalized}");
    let mut hits: Vec<(&String, &UiModelInfo)> = catalog
        .iter()
        .filter(|(key, _)| key.ends_with(&suffix))
        .collect();
    hits.sort_by(|a, b| a.0.cmp(b.0));
    hits.first().map(|(_, value)| *value)
}

/// 从 `UMER_DEMO_CATALOG` 指向的构建产物加载模型知识。
/// 一次读取并解析构建产物，派生出界面需要的全部索引。
struct CatalogBundle {
    catalog: HashMap<String, UiModelInfo>,
    provider_models: HashMap<String, Vec<CatalogDeploymentInfo>>,
    non_text_models: HashSet<String>,
    release_dates: HashMap<String, String>,
}

impl CatalogBundle {
    fn empty() -> Self {
        Self {
            catalog: HashMap::new(),
            provider_models: HashMap::new(),
            non_text_models: HashSet::new(),
            release_dates: HashMap::new(),
        }
    }
}

/// 从 UMER_DEMO_CATALOG 指向的构建产物加载模型知识（只读/解析一次）。
fn load_catalog_bundle_from_env() -> CatalogBundle {
    let Ok(path) = std::env::var("UMER_DEMO_CATALOG") else {
        return CatalogBundle::empty();
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        eprintln!("[demo] 无法读取 {path}");
        return CatalogBundle::empty();
    };
    // 构建产物形如 { catalog: {...}, records: [...], ... }
    let value: serde_json::Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[demo] {path} 解析失败：{e}");
            return CatalogBundle::empty();
        }
    };
    let catalog_value = value.get("catalog").cloned().unwrap_or(value);
    let catalog: Catalog = match serde_json::from_value(catalog_value) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[demo] {path} 不是 Canonical Catalog：{e}");
            return CatalogBundle::empty();
        }
    };

    let mut bundle = CatalogBundle::empty();
    for profile in &catalog.entries {
        let capabilities: Vec<(CapabilityKind, CapabilityStatus)> = profile
            .capabilities
            .iter()
            .map(|(kind, record)| (*kind, record.status))
            .collect();
        let info = UiModelInfo {
            model_id: profile.identity.canonical_id.clone(),
            display_name: if profile.display_name.is_empty() {
                None
            } else {
                Some(profile.display_name.clone())
            },
            provider: profile.identity.organization.clone(),
            capabilities,
            limits: profile.limits,
            pricing: profile.pricing.clone(),
            supported_efforts: profile.reasoning.supported_efforts.clone(),
            evidence: vec![],
        };
        bundle.catalog.insert(
            umber_model::normalize_model_id(&profile.identity.canonical_id),
            info.clone(),
        );
        // 别名也进索引，提高命中率（人工审核的 alias 表）
        for alias in &profile.identity.aliases {
            bundle
                .catalog
                .entry(umber_model::normalize_model_id(alias))
                .or_insert_with(|| info.clone());
        }
        if let Some(date) = &profile.release_date {
            bundle.release_dates.insert(
                umber_model::normalize_model_id(&profile.identity.canonical_id),
                date.clone(),
            );
        }
        // 非文本模型（输入/输出模态已知且不含 text）不进推荐列表
        let output = &profile.modalities.output;
        let input = &profile.modalities.input;
        let output_known = !output.is_empty();
        let input_known = !input.is_empty();
        let text_capable = (!output_known || output.contains(&Modality::Text))
            && (!input_known || input.contains(&Modality::Text));
        if !text_capable {
            bundle
                .non_text_models
                .insert(umber_model::normalize_model_id(
                    &profile.identity.canonical_id,
                ));
            for alias in &profile.identity.aliases {
                bundle
                    .non_text_models
                    .insert(umber_model::normalize_model_id(alias));
            }
        }
    }
    for deployment in &catalog.deployments {
        bundle
            .provider_models
            .entry(deployment.provider.to_lowercase())
            .or_default()
            .push(CatalogDeploymentInfo {
                model_id: deployment.model_id.clone(),
                deprecated: deployment.deprecated,
                release_date: deployment.release_date.clone(),
            });
    }
    bundle
}

/// 由 ISO 日期（`YYYY-MM-DD`）回退若干个月，返回完整日期用于比较。
///
/// 返回 `YYYY-MM-DD` 而不是 `YYYY-MM`：按月份前缀比较会把截断月整月都算进去
/// （例如 12-22 往前 6 个月是 06-22，06-12 的旧型号不该留下）。
fn months_before(date: &str, months: i32) -> Option<String> {
    let year: i32 = date.get(0..4)?.parse().ok()?;
    let month: i32 = date.get(5..7)?.parse().ok()?;
    let day: i32 = date.get(8..10)?.parse().ok()?;
    let total = year * 12 + (month - 1) - months;
    let new_year = total / 12;
    let new_month = total % 12 + 1;
    let max_day = match new_month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if (new_year % 4 == 0 && new_year % 100 != 0) || new_year % 400 == 0 => 29,
        2 => 28,
        _ => 31,
    };
    Some(format!(
        "{:04}-{:02}-{:02}",
        new_year,
        new_month,
        day.min(max_day)
    ))
}

/// `--selftest`：不开窗口，直接用真实 Local DB + 凭据回退链走一遍
/// 保存 → 重新读取，把结果打印出来。
///
/// 这是"保存到底有没有落盘"的可验证证据——不依赖点击界面。
fn selftest() -> i32 {
    // 隔离：独立数据子目录 + 独立凭据引用 + 独立钥匙串服务名。
    // 此前自检与正式界面共用 `settings/api_key` 与同一个服务名，跑一次就会
    // 覆盖并删除用户已保存的密钥；现在自检既读不到也删不掉用户的数据。
    let dir = data_dir().join("selftest");
    let Some(store) = StoreBundle::open_in(&dir, Some(SELFTEST_SERVICE)) else {
        println!("[selftest] FAIL: 无法打开隔离存储 {}", dir.display());
        return 1;
    };
    let backend = RealBackend::with_store(store);
    let mut draft = SettingsDraft::default();
    draft.values.insert("provider".into(), "selftest".into());
    draft.values.insert("protocol".into(), "openai_chat".into());
    draft
        .values
        .insert("endpoint".into(), "https://selftest.example/v1".into());
    // 多模型：勾选两个，`model` 指向展示选中的那个（挂上下文覆盖）
    draft
        .values
        .insert("models".into(), "selftest-model,selftest-model-2".into());
    draft
        .values
        .insert("model".into(), "selftest-model-2".into());
    draft
        .values
        .insert("context_window".into(), "123456".into());

    println!("[selftest] 数据目录: {}", data_dir().display());
    match backend.save_settings(&draft, "sk-selftest-only") {
        Ok(report) => println!(
            "[selftest] 保存: config={} credential={} warning={:?}",
            report.saved_config, report.saved_credential, report.credential_warning_key
        ),
        Err(e) => {
            println!("[selftest] 保存失败: {} ({})", e.reason_key, e.detail);
            return 1;
        }
    }

    match backend.load_settings() {
        Some(saved) => {
            println!(
                "[selftest] 读回: provider={} protocol={} endpoint={} models={:?} model={:?} ctx={:?} has_key={}",
                saved.provider,
                saved.protocol,
                saved.endpoint,
                saved.models,
                saved.model_id,
                saved.context_window,
                saved.has_api_key
            );
            if saved.endpoint != "https://selftest.example/v1"
                || saved.models != ["selftest-model".to_string(), "selftest-model-2".to_string()]
                || saved.model_id.as_deref() != Some("selftest-model-2")
                || saved.context_window != Some(123_456)
                || !saved.has_api_key
            {
                println!("[selftest] FAIL: 读回值与保存值不一致");
                return 1;
            }
        }
        None => {
            println!("[selftest] FAIL: 读回为空");
            return 1;
        }
    }

    // 清理：删凭据 + 删整个隔离目录（deployment / override / 加密文件一并消失）
    let credential_removed = match backend.store.lock() {
        Ok(guard) => guard
            .as_ref()
            .map(|b| {
                b.credentials
                    .delete(&credential_ref_for("selftest"))
                    .unwrap_or(false)
            })
            .unwrap_or(false),
        Err(_) => false,
    };
    // 先释放 LocalDb / 加密文件句柄，再删目录（Windows 上句柄会挡住删除）
    drop(backend);
    let dir_removed = std::fs::remove_dir_all(&dir).is_ok() || !dir.exists();
    println!("[selftest] 清理: credential={credential_removed} dir={dir_removed}");
    if !dir_removed {
        println!("[selftest] 提示: 隔离目录未删净 {}", dir.display());
    }
    println!("[selftest] PASS（自检使用隔离存储，用户配置与密钥未被触碰）");
    0
}

fn main() {
    if std::env::args().any(|arg| arg == "--selftest") {
        std::process::exit(selftest());
    }
    let backend = RealBackend::new();
    let params = SettingsWindowParams {
        title: "Universal Model Runtime — 模型服务".into(),
        theme: ThemeMode::Dark,
        language: "zh-CN",
        scale: 1.0,
        density: Density::Cozy,
        page: umber_ui::SettingsPage::provider_settings(),
        backend: Arc::new(backend),
    };
    if let Err(e) = open_settings_window(params) {
        eprintln!("settings window failed: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft_for(provider: &str, protocol: &str, endpoint: &str) -> SettingsDraft {
        let mut draft = SettingsDraft::default();
        draft.values.insert("provider".into(), provider.into());
        draft.values.insert("protocol".into(), protocol.into());
        draft.values.insert("endpoint".into(), endpoint.into());
        draft
    }

    fn endpoint_of(url: &str) -> Endpoint {
        Endpoint {
            id: "ep".into(),
            provider_id: "p".into(),
            url: url.into(),
        }
    }

    #[test]
    fn origin_of_keeps_scheme_host_and_port() {
        assert_eq!(
            origin_of("https://api.deepseek.com/anthropic").as_deref(),
            Some("https://api.deepseek.com")
        );
        assert_eq!(
            origin_of("http://localhost:11434/v1").as_deref(),
            Some("http://localhost:11434")
        );
        assert_eq!(
            origin_of("https://api.deepseek.com").as_deref(),
            Some("https://api.deepseek.com")
        );
        assert_eq!(origin_of("not-a-url"), None);
    }

    /// 这是本 bug 的回归测试：Anthropic 协议的 DeepSeek 必须回退到
    /// 厂商的 OpenAI 兼容端点去取模型列表，否则连接测试会误报失败。
    #[test]
    fn discovery_falls_back_to_the_vendors_openai_endpoint() {
        let draft = draft_for(
            "deepseek",
            "anthropic_messages",
            "https://api.deepseek.com/anthropic",
        );
        let candidates =
            RealBackend::discovery_candidates(&draft, &endpoint_of(&draft.values["endpoint"]));
        assert_eq!(candidates[0].0, ProtocolKind::AnthropicMessages);
        assert_eq!(candidates[0].1.url, "https://api.deepseek.com/anthropic");
        assert!(
            candidates
                .iter()
                .any(|(k, e)| *k == ProtocolKind::OpenAiChat
                    && e.url == "https://api.deepseek.com/v1"),
            "必须包含厂商预置里的 OpenAI 兼容端点"
        );
        let urls: Vec<&str> = candidates.iter().map(|(_, e)| e.url.as_str()).collect();
        let mut deduped = urls.clone();
        deduped.sort_unstable();
        deduped.dedup();
        assert_eq!(urls.len(), deduped.len(), "候选不得重复");
    }

    #[test]
    fn months_before_returns_a_full_date_and_clamps_the_day() {
        assert_eq!(
            months_before("2026-12-22", 6).as_deref(),
            Some("2026-06-22")
        );
        assert_eq!(
            months_before("2026-08-31", 6).as_deref(),
            Some("2026-02-28")
        );
        assert_eq!(
            months_before("2024-08-31", 6).as_deref(),
            Some("2024-02-29")
        );
        assert_eq!(
            months_before("2026-01-15", 6).as_deref(),
            Some("2025-07-15")
        );
    }

    fn backend_with_deployments(
        deployments: &[(&str, &str, bool, Option<&str>)],
        identity_dates: &[(&str, &str)],
        non_text: &[&str],
    ) -> RealBackend {
        let mut provider_models: HashMap<String, Vec<CatalogDeploymentInfo>> = HashMap::new();
        for (provider, model_id, deprecated, release_date) in deployments {
            provider_models
                .entry(provider.to_lowercase())
                .or_default()
                .push(CatalogDeploymentInfo {
                    model_id: (*model_id).into(),
                    deprecated: *deprecated,
                    release_date: release_date.map(str::to_string),
                });
        }
        RealBackend {
            transport: Arc::new(RealHttpTransport::new(HttpConfig::default())),
            catalog: HashMap::new(),
            provider_models,
            non_text_models: non_text
                .iter()
                .map(|id| umber_model::normalize_model_id(id))
                .collect(),
            release_dates: identity_dates
                .iter()
                .map(|(id, date)| (umber_model::normalize_model_id(id), (*date).into()))
                .collect(),
            store: std::sync::Mutex::new(None),
        }
    }

    fn recommended_ids(backend: &RealBackend, providers: &[&str]) -> Vec<String> {
        let ids: Vec<String> = providers.iter().map(|p| (*p).to_string()).collect();
        backend
            .recommend_models(&ids, 12)
            .into_iter()
            .map(|entry| entry.model_id)
            .collect()
    }

    /// 回归：推荐列表不得出现已下线/已弃用的型号（如 DeepSeek Chat），
    /// 也不得让中转的旧部署借别家的新日期复活。
    #[test]
    fn recommendations_skip_deprecated_deployments_and_use_vendor_dates() {
        let backend = backend_with_deployments(
            &[
                ("deepseek", "deepseek-flash", false, Some("2026-12-14")),
                ("deepseek", "deepseek-v4-pro", false, Some("2026-08-13")),
                ("deepseek", "deepseek-chat", true, Some("2026-12-14")),
                ("deepseek", "deepseek-v4-flash", true, Some("2026-12-14")),
                ("deepseek", "deepseek-pro-latest", false, None),
                ("deepseek", "deepseek-coder", false, None),
            ],
            &[
                ("deepseek-chat", "2026-12-14"),
                ("deepseek-pro-latest", "2026-09-14"),
            ],
            &[],
        );
        assert_eq!(
            recommended_ids(&backend, &["deepseek"]),
            vec!["deepseek-flash", "deepseek-v4-pro"]
        );
    }

    /// 回归：厂商仍在售的旧版本不能被「同系列只留最新」误删
    /// （智谱 GLM-5.3 / GLM-5.3-Flash 与 GLM-5.4 同时在卖）。
    #[test]
    fn recommendations_keep_still_sold_older_versions_in_the_same_family() {
        let backend = backend_with_deployments(
            &[
                ("zhipuai", "glm-5.4", false, Some("2026-11-23")),
                ("zhipuai", "glm-5.3-flashx-legal", false, Some("2026-11-02")),
                ("zhipuai", "glm-5.3-flashx", false, Some("2026-09-18")),
                ("zhipuai", "glm-5.3-flash", false, Some("2026-08-26")),
                ("zhipuai", "glm-5.3", false, Some("2026-08-14")),
                ("zhipuai", "glm-5.2", false, Some("2026-06-16")),
                ("zhipuai", "glm-4.6", false, Some("2025-09-30")),
                ("zhipuai", "glm-4.5", true, Some("2025-07-28")),
            ],
            &[],
            &[],
        );
        assert_eq!(
            recommended_ids(&backend, &["zhipuai"]),
            vec![
                "glm-5.4",
                "glm-5.3-flashx-legal",
                "glm-5.3-flashx",
                "glm-5.3-flash",
                "glm-5.3",
                "glm-5.2",
            ]
        );
    }

    /// 非文本模型（视频/语音/纯图像）不进推荐列表。
    #[test]
    fn recommendations_skip_non_text_models() {
        let backend = backend_with_deployments(
            &[
                ("xai", "grok-4.7", false, Some("2026-09-21")),
                ("xai", "grok-imagine-video-1.5", false, Some("2026-10-01")),
            ],
            &[],
            &["grok-imagine-video-1.5"],
        );
        assert_eq!(recommended_ids(&backend, &["xai"]), vec!["grok-4.7"]);
    }

    /// 厂商自己完全没有日期时（仅 LiteLLM 数据），退回身份级日期做截断与排序。
    #[test]
    fn undated_vendor_falls_back_to_identity_dates() {
        let backend = backend_with_deployments(
            &[
                ("tencent", "hy4-flash", false, None),
                ("tencent", "deepseek-v3.2", false, None),
            ],
            &[("hy4-flash", "2026-12-24"), ("deepseek-v3.2", "2025-12-01")],
            &[],
        );
        assert_eq!(recommended_ids(&backend, &["tencent"]), vec!["hy4-flash"]);
    }

    #[test]
    fn missing_model_list_is_not_a_connection_failure() {
        // 只有 HTTP 404 才是"没有 /models"；400/409/422 同样是 InvalidRequest，
        // 但它们是真实错误，不能当成连接成功。
        let not_found = ErrorDetail {
            raw_context: Some(serde_json::json!({ "http_status": 404 })),
            ..ErrorDetail::new("not found")
        };
        assert!(means_no_model_list(&ModelError::InvalidRequest(not_found)));
        assert!(!means_no_model_list(&ModelError::InvalidRequest(
            ErrorDetail::new("bad request")
        )));
        assert!(means_no_model_list(&ModelError::Unsupported(
            ErrorDetail::new("no /models")
        )));
        assert!(means_no_model_list(&ModelError::ProviderError {
            status: Some(501),
            detail: ErrorDetail::new("not implemented"),
        }));
        assert!(!means_no_model_list(&ModelError::AuthenticationFailed(
            ErrorDetail::new("bad key")
        )));
        assert!(!means_no_model_list(&ModelError::NetworkError(
            ErrorDetail::new("dns")
        )));
        assert!(!means_no_model_list(&ModelError::Timeout {
            kind: umber_core::error::TimeoutKind::Connect,
            detail: ErrorDetail::new("t"),
        }));
    }

    #[test]
    fn lookup_suffix_match_requires_a_path_boundary() {
        let mut catalog = HashMap::new();
        catalog.insert(
            "accounts/fireworks/models/flash".to_string(),
            UiModelInfo::unknown("flash"),
        );
        assert_eq!(lookup(&catalog, "flash").unwrap().model_id, "flash");

        let mut only = HashMap::new();
        only.insert(
            "deepseek-flash".to_string(),
            UiModelInfo::unknown("deepseek-flash"),
        );
        assert!(
            lookup(&only, "flash").is_none(),
            "短 ID 不能命中无关模型的子串"
        );
    }

    #[test]
    fn auth_errors_outrank_missing_model_list_errors() {
        let auth = ModelError::AuthenticationFailed(ErrorDetail::new("bad key"));
        let not_found = ModelError::InvalidRequest(ErrorDetail::new("404"));
        assert!(error_priority(&auth) > error_priority(&not_found));
    }
}
