//! 酷狗「一起听（众乐房 biz=1009）」kmp-sdk-v1 适配器。
//!
//! 将宿主 `ListenTogetherEngine` 的 9 个强类型操作（tag 68..76）映射到
//! `crate::modules::listen_together` 的 `rmservice` 与 `youth/genting` 接口，
//! 并处理：
//! - 曲目裸 ID（`hash`）↔ `mixsongid` 双向查询与进程内缓存；
//! - `ListenTogetherEngine` 所需的 `serverSequence` 递增、本机 `clientSeq` 回声抑制、
//!   以及队列版本表（`ListenQueueVersion`）维护；
//! - 退房时根据房主身份自动选择 `dismiss` 或 `leave`。

use crate::cache::now_epoch_secs;
use crate::modules::{audio, listen_together as lt_mod, Ctx};
use crate::request::ModuleResponse;
use crate::sdk::convert;
use crate::sdk::wire_models::*;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};

const MUSIC_ROOM_BIZ: i64 = lt_mod::MUSIC_ROOM_BIZ;
const DEFAULT_HEARTBEAT_MS: i64 = 30_000;
const ECHO_WINDOW_MS: i64 = 15_000;

#[derive(Debug, Clone, PartialEq, Eq)]
struct ObservedPlayState {
    track_id: Option<String>,
    play_status: String,
    position_ms: i64,
}

#[derive(Debug, Clone)]
struct LocalCommandEcho {
    track_id: Option<String>,
    play_status: String,
    client_seq: i64,
    sent_at_ms: i64,
}

#[derive(Debug, Default, Clone)]
struct RoomTracker {
    is_creator: Option<bool>,
    server_seq: i64,
    last_upstream_seq: i64,
    last_remote_state: Option<ObservedPlayState>,
    last_local_cmd: Option<LocalCommandEcho>,
    last_remote_queue: Vec<String>,
    versions: HashMap<String, i64>,
    remote_queue_rev: i64,
}

static ROOM_TRACKERS: OnceLock<Mutex<HashMap<String, RoomTracker>>> = OnceLock::new();
static MIXSONG_CACHE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
static HASH_BY_MIXSONG_CACHE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();

fn trackers() -> &'static Mutex<HashMap<String, RoomTracker>> {
    ROOM_TRACKERS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn mixsong_cache() -> &'static Mutex<HashMap<String, String>> {
    MIXSONG_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn hash_by_mixsong_cache() -> &'static Mutex<HashMap<String, String>> {
    HASH_BY_MIXSONG_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn now_ms() -> i64 {
    (now_epoch_secs() * 1000.0) as i64
}

#[derive(Debug, Clone, Copy)]
pub enum UpstreamTarget {
    Room,
    Music,
    AudioDetail,
}

pub trait UpstreamExecutor {
    fn call(&mut self, target: UpstreamTarget, payload: &Value) -> Result<Value, (u16, Value)>;
}

pub struct RealUpstream;

impl UpstreamExecutor for RealUpstream {
    fn call(&mut self, target: UpstreamTarget, payload: &Value) -> Result<Value, (u16, Value)> {
        let ctx = Ctx {
            ip: String::new(),
            body_bytes: None,
        };
        let res: Result<ModuleResponse, ModuleResponse> = match target {
            UpstreamTarget::Room => lt_mod::handle_room(payload, &ctx),
            UpstreamTarget::Music => lt_mod::handle_music(payload, &ctx),
            UpstreamTarget::AudioDetail => audio::handle(payload, &ctx),
        };
        match res {
            Ok(resp) => Ok(resp.body.to_json()),
            Err(err) => Err((err.status, err.body.to_json())),
        }
    }
}

fn require_auth(cookie: &Value) -> Result<(String, Value), (String, String)> {
    let mut prepared = match cookie {
        Value::String(s) => crate::util::cookie_string_to_json(s),
        other => other.clone(),
    };
    let uid = prepared
        .as_object()
        .and_then(|obj| {
            ["userid", "userId", "uid"]
                .iter()
                .find_map(|k| obj.get(*k).and_then(convert::value_to_string))
        })
        .and_then(|s| parse_positive_uid(&s))
        .ok_or_else(|| {
            (
                "Authentication".to_string(),
                "Listen Together requires an authenticated Kugou account".to_string(),
            )
        })?;
    let token = prepared
        .as_object()
        .and_then(|obj| obj.get("token").and_then(convert::value_to_string))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            (
                "Authentication".to_string(),
                "Listen Together requires a valid Kugou token".to_string(),
            )
        })?;
    let _ = token;
    crate::device::ensure_registered();
    crate::device::merge_device_identity(&mut prepared);
    Ok((uid, prepared))
}

fn parse_positive_uid(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let num = trimmed.parse::<i64>().ok()?;
    if num > 0 && num.to_string() == trimmed {
        Some(trimmed.to_string())
    } else {
        None
    }
}

fn upstream_error_code(body: &Value) -> Option<i64> {
    body.pointer("/error_code")
        .or_else(|| body.pointer("/errcode"))
        .or_else(|| body.pointer("/data/error_code"))
        .or_else(|| body.pointer("/data/errcode"))
        .and_then(convert::value_to_i64)
}

fn upstream_message(body: &Value) -> String {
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

fn upstream_ok(body: &Value) -> bool {
    if let Some(err) = upstream_error_code(body) {
        if err != 0 {
            return false;
        }
    }
    if let Some(status) = body
        .pointer("/status")
        .or_else(|| body.pointer("/data/status"))
        .and_then(convert::value_to_i64)
    {
        return status == 1 || status == 200;
    }
    if let Some(code) = body
        .pointer("/code")
        .or_else(|| body.pointer("/data/code"))
        .and_then(convert::value_to_i64)
    {
        return code == 0 || code == 200;
    }
    upstream_error_code(body) == Some(0)
}

fn map_http_error(status: u16, body: &Value, fallback: &str) -> (String, String) {
    let msg = upstream_message(body);
    let cat = match status {
        401 | 403 => "Authentication",
        404 => "NotFound",
        429 => "RateLimit",
        500..=599 => "Network",
        _ => "Runtime",
    };
    (
        cat.to_string(),
        if msg.is_empty() {
            format!("{fallback} (status {status})")
        } else {
            msg
        },
    )
}

fn map_business_error(body: &Value, fallback: &str) -> (String, String) {
    let err = upstream_error_code(body);
    let msg = upstream_message(body);
    let cat = match err {
        Some(20017 | 20018 | 20019) => "Authentication",
        _ if msg.contains("登录") => "Authentication",
        _ => "Runtime",
    };
    (
        cat.to_string(),
        if !msg.is_empty() {
            msg
        } else if let Some(code) = err {
            format!("{fallback} (error_code {code})")
        } else {
            fallback.to_string()
        },
    )
}

fn extract_room_id(body: &Value) -> Option<String> {
    let id = convert::first_string(
        body,
        &[
            "/data/room_id",
            "/data/roomid",
            "/data/groupid",
            "/data/group_id",
            "/data/roomId",
            "/data/groupId",
            "/data/id",
            "/data/roomInfo/room_id",
            "/data/roomInfo/roomid",
            "/data/roomInfo/groupid",
            "/data/roomInfo/group_id",
            "/data/room_info/room_id",
            "/data/room_info/roomid",
            "/data/room_info/groupid",
            "/data/room_info/group_id",
            "/room_id",
            "/roomid",
            "/groupid",
            "/group_id",
            "/roomId",
            "/groupId",
            "/id",
        ],
    );
    let trimmed = id.trim();
    if trimmed.is_empty() || trimmed == "0" || trimmed == "null" {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn parse_social_user_obj(v: &Value) -> Option<SocialUser> {
    let raw_id = convert::first_string(v, &["/userid", "/userId", "/uid", "/id"]);
    let id = parse_positive_uid(&raw_id)?;
    let nickname = convert::first_string(
        v,
        &["/nickname", "/nick_name", "/user_name", "/username", "/name"],
    );
    let avatar = convert::first_string(v, &["/pic", "/avatar", "/avatarUrl", "/head_pic", "/img"]);
    Some(SocialUser {
        id,
        nickname: if nickname.is_empty() {
            format!("User {raw_id}")
        } else {
            nickname
        },
        avatarUrl: convert::sanitize_http_url(&avatar),
    })
}

fn extract_members(body: &Value) -> Vec<ListenMember> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let arr = body
        .pointer("/data/list")
        .or_else(|| body.pointer("/data/members"))
        .or_else(|| body.pointer("/data/member_list"))
        .or_else(|| body.pointer("/data/users"))
        .or_else(|| body.pointer("/data/roomUsers"))
        .or_else(|| body.pointer("/data"))
        .and_then(Value::as_array);
    if let Some(items) = arr {
        for item in items {
            let user_node = item
                .get("user")
                .filter(|v| v.is_object())
                .unwrap_or(item);
            if let Some(user) = parse_social_user_obj(user_node) {
                if seen.insert(user.id.clone()) {
                    out.push(ListenMember { user, online: true });
                }
            }
        }
    }
    out
}

fn epoch_ms_from_value(v: Option<&Value>) -> Option<i64> {
    let raw = v.and_then(convert::value_to_i64)?;
    if raw <= 0 {
        None
    } else if raw < 100_000_000_000 {
        Some(raw.saturating_mul(1000))
    } else {
        Some(raw)
    }
}

fn build_room_from_sources(
    room_id: &str,
    my_uid: &str,
    state_body: Option<&Value>,
    detail_body: Option<&Value>,
    members_body: Option<&Value>,
) -> ListenRoom {
    let mut creator_id: Option<String> = None;
    let mut created_at: Option<i64> = None;
    let mut room_type: Option<String> = Some("CONCEPT_MUSIC_ROOM".to_string());
    let mut members: Vec<ListenMember> = Vec::new();

    for src in [members_body, detail_body, state_body].into_iter().flatten() {
        if creator_id.is_none() {
            let cid = convert::first_string(
                src,
                &[
                    "/data/creator_userid",
                    "/data/creator_id",
                    "/data/creatorId",
                    "/data/owner_userid",
                    "/data/owner_id",
                    "/data/userid",
                    "/data/room_info/userid",
                    "/data/roomInfo/creatorId",
                ],
            );
            creator_id = parse_positive_uid(&cid);
        }
        if created_at.is_none() {
            created_at = epoch_ms_from_value(
                src.pointer("/data/create_time")
                    .or_else(|| src.pointer("/data/created_at"))
                    .or_else(|| src.pointer("/data/roomCreateTime")),
            );
        }
        let rt = convert::first_string(src, &["/data/roomType", "/data/room_type"]);
        if !rt.is_empty() {
            room_type = Some(rt);
        }
        if members.is_empty() {
            members = extract_members(src);
        }
    }

    if members.is_empty() {
        members.push(ListenMember {
            user: SocialUser {
                id: my_uid.to_string(),
                nickname: format!("User {my_uid}"),
                avatarUrl: None,
            },
            online: true,
        });
    }

    if let Some(ref cid) = creator_id {
        let is_owner = cid == my_uid;
        let mut guard = trackers().lock().unwrap();
        guard.entry(room_id.to_string()).or_default().is_creator = Some(is_owner);
    }

    ListenRoom {
        id: room_id.to_string(),
        members,
        creatorId: creator_id,
        roomType: room_type,
        createdAtEpochMs: created_at,
        effectiveDurationMs: None,
        waitMs: None,
    }
}

fn fetch_room_summary(
    exec: &mut impl UpstreamExecutor,
    cookie: &Value,
    room_id: &str,
    my_uid: &str,
    initial_body: Option<&Value>,
) -> ListenRoom {
    let state_body = exec
        .call(
            UpstreamTarget::Room,
            &json!({
                "operation": "state",
                "biz": MUSIC_ROOM_BIZ,
                "groupid": room_id,
                "room_id": room_id,
                "cookie": cookie,
            }),
        )
        .ok();
    let detail_body = exec
        .call(
            UpstreamTarget::Music,
            &json!({
                "operation": "detail",
                "room_id": room_id,
                "cookie": cookie,
            }),
        )
        .ok();
    let members_body = exec
        .call(
            UpstreamTarget::Music,
            &json!({
                "operation": "members",
                "room_id": room_id,
                "page": 1,
                "pagesize": 50,
                "cookie": cookie,
            }),
        )
        .ok();
    build_room_from_sources(
        room_id,
        my_uid,
        state_body.as_ref().or(initial_body),
        detail_body.as_ref(),
        members_body.as_ref(),
    )
}

fn cache_audio_item(item: &Value) {
    let hash = convert::first_string(item, &["/hash", "/FileHash", "/audio_info/hash", "/hash_128"])
        .to_ascii_lowercase();
    let mix = convert::first_string(
        item,
        &[
            "/album_audio_id",
            "/mixsongid",
            "/MixSongID",
            "/base/album_audio_id",
        ],
    );
    if !hash.is_empty() && !mix.is_empty() && mix != "0" {
        mixsong_cache()
            .lock()
            .unwrap()
            .insert(hash.clone(), mix.clone());
        hash_by_mixsong_cache()
            .lock()
            .unwrap()
            .insert(mix, hash);
    }
}

fn resolve_mixsong_ids(
    exec: &mut impl UpstreamExecutor,
    cookie: &Value,
    hashes: &[String],
) -> HashMap<String, String> {
    let mut resolved = HashMap::new();
    let mut missing = Vec::new();
    {
        let cache = mixsong_cache().lock().unwrap();
        for h in hashes {
            let key = h.trim().to_ascii_lowercase();
            if key.is_empty() {
                continue;
            }
            if let Some(mix) = cache.get(&key) {
                resolved.insert(key, mix.clone());
            } else if !missing.contains(&key) {
                missing.push(key);
            }
        }
    }

    for chunk in missing.chunks(20) {
        if let Ok(body) = exec.call(
            UpstreamTarget::AudioDetail,
            &json!({
                "hash": chunk.join(","),
                "cookie": cookie,
            }),
        ) {
            if let Some(arr) = body.get("data").and_then(Value::as_array) {
                for item in arr {
                    cache_audio_item(item);
                }
            } else if let Some(obj) = body.get("data").filter(|v| v.is_object()) {
                cache_audio_item(obj);
            }
        }
    }

    let cache = mixsong_cache().lock().unwrap();
    for h in &missing {
        if let Some(mix) = cache.get(h) {
            resolved.insert(h.clone(), mix.clone());
        }
    }
    resolved
}

fn build_audios_payload(
    exec: &mut impl UpstreamExecutor,
    cookie: &Value,
    track_ids: &[String],
) -> Value {
    let mix_map = resolve_mixsong_ids(exec, cookie, track_ids);
    let items: Vec<Value> = track_ids
        .iter()
        .filter_map(|raw| {
            let hash = raw.trim().to_ascii_lowercase();
            if hash.is_empty() {
                return None;
            }
            let mix = mix_map.get(&hash).cloned().unwrap_or_default();
            Some(json!({
                "hash": hash,
                "mixsongid": mix,
                "fid": 0,
            }))
        })
        .collect();
    Value::Array(items)
}

fn is_not_in_room_response(body: &Value) -> bool {
    if matches!(upstream_error_code(body), Some(40007)) {
        return true;
    }
    let msg = upstream_message(body).to_ascii_lowercase();
    msg.contains("不在房间") || msg.contains("未在房间") || msg.contains("not in room")
}

pub fn get_status(
    exec: &mut impl UpstreamExecutor,
    cookie: &Value,
) -> Result<ListenStatus, (String, String)> {
    let (my_uid, prepared) = require_auth(cookie)?;
    let body = match exec.call(
        UpstreamTarget::Room,
        &json!({
            "operation": "status",
            "biz": MUSIC_ROOM_BIZ,
            "room_id": "",
            "groupid": "",
            "cookie": prepared,
        }),
    ) {
        Ok(b) => b,
        Err((_, b)) if is_not_in_room_response(&b) => {
            return Ok(ListenStatus {
                inRoom: false,
                room: None,
                connectionStatus: Some("NOT_CONNECTED".to_string()),
            });
        }
        Err((s, b)) => return Err(map_http_error(s, &b, "Failed to query listen-together status")),
    };

    if !upstream_ok(&body) {
        if is_not_in_room_response(&body) {
            return Ok(ListenStatus {
                inRoom: false,
                room: None,
                connectionStatus: Some("NOT_CONNECTED".to_string()),
            });
        }
        return Err(map_business_error(
            &body,
            "Failed to query listen-together status",
        ));
    }

    let in_room_flag = body
        .pointer("/data/in_room")
        .or_else(|| body.pointer("/data/inRoom"))
        .and_then(convert::value_to_i64)
        .map(|v| v != 0)
        .or_else(|| {
            body.pointer("/data/in_room")
                .or_else(|| body.pointer("/data/inRoom"))
                .and_then(Value::as_bool)
        });
    let room_id = extract_room_id(&body);
    let in_room = match (in_room_flag, room_id.as_deref()) {
        (Some(false), _) => false,
        (_, Some(_)) => true,
        _ => false,
    };

    let room = if in_room {
        room_id.map(|id| fetch_room_summary(exec, &prepared, &id, &my_uid, Some(&body)))
    } else {
        None
    };

    Ok(ListenStatus {
        inRoom: in_room && room.is_some(),
        room,
        connectionStatus: Some("NOT_CONNECTED".to_string()),
    })
}

pub fn create_room(
    exec: &mut impl UpstreamExecutor,
    cookie: &Value,
) -> Result<ListenRoom, (String, String)> {
    let (my_uid, prepared) = require_auth(cookie)?;
    let body = exec
        .call(
            UpstreamTarget::Room,
            &json!({
                "operation": "create",
                "biz": MUSIC_ROOM_BIZ,
                "room_privacy": 2,
                "capacity": 5,
                "introduction": "一起听",
                "cookie": prepared,
            }),
        )
        .map_err(|(s, b)| map_http_error(s, &b, "Failed to create listen-together room"))?;

    if !upstream_ok(&body) {
        return Err(map_business_error(
            &body,
            "Failed to create listen-together room",
        ));
    }

    let room_id = extract_room_id(&body).ok_or_else(|| {
        (
            "InvalidResponse".to_string(),
            format!("Kugou create-room response is missing room_id/groupid: {}", body),
        )
    })?;

    {
        let mut guard = trackers().lock().unwrap();
        let tracker = guard.entry(room_id.clone()).or_default();
        tracker.is_creator = Some(true);
    }

    let mut room = fetch_room_summary(exec, &prepared, &room_id, &my_uid, Some(&body));
    if room.creatorId.is_none() {
        room.creatorId = Some(my_uid);
    }
    Ok(room)
}

pub fn check_room(
    exec: &mut impl UpstreamExecutor,
    cookie: &Value,
    req: &ListenInvitationRequest,
) -> Result<ListenRoomCheck, (String, String)> {
    let (_my_uid, prepared) = require_auth(cookie)?;
    let room_id = req.roomId.trim();
    if room_id.is_empty() {
        return Ok(ListenRoomCheck {
            joinable: false,
            message: Some("Missing room ID".to_string()),
        });
    }

    match exec.call(
        UpstreamTarget::Room,
        &json!({
            "operation": "state",
            "biz": MUSIC_ROOM_BIZ,
            "groupid": room_id,
            "room_id": room_id,
            "cookie": prepared,
        }),
    ) {
        Ok(body) => {
            if !upstream_ok(&body) {
                let msg = upstream_message(&body);
                return Ok(ListenRoomCheck {
                    joinable: false,
                    message: if msg.is_empty() {
                        Some("Listen-together room is unavailable".to_string())
                    } else {
                        Some(msg)
                    },
                });
            }
            let room_status = body
                .pointer("/data/room_status")
                .or_else(|| body.pointer("/data/state"))
                .and_then(convert::value_to_i64);
            if matches!(room_status, Some(0 | 2 | 3)) {
                return Ok(ListenRoomCheck {
                    joinable: false,
                    message: Some("Listen-together room has ended".to_string()),
                });
            }
            Ok(ListenRoomCheck {
                joinable: true,
                message: None,
            })
        }
        Err((status, body)) if matches!(status, 401 | 403 | 500..=599) => {
            Err(map_http_error(status, &body, "Failed to check room"))
        }
        Err((_status, body)) => {
            let msg = upstream_message(&body);
            Ok(ListenRoomCheck {
                joinable: false,
                message: if msg.is_empty() {
                    Some("Listen-together room is unavailable".to_string())
                } else {
                    Some(msg)
                },
            })
        }
    }
}

pub fn accept_invitation(
    exec: &mut impl UpstreamExecutor,
    cookie: &Value,
    req: &ListenInvitationRequest,
) -> Result<ListenRoom, (String, String)> {
    let (my_uid, prepared) = require_auth(cookie)?;
    let room_id = req.roomId.trim();
    if room_id.is_empty() {
        return Err((
            "InvalidResponse".to_string(),
            "Listen-together room ID is required".to_string(),
        ));
    }

    let body = exec
        .call(
            UpstreamTarget::Room,
            &json!({
                "operation": "join",
                "biz": MUSIC_ROOM_BIZ,
                "groupid": room_id,
                "room_id": room_id,
                "cookie": prepared,
            }),
        )
        .map_err(|(s, b)| map_http_error(s, &b, "Failed to join listen-together room"))?;

    if !upstream_ok(&body) {
        return Err(map_business_error(
            &body,
            "Failed to join listen-together room",
        ));
    }

    let mut room = fetch_room_summary(exec, &prepared, room_id, &my_uid, Some(&body));
    room.id = room_id.to_string();
    Ok(room)
}

pub fn end_room(
    exec: &mut impl UpstreamExecutor,
    cookie: &Value,
    req: &ListenRoomRequest,
) -> Result<MutationResult, (String, String)> {
    let (_my_uid, prepared) = require_auth(cookie)?;
    let room_id = req.roomId.trim();
    if room_id.is_empty() {
        return Err((
            "InvalidResponse".to_string(),
            "Listen-together room ID is required".to_string(),
        ));
    }

    let is_creator = trackers()
        .lock()
        .unwrap()
        .get(room_id)
        .and_then(|t| t.is_creator);

    let first_op = if is_creator == Some(false) {
        "leave"
    } else {
        "dismiss"
    };

    let mut res = exec.call(
        UpstreamTarget::Room,
        &json!({
            "operation": first_op,
            "biz": MUSIC_ROOM_BIZ,
            "groupid": room_id,
            "room_id": room_id,
            "cookie": prepared,
        }),
    );

    let first_failed = match &res {
        Ok(b) => !upstream_ok(b),
        Err(_) => true,
    };

    if first_failed && first_op == "dismiss" && is_creator.is_none() {
        res = exec.call(
            UpstreamTarget::Room,
            &json!({
                "operation": "leave",
                "biz": MUSIC_ROOM_BIZ,
                "groupid": room_id,
                "room_id": room_id,
                "cookie": prepared,
            }),
        );
    }

    let body = res.map_err(|(s, b)| map_http_error(s, &b, "Failed to leave listen-together room"))?;
    if !upstream_ok(&body) {
        return Err(map_business_error(
            &body,
            "Failed to leave listen-together room",
        ));
    }

    trackers().lock().unwrap().remove(room_id);
    Ok(MutationResult {
        success: true,
        id: Some(room_id.to_string()),
    })
}

pub fn heartbeat(
    exec: &mut impl UpstreamExecutor,
    cookie: &Value,
    req: &ListenHeartbeatRequest,
) -> Result<ListenHeartbeat, (String, String)> {
    let (_my_uid, prepared) = require_auth(cookie)?;
    let room_id = req.roomId.trim();
    if room_id.is_empty() {
        return Err((
            "InvalidResponse".to_string(),
            "Listen-together room ID is required".to_string(),
        ));
    }

    let body = exec
        .call(
            UpstreamTarget::Room,
            &json!({
                "operation": "heartbeat",
                "biz": MUSIC_ROOM_BIZ,
                "groupid": room_id,
                "room_id": room_id,
                "cookie": prepared,
            }),
        )
        .map_err(|(s, b)| map_http_error(s, &b, "Listen-together heartbeat failed"))?;

    if !upstream_ok(&body) {
        return Err(map_business_error(
            &body,
            "Listen-together heartbeat rejected",
        ));
    }

    let interval_ms = body
        .pointer("/data/timeSpan")
        .or_else(|| body.pointer("/timeSpan"))
        .or_else(|| body.pointer("/data/interval"))
        .and_then(convert::value_to_i64)
        .filter(|v| *v > 0)
        .map(|v| if v < 1000 { v * 1000 } else { v })
        .unwrap_or(DEFAULT_HEARTBEAT_MS);

    Ok(ListenHeartbeat {
        intervalMs: interval_ms,
    })
}

fn parse_sync_player_state(body: &Value) -> Option<(ObservedPlayState, Option<String>, i64)> {
    let data = body
        .get("data")
        .filter(|v| v.is_object())
        .unwrap_or(body);

    let audio_node = data
        .get("audio")
        .or_else(|| data.get("song"))
        .or_else(|| data.get("current_song"))
        .filter(|v| v.is_object())
        .unwrap_or(data);

    let raw_hash = convert::first_string(
        audio_node,
        &["/hash", "/FileHash", "/audio_info/hash", "/hash_128"],
    )
    .to_ascii_lowercase();
    let mix = convert::first_string(
        audio_node,
        &["/mixsongid", "/MixSongID", "/album_audio_id"],
    );

    let track_id = if !raw_hash.is_empty() {
        if !mix.is_empty() && mix != "0" {
            mixsong_cache()
                .lock()
                .unwrap()
                .insert(raw_hash.clone(), mix);
        }
        Some(raw_hash)
    } else if !mix.is_empty() && mix != "0" {
        hash_by_mixsong_cache().lock().unwrap().get(&mix).cloned()
    } else {
        None
    };

    let pause_flag = data
        .pointer("/pause")
        .or_else(|| data.pointer("/is_pause"))
        .or_else(|| data.pointer("/play_status"))
        .or_else(|| data.pointer("/status"))
        .and_then(|v| match v {
            Value::String(s) => match s.trim().to_ascii_uppercase().as_str() {
                "PAUSE" | "PAUSED" | "1" => Some(true),
                "PLAY" | "PLAYING" | "2" => Some(false),
                _ => None,
            },
            Value::Number(n) => match n.as_i64() {
                // music_player_opr: pause=1 -> 暂停, pause=2 -> 播放
                Some(1) => Some(true),
                Some(2) => Some(false),
                _ => None,
            },
            Value::Bool(b) => Some(*b),
            _ => None,
        });

    let play_status = if pause_flag == Some(true) {
        "PAUSE".to_string()
    } else {
        "PLAY".to_string()
    };

    let progress = data
        .pointer("/progress")
        .or_else(|| data.pointer("/position"))
        .or_else(|| data.pointer("/cur_time"))
        .or_else(|| data.pointer("/play_progress"))
        .and_then(convert::value_to_i64)
        .unwrap_or(0)
        .max(0);

    if track_id.is_none() && pause_flag.is_none() && progress == 0 {
        return None;
    }

    let operator = parse_positive_uid(&convert::first_string(
        data,
        &["/userid", "/op_userid", "/operator_id", "/uid"],
    ));
    let upstream_seq = data
        .pointer("/server_seq")
        .or_else(|| data.pointer("/seq"))
        .or_else(|| data.pointer("/update_time"))
        .or_else(|| data.pointer("/timestamp"))
        .and_then(convert::value_to_i64)
        .unwrap_or(0)
        .max(0);

    Some((
        ObservedPlayState {
            track_id,
            play_status,
            position_ms: progress,
        },
        operator,
        upstream_seq,
    ))
}

fn parse_playlist_hashes(body: &Value) -> Vec<String> {
    let arr = body
        .pointer("/data/list")
        .or_else(|| body.pointer("/data/audios"))
        .or_else(|| body.pointer("/data/songs"))
        .or_else(|| body.pointer("/data/info"))
        .or_else(|| body.pointer("/data"))
        .and_then(Value::as_array);
    let Some(items) = arr else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        cache_audio_item(item);
        let hash = convert::first_string(
            item,
            &["/hash", "/FileHash", "/audio_info/hash", "/hash_128"],
        )
        .to_ascii_lowercase();
        if !hash.is_empty() && !out.contains(&hash) {
            out.push(hash);
        }
    }
    out
}

pub fn get_snapshot(
    exec: &mut impl UpstreamExecutor,
    cookie: &Value,
    my_uid_override: Option<&str>,
    req: &ListenRoomRequest,
) -> Result<ListenSnapshot, (String, String)> {
    let (auth_uid, prepared) = require_auth(cookie)?;
    let my_uid = my_uid_override
        .and_then(parse_positive_uid)
        .unwrap_or(auth_uid);
    let room_id = req.roomId.trim();
    if room_id.is_empty() {
        return Err((
            "InvalidResponse".to_string(),
            "Listen-together room ID is required".to_string(),
        ));
    }

    let sync_body = exec
        .call(
            UpstreamTarget::Music,
            &json!({
                "operation": "sync_player",
                "room_id": room_id,
                "cookie": prepared,
            }),
        )
        .map_err(|(s, b)| map_http_error(s, &b, "Failed to sync listen-together state"))?;

    let list_body = exec
        .call(
            UpstreamTarget::Music,
            &json!({
                "operation": "playlist",
                "room_id": room_id,
                "pagesize": 50,
                "cookie": prepared,
            }),
        )
        .ok();

    let parsed_sync = parse_sync_player_state(&sync_body);
    let remote_hashes = list_body
        .as_ref()
        .map(parse_playlist_hashes)
        .unwrap_or_default();

    let now = now_ms();
    let mut guard = trackers().lock().unwrap();
    let tracker = guard.entry(room_id.to_string()).or_default();

    let command = parsed_sync.map(|(obs, operator, upstream_seq)| {
        let track_changed = tracker
            .last_remote_state
            .as_ref()
            .is_some_and(|prev| prev.track_id != obs.track_id);
        let status_changed = tracker
            .last_remote_state
            .as_ref()
            .is_some_and(|prev| prev.play_status != obs.play_status);
        let seek_jumped = tracker
            .last_remote_state
            .as_ref()
            .is_some_and(|prev| prev.position_ms.abs_diff(obs.position_ms) > 5_000);
        let state_changed = tracker.last_remote_state.is_none()
            || track_changed
            || status_changed
            || seek_jumped
            || (upstream_seq > 0 && upstream_seq > tracker.last_upstream_seq);

        if state_changed {
            tracker.server_seq = now.max(tracker.server_seq + 1).max(upstream_seq);
            tracker.last_upstream_seq = upstream_seq.max(tracker.last_upstream_seq);
            tracker.last_remote_state = Some(obs.clone());
        }

        let is_local_echo = tracker.last_local_cmd.as_ref().is_some_and(|local| {
            now.saturating_sub(local.sent_at_ms) <= ECHO_WINDOW_MS
                && local.play_status == obs.play_status
                && (local.track_id.is_none() || local.track_id == obs.track_id)
                && operator.as_deref().is_none_or(|op| op == my_uid)
        });

        let (user_id, client_seq) = if is_local_echo {
            let seq = tracker
                .last_local_cmd
                .as_ref()
                .map(|c| c.client_seq)
                .unwrap_or(0);
            (Some(my_uid.clone()), seq)
        } else {
            (operator, 0)
        };

        let action = if track_changed {
            "GOTO".to_string()
        } else if status_changed {
            obs.play_status.clone()
        } else if obs.track_id.is_some() && tracker.last_local_cmd.is_none() {
            "GOTO".to_string()
        } else {
            "PROGRESS".to_string()
        };

        ListenCommand {
            action,
            trackId: obs.track_id,
            positionMs: obs.position_ms,
            sequence: client_seq,
            playStatus: obs.play_status,
            formerTrackId: None,
            serverSequence: tracker.server_seq.max(1),
            userId: user_id,
        }
    });

    let playlist = if !remote_hashes.is_empty() || !tracker.versions.is_empty() {
        if remote_hashes != tracker.last_remote_queue {
            tracker.last_remote_queue = remote_hashes.clone();
            tracker.remote_queue_rev += 1;
            tracker
                .versions
                .insert("0".to_string(), tracker.remote_queue_rev);
        }
        let versions = tracker
            .versions
            .iter()
            .map(|(uid, ver)| ListenQueueVersion {
                userId: uid.clone(),
                version: *ver,
            })
            .collect();
        Some(ListenPlaylist {
            trackIds: remote_hashes,
            replace: true,
            versions,
        })
    } else {
        None
    };

    Ok(ListenSnapshot { command, playlist })
}

pub fn send_command(
    exec: &mut impl UpstreamExecutor,
    cookie: &Value,
    req: &ListenCommandRequest,
) -> Result<MutationResult, (String, String)> {
    let (_my_uid, prepared) = require_auth(cookie)?;
    let room_id = req.roomId.trim();
    if room_id.is_empty() {
        return Err((
            "InvalidResponse".to_string(),
            "Listen-together room ID is required".to_string(),
        ));
    }

    let action = req.command.action.trim().to_ascii_uppercase();
    match action.as_str() {
        "PLAY" | "PAUSE" | "PROGRESS" | "GOTO" => {}
        other => {
            return Err((
                "Runtime".to_string(),
                format!("Unsupported listen-together command action: {other}"),
            ))
        }
    }

    let play_status = if req.command.playStatus.trim().eq_ignore_ascii_case("PAUSE") {
        "PAUSE".to_string()
    } else {
        "PLAY".to_string()
    };

    let body = match action.as_str() {
        "GOTO" => {
            let hash = req
                .command
                .trackId
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    (
                        "Runtime".to_string(),
                        "GOTO listen-together command requires a track ID".to_string(),
                    )
                })?
                .to_ascii_lowercase();
            let mix_map = resolve_mixsong_ids(exec, &prepared, std::slice::from_ref(&hash));
            let mix = mix_map.get(&hash).cloned().unwrap_or_default();
            let res = exec
                .call(
                    UpstreamTarget::Music,
                    &json!({
                        "operation": "switch_song",
                        "room_id": room_id,
                        "hash": hash,
                        "mixsongid": mix,
                        "act_type": 1,
                        "is_auto": 0,
                        "cookie": prepared,
                    }),
                )
                .map_err(|(s, b)| map_http_error(s, &b, "Failed to switch song in room"))?;
            if play_status == "PAUSE" {
                let _ = exec.call(
                    UpstreamTarget::Music,
                    &json!({
                        "operation": "player_operation",
                        "room_id": room_id,
                        "action": 3,
                        "pause": 1,
                        "cookie": prepared,
                    }),
                );
            }
            res
        }
        "PLAY" | "PAUSE" => {
            let pause = if action == "PAUSE" || play_status == "PAUSE" {
                1
            } else {
                2
            };
            exec.call(
                UpstreamTarget::Music,
                &json!({
                    "operation": "player_operation",
                    "room_id": room_id,
                    "action": 3,
                    "pause": pause,
                    "cookie": prepared,
                }),
            )
            .map_err(|(s, b)| map_http_error(s, &b, "Failed to update playback state in room"))?
        }
        "PROGRESS" => exec
            .call(
                UpstreamTarget::Music,
                &json!({
                    "operation": "player_operation",
                    "room_id": room_id,
                    "action": 2,
                    "progress": req.command.positionMs.max(0),
                    "cookie": prepared,
                }),
            )
            .map_err(|(s, b)| map_http_error(s, &b, "Failed to seek playback in room"))?,
        _ => unreachable!(),
    };

    if !upstream_ok(&body) {
        return Err(map_business_error(
            &body,
            "Failed to send listen-together command",
        ));
    }

    let now = now_ms();
    let mut guard = trackers().lock().unwrap();
    let tracker = guard.entry(room_id.to_string()).or_default();
    tracker.last_local_cmd = Some(LocalCommandEcho {
        track_id: req
            .command
            .trackId
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty()),
        play_status,
        client_seq: req.command.sequence,
        sent_at_ms: now,
    });

    Ok(MutationResult {
        success: true,
        id: Some(room_id.to_string()),
    })
}

pub fn sync_queue(
    exec: &mut impl UpstreamExecutor,
    cookie: &Value,
    req: &ListenQueueRequest,
) -> Result<MutationResult, (String, String)> {
    let (auth_uid, prepared) = require_auth(cookie)?;
    let room_id = req.roomId.trim();
    if room_id.is_empty() {
        return Err((
            "InvalidResponse".to_string(),
            "Listen-together room ID is required".to_string(),
        ));
    }

    let action = req.action.trim().to_ascii_uppercase();
    match action.as_str() {
        "REPLACE" | "ADD" | "DELETE" => {}
        other => {
            return Err((
                "Runtime".to_string(),
                format!("Unsupported listen-together queue action: {other}"),
            ))
        }
    }

    let normalized_ids: Vec<String> = req
        .trackIds
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    match action.as_str() {
        "ADD" => {
            if !normalized_ids.is_empty() {
                let audios = build_audios_payload(exec, &prepared, &normalized_ids);
                let body = exec
                    .call(
                        UpstreamTarget::Music,
                        &json!({
                            "operation": "music_add",
                            "room_id": room_id,
                            "action": 4,
                            "sendall": 1,
                            "audios": audios,
                            "cookie": prepared,
                        }),
                    )
                    .map_err(|(s, b)| map_http_error(s, &b, "Failed to add songs to room queue"))?;
                if !upstream_ok(&body) {
                    return Err(map_business_error(
                        &body,
                        "Failed to add songs to room queue",
                    ));
                }
            }
        }
        "DELETE" => {
            let mix_map = resolve_mixsong_ids(exec, &prepared, &normalized_ids);
            for hash in &normalized_ids {
                let mix = mix_map.get(hash).cloned().unwrap_or_default();
                let body = exec
                    .call(
                        UpstreamTarget::Music,
                        &json!({
                            "operation": "remove_song",
                            "room_id": room_id,
                            "hash": hash,
                            "mixsongid": mix,
                            "cookie": prepared,
                        }),
                    )
                    .map_err(|(s, b)| {
                        map_http_error(s, &b, "Failed to remove song from room queue")
                    })?;
                if !upstream_ok(&body) {
                    return Err(map_business_error(
                        &body,
                        "Failed to remove song from room queue",
                    ));
                }
            }
        }
        "REPLACE" => {
            let prev_queue = trackers()
                .lock()
                .unwrap()
                .get(room_id)
                .map(|t| t.last_remote_queue.clone())
                .unwrap_or_default();

            let wanted: HashSet<&str> = normalized_ids.iter().map(String::as_str).collect();
            let existing: HashSet<&str> = prev_queue.iter().map(String::as_str).collect();
            let to_remove: Vec<String> = prev_queue
                .iter()
                .filter(|h| !wanted.contains(h.as_str()))
                .cloned()
                .collect();
            let to_add: Vec<String> = normalized_ids
                .iter()
                .filter(|h| !existing.contains(h.as_str()))
                .cloned()
                .collect();

            if prev_queue.is_empty() && !normalized_ids.is_empty() {
                let audios = build_audios_payload(exec, &prepared, &normalized_ids);
                let body = exec
                    .call(
                        UpstreamTarget::Music,
                        &json!({
                            "operation": "initialize",
                            "room_id": room_id,
                            "sendall": 1,
                            "audios": audios,
                            "cookie": prepared,
                        }),
                    )
                    .map_err(|(s, b)| {
                        map_http_error(s, &b, "Failed to initialize room queue")
                    })?;
                if !upstream_ok(&body) {
                    return Err(map_business_error(&body, "Failed to initialize room queue"));
                }
            } else {
                if !to_remove.is_empty() {
                    let mix_map = resolve_mixsong_ids(exec, &prepared, &to_remove);
                    for hash in &to_remove {
                        let mix = mix_map.get(hash).cloned().unwrap_or_default();
                        let _ = exec.call(
                            UpstreamTarget::Music,
                            &json!({
                                "operation": "remove_song",
                                "room_id": room_id,
                                "hash": hash,
                                "mixsongid": mix,
                                "cookie": prepared,
                            }),
                        );
                    }
                }
                if !to_add.is_empty() {
                    let audios = build_audios_payload(exec, &prepared, &to_add);
                    let body = exec
                        .call(
                            UpstreamTarget::Music,
                            &json!({
                                "operation": "music_add",
                                "room_id": room_id,
                                "action": 4,
                                "sendall": 1,
                                "audios": audios,
                                "cookie": prepared,
                            }),
                        )
                        .map_err(|(s, b)| {
                            map_http_error(s, &b, "Failed to update room queue")
                        })?;
                    if !upstream_ok(&body) {
                        return Err(map_business_error(&body, "Failed to update room queue"));
                    }
                }
            }
        }
        _ => unreachable!(),
    }

    let version_uid = parse_positive_uid(&req.userId).unwrap_or(auth_uid);
    let mut guard = trackers().lock().unwrap();
    let tracker = guard.entry(room_id.to_string()).or_default();
    if action == "REPLACE" {
        tracker.last_remote_queue = normalized_ids;
    }
    tracker.versions.insert(version_uid, req.version);

    Ok(MutationResult {
        success: true,
        id: Some(room_id.to_string()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockUpstream {
        calls: Vec<(String, Value)>,
        handler: Box<dyn FnMut(UpstreamTarget, &Value) -> Result<Value, (u16, Value)>>,
    }

    impl UpstreamExecutor for MockUpstream {
        fn call(&mut self, target: UpstreamTarget, payload: &Value) -> Result<Value, (u16, Value)> {
            let op = payload
                .get("operation")
                .and_then(Value::as_str)
                .unwrap_or("audio")
                .to_string();
            self.calls.push((op, payload.clone()));
            (self.handler)(target, payload)
        }
    }

    fn auth_cookie() -> Value {
        json!({ "userid": "1234567890", "token": "tok_test" })
    }

    #[test]
    fn test_listen_together_requires_authentication() {
        let mut mock = MockUpstream {
            calls: Vec::new(),
            handler: Box::new(|_, _| Ok(json!({ "status": 1 }))),
        };
        let err = get_status(&mut mock, &json!({})).unwrap_err();
        assert_eq!(err.0, "Authentication");
    }

    #[test]
    fn test_create_room_accepts_cookie_string_credential() {
        let mut mock = MockUpstream {
            calls: Vec::new(),
            handler: Box::new(|target, payload| {
                let op = payload.get("operation").and_then(Value::as_str).unwrap_or("");
                match (target, op) {
                    (UpstreamTarget::Room, "create") => Ok(json!({
                        "status": 1,
                        "data": { "group_id": "555111222" }
                    })),
                    _ => Ok(json!({ "status": 1 })),
                }
            }),
        };
        let room = create_room(
            &mut mock,
            &json!("token=tok_str; userid=2489811067; vip_type=6"),
        )
        .expect("cookie string credential should be accepted");
        assert_eq!(room.id, "555111222");
        assert_eq!(room.creatorId.as_deref(), Some("2489811067"));
    }

    #[test]
    fn test_create_check_accept_and_end_room_lifecycle() {
        let mut mock = MockUpstream {
            calls: Vec::new(),
            handler: Box::new(|target, payload| {
                let op = payload.get("operation").and_then(Value::as_str).unwrap_or("");
                match (target, op) {
                    (UpstreamTarget::Room, "create") => Ok(json!({
                        "status": 1,
                        "data": { "groupid": "987654321" }
                    })),
                    (UpstreamTarget::Room, "state") => Ok(json!({
                        "status": 1,
                        "data": { "room_id": "987654321", "creator_userid": "1234567890", "room_status": 1 }
                    })),
                    (UpstreamTarget::Music, "detail") => Ok(json!({
                        "status": 1,
                        "data": { "roomid": "987654321", "userid": "1234567890" }
                    })),
                    (UpstreamTarget::Music, "members") => Ok(json!({
                        "status": 1,
                        "data": { "list": [{ "userid": "1234567890", "nickname": "Alice" }] }
                    })),
                    (UpstreamTarget::Room, "join") => Ok(json!({
                        "status": 1,
                        "data": { "groupid": "987654321" }
                    })),
                    (UpstreamTarget::Room, "dismiss") => Ok(json!({ "status": 1 })),
                    _ => Ok(json!({ "status": 1 })),
                }
            }),
        };

        let cookie = auth_cookie();
        let created = create_room(&mut mock, &cookie).expect("create_room");
        assert_eq!(created.id, "987654321");
        assert_eq!(created.creatorId.as_deref(), Some("1234567890"));
        assert_eq!(created.members[0].user.nickname, "Alice");

        let checked = check_room(
            &mut mock,
            &cookie,
            &ListenInvitationRequest {
                roomId: "987654321".into(),
                inviterId: "1234567890".into(),
            },
        )
        .expect("check_room");
        assert!(checked.joinable);

        let joined = accept_invitation(
            &mut mock,
            &cookie,
            &ListenInvitationRequest {
                roomId: "987654321".into(),
                inviterId: "1234567890".into(),
            },
        )
        .expect("accept_invitation");
        assert_eq!(joined.id, "987654321");

        let ended = end_room(
            &mut mock,
            &cookie,
            &ListenRoomRequest {
                roomId: "987654321".into(),
            },
        )
        .expect("end_room");
        assert!(ended.success);
        assert!(mock.calls.iter().any(|(op, _)| op == "dismiss"));
    }

    #[test]
    fn test_command_resolves_mixsongid_and_snapshot_tracks_echo() {
        let room_id = "room_echo_test_1";
        trackers().lock().unwrap().remove(room_id);
        let hash = "aabbccddeeff00112233445566778899".to_string();

        let mut mock = MockUpstream {
            calls: Vec::new(),
            handler: Box::new(move |target, payload| {
                let op = payload.get("operation").and_then(Value::as_str).unwrap_or("");
                match (target, op) {
                    (UpstreamTarget::AudioDetail, _) => Ok(json!({
                        "status": 1,
                        "data": [{ "hash": "aabbccddeeff00112233445566778899", "album_audio_id": 555666 }]
                    })),
                    (UpstreamTarget::Music, "switch_song") => Ok(json!({ "status": 1 })),
                    (UpstreamTarget::Music, "initialize") => Ok(json!({ "status": 1 })),
                    (UpstreamTarget::Music, "sync_player") => Ok(json!({
                        "status": 1,
                        "data": {
                            "hash": "aabbccddeeff00112233445566778899",
                            "pause": 2,
                            "progress": 12000,
                            "userid": "1234567890"
                        }
                    })),
                    (UpstreamTarget::Music, "playlist") => Ok(json!({
                        "status": 1,
                        "data": {
                            "list": [{ "hash": "aabbccddeeff00112233445566778899", "mixsongid": 555666 }]
                        }
                    })),
                    _ => Ok(json!({ "status": 1 })),
                }
            }),
        };

        let cookie = auth_cookie();
        let q_res = sync_queue(
            &mut mock,
            &cookie,
            &ListenQueueRequest {
                roomId: room_id.into(),
                trackIds: vec![hash.clone()],
                version: 3,
                userId: "1234567890".into(),
                action: "REPLACE".into(),
            },
        )
        .expect("sync_queue");
        assert!(q_res.success);

        let cmd_res = send_command(
            &mut mock,
            &cookie,
            &ListenCommandRequest {
                roomId: room_id.into(),
                command: ListenCommand {
                    action: "GOTO".into(),
                    trackId: Some(hash.clone()),
                    positionMs: 0,
                    sequence: 42,
                    playStatus: "PLAY".into(),
                    formerTrackId: None,
                    serverSequence: 0,
                    userId: None,
                },
            },
        )
        .expect("send_command");
        assert!(cmd_res.success);
        let switch_call = mock
            .calls
            .iter()
            .find(|(op, _)| op == "switch_song")
            .expect("switch_song called");
        assert_eq!(switch_call.1["mixsongid"], json!("555666"));

        let snap = get_snapshot(
            &mut mock,
            &cookie,
            Some("1234567890"),
            &ListenRoomRequest {
                roomId: room_id.into(),
            },
        )
        .expect("get_snapshot");
        let cmd = snap.command.expect("command present");
        assert_eq!(cmd.trackId.as_deref(), Some(hash.as_str()));
        assert_eq!(cmd.sequence, 42);
        assert_eq!(cmd.userId.as_deref(), Some("1234567890"));
        assert!(cmd.serverSequence > 0);
        let pl = snap.playlist.expect("playlist present");
        assert_eq!(pl.trackIds, vec![hash]);
        assert!(pl
            .versions
            .iter()
            .any(|v| v.userId == "1234567890" && v.version == 3));

        trackers().lock().unwrap().remove(room_id);
    }
}
