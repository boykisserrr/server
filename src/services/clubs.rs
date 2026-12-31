use axum::{
    Router,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use crate::{
    auth::{load_account, optional_claims, require_claims},
    error::{ApiError, ApiResult},
    state::AppState,
    util::{form_first, now_iso, now_secs, ok, ok_status, parse_form_like, query_get, stable_id},
};

const MEMBER: i64 = 10;
const MODERATOR: i64 = 20;
const COOWNER: i64 = 30;
const CREATOR: i64 = 100;
const BANNED: i64 = -1;
const PENDING_REQUESTED: i64 = 1;
const MAX_CLUB_NAME: usize = 40;
const MAX_CLUB_DESCRIPTION: usize = 1000;

fn ensure_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS club_announcements (
            announcement_id INTEGER PRIMARY KEY AUTOINCREMENT,
            club_id INTEGER NOT NULL,
            account_id INTEGER NOT NULL,
            data TEXT NOT NULL,
            created_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_club_ann_club ON club_announcements(club_id, announcement_id);
        CREATE TABLE IF NOT EXISTS club_gallery (
            club_id INTEGER NOT NULL,
            idx INTEGER NOT NULL,
            image_name TEXT NOT NULL,
            PRIMARY KEY (club_id, idx)
        );",
    )
}

fn body_fields(headers: &HeaderMap, body: &Bytes) -> Vec<(String, String)> {
    parse_form_like(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        body,
    )
    .unwrap_or_default()
}

fn body_field(fields: &[(String, String)], name: &str) -> Option<String> {
    form_first(fields, name).or_else(|| {
        fields
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
    })
}

fn caller_id(state: &AppState, headers: &HeaderMap) -> Option<i64> {
    optional_claims(state, headers)?.account_id()
}

fn err_envelope(message: &str) -> Value {
    json!({ "error": message, "success": false, "value": null })
}

fn ok_envelope(value: Value) -> Value {
    json!({ "error": "", "success": true, "value": value })
}

fn club_error(message: &str) -> ApiResult {
    ok_status(StatusCode::BAD_REQUEST, err_envelope(message))
}

fn membership_sync(conn: &Connection, club_id: i64, account_id: i64) -> rusqlite::Result<i64> {
    let data: Option<String> = conn
        .query_row(
            "SELECT data FROM club_members WHERE club_id = ?1 AND account_id = ?2",
            params![club_id, account_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(data
        .and_then(|d| serde_json::from_str::<Value>(&d).ok())
        .and_then(|v| v.get("MembershipType").and_then(Value::as_i64))
        .unwrap_or(0))
}

fn set_membership_sync(
    conn: &Connection,
    club_id: i64,
    account_id: i64,
    membership_type: i64,
) -> rusqlite::Result<()> {
    let existing: Option<String> = conn
        .query_row(
            "SELECT data FROM club_members WHERE club_id = ?1 AND account_id = ?2",
            params![club_id, account_id],
            |row| row.get(0),
        )
        .optional()?;
    let created_at = existing
        .as_deref()
        .and_then(|d| serde_json::from_str::<Value>(d).ok())
        .and_then(|v| {
            v.get("CreatedAt")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(now_iso);
    let member_id = stable_id(&format!("club-member:{club_id}:{account_id}"));
    let data = json!({
        "ClubMemberId": member_id,
        "ClubId": club_id,
        "AccountId": account_id,
        "MembershipType": membership_type,
        "CreatedAt": created_at,
    });
    conn.execute(
        "INSERT INTO club_members (club_id, account_id, data) VALUES (?1, ?2, ?3)
         ON CONFLICT(club_id, account_id) DO UPDATE SET data = excluded.data",
        params![club_id, account_id, data.to_string()],
    )?;
    Ok(())
}

fn raw_club_sync(conn: &Connection, club_id: i64) -> rusqlite::Result<Option<Value>> {
    let data: Option<String> = conn
        .query_row(
            "SELECT data FROM clubs WHERE club_id = ?1",
            params![club_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(data.and_then(|d| serde_json::from_str::<Value>(&d).ok()))
}

fn member_count_sync(conn: &Connection, club_id: i64) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT COUNT(*) FROM club_members
         WHERE club_id = ?1 AND CAST(json_extract(data, '$.MembershipType') AS INTEGER) >= 10",
        params![club_id],
        |row| row.get(0),
    )
}

fn club_sync(conn: &Connection, club_id: i64) -> rusqlite::Result<Option<Value>> {
    let Some(mut club) = raw_club_sync(conn, club_id)? else {
        return Ok(None);
    };
    let count = member_count_sync(conn, club_id)?;
    if let Some(obj) = club.as_object_mut() {
        obj.insert("MemberCount".into(), json!(count));
        // Fill fields older rows may not have, so the client always gets the full DTO.
        obj.entry("Description").or_insert_with(|| json!(""));
        obj.entry("Category").or_insert_with(|| json!(""));
        obj.entry("Visibility").or_insert_with(|| json!(1));
        obj.entry("Joinability").or_insert_with(|| json!(0));
        obj.entry("AllowJuniors").or_insert_with(|| json!(true));
        obj.entry("MainImageName")
            .or_insert_with(|| json!("DefaultImgPurple"));
        obj.entry("ClubType").or_insert_with(|| json!(0));
        obj.entry("ClubhouseRoomId").or_insert(Value::Null);
        obj.entry("IsRRO").or_insert_with(|| json!(false));
        obj.entry("MinLevel").or_insert_with(|| json!(0));
        obj.entry("State").or_insert_with(|| json!(0));
    }
    Ok(Some(club))
}

fn save_club_sync(conn: &Connection, club_id: i64, club: &Value) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE clubs SET data = ?1 WHERE club_id = ?2",
        params![club.to_string(), club_id],
    )?;
    Ok(())
}

fn permission(
    club_id: i64,
    tier: i64,
    approve: bool,
    ban: bool,
    event: bool,
    edit: bool,
    perms: bool,
    announce: bool,
) -> Value {
    json!({
        "ClubId": club_id,
        "Type": tier,
        "ApproveMember": approve,
        "BanUnban": ban,
        "CreateEvent": event,
        "EditDetails": edit,
        "EditPermissionSettings": perms,
        "PostAnnouncement": announce,
    })
}

fn gallery_sync(conn: &Connection, club: &Value) -> rusqlite::Result<Vec<Value>> {
    let club_id = club.get("ClubId").and_then(Value::as_i64).unwrap_or(0);
    let creator = club
        .get("CreatorAccountId")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let mut stmt =
        conn.prepare("SELECT image_name FROM club_gallery WHERE club_id = ?1 ORDER BY idx ASC")?;
    let names: Vec<String> = stmt
        .query_map(params![club_id], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    Ok(names
        .into_iter()
        .enumerate()
        .map(|(i, name)| {
            json!({
                "Id": stable_id(&format!("club-image:{club_id}:{i}:{name}")),
                "Type": 3,
                "Accessibility": 1,
                "AccessibilityLocked": false,
                "ImageName": name,
                "Description": Value::Null,
                "PlayerId": creator,
                "TaggedPlayerIds": [],
                "RoomId": Value::Null,
                "PlayerEventId": Value::Null,
                "CreatedAt": club.get("CreatedAt").and_then(Value::as_str).unwrap_or(""),
                "CheerCount": 0,
                "CommentCount": 0,
            })
        })
        .collect())
}

fn details_sync(
    conn: &Connection,
    club_id: i64,
    viewer: Option<i64>,
) -> rusqlite::Result<Option<Value>> {
    let Some(club) = club_sync(conn, club_id)? else {
        return Ok(None);
    };
    let my_type = match viewer {
        Some(id) => membership_sync(conn, club_id, id)?,
        None => 0,
    };
    Ok(Some(json!({
        "AdditionalImages": gallery_sync(conn, &club)?,
        "Club": club,
        "ClubId": club_id,
        "CoownerPermissions": permission(club_id, COOWNER, true, true, true, true, true, true),
        "CustomTags": [],
        "MemberPermissions": permission(club_id, MEMBER, false, false, false, false, false, false),
        "ModeratorPermissions": permission(club_id, MODERATOR, true, true, false, false, false, false),
        "MyMembershipType": my_type,
    })))
}

fn create_club_sync(
    conn: &Connection,
    creator_id: i64,
    name: &str,
    description: &str,
    category: &str,
    club_type: i64,
    visibility: i64,
    joinability: i64,
) -> rusqlite::Result<i64> {
    let club_id: i64 = conn.query_row(
        "SELECT COALESCE(MAX(club_id), 0) + 1 FROM clubs",
        [],
        |row| row.get(0),
    )?;
    let club = json!({
        "ClubId": club_id,
        "Name": name,
        "Description": description,
        "Category": category,
        "Visibility": visibility,
        "Joinability": joinability,
        "AllowJuniors": true,
        "MainImageName": if club_type == 1 { "" } else { "DefaultImgPurple" },
        "ClubType": club_type,
        "ClubhouseRoomId": Value::Null,
        "CreatorAccountId": creator_id,
        "IsRRO": false,
        "MinLevel": 0,
        "State": 0,
        "MemberCount": 1,
        "CreatedAt": now_iso(),
    });
    conn.execute(
        "INSERT INTO clubs (club_id, data) VALUES (?1, ?2)",
        params![club_id, club.to_string()],
    )?;
    set_membership_sync(conn, club_id, creator_id, CREATOR)?;
    Ok(club_id)
}

fn valid_club_name(name: &str) -> bool {
    !name.is_empty()
        && name.chars().count() <= MAX_CLUB_NAME
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || c.is_whitespace() || " '-_.,!?&()".contains(c))
}

fn get_or_create_subscription_club_sync(
    conn: &Connection,
    account_id: i64,
) -> rusqlite::Result<Option<i64>> {
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM accounts WHERE account_id = ?1)",
        params![account_id],
        |row| row.get(0),
    )?;
    if !exists {
        return Ok(None);
    }
    let existing: Option<i64> = conn
        .query_row(
            "SELECT club_id FROM clubs WHERE json_extract(data, '$.ClubType') = 1
             AND json_extract(data, '$.CreatorAccountId') = ?1 ORDER BY club_id ASC LIMIT 1",
            params![account_id],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(id) = existing {
        return Ok(Some(id));
    }
    let username: Option<String> = conn
        .query_row(
            "SELECT json_extract(data, '$.username') FROM accounts WHERE account_id = ?1",
            params![account_id],
            |row| row.get(0),
        )
        .optional()?;
    let name = format!(
        "{} subscribers",
        username.unwrap_or_else(|| format!("Player{account_id}"))
    );
    Ok(Some(create_club_sync(
        conn, account_id, &name, "", "", 1, 1, 0,
    )?))
}

fn subscriber_count_sync(conn: &Connection, club_id: i64) -> rusqlite::Result<i64> {
    let creator: Option<i64> = raw_club_sync(conn, club_id)?
        .and_then(|c| c.get("CreatorAccountId").and_then(Value::as_i64));
    conn.query_row(
        "SELECT COUNT(*) FROM club_members WHERE club_id = ?1
         AND account_id != ?2 AND CAST(json_extract(data, '$.MembershipType') AS INTEGER) >= 10",
        params![club_id, creator.unwrap_or(0)],
        |row| row.get(0),
    )
}

fn home_club_sync(conn: &Connection, account_id: i64) -> rusqlite::Result<Option<i64>> {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM kv_store WHERE ns = 'club_home' AND key = ?1",
            params![account_id.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    Ok(value.and_then(|v| v.parse().ok()))
}

fn search_clubs_sync(
    conn: &Connection,
    category: &str,
    query: &str,
    sort: Option<&str>,
    count: i64,
) -> rusqlite::Result<Value> {
    let mut stmt = conn.prepare("SELECT club_id FROM clubs")?;
    let ids: Vec<i64> = stmt
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let mut clubs = Vec::new();
    for id in ids {
        if let Some(club) = club_sync(conn, id)? {
            if club.get("Visibility").and_then(Value::as_i64) != Some(1) {
                continue;
            }
            if club.get("ClubType").and_then(Value::as_i64) == Some(1) {
                continue;
            }
            let cat = club.get("Category").and_then(Value::as_str).unwrap_or("");
            if !category.trim().is_empty() && !cat.eq_ignore_ascii_case(category.trim()) {
                continue;
            }
            let name = club
                .get("Name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_lowercase();
            let desc = club
                .get("Description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_lowercase();
            let term = query.trim().to_lowercase();
            if !term.is_empty() && !name.contains(&term) && !desc.contains(&term) {
                continue;
            }
            clubs.push(club);
        }
    }
    match sort {
        Some("1") => clubs.sort_by(|a, b| {
            b.get("CreatedAt")
                .and_then(Value::as_str)
                .unwrap_or("")
                .cmp(a.get("CreatedAt").and_then(Value::as_str).unwrap_or(""))
        }),
        Some("2") => clubs.sort_by(|a, b| {
            a.get("Name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_lowercase()
                .cmp(
                    &b.get("Name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_lowercase(),
                )
        }),
        _ => clubs.sort_by(|a, b| {
            b.get("MemberCount")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                .cmp(&a.get("MemberCount").and_then(Value::as_i64).unwrap_or(0))
        }),
    }
    let total = clubs.len();
    clubs.truncate(count.max(1) as usize);
    Ok(json!({ "Clubs": clubs, "ContinuationToken": Value::Null, "TotalClubs": total }))
}

fn club_id_from(path: &str) -> Option<i64> {
    path.parse::<i64>().ok().filter(|id| *id > 0)
}

async fn health() -> axum::Json<Value> {
    axum::Json(json!({ "service": "clubs", "status": "ok" }))
}

async fn home_get(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let Some(id) = caller_id(&state, &headers) else {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, ""));
    };
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    let Some(club_id) = home_club_sync(&conn, id)? else {
        return Err(ApiError::not_found("no home club"));
    };
    match club_sync(&conn, club_id)? {
        Some(club)
            if club
                .get("ClubhouseRoomId")
                .map(|v| !v.is_null())
                .unwrap_or(false) =>
        {
            ok(club)
        }
        _ => Err(ApiError::not_found("no home club")),
    }
}

async fn home_put(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> ApiResult {
    let Some(id) = caller_id(&state, &headers) else {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, ""));
    };
    let fields = body_fields(&headers, &body);
    let Some(club_id) = body_field(&fields, "clubId")
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|v| *v > 0)
    else {
        return club_error("Invalid clubId.");
    };
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    let Some(club) = club_sync(&conn, club_id)? else {
        return Err(ApiError::not_found("club not found"));
    };
    if membership_sync(&conn, club_id, id)? < MEMBER {
        return ok_status(
            StatusCode::FORBIDDEN,
            err_envelope("You are not a member of that club."),
        );
    }
    conn.execute(
        "INSERT INTO kv_store (ns, key, value) VALUES ('club_home', ?1, ?2)
         ON CONFLICT(ns, key) DO UPDATE SET value = excluded.value",
        params![id.to_string(), club_id.to_string()],
    )?;
    ok(ok_envelope(club))
}

async fn home_delete(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let Some(id) = caller_id(&state, &headers) else {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, ""));
    };
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    conn.execute(
        "DELETE FROM kv_store WHERE ns = 'club_home' AND key = ?1",
        params![id.to_string()],
    )?;
    ok(ok_envelope(Value::Null))
}

async fn subscription_mine(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let Some(id) = caller_id(&state, &headers) else {
        return ok(Vec::<Value>::new());
    };
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    let mut stmt = conn.prepare("SELECT club_id FROM club_members WHERE account_id = ?1 AND CAST(json_extract(data, '$.MembershipType') AS INTEGER) >= 10")?;
    let ids: Vec<i64> = stmt
        .query_map(params![id], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let mut out = Vec::new();
    for id in ids {
        if let Some(club) = club_sync(&conn, id)? {
            if club.get("ClubType").and_then(Value::as_i64) == Some(1) {
                out.push(club);
            }
        }
    }
    ok(out)
}

async fn subscription_details(State(state): State<AppState>, Path(key): Path<String>) -> ApiResult {
    // `/subscription/details/rrplus` (and other named subscriptions) has nothing stored.
    let Some(account_id) = club_id_from(&key) else {
        return ok(json!({}));
    };
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    let club_id = get_or_create_subscription_club_sync(&conn, account_id)?;
    let count = match club_id {
        Some(id) => subscriber_count_sync(&conn, id)?,
        None => 0,
    };
    ok(json!({ "accountId": account_id, "clubId": club_id.unwrap_or(0), "subscriberCount": count }))
}

async fn subscribe(
    State(state): State<AppState>,
    Path(account_id): Path<String>,
    headers: HeaderMap,
) -> ApiResult {
    let Some(caller) = caller_id(&state, &headers) else {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, ""));
    };
    let Some(account_id) = club_id_from(&account_id) else {
        return Err(ApiError::not_found("account not found"));
    };
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    let Some(club_id) = get_or_create_subscription_club_sync(&conn, account_id)? else {
        return Err(ApiError::not_found("account not found"));
    };
    let Some(club) = club_sync(&conn, club_id)? else {
        return Err(ApiError::not_found("club not found"));
    };
    if club.get("CreatorAccountId").and_then(Value::as_i64) == Some(caller) {
        return ok_status(
            StatusCode::BAD_REQUEST,
            json!({ "value": null, "success": false, "errorId": null, "error": "You cannot subscribe to yourself." }),
        );
    }
    let current = membership_sync(&conn, club_id, caller)?;
    if current == BANNED {
        return ok_status(
            StatusCode::BAD_REQUEST,
            json!({ "value": null, "success": false, "errorId": null, "error": "You cannot subscribe to this creator." }),
        );
    }
    if current < MEMBER {
        set_membership_sync(&conn, club_id, caller, MEMBER)?;
    }
    let membership_id = stable_id(&format!("club-member:{club_id}:{caller}"));
    ok(
        json!({ "value": membership_id, "success": true, "errorId": Value::Null, "error": Value::Null }),
    )
}

async fn subscriber_count(
    State(state): State<AppState>,
    Path(account_id): Path<String>,
) -> ApiResult {
    let Some(account_id) = club_id_from(&account_id) else {
        return ok(0);
    };
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    let count = match get_or_create_subscription_club_sync(&conn, account_id)? {
        Some(id) => subscriber_count_sync(&conn, id)?,
        None => 0,
    };
    ok(count)
}

async fn announcement_list(
    State(state): State<AppState>,
    Path(club_id): Path<String>,
) -> ApiResult {
    let Some(club_id) = club_id_from(&club_id) else {
        return ok(ok_envelope(
            json!({ "Announcements": [], "ClubId": 0, "LastAnnouncementId": null, "LastReadAnnouncementId": 0 }),
        ));
    };
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    let mut stmt = conn.prepare("SELECT announcement_id, account_id, data, created_at FROM club_announcements WHERE club_id = ?1 ORDER BY announcement_id DESC")?;
    let rows = stmt.query_map(params![club_id], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
        ))
    })?;
    let mut list = Vec::new();
    for row in rows {
        let (id, account_id, raw, created_at) = row?;
        let data: Value = serde_json::from_str(&raw).unwrap_or_else(|_| json!({}));
        list.push(json!({
            "AnnouncementId": id,
            "ClubId": club_id,
            "AccountId": account_id,
            "Title": data.get("title").and_then(Value::as_str).unwrap_or(""),
            "Body": data.get("body").and_then(Value::as_str).unwrap_or(""),
            "ImageName": data.get("imageName").and_then(Value::as_str).unwrap_or(""),
            "Meta": data.get("meta").and_then(Value::as_str).unwrap_or(""),
            "CreatedAt": created_at,
        }));
    }
    let last = list
        .first()
        .and_then(|v| v.get("AnnouncementId"))
        .cloned()
        .unwrap_or(Value::Null);
    ok(ok_envelope(json!({
        "Announcements": list,
        "ClubId": club_id,
        "LastAnnouncementId": last,
        "LastReadAnnouncementId": 0,
    })))
}

async fn announcement_create(
    State(state): State<AppState>,
    Path(club_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let Some(caller) = caller_id(&state, &headers) else {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, ""));
    };
    let Some(club_id) = club_id_from(&club_id) else {
        return Err(ApiError::not_found("club not found"));
    };
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    if club_sync(&conn, club_id)?.is_none() {
        return Err(ApiError::not_found("club not found"));
    }
    if membership_sync(&conn, club_id, caller)? < COOWNER {
        return ok_status(
            StatusCode::FORBIDDEN,
            err_envelope("Insufficient permissions."),
        );
    }
    let fields = body_fields(&headers, &body);
    let data = json!({
        "title": body_field(&fields, "title").unwrap_or_default(),
        "body": body_field(&fields, "body").unwrap_or_default(),
        "imageName": body_field(&fields, "imageName").unwrap_or_default(),
        "meta": body_field(&fields, "meta").unwrap_or_default(),
    });
    conn.execute(
        "INSERT INTO club_announcements (club_id, account_id, data, created_at) VALUES (?1, ?2, ?3, ?4)",
        params![club_id, caller, data.to_string(), now_iso()],
    )?;
    let id = conn.last_insert_rowid();
    ok(ok_envelope(json!(id)))
}

async fn announcement_delete(
    State(state): State<AppState>,
    Path((club_id, announcement_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult {
    let Some(caller) = caller_id(&state, &headers) else {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, ""));
    };
    let (Some(club_id), Some(announcement_id)) =
        (club_id_from(&club_id), club_id_from(&announcement_id))
    else {
        return Err(ApiError::not_found("not found"));
    };
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    if club_sync(&conn, club_id)?.is_none() {
        return ok_status(
            StatusCode::NOT_FOUND,
            json!({ "Success": false, "Error": "Club not found.", "error_id": null }),
        );
    }
    if membership_sync(&conn, club_id, caller)? < COOWNER {
        return ok_status(
            StatusCode::FORBIDDEN,
            json!({ "Success": false, "Error": "Insufficient permissions.", "error_id": null }),
        );
    }
    let changes = conn.execute(
        "DELETE FROM club_announcements WHERE announcement_id = ?1 AND club_id = ?2",
        params![announcement_id, club_id],
    )?;
    if changes == 0 {
        return ok_status(
            StatusCode::NOT_FOUND,
            json!({ "Success": false, "Error": "Announcement not found.", "error_id": null }),
        );
    }
    ok(json!({ "Success": true, "Error": Value::Null, "error_id": Value::Null }))
}

async fn unread_announcements() -> ApiResult {
    ok(json!([]))
}

async fn clubs_by_member(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let Some(caller) = caller_id(&state, &headers) else {
        return ok(json!([]));
    };
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    let mut stmt = conn.prepare("SELECT club_id FROM club_members WHERE account_id = ?1 AND CAST(json_extract(data, '$.MembershipType') AS INTEGER) >= 10 ORDER BY club_id ASC")?;
    let ids: Vec<i64> = stmt
        .query_map(params![caller], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let mut out = Vec::new();
    for id in ids {
        if let Some(club) = club_sync(&conn, id)? {
            out.push(club);
        }
    }
    ok(out)
}

async fn clubs_by_creator(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let Some(caller) = caller_id(&state, &headers) else {
        return ok(json!([]));
    };
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    let mut stmt = conn.prepare("SELECT club_id FROM clubs WHERE json_extract(data, '$.CreatorAccountId') = ?1 ORDER BY club_id ASC")?;
    let ids: Vec<i64> = stmt
        .query_map(params![caller], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let mut out = Vec::new();
    for id in ids {
        if let Some(club) = club_sync(&conn, id)? {
            out.push(club);
        }
    }
    ok(out)
}

async fn account_clubs(State(state): State<AppState>, Path(account_id): Path<String>) -> ApiResult {
    let Some(account_id) = club_id_from(&account_id) else {
        return ok(json!([]));
    };
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    let mut stmt = conn.prepare("SELECT club_id FROM club_members WHERE account_id = ?1 AND CAST(json_extract(data, '$.MembershipType') AS INTEGER) >= 10 ORDER BY club_id ASC")?;
    let ids: Vec<i64> = stmt
        .query_map(params![account_id], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let mut out = Vec::new();
    for id in ids {
        if let Some(club) = club_sync(&conn, id)? {
            if club.get("Visibility").and_then(Value::as_i64) == Some(1)
                && club.get("ClubType").and_then(Value::as_i64) != Some(1)
            {
                out.push(club);
            }
        }
    }
    ok(out)
}

async fn account_created_clubs(
    State(state): State<AppState>,
    Path(account_id): Path<String>,
) -> ApiResult {
    let Some(account_id) = club_id_from(&account_id) else {
        return ok(json!([]));
    };
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    let mut stmt = conn.prepare("SELECT club_id FROM clubs WHERE json_extract(data, '$.CreatorAccountId') = ?1 ORDER BY club_id ASC")?;
    let ids: Vec<i64> = stmt
        .query_map(params![account_id], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let mut out = Vec::new();
    for id in ids {
        if let Some(mut club) = club_sync(&conn, id)? {
            if let Some(obj) = club.as_object_mut() {
                obj.insert("ClubChatEnabled".into(), json!(true));
            }
            out.push(club);
        }
    }
    ok(out)
}

async fn search(State(state): State<AppState>, uri: Uri) -> ApiResult {
    let category = query_get(uri.query(), "category").unwrap_or_default();
    let query = query_get(uri.query(), "query").unwrap_or_default();
    let sort = query_get(uri.query(), "sort");
    let count = query_get(uri.query(), "count")
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|v| *v > 0 && *v <= 100)
        .unwrap_or(30);
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    ok(search_clubs_sync(
        &conn,
        &category,
        &query,
        sort.as_deref(),
        count,
    )?)
}

async fn category_tags() -> axum::Json<Value> {
    axum::Json(json!([
        "Social",
        "Creative",
        "Competitive",
        "Casual",
        "Entertainment"
    ]))
}

async fn create(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> ApiResult {
    let Some(caller) = caller_id(&state, &headers) else {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, ""));
    };
    let fields = body_fields(&headers, &body);
    let name = body_field(&fields, "name")
        .unwrap_or_default()
        .trim()
        .to_string();
    let description = body_field(&fields, "description").unwrap_or_default();
    if name.is_empty() {
        return club_error("You must enter a name for your club.");
    }
    if !valid_club_name(&name) {
        return club_error("Club names can only use letters, numbers, and basic punctuation.");
    }
    if description.chars().count() > MAX_CLUB_DESCRIPTION {
        return club_error("Club description is too long.");
    }
    let category = body_field(&fields, "category")
        .filter(|c| !c.is_empty())
        .unwrap_or_else(|| "Social".into());
    let int = |key: &str, default: i64| {
        body_field(&fields, key)
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(default)
    };
    let visibility = int("visibility", 1);
    let joinability = int("joinability", 0);
    let allow_juniors = body_field(&fields, "allowJuniors")
        .map(|v| !matches!(v.to_ascii_lowercase().as_str(), "false" | "0"))
        .unwrap_or(true);
    let main_image =
        body_field(&fields, "mainImageName").unwrap_or_else(|| "DefaultImgPurple".into());
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    let created_by_caller: i64 = conn.query_row(
        "SELECT COUNT(*) FROM clubs WHERE json_extract(data, '$.CreatorAccountId') = ?1",
        params![caller],
        |row| row.get(0),
    )?;
    if created_by_caller >= 100 {
        return club_error("You have reached the club limit.");
    }
    let club_id = create_club_sync(
        &conn,
        caller,
        &name,
        &description,
        &category,
        0,
        visibility,
        joinability,
    )?;
    if let Some(mut club) = raw_club_sync(&conn, club_id)? {
        if let Some(obj) = club.as_object_mut() {
            obj.insert("AllowJuniors".into(), json!(allow_juniors));
            obj.insert("MainImageName".into(), json!(main_image));
        }
        save_club_sync(&conn, club_id, &club)?;
    }
    let details = details_sync(&conn, club_id, Some(caller))?.unwrap_or(Value::Null);
    ok(ok_envelope(details))
}

async fn club_get(State(state): State<AppState>, Path(club_id): Path<String>) -> ApiResult {
    let Some(club_id) = club_id_from(&club_id) else {
        return Err(ApiError::not_found("club not found"));
    };
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    match club_sync(&conn, club_id)? {
        Some(club) => ok(club),
        None => Err(ApiError::not_found("club not found")),
    }
}

async fn club_delete(
    State(state): State<AppState>,
    Path(club_id): Path<String>,
    headers: HeaderMap,
) -> ApiResult {
    let Some(caller) = caller_id(&state, &headers) else {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, ""));
    };
    let Some(club_id) = club_id_from(&club_id) else {
        return Err(ApiError::not_found("club not found"));
    };
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    if club_sync(&conn, club_id)?.is_none() {
        return Err(ApiError::not_found("club not found"));
    }
    if membership_sync(&conn, club_id, caller)? < CREATOR {
        return ok_status(
            StatusCode::FORBIDDEN,
            err_envelope("Insufficient permissions."),
        );
    }
    conn.execute(
        "DELETE FROM club_announcements WHERE club_id = ?1",
        params![club_id],
    )?;
    conn.execute(
        "DELETE FROM club_gallery WHERE club_id = ?1",
        params![club_id],
    )?;
    conn.execute(
        "DELETE FROM club_members WHERE club_id = ?1",
        params![club_id],
    )?;
    conn.execute("DELETE FROM clubs WHERE club_id = ?1", params![club_id])?;
    conn.execute(
        "DELETE FROM kv_store WHERE ns = 'club_home' AND value = ?1",
        params![club_id.to_string()],
    )?;
    ok(ok_envelope(Value::Null))
}

async fn club_details(
    State(state): State<AppState>,
    Path(club_id): Path<String>,
    headers: HeaderMap,
) -> ApiResult {
    let Some(club_id) = club_id_from(&club_id) else {
        return Err(ApiError::not_found("club not found"));
    };
    let viewer = caller_id(&state, &headers);
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    match details_sync(&conn, club_id, viewer)? {
        Some(details) => ok(details),
        None => Err(ApiError::not_found("club not found")),
    }
}

async fn disabled_chat() -> axum::Json<Value> {
    axum::Json(json!(false))
}

async fn join(
    State(state): State<AppState>,
    Path(club_id): Path<String>,
    headers: HeaderMap,
) -> ApiResult {
    let Some(caller) = caller_id(&state, &headers) else {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, ""));
    };
    let Some(club_id) = club_id_from(&club_id) else {
        return Err(ApiError::not_found("club not found"));
    };
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    let Some(club) = club_sync(&conn, club_id)? else {
        return Err(ApiError::not_found("club not found"));
    };
    let current = membership_sync(&conn, club_id, caller)?;
    if current != BANNED && current < MEMBER {
        let joinability = club.get("Joinability").and_then(Value::as_i64).unwrap_or(0);
        let next = if joinability == 0 {
            MEMBER
        } else {
            PENDING_REQUESTED
        };
        set_membership_sync(&conn, club_id, caller, next)?;
    }
    ok(club_sync(&conn, club_id)?.unwrap_or(Value::Null))
}

async fn leave(
    State(state): State<AppState>,
    Path(club_id): Path<String>,
    headers: HeaderMap,
) -> ApiResult {
    let Some(caller) = caller_id(&state, &headers) else {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, ""));
    };
    let Some(club_id) = club_id_from(&club_id) else {
        return Err(ApiError::not_found("club not found"));
    };
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    if club_sync(&conn, club_id)?.is_none() {
        return Err(ApiError::not_found("club not found"));
    }
    let current = membership_sync(&conn, club_id, caller)?;
    if current == CREATOR {
        return ok_status(
            StatusCode::FORBIDDEN,
            err_envelope("The creator cannot leave the club. Delete it instead."),
        );
    }
    if current != BANNED {
        conn.execute(
            "DELETE FROM club_members WHERE club_id = ?1 AND account_id = ?2",
            params![club_id, caller],
        )?;
    }
    ok(club_sync(&conn, club_id)?.unwrap_or(Value::Null))
}

async fn members_leave(
    State(state): State<AppState>,
    Path(club_id): Path<String>,
    headers: HeaderMap,
) -> ApiResult {
    let Some(caller) = caller_id(&state, &headers) else {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, ""));
    };
    let Some(club_id) = club_id_from(&club_id) else {
        return Err(ApiError::not_found("club not found"));
    };
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    if club_sync(&conn, club_id)?.is_none() {
        return Err(ApiError::not_found("club not found"));
    }
    let current = membership_sync(&conn, club_id, caller)?;
    if current == CREATOR {
        return ok_status(
            StatusCode::FORBIDDEN,
            err_envelope("The creator cannot leave the club. Delete it instead."),
        );
    }
    if current != BANNED {
        conn.execute(
            "DELETE FROM club_members WHERE club_id = ?1 AND account_id = ?2",
            params![club_id, caller],
        )?;
    }
    ok(ok_envelope(
        details_sync(&conn, club_id, Some(caller))?.unwrap_or(Value::Null),
    ))
}

async fn members_list(
    State(state): State<AppState>,
    Path(club_id): Path<String>,
    uri: Uri,
) -> ApiResult {
    let Some(club_id) = club_id_from(&club_id) else {
        return Err(ApiError::not_found("club not found"));
    };
    let filter = query_get(uri.query(), "membershipType").and_then(|v| v.parse::<i64>().ok());
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    if club_sync(&conn, club_id)?.is_none() {
        return Err(ApiError::not_found("club not found"));
    }
    let mut stmt = conn.prepare(
        "SELECT account_id, data FROM club_members WHERE club_id = ?1
         ORDER BY CAST(json_extract(data, '$.MembershipType') AS INTEGER) DESC, json_extract(data, '$.CreatedAt') ASC",
    )?;
    let rows = stmt.query_map(params![club_id], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut members = Vec::new();
    for row in rows {
        let (account_id, raw) = row?;
        let data: Value = serde_json::from_str(&raw).unwrap_or_else(|_| json!({}));
        let mt = data
            .get("MembershipType")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if filter.is_some() && filter != Some(mt) {
            continue;
        }
        members.push(json!({
            "ClubMemberId": data.get("ClubMemberId").and_then(Value::as_i64).unwrap_or_else(|| stable_id(&format!("club-member:{club_id}:{account_id}"))),
            "ClubId": club_id,
            "AccountId": account_id,
            "MembershipType": mt,
            "CreatedAt": data.get("CreatedAt").and_then(Value::as_str).unwrap_or(""),
        }));
    }
    ok(ok_envelope(json!(members)))
}

async fn members_invite(
    State(state): State<AppState>,
    Path(club_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let Some(caller) = caller_id(&state, &headers) else {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, ""));
    };
    let Some(club_id) = club_id_from(&club_id) else {
        return Err(ApiError::not_found("club not found"));
    };
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    let Some(club) = club_sync(&conn, club_id)? else {
        return Err(ApiError::not_found("club not found"));
    };
    if membership_sync(&conn, club_id, caller)? < COOWNER {
        return ok_status(
            StatusCode::FORBIDDEN,
            err_envelope("Insufficient permissions."),
        );
    }
    let fields = body_fields(&headers, &body);
    let Some(account_id) = body_field(&fields, "accountId")
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|v| *v > 0)
    else {
        return club_error("Invalid accountId.");
    };
    let mt = body_field(&fields, "membershipType")
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(MEMBER);
    if ![-1, 1, 2, 3, 10, 20, 30].contains(&mt) {
        return club_error("Invalid membershipType.");
    }
    if club.get("CreatorAccountId").and_then(Value::as_i64) == Some(account_id) {
        return club_error("The club creator's membership cannot be changed.");
    }
    set_membership_sync(&conn, club_id, account_id, mt)?;
    ok(ok_envelope(
        details_sync(&conn, club_id, Some(caller))?.unwrap_or(Value::Null),
    ))
}

async fn members_request_to_join(
    State(state): State<AppState>,
    Path(club_id): Path<String>,
    headers: HeaderMap,
) -> ApiResult {
    let Some(caller) = caller_id(&state, &headers) else {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, ""));
    };
    let Some(club_id) = club_id_from(&club_id) else {
        return Err(ApiError::not_found("club not found"));
    };
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    let Some(club) = club_sync(&conn, club_id)? else {
        return Err(ApiError::not_found("club not found"));
    };
    let current = membership_sync(&conn, club_id, caller)?;
    if current == BANNED {
        return ok_status(
            StatusCode::FORBIDDEN,
            err_envelope("You are banned from this club."),
        );
    }
    match current {
        CREATOR | MODERATOR | COOWNER | MEMBER => {}
        // PendingInvited, PendingRequested, Denied, None
        _ => {
            let joinability = club.get("Joinability").and_then(Value::as_i64).unwrap_or(0);
            if joinability == 1 {
                return ok_status(
                    StatusCode::FORBIDDEN,
                    err_envelope("This club is invite only."),
                );
            }
            let next = if joinability == 0 {
                MEMBER
            } else {
                PENDING_REQUESTED
            };
            set_membership_sync(&conn, club_id, caller, next)?;
        }
    }
    ok(ok_envelope(
        details_sync(&conn, club_id, Some(caller))?.unwrap_or(Value::Null),
    ))
}

async fn set_min_level(
    State(state): State<AppState>,
    Path(club_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let Some(caller) = caller_id(&state, &headers) else {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, ""));
    };
    let Some(club_id) = club_id_from(&club_id) else {
        return Err(ApiError::not_found("club not found"));
    };
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    let Some(mut club) = raw_club_sync(&conn, club_id)? else {
        return Err(ApiError::not_found("club not found"));
    };
    if membership_sync(&conn, club_id, caller)? < COOWNER {
        return ok_status(
            StatusCode::FORBIDDEN,
            err_envelope("Insufficient permissions."),
        );
    }
    let fields = body_fields(&headers, &body);
    let Some(level) = body_field(&fields, "minLevel")
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|v| *v >= 0)
    else {
        return club_error("Invalid minLevel.");
    };
    if let Some(obj) = club.as_object_mut() {
        obj.insert("MinLevel".into(), json!(level));
    }
    save_club_sync(&conn, club_id, &club)?;
    ok(ok_envelope(
        details_sync(&conn, club_id, Some(caller))?.unwrap_or(Value::Null),
    ))
}

async fn clubhouse_put(
    State(state): State<AppState>,
    Path(club_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let Some(caller) = caller_id(&state, &headers) else {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, ""));
    };
    let Some(club_id) = club_id_from(&club_id) else {
        return Err(ApiError::not_found("club not found"));
    };
    let fields = body_fields(&headers, &body);
    let room = body_field(&fields, "roomId").and_then(|v| v.parse::<i64>().ok());
    update_clubhouse(&state, club_id, caller, room).await
}

async fn clubhouse_delete(
    State(state): State<AppState>,
    Path(club_id): Path<String>,
    headers: HeaderMap,
) -> ApiResult {
    let Some(caller) = caller_id(&state, &headers) else {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, ""));
    };
    let Some(club_id) = club_id_from(&club_id) else {
        return Err(ApiError::not_found("club not found"));
    };
    update_clubhouse(&state, club_id, caller, None).await
}

async fn update_clubhouse(
    state: &AppState,
    club_id: i64,
    caller: i64,
    room: Option<i64>,
) -> ApiResult {
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    let Some(mut club) = raw_club_sync(&conn, club_id)? else {
        return Err(ApiError::not_found("club not found"));
    };
    if membership_sync(&conn, club_id, caller)? < COOWNER {
        return ok_status(
            StatusCode::FORBIDDEN,
            err_envelope("Insufficient permissions."),
        );
    }
    if let Some(obj) = club.as_object_mut() {
        obj.insert(
            "ClubhouseRoomId".into(),
            match room {
                Some(id) => json!(id),
                None => Value::Null,
            },
        );
    }
    save_club_sync(&conn, club_id, &club)?;
    ok(ok_envelope(
        details_sync(&conn, club_id, Some(caller))?.unwrap_or(Value::Null),
    ))
}

async fn main_image_get(
    State(state): State<AppState>,
    Path(club_id): Path<String>,
    headers: HeaderMap,
) -> ApiResult {
    let Some(club_id) = club_id_from(&club_id) else {
        return Err(ApiError::not_found("club not found"));
    };
    let viewer = caller_id(&state, &headers);
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    match details_sync(&conn, club_id, viewer)? {
        Some(details) => ok(ok_envelope(details)),
        None => Err(ApiError::not_found("club not found")),
    }
}

async fn main_image_put(
    State(state): State<AppState>,
    Path(club_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let Some(caller) = caller_id(&state, &headers) else {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, ""));
    };
    let Some(club_id) = club_id_from(&club_id) else {
        return Err(ApiError::not_found("club not found"));
    };
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    let Some(mut club) = raw_club_sync(&conn, club_id)? else {
        return Err(ApiError::not_found("club not found"));
    };
    if membership_sync(&conn, club_id, caller)? < COOWNER {
        return ok_status(
            StatusCode::FORBIDDEN,
            err_envelope("Insufficient permissions."),
        );
    }
    let fields = body_fields(&headers, &body);
    let image_name = body_field(&fields, "imageName")
        .unwrap_or_default()
        .trim()
        .to_string();
    if image_name.is_empty() {
        return club_error("imageName is required.");
    }
    if let Some(obj) = club.as_object_mut() {
        obj.insert("MainImageName".into(), json!(image_name));
    }
    save_club_sync(&conn, club_id, &club)?;
    ok(ok_envelope(
        details_sync(&conn, club_id, Some(caller))?.unwrap_or(Value::Null),
    ))
}

async fn gallery_put(
    State(state): State<AppState>,
    Path((club_id, index)): Path<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let Some(caller) = caller_id(&state, &headers) else {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, ""));
    };
    let (Some(club_id), Some(index)) = (club_id_from(&club_id), index.parse::<i64>().ok()) else {
        return Err(ApiError::not_found("club not found"));
    };
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    if club_sync(&conn, club_id)?.is_none() {
        return Err(ApiError::not_found("club not found"));
    }
    if membership_sync(&conn, club_id, caller)? < COOWNER {
        return ok_status(
            StatusCode::FORBIDDEN,
            err_envelope("Insufficient permissions."),
        );
    }
    if !(0..3).contains(&index) {
        return club_error("Gallery index must be 0, 1, or 2.");
    }
    let fields = body_fields(&headers, &body);
    let image_name = body_field(&fields, "imageName")
        .unwrap_or_default()
        .trim()
        .to_string();
    if image_name.is_empty() {
        return club_error("imageName is required.");
    }
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM club_gallery WHERE club_id = ?1",
        params![club_id],
        |row| row.get(0),
    )?;
    let slot = index.min(count);
    conn.execute(
        "UPDATE club_gallery SET idx = idx + 1 WHERE club_id = ?1 AND idx >= ?2",
        params![club_id, slot],
    )?;
    conn.execute(
        "INSERT INTO club_gallery (club_id, idx, image_name) VALUES (?1, ?2, ?3)",
        params![club_id, slot, image_name],
    )?;
    ok(ok_envelope(
        details_sync(&conn, club_id, Some(caller))?.unwrap_or(Value::Null),
    ))
}

async fn gallery_delete(
    State(state): State<AppState>,
    Path((club_id, index)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult {
    let Some(caller) = caller_id(&state, &headers) else {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, ""));
    };
    let (Some(club_id), Some(index)) = (club_id_from(&club_id), index.parse::<i64>().ok()) else {
        return Err(ApiError::not_found("club not found"));
    };
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    if club_sync(&conn, club_id)?.is_none() {
        return Err(ApiError::not_found("club not found"));
    }
    if membership_sync(&conn, club_id, caller)? < COOWNER {
        return ok_status(
            StatusCode::FORBIDDEN,
            err_envelope("Insufficient permissions."),
        );
    }
    conn.execute(
        "DELETE FROM club_gallery WHERE club_id = ?1 AND idx = ?2",
        params![club_id, index],
    )?;
    conn.execute(
        "UPDATE club_gallery SET idx = idx - 1 WHERE club_id = ?1 AND idx > ?2",
        params![club_id, index],
    )?;
    ok(ok_envelope(
        details_sync(&conn, club_id, Some(caller))?.unwrap_or(Value::Null),
    ))
}

async fn openapi() -> ApiResult {
    ok(json!({
        "openapi": "3.1.0",
        "info": { "title": "recflare clubs (Rust)", "version": env!("CARGO_PKG_VERSION") },
        "paths": {}
    }))
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(health))
        .route(
            "/club/home/me",
            get(home_get).put(home_put).delete(home_delete),
        )
        .route("/subscription/mine/member", get(subscription_mine))
        .route("/subscription/details/{key}", get(subscription_details))
        .route(
            "/subscription/subscriberCount/{account_id}",
            get(subscriber_count),
        )
        .route("/subscription/{account_id}", post(subscribe))
        .route("/announcements/v2/mine/unread", get(unread_announcements))
        .route(
            "/announcements/v2/subscription/mine/unread",
            get(unread_announcements),
        )
        .route(
            "/announcements/club/{club_id}",
            get(announcement_list).post(announcement_create),
        )
        .route(
            "/announcements/club/{club_id}/{announcement_id}",
            delete(announcement_delete),
        )
        .route("/club/mine/member", get(clubs_by_member))
        .route("/club/mine/created", get(clubs_by_creator))
        .route(
            "/club/account/{account_id}/created",
            get(account_created_clubs),
        )
        .route("/account/{account_id}/clubs", get(account_clubs))
        .route("/club/search", get(search))
        .route("/club/categoryTags", get(category_tags))
        .route("/club/create", post(create))
        .route("/club/{club_id}", get(club_get).delete(club_delete))
        .route("/club/{club_id}/details", get(club_details))
        .route("/club/{club_id}/hasDisabledClubChat", get(disabled_chat))
        .route("/club/{club_id}/join", post(join))
        .route("/club/{club_id}/leave", post(leave))
        .route("/club/{club_id}/members", get(members_list))
        .route("/club/{club_id}/members/invite", put(members_invite))
        .route("/club/{club_id}/members/leave", post(members_leave))
        .route(
            "/club/{club_id}/members/requesttojoin",
            put(members_request_to_join),
        )
        .route("/club/{club_id}/minlevel", put(set_min_level))
        .route(
            "/club/{club_id}/clubhouse",
            put(clubhouse_put).delete(clubhouse_delete),
        )
        .route(
            "/club/{club_id}/mainimage",
            get(main_image_get).put(main_image_put),
        )
        .route(
            "/club/{club_id}/additionalimage/{index}",
            put(gallery_put).delete(gallery_delete),
        )
        .route("/openapi.json", get(openapi))
}
