use axum::{
    Router,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, Uri, header},
    response::IntoResponse,
    routing::{delete, get, post, put},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use crate::{
    auth::{optional_claims, require_claims},
    error::{ApiError, ApiResult},
    state::AppState,
    util::{form_all, form_first, now_iso, now_secs, ok, parse_form_like, query_get, query_pairs},
};

const CHAT_SUCCESS: i64 = 0;
const CHAT_INVALID_ARGUMENTS: i64 = 1;
const CHAT_THREAD_NOT_FOUND: i64 = 2;
const CHAT_MEMBERSHIP_NOT_FOUND: i64 = 3;
const CHAT_PLAYER_ALREADY_ON_THREAD: i64 = 4;
const CHAT_THREAD_TOO_LARGE: i64 = 8;
const CHAT_INVALID_THREAD_JOIN_TYPE: i64 = 13;
const CHAT_PLAYER_BANNED: i64 = 14;
const MAX_THREAD_MEMBERS: usize = 50;
const MAX_MESSAGE_COUNT: i64 = 100;
const DEFAULT_MESSAGE_COUNT: i64 = 16;
const DEFAULT_THREAD_MESSAGE_COUNT: i64 = 50;
const PARTY_INVITE_LIFETIME_MINUTES: i64 = 60;
const LATEST_PARTY_CHAT_KEY: &str = "LatestPartyChat";

fn ensure_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS chat_member_state (
            thread_id INTEGER NOT NULL,
            account_id INTEGER NOT NULL,
            last_read_message_id INTEGER NOT NULL DEFAULT 0,
            is_favorited INTEGER NOT NULL DEFAULT 0,
            snoozed_until TEXT,
            joined_at INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (thread_id, account_id)
        );",
    )
}

fn authed_id(state: &AppState, headers: &HeaderMap) -> Result<i64, ApiError> {
    let claims = optional_claims(state, headers)
        .ok_or_else(|| ApiError::new(StatusCode::UNAUTHORIZED, ""))?;
    claims
        .account_id()
        .ok_or_else(|| ApiError::new(StatusCode::UNAUTHORIZED, ""))
}

fn raw_body(headers: &HeaderMap, body: &Bytes) -> Vec<(String, String)> {
    parse_form_like(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        body,
    )
    .unwrap_or_default()
}

fn body_field(fields: &[(String, String)], name: &str) -> Option<String> {
    form_first(fields, name).or_else(|| form_first(fields, &name.to_ascii_lowercase()))
}

fn parse_count(body: &[(String, String)], uri: &Uri, fallback: i64) -> i64 {
    let raw = query_get(uri.query(), "MessageCount")
        .or_else(|| query_get(uri.query(), "messageCount"))
        .or_else(|| body_field(body, "messageCount"))
        .and_then(|v| v.parse::<i64>().ok());
    match raw {
        Some(v) if v > 0 => v.min(MAX_MESSAGE_COUNT),
        _ => fallback,
    }
}

fn normalize_contents(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.starts_with('{') {
        if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
            if value.get("Data").and_then(Value::as_str).is_some() {
                return trimmed.to_string();
            }
        }
    }
    json!({ "Type": 0, "Version": 1, "Data": raw }).to_string()
}

fn message_dto(data: &Value) -> Value {
    json!({
        "chatMessageId": data.get("chatMessageId").and_then(Value::as_i64).unwrap_or(0),
        "chatThreadId": data.get("chatThreadId").and_then(Value::as_i64).unwrap_or(0),
        "senderPlayerId": data.get("senderPlayerId").and_then(Value::as_i64).unwrap_or(0),
        "timeSent": data.get("timeSent").and_then(Value::as_str).unwrap_or(""),
        "contents": data.get("contents").and_then(Value::as_str).unwrap_or(""),
        "moderationState": data.get("moderationState").and_then(Value::as_i64).unwrap_or(0),
    })
}

fn sent_message_dto(data: &Value) -> Value {
    json!({
        "ChatMessageId": data.get("chatMessageId").and_then(Value::as_i64).unwrap_or(0),
        "ChatThreadId": data.get("chatThreadId").and_then(Value::as_i64).unwrap_or(0),
        "SenderPlayerId": data.get("senderPlayerId").and_then(Value::as_i64).unwrap_or(0),
        "TimeSent": data.get("timeSent").and_then(Value::as_str).unwrap_or(""),
        "Contents": data.get("contents").and_then(Value::as_str).unwrap_or(""),
        "ModerationState": data.get("moderationState").and_then(Value::as_i64).unwrap_or(0),
    })
}

fn thread_meta_sync(conn: &Connection, thread_id: i64) -> rusqlite::Result<Option<Value>> {
    let data: Option<String> = conn
        .query_row(
            "SELECT data FROM chat_threads WHERE thread_id = ?1",
            params![thread_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(data.and_then(|d| serde_json::from_str(&d).ok()))
}

fn member_ids_sync(conn: &Connection, thread_id: i64) -> rusqlite::Result<Vec<i64>> {
    let mut stmt = conn.prepare(
        "SELECT account_id FROM chat_thread_members WHERE thread_id = ?1 ORDER BY account_id ASC",
    )?;
    let rows = stmt.query_map(params![thread_id], |row| row.get(0))?;
    rows.collect()
}

fn messages_sync(conn: &Connection, thread_id: i64, limit: i64) -> rusqlite::Result<Vec<Value>> {
    let mut stmt = conn.prepare(
        "SELECT data FROM chat_messages WHERE thread_id = ?1 ORDER BY message_id DESC LIMIT ?2",
    )?;
    let rows = stmt.query_map(params![thread_id, limit], |row| row.get::<_, String>(0))?;
    let mut out = Vec::new();
    for row in rows {
        if let Ok(value) = serde_json::from_str::<Value>(&row?) {
            out.push(value);
        }
    }
    Ok(out)
}

fn member_state_sync(
    conn: &Connection,
    thread_id: i64,
    account_id: i64,
) -> rusqlite::Result<(i64, bool, Option<String>)> {
    let row: Option<(i64, i64, Option<String>)> = conn
        .query_row(
            "SELECT last_read_message_id, is_favorited, snoozed_until FROM chat_member_state WHERE thread_id = ?1 AND account_id = ?2",
            params![thread_id, account_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    Ok(match row {
        Some((last, fav, snooze)) => (last, fav != 0, snooze),
        None => (0, false, None),
    })
}

fn thread_read_sync(
    conn: &Connection,
    thread_id: i64,
    account_id: i64,
) -> rusqlite::Result<Option<Value>> {
    let Some(meta) = thread_meta_sync(conn, thread_id)? else {
        return Ok(None);
    };
    if !is_member_sync(conn, thread_id, account_id)? {
        return Ok(None);
    }
    let (last_read, favorited, snoozed) = member_state_sync(conn, thread_id, account_id)?;
    let messages = messages_sync(conn, thread_id, 1)?;
    let latest = messages.first().map(message_dto);
    Ok(Some(json!({
        "latestMessage": latest,
        "chatThreadId": thread_id,
        "playerIds": member_ids_sync(conn, thread_id)?,
        "lastReadMessageId": last_read,
        "chatThreadName": meta.get("chatThreadName").and_then(Value::as_str).unwrap_or(""),
        "chatThreadType": meta.get("chatThreadType").and_then(Value::as_i64).unwrap_or(0),
        "snoozedUntil": snoozed,
        "isFavorited": favorited,
    })))
}

fn is_member_sync(conn: &Connection, thread_id: i64, account_id: i64) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM chat_thread_members WHERE thread_id = ?1 AND account_id = ?2)",
        params![thread_id, account_id],
        |row| row.get(0),
    )
}

fn thread_with_messages_sync(
    conn: &Connection,
    thread_id: i64,
    account_id: i64,
    limit: i64,
) -> rusqlite::Result<Option<Value>> {
    let Some(meta) = thread_meta_sync(conn, thread_id)? else {
        return Ok(None);
    };
    if !is_member_sync(conn, thread_id, account_id)? {
        return Ok(None);
    }
    let (last_read, favorited, snoozed) = member_state_sync(conn, thread_id, account_id)?;
    let messages: Vec<Value> = messages_sync(conn, thread_id, limit)?
        .iter()
        .map(message_dto)
        .collect();
    Ok(Some(json!({
        "chatThreadId": thread_id,
        "playerIds": member_ids_sync(conn, thread_id)?,
        "lastReadMessageId": last_read,
        "chatThreadName": meta.get("chatThreadName").and_then(Value::as_str).unwrap_or(""),
        "chatThreadType": meta.get("chatThreadType").and_then(Value::as_i64).unwrap_or(0),
        "snoozedUntil": snoozed,
        "isFavorited": favorited,
        "messages": messages,
    })))
}

fn next_id(conn: &Connection, table: &str, column: &str) -> rusqlite::Result<i64> {
    conn.query_row(
        &format!("SELECT COALESCE(MAX({column}), 0) + 1 FROM {table}"),
        [],
        |row| row.get(0),
    )
}

fn create_thread_sync(
    conn: &Connection,
    members: &[i64],
    name: &str,
    thread_type: i64,
) -> rusqlite::Result<i64> {
    let thread_id = next_id(conn, "chat_threads", "thread_id")?;
    let now = now_secs();
    let meta = json!({
        "chatThreadId": thread_id,
        "chatThreadName": name,
        "chatThreadType": thread_type,
        "createdAt": now,
    });
    conn.execute(
        "INSERT INTO chat_threads (thread_id, data) VALUES (?1, ?2)",
        params![thread_id, meta.to_string()],
    )?;
    for member in members {
        add_member_sync(conn, thread_id, *member, now)?;
    }
    Ok(thread_id)
}

fn add_member_sync(
    conn: &Connection,
    thread_id: i64,
    account_id: i64,
    joined_at: i64,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO chat_thread_members (thread_id, account_id) VALUES (?1, ?2)",
        params![thread_id, account_id],
    )?;
    conn.execute(
        "INSERT OR IGNORE INTO chat_member_state (thread_id, account_id, last_read_message_id, is_favorited, snoozed_until, joined_at)
         VALUES (?1, ?2, 0, 0, NULL, ?3)",
        params![thread_id, account_id, joined_at],
    )?;
    Ok(())
}

fn find_thread_members_sync(conn: &Connection, members: &[i64]) -> rusqlite::Result<Option<i64>> {
    let mut wanted = members.to_vec();
    wanted.sort_unstable();
    wanted.dedup();
    let mut stmt = conn.prepare("SELECT thread_id FROM chat_threads")?;
    let ids: Vec<i64> = stmt
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    for id in ids {
        let meta = thread_meta_sync(conn, id)?;
        if meta
            .and_then(|m| m.get("chatThreadType").and_then(Value::as_i64))
            .unwrap_or(0)
            != 0
        {
            continue;
        }
        let mut existing = member_ids_sync(conn, id)?;
        existing.sort_unstable();
        existing.dedup();
        if existing == wanted {
            return Ok(Some(id));
        }
    }
    Ok(None)
}

fn post_message_sync(
    conn: &Connection,
    thread_id: i64,
    sender: i64,
    contents: &str,
) -> rusqlite::Result<Value> {
    let message_id = next_id(conn, "chat_messages", "message_id")?;
    let message = json!({
        "chatMessageId": message_id,
        "chatThreadId": thread_id,
        "senderPlayerId": sender,
        "timeSent": now_iso(),
        "contents": normalize_contents(contents),
        "moderationState": 0,
    });
    conn.execute(
        "INSERT INTO chat_messages (message_id, thread_id, data) VALUES (?1, ?2, ?3)",
        params![message_id, thread_id, message.to_string()],
    )?;
    conn.execute(
        "INSERT INTO chat_member_state (thread_id, account_id, last_read_message_id, is_favorited, snoozed_until, joined_at)
         VALUES (?1, ?2, ?3, 0, NULL, ?4)
         ON CONFLICT(thread_id, account_id) DO UPDATE SET last_read_message_id = excluded.last_read_message_id",
        params![thread_id, sender, message_id, now_secs()],
    )?;
    Ok(message)
}

fn member_ids_from_request(uri: &Uri, body: &[(String, String)], keys: &[&str]) -> Vec<i64> {
    let mut raw: Vec<String> = Vec::new();
    for (k, v) in query_pairs(uri.query()) {
        if keys.iter().any(|want| k.eq_ignore_ascii_case(want)) {
            raw.push(v);
        }
    }
    for key in keys {
        raw.extend(form_all(body, key));
    }
    let mut ids = Vec::new();
    for value in raw {
        for part in value.split(',') {
            if let Ok(id) = part.trim().parse::<i64>() {
                if id > 0 && !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
    }
    ids
}

fn parse_privacy_name(value: &str) -> Option<i64> {
    match value.trim().to_ascii_lowercase().as_str() {
        "0" | "friends" => Some(0),
        "1" | "favorites" | "favourites" => Some(1),
        "2" | "noone" | "no_one" | "none" => Some(2),
        _ => None,
    }
}

fn read_privacy_sync(conn: &Connection, account_id: i64) -> rusqlite::Result<Value> {
    let get = |key: &str| -> rusqlite::Result<i64> {
        let value: Option<String> = conn
            .query_row(
                "SELECT value FROM player_settings WHERE account_id = ?1 AND key = ?2",
                params![account_id, key],
                |row| row.get(0),
            )
            .optional()?;
        Ok(value.as_deref().and_then(parse_privacy_name).unwrap_or(0))
    };
    Ok(json!({
        "playerId": account_id,
        "directMessagePrivacySetting": get("directMessagePrivacySetting")?,
        "groupChatPrivacySetting": get("groupChatPrivacySetting")?,
    }))
}

async fn health() -> axum::Json<Value> {
    axum::Json(json!({ "service": "chat", "status": "ok" }))
}

async fn party_invite_settings(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let _ = authed_id(&state, &headers)?;
    ok(json!({ "InviteLinkLifetimeInMinutes": PARTY_INVITE_LIFETIME_MINUTES }))
}

async fn get_privacy(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let id = authed_id(&state, &headers)?;
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    ok(read_privacy_sync(&conn, id)?)
}

async fn put_privacy(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> ApiResult {
    let id = authed_id(&state, &headers)?;
    let fields = raw_body(&headers, &body);
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    for (field, key) in [
        ("directMessagePrivacySetting", "directMessagePrivacySetting"),
        ("groupChatPrivacySetting", "groupChatPrivacySetting"),
    ] {
        if let Some(value) = body_field(&fields, field) {
            if let Some(parsed) = parse_privacy_name(&value) {
                let name = match parsed {
                    0 => "Friends",
                    1 => "Favorites",
                    _ => "NoOne",
                };
                conn.execute(
                    "INSERT INTO player_settings (account_id, key, value) VALUES (?1, ?2, ?3)
                     ON CONFLICT(account_id, key) DO UPDATE SET value = excluded.value",
                    params![id, key, name],
                )?;
            }
        }
    }
    ok(read_privacy_sync(&conn, id)?)
}

async fn check_can_dm(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let _ = authed_id(&state, &headers)?;
    ok(CHAT_SUCCESS)
}

async fn list_threads(State(state): State<AppState>, headers: HeaderMap, uri: Uri) -> ApiResult {
    let id = authed_id(&state, &headers)?;
    let limit = parse_count(&[], &uri, DEFAULT_MESSAGE_COUNT);
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    let mut stmt = conn.prepare(
        "SELECT t.thread_id FROM chat_thread_members m
         JOIN chat_threads t ON t.thread_id = m.thread_id
         WHERE m.account_id = ?1",
    )?;
    let ids: Vec<i64> = stmt
        .query_map(params![id], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let mut threads = Vec::new();
    for thread_id in ids {
        if let Some(value) = thread_read_sync(&conn, thread_id, id)? {
            let last_id = value
                .get("latestMessage")
                .and_then(|m| m.get("chatMessageId"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            threads.push((last_id, thread_id, value));
        }
    }
    threads.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
    threads.truncate(limit.max(1) as usize);
    ok(threads.into_iter().map(|(_, _, v)| v).collect::<Vec<_>>())
}

async fn create_thread(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> ApiResult {
    let id = authed_id(&state, &headers)?;
    let fields = raw_body(&headers, &body);
    let mut members = member_ids_from_request(&uri, &fields, &["ids", "memberIds", "playerIds"]);
    if !members.contains(&id) {
        members.insert(0, id);
    }
    if members.len() < 2 || members.len() > MAX_THREAD_MEMBERS {
        return Ok(StatusCode::BAD_REQUEST.into_response());
    }
    let contents = body_field(&fields, "messageContents").unwrap_or_default();
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    let (thread_id, _created) = match find_thread_members_sync(&conn, &members)? {
        Some(t) => (t, false),
        None => (create_thread_sync(&conn, &members, "", 0)?, true),
    };
    let posted = if contents.trim().is_empty() {
        None
    } else {
        Some(post_message_sync(&conn, thread_id, id, &contents)?)
    };
    let thread = thread_read_sync(&conn, thread_id, id)?.unwrap_or(Value::Null);
    let result = if posted.is_some() {
        CHAT_SUCCESS
    } else {
        CHAT_INVALID_ARGUMENTS
    };
    ok(json!({ "chatThread": thread, "chatResult": result }))
}

async fn with_members(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> ApiResult {
    let id = authed_id(&state, &headers)?;
    let fields = raw_body(&headers, &body);
    let mut members = member_ids_from_request(&uri, &fields, &["ids", "memberIds", "playerIds"]);
    if !members.contains(&id) {
        members.insert(0, id);
    }
    if members.len() < 2 || members.len() > MAX_THREAD_MEMBERS {
        return Ok(StatusCode::BAD_REQUEST.into_response());
    }
    let limit = parse_count(&fields, &uri, DEFAULT_THREAD_MESSAGE_COUNT);
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    let thread_id = match find_thread_members_sync(&conn, &members)? {
        Some(t) => t,
        None => create_thread_sync(&conn, &members, "", 0)?,
    };
    let Some(thread) = thread_with_messages_sync(&conn, thread_id, id, limit)? else {
        return Ok(StatusCode::INTERNAL_SERVER_ERROR.into_response());
    };
    ok(thread)
}

async fn get_thread(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
) -> ApiResult {
    let caller = authed_id(&state, &headers)?;
    let thread_id: i64 = id
        .parse()
        .map_err(|_| ApiError::not_found("thread not found"))?;
    let limit = parse_count(&[], &uri, DEFAULT_THREAD_MESSAGE_COUNT);
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    match thread_with_messages_sync(&conn, thread_id, caller, limit)? {
        Some(thread) => ok(thread),
        None => Err(ApiError::not_found("thread not found")),
    }
}

async fn get_thread_messages(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
) -> ApiResult {
    let caller = authed_id(&state, &headers)?;
    let thread_id: i64 = id
        .parse()
        .map_err(|_| ApiError::not_found("thread not found"))?;
    let limit = parse_count(&[], &uri, DEFAULT_MESSAGE_COUNT);
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    if !is_member_sync(&conn, thread_id, caller)? {
        return Err(ApiError::not_found("thread not found"));
    }
    let messages: Vec<Value> = messages_sync(&conn, thread_id, limit)?
        .iter()
        .map(message_dto)
        .collect();
    ok(messages)
}

async fn send_message(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> ApiResult {
    let caller = authed_id(&state, &headers)?;
    let thread_id: i64 = id
        .parse()
        .map_err(|_| ApiError::not_found("thread not found"))?;
    let fields = raw_body(&headers, &body);
    let limit = parse_count(&fields, &uri, DEFAULT_THREAD_MESSAGE_COUNT);
    let contents = body_field(&fields, "messageContents")
        .or_else(|| body_field(&fields, "contents"))
        .unwrap_or_default();
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    if thread_meta_sync(&conn, thread_id)?.is_none() {
        let thread = Value::Null;
        return ok(
            json!({ "ChatMessage": null, "ChatResult": CHAT_THREAD_NOT_FOUND, "chatResult": CHAT_THREAD_NOT_FOUND, "chatThread": thread }),
        );
    }
    if !is_member_sync(&conn, thread_id, caller)? {
        return ok(
            json!({ "ChatMessage": null, "ChatResult": CHAT_MEMBERSHIP_NOT_FOUND, "chatResult": CHAT_MEMBERSHIP_NOT_FOUND, "chatThread": null }),
        );
    }
    if contents.trim().is_empty() {
        return ok(
            json!({ "ChatMessage": null, "ChatResult": CHAT_INVALID_ARGUMENTS, "chatResult": CHAT_INVALID_ARGUMENTS, "chatThread": thread_with_messages_sync(&conn, thread_id, caller, limit)? }),
        );
    }
    let message = post_message_sync(&conn, thread_id, caller, &contents)?;
    let thread = thread_with_messages_sync(&conn, thread_id, caller, limit)?;
    ok(json!({
        "ChatMessage": sent_message_dto(&message),
        "ChatResult": CHAT_SUCCESS,
        "chatResult": CHAT_SUCCESS,
        "chatThread": thread,
    }))
}

async fn rename_thread(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let caller = authed_id(&state, &headers)?;
    let thread_id: i64 = id.parse().unwrap_or(0);
    let fields = raw_body(&headers, &body);
    let name = body_field(&fields, "name")
        .unwrap_or_default()
        .trim()
        .chars()
        .take(64)
        .collect::<String>();
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    if !is_member_sync(&conn, thread_id, caller)? {
        return ok(CHAT_MEMBERSHIP_NOT_FOUND);
    }
    if let Some(mut meta) = thread_meta_sync(&conn, thread_id)? {
        meta.as_object_mut()
            .expect("object")
            .insert("chatThreadName".into(), json!(name));
        conn.execute(
            "UPDATE chat_threads SET data = ?1 WHERE thread_id = ?2",
            params![meta.to_string(), thread_id],
        )?;
    }
    ok(CHAT_SUCCESS)
}

async fn leave_thread(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> ApiResult {
    let caller = authed_id(&state, &headers)?;
    let thread_id: i64 = id.parse().unwrap_or(0);
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    if !is_member_sync(&conn, thread_id, caller)? {
        return ok(CHAT_MEMBERSHIP_NOT_FOUND);
    }
    conn.execute(
        "DELETE FROM chat_thread_members WHERE thread_id = ?1 AND account_id = ?2",
        params![thread_id, caller],
    )?;
    conn.execute(
        "DELETE FROM chat_member_state WHERE thread_id = ?1 AND account_id = ?2",
        params![thread_id, caller],
    )?;
    ok(CHAT_SUCCESS)
}

async fn snooze_thread(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> ApiResult {
    let caller = authed_id(&state, &headers)?;
    let thread_id: i64 = id.parse().unwrap_or(0);
    let fields = raw_body(&headers, &body);
    let on = query_get(uri.query(), "snooze")
        .or_else(|| body_field(&fields, "snooze"))
        .map(|v| !matches!(v.to_ascii_lowercase().as_str(), "false" | "0" | "off"))
        .unwrap_or(true);
    let until = if on {
        Some("9999-12-31T23:59:59.999Z".to_string())
    } else {
        None
    };
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    if !is_member_sync(&conn, thread_id, caller)? {
        return ok(CHAT_MEMBERSHIP_NOT_FOUND);
    }
    conn.execute(
        "INSERT INTO chat_member_state (thread_id, account_id, last_read_message_id, is_favorited, snoozed_until, joined_at)
         VALUES (?1, ?2, 0, 0, ?3, ?4)
         ON CONFLICT(thread_id, account_id) DO UPDATE SET snoozed_until = excluded.snoozed_until",
        params![thread_id, caller, until, now_secs()],
    )?;
    ok(CHAT_SUCCESS)
}

async fn favorite_thread(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> ApiResult {
    let caller = authed_id(&state, &headers)?;
    let thread_id: i64 = id.parse().unwrap_or(0);
    let fields = raw_body(&headers, &body);
    let is_fav = query_get(uri.query(), "isFavorited")
        .or_else(|| query_get(uri.query(), "favorite"))
        .or_else(|| body_field(&fields, "isFavorited"))
        .or_else(|| body_field(&fields, "favorite"))
        .map(|v| matches!(v.to_ascii_lowercase().as_str(), "true" | "1" | "on" | "yes"))
        .unwrap_or(true);
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    if !is_member_sync(&conn, thread_id, caller)? {
        return ok(json!({ "ChatResult": CHAT_MEMBERSHIP_NOT_FOUND, "IsFavorited": false }));
    }
    conn.execute(
        "INSERT INTO chat_member_state (thread_id, account_id, last_read_message_id, is_favorited, snoozed_until, joined_at)
         VALUES (?1, ?2, 0, ?3, NULL, ?4)
         ON CONFLICT(thread_id, account_id) DO UPDATE SET is_favorited = excluded.is_favorited",
        params![thread_id, caller, is_fav as i64, now_secs()],
    )?;
    ok(json!({ "ChatResult": CHAT_SUCCESS, "IsFavorited": is_fav }))
}

async fn read_thread_impl(
    state: &AppState,
    thread_id: i64,
    message_id: Option<i64>,
    headers: &HeaderMap,
) -> ApiResult {
    let caller = authed_id(state, headers)?;
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    if !is_member_sync(&conn, thread_id, caller)? {
        return ok(CHAT_MEMBERSHIP_NOT_FOUND);
    }
    let last_id: i64 = match message_id {
        Some(raw) => raw,
        None => messages_sync(&conn, thread_id, 1)?
            .first()
            .and_then(|m| m.get("chatMessageId"))
            .and_then(Value::as_i64)
            .unwrap_or(0),
    };
    conn.execute(
        "INSERT INTO chat_member_state (thread_id, account_id, last_read_message_id, is_favorited, snoozed_until, joined_at)
         VALUES (?1, ?2, ?3, 0, NULL, ?4)
         ON CONFLICT(thread_id, account_id) DO UPDATE SET last_read_message_id = excluded.last_read_message_id",
        params![thread_id, caller, last_id, now_secs()],
    )?;
    ok(CHAT_SUCCESS)
}

async fn read_thread(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> ApiResult {
    read_thread_impl(&state, id.parse().unwrap_or(0), None, &headers).await
}

async fn read_message(
    State(state): State<AppState>,
    Path((id, message_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult {
    read_thread_impl(
        &state,
        id.parse().unwrap_or(0),
        Some(message_id.parse().unwrap_or(0)),
        &headers,
    )
    .await
}

async fn add_member(
    State(state): State<AppState>,
    Path((id, player_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult {
    let caller = authed_id(&state, &headers)?;
    let thread_id: i64 = id.parse().unwrap_or(0);
    let target: i64 = player_id.parse().unwrap_or(0);
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    if !is_member_sync(&conn, thread_id, caller)? {
        return ok(CHAT_MEMBERSHIP_NOT_FOUND);
    }
    if is_member_sync(&conn, thread_id, target)? {
        return ok(CHAT_PLAYER_ALREADY_ON_THREAD);
    }
    let count = member_ids_sync(&conn, thread_id)?.len();
    if count >= MAX_THREAD_MEMBERS {
        return ok(CHAT_THREAD_TOO_LARGE);
    }
    add_member_sync(&conn, thread_id, target, now_secs())?;
    ok(CHAT_SUCCESS)
}

async fn remove_member(
    State(state): State<AppState>,
    Path((id, player_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult {
    let caller = authed_id(&state, &headers)?;
    let thread_id: i64 = id.parse().unwrap_or(0);
    let target: i64 = player_id.parse().unwrap_or(0);
    if caller != target {
        return Ok(StatusCode::FORBIDDEN.into_response());
    }
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    if !is_member_sync(&conn, thread_id, caller)? {
        return ok(CHAT_MEMBERSHIP_NOT_FOUND);
    }
    conn.execute(
        "DELETE FROM chat_thread_members WHERE thread_id = ?1 AND account_id = ?2",
        params![thread_id, caller],
    )?;
    ok(CHAT_SUCCESS)
}

fn party_thread_sync(
    conn: &Connection,
    thread_id: i64,
    account_id: i64,
) -> rusqlite::Result<Option<Value>> {
    let Some(meta) = thread_meta_sync(conn, thread_id)? else {
        return Ok(None);
    };
    if meta.get("chatThreadType").and_then(Value::as_i64) != Some(2) {
        return Ok(None);
    }
    let (last_read, favorited, snoozed) = member_state_sync(conn, thread_id, account_id)?;
    let messages = messages_sync(conn, thread_id, DEFAULT_THREAD_MESSAGE_COUNT)?;
    let sent: Vec<Value> = messages.iter().map(sent_message_dto).collect();
    let latest = sent.first().cloned();
    let name = meta
        .get("chatThreadName")
        .and_then(Value::as_str)
        .unwrap_or("");
    Ok(Some(json!({
        "ChatThreadId": thread_id,
        "ChatThreadType": 2,
        "LastReadMessageId": last_read,
        "Messages": sent,
        "LatestMessage": latest,
        "PlayerIds": member_ids_sync(conn, thread_id)?,
        "ChatThreadName": if name.is_empty() { Value::Null } else { json!(name) },
        "SnoozedUntil": snoozed,
        "IsFavorited": favorited,
        "ClubId": Value::Null,
    })))
}

async fn get_party(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let caller = authed_id(&state, &headers)?;
    let claims = optional_claims(&state, &headers);
    let list_response = claims
        .as_ref()
        .map(|c| c.build().as_str() >= "20260323")
        .unwrap_or(false);
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    let party_id: Option<i64> = conn
        .query_row(
            "SELECT thread_id FROM chat_threads WHERE json_extract(data, '$.chatThreadType') = 2
             AND thread_id IN (SELECT thread_id FROM chat_thread_members WHERE account_id = ?1)
             ORDER BY thread_id DESC LIMIT 1",
            params![caller],
            |row| row.get(0),
        )
        .optional()?;
    let Some(thread_id) = party_id else {
        return ok(if list_response { json!([]) } else { json!({}) });
    };
    let Some(thread) = party_thread_sync(&conn, thread_id, caller)? else {
        return ok(if list_response { json!([]) } else { json!({}) });
    };
    ok(if list_response {
        json!([thread])
    } else {
        thread
    })
}

async fn create_party(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let caller = authed_id(&state, &headers)?;
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    let thread_id = create_thread_sync(&conn, &[caller], "", 2)?;
    conn.execute(
        "INSERT INTO player_settings (account_id, key, value) VALUES (?1, ?2, ?3)
         ON CONFLICT(account_id, key) DO UPDATE SET value = excluded.value",
        params![caller, LATEST_PARTY_CHAT_KEY, thread_id.to_string()],
    )?;
    let thread = party_thread_sync(&conn, thread_id, caller)?.unwrap_or(Value::Null);
    ok(json!({ "ChatThread": thread, "ChatResult": CHAT_SUCCESS }))
}

async fn join_party(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> ApiResult {
    let caller = authed_id(&state, &headers)?;
    let thread_id: i64 = id.parse().unwrap_or(0);
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    let Some(meta) = thread_meta_sync(&conn, thread_id)? else {
        return ok(CHAT_THREAD_NOT_FOUND);
    };
    if meta.get("chatThreadType").and_then(Value::as_i64) != Some(2) {
        return ok(CHAT_INVALID_THREAD_JOIN_TYPE);
    }
    if is_member_sync(&conn, thread_id, caller)? {
        return ok(CHAT_PLAYER_ALREADY_ON_THREAD);
    }
    if member_ids_sync(&conn, thread_id)?.len() >= MAX_THREAD_MEMBERS {
        return ok(CHAT_THREAD_TOO_LARGE);
    }
    // Party invites stay valid for one hour from creation.
    let created = meta.get("createdAt").and_then(Value::as_i64).unwrap_or(0);
    if created > 0 && now_secs() - created > PARTY_INVITE_LIFETIME_MINUTES * 60 {
        return ok(CHAT_THREAD_NOT_FOUND);
    }
    add_member_sync(&conn, thread_id, caller, now_secs())?;
    conn.execute(
        "INSERT INTO player_settings (account_id, key, value) VALUES (?1, ?2, ?3)
         ON CONFLICT(account_id, key) DO UPDATE SET value = excluded.value",
        params![caller, LATEST_PARTY_CHAT_KEY, thread_id.to_string()],
    )?;
    ok(CHAT_SUCCESS)
}

async fn openapi() -> ApiResult {
    ok(json!({
        "openapi": "3.1.0",
        "info": { "title": "recflare chat (Rust)", "version": env!("CARGO_PKG_VERSION") },
        "paths": {}
    }))
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(health))
        .route("/settings/partyinvite", get(party_invite_settings))
        .route("/thread", get(list_threads).post(create_thread))
        .route("/thread/party", get(get_party).post(create_party))
        .route("/thread/withmembers", post(with_members))
        .route(
            "/thread/chatPrivacySetting",
            get(get_privacy).put(put_privacy),
        )
        .route(
            "/thread/checkCanSendDirectMessageWithPrivacySetting",
            get(check_can_dm),
        )
        .route(
            "/thread/{id}/message",
            get(get_thread_messages).post(send_message),
        )
        .route("/thread/{id}/joinpartychat", post(join_party))
        .route(
            "/thread/{id}/member/{player_id}",
            post(add_member).delete(remove_member),
        )
        .route(
            "/thread/{id}/rename",
            post(rename_thread).put(rename_thread),
        )
        .route(
            "/thread/{id}/leave",
            post(leave_thread).delete(leave_thread),
        )
        .route(
            "/thread/{id}/snooze",
            post(snooze_thread).put(snooze_thread),
        )
        .route(
            "/thread/{id}/favorite",
            post(favorite_thread).put(favorite_thread),
        )
        .route("/thread/{id}/read", post(read_thread).put(read_thread))
        .route(
            "/thread/{id}/message/{message_id}/read",
            post(read_message).put(read_message),
        )
        .route("/thread/{id}", get(get_thread).post(send_message))
        .route("/openapi.json", get(openapi))
}
