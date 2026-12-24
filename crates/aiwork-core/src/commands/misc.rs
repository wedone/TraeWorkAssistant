use serde::{Deserialize, Serialize};

use crate::jwt;
use crate::models::Settings;
use crate::state::AppState;

// ---------------- JWT 解析 ----------------

#[derive(Serialize)]
pub struct JwtParseResult {
    pub user_id: Option<String>,
    pub exp_hours: Option<f64>,
    pub exp_timestamp: Option<i64>,
    pub status: String,
}

pub fn jwt_parse(jwt: String) -> JwtParseResult {
    let info = jwt::parse(&jwt);
    let status = jwt::status_of(info.exp_hours).to_string();
    JwtParseResult {
        user_id: info.user_id,
        exp_hours: info.exp_hours,
        exp_timestamp: info.exp_timestamp,
        status,
    }
}

// ---------------- 日志 ----------------

#[derive(Deserialize)]
pub struct LogsOpts {
    #[serde(default)]
    pub log_type: Option<String>,
    #[serde(default)]
    pub date: Option<String>,
    #[serde(default)]
    pub keyword: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Serialize)]
pub struct LogLine {
    pub time: String,
    pub log_type: String,
    pub message: String,
}

pub fn logs_query(state: &AppState, opts: LogsOpts) -> Vec<LogLine> {
    let files = [
        ("proxy", "proxy.log"),
        ("checkin", "checkin.log"),
        ("switch", "switcher.log"),
        ("app", "app.log"),
    ];
    let mut out = Vec::new();
    for (t, fname) in files {
        if let Some(ref want) = opts.log_type {
            if want != "all" && want != t {
                continue;
            }
        }
        let p = state.path("logs").join(fname);
        if let Ok(bytes) = std::fs::read(&p) {
            let content = String::from_utf8_lossy(&bytes);
            for raw in content.lines() {
                let (time, msg) = split_time(raw);
                if let Some(ref date) = opts.date {
                    if !time.starts_with(date) {
                        continue;
                    }
                }
                if let Some(kw) = &opts.keyword {
                    if !msg.contains(kw) && !time.contains(kw) {
                        continue;
                    }
                }
                out.push(LogLine {
                    time,
                    log_type: t.to_string(),
                    message: msg,
                });
            }
        }
    }
    out.sort_by(|a, b| b.time.cmp(&a.time));
    let limit = opts.limit.unwrap_or(500);
    out.into_iter().take(limit).collect()
}

fn split_time(raw: &str) -> (String, String) {
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    if raw.starts_with('[') {
        if let Some(end) = raw.find("] ") {
            let time = raw[1..end].to_string();
            return (time, raw[end + 2..].to_string());
        }
    }
    ("".to_string(), raw.to_string())
}

/// 清理指定类型日志文件（proxy/checkin/switch/app；all 为全清）。
/// 各写入方均为「每次追加时重新打开」，删除后文件按需自动重建，无需特殊处理。
/// 返回实际删除的文件数。
pub fn logs_clear(state: &AppState, log_type: String) -> Result<u32, String> {
    let files = [
        ("proxy", "proxy.log"),
        ("checkin", "checkin.log"),
        ("switch", "switcher.log"),
        ("app", "app.log"),
    ];
    let mut removed = 0u32;
    for (t, fname) in files {
        if log_type != "all" && log_type != t {
            continue;
        }
        let p = state.path("logs").join(fname);
        match std::fs::remove_file(&p) {
            Ok(()) => removed += 1,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("删除 {fname} 失败: {e}")),
        }
    }
    crate::fs_utils::app_log(
        &state.data_dir,
        &format!("已清理日志: {log_type}（删除 {removed} 个文件）"),
    );
    Ok(removed)
}

// ---------------- 设置 ----------------

/// 待取启动通知（一次性）：后端启动期产生的用户可见消息（如分组统一迁移结果）
/// 落 kv("startup_notice")，前端 init 拉取 toast 展示后即删——通知不会因
/// 「事件先于监听注册发出」而丢失，也不会重复弹出。
pub fn startup_notice_take(state: &AppState) -> Option<String> {
    let store = crate::store::db(&state.data_dir);
    let msg: Option<String> = store.kv_get("startup_notice");
    if msg.is_some() {
        let _ = store.kv_delete("startup_notice");
    }
    msg
}

pub fn settings_get(state: &AppState) -> Settings {
    state.settings()
}

pub fn settings_set(state: &AppState, patch: serde_json::Value) -> Result<(), String> {
    // SQLite 化（P2）：app_settings 入 kv 文档（patch 合并语义不变）；
    // 原子读-改-写（移植 main d04de4fc 审查修复）：两段式 kv_get→kv_set 之间
    // 他方写入会被旧快照整体覆盖丢键，读改写改走 kv_update 同一连接锁区完成；
    // 校验 Err 整体放弃写回（语义同先校验后写）
    let store = crate::store::db(&state.data_dir);
    store.kv_update("app_settings", |current| {
        if let (Some(current_obj), Some(patch_obj)) =
            (current.as_object_mut(), patch.as_object())
        {
            for (k, v) in patch_obj {
                // C4：app_order 元素合法性校验——合法键走 models::is_valid_app_key 单一来源
                // （与 state.rs 读取侧归一同谓词），任意字符串不得入库；非法元素剔除 +
                // HashSet 全量去重保序（对齐读取侧，Vec::dedup 只去相邻重复）；
                // 非数组形态不写入（防破坏 Vec<String> 反序列化）
                if k == "app_order" {
                    let Some(arr) = v.as_array() else {
                        continue;
                    };
                    let mut seen = std::collections::HashSet::new();
                    let cleaned: Vec<serde_json::Value> = arr
                        .iter()
                        .filter_map(|x| x.as_str())
                        .filter(|s| crate::models::is_valid_app_key(s))
                        .filter(|s| seen.insert(*s))
                        .map(|s| serde_json::Value::String(s.to_string()))
                        .collect();
                    current_obj.insert(k.clone(), serde_json::Value::Array(cleaned));
                    continue;
                }
                current_obj.insert(k.clone(), v.clone());
            }
        }
        Ok::<_, String>(true)
    })
}

// ==================== Trae cloud_agent BASE_KEY（issue #277，Web-only 适配） ====================
// 桌面版从本机 Trae 客户端 harness.dll 自动扫描候选 key；Web/Docker 版无本地客户端，
// 裁掉本地扫描：仅保留 手动录入 > 环境变量 TRAE_AGENT_BASE_KEY > 后端落盘槽
// （trae_agent_base_key_auto）> 探针验证缓存 > 内置参考 key 兜底（仅上游要求加密时）。

/// 探针结果（前端 TraeAgentKeyStatus.probe_result 形态）
#[derive(Serialize)]
pub struct ProbeOutcome {
    pub ok: bool,
    /// true = 探针不适用（当前为明文默认态，非失败态）；恒写
    pub not_applicable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// BASE_KEY 解析状态（环境配置页输入框 + 来源徽标 + 探针结果）
#[derive(Serialize)]
pub struct TraeAgentKeyStatus {
    pub manual_set: bool,
    pub env_set: bool,
    /// 后端落盘槽（trae_agent_base_key_auto）中的 key（仅展示参考，不在此页编辑）
    pub auto_key: Option<String>,
    /// 本地客户端扫描候选数：Web 版恒 0
    pub auto_candidates: usize,
    /// 本地 Trae 客户端 exe 是否定位成功：Web 版恒 false
    pub exe_found: bool,
    /// 当前生效来源：manual | env | auto | builtin | plaintext
    pub resolved_source: String,
    pub resolved_key_masked: String,
    pub resolved_valid: bool,
    pub manual_invalid: bool,
    pub probe_result: Option<ProbeOutcome>,
    pub guidance: Option<String>,
}

/// auto 级命中值为内置参考常量时报 "builtin"（hex 比对基于归一化裸小写形态）
fn builtin_or_auto(normalized_hex: &str) -> &'static str {
    use crate::api_server::trae_agent as ta;
    if normalized_hex == ta::DEFAULT_BASE_KEY_HEX {
        "builtin"
    } else {
        ta::KeySource::Auto.as_str()
    }
}

/// 组装状态（status / probe 共用）：手动 > 环境变量 > 落盘槽 > 探针验证缓存 >
/// 上游要求加密时内置参考 key 兜底；全部未配置 = 明文默认态。status 快路径无网络。
pub fn trae_agent_key_status_impl(state: &AppState) -> TraeAgentKeyStatus {
    use crate::api_server::trae_agent as ta;
    let settings = state.settings();
    let manual = settings
        .trae_agent_base_key
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let manual_invalid = manual
        .as_ref()
        .map(|s| ta::parse_key_hex(s).is_none())
        .unwrap_or(false);
    let env_key = std::env::var(ta::BASE_KEY_ENV).ok();
    let env_set = env_key.as_ref().map(|s| !s.trim().is_empty()).unwrap_or(false);
    let auto_field = settings
        .trae_agent_base_key_auto
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let mut resolved_source = "plaintext";
    let mut resolved_valid = false;
    let mut resolved_hex = String::new();
    if let Some(m) = &manual {
        if let Some(k) = ta::parse_key_hex(m) {
            resolved_source = ta::KeySource::Manual.as_str();
            resolved_valid = true;
            resolved_hex = k.iter().map(|b| format!("{b:02x}")).collect();
        }
    }
    if !resolved_valid {
        if let Some(e) = &env_key {
            if let Some(k) = ta::parse_key_hex(e) {
                resolved_source = ta::KeySource::Env.as_str();
                resolved_valid = true;
                resolved_hex = k.iter().map(|b| format!("{b:02x}")).collect();
            }
        }
    }
    if !resolved_valid {
        if let Some(a) = &auto_field {
            if let Some(k) = ta::parse_key_hex(a) {
                resolved_valid = true;
                resolved_hex = k.iter().map(|b| format!("{b:02x}")).collect();
                resolved_source = builtin_or_auto(&resolved_hex);
            }
        }
    }
    if !resolved_valid {
        if let Some(a) = ta::auto_key_cached() {
            if let Some(k) = ta::parse_key_hex(&a) {
                resolved_valid = true;
                resolved_hex = k.iter().map(|b| format!("{b:02x}")).collect();
                resolved_source = builtin_or_auto(&resolved_hex);
            }
        }
    }
    // 传输层加密 key 瀑布末级会用内置参考 key 兜底（仅上游已确认要求加密后生效）：
    // status 快路径读静态态对齐口径，避免「UI 报明文而传输层加密」矛盾
    if !resolved_valid && ta::encryption_required() {
        resolved_source = "builtin";
        resolved_valid = true;
        resolved_hex = ta::DEFAULT_BASE_KEY_HEX.to_string();
    }

    let guidance = if resolved_source == "plaintext" {
        Some(format!(
            "{}若上游要求加密，将自动使用内置参考 key 兜底。",
            ta::BASE_KEY_GUIDANCE
        ))
    } else if resolved_source == "builtin" {
        Some(
            "上游已要求加密，正使用内置参考 key（社区公开常量）兜底，建议手动录入 BASE_KEY 或设置环境变量 TRAE_AGENT_BASE_KEY"
                .to_string(),
        )
    } else {
        None
    };

    TraeAgentKeyStatus {
        manual_set: manual.is_some(),
        env_set,
        // 后端维护的落盘槽值（脏值/内置公开常量不回填）
        auto_key: auto_field.filter(|s| {
            ta::parse_key_hex(s).is_some()
                && !s.trim().eq_ignore_ascii_case(ta::DEFAULT_BASE_KEY_HEX)
        }),
        auto_candidates: 0,
        exe_found: false,
        resolved_source: resolved_source.to_string(),
        resolved_key_masked: ta::key_masked(&resolved_hex),
        resolved_valid,
        manual_invalid,
        probe_result: None,
        guidance,
    }
}

/// BASE_KEY 解析状态查询（快路径，无网络）
pub fn trae_agent_base_key_status(state: &AppState) -> TraeAgentKeyStatus {
    trae_agent_key_status_impl(state)
}

/// 取池内首个带 JWT + uid 的 Trae 账号作为探针身份（走 vault 回填）
fn probe_account(state: &AppState) -> Option<(String, String)> {
    let accounts = crate::vault::load_accounts(state);
    accounts
        .accounts
        .iter()
        .find(|a| {
            !a.jwt.trim().is_empty()
                && a.user_id
                    .as_deref()
                    .map(|u| !u.trim().is_empty())
                    .unwrap_or(false)
        })
        .map(|a| (a.jwt.clone(), a.user_id.clone().unwrap_or_default()))
}

/// BASE_KEY 真实性探针（有网络，零积分，经 create_agent_task 加密层校验）
pub fn trae_agent_base_key_probe_impl(state: &AppState) -> TraeAgentKeyStatus {
    use crate::api_server::trae_agent as ta;
    let mut st = trae_agent_key_status_impl(state);
    let settings = state.settings();
    let manual = settings
        .trae_agent_base_key
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .and_then(|s| ta::parse_key_hex(&s));
    let env_key = std::env::var(ta::BASE_KEY_ENV)
        .ok()
        .and_then(|s| ta::parse_key_hex(&s));
    let auto_field = settings
        .trae_agent_base_key_auto
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .and_then(|s| ta::parse_key_hex(&s));
    let cached = ta::auto_key_cached().and_then(|s| ta::parse_key_hex(&s));
    let explicit = manual.or(env_key).or(auto_field).or(cached);

    let key = match explicit {
        Some(k) => k,
        None => {
            // 无任何显式 key：明文默认态探针不适用；上游已要求加密时探内置参考 key
            if !ta::encryption_required() {
                let msg = if st.manual_invalid {
                    "手动录入格式非法，已回退下一级；无其余可用来源，当前走明文通道，无需探针。修正录入或配置有效 key 后可再探针验证加密通道".to_string()
                } else {
                    "当前为明文通道（未配置 BASE_KEY），无需探针。配置 key 后可再探针验证加密通道".to_string()
                };
                st.probe_result = Some(ProbeOutcome {
                    ok: false,
                    not_applicable: true,
                    message: Some(msg),
                });
                return st;
            }
            match ta::parse_key_hex(ta::DEFAULT_BASE_KEY_HEX) {
                Some(k) => k,
                None => {
                    st.probe_result = Some(ProbeOutcome {
                        ok: false,
                        not_applicable: false,
                        message: Some("内置参考 key 解析失败".to_string()),
                    });
                    return st;
                }
            }
        }
    };

    let Some((jwt, uid)) = probe_account(state) else {
        st.probe_result = Some(ProbeOutcome {
            ok: false,
            not_applicable: false,
            message: Some("池内暂无 Trae 账号，无法探针（先导入账号）".to_string()),
        });
        return st;
    };
    let device_id = crate::commands::accounts::derive_device(&uid).device_id;
    let machine_id = crate::api_server::pool::seeded_hex(64, &uid, "mach");
    let res = ta::probe_key(&jwt, &uid, &device_id, &machine_id, &key);
    let key_hex: String = key.iter().map(|b| format!("{b:02x}")).collect();
    if res.is_ok() {
        ta::note_encryption_success(&key_hex);
        if !st.resolved_valid {
            st.resolved_source = builtin_or_auto(&key_hex).to_string();
            st.resolved_valid = true;
            st.resolved_key_masked = ta::key_masked(&key_hex);
            st.guidance = None;
        }
        st.probe_result = Some(ProbeOutcome {
            ok: true,
            not_applicable: false,
            message: None,
        });
    } else {
        st.probe_result = Some(ProbeOutcome {
            ok: false,
            not_applicable: false,
            message: res.err(),
        });
    }
    st
}
