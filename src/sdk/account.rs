use chrono::{DateTime, FixedOffset, NaiveDateTime, TimeZone};
use serde_json::{json, Value};

use super::{convert, vip_checkin, wire_models::AccountSession};
use crate::modules::{user, youth, Ctx};
use crate::request::ModuleResponse;

type Failure = (String, String);

pub(super) fn current(cookie: &Value, settings: Option<&str>) -> Result<AccountSession, Failure> {
    let Some(token) = cookie
        .get("token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !matches!(*s, "" | "null" | "undefined"))
    else {
        return Ok(AccountSession::default());
    };
    let Some(uid) = ["userid", "userId", "uid"]
        .iter()
        .filter_map(|key| cookie.get(*key).and_then(convert::value_to_i64))
        .find(|id| *id > 0)
    else {
        return Ok(AccountSession::default());
    };
    let mut cookie = cookie.clone();
    cookie["userid"] = json!(uid);
    cookie["token"] = json!(token);
    let params = json!({ "cookie": &cookie });
    let ctx = Ctx {
        ip: String::new(),
        body_bytes: None,
    };
    let Some(profile) = verified_profile(user::handle_detail(&params, &ctx), uid)? else {
        return Ok(AccountSession::default());
    };

    vip_checkin::maybe_auto_claim_daily_vip(&cookie, settings);
    let membership = youth::handle_union_vip(&params, &ctx)
        .ok()
        .map(|response| response.body.to_json())
        .filter(|body| successful(body))
        .and_then(|body| membership(body.get("data")?));

    let nickname = convert::first_string(&profile, &["/nickname", "/user_name", "/username"]);
    let avatar =
        convert::first_string(&profile, &["/pic", "/avatar", "/userpic"]).replace("{size}", "200");
    Ok(AccountSession {
        loggedIn: true,
        userId: Some(uid.to_string()),
        nickname: (!nickname.is_empty()).then_some(nickname),
        avatarUrl: (!avatar.is_empty()).then_some(avatar),
        accountType: membership.map(|(tier, _)| tier.to_string()),
        expiresAtEpochMs: membership.and_then(|(_, expiry)| expiry),
    })
}

fn successful(body: &Value) -> bool {
    body.get("status").and_then(convert::value_to_i64) == Some(1)
        && error_code(body).unwrap_or(0) == 0
}

fn error_code(body: &Value) -> Option<i64> {
    ["error_code", "errcode", "code"]
        .iter()
        .find_map(|key| body.get(*key).and_then(convert::value_to_i64))
}

fn verified_profile(
    response: Result<ModuleResponse, ModuleResponse>,
    uid: i64,
) -> Result<Option<Value>, Failure> {
    let (response, upstream_ok) = match response {
        Ok(r) => (r, true),
        Err(r) => (r, false),
    };
    let body = response.body.to_json();
    if matches!(response.status, 401 | 403)
        || matches!(error_code(&body), Some(401 | 403 | 20017 | 20018))
    {
        return Ok(None);
    }
    if !upstream_ok || (500..600).contains(&response.status) {
        return Err(("Network".into(), "Kugou account verification failed".into()));
    }
    if successful(&body) {
        if let Some(data) = body
            .get("data")
            .filter(|data| data.is_object() && !data.as_object().is_some_and(|obj| obj.is_empty()))
        {
            let profile_uid = ["userid", "userId", "user_id"]
                .iter()
                .find_map(|key| data.get(*key).and_then(convert::value_to_i64));
            if profile_uid.is_some_and(|id| id != uid) {
                return Err((
                    "InvalidResponse".into(),
                    "Kugou returned a different account".into(),
                ));
            }
            return Ok(Some(data.clone()));
        }
    }
    Err((
        "InvalidResponse".into(),
        "Kugou did not return an account profile".into(),
    ))
}

fn expiration(value: &Value) -> Option<i64> {
    const MAX: i64 = 9_007_199_254_740_991;
    let millis = if let Some(epoch) = convert::value_to_i64(value) {
        if epoch < 100_000_000_000 {
            epoch.checked_mul(1000)?
        } else {
            epoch
        }
    } else {
        let text = value.as_str()?.trim();
        if let Ok(date) = DateTime::parse_from_rfc3339(text) {
            date.timestamp_millis()
        } else {
            // The upstream's timezone-free membership dates use China Standard Time.
            let date = NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S").ok()?;
            if chrono::Datelike::year(&date) >= 9999 {
                return None;
            }
            FixedOffset::east_opt(8 * 3600)?
                .from_local_datetime(&date)
                .single()?
                .timestamp_millis()
        }
    };
    (1..=MAX).contains(&millis).then_some(millis)
}

fn expiry(record: &Value, keys: &[&str]) -> Option<i64> {
    keys.iter()
        .filter_map(|key| record.get(*key).and_then(expiration))
        .max()
}

fn records(value: &Value) -> impl Iterator<Item = &Value> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .chain(value.is_object().then_some(value))
}

fn membership(data: &Value) -> Option<(&'static str, Option<i64>)> {
    let mut best: Option<(u8, &'static str, Option<i64>)> = None;
    let mut add = |rank, tier, end| {
        if best.is_none_or(|(current, _, expiry)| (rank, end) > (current, expiry)) {
            best = Some((rank, tier, end));
        }
    };
    for vip in ["busi_vip", "busi_vip_list"]
        .iter()
        .filter_map(|key| data.get(*key))
        .flat_map(records)
        .chain(std::iter::once(data))
    {
        if vip.get("product_type").and_then(Value::as_str) == Some("svip")
            && vip.get("is_vip").and_then(convert::value_to_i64) == Some(1)
        {
            add(
                1,
                "概念版 VIP",
                expiry(
                    vip,
                    &[
                        "expire_time",
                        "vip_expire_time",
                        "end_time",
                        "paid_vip_expire_time",
                    ],
                ),
            );
        }
    }
    for vip in ["main_vip", "main_vip_list", "vipinfo"]
        .iter()
        .filter_map(|key| data.get(*key))
        .flat_map(records)
        .chain(std::iter::once(data))
    {
        if vip.get("is_vip").and_then(convert::value_to_i64) == Some(0) {
            continue;
        }
        match vip.get("user_type").and_then(convert::value_to_i64) {
            Some(149) => add(4, "双卡超级 VIP", expiry(vip, &["dual_su_vip_end_time"])),
            Some(21) => add(
                3,
                "超级 VIP",
                expiry(vip, &["su_vip_endtime", "su_vip_y_endtime"]),
            ),
            Some(13) => add(
                2,
                "豪华 VIP",
                expiry(
                    vip,
                    &["m_endtime", "m_y_endtime", "vip_endtime", "vip_y_endtime"],
                ),
            ),
            _ if vip.get("is_vip").and_then(convert::value_to_i64) == Some(1)
                && vip.get("product_type").is_none() =>
            {
                add(
                    2,
                    "酷狗 VIP",
                    expiry(vip, &["vip_endtime", "vip_expire_time", "vip_y_endtime"]),
                )
            }
            _ => {}
        }
    }
    best.map(|(_, tier, end)| (tier, end))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::request::BodyValue;
    use crate::sdk::wire::{WireReader, WireWriter};

    fn response(status: u16, body: Value) -> ModuleResponse {
        ModuleResponse {
            status,
            body: BodyValue::Json(body),
            cookie: vec![],
            headers: Default::default(),
        }
    }

    #[test]
    fn verifies_login_without_treating_service_failure_as_logout() {
        assert!(!current(&json!({"userid": 34}), None).unwrap().loggedIn);
        assert!(
            verified_profile(Err(response(502, json!({"error_code": 20018}))), 34)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            verified_profile(Err(response(502, json!({"status": 0}))), 34)
                .unwrap_err()
                .0,
            "Network"
        );
        assert_eq!(
            verified_profile(
                Ok(response(200, json!({"status": 1, "data": {"userid": 35}}))),
                34
            )
            .unwrap_err()
            .0,
            "InvalidResponse"
        );
        assert!(verified_profile(
            Ok(response(200, json!({"status": 1, "data": {"userid": 34}}))),
            34
        )
        .unwrap()
        .is_some());
    }

    #[test]
    fn maps_active_tier_and_its_own_expiration() {
        let active = json!({"busi_vip": [
            {"product_type": "svip", "is_vip": "1", "paid_vip_expire_time": "2027-01-01 08:00:00"},
            {"product_type": "tvip", "is_vip": 1, "expire_time": 2_000_000_000_i64}
        ]});
        assert_eq!(
            membership(&active),
            Some(("概念版 VIP", Some(1_798_761_600_000)))
        );
        let mut combined = active;
        combined["main_vip"] = json!({"user_type": 21, "su_vip_endtime": "1798761600"});
        assert_eq!(
            membership(&combined),
            Some(("超级 VIP", Some(1_798_761_600_000)))
        );
        assert_eq!(
            membership(
                &json!({"busi_vip": {"product_type": "svip", "is_vip": 1, "expire_time": ""}})
            ),
            Some(("概念版 VIP", None))
        );
        assert_eq!(
            membership(&json!({"main_vip": {"user_type": 13, "is_vip": 0, "m_endtime": 1000}})),
            None
        );
        assert_eq!(expiration(&json!(0)), None);
    }

    #[test]
    fn wire_places_membership_after_legacy_fields() {
        let session = AccountSession {
            loggedIn: true,
            userId: Some("34".into()),
            accountType: Some("概念版 VIP".into()),
            expiresAtEpochMs: Some(1_798_761_600_000),
            ..Default::default()
        };
        let mut writer = WireWriter::new();
        session.write(&mut writer);
        let bytes = writer.finish();
        let mut reader = WireReader::new(&bytes);
        assert!(reader.read_bool().unwrap());
        assert_eq!(
            reader
                .read_optional(|r| r.read_string())
                .unwrap()
                .as_deref(),
            Some("34")
        );
        for _ in 0..2 {
            assert_eq!(reader.read_optional(|r| r.read_string()).unwrap(), None);
        }
        assert_eq!(
            reader.read_optional(|r| r.read_string()).unwrap(),
            session.accountType
        );
        assert_eq!(
            reader.read_optional(|r| r.read_long()).unwrap(),
            session.expiresAtEpochMs
        );
        assert_eq!(reader.remaining(), 0);
    }
}
