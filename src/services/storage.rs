use std::collections::HashMap;

use axum::{
    Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Multipart, Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    auth::require_claims,
    error::{ApiError, ApiResult},
    services::cdn::{delete_file, ensure_media_tables, read_file, store_file},
    state::AppState,
    util::{now_iso, ok},
};

const MAX_UPLOAD_BYTES: usize = 32 * 1024 * 1024;
const MAX_STAFF_UPLOAD_BYTES: usize = 128 * 1024 * 1024;
const MAX_DIRECT_UPLOAD_BYTES: usize = 128 * 1024 * 1024;

struct UploadPart {
    field: String,
    filename: Option<String>,
    content_type: Option<String>,
    data: Vec<u8>,
}

struct ParsedForm {
    fields: HashMap<String, String>,
    files: Vec<UploadPart>,
}

async fn read_multipart(mut multipart: Multipart, limit: usize) -> Result<ParsedForm, ApiError> {
    let mut fields = HashMap::new();
    let mut files = Vec::new();
    let mut total = 0usize;
    loop {
        let field = match multipart.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(err) => {
                return Err(ApiError::bad_request(format!(
                    "invalid multipart body: {err}"
                )));
            }
        };
        let name = field.name().unwrap_or("").to_ascii_lowercase();
        let filename = field.file_name().map(|s| s.to_string());
        let content_type = field.content_type().map(|s| s.to_string());
        let is_file = filename.is_some() || content_type.is_some();
        let data = field
            .bytes()
            .await
            .map_err(|err| ApiError::bad_request(format!("could not read upload part: {err}")))?;
        total = total.saturating_add(data.len());
        if total > limit {
            return Err(ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("file exceeds the {limit}-byte upload limit"),
            ));
        }
        if is_file {
            files.push(UploadPart {
                field: name,
                filename,
                content_type,
                data: data.to_vec(),
            });
        } else if !name.is_empty() {
            fields.insert(name, String::from_utf8_lossy(&data).into_owned());
        }
    }
    Ok(ParsedForm { fields, files })
}

fn field<'a>(fields: &'a HashMap<String, String>, names: &[&str]) -> Option<&'a str> {
    for name in names {
        if let Some(value) = fields.get(&name.to_ascii_lowercase()) {
            return Some(value.as_str());
        }
    }
    None
}

fn subfolder_for_type(file_type: i64) -> Option<&'static str> {
    match file_type {
        1 | 6 | 8 => Some("room"),
        2 => Some("data"),
        3 => Some("image"),
        4 => Some("video"),
        5 => Some("invention"),
        9 => Some("roomunityasset"),
        10 => Some("unityasset"),
        13 => Some("avatar"),
        14 => Some("avatarunityasset"),
        _ => None,
    }
}

fn extension_for_type(file_type: i64) -> &'static str {
    match file_type {
        1 => ".room",
        2 => ".htr",
        5 => ".inv",
        6 => ".meta",
        _ => "",
    }
}

fn is_studio_subfolder(subfolder: &str) -> bool {
    matches!(
        subfolder,
        "roomunityasset" | "unityasset" | "avatar" | "avatarunityasset"
    )
}

fn has_studio_access(claims: &crate::auth::TokenClaims) -> bool {
    claims.has_role("betastudio") || claims.has_role("admin") || claims.has_role("developer")
}

fn has_staff_role(claims: &crate::auth::TokenClaims) -> bool {
    claims.has_role("developer") || claims.has_role("admin") || claims.has_role("moderator")
}

fn can_manage_videos(claims: &crate::auth::TokenClaims) -> bool {
    claims.has_role("developer") || claims.has_role("admin")
}

fn sniff_image(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        Some("image/png")
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.starts_with(b"BM") {
        Some("image/bmp")
    } else {
        None
    }
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    let digest = Sha256::digest(bytes);
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

fn base64_sha256(bytes: &[u8]) -> String {
    STANDARD.encode(sha256(bytes))
}

/// The Studio SDK's content-addressed source name: SHA-256 read as an unsigned
/// little-endian integer, base-36 padded to 50 digits, first 40 characters.
fn source_file_name(hash: &[u8; 32]) -> String {
    let mut value = *hash;
    if value.iter().all(|b| *b == 0) {
        return "0".repeat(40);
    }
    let mut digits: Vec<u8> = Vec::new();
    while value.iter().any(|b| *b != 0) {
        let mut carry: u32 = 0;
        for byte in value.iter_mut().rev() {
            let cur = carry * 256 + (*byte as u32);
            *byte = (cur / 36) as u8;
            carry = cur % 36;
        }
        let d = carry as u8;
        digits.push(if d < 10 { b'0' + d } else { b'a' + (d - 10) });
    }
    digits.reverse();
    let raw = String::from_utf8(digits).unwrap_or_else(|_| "0".into());
    let padded = format!("{raw:0>50}");
    padded.chars().take(40).collect()
}

async fn ensure(state: &AppState) -> Result<(), ApiError> {
    let conn = state.db.lock().await;
    ensure_media_tables(&conn).map_err(ApiError::from)?;
    Ok(())
}

async fn record_upload(
    state: &AppState,
    key: &str,
    player_id: i64,
    kind: &str,
    filename: &str,
    content_type: &str,
    size: Option<usize>,
) -> Result<i64, ApiError> {
    let conn = state.db.lock().await;
    conn.execute(
        "INSERT INTO media_files (key, player_id, kind, filename, content_type, size, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            key,
            player_id,
            kind,
            filename,
            content_type,
            size.map(|s| s as i64),
            now_iso()
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

async fn health() -> Response {
    (
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        "hello, world!",
    )
        .into_response()
}

fn bearer_or_401(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<crate::auth::TokenClaims, ApiError> {
    require_claims(state, headers).map_err(|_| ApiError::unauthorized())
}

fn forbidden(message: &str) -> ApiError {
    ApiError::forbidden(message)
}

fn compact_uuid() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

async fn upload(
    State(state): State<AppState>,
    headers: HeaderMap,
    multipart: Multipart,
) -> ApiResult {
    ensure(&state).await?;
    let claims = bearer_or_401(&state, &headers)?;
    let account_id = claims.account_id().ok_or_else(ApiError::unauthorized)?;
    let staff = has_staff_role(&claims);
    let limit = if staff {
        MAX_STAFF_UPLOAD_BYTES
    } else {
        MAX_UPLOAD_BYTES
    };
    let form = read_multipart(multipart, limit).await?;

    let Some(file) = form.files.first() else {
        if let Some(name) = field(&form.fields, &["imagename", "filename", "name"]) {
            return ok(json!({ "filename": name }));
        }
        return Err(ApiError::bad_request(
            "missing filename or valid upload data",
        ));
    };

    let file_type = field(&form.fields, &["filetype"])
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(0);
    let Some(subfolder) = subfolder_for_type(file_type) else {
        return Err(ApiError::bad_request("missing or unknown FileType"));
    };
    if is_studio_subfolder(subfolder) && !has_studio_access(&claims) {
        return Err(forbidden("Studio access is required"));
    }

    let mut content_type = file
        .content_type
        .clone()
        .unwrap_or_else(|| "application/octet-stream".into());
    if subfolder == "image" {
        let Some(sniffed) = sniff_image(&file.data) else {
            return Err(ApiError::bad_request(
                "file is not a PNG, JPEG, GIF, WebP, or BMP image",
            ));
        };
        content_type = sniffed.to_string();
    }

    let date_prefix = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let filename = format!(
        "{date_prefix}/{}{}",
        compact_uuid(),
        extension_for_type(file_type)
    );
    let key = format!("{subfolder}/{filename}");
    store_file(&state, &key, &content_type, &file.data).await?;
    let original_name = file.filename.clone().unwrap_or_else(|| filename.clone());
    record_upload(
        &state,
        &key,
        account_id,
        subfolder,
        &original_name,
        &content_type,
        Some(file.data.len()),
    )
    .await?;

    let user_agent = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if user_agent.starts_with("RRStudio") {
        return ok(json!({
            "Filename": filename,
            "Hash": base64_sha256(&file.data),
        }));
    }
    ok(json!({ "filename": filename }))
}

async fn upload_unity_assets(
    State(state): State<AppState>,
    headers: HeaderMap,
    multipart: Multipart,
) -> ApiResult {
    ensure(&state).await?;
    let claims = bearer_or_401(&state, &headers)?;
    let account_id = claims.account_id().ok_or_else(ApiError::unauthorized)?;
    if !has_studio_access(&claims) {
        return Err(forbidden("Studio access is required"));
    }
    let form = read_multipart(multipart, MAX_UPLOAD_BYTES).await?;
    if form.files.is_empty() {
        return Err(ApiError::bad_request("No source files supplied."));
    }
    let mut uploaded = Vec::new();
    for file in &form.files {
        let hash = sha256(&file.data);
        let name = source_file_name(&hash);
        let key = format!("unityasset/{name}");
        let content_type = file
            .content_type
            .clone()
            .unwrap_or_else(|| "application/octet-stream".into());
        store_file(&state, &key, &content_type, &file.data).await?;
        record_upload(
            &state,
            &key,
            account_id,
            "unityasset",
            file.filename.as_deref().unwrap_or(&name),
            &content_type,
            Some(file.data.len()),
        )
        .await?;
        uploaded.push(json!({
            "Filename": name,
            "Hash": STANDARD.encode(hash),
        }));
    }
    ok(uploaded)
}

async fn presign_unity_assets(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    ensure(&state).await?;
    let claims = bearer_or_401(&state, &headers)?;
    let account_id = claims.account_id().ok_or_else(ApiError::unauthorized)?;
    if !has_studio_access(&claims) {
        return Err(forbidden("Studio access is required"));
    }
    let body: Value = serde_json::from_slice(&body)
        .map_err(|_| ApiError::bad_request("A malformed file list"))?;
    let Some(entries) = body.as_array() else {
        return Err(ApiError::bad_request("A malformed file list"));
    };
    if entries.len() > 10_000 {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "A malformed file list",
        ));
    }
    let mut answers = Vec::new();
    for entry in entries {
        let hash_text = entry
            .get("Hash")
            .or_else(|| entry.get("hash"))
            .and_then(Value::as_str)
            .ok_or_else(|| ApiError::bad_request("A malformed file list"))?;
        let digest = STANDARD
            .decode(hash_text.trim())
            .map_err(|_| ApiError::bad_request("A malformed file list"))?;
        if digest.len() != 32 {
            return Err(ApiError::bad_request("A malformed file list"));
        }
        let mut hash = [0u8; 32];
        hash.copy_from_slice(&digest);
        let name = source_file_name(&hash);
        let key = format!("unityasset/{name}");
        record_upload(
            &state,
            &key,
            account_id,
            "unityasset",
            &name,
            "application/octet-stream",
            None,
        )
        .await?;
        let url = format!("{}/storage/upload/direct/{key}", state.config.public_url);
        answers.push(json!({
            "Filename": name,
            "Hash": hash_text,
            "OwnershipProof": url,
        }));
    }
    ok(answers)
}

fn valid_direct_key(key: &str) -> bool {
    if key.is_empty() || key.contains("..") || key.contains('\\') || key.starts_with('/') {
        return false;
    }
    matches!(
        key.split('/').next().unwrap_or(""),
        "video"
            | "unityasset"
            | "room"
            | "invention"
            | "data"
            | "roomunityasset"
            | "avatar"
            | "avatarunityasset"
            | "image"
    )
}

/// Local replacement for the direct-to-R2 presigned PUT. The presigned URLs produced by
/// this server point here instead of an object store.
async fn direct_upload(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(key): Path<String>,
    body: Bytes,
) -> ApiResult {
    ensure(&state).await?;
    if !valid_direct_key(&key) {
        return Err(ApiError::bad_request("invalid upload key"));
    }
    if body.len() > MAX_DIRECT_UPLOAD_BYTES {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "file exceeds the upload limit",
        ));
    }
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/octet-stream")
        .to_string();
    store_file(&state, &key, &content_type, &body).await?;
    let conn = state.db.lock().await;
    let updated = conn.execute(
        "UPDATE media_files SET size = ?1, content_type = ?2 WHERE key = ?3 AND size IS NULL",
        params![body.len() as i64, content_type, key],
    )?;
    if updated == 0 {
        conn.execute(
            "INSERT INTO media_files (key, player_id, kind, filename, content_type, size, created_at)
             VALUES (?1, 0, ?2, ?3, ?4, ?5, ?6)",
            params![
                key,
                key.split('/').next().unwrap_or("file"),
                key.rsplit('/').next().unwrap_or(&key),
                content_type,
                body.len() as i64,
                now_iso()
            ],
        )?;
    }
    ok(json!({ "key": key, "size": body.len() }))
}

fn plan_video(filename: &str) -> Option<(String, &'static str)> {
    let dot = filename.rfind('.')?;
    let ext = filename[dot + 1..].to_ascii_lowercase();
    let content_type = match ext.as_str() {
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        _ => return None,
    };
    let stem_raw = &filename[..dot];
    let mut stem = String::new();
    for ch in stem_raw.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() || matches!(lower, '.' | '_' | '-') {
            stem.push(lower);
        } else {
            stem.push('-');
        }
    }
    let stem = stem.trim_matches(|c| c == '-' || c == '.').to_string();
    let stem: String = stem.chars().take(60).collect();
    let stem = if stem.is_empty() {
        "video".to_string()
    } else {
        stem
    };
    Some((
        format!("video/{stem}-{}.{ext}", &compact_uuid()[..8]),
        content_type,
    ))
}

async fn upload_video(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> ApiResult {
    ensure(&state).await?;
    let claims = bearer_or_401(&state, &headers)?;
    let account_id = claims.account_id().ok_or_else(ApiError::unauthorized)?;
    if !can_manage_videos(&claims) {
        return Err(forbidden("Forbidden"));
    }
    let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let filename = parsed
        .get("filename")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let Some((key, content_type)) = plan_video(filename) else {
        return Err(ApiError::bad_request(
            "Choose an .mp4, .m4v, .webm or .mov video",
        ));
    };
    record_upload(
        &state,
        &key,
        account_id,
        "video",
        filename,
        content_type,
        None,
    )
    .await?;
    let upload_url = format!("{}/storage/upload/direct/{key}", state.config.public_url);
    ok(json!({
        "uploadUrl": upload_url,
        "key": key,
        "contentType": content_type,
        "expiresIn": 900,
    }))
}

async fn upload_video_complete(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    ensure(&state).await?;
    let claims = bearer_or_401(&state, &headers)?;
    let account_id = claims.account_id().ok_or_else(ApiError::unauthorized)?;
    if !can_manage_videos(&claims) {
        return Err(forbidden("Forbidden"));
    }
    let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let key = parsed.get("key").and_then(Value::as_str).unwrap_or("");
    if key.is_empty() {
        return Err(ApiError::not_found(
            "No upload was issued to you under that key",
        ));
    }
    let owned: Option<i64> = {
        let conn = state.db.lock().await;
        conn.query_row(
            "SELECT file_id FROM media_files WHERE key = ?1 AND player_id = ?2 AND kind = 'video' AND deleted_at IS NULL LIMIT 1",
            params![key, account_id],
            |row| row.get(0),
        )
        .optional()?
    };
    if owned.is_none() {
        return Err(ApiError::not_found(
            "No upload was issued to you under that key",
        ));
    }
    let Some((bytes, _)) = read_file(&state, key).await? else {
        return Err(ApiError::not_found(
            "Nothing has been uploaded under that key yet",
        ));
    };
    {
        let conn = state.db.lock().await;
        conn.execute(
            "UPDATE media_files SET size = ?1 WHERE key = ?2 AND player_id = ?3",
            params![bytes.len() as i64, key, account_id],
        )?;
    }
    ok(json!({ "key": key, "size": bytes.len() }))
}

async fn list_files(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    ensure(&state).await?;
    let claims = bearer_or_401(&state, &headers)?;
    let account_id = claims.account_id().ok_or_else(ApiError::unauthorized)?;
    if !can_manage_videos(&claims) {
        return Err(forbidden("Forbidden"));
    }
    // Fetch the caller's video records first, then resolve any unconfirmed rows against
    // the local object store.
    let rows: Vec<(i64, String, String, String, String, Option<i64>, String)> = {
        let conn = state.db.lock().await;
        let mut stmt = conn.prepare(
            "SELECT file_id, key, kind, filename, content_type, size, created_at
             FROM media_files
             WHERE player_id = ?1 AND kind = 'video' AND deleted_at IS NULL
             ORDER BY file_id DESC",
        )?;
        let mapped = stmt.query_map(params![account_id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<i64>>(5)?,
                row.get::<_, String>(6)?,
            ))
        })?;
        mapped.collect::<Result<Vec<_>, _>>()?
    };
    let mut files = Vec::new();
    for (id, key, kind, filename, content_type, size, created_at) in rows {
        let size = match size {
            Some(s) => s,
            None => match read_file(&state, &key).await? {
                Some((bytes, _)) => {
                    let conn = state.db.lock().await;
                    conn.execute(
                        "UPDATE media_files SET size = ?1 WHERE file_id = ?2",
                        params![bytes.len() as i64, id],
                    )?;
                    bytes.len() as i64
                }
                None => continue,
            },
        };
        files.push(json!({
            "id": id,
            "key": key,
            "kind": kind,
            "filename": filename,
            "contentType": content_type,
            "size": size,
            "createdAt": created_at,
        }));
    }
    ok(json!({ "files": files }))
}

async fn delete_file_route(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult {
    ensure(&state).await?;
    let claims = bearer_or_401(&state, &headers)?;
    let account_id = claims.account_id().ok_or_else(ApiError::unauthorized)?;
    if !can_manage_videos(&claims) {
        return Err(forbidden("Forbidden"));
    }
    let file_id: i64 = id
        .parse()
        .map_err(|_| ApiError::not_found("That is not one of your files"))?;
    let key: Option<String> = {
        let conn = state.db.lock().await;
        conn.query_row(
            "SELECT key FROM media_files WHERE file_id = ?1 AND player_id = ?2 AND kind = 'video' AND deleted_at IS NULL",
            params![file_id, account_id],
            |row| row.get(0),
        )
        .optional()?
    };
    let Some(key) = key else {
        return Err(ApiError::not_found("That is not one of your files"));
    };
    delete_file(&state, &key).await?;
    {
        let conn = state.db.lock().await;
        conn.execute(
            "UPDATE media_files SET deleted_at = ?1 WHERE file_id = ?2",
            params![now_iso(), file_id],
        )?;
    }
    ok(json!({ "success": true }))
}

async fn openapi() -> ApiResult {
    ok(json!({
        "openapi": "3.1.0",
        "info": { "title": "recflare storage (Rust)", "version": env!("CARGO_PKG_VERSION") },
        "paths": {}
    }))
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(health))
        .route("/upload", post(upload))
        .route("/upload/unityassets", post(upload_unity_assets))
        .route("/upload/unityassets/presign", post(presign_unity_assets))
        .route("/upload/video", post(upload_video))
        .route("/upload/video/complete", post(upload_video_complete))
        .route("/upload/direct/{*key}", put(direct_upload))
        .route("/files", get(list_files))
        .route("/files/{id}", axum::routing::delete(delete_file_route))
        .route("/openapi.json", get(openapi))
        .layer(DefaultBodyLimit::disable())
}
