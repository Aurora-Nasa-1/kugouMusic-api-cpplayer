//! 曲风标签（`styles.tags` / `styles.tracks`）与曲目标签（`tracks.tags`）。
//!
//! 上游行为（实测）：
//! - `POST /everydayrec.service/everyday_style_recommend`（默认网关，android 签名）：
//!   - `data.tag_info` 是分组标签目录：`[{ name: "风格", child: [{ id: "S14", name: "华语流行" }, ...] }, ...]`，
//!     共 4 组（风格 / 语种 / 心情 / 场景），子标签 id 以 S/L/M/C 开头；
//!   - `data.song_list` 是该 `tagids` 下的曲目（最多 30 首）。上游不认 page/offset
//!     参数，同一 tagids 的返回顺序稳定，因此游标 `o:<offset>` 对同一列表切片分页；
//!   - 未知 tagids 会被上游静默回落到默认标签（S14），所以调用前必须用目录校验。
//! - 歌曲详情 `/v1/audio/audio` 只返回 `language`（如「国语」），没有曲风/心情字段；
//!   曲风推荐列表里的歌曲自带 `tags: [{ tag_id, parent_id, tag_name }]`，浏览时
//!   顺手缓存，`getTrackTags` 命中缓存时返回完整标签，否则退回详情页的语种标签。

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, MutexGuard, OnceLock};

use serde_json::{json, Value};

use crate::cache::now_epoch_secs;
use crate::request::{ModuleResponse, RequestOptions};
use crate::sdk::convert;
use crate::sdk::wire_models::{
    IdRequest, StyleTag, StyleTagPage, StyleTrackPage, StyleTracksRequest, Track, TrackTag,
    TrackTags,
};

const STYLE_RECOMMEND_PATH: &str = "/everydayrec.service/everyday_style_recommend";
const DEFAULT_LIMIT: i32 = 30;
const MAX_LIMIT: i32 = 500;
const MAX_TAGS: usize = 500;
const MAX_TRACK_TAGS: usize = 32;
const CURSOR_PREFIX: &str = "o:";
const CATALOG_TTL_SECS: i64 = 600;
const SONG_LIST_TTL_SECS: i64 = 60;
const TRACK_TAGS_TTL_SECS: i64 = 30 * 60;
const MAX_CACHED_SONG_LISTS: usize = 32;
const MAX_CACHED_TRACK_TAGS: usize = 4096;

const GROUP_STYLE: &str = "group:style";
const GROUP_LANGUAGE: &str = "group:language";
const GROUP_MOOD: &str = "group:mood";
const GROUP_SCENE: &str = "group:scene";

/// 目录里的语种标签 id 兜底（目录拉取失败时仍能给曲目挂上语种标签）。
const LANGUAGE_TAG_FALLBACK: [(&str, &str); 6] = [
    ("国语", "L1"),
    ("英语", "L2"),
    ("日语", "L3"),
    ("韩语", "L4"),
    ("粤语", "L5"),
    ("泰语", "L11"),
];

static CATALOG_CACHE: OnceLock<Mutex<Option<(i64, Vec<StyleTag>)>>> = OnceLock::new();
static SONG_LIST_CACHE: OnceLock<Mutex<HashMap<String, (i64, Vec<Value>)>>> = OnceLock::new();
static TRACK_TAG_CACHE: OnceLock<Mutex<HashMap<String, (i64, Vec<TrackTag>)>>> = OnceLock::new();

fn catalog_cache() -> MutexGuard<'static, Option<(i64, Vec<StyleTag>)>> {
    CATALOG_CACHE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn song_list_cache() -> MutexGuard<'static, HashMap<String, (i64, Vec<Value>)>> {
    SONG_LIST_CACHE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn track_tag_cache() -> MutexGuard<'static, HashMap<String, (i64, Vec<TrackTag>)>> {
    TRACK_TAG_CACHE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn group_identity(name: &str) -> Option<(&'static str, &'static str)> {
    match name.trim() {
        "风格" => Some((GROUP_STYLE, "Style")),
        "语种" => Some((GROUP_LANGUAGE, "Language")),
        "心情" => Some((GROUP_MOOD, "Mood")),
        "场景" => Some((GROUP_SCENE, "Scene")),
        _ => None,
    }
}

fn non_empty(value: Option<&Value>) -> Option<String> {
    value
        .and_then(convert::value_to_string)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// `data.tag_info` → 分组目录（组为 level 1，子标签为 level 2，顺序与上游一致）。
pub fn parse_style_tags(tag_info: &Value) -> Vec<StyleTag> {
    let Some(groups) = tag_info.as_array() else {
        return Vec::new();
    };
    let mut items = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (index, group) in groups.iter().enumerate() {
        if items.len() >= MAX_TAGS {
            break;
        }
        let Some(name) = non_empty(group.get("name")) else {
            continue;
        };
        let (fixed_id, english) = match group_identity(&name) {
            Some((id, english)) => (Some(id.to_string()), Some(english.to_string())),
            None => (None, None),
        };
        let mut group_id = fixed_id.unwrap_or_else(|| format!("group:{name}"));
        if !seen.insert(group_id.clone()) {
            group_id = format!("group:{index}:{name}");
            if !seen.insert(group_id.clone()) {
                continue;
            }
        }
        items.push(StyleTag {
            id: group_id.clone(),
            name,
            englishName: english,
            parentId: None,
            level: 1,
        });
        let Some(children) = group.get("child").and_then(Value::as_array) else {
            continue;
        };
        for child in children {
            if items.len() >= MAX_TAGS {
                break;
            }
            let Some(id) = non_empty(child.get("id")) else {
                continue;
            };
            let Some(child_name) = non_empty(child.get("name")) else {
                continue;
            };
            if !seen.insert(id.clone()) {
                continue;
            }
            let english = non_empty(child.get("enName"))
                .or_else(|| non_empty(child.get("englishName")));
            items.push(StyleTag {
                id,
                name: child_name,
                englishName: english,
                parentId: Some(group_id.clone()),
                level: 2,
            });
        }
    }
    items
}

/// 酷狗自有图片域名升级为 HTTPS（与兼容层 `standard_cover` 一致，避免明文图片被拦）。
fn upgrade_kugou_cover(raw: &str) -> String {
    let trimmed = raw.trim();
    let url = if trimmed.starts_with("//") {
        format!("https:{trimmed}")
    } else {
        trimmed.to_string()
    };
    if let Some(rest) = url.strip_prefix("http://") {
        let host = rest.split('/').next().unwrap_or("").to_ascii_lowercase();
        if host == "kgimg.com"
            || host.ends_with(".kgimg.com")
            || host == "kugou.com"
            || host.ends_with(".kugou.com")
        {
            return format!("https://{rest}");
        }
    }
    url
}

fn style_song_artist(song: &Value) -> String {
    let direct = convert::first_string(
        song,
        &["/author_name", "/SingerName", "/artist", "/singername"],
    );
    if !direct.is_empty() {
        return direct;
    }
    for key in ["singerinfo", "Singers", "singers"] {
        if let Some(arr) = song.get(key).and_then(Value::as_array) {
            let names: Vec<String> = arr
                .iter()
                .filter_map(|s| non_empty(s.get("name")))
                .collect();
            if !names.is_empty() {
                return names.join(" / ");
            }
        }
    }
    String::new()
}

/// 曲风推荐列表里的歌曲对象 → 宿主 Track（`time_length` 为秒，封面占位符由
/// `convert::sanitize_http_url` 统一替换）。
pub fn style_song_to_track(song: &Value) -> Option<Track> {
    let hash = convert::first_string(song, &["/hash", "/hash_128", "/FileHash", "/id"]);
    if hash.trim().is_empty() {
        return None;
    }
    let raw_duration = convert::first_i64(
        song,
        &["/time_length", "/timelength", "/duration", "/timelength_320"],
    );
    let duration_ms = if raw_duration <= 0 {
        0
    } else if raw_duration >= 10_000 {
        raw_duration
    } else {
        raw_duration.saturating_mul(1000)
    };
    let raw_cover = convert::first_string(
        song,
        &["/sizable_cover", "/trans_param/union_cover", "/Image", "/img", "/cover"],
    );
    let normalized = json!({
        "id": hash.trim().to_lowercase(),
        "title": convert::first_string(
            song,
            &["/songname", "/ori_audio_name", "/filename", "/audio_name", "/name", "/SongName"],
        ),
        "artist": style_song_artist(song),
        "duration": duration_ms,
        "album": convert::first_string(song, &["/album_name", "/AlbumName", "/albumname"]),
        "coverUrl": upgrade_kugou_cover(&raw_cover),
        "albumId": convert::first_string(song, &["/album_id", "/albumid", "/albumId"]),
        "mvId": convert::first_i64(song, &["/mv_id", "/mvid", "/video_id", "/MvId", "/videoId"]),
    });
    convert::to_track(&normalized)
}

/// 解析游标：空 → 0；接受 `o:<offset>` 或纯数字偏移。
pub fn parse_cursor(cursor: Option<&str>) -> Result<usize, (String, String)> {
    let Some(raw) = cursor.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(0);
    };
    let digits = raw.strip_prefix(CURSOR_PREFIX).unwrap_or(raw);
    digits.parse::<usize>().map_err(|_| {
        (
            "InvalidResponse".to_string(),
            format!("Invalid style track cursor: {raw}"),
        )
    })
}

/// 对上游返回的完整曲目列表按 offset/limit 切片，游标指向下一次的起始下标。
pub fn build_style_track_page(songs: &[Value], offset: usize, limit: usize) -> StyleTrackPage {
    let total = songs.len();
    let start = offset.min(total);
    let end = start.saturating_add(limit).min(total);
    let items: Vec<Track> = songs[start..end]
        .iter()
        .filter_map(style_song_to_track)
        .collect();
    let has_more = end < total;
    StyleTrackPage {
        items,
        total: Some(total as i64),
        hasMore: Some(has_more),
        nextCursor: if has_more {
            Some(format!("{CURSOR_PREFIX}{end}"))
        } else {
            None
        },
    }
}

fn tag_category_for_root(root: &str) -> Option<&'static str> {
    match root {
        "3" => Some("style"),
        "4" | "6" => Some("mood"),
        "7" => Some("language"),
        _ => None,
    }
}

/// 歌曲对象的 `tags` 数组 → 宿主 TrackTag（按顶层父标签归类：3 风格 / 4、6 心情 / 7 语种）。
pub fn tags_from_song(song: &Value) -> Vec<TrackTag> {
    let Some(raw_tags) = song.get("tags").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut parents: HashMap<String, String> = HashMap::new();
    for tag in raw_tags {
        let id = convert::first_string(tag, &["/tag_id"]);
        if !id.is_empty() {
            parents.insert(id, convert::first_string(tag, &["/parent_id"]));
        }
    }
    let mut out = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    for tag in raw_tags {
        if out.len() >= MAX_TRACK_TAGS {
            break;
        }
        let Some(name) = non_empty(tag.get("tag_name")) else {
            continue;
        };
        let tag_id = convert::first_string(tag, &["/tag_id"]);
        let mut root = convert::first_string(tag, &["/parent_id"]);
        let mut hops = 0;
        while !root.is_empty() && root != "0" && hops < 8 {
            match parents.get(&root) {
                Some(next) if next != &root => {
                    root = next.clone();
                    hops += 1;
                }
                _ => break,
            }
        }
        let Some(category) = tag_category_for_root(&root) else {
            continue;
        };
        if !seen.insert((category.to_string(), name.clone())) {
            continue;
        }
        out.push(TrackTag {
            name,
            category: category.to_string(),
            tagId: if tag_id.is_empty() { None } else { Some(tag_id) },
        });
    }
    out
}

/// 详情页 `language` → 语种标签（优先回链目录里的 L* id，目录缺失时用静态兜底）。
pub fn language_track_tag(language: &str, catalog: &[StyleTag]) -> Option<TrackTag> {
    let name = language.trim();
    if name.is_empty() {
        return None;
    }
    let catalog_id = catalog
        .iter()
        .find(|tag| tag.parentId.as_deref() == Some(GROUP_LANGUAGE) && tag.name == name)
        .map(|tag| tag.id.clone());
    let tag_id = catalog_id.or_else(|| {
        LANGUAGE_TAG_FALLBACK
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, id)| (*id).to_string())
    });
    Some(TrackTag {
        name: name.to_string(),
        category: "language".to_string(),
        tagId: tag_id,
    })
}

/// 目录里的分组 id 解析到首个子标签；子标签 id 原样返回；未知 id → None。
pub fn resolve_tag_id(tag_id: &str, catalog: &[StyleTag]) -> Option<String> {
    if catalog
        .iter()
        .any(|tag| tag.id == tag_id && tag.parentId.is_none())
    {
        return catalog
            .iter()
            .find(|tag| tag.parentId.as_deref() == Some(tag_id))
            .map(|tag| tag.id.clone());
    }
    catalog
        .iter()
        .any(|tag| tag.id == tag_id)
        .then(|| tag_id.to_string())
}

fn upstream_failure(body: &Value) -> Option<(String, String)> {
    let error_code = body
        .get("error_code")
        .or_else(|| body.get("errcode"))
        .and_then(convert::value_to_i64)
        .unwrap_or(0);
    let status = body.get("status").and_then(convert::value_to_i64);
    let failed = error_code != 0 || status.is_some_and(|s| s != 1 && s != 200);
    if !failed {
        return None;
    }
    let code = if error_code != 0 {
        error_code
    } else {
        status.unwrap_or(0)
    };
    let message = convert::first_string(body, &["/errmsg", "/error_msg", "/msg", "/message", "/error"]);
    let message = if message.is_empty() {
        format!("Upstream request failed with code {code}")
    } else {
        message
    };
    let category = match code {
        401 | 403 => "Authentication",
        404 => "NotFound",
        429 => "RateLimit",
        500..=599 => "Network",
        _ => "Runtime",
    };
    Some((category.to_string(), message))
}

fn transport_failure(resp: &ModuleResponse) -> (String, String) {
    let body = resp.body.to_json();
    let message = convert::first_string(&body, &["/msg", "/message", "/errmsg", "/error"]);
    let message = if message.is_empty() {
        format!("Upstream request failed with HTTP status {}", resp.status)
    } else {
        message
    };
    ("Network".to_string(), message)
}

fn fetch_style_recommend(tag_ids: &str) -> Result<Value, (String, String)> {
    let opts = RequestOptions::new(STYLE_RECOMMEND_PATH)
        .post(STYLE_RECOMMEND_PATH)
        .params(json!({ "tagids": tag_ids }))
        .json_body(json!({ "platform": "android" }))
        .encrypt_type("android");
    let response = crate::request::create_request(&opts).map_err(|resp| transport_failure(&resp))?;
    let body = response.body.to_json();
    if let Some(failure) = upstream_failure(&body) {
        return Err(failure);
    }
    Ok(body)
}

fn load_catalog(force: bool) -> Result<Vec<StyleTag>, (String, String)> {
    let now = now_epoch_secs() as i64;
    if !force {
        let cached = catalog_cache()
            .as_ref()
            .filter(|(ts, _)| now.saturating_sub(*ts) < CATALOG_TTL_SECS)
            .map(|(_, items)| items.clone());
        if let Some(items) = cached {
            return Ok(items);
        }
    }
    let body = fetch_style_recommend("")?;
    let items = parse_style_tags(body.pointer("/data/tag_info").unwrap_or(&Value::Null));
    if items.is_empty() {
        return Err((
            "InvalidResponse".to_string(),
            "Upstream returned an empty style tag catalog".to_string(),
        ));
    }
    *catalog_cache() = Some((now, items.clone()));
    Ok(items)
}

fn remember_song_tags(songs: &[Value]) {
    let now = now_epoch_secs() as i64;
    let mut cache = track_tag_cache();
    for song in songs {
        let hash = convert::first_string(song, &["/hash", "/hash_128", "/FileHash"]).to_lowercase();
        if hash.is_empty() {
            continue;
        }
        let tags = tags_from_song(song);
        if tags.is_empty() {
            continue;
        }
        if cache.len() >= MAX_CACHED_TRACK_TAGS && !cache.contains_key(&hash) {
            cache.clear();
        }
        cache.insert(hash, (now, tags));
    }
}

fn load_style_songs(tag_id: &str) -> Result<Vec<Value>, (String, String)> {
    let now = now_epoch_secs() as i64;
    {
        let cache = song_list_cache();
        if let Some((ts, songs)) = cache.get(tag_id) {
            if now.saturating_sub(*ts) < SONG_LIST_TTL_SECS {
                return Ok(songs.clone());
            }
        }
    }
    let body = fetch_style_recommend(tag_id)?;
    let songs: Vec<Value> = body
        .pointer("/data/song_list")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    remember_song_tags(&songs);
    {
        let mut cache = song_list_cache();
        if cache.len() >= MAX_CACHED_SONG_LISTS && !cache.contains_key(tag_id) {
            cache.clear();
        }
        cache.insert(tag_id.to_string(), (now, songs.clone()));
    }
    Ok(songs)
}

fn cached_track_tags(key: &str) -> Option<Vec<TrackTag>> {
    let now = now_epoch_secs() as i64;
    let cache = track_tag_cache();
    cache
        .get(key)
        .filter(|(ts, _)| now.saturating_sub(*ts) < TRACK_TAGS_TTL_SECS)
        .map(|(_, tags)| tags.clone())
}

fn fetch_song_detail(id: &str, cookie: &Value) -> Result<Option<Value>, (String, String)> {
    crate::device::ensure_registered();
    let mut cookie = if cookie.is_object() {
        cookie.clone()
    } else {
        json!({})
    };
    crate::device::merge_device_identity(&mut cookie);
    let q = json!({ "hash": id, "cookie": cookie });
    let ctx = crate::modules::Ctx {
        ip: String::new(),
        body_bytes: None,
    };
    let response = match crate::modules::audio::handle(&q, &ctx) {
        Ok(r) => r,
        Err(r) => return Err(transport_failure(&r)),
    };
    let body = response.body.to_json();
    if let Some(failure) = upstream_failure(&body) {
        return Err(failure);
    }
    let data = body.get("data");
    let song = match data {
        Some(Value::Array(items)) => items.first().cloned(),
        Some(Value::Object(_)) => data.cloned(),
        _ => None,
    };
    Ok(song)
}

/// `styles.tags`：曲风标签目录（分组 + 子标签）。
pub fn get_style_tags() -> Result<StyleTagPage, (String, String)> {
    let items = load_catalog(false)?;
    Ok(StyleTagPage { items })
}

/// `styles.tracks`：某曲风标签下的曲目分页。
pub fn get_style_tracks(req: &StyleTracksRequest) -> Result<StyleTrackPage, (String, String)> {
    let raw_tag = req.tagId.trim();
    if raw_tag.is_empty() || raw_tag.chars().count() > 128 {
        return Err((
            "InvalidResponse".to_string(),
            "Style tag ID must be nonblank and at most 128 characters".to_string(),
        ));
    }
    let offset = parse_cursor(req.cursor.as_deref())?;
    let limit = if req.limit <= 0 {
        DEFAULT_LIMIT
    } else {
        req.limit.min(MAX_LIMIT)
    } as usize;

    let catalog = load_catalog(false)?;
    let resolved = resolve_tag_id(raw_tag, &catalog).ok_or_else(|| {
        (
            "NotFound".to_string(),
            format!("Unknown style tag: {raw_tag}"),
        )
    })?;
    let songs = load_style_songs(&resolved)?;
    Ok(build_style_track_page(&songs, offset, limit))
}

/// `tracks.tags`：曲目标签（曲风/心情优先取缓存，否则退回详情页语种标签）。
pub fn get_track_tags(req: &IdRequest, cookie: &Value) -> Result<TrackTags, (String, String)> {
    let raw_id = req.id.trim();
    if raw_id.is_empty() || raw_id.chars().count() > 1024 {
        return Err((
            "InvalidResponse".to_string(),
            "Track ID must be nonblank and at most 1024 characters".to_string(),
        ));
    }
    let key = raw_id.to_lowercase();
    if let Some(tags) = cached_track_tags(&key) {
        if !tags.is_empty() {
            return Ok(TrackTags {
                id: req.id.clone(),
                tags,
            });
        }
    }
    let detail = fetch_song_detail(raw_id, cookie)?;
    let mut tags = detail.as_ref().map(tags_from_song).unwrap_or_default();
    let language = detail
        .as_ref()
        .map(|song| convert::first_string(song, &["/language", "/lang"]))
        .unwrap_or_default();
    if let Some(language_tag) = language_track_tag(&language, &load_catalog(false).unwrap_or_default()) {
        let exists = tags
            .iter()
            .any(|tag| tag.category == language_tag.category && tag.name == language_tag.name);
        if !exists {
            tags.push(language_tag);
        }
    }
    tags.truncate(MAX_TRACK_TAGS);
    Ok(TrackTags {
        id: req.id.clone(),
        tags,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_tag_info() -> Value {
        json!([
            {
                "name": "风格",
                "child": [
                    { "id": "S14", "name": "华语流行", "default": 1 },
                    { "id": "S9", "name": "DJ" }
                ]
            },
            {
                "name": "语种",
                "child": [
                    { "id": "L1", "name": "国语" },
                    { "id": "L5", "name": "粤语" }
                ]
            },
            {
                "name": "心情",
                "child": [{ "id": "M1", "name": "EMO" }]
            }
        ])
    }

    fn sample_song(hash: &str, name: &str) -> Value {
        json!({
            "hash": hash,
            "songname": name,
            "author_name": "歌手",
            "album_name": "专辑",
            "album_id": "12345",
            "time_length": 240,
            "sizable_cover": "http://imge.kugou.com/stdmusic/{size}/cover.jpg",
            "tags": [
                { "tag_id": "84", "parent_id": "7", "tag_name": "国语" },
                { "tag_id": "882", "parent_id": "3", "tag_name": "流行" },
                { "tag_id": "983", "parent_id": "1541", "tag_name": "国语流行" },
                { "tag_id": "1541", "parent_id": "882", "tag_name": "华语流行" },
                { "tag_id": "1701", "parent_id": "4", "tag_name": "抒情伤怀" },
                { "tag_id": "847", "parent_id": "0", "tag_name": "2017" }
            ]
        })
    }

    #[test]
    fn parse_style_tags_builds_groups_and_children() {
        let tags = parse_style_tags(&sample_tag_info());
        assert_eq!(tags.len(), 8);
        assert_eq!(tags[0].id, GROUP_STYLE);
        assert_eq!(tags[0].name, "风格");
        assert_eq!(tags[0].englishName.as_deref(), Some("Style"));
        assert_eq!(tags[0].parentId, None);
        assert_eq!(tags[0].level, 1);
        assert_eq!(tags[1].id, "S14");
        assert_eq!(tags[1].parentId.as_deref(), Some(GROUP_STYLE));
        assert_eq!(tags[1].level, 2);
        assert_eq!(tags[1].englishName, None);
        assert_eq!(tags[3].id, GROUP_LANGUAGE);
        assert_eq!(tags[4].id, "L1");
        assert_eq!(tags[4].parentId.as_deref(), Some(GROUP_LANGUAGE));
        assert_eq!(tags[6].id, GROUP_MOOD);
        assert_eq!(tags[7].id, "M1");
    }

    #[test]
    fn parse_style_tags_ignores_malformed_groups() {
        let tags = parse_style_tags(&json!([
            { "name": "", "child": [{ "id": "X1", "name": "无组" }] },
            { "name": "其它", "child": [{ "id": "", "name": "无效" }, { "id": "O1", "name": "其它子项" }] },
            { "name": "其它", "child": [{ "id": "O2", "name": "重复组" }] }
        ]));
        assert_eq!(tags.len(), 4);
        assert_eq!(tags[0].id, "group:其它");
        assert_eq!(tags[0].parentId, None);
        assert_eq!(tags[0].englishName, None);
        assert_eq!(tags[1].id, "O1");
        assert_eq!(tags[1].parentId.as_deref(), Some("group:其它"));
        assert_eq!(tags[2].id, "group:2:其它");
        assert_eq!(tags[2].parentId, None);
        assert_eq!(tags[3].id, "O2");
        assert_eq!(tags[3].parentId.as_deref(), Some("group:2:其它"));
    }

    #[test]
    fn style_song_conversion_maps_fields() {
        let track = style_song_to_track(&sample_song("B61DA7C979E580FF3350D098E1727FBF", "过季短袖")).unwrap();
        assert_eq!(track.id, "b61da7c979e580ff3350d098e1727fbf");
        assert_eq!(track.title, "过季短袖");
        assert_eq!(track.artists[0].name, "歌手");
        assert_eq!(track.album.as_deref(), Some("专辑"));
        assert_eq!(track.albumId.as_deref(), Some("12345"));
        assert_eq!(track.durationMs, 240_000);
        assert_eq!(
            track.coverUrl.as_deref(),
            Some("https://imge.kugou.com/stdmusic/400/cover.jpg")
        );
    }

    #[test]
    fn cursor_round_trip_and_validation() {
        assert_eq!(parse_cursor(None).unwrap(), 0);
        assert_eq!(parse_cursor(Some("")).unwrap(), 0);
        assert_eq!(parse_cursor(Some("o:30")).unwrap(), 30);
        assert_eq!(parse_cursor(Some("12")).unwrap(), 12);
        assert_eq!(parse_cursor(Some("o:-1")).unwrap_err().0, "InvalidResponse");
        assert_eq!(parse_cursor(Some("bad")).unwrap_err().0, "InvalidResponse");
    }

    #[test]
    fn style_track_page_slices_without_exceeding_limit() {
        let songs: Vec<Value> = (0..30)
            .map(|i| sample_song(&format!("{i:032x}"), &format!("曲目{i}")))
            .collect();
        let page = build_style_track_page(&songs, 0, 10);
        assert_eq!(page.items.len(), 10);
        assert_eq!(page.total, Some(30));
        assert_eq!(page.hasMore, Some(true));
        assert_eq!(page.nextCursor.as_deref(), Some("o:10"));

        let page = build_style_track_page(&songs, 20, 10);
        assert_eq!(page.items.len(), 10);
        assert_eq!(page.hasMore, Some(false));
        assert_eq!(page.nextCursor, None);

        let page = build_style_track_page(&songs, 25, 10);
        assert_eq!(page.items.len(), 5);
        assert_eq!(page.hasMore, Some(false));
        assert_eq!(page.nextCursor, None);

        let page = build_style_track_page(&songs, 99, 10);
        assert!(page.items.is_empty());
        assert_eq!(page.total, Some(30));
        assert_eq!(page.hasMore, Some(false));

        let page = build_style_track_page(&songs, 0, 500);
        assert_eq!(page.items.len(), 30);
        assert_eq!(page.hasMore, Some(false));
    }

    #[test]
    fn tags_from_song_classifies_by_top_level_parent() {
        let tags = tags_from_song(&sample_song("aa", "x"));
        let pairs: Vec<(String, String, Option<String>)> = tags
            .into_iter()
            .map(|t| (t.category, t.name, t.tagId))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("language".to_string(), "国语".to_string(), Some("84".to_string())),
                ("style".to_string(), "流行".to_string(), Some("882".to_string())),
                ("style".to_string(), "国语流行".to_string(), Some("983".to_string())),
                ("style".to_string(), "华语流行".to_string(), Some("1541".to_string())),
                ("mood".to_string(), "抒情伤怀".to_string(), Some("1701".to_string())),
            ]
        );
    }

    #[test]
    fn language_tag_prefers_catalog_and_falls_back() {
        let catalog = parse_style_tags(&sample_tag_info());
        let tag = language_track_tag("国语", &catalog).unwrap();
        assert_eq!(tag.category, "language");
        assert_eq!(tag.tagId.as_deref(), Some("L1"));

        // 目录里没有泰语，退回静态兜底。
        let tag = language_track_tag("泰语", &catalog).unwrap();
        assert_eq!(tag.tagId.as_deref(), Some("L11"));

        let tag = language_track_tag("未知语种", &catalog).unwrap();
        assert_eq!(tag.tagId, None);
        assert!(language_track_tag("  ", &catalog).is_none());
    }

    #[test]
    fn resolve_tag_id_handles_groups_children_and_unknown() {
        let catalog = parse_style_tags(&sample_tag_info());
        assert_eq!(resolve_tag_id(GROUP_STYLE, &catalog).as_deref(), Some("S14"));
        assert_eq!(resolve_tag_id(GROUP_LANGUAGE, &catalog).as_deref(), Some("L1"));
        assert_eq!(resolve_tag_id("S9", &catalog).as_deref(), Some("S9"));
        assert_eq!(resolve_tag_id("nope", &catalog), None);
    }
}
