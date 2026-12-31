use std::{fs, path::PathBuf};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Multipart, Path, State},
    http::{HeaderMap, HeaderValue, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
};
use rusqlite::{Connection, params};
use serde_json::{Value, json};

use crate::{state::AppState, util::now_secs};

const WWW_DIR: &str = "assets/www";

fn content_type(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "ico" => "image/x-icon",
        "webp" => "image/webp",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "txt" => "text/plain; charset=utf-8",
        "wasm" => "application/wasm",
        _ => "application/octet-stream",
    }
}

fn file_response(path: &PathBuf, cache: &'static str) -> Response {
    match fs::read(path) {
        Ok(bytes) => {
            let mut res = Response::new(axum::body::Body::from(bytes));
            res.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static(content_type(&path.to_string_lossy())),
            );
            res.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
            res
        }
        Err(_) => (StatusCode::NOT_FOUND, "not found").into_response(),
    }
}

/// Serve the built RecFlare React site from `assets/www`, with a single-page-app
/// fallback to `index.html` for client-side routes.
async fn spa(uri: Uri) -> Response {
    let requested = uri.path().trim_start_matches('/');
    let safe = !requested.is_empty()
        && !requested.contains("..")
        && !requested.contains('\\')
        && !requested.starts_with('/');
    if safe {
        let path = PathBuf::from(WWW_DIR).join(requested);
        if path.is_file() {
            let cache = if requested.starts_with("assets/") {
                "public, max-age=31536000, immutable"
            } else {
                "public, max-age=3600"
            };
            return file_response(&path, cache);
        }
    }
    file_response(&PathBuf::from(WWW_DIR).join("index.html"), "no-cache")
}

async fn count_online(state: &AppState) -> i64 {
    let conn = state.db.lock().await;
    conn.query_row("SELECT COUNT(*) FROM presence", [], |row| {
        row.get::<_, i64>(0)
    })
    .unwrap_or(0)
}

/// `GET /api/config` for the web frontend: service URLs and public links.
async fn bff_config() -> Response {
    // Relative service paths keep the site on the same origin it was loaded from. This works
    // on localhost, LAN IPs and public hostnames, over HTTP or HTTPS, without a cross-origin
    // request or a second certificate prompt on other devices.
    let base = "";
    Json(json!({
        "signupEnabled": false,
        "turnstileSiteKey": null,
        "benefitsEnabled": false,
        "discordAuthorizeUrl": null,
        "discordLoginUrl": null,
        "discordLinkRequired": false,
        "discordLinkDeadline": null,
        "hosts": {
            "auth": format!("{base}/auth"),
            "accounts": format!("{base}/accounts"),
            "api": format!("{base}/api"),
            "img": format!("{base}/img"),
            "notify": format!("{base}/notify"),
            "rooms": format!("{base}/rooms"),
            "match": format!("{base}/match"),
            "cdn": format!("{base}/cdn"),
            "storage": format!("{base}/storage"),
            "studio": format!("{base}/studio"),
            "chat": format!("{base}/chat"),
            "ai": format!("{base}/ai"),
            "clubs": format!("{base}/clubs"),
            "www": format!("{base}/www"),
            "admin": format!("{base}/www/admin")
        },
        "links": {
            "discordInvite": "https://join.recflare.net",
            "privacyEmail": "privacy@recflare.net",
            "pcDownload": "https://github.com/recflare/client/releases",
            "questDownload": "https://www.meta.com/s/28NxXQCJtP",
            "linuxDownload": null,
            "questSideload": null
        }
    }))
    .into_response()
}

async fn bff_server_status(State(state): State<AppState>) -> Response {
    Json(json!({
        "status": "online",
        "players": count_online(&state).await
    }))
    .into_response()
}

fn query_param(query: Option<&str>, name: &str) -> Option<String> {
    query?.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == name).then(|| v.to_string())
    })
}

async fn bff_stats_online(State(state): State<AppState>, uri: Uri) -> Response {
    let range = query_param(uri.query(), "range").unwrap_or_else(|| "24h".into());
    let (seconds, bucket) = match range.as_str() {
        "24h" => (86_400i64, 300i64),
        "7d" => (604_800, 3_600),
        "30d" => (2_592_000, 14_400),
        "90d" => (7_776_000, 86_400),
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "Unknown range." })),
            )
                .into_response();
        }
    };
    let now = now_secs();
    let online = count_online(&state).await;
    let mut res = Json(json!({
        "range": range,
        "bucketSeconds": bucket,
        "from": now - seconds,
        "to": now,
        "online": online,
        "peak": online,
        "average": online,
        "points": []
    }))
    .into_response();
    res.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=60"),
    );
    res
}

async fn bff_featured_rooms() -> Response {
    Json(json!({ "title": "Staff Picks", "rooms": [] })).into_response()
}

async fn bff_studio_access(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let claims = crate::auth::optional_claims(&state, &headers);
    let account_id = claims.as_ref().and_then(|c| c.account_id());
    let is_admin = claims
        .as_ref()
        .is_some_and(|c| c.has_role("admin") || c.has_role("developer"));
    let role_studio = claims.as_ref().is_some_and(|c| {
        c.has_role("admin") || c.has_role("developer") || c.has_role("betastudio")
    });
    let (flags, studio_grant, kinds) = if let Some(id) = account_id {
        let conn = state.db.lock().await;
        let _ = crate::services::avatar_items::ensure_schema_sync(&conn);
        let flags = crate::services::avatar_items::access_flags_sync(&conn, id);
        let studio_grant = crate::services::avatar_items::has_studio_grant_sync(&conn, id);
        let mut kinds = std::collections::HashSet::new();
        if let Ok(mut stmt) =
            conn.prepare("SELECT kind FROM staff_studio_access WHERE account_id = ?1")
        {
            if let Ok(rows) = stmt.query_map([id], |row| row.get::<_, String>(0)) {
                kinds.extend(rows.flatten());
            }
        }
        (flags, studio_grant, kinds)
    } else {
        (0, false, std::collections::HashSet::new())
    };
    let granted = is_admin || role_studio || studio_grant || flags != 0;
    let effective = if is_admin { flags | 15 } else { flags };
    Json(json!({
        "granted": granted,
        "avatar": (effective & 1) != 0,
        "screenshare": is_admin || kinds.contains("screenshare"),
        "avatar-items": (effective & 1) != 0,
        "avatar-costumes": (effective & 2) != 0,
        "avatar-badges": (effective & 4) != 0,
        "avatar-consumables": (effective & 8) != 0
    }))
    .into_response()
}

async fn bff_benefits_status() -> Response {
    Json(json!({
        "hasPlus": false,
        "linked": false,
        "discordLinked": false,
        "hasEmail": false,
        "mustLink": false,
        "linkBlockedNow": false,
        "linkDeadline": null
    }))
    .into_response()
}

async fn bff_roomie_get() -> Response {
    Json(json!({ "enabled": false })).into_response()
}

async fn bff_roomie_put(body: Bytes) -> Response {
    let enabled = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|v| v.get("enabled").and_then(Value::as_bool))
        .unwrap_or(false);
    Json(json!({ "enabled": enabled })).into_response()
}

async fn bff_showcase_put(body: Bytes) -> Response {
    let room_ids = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|v| v.get("roomIds").and_then(Value::as_array).cloned())
        .unwrap_or_default();
    Json(json!({ "roomIds": room_ids })).into_response()
}

fn is_youtube_url(raw: &str) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    let rest = if let Some(r) = lower.strip_prefix("https://") {
        r
    } else if let Some(r) = lower.strip_prefix("http://") {
        r
    } else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority
        .rsplit('@')
        .next()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("");
    host == "youtu.be"
        || host == "youtube.com"
        || host.ends_with(".youtube.com")
        || host == "youtube-nocookie.com"
        || host.ends_with(".youtube-nocookie.com")
}

fn inventor_failure(message: &str, log: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({
            "error": message,
            "log": log.chars().rev().take(3000).collect::<String>().chars().rev().collect::<String>()
        })),
    )
        .into_response()
}

struct InventorOpts {
    name: String,
    description: String,
    kind: &'static str,
    bitrate: i64,
    channel: i64,
    two_d: bool,
    publish: bool,
    permission: i64,
    accessibility: &'static str,
    price: i64,
}

fn inventor_opts(value: &Value) -> InventorOpts {
    let text = |key: &str, max: usize| {
        value
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .chars()
            .take(max)
            .collect::<String>()
    };
    let flag = |key: &str| {
        value
            .get(key)
            .and_then(|v| {
                v.as_bool()
                    .or_else(|| v.as_str().map(|s| matches!(s, "true" | "on" | "1")))
            })
            .unwrap_or(false)
    };
    let number = |key: &str, default: i64| {
        value
            .get(key)
            .and_then(|v| {
                v.as_i64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
            })
            .unwrap_or(default)
    };
    InventorOpts {
        name: text("name", 64),
        description: text("description", 512),
        kind: match value.get("kind").and_then(Value::as_str).unwrap_or("chip") {
            "sampler" => "sampler",
            _ => "chip",
        },
        bitrate: number("bitrate", 96).clamp(16, 192),
        channel: if number("channel", 2) == 1 { 1 } else { 2 },
        two_d: flag("twoD"),
        publish: flag("publish"),
        permission: match number("permission", 20) {
            40 => 40,
            60 => 60,
            80 => 80,
            100 => 100,
            _ => 20,
        },
        accessibility: match value
            .get("accessibility")
            .and_then(Value::as_str)
            .unwrap_or("public")
        {
            "unlisted" => "unlisted",
            _ => "public",
        },
        price: number("price", 0).clamp(0, 100000),
    }
}

fn inventor_unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "error": "Sign in to use Inventor." })),
    )
        .into_response()
}

/// Run the Inventor Python pipeline for one input: a YouTube link, or a path to an uploaded
/// audio file. The pipeline uploads the files and saves the invention on this local server.
async fn run_inventor(
    state: &AppState,
    token: &str,
    input: &str,
    image: Option<&std::path::Path>,
    out_dir: &std::path::Path,
    opts: &InventorOpts,
) -> Response {
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tools/inventor.py");
    let direct = format!("direct=http://127.0.0.1:{}", state.config.port);
    let mut cmd = tokio::process::Command::new("python3");
    cmd.arg(&script)
        .arg(input)
        .arg("--ns")
        .arg(&direct)
        .arg("--token")
        .arg(token)
        .arg("--out")
        .arg(out_dir)
        .arg("--delay")
        .arg("0")
        .arg("--kind")
        .arg(opts.kind)
        .arg("--bitrate")
        .arg(opts.bitrate.to_string())
        .arg("--channel")
        .arg(opts.channel.to_string())
        .arg("--permission")
        .arg(opts.permission.to_string())
        .arg("--accessibility")
        .arg(opts.accessibility)
        .arg("--price")
        .arg(opts.price.to_string())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    if !opts.name.is_empty() {
        cmd.arg("-n").arg(&opts.name);
    }
    if !opts.description.is_empty() {
        cmd.arg("--description").arg(&opts.description);
    }
    if let Some(image) = image {
        cmd.arg("-i").arg(image);
    }
    if opts.two_d {
        cmd.arg("--2d");
    }
    if opts.publish {
        cmd.arg("--publish");
    }

    let result = tokio::time::timeout(std::time::Duration::from_secs(600), cmd.output()).await;
    let output = match result {
        Ok(Ok(output)) => output,
        Ok(Err(e)) => {
            return inventor_failure(&format!("Could not start Inventor: {e}"), "");
        }
        Err(_) => {
            return inventor_failure("Inventor took too long and was stopped.", "");
        }
    };
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let combined = format!("{stdout}\n{stderr}");
    if !output.status.success() {
        let last = combined
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("Inventor failed without a message.");
        return inventor_failure(last, &combined);
    }
    let invention_id = stdout.split("InventionId=").nth(1).and_then(|rest| {
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        digits.parse::<i64>().ok()
    });
    let Some(invention_id) = invention_id else {
        return inventor_failure(
            "Inventor finished but did not return an invention id.",
            &combined,
        );
    };
    (
        StatusCode::OK,
        Json(json!({
            "inventionId": invention_id,
            "published": opts.publish,
            "name": opts.name,
            "log": stdout.lines().rev().take(40).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n")
        })),
    )
        .into_response()
}

/// `POST /api/account/inventor`: turn a YouTube link into a Rec Room audio invention with the
/// local server's yt-dlp and the Inventor Python pipeline. Sign-in is required.
async fn bff_inventor(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let Some(claims) = crate::auth::optional_claims(&state, &headers) else {
        return inventor_unauthorized();
    };
    let Some(account_id) = claims.account_id() else {
        return inventor_unauthorized();
    };
    {
        let conn = state.db.lock().await;
        if inventor_is_revoked(&conn, account_id) {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({ "error": "Inventor access has been revoked for this account. Ask staff to restore it." })),
            )
                .into_response();
        }
    }
    let Some(token) = crate::auth::bearer_token(&headers) else {
        return inventor_unauthorized();
    };
    let value: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let url = value
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if url.is_empty() {
        return inventor_failure("Paste a YouTube link first.", "");
    }
    if !is_youtube_url(&url) {
        return inventor_failure(
            "That is not a YouTube link. Paste one like https://www.youtube.com/watch?v=...",
            "",
        );
    }
    let opts = inventor_opts(&value);
    let out_dir = std::env::temp_dir().join(format!("recflare-inventor-{}", uuid::Uuid::new_v4()));
    let _ = std::fs::create_dir_all(&out_dir);
    let res = run_inventor(&state, &token, &url, None, &out_dir, &opts).await;
    let _ = std::fs::remove_dir_all(&out_dir);
    res
}

fn clean_audio_stem(raw: &str) -> String {
    let stem = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(raw)
        .rsplit_once('.')
        .map(|(s, _)| s)
        .unwrap_or(raw);
    let cleaned: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, ' ' | '-' | '_') {
                c
            } else {
                ' '
            }
        })
        .collect();
    let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.is_empty() {
        "audio".to_string()
    } else {
        cleaned.chars().take(80).collect()
    }
}

/// `POST /api/account/inventor/file`: the same Inventor pipeline, using an audio file uploaded
/// from the player's device instead of a YouTube link. Sign-in is required.
async fn bff_inventor_file(
    State(state): State<AppState>,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> Response {
    let Some(claims) = crate::auth::optional_claims(&state, &headers) else {
        return inventor_unauthorized();
    };
    let Some(account_id) = claims.account_id() else {
        return inventor_unauthorized();
    };
    {
        let conn = state.db.lock().await;
        if inventor_is_revoked(&conn, account_id) {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({ "error": "Inventor access has been revoked for this account. Ask staff to restore it." })),
            )
                .into_response();
        }
    }
    let Some(token) = crate::auth::bearer_token(&headers) else {
        return inventor_unauthorized();
    };
    const MAX_BYTES: usize = 100 * 1024 * 1024;
    const AUDIO_EXTS: &[&str] = &[
        "mp3", "m4a", "aac", "wav", "ogg", "oga", "opus", "flac", "webm", "mp4", "mkv", "aiff",
        "aif", "wma",
    ];
    const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;
    const IMAGE_EXTS: &[&str] = &["jpg", "jpeg", "png", "webp", "gif", "bmp"];
    let mut fields = serde_json::Map::new();
    let mut file_bytes: Option<Vec<u8>> = None;
    let mut original_name = String::new();
    let mut image_bytes: Option<Vec<u8>> = None;
    let mut image_ext = String::new();
    while let Ok(Some(field)) = multipart.next_field().await {
        let name = field.name().unwrap_or("").to_string();
        if name == "file" || name == "audio" {
            original_name = field
                .file_name()
                .map(str::to_string)
                .unwrap_or_else(|| "audio".to_string());
            match field.bytes().await {
                Ok(bytes) => {
                    if bytes.len() > MAX_BYTES {
                        return inventor_failure("That file is larger than 100 MB.", "");
                    }
                    file_bytes = Some(bytes.to_vec());
                }
                Err(e) => {
                    return inventor_failure(
                        &format!("The uploaded file could not be read: {e}"),
                        "",
                    );
                }
            }
        } else if name == "image" || name == "cover" {
            let image_name = field
                .file_name()
                .map(str::to_string)
                .unwrap_or_else(|| "cover.jpg".to_string());
            let ext = image_name
                .rsplit_once('.')
                .map(|(_, e)| e.to_ascii_lowercase())
                .unwrap_or_default();
            let Some(ext) = IMAGE_EXTS.iter().find(|e| **e == ext).copied() else {
                return inventor_failure(
                    "That cover image type is not supported. Pick a JPG, PNG, WebP, GIF, or BMP image.",
                    "",
                );
            };
            match field.bytes().await {
                Ok(bytes) => {
                    if bytes.len() > MAX_IMAGE_BYTES {
                        return inventor_failure("That cover image is larger than 10 MB.", "");
                    }
                    image_bytes = Some(bytes.to_vec());
                    image_ext = ext.to_string();
                }
                Err(e) => {
                    return inventor_failure(
                        &format!("The uploaded image could not be read: {e}"),
                        "",
                    );
                }
            }
        } else {
            let text = field.text().await.unwrap_or_default();
            let value = match name.as_str() {
                "twoD" | "publish" => json!(matches!(text.trim(), "true" | "on" | "1")),
                "bitrate" | "channel" | "permission" | "price" => text
                    .trim()
                    .parse::<i64>()
                    .map(|n| json!(n))
                    .unwrap_or(Value::Null),
                _ => json!(text),
            };
            fields.insert(name, value);
        }
    }
    let Some(bytes) = file_bytes else {
        return inventor_failure("Choose an audio file first.", "");
    };
    if bytes.is_empty() {
        return inventor_failure("That audio file is empty.", "");
    }
    let ext = original_name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    let Some(ext) = AUDIO_EXTS.iter().find(|e| **e == ext).copied() else {
        return inventor_failure(
            "That file type is not supported. Pick an audio file like MP3, M4A, WAV, OGG, Opus, FLAC, or WebM.",
            "",
        );
    };
    let value = Value::Object(fields);
    let opts = inventor_opts(&value);
    let stem = clean_audio_stem(&original_name);
    let out_dir = std::env::temp_dir().join(format!("recflare-inventor-{}", uuid::Uuid::new_v4()));
    if std::fs::create_dir_all(&out_dir).is_err() {
        return inventor_failure("The server could not make a temporary folder.", "");
    }
    let upload_path = out_dir.join(format!("{stem}.{ext}"));
    if let Err(e) = std::fs::write(&upload_path, &bytes) {
        let _ = std::fs::remove_dir_all(&out_dir);
        return inventor_failure(&format!("The server could not save the upload: {e}"), "");
    }
    let mut image_path: Option<std::path::PathBuf> = None;
    if let Some(image) = image_bytes {
        if image.is_empty() {
            let _ = std::fs::remove_dir_all(&out_dir);
            return inventor_failure("That cover image is empty.", "");
        }
        let path = out_dir.join(format!("cover.{image_ext}"));
        if let Err(e) = std::fs::write(&path, &image) {
            let _ = std::fs::remove_dir_all(&out_dir);
            return inventor_failure(
                &format!("The server could not save the cover image: {e}"),
                "",
            );
        }
        image_path = Some(path);
    }
    let res = run_inventor(
        &state,
        &token,
        &upload_path.to_string_lossy(),
        image_path.as_deref(),
        &out_dir,
        &opts,
    )
    .await;
    let _ = std::fs::remove_dir_all(&out_dir);
    res
}

async fn bff_disabled() -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({ "error": "This feature is not enabled on this server." })),
    )
        .into_response()
}

async fn bff_delete_disabled() -> Response {
    (
        StatusCode::NOT_IMPLEMENTED,
        Json(json!({ "error": "Account deletion is not available on this server." })),
    )
        .into_response()
}

async fn bff_staff_player(Path(id): Path<i64>) -> Response {
    Json(json!({
        "playerId": id,
        "reports": [],
        "warnings": [],
        "activeBan": null,
        "blockedBy": null
    }))
    .into_response()
}

async fn bff_staff_player_linked(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    let account = {
        let conn = state.db.lock().await;
        conn.query_row(
            "SELECT data FROM accounts WHERE account_id = ?1",
            [id],
            |row| row.get::<_, String>(0),
        )
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
    };
    let username = account
        .as_ref()
        .and_then(|a| a.get("username").cloned())
        .unwrap_or(Value::Null);
    let last_login_ip = account
        .as_ref()
        .and_then(|a| a.get("lastLoginIp").cloned())
        .unwrap_or(Value::Null);
    Json(json!({
        "playerId": id,
        "arms": { "ip": false, "platform": false },
        "self": {
            "accountId": id,
            "username": username,
            "via": [],
            "platforms": [],
            "signupIp": null,
            "lastLoginIp": last_login_ip,
            "ips": []
        },
        "linked": []
    }))
    .into_response()
}

async fn bff_staff_gift_item(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    body: Bytes,
) -> Response {
    let value: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let requested = value
        .get("itemId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if requested.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Enter an item id" })),
        )
            .into_response();
    }
    let conn = state.db.lock().await;
    let _ = crate::services::avatar_items::ensure_schema_sync(&conn);
    let Some(item) = crate::services::avatar_items::get_item_pub_sync(&conn, &requested) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "No such item" })),
        )
            .into_response();
    };
    let item_id = item
        .get("CustomAvatarItemId")
        .and_then(Value::as_str)
        .unwrap_or(&requested)
        .to_string();
    let creator = item
        .get("CreatorAccountId")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if creator == id {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "error": "This player created that item, so they already have it" })),
        )
            .into_response();
    }
    if crate::services::avatar_items::owned_item_ids_sync(&conn, id, &item_id) {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "error": "This player already owns that item" })),
        )
            .into_response();
    }
    let badge = item.get("OutfitType").and_then(Value::as_i64) == Some(1000);
    if badge
        && item
            .get("CurrentSaves")
            .and_then(Value::as_array)
            .is_none_or(|saves| saves.is_empty())
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "That badge has no published image" })),
        )
            .into_response();
    }
    if crate::services::avatar_items::grant_item_sync(&conn, id, &item_id).unwrap_or(false) {
        Json(json!({
            "kind": if badge { "badge" } else { "custom_item" },
            "playerId": id,
            "customAvatarItemId": item_id,
            "name": item.get("Name").cloned().unwrap_or(json!("item")),
            "giftId": 0
        }))
        .into_response()
    } else {
        (
            StatusCode::CONFLICT,
            Json(json!({ "error": "This player already owns that item" })),
        )
            .into_response()
    }
}

async fn bff_staff_list() -> Response {
    Json(json!({ "accounts": [] })).into_response()
}

const STUDIO_ACCESS_KINDS: &[&str] = &[
    "studio",
    "avatar-items",
    "avatar-costumes",
    "avatar-badges",
    "avatar-consumables",
    "screenshare",
];

fn valid_studio_kind(kind: &str) -> bool {
    STUDIO_ACCESS_KINDS.contains(&kind)
}

fn ensure_studio_access_table(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS staff_studio_access (
            account_id INTEGER NOT NULL,
            kind TEXT NOT NULL,
            PRIMARY KEY (account_id, kind)
        )",
    )
}

fn account_info(conn: &Connection, id: i64) -> Option<(i64, String, String)> {
    let raw: String = conn
        .query_row(
            "SELECT data FROM accounts WHERE account_id = ?1",
            [id],
            |row| row.get(0),
        )
        .ok()?;
    let value: Value = serde_json::from_str(&raw).ok()?;
    let username = value
        .get("username")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let display_name = value
        .get("displayName")
        .and_then(Value::as_str)
        .unwrap_or(&username)
        .to_string();
    Some((id, username, display_name))
}

fn account_by_username(conn: &Connection, username: &str) -> Option<(i64, String, String)> {
    let mut stmt = conn.prepare("SELECT account_id FROM accounts").ok()?;
    let ids: Vec<i64> = stmt
        .query_map([], |row| row.get(0))
        .ok()?
        .filter_map(Result::ok)
        .collect();
    for id in ids {
        if let Some(info) = account_info(conn, id) {
            if info.1.eq_ignore_ascii_case(username) {
                return Some(info);
            }
        }
    }
    None
}

fn ensure_inventor_revoke_table(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS inventor_revocations (
            account_id INTEGER PRIMARY KEY,
            revoked_at TEXT NOT NULL,
            reason TEXT
        )",
    )
}

fn inventor_is_revoked(conn: &Connection, account_id: i64) -> bool {
    let _ = ensure_inventor_revoke_table(conn);
    conn.query_row(
        "SELECT 1 FROM inventor_revocations WHERE account_id = ?1",
        [account_id],
        |_| Ok(()),
    )
    .is_ok()
}

fn require_staff_claims(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<crate::auth::TokenClaims, Response> {
    let Some(claims) = crate::auth::optional_claims(state, headers) else {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "Sign in first." })),
        )
            .into_response());
    };
    if claims.has_role("admin") || claims.has_role("developer") || claims.has_role("moderator") {
        Ok(claims)
    } else {
        Err((
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "Staff only." })),
        )
            .into_response())
    }
}

/// `GET /api/account/inventor/status`: whether the signed-in player may use Inventor.
async fn bff_inventor_status(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(claims) = crate::auth::optional_claims(&state, &headers) else {
        return inventor_unauthorized();
    };
    let Some(account_id) = claims.account_id() else {
        return inventor_unauthorized();
    };
    let conn = state.db.lock().await;
    let revoked = inventor_is_revoked(&conn, account_id);
    Json(json!({ "allowed": !revoked, "revoked": revoked })).into_response()
}

/// `GET /api/staff/inventor-access`: players whose Inventor access is revoked.
async fn bff_staff_inventor_list(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(res) = require_staff_claims(&state, &headers) {
        return res;
    }
    let conn = state.db.lock().await;
    let _ = ensure_inventor_revoke_table(&conn);
    let mut accounts = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT account_id, revoked_at, reason FROM inventor_revocations ORDER BY revoked_at DESC",
    ) {
        if let Ok(rows) = stmt.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        }) {
            for (id, revoked_at, reason) in rows.flatten() {
                if let Some((account_id, username, display_name)) = account_info(&conn, id) {
                    accounts.push(json!({
                        "accountId": account_id,
                        "username": username,
                        "displayName": display_name,
                        "revokedAt": revoked_at,
                        "reason": reason
                    }));
                }
            }
        }
    }
    Json(json!({ "accounts": accounts })).into_response()
}

/// `POST /api/staff/inventor-access`: revoke a player's Inventor access.
async fn bff_staff_inventor_revoke(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(res) = require_staff_claims(&state, &headers) {
        return res;
    }
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let username = body
        .get("username")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .trim_start_matches('@')
        .to_string();
    let account_id = body.get("accountId").and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
    });
    let reason = body
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .chars()
        .take(300)
        .collect::<String>();
    let conn = state.db.lock().await;
    let _ = ensure_inventor_revoke_table(&conn);
    let account = if !username.is_empty() {
        account_by_username(&conn, &username)
    } else if let Some(id) = account_id.filter(|id| *id > 0) {
        account_info(&conn, id)
    } else {
        None
    };
    let Some((id, username, _)) = account else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "No player with that username or account id" })),
        )
            .into_response();
    };
    let now = now_secs();
    let inserted = conn
        .execute(
            "INSERT OR IGNORE INTO inventor_revocations (account_id, revoked_at, reason) VALUES (?1, ?2, ?3)",
            params![id, now, if reason.is_empty() { None } else { Some(reason) }],
        )
        .unwrap_or(0);
    Json(json!({
        "accountId": id,
        "username": username,
        "revoked": true,
        "alreadyRevoked": inserted == 0
    }))
    .into_response()
}

/// `DELETE /api/staff/inventor-access/{id}`: restore a player's Inventor access.
async fn bff_staff_inventor_restore(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Response {
    if let Err(res) = require_staff_claims(&state, &headers) {
        return res;
    }
    let conn = state.db.lock().await;
    let _ = ensure_inventor_revoke_table(&conn);
    if account_info(&conn, id).is_none() {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "No player has that account id" })),
        )
            .into_response();
    }
    let removed = conn
        .execute(
            "DELETE FROM inventor_revocations WHERE account_id = ?1",
            params![id],
        )
        .unwrap_or(0)
        > 0;
    Json(json!({ "accountId": id, "revoked": false, "removed": removed })).into_response()
}

async fn bff_staff_studio_list(State(state): State<AppState>, uri: Uri) -> Response {
    let kind = query_param(uri.query(), "kind").unwrap_or_else(|| "studio".into());
    if !valid_studio_kind(&kind) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Unknown access type" })),
        )
            .into_response();
    }
    let conn = state.db.lock().await;
    let _ = ensure_studio_access_table(&conn);
    let mut accounts = Vec::new();
    if let Ok(mut stmt) = conn
        .prepare("SELECT account_id FROM staff_studio_access WHERE kind = ?1 ORDER BY account_id")
    {
        if let Ok(rows) = stmt.query_map([&kind], |row| row.get::<_, i64>(0)) {
            for id in rows.flatten() {
                if let Some((account_id, username, display_name)) = account_info(&conn, id) {
                    accounts.push(json!({
                        "accountId": account_id,
                        "username": username,
                        "displayName": display_name,
                        "enabled": true
                    }));
                }
            }
        }
    }
    Json(json!({ "accounts": accounts })).into_response()
}

async fn bff_staff_studio_grant(State(state): State<AppState>, body: Bytes) -> Response {
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let kind = body
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("studio")
        .to_string();
    if !valid_studio_kind(&kind) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Unknown access type" })),
        )
            .into_response();
    }
    let username = body
        .get("username")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .trim_start_matches('@')
        .to_string();
    let account_id = body.get("accountId").and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
    });
    let conn = state.db.lock().await;
    let _ = ensure_studio_access_table(&conn);
    let account = if !username.is_empty() {
        account_by_username(&conn, &username)
    } else if let Some(id) = account_id.filter(|id| *id > 0) {
        account_info(&conn, id)
    } else {
        None
    };
    let Some((id, username, _)) = account else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "No player with that username or account id" })),
        )
            .into_response();
    };
    let inserted = conn
        .execute(
            "INSERT OR IGNORE INTO staff_studio_access (account_id, kind) VALUES (?1, ?2)",
            params![id, kind],
        )
        .unwrap_or(0);
    Json(json!({
        "accountId": id,
        "username": username,
        "granted": true,
        "alreadyGranted": inserted == 0
    }))
    .into_response()
}

async fn bff_staff_studio_revoke(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    uri: Uri,
) -> Response {
    let kind = query_param(uri.query(), "kind").unwrap_or_else(|| "studio".into());
    if !valid_studio_kind(&kind) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Unknown access type" })),
        )
            .into_response();
    }
    let conn = state.db.lock().await;
    let _ = ensure_studio_access_table(&conn);
    if account_info(&conn, id).is_none() {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "No player has that account id" })),
        )
            .into_response();
    }
    let removed = conn
        .execute(
            "DELETE FROM staff_studio_access WHERE account_id = ?1 AND kind = ?2",
            params![id, kind],
        )
        .unwrap_or(0)
        > 0;
    Json(json!({ "accountId": id, "granted": false, "removed": removed })).into_response()
}

async fn bff_me() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "error": "Unauthorized" })),
    )
        .into_response()
}

/// Browser-facing routes for the web frontend. They are merged into the API
/// service, so `/api/config` is served by the `/api` service in the router.
pub fn bff_router() -> Router<AppState> {
    Router::new()
        .route("/config", get(bff_config))
        .route("/server-status", get(bff_server_status))
        .route("/stats/online", get(bff_stats_online))
        .route("/featured-rooms", get(bff_featured_rooms))
        .route("/studio-access", get(bff_studio_access))
        .route("/benefits/status", get(bff_benefits_status))
        .route("/benefits/claim", post(bff_disabled))
        .route("/benefits/unlink", post(bff_disabled))
        .route("/login/discord", post(bff_disabled))
        .route("/signup", post(bff_disabled))
        .route("/me", get(bff_me))
        .route("/account/roomie", get(bff_roomie_get).put(bff_roomie_put))
        .route("/account/showcase", put(bff_showcase_put))
        .route("/account/inventor", post(bff_inventor))
        .route(
            "/account/inventor/file",
            post(bff_inventor_file).layer(DefaultBodyLimit::disable()),
        )
        .route("/account/inventor/status", get(bff_inventor_status))
        .route("/account/delete", post(bff_delete_disabled))
        .route("/staff/players/{id}", get(bff_staff_player))
        .route("/staff/players/{id}/linked", get(bff_staff_player_linked))
        .route("/staff/players/{id}/gift-item", post(bff_staff_gift_item))
        .route("/staff/account-flags", get(bff_staff_list))
        .route(
            "/staff/studio-access",
            get(bff_staff_studio_list).post(bff_staff_studio_grant),
        )
        .route("/staff/studio-access/{id}", delete(bff_staff_studio_revoke))
        .route(
            "/staff/inventor-access",
            get(bff_staff_inventor_list).post(bff_staff_inventor_revoke),
        )
        .route(
            "/staff/inventor-access/{id}",
            delete(bff_staff_inventor_restore),
        )
        .route("/staff/staff-roles", get(bff_staff_list))
}

pub fn router() -> Router<AppState> {
    Router::new().fallback(spa)
}
