use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, Uri, header},
    routing::{get, post, put},
};
use serde_json::{Value, json};

use crate::{
    auth::{
        Account, account_by_email, account_by_username, hash_password, load_account,
        next_account_id, optional_claims, random_username, require_account, require_claims,
        save_account,
    },
    error::{ApiError, ApiResult},
    state::AppState,
    util::{form_all, form_first, now_iso, ok, parse_form_like, query_get, query_pairs},
};

const SEARCH_LIMIT: usize = 20;

fn default_account(id: i64) -> Account {
    let mut account = Account::new(id, &format!("RecRoomUser{id}"), None);
    account.display_name = "Rec Room User".into();
    account.available_username_changes = 3;
    account
}

fn parse_body(headers: &HeaderMap, body: &Bytes) -> Result<Vec<(String, String)>, ApiError> {
    parse_form_like(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        body,
    )
}

fn field(fields: &[(String, String)], names: &[&str]) -> String {
    for name in names {
        if let Some(v) = form_first(fields, name) {
            return v;
        }
    }
    String::new()
}

async fn health() -> Json<Value> {
    Json(json!({ "service": "accounts", "status": "ok" }))
}

async fn whitelisted_emojis() -> Json<Value> {
    Json(json!([
        "😀", "😃", "😄", "😁", "😆", "😅", "😂", "🤣", "😊", "😇", "🙂", "🙃", "😉", "😍", "🥰",
        "😘", "😋", "😛", "😜", "🤪", "😝", "🤑", "🤗", "🤭", "🤫", "🤔", "😐", "😑", "😶", "😏",
        "😒", "🙄", "😬", "😌", "😔", "😪", "🤤", "😴", "😷", "🤒", "🤕", "🥳", "😎", "🤓", "🧐",
        "🥺", "😢", "😭", "😤", "😡", "🤬", "😈", "👻", "💀", "👽", "🤖", "❤️", "🧡", "💛", "💚",
        "💙", "💜", "🖤", "🤍", "💯", "🔥", "✨", "⭐", "🎉", "🎈", "👍", "👎", "👏", "🙌", "🤝",
        "🙏", "💪", "✌️", "🤞", "👋", "🐶", "🐱", "🦊", "🐼", "🐨", "🐯", "🦁", "🐸", "🐵", "🐧",
        "🦄", "🍕", "🍔", "🍟", "🌮", "🍩", "🍪", "🎂", "☕", "🎮", "🎧", "🎵", "⚽", "🏀", "🎯",
        "🚀", "🌈", "☀️", "🌙", "⚡"
    ]))
}

async fn account_me(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let account = require_account(&state, &headers).await?;
    ok(account.self_dto())
}

async fn account_search(State(state): State<AppState>, uri: Uri) -> ApiResult {
    let name = query_get(uri.query(), "name").unwrap_or_default();
    let take = query_get(uri.query(), "take")
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(SEARCH_LIMIT as i64)
        .clamp(1, SEARCH_LIMIT as i64) as usize;
    let prefix = format!(
        "{}%",
        name.trim()
            .trim_start_matches('@')
            .replace('%', "\\%")
            .replace('_', "\\_")
    );
    let conn = state.db.lock().await;
    let mut stmt = conn.prepare(
        "SELECT data FROM accounts WHERE lower(json_extract(data, '$.username')) LIKE lower(?1) ESCAPE '\\'
         ORDER BY lower(json_extract(data, '$.username')) ASC LIMIT ?2",
    )?;
    let rows = stmt.query_map(rusqlite::params![prefix, take as i64], |row| {
        row.get::<_, String>(0)
    })?;
    let mut out = Vec::new();
    for row in rows {
        if let Ok(account) = serde_json::from_str::<Account>(&row?) {
            out.push(account.public_dto());
        }
    }
    ok(out)
}

async fn account_username(State(state): State<AppState>, Path(name): Path<String>) -> ApiResult {
    let clean = name.trim().trim_start_matches('@');
    match account_by_username(&state, clean).await? {
        Some(account) => ok(account.public_dto()),
        None => Err(ApiError::not_found(format!(
            "There's no player called @{clean}."
        ))),
    }
}

async fn account_query(State(state): State<AppState>, uri: Uri) -> ApiResult {
    let name = query_get(uri.query(), "username").unwrap_or_default();
    let clean = name.trim().trim_start_matches('@');
    match account_by_username(&state, clean).await? {
        Some(account) => ok(account.public_dto()),
        None => Err(ApiError::not_found(format!(
            "There's no player called @{clean}."
        ))),
    }
}

async fn bulk_accounts(
    State(state): State<AppState>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let mut raw: Vec<String> = query_pairs(uri.query())
        .into_iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("id"))
        .map(|(_, v)| v)
        .collect();
    let fields = parse_body(&headers, &body)?;
    raw.extend(form_all(&fields, "id"));
    let mut ids = Vec::new();
    for value in raw {
        for part in value.split(',') {
            if let Ok(id) = part.trim().parse::<i64>() {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
    }
    let mut out = Vec::new();
    for id in ids {
        let account = load_account(&state, id)
            .await?
            .unwrap_or_else(|| default_account(id));
        out.push(account.public_dto());
    }
    ok(out)
}

async fn account_bio(State(state): State<AppState>, Path(id): Path<String>) -> ApiResult {
    let id: i64 = id
        .parse()
        .map_err(|_| ApiError::bad_request("invalid account id"))?;
    let bio = load_account(&state, id)
        .await?
        .map(|a| a.bio)
        .unwrap_or_default();
    ok(json!({ "accountId": id, "bio": bio }))
}

async fn account_by_id(State(state): State<AppState>, Path(id): Path<String>) -> ApiResult {
    let id: i64 = id
        .parse()
        .map_err(|_| ApiError::bad_request("invalid account id"))?;
    let account = load_account(&state, id)
        .await?
        .unwrap_or_else(|| default_account(id));
    ok(account.public_dto())
}

async fn account_create(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let fields = parse_body(&headers, &body)?;
    let platform: i64 = field(&fields, &["platform"]).parse().unwrap_or(0);
    let id = next_account_id(&state).await?;
    let mut username = random_username();
    for _ in 0..10 {
        if account_by_username(&state, &username).await?.is_none() {
            break;
        }
        username = random_username();
    }
    let mut account = Account::new(id, &username, None);
    account.platforms = platform;
    save_account(&state, &account).await?;
    ok(json!({ "success": true, "value": account.public_dto() }))
}

async fn parental_control(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let account = require_account(&state, &headers).await?;
    ok(json!({ "accountId": account.account_id, "disallowInAppPurchases": true }))
}

async fn privacy_settings(Path(id): Path<String>) -> ApiResult {
    let id: i64 = id
        .parse()
        .map_err(|_| ApiError::bad_request("invalid account id"))?;
    ok(json!({ "accountId": id, "isRecentHistoryVisible": true }))
}

async fn update_self(
    state: &AppState,
    headers: &HeaderMap,
    body: &Bytes,
    apply: impl FnOnce(&mut Account, &[(String, String)]) -> Result<Value, ApiError>,
) -> ApiResult {
    let mut account = require_account(state, headers).await?;
    let fields = parse_body(headers, body)?;
    let result = apply(&mut account, &fields)?;
    save_account(state, &account).await?;
    ok(result)
}

fn success() -> Value {
    json!({ "success": true })
}

async fn set_display_name_me(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    update_self(&state, &headers, &body, |account, fields| {
        let name = field(fields, &["displayName", "display_name"]);
        if name.trim().is_empty() {
            return Err(ApiError::bad_request("Display name is required."));
        }
        account.display_name = name.trim().chars().take(32).collect();
        Ok(success())
    })
    .await
}

async fn set_username_me(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let mut account = require_account(&state, &headers).await?;
    let fields = parse_body(&headers, &body)?;
    let username = field(&fields, &["username"])
        .trim()
        .trim_start_matches('@')
        .to_string();
    if username.is_empty() {
        return ok(json!({ "success": false, "error": "Username is required.", "value": "" }));
    }
    if let Some(existing) = account_by_username(&state, &username).await? {
        if existing.account_id != account.account_id {
            return ok(
                json!({ "success": false, "error": "That username is already taken.", "value": "" }),
            );
        }
    }
    if account.available_username_changes <= 0 {
        return ok(
            json!({ "success": false, "error": "You have no username changes remaining.", "value": "" }),
        );
    }
    account.username = username;
    account.available_username_changes -= 1;
    save_account(&state, &account).await?;
    ok(json!({ "success": true, "error": "", "value": account.public_dto() }))
}

async fn set_bio(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> ApiResult {
    update_self(&state, &headers, &body, |account, fields| {
        account.bio = field(fields, &["bio"]).chars().take(2000).collect();
        Ok(success())
    })
    .await
}

async fn set_emoji(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> ApiResult {
    update_self(&state, &headers, &body, |account, fields| {
        account.display_emoji = field(fields, &["displayEmoji", "emoji", "display_emoji"]);
        Ok(success())
    })
    .await
}

async fn set_banner(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> ApiResult {
    update_self(&state, &headers, &body, |account, fields| {
        account.banner_image = field(fields, &["bannerImage", "banner_image"]);
        Ok(success())
    })
    .await
}

async fn set_profile_image(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    update_self(&state, &headers, &body, |account, fields| {
        let image = field(fields, &["profileImage", "profile_image"]);
        if !image.is_empty() {
            account.profile_image = image;
        }
        Ok(success())
    })
    .await
}

async fn set_identity_flags(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    update_self(&state, &headers, &body, |account, fields| {
        if let Ok(v) = field(fields, &["identityFlags", "identity_flags"]).parse::<i64>() {
            account.identity_flags = v;
        }
        Ok(success())
    })
    .await
}

async fn set_pronouns(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> ApiResult {
    update_self(&state, &headers, &body, |account, fields| {
        if let Ok(v) = field(
            fields,
            &["personalPronouns", "personal_pronouns", "pronouns"],
        )
        .parse::<i64>()
        {
            account.personal_pronouns = v;
        }
        Ok(success())
    })
    .await
}

async fn set_email(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> ApiResult {
    let mut account = require_account(&state, &headers).await?;
    let fields = parse_body(&headers, &body)?;
    let email = field(&fields, &["email"]).trim().to_string();
    if email.is_empty() || !email.contains('@') || email.starts_with('@') || email.ends_with('@') {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, ""));
    }
    if let Some(holder) = account_by_email(&state, &email).await? {
        if holder.account_id != account.account_id {
            return ok(
                json!({ "success": false, "error": "That email address is already on another account." }),
            );
        }
    }
    account.email = Some(email);
    save_account(&state, &account).await?;
    ok(success())
}

async fn email_pending(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let account = require_account(&state, &headers).await?;
    ok(json!({ "pendingEmail": Value::Null, "email": account.email.unwrap_or_default() }))
}

async fn email_confirm(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let mut account = require_account(&state, &headers).await?;
    let fields = parse_body(&headers, &body)?;
    let email = field(&fields, &["email"]);
    if !email.is_empty() && email.contains('@') {
        account.email = Some(email);
        save_account(&state, &account).await?;
    }
    ok(json!({ "success": true }))
}

async fn set_phone(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let _account = require_account(&state, &headers).await?;
    ok(success())
}

async fn set_display_name_id(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let claims = require_claims(&state, &headers)?;
    let id: i64 = id
        .parse()
        .map_err(|_| ApiError::bad_request("invalid account id"))?;
    if claims.account_id() != Some(id) && !claims.is_staff() {
        return Err(ApiError::forbidden("You cannot rename another player."));
    }
    let mut account = load_account(&state, id)
        .await?
        .ok_or_else(|| ApiError::not_found("account not found"))?;
    let fields = parse_body(&headers, &body)?;
    let name = field(&fields, &["displayName", "display_name"]);
    if name.trim().is_empty() {
        return Err(ApiError::bad_request("Display name is required."));
    }
    account.display_name = name.trim().chars().take(32).collect();
    save_account(&state, &account).await?;
    ok(success())
}

async fn set_username_id(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let claims = require_claims(&state, &headers)?;
    let id: i64 = id
        .parse()
        .map_err(|_| ApiError::bad_request("invalid account id"))?;
    if claims.account_id() != Some(id) && !claims.is_staff() {
        return Err(ApiError::forbidden("You cannot rename another player."));
    }
    let mut account = load_account(&state, id)
        .await?
        .ok_or_else(|| ApiError::not_found("account not found"))?;
    let fields = parse_body(&headers, &body)?;
    let username = field(&fields, &["username"])
        .trim()
        .trim_start_matches('@')
        .to_string();
    if username.is_empty() {
        return ok(json!({ "success": false, "error": "Username is required.", "value": "" }));
    }
    if let Some(existing) = account_by_username(&state, &username).await? {
        if existing.account_id != account.account_id {
            return ok(
                json!({ "success": false, "error": "That username is already taken.", "value": "" }),
            );
        }
    }
    let is_self = claims.account_id() == Some(id);
    if is_self {
        if account.available_username_changes <= 0 {
            return ok(
                json!({ "success": false, "error": "You have no username changes remaining.", "value": "" }),
            );
        }
        account.available_username_changes -= 1;
    }
    account.username = username;
    save_account(&state, &account).await?;
    ok(json!({ "success": true, "error": "", "value": account.public_dto() }))
}

async fn openapi() -> ApiResult {
    ok(json!({
        "openapi": "3.1.0",
        "info": { "title": "recflare accounts (Rust)", "version": env!("CARGO_PKG_VERSION") },
        "paths": {}
    }))
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(health))
        .route("/emojiConfig/whitelistedEmojis", get(whitelisted_emojis))
        .route("/account/me", get(account_me))
        .route("/account/search", get(account_search))
        .route("/account/bulk", get(bulk_accounts).post(bulk_accounts))
        .route("/account/create", post(account_create))
        .route("/account", get(account_query))
        .route("/account/username/{name}", get(account_username))
        .route("/account/{id}/bio", get(account_bio))
        .route("/account/{id}/displayname", put(set_display_name_id))
        .route("/account/{id}/username", put(set_username_id))
        .route("/account/{id}", get(account_by_id))
        .route("/parentalcontrol/me", get(parental_control))
        .route("/accountprivacysettings/{id}", get(privacy_settings))
        .route("/account/me/displayname", put(set_display_name_me))
        .route("/account/me/username", put(set_username_me))
        .route("/account/me/bio", put(set_bio))
        .route("/account/me/emoji", put(set_emoji))
        .route("/account/me/bannerimage", put(set_banner))
        .route("/account/me/profileimage", put(set_profile_image))
        .route("/account/me/identityflags", put(set_identity_flags))
        .route("/account/me/personalpronouns", put(set_pronouns))
        .route("/account/me/email", post(set_email))
        .route("/account/me/email/pending", get(email_pending))
        .route("/account/me/email/confirm", post(email_confirm))
        .route("/account/me/phone", post(set_phone))
        .route("/openapi.json", get(openapi))
}
