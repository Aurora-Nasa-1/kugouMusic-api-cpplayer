//! 酷狗概念版每日自动领 VIP（`youth` 听歌领会员 + `OP_DAILYSIGNIN` 适配）。
//!
//! - 通过 `packaging/manifest.json` 的 `settingsSchema`（`auto_daily_vip`）控制自动执行。
//! - 按 `userid` + 北京时间日期（UTC+8 `YYYY-MM-DD`）持久化至 `device::data_dir()`，
//!   每日最多成功领取一次；瞬态失败带进程内冷却时间（15 分钟），避免频繁请求上游。
//! - 全部网络调用在当前调用线程同步完成，不遗留后台游离线程，兼容 C ABI `FreeLibrary`。

use crate::cache::now_epoch_secs;
use crate::modules::{youth, Ctx};
use crate::sdk::convert;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

const RETRY_COOLDOWN_SECS: i64 = 15 * 60;
const BEIJING_OFFSET_SECS: i64 = 8 * 3600;

#[derive(Debug, Clone, Default)]
struct AttemptState {
    last_claimed_date: Option<String>,
    last_attempt_date: Option<String>,
    last_attempt_ts: i64,
}

static ATTEMPT_CACHE: OnceLock<Mutex<HashMap<String, AttemptState>>> = OnceLock::new();

fn attempt_cache() -> &'static Mutex<HashMap<String, AttemptState>> {
    ATTEMPT_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimOutcome {
    pub success: bool,
    pub already_claimed: bool,
    pub date: String,
}

/// 解析 `settingsJson` 中的 `auto_daily_vip` 开关，缺省为 `true`（与 `manifest.json` 一致）。
pub fn auto_daily_vip_enabled(settings_json: Option<&str>) -> bool {
    let Some(raw) = settings_json.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(raw) else {
        return true;
    };
    let Some(val) = map.get("auto_daily_vip") else {
        return true;
    };
    match val {
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_i64() != Some(0),
        Value::String(s) => !matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "false" | "0" | "no" | "off"
        ),
        _ => true,
    }
}

/// 将 Unix 秒时间戳转换为北京时间（UTC+8）日期 `YYYY-MM-DD`。
pub fn beijing_date_from_epoch_secs(epoch_secs: i64) -> String {
    let days = (epoch_secs + BEIJING_OFFSET_SECS).div_euclid(86_400);
    // Howard Hinnant civil-from-days algorithm
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    format!("{year:04}-{m:02}-{d:02}")
}

fn sanitize_uid(uid: &str) -> Option<String> {
    let trimmed = uid.trim();
    if trimmed.is_empty()
        || trimmed == "0"
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return None;
    }
    Some(trimmed.to_string())
}

fn state_file_path(dir: &std::path::Path, uid: &str) -> PathBuf {
    dir.join(format!("vip_checkin_{uid}.json"))
}

fn load_persisted_state(dir: &std::path::Path, uid: &str) -> AttemptState {
    let path = state_file_path(dir, uid);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return AttemptState::default();
    };
    let Ok(val) = serde_json::from_str::<Value>(&text) else {
        return AttemptState::default();
    };
    AttemptState {
        last_claimed_date: val
            .get("last_claimed_date")
            .and_then(Value::as_str)
            .map(str::to_string),
        last_attempt_date: val
            .get("last_attempt_date")
            .and_then(Value::as_str)
            .map(str::to_string),
        last_attempt_ts: val
            .get("last_attempt_ts")
            .and_then(Value::as_i64)
            .unwrap_or(0),
    }
}

fn save_persisted_state(dir: &std::path::Path, uid: &str, state: &AttemptState, status: &str) {
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let path = state_file_path(dir, uid);
    let payload = json!({
        "userid": uid,
        "last_claimed_date": state.last_claimed_date,
        "last_attempt_date": state.last_attempt_date,
        "last_attempt_ts": state.last_attempt_ts,
        "last_status": status,
    });
    if let Ok(text) = serde_json::to_string(&payload) {
        let _ = std::fs::write(path, text);
    }
}

fn extract_auth(cookie: &Value) -> Option<(String, String)> {
    let normalized;
    let obj = match cookie {
        Value::Object(obj) => obj,
        Value::String(s) => {
            normalized = crate::util::cookie_string_to_json(s);
            normalized.as_object()?
        }
        _ => return None,
    };
    let uid = ["userid", "userId", "uid"]
        .iter()
        .find_map(|k| obj.get(*k).and_then(convert::value_to_string))
        .and_then(|u| sanitize_uid(&u))?;
    let token = obj
        .get("token")
        .and_then(convert::value_to_string)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())?;
    Some((uid, token))
}

fn response_error_code(body: &Value) -> Option<i64> {
    body.pointer("/error_code")
        .or_else(|| body.pointer("/errcode"))
        .or_else(|| body.pointer("/data/error_code"))
        .or_else(|| body.pointer("/data/errcode"))
        .and_then(convert::value_to_i64)
}

fn response_message(body: &Value) -> String {
    convert::first_string(
        body,
        &[
            "/error_msg",
            "/errmsg",
            "/msg",
            "/message",
            "/error",
            "/data/error_msg",
            "/data/errmsg",
            "/data/msg",
            "/data/message",
        ],
    )
}

fn is_claim_success(body: &Value) -> bool {
    let err = response_error_code(body);
    if err.is_some_and(|e| e != 0) {
        return false;
    }
    let status = body
        .pointer("/status")
        .or_else(|| body.pointer("/data/status"))
        .and_then(convert::value_to_i64);
    let code = body
        .pointer("/code")
        .or_else(|| body.pointer("/data/code"))
        .and_then(convert::value_to_i64);
    status == Some(1)
        || (status.is_none() && matches!(code, Some(0 | 200)))
        || (status == Some(200))
}

fn is_already_claimed(body: &Value) -> bool {
    if matches!(response_error_code(body), Some(131001)) {
        return true;
    }
    let msg = response_message(body).to_ascii_lowercase();
    msg.contains("已领取")
        || msg.contains("已签到")
        || msg.contains("重复")
        || msg.contains("already")
}

fn is_auth_error(body: &Value) -> bool {
    if matches!(response_error_code(body), Some(20017 | 20018 | 20019)) {
        return true;
    }
    let msg = response_message(body);
    msg.contains("登录已过期") || msg.contains("请先登录")
}

pub enum ClaimStep {
    ListenSong,
    DayVip { receive_day: String },
    DayVipUpgrade { userid: String },
}

/// 真实酷狗上游执行器。
fn upstream_execute(step: ClaimStep, cookie: &Value) -> Result<Value, (u16, Value)> {
    let ctx = Ctx {
        ip: String::new(),
        body_bytes: None,
    };
    let res = match step {
        ClaimStep::ListenSong => youth::handle_listen_song(&json!({ "cookie": cookie }), &ctx),
        ClaimStep::DayVip { receive_day } => youth::handle_day_vip(
            &json!({ "receive_day": receive_day, "cookie": cookie }),
            &ctx,
        ),
        ClaimStep::DayVipUpgrade { userid } => {
            youth::handle_day_vip_upgrade(&json!({ "userid": userid, "cookie": cookie }), &ctx)
        }
    };
    match res {
        Ok(resp) => Ok(resp.body.to_json()),
        Err(err) => Err((err.status, err.body.to_json())),
    }
}

/// 登录后自动检查并领取当日概念 VIP（静默 best-effort，绝不阻断调用方）。
pub fn maybe_auto_claim_daily_vip(cookie: &Value, settings_json: Option<&str>) {
    if !auto_daily_vip_enabled(settings_json) {
        return;
    }
    if extract_auth(cookie).is_none() {
        return;
    }
    let mut prepared = cookie.clone();
    crate::device::ensure_registered();
    crate::device::merge_device_identity(&mut prepared);
    let data_dir = crate::device::data_dir();
    let now_secs = now_epoch_secs() as i64;
    if let Err((cat, msg)) = run_claim_with(
        &prepared,
        &data_dir,
        now_secs,
        false,
        upstream_execute,
    ) {
        log::info!("kugou auto daily vip skipped/failed ({cat}): {msg}");
    }
}

/// 显式执行每日签到领 VIP（供 `OP_DAILYSIGNIN` 调用）。
pub fn claim_daily_vip(cookie: &Value) -> Result<ClaimOutcome, (String, String)> {
    if extract_auth(cookie).is_none() {
        return Err((
            "Authentication".to_string(),
            "Daily sign-in requires an authenticated Kugou account".to_string(),
        ));
    }
    let mut prepared = cookie.clone();
    crate::device::ensure_registered();
    crate::device::merge_device_identity(&mut prepared);
    let data_dir = crate::device::data_dir();
    let now_secs = now_epoch_secs() as i64;
    run_claim_with(&prepared, &data_dir, now_secs, true, upstream_execute)
}

/// 可测试的核心领奖状态机：负责按日去重、冷却节流、听歌上报、领取、升级与落盘。
pub fn run_claim_with<F>(
    cookie: &Value,
    data_dir: &std::path::Path,
    now_secs: i64,
    force_bypass_cooldown: bool,
    mut exec: F,
) -> Result<ClaimOutcome, (String, String)>
where
    F: FnMut(ClaimStep, &Value) -> Result<Value, (u16, Value)>,
{
    let Some((uid, _token)) = extract_auth(cookie) else {
        return Err((
            "Authentication".to_string(),
            "Missing valid Kugou userid or token".to_string(),
        ));
    };

    let today = beijing_date_from_epoch_secs(now_secs);

    // 1. 先检查内存缓存与磁盘持久化，避免同一天重复请求上游
    let mut state = {
        let mut guard = attempt_cache().lock().unwrap();
        let entry = guard
            .entry(uid.clone())
            .or_insert_with(|| load_persisted_state(data_dir, &uid));
        entry.clone()
    };

    if state.last_claimed_date.as_deref() == Some(today.as_str()) {
        return Ok(ClaimOutcome {
            success: true,
            already_claimed: true,
            date: today,
        });
    }

    if !force_bypass_cooldown
        && state.last_attempt_date.as_deref() == Some(today.as_str())
        && now_secs.saturating_sub(state.last_attempt_ts) < RETRY_COOLDOWN_SECS
    {
        return Ok(ClaimOutcome {
            success: false,
            already_claimed: false,
            date: today,
        });
    }

    // 记录本次尝试时间（防止失败时死循环高频重打）
    state.last_attempt_date = Some(today.clone());
    state.last_attempt_ts = now_secs;
    {
        let mut guard = attempt_cache().lock().unwrap();
        guard.insert(uid.clone(), state.clone());
    }

    // 2. 先上报一次听歌事件（概念版领 VIP 的前置任务；失败不阻断直接尝试领取）
    let _ = exec(ClaimStep::ListenSong, cookie);

    // 3. 领取当日概念 VIP
    let day_res = exec(
        ClaimStep::DayVip {
            receive_day: today.clone(),
        },
        cookie,
    );

    match day_res {
        Ok(body) => {
            if is_claim_success(&body) {
                let _ = exec(ClaimStep::DayVipUpgrade { userid: uid.clone() }, cookie);
                state.last_claimed_date = Some(today.clone());
                {
                    let mut guard = attempt_cache().lock().unwrap();
                    guard.insert(uid.clone(), state.clone());
                }
                save_persisted_state(data_dir, &uid, &state, "claimed");
                log::info!("kugou daily vip claimed for userid={uid} date={today}");
                Ok(ClaimOutcome {
                    success: true,
                    already_claimed: false,
                    date: today,
                })
            } else if is_already_claimed(&body) {
                state.last_claimed_date = Some(today.clone());
                {
                    let mut guard = attempt_cache().lock().unwrap();
                    guard.insert(uid.clone(), state.clone());
                }
                save_persisted_state(data_dir, &uid, &state, "already_claimed");
                Ok(ClaimOutcome {
                    success: true,
                    already_claimed: true,
                    date: today,
                })
            } else if is_auth_error(&body) {
                let msg = response_message(&body);
                save_persisted_state(data_dir, &uid, &state, "auth_failed");
                Err((
                    "Authentication".to_string(),
                    if msg.is_empty() {
                        "Kugou session expired".to_string()
                    } else {
                        msg
                    },
                ))
            } else {
                let msg = response_message(&body);
                let err_code = response_error_code(&body);
                save_persisted_state(data_dir, &uid, &state, "rejected");
                Err((
                    "Runtime".to_string(),
                    if !msg.is_empty() {
                        msg
                    } else if let Some(code) = err_code {
                        format!("Daily VIP claim rejected with error_code {code}")
                    } else {
                        "Daily VIP claim did not succeed".to_string()
                    },
                ))
            }
        }
        Err((status, body)) => {
            let msg = response_message(&body);
            let cat = match status {
                401 | 403 => "Authentication",
                429 => "RateLimit",
                500..=599 => "Network",
                _ => "Runtime",
            };
            save_persisted_state(data_dir, &uid, &state, "http_error");
            Err((
                cat.to_string(),
                if msg.is_empty() {
                    format!("Daily VIP claim failed with status {status}")
                } else {
                    msg
                },
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kugou_vip_checkin_test_{}_{}",
            std::process::id(),
            name
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_beijing_date_conversion() {
        // 2026-12-02 00:00:00 +08:00 == 2026-12-01 16:00:00 UTC (1796140800? let's use known timestamp)
        // 1970-01-01 16:00:00 UTC -> 1970-01-02 00:00:00 +08:00
        assert_eq!(beijing_date_from_epoch_secs(16 * 3600), "1970-01-02");
        assert_eq!(beijing_date_from_epoch_secs(15 * 3600 + 3599), "1970-01-01");
        // Leap day: 2024-02-29 12:00:00 UTC -> 2024-02-29 20:00:00 +08:00
        assert_eq!(beijing_date_from_epoch_secs(1709208000), "2024-02-29");
    }

    #[test]
    fn test_auto_daily_vip_setting_parsing() {
        assert!(auto_daily_vip_enabled(None));
        assert!(auto_daily_vip_enabled(Some("")));
        assert!(auto_daily_vip_enabled(Some("{}")));
        assert!(auto_daily_vip_enabled(Some(r#"{"auto_daily_vip":"true"}"#)));
        assert!(auto_daily_vip_enabled(Some(r#"{"auto_daily_vip":true}"#)));
        assert!(!auto_daily_vip_enabled(Some(r#"{"auto_daily_vip":"false"}"#)));
        assert!(!auto_daily_vip_enabled(Some(r#"{"auto_daily_vip":false}"#)));
        assert!(!auto_daily_vip_enabled(Some(r#"{"auto_daily_vip":"0"}"#)));
    }

    #[test]
    fn test_claim_persists_once_per_day_and_skips_repeat() {
        let dir = test_dir("once_per_day");
        let uid = "9900112233";
        {
            attempt_cache().lock().unwrap().remove(uid);
        }
        let cookie = json!({ "userid": uid, "token": "tok_abc" });
        let mut calls = Vec::new();
        let outcome = run_claim_with(&cookie, &dir, 1_709_208_000, false, |step, _| {
            match &step {
                ClaimStep::ListenSong => calls.push("listen".to_string()),
                ClaimStep::DayVip { receive_day } => calls.push(format!("day:{receive_day}")),
                ClaimStep::DayVipUpgrade { .. } => calls.push("upgrade".to_string()),
            }
            Ok(json!({ "status": 1, "error_code": 0 }))
        })
        .expect("claim should succeed");

        assert!(outcome.success);
        assert!(!outcome.already_claimed);
        assert_eq!(outcome.date, "2024-02-29");
        assert_eq!(calls, vec!["listen", "day:2024-02-29", "upgrade"]);

        // 清理内存缓存后从磁盘恢复，同一天应直接跳过
        {
            attempt_cache().lock().unwrap().remove(uid);
        }
        let mut second_calls = 0;
        let second = run_claim_with(&cookie, &dir, 1_709_208_060, false, |_, _| {
            second_calls += 1;
            Ok(json!({ "status": 1 }))
        })
        .expect("cached day should succeed");
        assert!(second.success);
        assert!(second.already_claimed);
        assert_eq!(second_calls, 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_already_claimed_upstream_is_treated_as_claimed() {
        let dir = test_dir("already_claimed");
        let uid = "9900112244";
        {
            attempt_cache().lock().unwrap().remove(uid);
        }
        let cookie = json!({ "userid": uid, "token": "tok_abc" });
        let outcome = run_claim_with(&cookie, &dir, 1_709_208_000, true, |step, _| match step {
            ClaimStep::DayVip { .. } => Ok(json!({
                "status": 0,
                "error_code": 131001,
                "error_msg": "今日已领取"
            })),
            _ => Ok(json!({ "status": 1 })),
        })
        .expect("already claimed should be ok");

        assert!(outcome.success);
        assert!(outcome.already_claimed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_failed_attempt_respects_cooldown_for_auto_trigger() {
        let dir = test_dir("cooldown");
        let uid = "9900112255";
        {
            attempt_cache().lock().unwrap().remove(uid);
        }
        let cookie = json!({ "userid": uid, "token": "tok_abc" });
        let err = run_claim_with(&cookie, &dir, 1_709_208_000, false, |step, _| match step {
            ClaimStep::DayVip { .. } => Ok(json!({ "status": 0, "error_code": 999, "error_msg": "busy" })),
            _ => Ok(json!({ "status": 1 })),
        });
        assert!(err.is_err());

        // 60 秒后自动触发应在冷却期内跳过，不打上游
        let mut hit = 0;
        let skipped = run_claim_with(&cookie, &dir, 1_709_208_060, false, |_, _| {
            hit += 1;
            Ok(json!({ "status": 1 }))
        })
        .expect("cooldown skip returns non-fatal Ok(false)");
        assert!(!skipped.success);
        assert_eq!(hit, 0);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
