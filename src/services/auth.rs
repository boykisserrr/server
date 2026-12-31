use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};

use crate::{
    auth::{
        Account, account_by_username, consume_refresh_token, generate_access_token, hash_password,
        issue_refresh_token, load_account, next_account_id, optional_claims, random_username,
        require_account, require_claims, revoke_refresh_tokens, save_account, verify_jwt,
        verify_password,
    },
    error::{ApiError, ApiResult},
    state::AppState,
    util::{form_all, form_first, now_iso, now_secs, ok, parse_form_like, query_get},
};

const TOKEN_SCOPE: &str = "offline_access profile rn rn.accounts rn.accounts.gc rn.api rn.chat rn.clubs rn.commerce rn.match.read rn.match.write rn.notify rn.rooms rn.storage";
const CANNED_LOGIN_TIME: &str = "2026-07-19T17:13:29.225Z";

async fn eac_challenge() -> Response {
    (
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        "\"AA==\"",
    )
        .into_response()
}

fn cached_login_entry(platform: i64, platform_id: &str, account: &Account) -> Value {
    json!({
        "platform": platform,
        "platformId": platform_id,
        "accountId": account.account_id,
        "lastLoginTime": account.last_login_at.clone().unwrap_or_else(|| account.created_at.clone()),
        "requirePassword": false,
    })
}

async fn cached_logins_for(
    state: &AppState,
    platform: i64,
    platform_id: &str,
) -> Result<Vec<Value>, ApiError> {
    // Two upstream stubs let sideloaded mobile clients reach the password screen.
    if platform == 1 && platform_id == "1" {
        return Ok(vec![json!({
            "platform": 1,
            "platformId": "1",
            "accountId": 1,
            "lastLoginTime": CANNED_LOGIN_TIME,
            "requirePassword": true,
        })]);
    }
    if platform == 6 {
        return Ok(vec![json!({
            "platform": 6,
            "platformId": platform_id,
            "accountId": 1,
            "lastLoginTime": CANNED_LOGIN_TIME,
            "requirePassword": true,
        })]);
    }
    if platform == 101 {
        // Discord links are external proof, not a credential for cached_login.
        return Ok(Vec::new());
    }

    let pairs: Vec<(i64, String)> = {
        let conn = state.db.lock().await;
        let mut stmt = conn.prepare(
            "SELECT account_id FROM platform_accounts WHERE platform = ?1 AND platform_id = ?2 ORDER BY created_at ASC",
        )?;
        let ids: Vec<i64> = stmt
            .query_map(params![platform, platform_id], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        let mut out = Vec::new();
        for id in ids {
            out.push((id, platform_id.to_string()));
        }
        // Accounts created before the link table existed still carry platform/platformId.
        let mut legacy = conn.prepare(
            "SELECT data FROM accounts WHERE json_extract(data, '$.platform') = ?1
             AND json_extract(data, '$.platformId') = ?2",
        )?;
        let rows = legacy.query_map(params![platform, platform_id], |row| {
            row.get::<_, String>(0)
        })?;
        for row in rows {
            if let Ok(account) = serde_json::from_str::<Account>(&row?) {
                if !out.iter().any(|(id, _)| *id == account.account_id) {
                    out.push((account.account_id, platform_id.to_string()));
                }
            }
        }
        out
    };

    let mut out = Vec::new();
    for (id, pid) in pairs {
        if let Some(account) = load_account(state, id).await? {
            out.push(cached_login_entry(platform, &pid, &account));
        }
    }
    Ok(out)
}

async fn cached_login_get(
    State(state): State<AppState>,
    Path((platform, platform_id)): Path<(i64, String)>,
) -> Result<Json<Vec<Value>>, ApiError> {
    Ok(Json(
        cached_logins_for(&state, platform, &platform_id).await?,
    ))
}

async fn cached_login_bare(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    body: Bytes,
) -> Result<Json<Vec<Value>>, ApiError> {
    // GET `/cachedlogin/forplatformid?platform=0&platformId=...` and
    // POST `/cachedlogin/forplatformids` (JSON or form).
    let fields = parse_form_like(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        &body,
    )?;
    let platform: i64 = query_get(uri.query(), "platform")
        .or_else(|| form_first(&fields, "platform"))
        .and_then(|s| s.parse().ok())
        .unwrap_or(-1);
    let mut ids: Vec<String> = Vec::new();
    for (k, v) in crate::util::query_pairs(uri.query()) {
        if k.eq_ignore_ascii_case("platformId")
            || k.eq_ignore_ascii_case("platform_id")
            || k.eq_ignore_ascii_case("id")
        {
            ids.push(v);
        }
    }
    for key in [
        "platformId",
        "platform_id",
        "platformIds",
        "platform_ids",
        "ids",
    ] {
        for value in form_all(&fields, key) {
            let trimmed = value.trim();
            if trimmed.starts_with('[') {
                if let Ok(parsed) = serde_json::from_str::<Vec<Value>>(trimmed) {
                    ids.extend(parsed.into_iter().filter_map(|v| match v {
                        Value::String(s) => Some(s),
                        Value::Number(n) => Some(n.to_string()),
                        _ => None,
                    }));
                    continue;
                }
            }
            ids.extend(
                trimmed
                    .split(',')
                    .map(|s| s.trim().trim_matches('"').to_string())
                    .filter(|s| !s.is_empty()),
            );
        }
    }
    let mut out = Vec::new();
    if platform >= 0 {
        for id in ids {
            out.extend(cached_logins_for(&state, platform, &id).await?);
        }
    }
    Ok(Json(out))
}

fn token_response(
    state: &AppState,
    account: &Account,
    platform: i64,
    platform_id: &str,
    version: &str,
    refresh: &str,
    created: bool,
) -> Value {
    let access = generate_access_token(
        account,
        platform,
        platform_id,
        version,
        &state.config.jwt_secret,
    );
    let mut value = json!({
        "access_token": access,
        "expires_in": crate::auth::TOKEN_TTL_SECONDS,
        "token_type": "Bearer",
        "refresh_token": refresh,
        "scope": TOKEN_SCOPE,
        "key": "8oQ+e+WQaOBPbEcakhqs3dwZZdOmmyDUmJSD9u4AHMY=",
    });
    if created {
        value
            .as_object_mut()
            .expect("object")
            .insert("created".into(), json!(true));
    }
    value
}

async fn link_identity(
    state: &AppState,
    account_id: i64,
    platform: i64,
    platform_id: &str,
) -> Result<(), ApiError> {
    let conn = state.db.lock().await;
    conn.execute(
        "INSERT OR IGNORE INTO platform_accounts (platform, platform_id, account_id, created_at) VALUES (?1, ?2, ?3, ?4)",
        params![platform, platform_id, account_id, now_secs()],
    )?;
    Ok(())
}

async fn identity_account(
    state: &AppState,
    platform: i64,
    platform_id: &str,
) -> Result<Option<Account>, ApiError> {
    let id: Option<i64> = {
        let conn = state.db.lock().await;
        conn.query_row(
            "SELECT account_id FROM platform_accounts WHERE platform = ?1 AND platform_id = ?2 ORDER BY created_at ASC LIMIT 1",
            params![platform, platform_id],
            |row| row.get(0),
        )
        .optional()?
    };
    if let Some(id) = id {
        return load_account(state, id).await;
    }
    let conn = state.db.lock().await;
    let data: Option<String> = conn
        .query_row(
            "SELECT data FROM accounts WHERE json_extract(data, '$.platform') = ?1 AND json_extract(data, '$.platformId') = ?2 LIMIT 1",
            params![platform, platform_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(data.and_then(|d| serde_json::from_str(&d).ok()))
}

async fn create_account_internal(
    state: &AppState,
    username: Option<String>,
    password: Option<&str>,
    platform: i64,
    platform_id: &str,
    platforms_flag: Option<i64>,
) -> Result<Account, ApiError> {
    let id = next_account_id(state).await?;
    let requested = username
        .map(|u| u.trim().trim_start_matches('@').to_string())
        .filter(|u| !u.is_empty());
    let mut username = requested.clone().unwrap_or_else(random_username);
    if account_by_username(state, &username).await?.is_some() {
        if requested.is_some() {
            return Err(ApiError::message(
                StatusCode::BAD_REQUEST,
                "invalid_grant",
                "That username is already taken.",
            ));
        }
        for _ in 0..10 {
            username = random_username();
            if account_by_username(state, &username).await?.is_none() {
                break;
            }
        }
    }
    let hash = match password {
        Some(p) if !p.is_empty() => Some(hash_password(p)?),
        _ => None,
    };
    let mut account = Account::new(id, &username, hash);
    account.platform = Some(platform);
    if !platform_id.is_empty() {
        account.platform_id = Some(platform_id.to_string());
    }
    if let Some(flag) = platforms_flag {
        account.platforms = flag;
    }
    account.last_login_at = Some(now_iso());
    account.available_username_changes = 3;
    save_account(state, &account).await?;
    if !platform_id.is_empty() && platform != 101 {
        link_identity(state, id, platform, platform_id).await?;
    }
    Ok(account)
}

async fn connect_token(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let fields = parse_form_like(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        &body,
    )?;
    let grant = form_first(&fields, "grant_type").unwrap_or_else(|| "password".into());
    let grant = if grant.is_empty() {
        "password".into()
    } else {
        grant
    };
    let version = form_first(&fields, "ver")
        .or_else(|| form_first(&fields, "version"))
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| crate::auth::GAME_VERSION.to_string());
    let platform: i64 = form_first(&fields, "platform")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let platform_id = form_first(&fields, "platform_id").unwrap_or_default();
    let platform_auth = form_first(&fields, "platform_auth").unwrap_or_default();
    let client_ip = headers
        .get("cf-connecting-ip")
        .or_else(|| headers.get("x-forwarded-for"))
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    let mut created = false;
    let account: Account;
    let mut token_platform = platform;
    let mut token_platform_id = platform_id.clone();

    match grant.as_str() {
        "create_account" => {
            // Upstream treats create_account with no numeric platform as password signup.
            let platform_asserted = form_first(&fields, "platform")
                .and_then(|v| v.trim().parse::<i64>().ok())
                .is_some();
            if !platform_asserted && !state.config.allow_password_signup {
                return Err(ApiError::message(
                    StatusCode::BAD_REQUEST,
                    "invalid_grant",
                    "password signup is disabled",
                ));
            }
            // Steam/Meta identities are verified by platform_auth upstream. A local server
            // accepts an unverified identity only when the operator kept insecure signup on.
            let verified = !platform_auth.is_empty() || state.config.allow_insecure_signup;
            if !verified {
                return Err(ApiError::message(
                    StatusCode::BAD_REQUEST,
                    "invalid_grant",
                    "invalid or missing platform_auth",
                ));
            }
            let password = form_first(&fields, "password").unwrap_or_default();
            let platforms_flag = Some(platform);
            account = create_account_internal(
                &state,
                form_first(&fields, "username"),
                (!password.is_empty()).then_some(password.as_str()),
                platform,
                &platform_id,
                platforms_flag,
            )
            .await?;
            created = true;
        }
        "refresh_token" => {
            let presented = form_first(&fields, "refresh_token").unwrap_or_default();
            let id = consume_refresh_token(&state, &presented)
                .await?
                .ok_or_else(|| {
                    ApiError::message(
                        StatusCode::BAD_REQUEST,
                        "invalid_grant",
                        "refresh_token is invalid or expired",
                    )
                })?;
            account = load_account(&state, id).await?.ok_or_else(|| {
                ApiError::message(
                    StatusCode::BAD_REQUEST,
                    "invalid_grant",
                    "refresh_token is invalid or expired",
                )
            })?;
            token_platform = account.platform.unwrap_or(0);
            token_platform_id = account.platform_id.clone().unwrap_or_default();
        }
        "cached_login" => {
            let posted = form_first(&fields, "account_id").unwrap_or_default();
            let id: i64 = posted.trim().parse().map_err(|_| {
                ApiError::message(
                    StatusCode::BAD_REQUEST,
                    "invalid_grant",
                    "account_id is required",
                )
            })?;
            let candidate = load_account(&state, id).await?.ok_or_else(|| {
                ApiError::message(
                    StatusCode::BAD_REQUEST,
                    "invalid_grant",
                    "invalid account_id or platform identity",
                )
            })?;
            let pid = if platform_id.is_empty() {
                candidate.platform_id.clone().unwrap_or_default()
            } else {
                platform_id.clone()
            };
            let linked = identity_account(&state, platform, &pid).await?;
            let allowed = linked.as_ref().map(|a| a.account_id) == Some(id)
                || (state.config.allow_insecure_signup
                    && candidate.platform_id.as_deref().unwrap_or("") == pid);
            if !allowed {
                return Err(ApiError::message(
                    StatusCode::BAD_REQUEST,
                    "invalid_grant",
                    "invalid account_id or platform identity",
                ));
            }
            account = candidate;
            token_platform_id = pid;
        }
        "identity_assertion" => {
            let assertion = form_first(&fields, "assertion").unwrap_or_default();
            let claims = verify_jwt(&assertion, &state.config.jwt_secret).ok_or_else(|| {
                ApiError::message(
                    StatusCode::BAD_REQUEST,
                    "invalid_grant",
                    "invalid identity assertion",
                )
            })?;
            if claims.get("aud").and_then(Value::as_str) != Some("recflare:identity-assertion")
                || claims.get("sub").is_some()
            {
                return Err(ApiError::message(
                    StatusCode::BAD_REQUEST,
                    "invalid_grant",
                    "invalid identity assertion",
                ));
            }
            let ip = claims.get("platform").and_then(Value::as_i64).unwrap_or(-1);
            let iid = claims
                .get("platform_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            if ip < 0 || iid.is_empty() {
                return Err(ApiError::message(
                    StatusCode::BAD_REQUEST,
                    "invalid_grant",
                    "invalid identity assertion",
                ));
            }
            token_platform = ip;
            token_platform_id = iid.to_string();
            match identity_account(&state, ip, iid).await? {
                Some(existing) => account = existing,
                None => {
                    account =
                        create_account_internal(&state, None, None, ip, iid, Some(ip)).await?;
                    created = true;
                }
            }
        }
        _ => {
            // `password` is the fallback for an absent or unknown grant type.
            let posted_id = form_first(&fields, "account_id").unwrap_or_default();
            let posted_username = form_first(&fields, "username").unwrap_or_default();
            if posted_id.trim().is_empty() && posted_username.trim().is_empty() {
                return Err(ApiError::message(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "account_id or username is required",
                ));
            }
            let candidate = if !posted_id.trim().is_empty() {
                let id: i64 = posted_id.trim().parse().map_err(|_| {
                    ApiError::message(
                        StatusCode::BAD_REQUEST,
                        "invalid_request",
                        "account_id must be numeric",
                    )
                })?;
                load_account(&state, id).await?
            } else {
                account_by_username(&state, posted_username.trim()).await?
            };
            let Some(candidate) = candidate else {
                return Err(ApiError::message(
                    StatusCode::BAD_REQUEST,
                    "invalid_grant",
                    "invalid account_id or password",
                ));
            };
            let presented = form_first(&fields, "password").unwrap_or_default();
            let Some(stored) = candidate.password_hash.as_deref() else {
                return Err(ApiError::message(
                    StatusCode::BAD_REQUEST,
                    "invalid_grant",
                    "invalid account_id or password",
                ));
            };
            if !verify_password(&presented, stored) {
                return Err(ApiError::message(
                    StatusCode::BAD_REQUEST,
                    "invalid_grant",
                    "invalid account_id or password",
                ));
            }
            token_platform = candidate.platform.unwrap_or(platform);
            token_platform_id = candidate
                .platform_id
                .clone()
                .unwrap_or_else(|| platform_id.clone());
            // A proven platform identity becomes a cached login when the client sends one.
            if !platform_id.is_empty()
                && !platform_auth.is_empty()
                && form_first(&fields, "require_password").as_deref() != Some("true")
            {
                link_identity(&state, candidate.account_id, platform, &platform_id).await?;
            }
            let mut updated = candidate;
            updated.last_login_at = Some(now_iso());
            if let Some(ip) = &client_ip {
                updated.last_login_ip = Some(ip.clone());
            }
            save_account(&state, &updated).await?;
            account = updated;
        }
    }

    // Record the IP and login time for non-password grants that did not do it above.
    if grant != "password" {
        let mut updated = account.clone();
        if grant != "refresh_token" {
            updated.last_login_at = Some(now_iso());
            if let Some(ip) = &client_ip {
                updated.last_login_ip = Some(ip.clone());
            }
            save_account(&state, &updated).await?;
        }
    }

    let refresh = issue_refresh_token(&state, account.account_id).await?;
    let response = token_response(
        &state,
        &account,
        token_platform,
        &token_platform_id,
        &version,
        &refresh,
        created,
    );
    Ok(Json(response).into_response())
}

async fn change_password(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let mut account = require_account(&state, &headers).await?;
    let fields = parse_form_like(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        &body,
    )?;
    let old = form_first(&fields, "oldPassword")
        .or_else(|| form_first(&fields, "old_password"))
        .unwrap_or_default();
    let new = form_first(&fields, "newPassword")
        .or_else(|| form_first(&fields, "new_password"))
        .or_else(|| form_first(&fields, "password"))
        .unwrap_or_default();
    if let Some(stored) = account.password_hash.as_deref() {
        if !old.is_empty() && !verify_password(&old, stored) {
            return Err(ApiError::bad_request("Old password is incorrect."));
        }
        if old.is_empty() {
            return Err(ApiError::bad_request("Old password is incorrect."));
        }
    }
    if new.is_empty() {
        return Err(ApiError::bad_request("New password is required."));
    }
    account.password_hash = Some(hash_password(&new)?);
    save_account(&state, &account).await?;
    revoke_refresh_tokens(&state, account.account_id).await?;
    ok(json!({ "success": true }))
}

async fn recover_password(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let fields = parse_form_like(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        &body,
    )?;
    let email = form_first(&fields, "email").unwrap_or_default();
    // No mail transport is configured locally. Answer the same way for every address.
    let _ = email;
    let _ = state;
    ok(json!({ "success": true }))
}

async fn reset_password() -> ApiResult {
    Err(ApiError::bad_request(
        "Password reset email is not configured on this local server.",
    ))
}

async fn create_login_token(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let account = require_account(&state, &headers).await?;
    let token = format!("{}-{}", account.account_id, uuid::Uuid::new_v4());
    ok(json!({ "success": true, "value": token }))
}

async fn logout_current() -> ApiResult {
    ok(json!({ "success": true }))
}

async fn two_factor_status(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let _account = require_account(&state, &headers).await?;
    ok(json!({ "isEnabled": false, "isEmailEnabled": false, "isTotpEnabled": false }))
}

async fn two_factor_not_configured() -> ApiResult {
    Err(ApiError::bad_request(
        "Two-factor authentication is not configured on this local server.",
    ))
}

async fn privileges(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let account = require_account(&state, &headers).await?;
    if account.is_junior {
        ok(json!({ "restrictions": ["BanVChat", "BanRmChat"] }))
    } else {
        ok(json!({ "restrictions": [] }))
    }
}

async fn oculus_nonce() -> ApiResult {
    // Upstream returns a bare JSON string: 32 random bytes as 64 hex characters.
    let nonce = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    ok(json!(nonce))
}

async fn role_lookup(
    State(state): State<AppState>,
    Path((role, id)): Path<(String, i64)>,
) -> ApiResult {
    let Some(account) = load_account(&state, id).await? else {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "not_found"));
    };
    let has = match role.as_str() {
        "developer" => account
            .roles
            .iter()
            .any(|r| r == "developer" || r == "admin"),
        "moderator" => account
            .roles
            .iter()
            .any(|r| r == "moderator" || r == "developer" || r == "admin"),
        "admin" => account.roles.iter().any(|r| r == "admin"),
        "screenshare" => account.roles.iter().any(|r| r == "screenshare"),
        _ => false,
    };
    ok(has)
}

async fn role_filter(
    State(state): State<AppState>,
    Path(role): Path<String>,
    method: axum::http::Method,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let mut asked: Vec<i64> = crate::util::query_pairs(uri.query())
        .into_iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("id"))
        .filter_map(|(_, v)| v.parse().ok())
        .collect();
    if method == axum::http::Method::POST {
        let fields = parse_form_like(
            headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            &body,
        )?;
        for v in form_all(&fields, "id") {
            for part in v.split(',') {
                if let Ok(id) = part.trim().parse::<i64>() {
                    asked.push(id);
                }
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    asked.retain(|id| seen.insert(*id));
    let mut holders = Vec::new();
    for id in asked {
        if let Some(account) = load_account(&state, id).await? {
            let has = match role.as_str() {
                "developer" => account
                    .roles
                    .iter()
                    .any(|r| r == "developer" || r == "admin"),
                "moderator" => account
                    .roles
                    .iter()
                    .any(|r| r == "moderator" || r == "developer" || r == "admin"),
                "admin" => account.roles.iter().any(|r| r == "admin"),
                "screenshare" => account.roles.iter().any(|r| r == "screenshare"),
                _ => false,
            };
            if has {
                holders.push(id);
            }
        }
    }
    ok(holders)
}

async fn device_authorization(State(state): State<AppState>) -> ApiResult {
    let device_code = uuid::Uuid::new_v4().to_string();
    let user_code = uuid::Uuid::new_v4().simple().to_string()[..8].to_uppercase();
    let now = now_secs();
    {
        let conn = state.db.lock().await;
        conn.execute(
            "INSERT INTO device_grants (device_code, user_code, data, created_at, expires_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![device_code, user_code, "{}", now, now + 600],
        )?;
    }
    ok(json!({
        "device_code": device_code,
        "user_code": user_code,
        "verification_uri": format!("{}/www/device", state.config.public_url),
        "verification_uri_complete": format!("{}/www/device?user_code={}", state.config.public_url, user_code),
        "expires_in": 600,
        "interval": 5,
    }))
}

async fn device_not_found() -> ApiResult {
    Err(ApiError::message(
        StatusCode::BAD_REQUEST,
        "invalid_grant",
        "that code was not found.",
    ))
}

async fn openapi() -> ApiResult {
    ok(json!({
        "openapi": "3.1.0",
        "info": { "title": "recflare auth (Rust)", "version": env!("CARGO_PKG_VERSION") },
        "paths": {}
    }))
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/eac/challenge", get(eac_challenge))
        .route(
            "/cachedlogin/forplatformid/{platform}/{platform_id}",
            get(cached_login_get).post(cached_login_get),
        )
        .route(
            "/cachedlogin/forplatformid",
            get(cached_login_bare).post(cached_login_bare),
        )
        .route("/cachedlogin/forplatformids", post(cached_login_bare))
        .route("/connect/token", post(connect_token))
        .route("/connect/deviceauthorization", post(device_authorization))
        .route("/connect/device/approve", post(device_not_found))
        .route("/connect/device/deny", post(device_not_found))
        .route("/account/me/changepassword", post(change_password))
        .route("/account/me/createlogintoken", post(create_login_token))
        .route("/cachedlogin/current", delete(logout_current))
        .route("/account/me/2fa", get(two_factor_status))
        .route("/account/me/2fa/totp", post(two_factor_not_configured))
        .route(
            "/account/me/2fa/totp/confirm",
            post(two_factor_not_configured),
        )
        .route("/account/me/2fa/email", post(two_factor_not_configured))
        .route("/account/me/2fa/disable", post(two_factor_not_configured))
        .route("/account/recoverpassword", post(recover_password))
        .route("/account/resetpassword", post(reset_password))
        .route("/privileges/me/restrictions", get(privileges))
        .route("/oculus/nonce", get(oculus_nonce))
        .route("/role/{role}/{id}", get(role_lookup))
        .route("/role/{role}", get(role_filter).post(role_filter))
        .route("/openapi.json", get(openapi))
}
