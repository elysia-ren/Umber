//! 设置界面的状态（替代线性向导）。
//!
//! 结构对齐现实产品的用法：
//!
//! ```text
//! 左侧：厂商列表（可搜索、按类分组、带状态点）
//! 右侧：当前厂商的配置（协议 / 地址+实时预览 / 密钥 / 模型列表 / 上下文证据）
//! ```
//!
//! **纯逻辑、无 GUI 依赖**，因此"选了厂商带没带出地址""上下文该取哪个值"
//! 这类问题能在无 GUI 测试里查到。

use umber_core::request::ReasoningEffort;
use umber_model::deployment::ProtocolKind;
use umber_model::evidence::EvidenceSource;
use umber_model::resolver::{self, FieldCandidate, FieldCategory, FieldValue};

use crate::backend::UiModelInfo;
use crate::preset::{preset_by_id, search_presets_localized, ProviderCategory, ProviderPreset};
use crate::schema::SettingsDraft;

/// 模型条目的来源。界面需要区分"目录推荐"与"从服务实时拉到"，
/// 刷新时也只替换对应来源的条目。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelSource {
    /// 随包目录里按厂商匹配到的（不是硬编码，而是查目录得到）。
    Catalog,
    /// 从服务商 `/models` 实时拉取的。
    Discovered,
    /// 用户手填的。
    Manual,
}

impl ModelSource {
    pub fn label_key(self) -> &'static str {
        match self {
            ModelSource::Catalog => "model.source.catalog",
            ModelSource::Discovered => "model.source.discovered",
            ModelSource::Manual => "model.source.manual",
        }
    }
}

/// 一行的模型条目（右侧模型列表用）。
#[derive(Debug, Clone, PartialEq)]
pub struct ModelEntry {
    pub model_id: String,
    pub display_name: Option<String>,
    /// 已知的模型知识；`None` 表示"目录里没有这个模型"（仍可正常使用）。
    pub profile: Option<UiModelInfo>,
    /// 这个条目从哪来。
    pub source: ModelSource,
}

impl ModelEntry {
    pub fn new(model_id: impl Into<String>, profile: Option<UiModelInfo>) -> Self {
        Self::with_source(model_id, profile, ModelSource::Manual)
    }

    pub fn with_source(
        model_id: impl Into<String>,
        profile: Option<UiModelInfo>,
        source: ModelSource,
    ) -> Self {
        let model_id = model_id.into();
        Self {
            display_name: profile.as_ref().and_then(|p| p.display_name.clone()),
            model_id,
            profile,
            source,
        }
    }

    pub fn label(&self) -> String {
        self.display_name
            .clone()
            .unwrap_or_else(|| self.model_id.clone())
    }
}

/// 上下文窗口的证据解析结果（把 Runtime 的 Evidence 架构直接呈现给用户）。
///
/// 对应参考产品那行 `自动探测 256,000 · 覆盖 1,024,000 · 生效 1,024,000`——
/// 我们的 Resolver 本来就在做这件事，只是之前没露出来。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ContextWindowEvidence {
    /// 目录/上游声明的值（Bundled Catalog）。
    pub catalog: Option<u64>,
    /// 自动探测到的值（Passive Probe）。
    pub probed: Option<u64>,
    /// 用户显式覆盖的值。
    pub overridden: Option<u64>,
    /// 最终生效值。
    pub effective: Option<u64>,
    /// 生效值来自哪个来源（"catalog" / "probe" / "user"）。
    pub source: Option<&'static str>,
    /// 各来源之间是否存在冲突（用户需要知道"我覆盖掉了别的值"）。
    pub conflict: bool,
}

impl ContextWindowEvidence {
    pub fn has_any(&self) -> bool {
        self.effective.is_some()
    }
}

/// 用 Resolver 解析上下文窗口：用户覆盖 > 官方/目录 > 探测（§13 字段级优先级）。
pub fn resolve_context_window(
    catalog: Option<u64>,
    probed: Option<u64>,
    overridden: Option<u64>,
) -> ContextWindowEvidence {
    let mut candidates: Vec<FieldCandidate> = Vec::new();
    if let Some(v) = catalog {
        candidates.push(FieldCandidate::new(
            FieldValue::U64(v),
            EvidenceSource::BundledCatalog,
        ));
    }
    if let Some(v) = probed {
        candidates.push(FieldCandidate::new(
            FieldValue::U64(v),
            EvidenceSource::Probe { tested_at_unix: 0 },
        ));
    }
    if let Some(v) = overridden {
        candidates.push(FieldCandidate::new(
            FieldValue::U64(v),
            EvidenceSource::User,
        ));
    }

    let resolution = resolver::resolve(FieldCategory::Spec, &candidates);
    let (effective, source, conflict) = match &resolution {
        Some(r) => {
            let source = match &r.winner {
                EvidenceSource::User => "user",
                EvidenceSource::Probe { .. } => "probe",
                EvidenceSource::BundledCatalog => "catalog",
                EvidenceSource::OfficialDocs => "official",
                EvidenceSource::ProviderApi => "provider_api",
                EvidenceSource::ThirdPartyCatalog { .. } => "third_party",
            };
            (
                match r.value {
                    FieldValue::U64(v) => Some(v),
                    _ => None,
                },
                Some(source),
                r.conflict,
            )
        }
        None => (None, None, false),
    };

    ContextWindowEvidence {
        catalog,
        probed,
        overridden,
        effective,
        source,
        conflict,
    }
}

/// 设置界面的完整状态。
#[derive(Debug, Clone)]
pub struct SettingsState {
    /// 厂商搜索词。
    pub search: String,
    selected_provider: String,
    protocol: ProtocolKind,
    /// 计费方式索引：0 = 按量（默认），>=1 = `preset.plans[index - 1]`。
    /// 切换厂商时重置为 0——**不会**自动落到订阅套餐上。
    plan: usize,
    endpoint: String,
    api_key: String,
    /// 用户手工改过地址后，Preset 不再覆盖（§34）。
    endpoint_touched: bool,
    models: Vec<ModelEntry>,
    /// 展示用的选中项（驱动右侧"模型知识"面板，与启用无关）。
    selected_model: Option<String>,
    /// **勾选启用**的模型（保存时每个勾选项落一条部署）。
    ///
    /// 与 `selected_model` 分开：勾选决定"哪些模型能用"，选中只决定
    /// "此刻在看哪个模型的知识"。之所以是显式勾选而不是默认全选，
    /// 是因为中转站可能列出几百个模型，全部启用毫无意义。
    enabled_models: Vec<String>,
    /// 用户对上下文窗口的覆盖（空串 = 不覆盖）。
    context_override_input: String,
    /// 自动探测值（由 Probe 写入；未探测为 None）。
    probed_context: Option<u64>,
    /// 模型发现的结果计数（用于显示"已获取 N 个"）。
    discovered_count: usize,
    /// 凭据存储里是否已有该厂商的密钥（界面显示"已保存密钥"，
    /// 但**拿不到密钥值**，§32）。
    has_saved_key: bool,
}

impl Default for SettingsState {
    fn default() -> Self {
        Self::new()
    }
}

impl SettingsState {
    pub fn new() -> Self {
        let mut state = Self {
            search: String::new(),
            selected_provider: String::new(),
            protocol: ProtocolKind::OpenAiChat,
            plan: 0,
            endpoint: String::new(),
            api_key: String::new(),
            endpoint_touched: false,
            models: Vec::new(),
            selected_model: None,
            enabled_models: Vec::new(),
            context_override_input: String::new(),
            probed_context: None,
            discovered_count: 0,
            has_saved_key: false,
        };
        // 默认落在 DeepSeek：国内用户最常见的选择
        let initial = if preset_by_id("deepseek").is_some() {
            "deepseek"
        } else {
            "custom"
        };
        state.select_provider(initial);
        state
    }

    // ---------- 厂商列表 ----------

    pub fn preset(&self) -> &'static ProviderPreset {
        preset_by_id(&self.selected_provider)
            .unwrap_or_else(|| preset_by_id("custom").expect("custom preset must exist"))
    }

    pub fn selected_provider_id(&self) -> &str {
        &self.selected_provider
    }

    /// 过滤后的厂商（按本地化名称搜索）。空搜索返回全部，保持原顺序。
    pub fn filtered_presets<F>(&self, name_of: F) -> Vec<&'static ProviderPreset>
    where
        F: Fn(&ProviderPreset) -> String,
    {
        search_presets_localized(&self.search, name_of)
    }

    /// 按分类分组（分组顺序固定）。
    pub fn grouped<F>(&self, name_of: F) -> Vec<(ProviderCategory, Vec<&'static ProviderPreset>)>
    where
        F: Fn(&ProviderPreset) -> String + Copy,
    {
        let filtered: Vec<&'static ProviderPreset> = self.filtered_presets(name_of);
        crate::preset::presets_by_category()
            .into_iter()
            .map(|(category, _)| {
                let items: Vec<&'static ProviderPreset> = filtered
                    .iter()
                    .copied()
                    .filter(|p| p.category == category)
                    .collect();
                (category, items)
            })
            .filter(|(_, items)| !items.is_empty())
            .collect()
    }

    /// 选厂商：**带出该厂商的默认协议与默认地址**，并清空模型列表
    /// （上一个厂商的模型不属于这个厂商）。
    pub fn select_provider(&mut self, preset_id: &str) {
        let Some(preset) = preset_by_id(preset_id) else {
            return;
        };
        self.selected_provider = preset.id.to_string();
        // 换厂商一律回到按量：订阅套餐必须由用户显式选择
        self.plan = 0;
        let first = &preset.offerings[0];
        self.protocol = first.protocol;
        self.endpoint = first.default_endpoint.to_string();
        self.endpoint_touched = false;
        self.models.clear();
        self.selected_model = None;
        self.enabled_models.clear();
        self.context_override_input.clear();
        self.probed_context = None;
        self.discovered_count = 0;
        // 密钥按厂商隔离：上家的密钥绝不能留在输入框里被发给新厂商
        self.api_key.clear();
        self.has_saved_key = false;
        // 注意：这里**不注入任何模型名**。推荐模型由宿主按厂商查随包目录后
        // 经 `apply_recommendations` 写入，实时清单由 `apply_discovery` 写入。
        // 早期版本在这里写死了模型名（如 moonshot-v1-8k），用户看到的是过时型号。
    }

    // ---------- 连接配置 ----------

    pub fn protocol(&self) -> ProtocolKind {
        self.protocol
    }

    /// 从已保存的配置恢复界面（启动时调用）。
    ///
    /// 未知的 provider/protocol 一律忽略而不是报错——配置文件可能来自
    /// 更新前的版本，能恢复多少恢复多少。
    pub fn restore(&mut self, saved: &crate::backend::SavedSettings) {
        if crate::preset::preset_by_id(&saved.provider).is_some() {
            // 只切 provider（会带出默认协议与地址），随后按保存值覆盖
            self.select_provider(&saved.provider);
        }
        // 计费方式先于协议/端点恢复：set_plan 会清空模型并重置端点，
        // 后面的保存值再覆盖回来。旧配置没有 plan → 留在按量。
        if let Some(plan_id) = &saved.plan {
            if let Some(index) = self.preset().plan_index_of(plan_id) {
                self.set_plan(index);
            }
        }
        if let Some(protocol) = protocol_from_slug(&saved.protocol) {
            self.set_protocol(protocol);
        }
        if !saved.endpoint.trim().is_empty() {
            self.set_endpoint(saved.endpoint.clone());
        }
        if let Some(context) = saved.context_window {
            self.context_override_input = context.to_string();
        }
        // 勾选启用的模型：新版配置带整个列表；旧版只有一个 model_id
        // （能恢复多少恢复多少，旧配置文件必须能被新版本读）。
        for model_id in &saved.models {
            self.set_model_enabled(model_id, true);
        }
        if saved.models.is_empty() {
            if let Some(model_id) = &saved.model_id {
                self.set_model_enabled(model_id, true);
            }
        }
        if let Some(model_id) = &saved.model_id {
            self.selected_model = Some(model_id.clone());
        } else if let Some(first) = self.enabled_models.first() {
            self.selected_model = Some(first.clone());
        }
        self.has_saved_key = saved.has_api_key;
        // 恢复出来的配置视为"未改动的现状"：地址是默认就标默认，
        // 否则标自定义，避免界面提示与实际不符
    }

    /// 凭据存储里是否已有密钥。
    pub fn has_saved_key(&self) -> bool {
        self.has_saved_key
    }

    pub fn set_has_saved_key(&mut self, value: bool) {
        self.has_saved_key = value;
    }

    /// 界面显示用的"是否需要填密钥"：非免密、输入框为空、且没有已保存的密钥。
    pub fn needs_key_input(&self) -> bool {
        !self.keyless() && self.api_key.trim().is_empty() && !self.has_saved_key
    }

    /// 保存成功后调用：记住密钥已存在，并按需清空输入框（密钥不留在界面状态里）。
    pub fn mark_key_saved(&mut self) {
        if !self.api_key.trim().is_empty() {
            self.has_saved_key = true;
            self.api_key.clear();
        }
    }

    pub fn set_protocol(&mut self, protocol: ProtocolKind) {
        let Some(offering) = self.preset().offering_in(self.plan, protocol) else {
            return; // 该厂商不支持此协议：忽略，不产生非法组合
        };
        self.protocol = protocol;
        if !self.endpoint_touched || self.endpoint.trim().is_empty() {
            self.endpoint = offering.default_endpoint.to_string();
        }
        // 同样不注入模型名：换协议后界面会重新向宿主请求推荐
        let _ = offering;
    }

    /// 当前计费方式下可选的协议。
    ///
    /// **套餐决定可选协议**：例如百炼的 Coding 套餐只给 Anthropic 面，
    /// 切到该套餐后协议下拉里就不该再出现 OpenAI 面。
    pub fn available_protocols(&self) -> Vec<ProtocolKind> {
        self.preset()
            .plan_offerings(self.plan)
            .iter()
            .map(|o| o.protocol)
            .collect()
    }

    /// 当前计费方式索引（0 = 按量）。
    pub fn plan_index(&self) -> usize {
        self.plan
    }

    /// 该厂商的全部计费方式：(索引, 名称 key, 是否订阅制)。
    pub fn available_plans(&self) -> Vec<(usize, &'static str, bool)> {
        let preset = self.preset();
        (0..preset.plan_count())
            .map(|i| (i, preset.plan_name_key(i), preset.plan_is_subscription(i)))
            .collect()
    }

    /// 当前计费方式是否为订阅制（界面据此提示「需订阅」）。
    pub fn plan_is_subscription(&self) -> bool {
        self.preset().plan_is_subscription(self.plan)
    }

    /// 切换计费方式。
    ///
    /// 切换后**一律换成该计费方式的端点**——这正是这个开关存在的意义（§34 的
    /// "端点可覆盖"说的是用户手工覆盖，不是套餐混用）。若当前协议在新计费方式里
    /// 不存在，则回退到它的首个协议；模型列表清空，因为套餐能用的模型不同。
    pub fn set_plan(&mut self, plan: usize) {
        let preset = self.preset();
        if plan >= preset.plan_count() {
            return;
        }
        self.plan = plan;
        let offerings = preset.plan_offerings(plan);
        let chosen = offerings
            .iter()
            .find(|o| o.protocol == self.protocol)
            .or_else(|| offerings.first());
        if let Some(offering) = chosen {
            self.protocol = offering.protocol;
            self.endpoint = offering.default_endpoint.to_string();
        }
        self.endpoint_touched = false;
        self.models.clear();
        self.selected_model = None;
        self.enabled_models.clear();
        self.discovered_count = 0;
        // 订阅套餐与按量 Key 不通用：切计费方式后必须重新确认密钥
        self.api_key.clear();
        self.has_saved_key = false;
        // 上下文覆盖属于上一个计费方式下的模型
        self.context_override_input.clear();
        self.probed_context = None;
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub fn set_endpoint(&mut self, endpoint: impl Into<String>) {
        self.endpoint = endpoint.into();
        self.endpoint_touched = true;
    }

    pub fn reset_endpoint(&mut self) {
        if let Some(offering) = self.preset().offering_in(self.plan, self.protocol) {
            self.endpoint = offering.default_endpoint.to_string();
            self.endpoint_touched = false;
        }
    }

    pub fn endpoint_is_default(&self) -> bool {
        self.preset()
            .offering_in(self.plan, self.protocol)
            .map(|o| o.default_endpoint == self.endpoint)
            .unwrap_or(false)
    }

    pub fn api_key(&self) -> &str {
        &self.api_key
    }

    pub fn set_api_key(&mut self, key: impl Into<String>) {
        self.api_key = key.into();
    }

    /// 该厂商是否无需密钥。
    pub fn keyless(&self) -> bool {
        self.preset().keyless
    }

    // ---------- 模型列表 ----------

    pub fn models(&self) -> &[ModelEntry] {
        &self.models
    }

    pub fn selected_model(&self) -> Option<&str> {
        self.selected_model.as_deref()
    }

    pub fn select_model(&mut self, model_id: impl Into<String>) {
        let model_id = model_id.into();
        if !self.models.iter().any(|m| m.model_id == model_id) {
            self.models.push(ModelEntry::new(model_id.clone(), None));
        }
        self.selected_model = Some(model_id);
        // 换模型后探测值失效（不同模型上下文不同）
        self.probed_context = None;
        self.context_override_input.clear();
    }

    // ---------- 勾选启用（保存的是这份清单，不是"选中的那一个"） ----------

    /// 当前勾选启用的模型（按勾选顺序）。
    pub fn enabled_models(&self) -> &[String] {
        &self.enabled_models
    }

    pub fn is_model_enabled(&self, model_id: &str) -> bool {
        self.enabled_models.iter().any(|m| m == model_id)
    }

    /// 勾选 / 取消勾选一个模型。
    ///
    /// 勾选一个列表里没有的 ID 会顺手补一行（否则勾了却看不见）；
    /// 首个勾选项自动成为展示选中项，右侧知识面板不至于空白。
    pub fn set_model_enabled(&mut self, model_id: &str, enabled: bool) {
        let model_id = model_id.trim();
        if model_id.is_empty() {
            return;
        }
        if enabled {
            if !self.models.iter().any(|m| m.model_id == model_id) {
                self.models
                    .push(ModelEntry::new(model_id.to_string(), None));
            }
            if !self.enabled_models.iter().any(|m| m == model_id) {
                self.enabled_models.push(model_id.to_string());
            }
            if self.selected_model.is_none() {
                self.selected_model = Some(model_id.to_string());
            }
        } else {
            self.enabled_models.retain(|m| m != model_id);
        }
    }

    pub fn add_model(&mut self, entry: ModelEntry) {
        if let Some(existing) = self
            .models
            .iter_mut()
            .find(|m| m.model_id == entry.model_id)
        {
            // 已存在：合并知识（谁更完整用谁），并保留更强的来源
            let source = if entry.profile.is_some() {
                entry.source
            } else {
                existing.source
            };
            let merged = ModelEntry {
                model_id: entry.model_id,
                display_name: entry.display_name.or_else(|| existing.display_name.clone()),
                profile: entry.profile.or_else(|| existing.profile.clone()),
                source,
            };
            *existing = merged;
            return;
        }
        self.models.push(entry);
    }

    /// 写入**按厂商从目录取到的推荐模型**（宿主在切换厂商/协议后调用）。
    ///
    /// 只替换来自目录的条目：用户已从服务拉到的、手填的一律保留。
    pub fn apply_recommendations(&mut self, recommended: Vec<ModelEntry>) {
        self.models.retain(|m| m.source != ModelSource::Catalog);
        for mut entry in recommended {
            entry.source = ModelSource::Catalog;
            self.add_model(entry);
        }
        if self.selected_model.is_none() {
            if let Some(first) = self.models.first() {
                self.selected_model = Some(first.model_id.clone());
            }
        }
    }

    pub fn remove_model(&mut self, model_id: &str) {
        self.models.retain(|m| m.model_id != model_id);
        self.enabled_models.retain(|m| m != model_id);
        if self.selected_model.as_deref() == Some(model_id) {
            self.selected_model = None;
            self.probed_context = None;
        }
    }

    pub fn discovered_count(&self) -> usize {
        self.discovered_count
    }

    /// 发现结果替换列表（推荐模型保留在末尾，避免用户刚选的模型消失）。
    pub fn apply_discovery(&mut self, found: Vec<ModelEntry>) {
        self.discovered_count = found.len();
        // 上一轮实时结果先清掉（服务端清单可能已变），目录推荐与手填保留
        self.models.retain(|m| m.source != ModelSource::Discovered);
        for mut entry in found {
            entry.source = ModelSource::Discovered;
            self.add_model(entry);
        }
        if self.selected_model.is_none() {
            if let Some(first) = self.models.first() {
                self.selected_model = Some(first.model_id.clone());
            }
        }
    }

    /// 当前选中模型的已知知识。
    pub fn selected_profile(&self) -> Option<&UiModelInfo> {
        let selected = self.selected_model.as_deref()?;
        self.models
            .iter()
            .find(|m| m.model_id == selected)
            .and_then(|m| m.profile.as_ref())
    }

    // ---------- 上下文窗口与证据 ----------

    pub fn context_override_input(&self) -> &str {
        &self.context_override_input
    }

    pub fn set_context_override_input(&mut self, text: impl Into<String>) {
        self.context_override_input = text.into();
    }

    /// 用户覆盖值（非数字或不填 = 不覆盖）。
    pub fn context_override(&self) -> Option<u64> {
        let trimmed = self.context_override_input.trim();
        if trimmed.is_empty() || trimmed == "0" {
            return None;
        }
        trimmed.parse::<u64>().ok()
    }

    /// 目录声明的上下文（来自当前选中模型的已知知识）。
    pub fn context_catalog(&self) -> Option<u64> {
        self.selected_profile()
            .and_then(|p| p.limits.context_window)
    }

    pub fn set_probed_context(&mut self, value: Option<u64>) {
        self.probed_context = value;
    }

    /// 上下文窗口的证据解析（界面那行"探测 / 目录 / 覆盖 / 生效"）。
    pub fn context_evidence(&self) -> ContextWindowEvidence {
        resolve_context_window(
            self.context_catalog(),
            self.probed_context,
            self.context_override(),
        )
    }

    // ---------- 能力与档位（展示我们的模型数据优势） ----------

    /// 当前模型实际可用的思考强度档位（空 = 未知，界面须如实说明）。
    pub fn supported_efforts(&self) -> &[ReasoningEffort] {
        self.selected_profile()
            .map(|p| p.supported_efforts.as_slice())
            .unwrap_or(&[])
    }

    /// 请求档位在该模型上的实际生效档位（就近降级，§21.1）。
    pub fn resolve_effort(
        &self,
        requested: ReasoningEffort,
    ) -> Option<umber_model::effort::EffortResolution> {
        umber_model::effort::nearest(requested, self.supported_efforts())
    }

    // ---------- 校验与导出 ----------

    pub fn validate(&self) -> Vec<&'static str> {
        let mut issues = Vec::new();
        if self.endpoint.trim().is_empty() {
            issues.push("validation.endpoint.required");
        } else if !(self.endpoint.starts_with("http://") || self.endpoint.starts_with("https://")) {
            issues.push("validation.endpoint.scheme");
        }
        if self.needs_key_input() {
            // 允许为空（用户可能先存配置后填 Key），因此只是提示而非阻断
            issues.push("validation.key.empty_hint");
        }
        if self.enabled_models.is_empty() {
            issues.push("validation.model.required");
        }
        issues
    }

    /// 阻断性问题（决定"保存"按钮是否可用）。
    pub fn blocking_issues(&self) -> Vec<&'static str> {
        self.validate()
            .into_iter()
            .filter(|i| *i != "validation.key.empty_hint")
            .collect()
    }

    pub fn is_ready(&self) -> bool {
        self.blocking_issues().is_empty()
    }

    /// 导出为 Core 的 `SettingsDraft`（凭据不入配置，§32）。
    ///
    /// `models` 是勾选启用的完整清单（逗号分隔；模型 ID 不含逗号），
    /// `model` 是展示选中项——宿主拿它做 URL 预览 / 上下文覆盖，二者
    /// 各司其职。老宿主只认 `model`，因此它始终存在（取选中项，
    /// 没有选中项时取第一个勾选项）。
    pub fn to_draft(&self) -> SettingsDraft {
        let mut draft = SettingsDraft::default();
        draft
            .values
            .insert("provider".into(), self.selected_provider.clone());
        draft
            .values
            .insert("protocol".into(), protocol_slug(self.protocol).into());
        draft
            .values
            .insert("endpoint".into(), self.endpoint.clone());
        draft
            .values
            .insert("plan".into(), self.preset().plan_id(self.plan).into());
        if !self.enabled_models.is_empty() {
            draft
                .values
                .insert("models".into(), self.enabled_models.join(","));
        }
        let model = self
            .selected_model
            .clone()
            .or_else(|| self.enabled_models.first().cloned());
        if let Some(model) = model {
            draft.values.insert("model".into(), model);
        }
        if let Some(context) = self.context_override() {
            draft
                .values
                .insert("context_window".into(), context.to_string());
        }
        draft
    }
}

/// 稳定字符串 → 协议（读盘用）。未知字符串返回 `None`（不猜）。
pub fn protocol_from_slug(slug: &str) -> Option<ProtocolKind> {
    match slug.trim().to_lowercase().as_str() {
        "openai_chat" => Some(ProtocolKind::OpenAiChat),
        "openai_responses" => Some(ProtocolKind::OpenAiResponses),
        "anthropic_messages" => Some(ProtocolKind::AnthropicMessages),
        "gemini" => Some(ProtocolKind::Gemini),
        "provider_native" => Some(ProtocolKind::ProviderNative),
        _ => None,
    }
}

/// 协议 → 稳定字符串（写进 draft / 存盘）。
pub fn protocol_slug(protocol: ProtocolKind) -> &'static str {
    match protocol {
        ProtocolKind::OpenAiChat => "openai_chat",
        ProtocolKind::OpenAiResponses => "openai_responses",
        ProtocolKind::AnthropicMessages => "anthropic_messages",
        ProtocolKind::Gemini => "gemini",
        ProtocolKind::ProviderNative => "provider_native",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::UiModelInfo;
    use umber_model::capability::{CapabilityKind, CapabilityStatus};
    use umber_model::model::ModelLimits;

    fn profile_with(context: Option<u64>, efforts: Vec<ReasoningEffort>) -> UiModelInfo {
        UiModelInfo {
            model_id: "m".into(),
            display_name: Some("M".into()),
            provider: None,
            capabilities: vec![(CapabilityKind::ToolCall, CapabilityStatus::Supported)],
            limits: ModelLimits {
                context_window: context,
                max_output_tokens: None,
            },
            pricing: None,
            supported_efforts: efforts,
            evidence: vec![],
        }
    }

    #[test]
    fn selecting_a_provider_brings_out_protocol_and_endpoint_only() {
        let mut state = SettingsState::new();
        state.select_provider("dashscope");
        assert_eq!(
            state.endpoint(),
            "https://dashscope.aliyuncs.com/compatible-mode/v1"
        );
        assert_eq!(state.protocol(), ProtocolKind::OpenAiChat);
        // 关键契约：预置**不得**注入模型名。模型只能来自
        // ① 宿主按厂商查目录 ② 服务 /models 实时拉取 ③ 用户手填。
        assert!(
            state.models().is_empty(),
            "预置不该塞模型名（否则会出现一年前的型号）"
        );
    }

    #[test]
    fn recommendations_from_catalog_are_marked_and_replaceable() {
        let mut state = SettingsState::new();
        state.select_provider("deepseek");
        state.apply_recommendations(vec![
            ModelEntry::with_source("deepseek-v4-pro", None, ModelSource::Catalog),
            ModelEntry::with_source("deepseek-v4-flash", None, ModelSource::Catalog),
        ]);
        assert_eq!(state.models().len(), 2);
        assert!(state
            .models()
            .iter()
            .all(|m| m.source == ModelSource::Catalog));
        // 再写一次：目录来源被替换，不累积
        state.apply_recommendations(vec![ModelEntry::with_source(
            "deepseek-v4-pro",
            None,
            ModelSource::Catalog,
        )]);
        assert_eq!(state.models().len(), 1);
    }

    #[test]
    fn discovery_replaces_only_its_own_entries() {
        let mut state = SettingsState::new();
        state.select_provider("deepseek");
        state.apply_recommendations(vec![ModelEntry::with_source(
            "catalog-model",
            None,
            ModelSource::Catalog,
        )]);
        state.add_model(ModelEntry::with_source(
            "manual-model",
            None,
            ModelSource::Manual,
        ));
        state.apply_discovery(vec![
            ModelEntry::with_source("live-a", None, ModelSource::Discovered),
            ModelEntry::with_source("live-b", None, ModelSource::Discovered),
        ]);
        let ids = |s: &SettingsState| -> Vec<String> {
            s.models().iter().map(|m| m.model_id.clone()).collect()
        };
        assert!(ids(&state).contains(&"live-a".to_string()));
        assert!(
            ids(&state).contains(&"catalog-model".to_string()),
            "目录推荐不该被实时结果清掉"
        );
        assert!(
            ids(&state).contains(&"manual-model".to_string()),
            "手填条目不该被清掉"
        );

        // 再拉一次：只替换实时来源的条目
        state.apply_discovery(vec![ModelEntry::with_source(
            "live-c",
            None,
            ModelSource::Discovered,
        )]);
        assert!(ids(&state).contains(&"live-c".to_string()));
        assert!(
            !ids(&state).contains(&"live-a".to_string()),
            "上一轮实时结果应被替换"
        );
        assert!(ids(&state).contains(&"catalog-model".to_string()));
    }

    #[test]
    fn every_preset_brings_out_a_usable_default() {
        for preset in crate::preset::BUILTIN_PRESETS {
            let mut state = SettingsState::new();
            state.select_provider(preset.id);
            assert_eq!(state.selected_provider_id(), preset.id);
            assert!(!state.available_protocols().is_empty());
            assert_eq!(state.endpoint(), preset.offerings[0].default_endpoint);
            assert!(state.endpoint_is_default());
        }
    }

    #[test]
    fn switching_billing_plan_swaps_endpoints_and_protocols() {
        let mut state = SettingsState::new();
        state.select_provider("zhipu");
        assert_eq!(state.plan_index(), 0);
        assert!(!state.plan_is_subscription());
        assert_eq!(state.endpoint(), "https://open.bigmodel.cn/api/paas/v4");
        assert_eq!(state.available_plans().len(), 2);

        state.set_plan(1);
        assert_eq!(state.plan_index(), 1);
        assert!(state.plan_is_subscription());
        // 端点必须**整体换成套餐端点**——这正是这个开关存在的意义
        assert_eq!(
            state.endpoint(),
            "https://open.bigmodel.cn/api/coding/paas/v4"
        );
        // 可选协议也随套餐变化
        assert!(state
            .available_protocols()
            .contains(&ProtocolKind::OpenAiResponses));

        state.set_plan(0);
        assert_eq!(state.endpoint(), "https://open.bigmodel.cn/api/paas/v4");
        assert!(!state.plan_is_subscription());
    }

    /// 套餐里没有当前协议时必须回退，不能停在"协议 + 端点"不匹配的非法组合上。
    #[test]
    fn switching_to_a_plan_without_the_current_protocol_falls_back() {
        let mut state = SettingsState::new();
        state.select_provider("telecom");
        state.set_protocol(ProtocolKind::AnthropicMessages);
        assert_eq!(state.protocol(), ProtocolKind::AnthropicMessages);
        // 星辰编程 Token Plan 只提供 OpenAI 面
        state.set_plan(1);
        assert_eq!(state.protocol(), ProtocolKind::OpenAiChat);
        assert_eq!(state.endpoint(), "https://ai.ctaigw.cn/coding/v1");
    }

    /// 换厂商必须回到按量：订阅套餐**不能被自动选中**（否则用户会在不知情下用到
    /// 订阅端点，甚至产生额外费用）。
    #[test]
    fn selecting_a_vendor_resets_the_billing_plan() {
        let mut state = SettingsState::new();
        state.select_provider("zhipu");
        state.set_plan(1);
        state.select_provider("deepseek");
        assert_eq!(state.plan_index(), 0);
        assert!(!state.plan_is_subscription());
        // 没有订阅套餐的厂商只有一种计费方式
        assert_eq!(state.available_plans().len(), 1);
    }

    #[test]
    fn switching_protocol_brings_out_that_protocols_endpoint() {
        let mut state = SettingsState::new();
        state.select_provider("deepseek");
        assert_eq!(state.endpoint(), "https://api.deepseek.com");
        state.set_protocol(ProtocolKind::OpenAiResponses);
        assert_eq!(state.endpoint(), "https://api.deepseek.com");
        state.set_protocol(ProtocolKind::AnthropicMessages);
        assert_eq!(state.endpoint(), "https://api.deepseek.com/anthropic");
    }

    #[test]
    fn manual_endpoint_is_preserved_and_resettable() {
        let mut state = SettingsState::new();
        state.select_provider("openai");
        state.set_endpoint("https://my-relay.example/v1");
        state.set_protocol(ProtocolKind::OpenAiResponses);
        assert_eq!(state.endpoint(), "https://my-relay.example/v1");
        assert!(!state.endpoint_is_default());
        state.reset_endpoint();
        assert_eq!(state.endpoint(), "https://api.openai.com/v1");
    }

    #[test]
    fn unsupported_protocol_is_ignored() {
        let mut state = SettingsState::new();
        // Mistral 的预置只声明了 OpenAI 兼容（官方文档未记载 Responses /
        // Anthropic 兼容面）：切到它没有的协议必须被忽略，而不是留一个并不
        // 存在的端点当默认值。
        state.select_provider("mistral");
        state.set_protocol(ProtocolKind::AnthropicMessages);
        assert_eq!(state.protocol(), ProtocolKind::OpenAiChat);
    }

    #[test]
    fn local_providers_are_keyless_and_have_no_key_requirement() {
        let mut state = SettingsState::new();
        state.select_provider("ollama");
        assert!(state.keyless());
        state.set_model_enabled("qwen3:8b", true);
        // 免密服务不需要 Key 即可就绪
        assert!(state.is_ready(), "本地部署不该因缺 Key 被拦");
    }

    #[test]
    fn cloud_provider_reports_missing_key_as_hint_not_blocker() {
        let mut state = SettingsState::new();
        state.select_provider("deepseek");
        state.set_model_enabled("deepseek-chat", true);
        assert!(state.validate().contains(&"validation.key.empty_hint"));
        assert!(state.is_ready(), "先存配置后填 Key 应被允许");
    }

    /// 核心行为：勾选 = 启用（进保存清单），选中 = 看知识。两者独立，
    /// 保存的是勾选清单而不是"选中的那一个"。
    #[test]
    fn enabled_models_are_saved_not_just_the_selection() {
        let mut state = SettingsState::new();
        state.select_provider("deepseek");
        state.apply_recommendations(vec![
            ModelEntry::with_source("deepseek-v4-flash", None, ModelSource::Catalog),
            ModelEntry::with_source("deepseek-v4-pro", None, ModelSource::Catalog),
            ModelEntry::with_source("deepseek-v4.1-flash", None, ModelSource::Catalog),
        ]);
        // 用户勾选两个（比如 Flash 和 V4 Pro），不是全部
        state.set_model_enabled("deepseek-v4-flash", true);
        state.set_model_enabled("deepseek-v4-pro", true);
        assert_eq!(
            state.enabled_models(),
            ["deepseek-v4-flash", "deepseek-v4-pro"]
        );

        // 点击第三行只是查看知识，不改变勾选清单
        state.select_model("deepseek-v4.1-flash");
        let draft = state.to_draft();
        assert_eq!(
            draft.values.get("models").map(String::as_str),
            Some("deepseek-v4-flash,deepseek-v4-pro")
        );
        // `model` 仍是展示选中项（URL 预览 / 上下文覆盖用）
        assert_eq!(
            draft.values.get("model").map(String::as_str),
            Some("deepseek-v4.1-flash")
        );

        // 取消勾选一个，清单立刻变短
        state.set_model_enabled("deepseek-v4-flash", false);
        assert_eq!(state.enabled_models(), ["deepseek-v4-pro"]);
    }

    /// 一个都没勾选 = 配置不完整，不许保存（有几百个模型的中转站
    /// 不能默认全选，用户必须显式挑）。
    #[test]
    fn saving_is_blocked_until_at_least_one_model_is_enabled() {
        let mut state = SettingsState::new();
        state.select_provider("deepseek");
        state.apply_recommendations(vec![ModelEntry::with_source(
            "deepseek-v4-pro",
            None,
            ModelSource::Catalog,
        )]);
        // 推荐列表里有模型、有选中项，但一个都没勾选 → 阻断
        assert!(state.selected_model().is_some());
        assert!(state
            .blocking_issues()
            .contains(&"validation.model.required"));
        assert!(!state.is_ready());

        state.set_model_enabled("deepseek-v4-pro", true);
        assert!(state.is_ready());
    }

    /// 勾选一个列表里没有的 ID（恢复旧配置 / 宿主直填）：要补出行，
    /// 否则用户勾了却看不见。
    #[test]
    fn enabling_an_unknown_id_adds_a_row() {
        let mut state = SettingsState::new();
        state.select_provider("deepseek");
        state.set_model_enabled("hand-typed-model", true);
        assert!(state
            .models()
            .iter()
            .any(|m| m.model_id == "hand-typed-model"));
        assert_eq!(state.selected_model(), Some("hand-typed-model"));
        // 再勾一次不产生重复
        state.set_model_enabled("hand-typed-model", true);
        assert_eq!(state.enabled_models().len(), 1);
    }

    #[test]
    fn context_evidence_prefers_user_override_and_flags_conflict() {
        // 参考产品那行：自动探测 256,000 · 覆盖 1,024,000 · 生效 1,024,000
        let evidence = resolve_context_window(Some(256_000), Some(256_000), Some(1_024_000));
        assert_eq!(evidence.effective, Some(1_024_000));
        assert_eq!(evidence.source, Some("user"));
        assert!(evidence.conflict, "覆盖了别的来源必须能看出来");
        assert_eq!(evidence.probed, Some(256_000));
    }

    #[test]
    fn context_evidence_uses_catalog_when_no_override() {
        let evidence = resolve_context_window(Some(128_000), Some(128_000), None);
        assert_eq!(evidence.effective, Some(128_000));
        assert_eq!(evidence.source, Some("catalog"));
        assert!(!evidence.conflict, "一致就不该报冲突");
    }

    #[test]
    fn context_evidence_without_catalog_falls_back_to_probe() {
        let evidence = resolve_context_window(None, Some(64_000), None);
        assert_eq!(evidence.effective, Some(64_000));
        assert_eq!(evidence.source, Some("probe"));
    }

    #[test]
    fn context_evidence_empty_when_nothing_known() {
        let evidence = resolve_context_window(None, None, None);
        assert_eq!(evidence.effective, None);
        assert!(!evidence.has_any());
    }

    #[test]
    fn state_context_evidence_combines_profile_probe_and_input() {
        let mut state = SettingsState::new();
        state.select_provider("deepseek");
        state.select_model("deepseek-chat");
        state.add_model(ModelEntry::new(
            "deepseek-chat",
            Some(profile_with(Some(64_000), vec![])),
        ));
        state.set_probed_context(Some(65_536));
        state.set_context_override_input("131072");

        let evidence = state.context_evidence();
        assert_eq!(evidence.catalog, Some(64_000));
        assert_eq!(evidence.probed, Some(65_536));
        assert_eq!(evidence.overridden, Some(131_072));
        assert_eq!(evidence.effective, Some(131_072));
        assert!(evidence.conflict);
    }

    #[test]
    fn override_input_zero_or_garbage_means_no_override() {
        let mut state = SettingsState::new();
        state.set_context_override_input("0");
        assert_eq!(state.context_override(), None);
        state.set_context_override_input("");
        assert_eq!(state.context_override(), None);
        state.set_context_override_input("abc");
        assert_eq!(state.context_override(), None);
        state.set_context_override_input(" 8192 ");
        assert_eq!(state.context_override(), Some(8_192));
    }

    #[test]
    fn supported_efforts_are_unknown_when_no_data() {
        let mut state = SettingsState::new();
        state.select_provider("deepseek");
        state.select_model("deepseek-chat");
        assert!(state.supported_efforts().is_empty());
        // 未知 → 不做本地降级
        assert!(state.resolve_effort(ReasoningEffort::High).is_none());
    }

    #[test]
    fn supported_efforts_drive_nearest_downgrade() {
        let mut state = SettingsState::new();
        state.select_provider("deepseek");
        state.select_model("deepseek-chat");
        state.add_model(ModelEntry::new(
            "deepseek-chat",
            Some(profile_with(
                Some(64_000),
                vec![ReasoningEffort::Low, ReasoningEffort::High],
            )),
        ));
        let resolved = state.resolve_effort(ReasoningEffort::Medium).unwrap();
        assert_eq!(resolved.effective, ReasoningEffort::Low);
        assert!(resolved.downgraded);
    }

    #[test]
    fn switching_provider_clears_previous_models() {
        let mut state = SettingsState::new();
        state.select_provider("openai");
        state.apply_recommendations(vec![ModelEntry::with_source(
            "gpt-4o-mini",
            None,
            ModelSource::Catalog,
        )]);
        state.set_model_enabled("gpt-4o-mini", true);
        assert!(!state.models().is_empty());
        state.select_provider("anthropic");
        // 换厂商后上家的模型必须清空（协议/端点/凭据都变了）
        assert!(state.models().is_empty(), "换厂商应清空模型列表");
        assert_eq!(state.selected_model(), None);
        assert!(state.enabled_models().is_empty(), "换厂商也应清空勾选清单");
    }

    #[test]
    fn discovery_keeps_recommendations_and_adds_found_models() {
        let mut state = SettingsState::new();
        state.select_provider("deepseek");
        let before = state.models().len();
        state.apply_discovery(vec![
            ModelEntry::new(
                "deepseek-v4-flash",
                Some(profile_with(Some(1_048_576), vec![])),
            ),
            ModelEntry::new("deepseek-v4-pro", None),
        ]);
        assert!(state.models().len() > before);
        assert_eq!(state.discovered_count(), 2);
        // 发现后自动选中第一个可用模型
        assert!(state.selected_model().is_some());
    }

    #[test]
    fn removing_a_model_clears_selection_and_enabled_list() {
        let mut state = SettingsState::new();
        state.select_provider("deepseek");
        state.set_model_enabled("deepseek-chat", true);
        state.set_model_enabled("deepseek-v4-pro", true);
        state.remove_model("deepseek-chat");
        assert_eq!(state.selected_model(), None);
        // 被删的模型同时离开勾选清单；另一个勾选不受影响
        assert_eq!(state.enabled_models(), ["deepseek-v4-pro"]);
        state.remove_model("deepseek-v4-pro");
        assert!(state.validate().contains(&"validation.model.required"));
    }

    #[test]
    fn search_filters_providers() {
        let mut state = SettingsState::new();
        state.search = "silicon".into();
        let found = state.filtered_presets(|p| p.id.to_string());
        assert!(found.iter().any(|p| p.id == "siliconflow"));
        assert!(found.len() < crate::preset::BUILTIN_PRESETS.len());

        // 本地化名称搜索（中文）
        state.search = "智谱".into();
        let found = state.filtered_presets(|p| {
            if p.id == "zhipu" {
                "智谱 GLM".to_string()
            } else {
                p.id.to_string()
            }
        });
        assert!(found.iter().any(|p| p.id == "zhipu"));
    }

    #[test]
    fn grouping_preserves_category_order() {
        let state = SettingsState::new();
        let groups = state.grouped(|p| p.id.to_string());
        let categories: Vec<ProviderCategory> = groups.iter().map(|(c, _)| *c).collect();
        assert_eq!(
            categories,
            vec![
                ProviderCategory::China,
                ProviderCategory::Official,
                ProviderCategory::Gateway,
                ProviderCategory::Local,
                ProviderCategory::Custom
            ],
            "国内厂商必须排在最前"
        );
    }

    #[test]
    fn draft_carries_no_secret() {
        let mut state = SettingsState::new();
        state.select_provider("deepseek");
        state.set_api_key("sk-MUST-NOT-LEAK");
        state.set_model_enabled("deepseek-chat", true);
        let draft = state.to_draft();
        let serialized = serde_json::to_string(&draft).unwrap();
        assert!(!serialized.contains("MUST-NOT-LEAK"));
        assert!(!draft.values.contains_key("api_key"));
        // 勾选清单随 draft 走（宿主靠它落多条部署）
        assert_eq!(
            draft.values.get("models").map(String::as_str),
            Some("deepseek-chat")
        );
    }

    #[test]
    fn restore_brings_back_a_saved_configuration() {
        let mut state = SettingsState::new();
        state.restore(&crate::backend::SavedSettings {
            provider: "zhipu".into(),
            protocol: "openai_chat".into(),
            endpoint: "https://my-gateway.example/v1".into(),
            models: vec!["glm-4.6".into(), "glm-5.3".into()],
            model_id: Some("glm-4.6".into()),
            plan: None,
            context_window: Some(200_000),
            has_api_key: true,
        });
        assert_eq!(state.selected_provider_id(), "zhipu");
        assert_eq!(state.endpoint(), "https://my-gateway.example/v1");
        // 清单里两个都勾着，展示选中项是保存时选中的那个
        assert_eq!(state.enabled_models(), ["glm-4.6", "glm-5.3"]);
        assert_eq!(state.selected_model(), Some("glm-4.6"));
        assert_eq!(state.context_override_input(), "200000");
        assert!(state.has_saved_key());
        // 已保存密钥 → 不再要求用户重新填写
        assert!(!state.needs_key_input());
    }

    /// 旧版配置只有一个 model_id：恢复成单条勾选清单，不能丢。
    #[test]
    fn restore_of_legacy_settings_enables_the_single_saved_model() {
        let mut state = SettingsState::new();
        state.restore(&crate::backend::SavedSettings {
            provider: "deepseek".into(),
            protocol: "openai_chat".into(),
            endpoint: "https://api.deepseek.com".into(),
            models: Vec::new(),
            model_id: Some("deepseek-chat".into()),
            plan: None,
            context_window: None,
            has_api_key: false,
        });
        assert_eq!(state.enabled_models(), ["deepseek-chat"]);
        assert_eq!(state.selected_model(), Some("deepseek-chat"));
        assert!(state.is_ready());
    }

    #[test]
    fn restore_ignores_unknown_provider_and_protocol_without_failing() {
        // 配置文件可能来自旧版本：能恢复多少恢复多少，不报错
        let mut state = SettingsState::new();
        let before = state.selected_provider_id().to_string();
        state.restore(&crate::backend::SavedSettings {
            provider: "provider-that-was-removed".into(),
            protocol: "protocol-that-never-existed".into(),
            endpoint: String::new(),
            models: Vec::new(),
            model_id: None,
            plan: None,
            context_window: None,
            has_api_key: false,
        });
        assert_eq!(state.selected_provider_id(), before, "未知 provider 应忽略");
        assert!(state.selected_model().is_none());
    }

    /// 回归：计费方式（订阅套餐）必须随配置一起恢复，而不是重启后回到按量。
    #[test]
    fn restore_brings_back_the_saved_billing_plan() {
        let mut state = SettingsState::new();
        state.select_provider("zhipu");
        state.set_plan(1);
        assert!(state.plan_is_subscription());
        let plan_id = state.preset().plan_id(state.plan_index()).to_string();
        let draft = state.to_draft();
        assert_eq!(
            draft.values.get("plan").map(String::as_str),
            Some(plan_id.as_str())
        );

        let mut restored = SettingsState::new();
        restored.restore(&crate::backend::SavedSettings {
            provider: "zhipu".into(),
            protocol: "openai_chat".into(),
            endpoint: state.endpoint().to_string(),
            models: vec!["glm-5.4".into()],
            model_id: Some("glm-5.4".into()),
            plan: Some(plan_id),
            context_window: None,
            has_api_key: false,
        });
        assert_eq!(restored.plan_index(), 1, "计费方式应恢复到订阅套餐");
        assert!(restored.plan_is_subscription());
        assert_eq!(restored.enabled_models(), ["glm-5.4"]);
    }

    #[test]
    fn mark_key_saved_clears_the_secret_from_ui_state() {
        let mut state = SettingsState::new();
        state.select_provider("deepseek");
        state.set_api_key("sk-SHOULD-NOT-STAY");
        state.mark_key_saved();
        assert!(state.has_saved_key());
        assert_eq!(state.api_key(), "", "保存后密钥不该留在界面状态里");
        assert!(!state.needs_key_input());
    }

    #[test]
    fn protocol_slug_round_trips() {
        for protocol in [
            ProtocolKind::OpenAiChat,
            ProtocolKind::OpenAiResponses,
            ProtocolKind::AnthropicMessages,
            ProtocolKind::Gemini,
        ] {
            assert_eq!(protocol_from_slug(protocol_slug(protocol)), Some(protocol));
        }
        assert_eq!(protocol_from_slug("nonsense"), None);
    }

    #[test]
    fn protocol_slug_matches_adapter_names() {
        assert_eq!(protocol_slug(ProtocolKind::OpenAiChat), "openai_chat");
        assert_eq!(
            protocol_slug(ProtocolKind::AnthropicMessages),
            "anthropic_messages"
        );
        assert_eq!(protocol_slug(ProtocolKind::Gemini), "gemini");
    }

    /// 回归：换厂商必须清掉上家的密钥与"已保存"状态，否则 A 的密钥会发给 B。
    #[test]
    fn switching_provider_clears_the_previous_key() {
        let mut state = SettingsState::new();
        state.select_provider("deepseek");
        state.set_api_key("sk-deepseek-secret");
        state.set_has_saved_key(true);
        state.select_provider("openai");
        assert_eq!(state.api_key(), "");
        assert!(!state.has_saved_key());
        assert!(state.needs_key_input());
    }

    /// 回归：切计费方式（按量 ↔ 订阅）同样清掉密钥与上下文覆盖。
    #[test]
    fn switching_plan_clears_key_and_context_override() {
        let mut state = SettingsState::new();
        state.select_provider("zhipu");
        state.set_api_key("sk-payg");
        state.set_has_saved_key(true);
        state.set_context_override_input("128000");
        state.set_plan(1);
        assert_eq!(state.api_key(), "");
        assert!(!state.has_saved_key());
        assert_eq!(state.context_override_input(), "");
    }
}
