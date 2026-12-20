//! 酷狗 MV 适配层：对齐 kmp-sdk-v1 的 `mvs.get`、`mvs.resolve`、`artists.mvs`。
//!
//! 复用现有模块：
//! - `modules::video::handle_detail`（POST `/v1/video` on `kmr.service.kugou.com`）
//! - `modules::video::handle_url`（GET `/v2/interface/index` on `trackermv.kugou.com`）
//! - `modules::artist::handle_videos`（GET `/kmr/v1/author/videos` on `openapicdn.kugou.com`）

use crate::modules::{artist, video, Ctx};
use crate::request::ModuleResponse;
use crate::sdk::convert;
use crate::sdk::wire_models::{
    Artist, IdRequest, MediaResource, PagedIdRequest, VideoItem, VideoPage, VideoResolveRequest,
};
use serde_json::{json, Value};

const DEFAULT_LIMIT: i32 = 30;
const MAX_LIMIT: i32 = 100;

fn default_ctx() -> Ctx {
    Ctx {
        ip: String::new(),
        body_bytes: None,
    }
}

fn transport_failure(resp: &ModuleResponse) -> (String, String) {
    let status = resp.status;
    let body = resp.body.to_json();
    let category = match status {
        401 | 403 => "AuthRequired",
        404 => "NotFound",
        429 => "RateLimited",
        408 | 504 => "Timeout",
        _ => "Network",
    };
    let msg = body
        .get("msg")
        .or_else(|| body.get("message"))
        .or_else(|| body.get("error"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("Upstream HTTP {status}"));
    (category.to_string(), msg)
}

fn enriched_cookie(cookie: &Value) -> Value {
    let mut merged = if cookie.is_object() {
        cookie.clone()
    } else {
        json!({})
    };
    crate::device::merge_device_identity(&mut merged);
    merged
}

fn normalize_cover(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let expanded = trimmed
        .replace("{size}", "400")
        .replace("%7Bsize%7D", "400")
        .replace("%7bsize%7d", "400");
    let with_scheme = if expanded.starts_with("//") {
        format!("https:{expanded}")
    } else if let Some(rest) = expanded.strip_prefix("http://") {
        format!("https://{rest}")
    } else {
        expanded
    };
    convert::sanitize_http_url(&with_scheme)
}

fn is_hex_hash(value: &str) -> bool {
    let trimmed = value.trim();
    trimmed.len() == 32 && trimmed.bytes().all(|b| b.is_ascii_hexdigit())
}

fn duration_ms_from(val: &Value) -> i64 {
    let raw = convert::first_i64(
        val,
        &[
            "/durationMs",
            "/duration_ms",
            "/timelength",
            "/time_length",
            "/duration",
        ],
    );
    if raw <= 0 {
        0
    } else if raw >= 10_000 {
        raw
    } else {
        raw.saturating_mul(1000)
    }
}

fn creators_from(val: &Value) -> Vec<Artist> {
    for ptr in ["/authors", "/singers", "/creators", "/author_list"] {
        if let Some(arr) = val.pointer(ptr).and_then(Value::as_array) {
            let mut out = Vec::new();
            for entry in arr {
                let name = convert::first_string(
                    entry,
                    &["/author_name", "/singer_name", "/name", "/nickname"],
                );
                let name = name.trim();
                if name.is_empty() {
                    continue;
                }
                let id = convert::sanitize_id(&convert::first_string(
                    entry,
                    &["/author_id", "/singer_id", "/id"],
                ));
                out.push(Artist {
                    id,
                    name: name.to_string(),
                });
                if out.len() >= 64 {
                    break;
                }
            }
            if !out.is_empty() {
                return out;
            }
        }
    }

    let raw = convert::first_string(
        val,
        &[
            "/author_name",
            "/singer_name",
            "/SingerName",
            "/artist",
            "/author",
        ],
    );
    raw.split('/')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .take(64)
        .map(|name| Artist {
            id: None,
            name: name.to_string(),
        })
        .collect()
}

pub fn parse_video_item(val: &Value, expected_id: Option<&str>) -> Option<VideoItem> {
    let id = match expected_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(eid) => eid.to_string(),
        None => convert::sanitize_id(&convert::first_string(
            val,
            &["/video_id", "/id", "/mv_id", "/mvid", "/hash", "/mvhash"],
        ))?,
    };

    let raw_title = convert::first_string(
        val,
        &[
            "/video_name",
            "/name",
            "/title",
            "/filename",
            "/mv_name",
            "/songname",
        ],
    );
    let title = convert::sanitize_title(&raw_title, Some(&id))?;

    let cover_raw = convert::first_string(
        val,
        &[
            "/img_url",
            "/img",
            "/cover_url",
            "/coverUrl",
            "/cover",
            "/pic",
            "/sizable_cover",
            "/thumbnail",
        ],
    );
    let cover_url = normalize_cover(&cover_raw);

    let description = {
        let s = convert::first_string(val, &["/description", "/intro", "/remark", "/desc"]);
        let trimmed = s.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    };

    let play_count = {
        let n = convert::first_i64(
            val,
            &[
                "/play_count",
                "/playCount",
                "/playcount",
                "/play_num",
                "/watch_count",
                "/hot",
            ],
        );
        if n > 0 { Some(n) } else { None }
    };

    Some(VideoItem {
        id,
        title,
        coverUrl: cover_url,
        durationMs: duration_ms_from(val),
        creators: creators_from(val),
        description,
        playCount: play_count,
    })
}

fn extract_detail_entry(body: &Value) -> Option<&Value> {
    let data = body.get("data").unwrap_or(body);
    match data {
        Value::Array(items) => items.first(),
        Value::Object(_) => {
            if let Some(items) = data.get("info").or_else(|| data.get("list")).and_then(Value::as_array) {
                items.first()
            } else {
                Some(data)
            }
        }
        _ => None,
    }
}

/// 从 `/v1/video` 详情对象中提取 `(垂直分辨率, hash)` 候选列表。
pub fn extract_mv_hash_candidates(detail: &Value) -> Vec<(i32, String)> {
    let mut out = Vec::new();
    let mut push = |res: i32, hash: String| {
        let h = hash.trim().to_ascii_lowercase();
        if !h.is_empty() && !out.iter().any(|(_, existing)| existing == &h) {
            out.push((res, h));
        }
    };

    if let Some(mvdata) = detail.get("mvdata").and_then(Value::as_object) {
        for (tier, res) in [("rq", 1080), ("hd", 1080), ("sq", 720), ("le", 480)] {
            if let Some(entry) = mvdata.get(tier) {
                let h = convert::first_string(entry, &["/hash"]);
                push(res, h);
            }
        }
    }

    for (ptr, res) in [
        ("/rq_hash", 1080),
        ("/hd_hash", 1080),
        ("/sq_hash", 720),
        ("/lq_hash", 480),
        ("/mvhash", 720),
        ("/hash", 720),
    ] {
        let h = convert::first_string(detail, &[ptr]);
        push(res, h);
    }

    if let Some(resolutions) = detail.get("resolutions").and_then(Value::as_array) {
        for entry in resolutions {
            let h = convert::first_string(entry, &["/hash"]);
            let res = convert::first_i64(entry, &["/resolution", "/height", "/quality"]) as i32;
            push(if res > 0 { res } else { 720 }, h);
        }
    }

    out
}

fn pick_hash_for_resolution(candidates: &[(i32, String)], target: i32) -> Option<String> {
    if candidates.is_empty() {
        return None;
    }
    if target <= 0 {
        return candidates
            .iter()
            .max_by_key(|(r, _)| *r)
            .map(|(_, h)| h.clone());
    }
    if let Some((_, h)) = candidates
        .iter()
        .filter(|(r, _)| *r <= target)
        .max_by_key(|(r, _)| *r)
    {
        return Some(h.clone());
    }
    candidates
        .iter()
        .min_by_key(|(r, _)| *r)
        .map(|(_, h)| h.clone())
}

fn quality_label(res: i32) -> String {
    match res {
        r if r >= 1080 => "1080p".to_string(),
        r if r >= 720 => "720p".to_string(),
        r if r >= 480 => "480p".to_string(),
        r if r > 0 => format!("{r}p"),
        _ => "standard".to_string(),
    }
}

/// 从 `/v2/interface/index` (`trackermv.kugou.com`) 响应中选出最匹配分辨率的播放地址。
pub fn parse_mv_media_resource(body: &Value, requested_resolution: i32) -> Option<MediaResource> {
    let mut tiers: Vec<(i32, String, Option<i32>, Option<i64>)> = Vec::new();
    let mvdata = body
        .get("mvdata")
        .or_else(|| body.pointer("/data/mvdata"))
        .and_then(Value::as_object);

    if let Some(map) = mvdata {
        for (tier, default_res) in [("rq", 1080), ("hd", 1080), ("sq", 720), ("le", 480)] {
            let Some(entry) = map.get(tier) else {
                continue;
            };
            let raw_url = convert::first_string(entry, &["/downurl", "/url", "/backupdownurl"]);
            let Some(url) = convert::sanitize_http_url(&raw_url) else {
                continue;
            };
            let bitrate = {
                let b = convert::first_i64(entry, &["/bitrate"]);
                if b > 0 { Some(b as i32) } else { None }
            };
            let size = {
                let s = convert::first_i64(entry, &["/filesize", "/size"]);
                if s > 0 { Some(s) } else { None }
            };
            tiers.push((default_res, url, bitrate, size));
        }
    }

    if !tiers.is_empty() {
        let chosen = if requested_resolution > 0 {
            tiers
                .iter()
                .filter(|(r, _, _, _)| *r <= requested_resolution)
                .max_by_key(|(r, _, _, _)| *r)
                .or_else(|| tiers.iter().min_by_key(|(r, _, _, _)| *r))
        } else {
            tiers.iter().max_by_key(|(r, _, _, _)| *r)
        };
        if let Some((res, url, bitrate, size)) = chosen {
            return Some(MediaResource {
                url: url.clone(),
                actualQuality: quality_label(*res),
                headers: Vec::new(),
                expiresAtEpochMs: None,
                format: Some("mp4".to_string()),
                bitrate: *bitrate,
                sizeBytes: *size,
            });
        }
    }

    let fallback_url = convert::first_string(body, &["/url", "/data/url", "/downurl", "/data/downurl"]);
    let url = convert::sanitize_http_url(&fallback_url)?;
    Some(MediaResource {
        url,
        actualQuality: quality_label(requested_resolution),
        headers: Vec::new(),
        expiresAtEpochMs: None,
        format: Some("mp4".to_string()),
        bitrate: None,
        sizeBytes: None,
    })
}

fn fetch_detail(id: &str, cookie: &Value) -> Result<Value, (String, String)> {
    let q = json!({
        "id": id,
        "cookie": enriched_cookie(cookie),
    });
    let ctx = default_ctx();
    let resp = video::handle_detail(&q, &ctx).map_err(|e| transport_failure(&e))?;
    Ok(resp.body.to_json())
}

/// `mvs.get`：获取单条 MV 元数据。
pub fn get_mv(req: &IdRequest, cookie: &Value) -> Result<VideoItem, (String, String)> {
    let id = req.id.trim();
    if id.is_empty() {
        return Err(("InvalidResponse".to_string(), "Missing MV id".to_string()));
    }
    let body = fetch_detail(id, cookie)?;
    let entry = extract_detail_entry(&body)
        .ok_or_else(|| ("NotFound".to_string(), format!("MV {id} not found")))?;
    parse_video_item(entry, Some(id))
        .ok_or_else(|| ("InvalidResponse".to_string(), format!("Invalid MV metadata for {id}")))
}

/// `mvs.resolve`：解析 MV 播放地址（支持直接传 32 位 hash 或 video_id）。
pub fn resolve_mv(req: &VideoResolveRequest, cookie: &Value) -> Result<MediaResource, (String, String)> {
    let id = req.id.trim();
    if id.is_empty() {
        return Err(("InvalidResponse".to_string(), "Missing MV id".to_string()));
    }
    if req.resolution < 0 {
        return Err((
            "InvalidResponse".to_string(),
            "Resolution must be non-negative".to_string(),
        ));
    }

    let hash = if is_hex_hash(id) {
        id.to_ascii_lowercase()
    } else {
        let detail_body = fetch_detail(id, cookie)?;
        let entry = extract_detail_entry(&detail_body)
            .ok_or_else(|| ("NotFound".to_string(), format!("MV {id} not found")))?;
        let candidates = extract_mv_hash_candidates(entry);
        pick_hash_for_resolution(&candidates, req.resolution)
            .ok_or_else(|| ("NotFound".to_string(), format!("No playable hash found for MV {id}")))?
    };

    let q = json!({
        "hash": hash,
        "cookie": enriched_cookie(cookie),
    });
    let ctx = default_ctx();
    let resp = video::handle_url(&q, &ctx).map_err(|e| transport_failure(&e))?;
    let body = resp.body.to_json();
    parse_mv_media_resource(&body, req.resolution)
        .ok_or_else(|| ("NotFound".to_string(), format!("No playable URL returned for MV {id}")))
}

/// `artists.mvs`：按歌手分页获取 MV 列表。
pub fn get_artist_mvs(req: &PagedIdRequest, cookie: &Value) -> Result<VideoPage, (String, String)> {
    let id = req.id.trim();
    if id.is_empty() {
        return Err(("InvalidResponse".to_string(), "Missing artist id".to_string()));
    }
    let limit = if req.limit <= 0 {
        DEFAULT_LIMIT
    } else {
        req.limit.min(MAX_LIMIT)
    };
    let offset = req.offset.max(0);
    let page = (offset / limit) + 1;

    let q = json!({
        "id": id,
        "page": page,
        "pagesize": limit,
        "cookie": enriched_cookie(cookie),
    });
    let ctx = default_ctx();
    let resp = artist::handle_videos(&q, &ctx).map_err(|e| transport_failure(&e))?;
    let body = resp.body.to_json();

    let list = body
        .pointer("/data/list")
        .or_else(|| body.pointer("/data/info"))
        .or_else(|| body.get("data"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let items: Vec<VideoItem> = list
        .iter()
        .filter_map(|v| parse_video_item(v, None))
        .take(limit as usize)
        .collect();

    let total = {
        let t = convert::first_i64(
            &body,
            &["/data/total", "/data/count", "/total", "/count"],
        );
        if t > 0 { Some(t) } else { None }
    };

    let has_more = match total {
        Some(t) => (offset as i64 + items.len() as i64) < t,
        None => list.len() >= limit as usize,
    };

    Ok(VideoPage {
        items,
        total,
        hasMore: Some(has_more),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_video_item_preserves_expected_id_and_fields() {
        let raw = json!({
            "video_id": "999",
            "video_name": "测试 MV",
            "img_url": "http://imge.kugou.com/mvhdpic/{size}/cover.jpg",
            "timelength": 215,
            "authors": [
                { "author_id": "123", "author_name": "测试歌手" }
            ],
            "intro": "MV 简介",
            "play_count": 42000
        });
        let item = parse_video_item(&raw, Some("expected-id")).unwrap();
        assert_eq!(item.id, "expected-id");
        assert_eq!(item.title, "测试 MV");
        assert_eq!(
            item.coverUrl.as_deref(),
            Some("https://imge.kugou.com/mvhdpic/400/cover.jpg")
        );
        assert_eq!(item.durationMs, 215_000);
        assert_eq!(item.creators.len(), 1);
        assert_eq!(item.creators[0].name, "测试歌手");
        assert_eq!(item.creators[0].id.as_deref(), Some("123"));
        assert_eq!(item.description.as_deref(), Some("MV 简介"));
        assert_eq!(item.playCount, Some(42_000));
    }

    #[test]
    fn test_extract_and_pick_mv_hash_candidates() {
        let detail = json!({
            "mvdata": {
                "rq": { "hash": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA" },
                "sq": { "hash": "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB" },
                "le": { "hash": "CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC" }
            }
        });
        let candidates = extract_mv_hash_candidates(&detail);
        assert_eq!(candidates.len(), 3);
        assert_eq!(
            pick_hash_for_resolution(&candidates, 720).as_deref(),
            Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
        );
        assert_eq!(
            pick_hash_for_resolution(&candidates, 1080).as_deref(),
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
        assert_eq!(
            pick_hash_for_resolution(&candidates, 360).as_deref(),
            Some("cccccccccccccccccccccccccccccccc")
        );
    }

    #[test]
    fn test_parse_mv_media_resource_selects_resolution() {
        let body = json!({
            "mvdata": {
                "hd": { "downurl": "https://cdn.example.com/hd.mp4", "bitrate": 2000, "filesize": 50000000 },
                "sq": { "downurl": "https://cdn.example.com/sq.mp4", "bitrate": 1000, "filesize": 25000000 },
                "le": { "downurl": "https://cdn.example.com/le.mp4", "bitrate": 500, "filesize": 12000000 }
            }
        });
        let sq = parse_mv_media_resource(&body, 720).unwrap();
        assert_eq!(sq.url, "https://cdn.example.com/sq.mp4");
        assert_eq!(sq.actualQuality, "720p");
        assert_eq!(sq.bitrate, Some(1000));
        assert_eq!(sq.sizeBytes, Some(25_000_000));
        assert_eq!(sq.format.as_deref(), Some("mp4"));

        let hd = parse_mv_media_resource(&body, 1080).unwrap();
        assert_eq!(hd.url, "https://cdn.example.com/hd.mp4");
        assert_eq!(hd.actualQuality, "1080p");
    }

    #[test]
    fn test_mv_ops_validate_inputs() {
        let cookie = json!({});
        assert!(get_mv(&IdRequest { id: "  ".into() }, &cookie).is_err());
        assert!(resolve_mv(&VideoResolveRequest { id: "".into(), resolution: 720 }, &cookie).is_err());
        assert!(resolve_mv(&VideoResolveRequest { id: "123".into(), resolution: -1 }, &cookie).is_err());
        assert!(get_artist_mvs(&PagedIdRequest { id: "".into(), limit: 10, offset: 0 }, &cookie).is_err());
    }
}
