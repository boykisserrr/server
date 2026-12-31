use axum::http::HeaderMap;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{error::ApiError, state::AppState, util::now_secs};

type HmacSha256 = Hmac<Sha256>;

pub const TOKEN_TTL_SECONDS: i64 = 86_400;
pub const REFRESH_TTL_SECONDS: i64 = 30 * 24 * 60 * 60;
pub const GAME_VERSION: &str = "20230414";

const TOKEN_SCOPES: [&str; 13] = [
    "profile",
    "rn",
    "rn.accounts",
    "rn.accounts.gc",
    "rn.api",
    "rn.chat",
    "rn.clubs",
    "rn.commerce",
    "rn.match.read",
    "rn.match.write",
    "rn.notify",
    "rn.rooms",
    "rn.storage",
];

/// Claims read from an access token. Unknown claims stay in `extra`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenClaims {
    pub sub: String,
    #[serde(default)]
    pub exp: i64,
    #[serde(default)]
    pub iat: i64,
    #[serde(default)]
    pub nbf: i64,
    #[serde(default)]
    pub role: Vec<String>,
    #[serde(default, rename = "rn.ver")]
    pub version: String,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

impl TokenClaims {
    pub fn account_id(&self) -> Option<i64> {
        let id: i64 = self.sub.parse().ok()?;
        (id > 0).then_some(id)
    }

    pub fn has_role(&self, role: &str) -> bool {
        self.role.iter().any(|r| r == role)
    }

    pub fn is_staff(&self) -> bool {
        ["admin", "developer", "moderator"]
            .iter()
            .any(|role| self.has_role(role))
    }

    pub fn build(&self) -> String {
        self.version
            .split('.')
            .next()
            .filter(|b| b.len() == 8 && b.chars().all(|c| c.is_ascii_digit()))
            .unwrap_or(GAME_VERSION)
            .to_string()
    }

    pub fn has_plus(&self) -> bool {
        self.extra.get("rn.plus").and_then(Value::as_bool) == Some(true)
    }

    pub fn platform(&self) -> i64 {
        self.extra
            .get("rn.plat")
            .and_then(|v| v.as_i64().or_else(|| v.as_str()?.parse().ok()))
            .unwrap_or(0)
    }

    pub fn platform_id(&self) -> String {
        self.extra
            .get("platform_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    }
}

/// The account fields used across services.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    pub account_id: i64,
    pub username: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default = "default_profile_image")]
    pub profile_image: String,
    #[serde(default)]
    pub banner_image: String,
    #[serde(default)]
    pub display_emoji: String,
    #[serde(default)]
    pub is_junior: bool,
    #[serde(default)]
    pub platforms: i64,
    #[serde(default)]
    pub personal_pronouns: i64,
    #[serde(default)]
    pub identity_flags: i64,
    #[serde(default = "default_created_at")]
    pub created_at: String,
    #[serde(default)]
    pub bio: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform_id: Option<String>,
    #[serde(default)]
    pub has_plus: bool,
    #[serde(default)]
    pub is_influencer: bool,
    #[serde(default)]
    pub is_deleted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_at: Option<String>,
    #[serde(default)]
    pub available_username_changes: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_login_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_login_ip: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar: Option<Value>,
    #[serde(default)]
    pub roles: Vec<String>,
}

fn default_profile_image() -> String {
    "DefaultProfileImage.jpg".to_string()
}

fn default_created_at() -> String {
    "2023-01-01T00:00:00.000Z".to_string()
}

impl Account {
    pub fn new(account_id: i64, username: &str, password_hash: Option<String>) -> Self {
        Self {
            account_id,
            username: username.to_string(),
            display_name: username.to_string(),
            profile_image: default_profile_image(),
            banner_image: String::new(),
            display_emoji: String::new(),
            is_junior: false,
            platforms: 0,
            personal_pronouns: 0,
            identity_flags: 0,
            created_at: crate::util::now_iso(),
            bio: String::new(),
            email: None,
            password_hash,
            platform: Some(0),
            platform_id: None,
            has_plus: false,
            is_influencer: false,
            is_deleted: false,
            deleted_at: None,
            available_username_changes: 3,
            last_login_at: None,
            last_login_ip: None,
            avatar: None,
            roles: Vec::new(),
        }
    }

    /// Public DTO: the exact fields the upstream accounts worker exposes.
    pub fn public_dto(&self) -> Value {
        json!({
            "accountId": self.account_id,
            "username": self.username,
            "displayName": self.display_name,
            "profileImage": self.profile_image,
            "bannerImage": self.banner_image,
            "displayEmoji": self.display_emoji,
            "isJunior": self.is_junior,
            "platforms": self.platforms,
            "personalPronouns": self.personal_pronouns,
            "identityFlags": self.identity_flags,
            "createdAt": self.created_at,
        })
    }

    /// Private DTO returned by `/account/me`.
    pub fn self_dto(&self) -> Value {
        let mut value = self.public_dto();
        let obj = value.as_object_mut().expect("object");
        obj.insert(
            "email".into(),
            json!(self.email.clone().unwrap_or_default()),
        );
        obj.insert("birthday".into(), json!("1904-01-01T00:00:00.000Z"));
        obj.insert(
            "availableUsernameChanges".into(),
            json!(self.available_username_changes),
        );
        obj.insert("isDeleted".into(), json!(self.is_deleted));
        if self.is_deleted {
            if let Some(deleted_at) = &self.deleted_at {
                obj.insert("deletedAt".into(), json!(deleted_at));
            }
        }
        obj.insert("bio".into(), json!(self.bio));
        value
    }
}

pub fn load_account_sync(
    conn: &rusqlite::Connection,
    account_id: i64,
) -> rusqlite::Result<Option<Account>> {
    let data: Option<String> = conn
        .query_row(
            "SELECT data FROM accounts WHERE account_id = ?1",
            params![account_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(data.and_then(|d| serde_json::from_str::<Account>(&d).ok()))
}

pub async fn load_account(state: &AppState, account_id: i64) -> Result<Option<Account>, ApiError> {
    let conn = state.db.lock().await;
    Ok(load_account_sync(&conn, account_id)?)
}

pub async fn save_account(state: &AppState, account: &Account) -> Result<(), ApiError> {
    let conn = state.db.lock().await;
    conn.execute(
        "INSERT INTO accounts (account_id, data) VALUES (?1, ?2)
         ON CONFLICT(account_id) DO UPDATE SET data = excluded.data",
        params![account.account_id, serde_json::to_string(account)?],
    )?;
    Ok(())
}

pub async fn next_account_id(state: &AppState) -> Result<i64, ApiError> {
    let conn = state.db.lock().await;
    let next: i64 = conn.query_row(
        "SELECT COALESCE(MAX(account_id), 1) + 1 FROM accounts",
        [],
        |row| row.get(0),
    )?;
    Ok(next)
}

pub async fn account_by_username(
    state: &AppState,
    username: &str,
) -> Result<Option<Account>, ApiError> {
    let conn = state.db.lock().await;
    let data: Option<String> = conn
        .query_row(
            "SELECT data FROM accounts WHERE lower(json_extract(data, '$.username')) = lower(?1)",
            params![username.trim().trim_start_matches('@')],
            |row| row.get(0),
        )
        .optional()?;
    Ok(data.and_then(|d| serde_json::from_str::<Account>(&d).ok()))
}

pub async fn account_by_email(state: &AppState, email: &str) -> Result<Option<Account>, ApiError> {
    let conn = state.db.lock().await;
    let data: Option<String> = conn
        .query_row(
            "SELECT data FROM accounts WHERE lower(json_extract(data, '$.email')) = lower(?1)",
            params![email.trim()],
            |row| row.get(0),
        )
        .optional()?;
    Ok(data.and_then(|d| serde_json::from_str::<Account>(&d).ok()))
}

/// A random readable username ("AdjectiveAnimal1234") for new accounts.
pub fn random_username() -> String {
    use rand::Rng;
    const ADJECTIVES: &[&str] = &[
        "Brave", "Calm", "Clever", "Cosmic", "Daring", "Eager", "Fuzzy", "Gentle", "Happy",
        "Jolly", "Kind", "Lucky", "Mighty", "Nimble", "Proud", "Quick", "Silent", "Sunny", "Swift",
        "Witty",
    ];
    const ANIMALS: &[&str] = &[
        "Otter", "Panda", "Tiger", "Eagle", "Fox", "Koala", "Llama", "Dolphin", "Penguin",
        "Raccoon", "Sparrow", "Turtle", "Whale", "Wolf", "Badger", "Falcon", "Gecko", "Hedgehog",
        "Jaguar", "Kitten",
    ];
    let mut rng = rand::rng();
    format!(
        "{}{}{}",
        ADJECTIVES[rng.random_range(0..ADJECTIVES.len())],
        ANIMALS[rng.random_range(0..ANIMALS.len())],
        rng.random_range(100..10_000)
    )
}

pub fn hash_password(password: &str) -> Result<String, ApiError> {
    use base64::engine::general_purpose::STANDARD;
    use rand::RngCore;
    let mut salt = [0u8; 16];
    rand::rng().fill_bytes(&mut salt);
    let mut out = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<Sha256>(password.as_bytes(), &salt, 100_000, &mut out);
    Ok(format!(
        "{}:{}",
        STANDARD.encode(salt),
        STANDARD.encode(out)
    ))
}

pub fn verify_password(password: &str, stored: &str) -> bool {
    use base64::engine::general_purpose::STANDARD;
    let Some((salt_b64, hash_b64)) = stored.split_once(':') else {
        return false;
    };
    let Ok(salt) = STANDARD.decode(salt_b64) else {
        return false;
    };
    let Ok(expected) = STANDARD.decode(hash_b64) else {
        return false;
    };
    let mut out = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<Sha256>(password.as_bytes(), &salt, 100_000, &mut out);
    constant_time_eq(&out, &expected)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn sha256_hex(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn sign_hs256(signing_input: &str, secret: &str) -> String {
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC key");
    mac.update(signing_input.as_bytes());
    URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
}

/// Sign arbitrary claims as an HS256 JWT.
pub fn sign_jwt(claims: &Value, secret: &str) -> String {
    let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"HS256","typ":"JWT"}"#);
    let payload = URL_SAFE_NO_PAD.encode(claims.to_string());
    let input = format!("{header}.{payload}");
    let sig = sign_hs256(&input, secret);
    format!("{input}.{sig}")
}

/// Verify an HS256 JWT and return its claims. Checks exp and nbf.
pub fn verify_jwt(token: &str, secret: &str) -> Option<Value> {
    let mut parts = token.split('.');
    let header = parts.next()?;
    let payload = parts.next()?;
    let sig = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let header_json: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(header).ok()?).ok()?;
    if header_json.get("alg").and_then(Value::as_str) != Some("HS256") {
        return None;
    }
    let input = format!("{header}.{payload}");
    let expected = sign_hs256(&input, secret);
    if !constant_time_eq(sig.as_bytes(), expected.as_bytes()) {
        return None;
    }
    let value: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).ok()?).ok()?;
    let now = now_secs();
    if let Some(exp) = value.get("exp").and_then(Value::as_i64) {
        if exp < now {
            return None;
        }
    }
    if let Some(nbf) = value.get("nbf").and_then(Value::as_i64) {
        if nbf > now + 60 {
            return None;
        }
    }
    Some(value)
}

pub fn bearer_token(headers: &HeaderMap) -> Option<String> {
    let value = headers
        .get(axum::http::header::AUTHORIZATION)?
        .to_str()
        .ok()?;
    let lower = value.to_ascii_lowercase();
    if !lower.starts_with("bearer ") {
        return None;
    }
    Some(value[7..].trim().to_string())
}

/// Verify the bearer token of a request, if there is one.
pub fn optional_claims(state: &AppState, headers: &HeaderMap) -> Option<TokenClaims> {
    let token = bearer_token(headers)?;
    let value = verify_jwt(&token, &state.config.jwt_secret)?;
    serde_json::from_value(value).ok()
}

pub fn require_claims(state: &AppState, headers: &HeaderMap) -> Result<TokenClaims, ApiError> {
    optional_claims(state, headers).ok_or_else(ApiError::unauthorized)
}

/// Load the caller's account. Returns 401 when unauthenticated and 404 when the token
/// names an account that does not exist.
pub async fn require_account(state: &AppState, headers: &HeaderMap) -> Result<Account, ApiError> {
    let claims = require_claims(state, headers)?;
    let id = claims.account_id().ok_or_else(ApiError::unauthorized)?;
    load_account(state, id)
        .await?
        .ok_or_else(ApiError::unauthorized)
}

pub async fn optional_account(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<Option<(TokenClaims, Account)>, ApiError> {
    let Some(claims) = optional_claims(state, headers) else {
        return Ok(None);
    };
    let Some(id) = claims.account_id() else {
        return Ok(None);
    };
    let Some(account) = load_account(state, id).await? else {
        return Ok(None);
    };
    Ok(Some((claims, account)))
}

/// Build the access token claims with the same shape as the upstream auth worker.
pub fn generate_access_token(
    account: &Account,
    platform: i64,
    platform_id: &str,
    version: &str,
    secret: &str,
) -> String {
    let now = now_secs();
    let mut roles = vec!["gameClient".to_string()];
    for role in [
        "developer",
        "moderator",
        "admin",
        "screenshare",
        "artteam",
        "betastudio",
    ] {
        if account.roles.iter().any(|r| r == role) {
            roles.push(role.to_string());
        }
    }
    if account.roles.iter().any(|r| r == "developer") && !roles.iter().any(|r| r == "moderator") {
        roles.push("moderator".to_string());
    }
    if account.roles.iter().any(|r| r == "admin") {
        for r in ["developer", "moderator"] {
            if !roles.iter().any(|x| x == r) {
                roles.push(r.to_string());
            }
        }
    }
    if account.is_junior && !roles.iter().any(|r| r == "junior") {
        roles.push("junior".to_string());
    }
    if account.is_influencer && !roles.iter().any(|r| r == "influencer") {
        roles.push("influencer".to_string());
    }
    let mut claims = json!({
        "iss": "https://auth.recflare.net",
        "aud": "https://auth.recflare.net",
        "nbf": now,
        "iat": now,
        "exp": now + TOKEN_TTL_SECONDS,
        "auth_time": now,
        "amr": "cached_login",
        "client_id": "recroom",
        "sub": account.account_id.to_string(),
        "idp": "local",
        "platform": platform,
        "platform_id": platform_id,
        "rn.ver": version,
        "rn.plat": platform.to_string(),
        "role": roles,
        "scope": TOKEN_SCOPES,
        "jti": uuid::Uuid::new_v4().to_string(),
    });
    let obj = claims.as_object_mut().expect("claims object");
    if account.is_junior {
        obj.insert("rn.privilege".into(), json!(["BanVChat", "BanRmChat"]));
    }
    if account.has_plus {
        obj.insert("rn.plus".into(), json!(true));
    }
    sign_jwt(&claims, secret)
}

/// Mint and persist a single-use refresh token, returning the raw UUID.
pub async fn issue_refresh_token(state: &AppState, account_id: i64) -> Result<String, ApiError> {
    let token = uuid::Uuid::new_v4().to_string();
    let now = now_secs();
    let conn = state.db.lock().await;
    conn.execute(
        "INSERT INTO refresh_tokens (token_hash, account_id, created_at, expires_at) VALUES (?1, ?2, ?3, ?4)",
        params![sha256_hex(&token), account_id, now, now + REFRESH_TTL_SECONDS],
    )?;
    Ok(token)
}

/// Redeem a refresh token. It is deleted even when expired (single-use rotation).
pub async fn consume_refresh_token(state: &AppState, token: &str) -> Result<Option<i64>, ApiError> {
    let conn = state.db.lock().await;
    let now = now_secs();
    let row: Option<(i64, i64)> = conn
        .query_row(
            "DELETE FROM refresh_tokens WHERE token_hash = ?1 RETURNING account_id, expires_at",
            params![sha256_hex(token)],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(row.and_then(|(id, exp)| (exp >= now).then_some(id)))
}

pub async fn revoke_refresh_tokens(state: &AppState, account_id: i64) -> Result<usize, ApiError> {
    let conn = state.db.lock().await;
    Ok(conn.execute(
        "DELETE FROM refresh_tokens WHERE account_id = ?1",
        params![account_id],
    )?)
}

pub fn get_bearer_account_id(state: &AppState, headers: &HeaderMap) -> Option<i64> {
    optional_claims(state, headers)?.account_id()
}
