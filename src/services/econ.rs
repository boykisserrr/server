#![allow(dead_code, unused_imports)]

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
};
use rusqlite::{OptionalExtension, params};
use serde_json::{Map, Value, json};

use crate::{
    auth::{Account, load_account, require_account, require_claims, save_account},
    error::{ApiError, ApiResult},
    state::AppState,
    util::{form_first, now_iso, now_secs, ok, parse_form_like, query_get},
};

const DEFAULT_AVATAR: &str = include_str!("../../assets/econ/default-avatar.json");
const DEFAULT_AVATAR_ITEMS: &str = include_str!("../../assets/econ/default-avatar-items.json");
const DEFAULT_BASE_ITEM_JSON: &str =
    include_str!("../../assets/econ/default-base-avatar-items.json");
const MY_PROGRESS_JSON: &str = include_str!("../../assets/econ/my-progress.json");
const CONSUMABLES_JSON: &str = include_str!("../../assets/econ/consumables.json");
const WEEKLY_CHALLENGE_JSON: &str = include_str!("../../assets/econ/weekly-challenge.json");

const DEFAULT_CHECKLIST: &[Value] = &[
    // Kept as a macro-free static so the JSON stays readable and matches upstream.
    // Filled by `default_checklist` below.
];

fn default_checklist() -> Value {
    json!([
        { "Order": 0, "Objective": 38, "Count": 1, "CreditAmount": 25 },
        { "Order": 1, "Objective": 32, "Count": 1, "CreditAmount": 25 },
        { "Order": 2, "Objective": 2, "Count": 1, "CreditAmount": 25 },
        { "Order": 3, "Objective": 30, "Count": 1, "CreditAmount": 25 },
        { "Order": 4, "Objective": 6, "Count": 1, "CreditAmount": 25 }
    ])
}

fn default_avatar() -> Value {
    serde_json::from_str(DEFAULT_AVATAR).unwrap_or_else(|_| json!({}))
}

fn default_avatar_items() -> Value {
    serde_json::from_str(DEFAULT_AVATAR_ITEMS).unwrap_or_else(|_| json!([]))
}

fn starting_tokens() -> i64 {
    std::env::var("RECFLARE_STARTING_TOKENS")
        .or_else(|_| std::env::var("STARTING_TOKENS"))
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(10_000)
}

fn is_spendable(currency: i64) -> bool {
    matches!(currency, 1 | 2 | 100 | 101 | 200)
}

fn parse_body_value(_headers: &HeaderMap, body: &Bytes) -> Value {
    serde_json::from_slice::<Value>(body).unwrap_or(Value::Null)
}

fn parse_fields(headers: &HeaderMap, body: &Bytes) -> Vec<(String, String)> {
    parse_form_like(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        body,
    )
    .unwrap_or_default()
}

fn body_field(headers: &HeaderMap, body: &Bytes, json_keys: &[&str], form_keys: &[&str]) -> String {
    let value = parse_body_value(headers, body);
    if let Some(obj) = value.as_object() {
        for key in json_keys {
            if let Some(v) = obj.get(*key) {
                return match v {
                    Value::String(s) => s.clone(),
                    Value::Null => String::new(),
                    other => other.to_string(),
                };
            }
        }
    }
    let fields = parse_fields(headers, body);
    for key in form_keys {
        if let Some(v) = form_first(&fields, key) {
            return v;
        }
    }
    String::new()
}

async fn auth_id(state: &AppState, headers: &HeaderMap) -> Result<i64, ApiError> {
    let claims = require_claims(state, headers)?;
    claims.account_id().ok_or_else(ApiError::unauthorized)
}

async fn ensure_schema(state: &AppState) -> Result<(), ApiError> {
    let conn = state.db.lock().await;
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS econ_wishlist (
            seq INTEGER PRIMARY KEY AUTOINCREMENT,
            wishlist_item_id TEXT NOT NULL UNIQUE,
            account_id INTEGER NOT NULL,
            purchasable_item_id INTEGER NOT NULL DEFAULT 0,
            custom_avatar_item_id TEXT,
            created_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_econ_wishlist_account ON econ_wishlist(account_id, seq DESC);
        CREATE TABLE IF NOT EXISTS outfit (
            account_id INTEGER NOT NULL,
            set_id INTEGER NOT NULL,
            avatar TEXT NOT NULL,
            PRIMARY KEY (account_id, set_id)
        );
        CREATE TABLE IF NOT EXISTS econ_gifts (
            gift_id INTEGER PRIMARY KEY AUTOINCREMENT,
            account_id INTEGER NOT NULL,
            data TEXT NOT NULL,
            created_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS econ_room_consumables (
            room_id INTEGER NOT NULL,
            consumable_id INTEGER NOT NULL,
            data TEXT NOT NULL,
            PRIMARY KEY (room_id, consumable_id)
        );
        CREATE TABLE IF NOT EXISTS econ_room_currencies (
            room_id INTEGER NOT NULL,
            currency_id INTEGER NOT NULL,
            data TEXT NOT NULL,
            PRIMARY KEY (room_id, currency_id)
        );
        CREATE TABLE IF NOT EXISTS econ_room_balances (
            room_id INTEGER NOT NULL,
            currency_id INTEGER NOT NULL,
            account_id INTEGER NOT NULL,
            balance INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (room_id, currency_id, account_id)
        );
        CREATE TABLE IF NOT EXISTS econ_purchases (
            purchase_id INTEGER PRIMARY KEY AUTOINCREMENT,
            account_id INTEGER NOT NULL,
            item_id TEXT NOT NULL,
            price INTEGER NOT NULL DEFAULT 0,
            currency INTEGER NOT NULL DEFAULT 2,
            created_at INTEGER NOT NULL
        );
        "#,
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Avatar
// ---------------------------------------------------------------------------

async fn avatar_get(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let account = require_account(&state, &headers).await?;
    ok(account.avatar.unwrap_or_else(default_avatar))
}

async fn avatar_set(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> ApiResult {
    let mut account = require_account(&state, &headers).await?;
    let value = parse_body_value(&headers, &body);
    if !value.is_object() {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, ""));
    }
    account.avatar = Some(value.clone());
    save_account(&state, &account).await?;
    ok(value)
}

async fn avatar_by_id(State(state): State<AppState>, Path(id): Path<String>) -> ApiResult {
    let id: i64 = id
        .parse()
        .map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, ""))?;
    let account = load_account(&state, id).await?;
    let avatar = account
        .and_then(|a| a.avatar)
        .unwrap_or_else(default_avatar);
    ok(json!({
        "OutfitSelections": avatar.get("OutfitSelections").cloned().unwrap_or_else(|| json!(default_avatar()["OutfitSelections"])),
        "FaceFeatures": avatar.get("FaceFeatures").cloned().unwrap_or_else(|| json!(default_avatar()["FaceFeatures"])),
        "SkinColor": avatar.get("SkinColor").cloned().unwrap_or_else(|| json!(default_avatar()["SkinColor"])),
        "HairColor": avatar.get("HairColor").cloned().unwrap_or_else(|| json!(default_avatar()["HairColor"])),
    }))
}

async fn default_unlocked() -> ApiResult {
    ok(default_avatar_items())
}

async fn default_base_items() -> ApiResult {
    let value: Value = serde_json::from_str(DEFAULT_BASE_ITEM_JSON).unwrap_or_else(|_| json!([]));
    ok(value)
}

fn to_v4_item(item: &Value) -> Value {
    json!({
        "avatarItemDesc": item.get("AvatarItemDesc").and_then(Value::as_str).unwrap_or(""),
        "avatarItemId": item.get("AvatarItemId").and_then(Value::as_i64).unwrap_or(0),
        "avatarItemType": item.get("AvatarItemType").and_then(Value::as_i64).unwrap_or(0),
        "friendlyName": item.get("FriendlyName").and_then(Value::as_str).unwrap_or(""),
        "isBaseAvatarItem": item.get("IsBaseAvatarItem").and_then(Value::as_bool).unwrap_or(false),
        "rarity": item.get("Rarity").and_then(Value::as_i64).unwrap_or(-1),
        "tagList": item.get("TagList").and_then(Value::as_str).unwrap_or(""),
        "tooltip": item.get("Tooltip").and_then(Value::as_str).unwrap_or(""),
    })
}

async fn avatar_items(State(state): State<AppState>, headers: HeaderMap, uri: Uri) -> ApiResult {
    let id = auth_id(&state, &headers).await?;
    ensure_schema(&state).await?;
    let owned: Vec<Value> = {
        let conn = state.db.lock().await;
        let mut stmt = conn.prepare("SELECT data FROM player_inventory WHERE account_id = ?1 AND item_key LIKE 'avatar:%' ORDER BY rowid")?;
        let rows = stmt.query_map(params![id], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            if let Ok(v) = serde_json::from_str::<Value>(&row?) {
                if let Some(desc) = v.get("AvatarItemDesc").and_then(Value::as_str) {
                    if uri
                        .query()
                        .and_then(|q| query_get(Some(q), "avatarItemDescs"))
                        .is_some_and(|wanted| !wanted.split(',').any(|w| w == desc))
                    {
                        // A requested descriptor list is a filter, but owned items always come first upstream.
                    }
                }
                out.push(to_v4_item(&v));
            }
        }
        out
    };
    let defaults = default_avatar_items();
    let mut out = owned;
    if let Some(items) = defaults.as_array() {
        out.extend(items.iter().map(to_v4_item));
    }
    if let Some(query) = uri.query() {
        let requested: Vec<String> = crate::util::query_pairs(Some(query))
            .into_iter()
            .filter(|(k, _)| {
                k.eq_ignore_ascii_case("avatarItemDesc")
                    || k.eq_ignore_ascii_case("avatarItemDescs")
            })
            .flat_map(|(_, v)| {
                v.split(',')
                    .map(|s| s.trim().to_string())
                    .collect::<Vec<_>>()
            })
            .filter(|s| !s.is_empty())
            .collect();
        if !requested.is_empty() {
            out.retain(|item| {
                item.get("avatarItemDesc")
                    .and_then(Value::as_str)
                    .is_some_and(|d| requested.iter().any(|r| r == d))
            });
        }
    }
    ok(out)
}

async fn avatar_locked_items_bulk() -> ApiResult {
    ok(json!([]))
}

async fn saved_outfits_get(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let id = auth_id(&state, &headers).await?;
    ensure_schema(&state).await?;
    let conn = state.db.lock().await;
    let mut stmt =
        conn.prepare("SELECT avatar FROM outfit WHERE account_id = ?1 ORDER BY set_id")?;
    let rows = stmt.query_map(params![id], |row| row.get::<_, String>(0))?;
    let mut out = Vec::new();
    for row in rows {
        if let Ok(v) = serde_json::from_str::<Value>(&row?) {
            out.push(v);
        }
    }
    ok(out)
}

async fn saved_outfit_set(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
    v4: bool,
) -> ApiResult {
    let id = auth_id(&state, &headers).await?;
    ensure_schema(&state).await?;
    let value = parse_body_value(&headers, &body);
    let Some(obj) = value.as_object() else {
        return Err(ApiError::bad_request("invalid outfit"));
    };
    let Some(slot) = obj
        .get("Slot")
        .and_then(Value::as_i64)
        .or_else(|| obj.get("slot").and_then(Value::as_i64))
    else {
        return Err(ApiError::bad_request("Slot must be an integer"));
    };
    {
        let conn = state.db.lock().await;
        conn.execute(
            "INSERT INTO outfit (account_id, set_id, avatar) VALUES (?1, ?2, ?3)
             ON CONFLICT(account_id, set_id) DO UPDATE SET avatar = excluded.avatar",
            params![id, slot, value.to_string()],
        )?;
    }
    if v4 {
        ok(json!({ "Success": true, "Slot": slot }))
    } else {
        ok(value)
    }
}

async fn saved_v3_set(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> ApiResult {
    saved_outfit_set(State(state), headers, body, false).await
}
async fn saved_v4_set(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> ApiResult {
    saved_outfit_set(State(state), headers, body, true).await
}

// ---------------------------------------------------------------------------
// Gifts and equipment
// ---------------------------------------------------------------------------

async fn gifts_get(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let id = auth_id(&state, &headers).await?;
    ensure_schema(&state).await?;
    let conn = state.db.lock().await;
    let mut stmt =
        conn.prepare("SELECT data FROM econ_gifts WHERE account_id = ?1 ORDER BY gift_id")?;
    let rows = stmt.query_map(params![id], |row| row.get::<_, String>(0))?;
    let mut out = Vec::new();
    for row in rows {
        if let Ok(v) = serde_json::from_str::<Value>(&row?) {
            out.push(v);
        }
    }
    ok(out)
}

async fn gift_consume(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> ApiResult {
    ensure_schema(&state).await?;
    let id = crate::auth::get_bearer_account_id(&state, &headers);
    let gift_id: i64 = body_field(&headers, &body, &["Id", "id"], &["Id", "id"])
        .parse()
        .unwrap_or(0);
    if let Some(id) = id {
        if gift_id != 0 {
            let conn = state.db.lock().await;
            let owner: Option<i64> = conn
                .query_row(
                    "SELECT account_id FROM econ_gifts WHERE gift_id = ?1",
                    params![gift_id],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(owner) = owner {
                if owner != id {
                    return Err(ApiError::forbidden(""));
                }
                conn.execute(
                    "DELETE FROM econ_gifts WHERE gift_id = ?1 AND account_id = ?2",
                    params![gift_id, id],
                )?;
            }
        }
    }
    ok(json!({ "error": "", "success": true, "value": null }))
}

async fn equipment_unlocked(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let id = auth_id(&state, &headers).await?;
    let conn = state.db.lock().await;
    let mut stmt = conn.prepare("SELECT data FROM player_inventory WHERE account_id = ?1 AND item_key LIKE 'equip:%' ORDER BY rowid")?;
    let rows = stmt.query_map(params![id], |row| row.get::<_, String>(0))?;
    let mut out = Vec::new();
    for row in rows {
        if let Ok(v) = serde_json::from_str::<Value>(&row?) {
            out.push(v);
        }
    }
    ok(out)
}

async fn equipment_favorite(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let _ = auth_id(&state, &headers).await?;
    ok(json!({ "Success": true }))
}

// ---------------------------------------------------------------------------
// Currency balance and purchases
// ---------------------------------------------------------------------------

fn ensure_starting_balance(conn: &rusqlite::Connection, account_id: i64) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO player_balances (account_id, currency, balance) VALUES (?1, 2, ?2)",
        params![account_id, starting_tokens()],
    )?;
    Ok(())
}

async fn balance_get(
    State(state): State<AppState>,
    Path(currency): Path<String>,
    headers: HeaderMap,
) -> ApiResult {
    let id = auth_id(&state, &headers).await?;
    let currency: i64 = currency
        .parse()
        .map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, ""))?;
    let amount = if is_spendable(currency) {
        let conn = state.db.lock().await;
        ensure_starting_balance(&conn, id)?;
        conn.query_row(
            "SELECT balance FROM player_balances WHERE account_id = ?1 AND currency = ?2",
            params![id, currency],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
        .unwrap_or(0)
    } else {
        0
    };
    ok(json!([{ "CurrencyType": currency, "Platform": -2, "Balance": amount }]))
}

fn spend_balance_tx(
    conn: &rusqlite::Connection,
    account_id: i64,
    currency: i64,
    amount: i64,
) -> rusqlite::Result<bool> {
    if amount <= 0 {
        return Ok(true);
    }
    ensure_starting_balance(conn, account_id)?;
    let changed = conn.execute(
        "UPDATE player_balances SET balance = balance - ?3 WHERE account_id = ?1 AND currency = ?2 AND balance >= ?3",
        params![account_id, currency, amount],
    )?;
    Ok(changed > 0)
}

fn grant_inventory(
    conn: &rusqlite::Connection,
    account_id: i64,
    item_key: &str,
    data: &Value,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO player_inventory (account_id, item_key, data) VALUES (?1, ?2, ?3)
         ON CONFLICT(account_id, item_key) DO UPDATE SET data = excluded.data",
        params![account_id, item_key, data.to_string()],
    )?;
    Ok(())
}

async fn balance_updates_value(currency: i64, balance: i64) -> Value {
    json!([{ "UpdateResponse": 303, "Data": [{ "CurrencyType": currency, "Balance": balance, "BalanceType": -2 }] }])
}

async fn storefront_get(Path(id): Path<String>) -> ApiResult {
    let id: i64 = id.parse().unwrap_or(0);
    ok(json!({
        "StorefrontId": id,
        "FriendlyName": format!("Storefront {id}"),
        "StoreItems": [],
        "PurchasableItems": [],
        "CurrencyType": 2,
        "Version": 1,
    }))
}

async fn purchasable_items() -> ApiResult {
    ok(json!([]))
}

async fn purchase_infos(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let _ = auth_id(&state, &headers).await?;
    let value = parse_body_value(&headers, &body);
    let ids: Vec<Value> = value
        .get("Ids")
        .or_else(|| value.get("ids"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if ids.is_empty() {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "Ids is required"));
    }
    ok(json!(
        ids.into_iter()
            .map(|id| json!({
                "Id": id,
                "Price": 0,
                "CurrencyType": 2,
                "IsPurchasable": true,
                "Purchasable": true,
            }))
            .collect::<Vec<_>>()
    ))
}

async fn buy_item(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> ApiResult {
    let id = auth_id(&state, &headers).await?;
    ensure_schema(&state).await?;
    let value = parse_body_value(&headers, &body);
    let fields = parse_fields(&headers, &body);
    let item_id = value
        .get("PurchasableItemId")
        .or_else(|| value.get("ItemId"))
        .or_else(|| value.get("Id"))
        .map(Value::to_string)
        .map(|s| s.trim_matches('"').to_string())
        .or_else(|| form_first(&fields, "PurchasableItemId"))
        .or_else(|| form_first(&fields, "ItemId"))
        .unwrap_or_default();
    let price: i64 = value
        .get("Price")
        .and_then(Value::as_i64)
        .or_else(|| form_first(&fields, "Price").and_then(|v| v.parse().ok()))
        .unwrap_or(0)
        .max(0);
    let currency = value
        .get("CurrencyType")
        .and_then(Value::as_i64)
        .unwrap_or(2);
    let balance;
    {
        let conn = state.db.lock().await;
        if is_spendable(currency) && !spend_balance_tx(&conn, id, currency, price)? {
            return ok(json!({ "Success": false, "Error": "Not enough currency.", "Balance": 0 }));
        }
        if !item_id.is_empty() {
            let drop = json!({
                "AvatarItemDesc": format!("local-{item_id}"),
                "AvatarItemId": item_id.parse::<i64>().unwrap_or(0),
                "AvatarItemType": 0,
                "FriendlyName": format!("Item {item_id}"),
                "Tooltip": "",
                "Rarity": -1,
                "TagList": "",
                "IsBaseAvatarItem": false,
            });
            grant_inventory(&conn, id, &format!("avatar:{item_id}"), &drop)?;
            conn.execute(
                "INSERT INTO econ_purchases (account_id, item_id, price, currency, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![id, item_id, price, currency, now_secs()],
            )?;
        }
        balance = conn
            .query_row(
                "SELECT balance FROM player_balances WHERE account_id = ?1 AND currency = ?2",
                params![id, currency],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
            .unwrap_or(0);
    }
    let balance_updates = balance_updates_value(currency, balance).await;
    ok(json!({
        "Success": true,
        "Error": "",
        "PurchasedItems": [],
        "BalanceUpdates": balance_updates,
        "Balance": balance,
        "CurrencyType": currency,
        "BalanceType": -2,
    }))
}

async fn bulk_purchase(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    // The client sends an Items list; buy each line with the same persistence path.
    let _ = auth_id(&state, &headers).await?;
    ensure_schema(&state).await?;
    let value = parse_body_value(&headers, &body);
    let items = value
        .get("Items")
        .or_else(|| value.get("items"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut purchased = Vec::new();
    for (idx, item) in items.iter().enumerate() {
        let item_id = item
            .get("PurchasableItemId")
            .or_else(|| item.get("Id"))
            .or_else(|| item.get("Id"))
            .map(Value::to_string)
            .unwrap_or_else(|| idx.to_string())
            .trim_matches('"')
            .to_string();
        let count = item
            .get("Count")
            .and_then(Value::as_i64)
            .unwrap_or(1)
            .max(1);
        for _ in 0..count {
            purchased.push(json!({ "PurchasableItemId": item_id, "Count": 1 }));
        }
    }
    let id = auth_id(&state, &headers).await?;
    let balance = {
        let conn = state.db.lock().await;
        ensure_starting_balance(&conn, id)?;
        conn.query_row(
            "SELECT balance FROM player_balances WHERE account_id = ?1 AND currency = 2",
            params![id],
            |r| r.get::<_, i64>(0),
        )
        .optional()?
        .unwrap_or(0)
    };
    ok(json!({
        "Success": true,
        "Error": "",
        "PurchasedItems": purchased,
        "BalanceUpdates": balance_updates_value(2, balance).await,
        "Balance": balance,
        "CurrencyType": 2,
        "BalanceType": -2,
    }))
}

async fn buy_invention(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let _ = auth_id(&state, &headers).await?;
    ok(json!({ "Success": true, "Error": "", "Value": null }))
}

// ---------------------------------------------------------------------------
// Wishlist
// ---------------------------------------------------------------------------

fn wishlist_entry(row: (String, i64, i64, Option<String>, String)) -> Value {
    json!({
        "WishlistItemId": row.0,
        "AccountId": row.1,
        "PurchasableItemId": row.2,
        "CustomAvatarItemId": row.3,
        "CreatedAt": row.4,
    })
}

fn wishlist_envelope(value: Value, success: bool, error: Value) -> Value {
    json!({ "Value": value, "Success": success, "Error": error, "error_id": Value::Null })
}

async fn wishlist_list(state: &AppState, account_id: i64) -> ApiResult {
    ensure_schema(state).await?;
    let conn = state.db.lock().await;
    let mut stmt = conn.prepare(
        "SELECT wishlist_item_id, account_id, purchasable_item_id, custom_avatar_item_id, created_at
         FROM econ_wishlist WHERE account_id = ?1 ORDER BY seq DESC",
    )?;
    let rows = stmt.query_map(params![account_id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, String>(4)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(wishlist_entry(row?));
    }
    ok(out)
}

async fn wishlist_get_me(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let caller = auth_id(&state, &headers).await?;
    wishlist_list(&state, caller).await
}

async fn wishlist_get(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(who): Path<String>,
) -> ApiResult {
    let caller = auth_id(&state, &headers).await?;
    let account_id = if who.eq_ignore_ascii_case("me") {
        caller
    } else {
        who.split('?')
            .next()
            .unwrap_or("")
            .parse::<i64>()
            .map_err(|_| ApiError::bad_request("invalid account id"))?
    };
    wishlist_list(&state, account_id).await
}

async fn wishlist_add(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> ApiResult {
    let id = auth_id(&state, &headers).await?;
    ensure_schema(&state).await?;
    let fields = parse_fields(&headers, &body);
    let value = parse_body_value(&headers, &body);
    let obj = value.as_object();
    let get = |json_key: &str, form_key: &str| -> String {
        if let Some(obj) = obj {
            if let Some(v) = obj.get(json_key) {
                return match v {
                    Value::String(s) => s.clone(),
                    Value::Null => String::new(),
                    other => other.to_string(),
                };
            }
        }
        form_first(&fields, form_key).unwrap_or_default()
    };
    let purchasable: i64 = get("PurchasableItemId", "purchasableItemId")
        .trim()
        .parse()
        .unwrap_or(0);
    let custom = get("CustomAvatarItemId", "customAvatarItemId")
        .trim()
        .to_lowercase();
    let custom = if custom.is_empty() {
        None
    } else {
        Some(custom)
    };
    if purchasable == 0 && custom.is_none() {
        return ok(wishlist_envelope(
            Value::Null,
            false,
            json!("A purchasable or custom avatar item is required."),
        ));
    }
    {
        let conn = state.db.lock().await;
        let existing: Option<(String, i64, i64, Option<String>, String)> = conn
            .query_row(
                "SELECT wishlist_item_id, account_id, purchasable_item_id, custom_avatar_item_id, created_at
                 FROM econ_wishlist WHERE account_id = ?1 AND purchasable_item_id = ?2
                 AND COALESCE(custom_avatar_item_id, '') = COALESCE(?3, '') ORDER BY seq DESC LIMIT 1",
                params![id, purchasable, custom],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
            )
            .optional()?;
        if let Some(existing) = existing {
            return ok(wishlist_envelope(
                wishlist_entry(existing),
                true,
                Value::Null,
            ));
        }
        let wishlist_id = uuid::Uuid::new_v4().to_string();
        let created_at = now_iso();
        conn.execute(
            "INSERT INTO econ_wishlist (wishlist_item_id, account_id, purchasable_item_id, custom_avatar_item_id, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![wishlist_id, id, purchasable, custom, created_at],
        )?;
        return ok(wishlist_envelope(
            wishlist_entry((wishlist_id, id, purchasable, custom, created_at)),
            true,
            Value::Null,
        ));
    }
}

async fn wishlist_remove(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let id = auth_id(&state, &headers).await?;
    ensure_schema(&state).await?;
    let fields = parse_fields(&headers, &body);
    let value = parse_body_value(&headers, &body);
    let obj = value.as_object();
    let get = |json_key: &str, form_key: &str| -> String {
        if let Some(obj) = obj {
            if let Some(v) = obj.get(json_key) {
                return match v {
                    Value::String(s) => s.clone(),
                    Value::Null => String::new(),
                    other => other.to_string(),
                };
            }
        }
        form_first(&fields, form_key).unwrap_or_default()
    };
    let purchasable: i64 = get("PurchasableItemId", "purchasableItemId")
        .trim()
        .parse()
        .unwrap_or(0);
    let custom = get("CustomAvatarItemId", "customAvatarItemId")
        .trim()
        .to_lowercase();
    let custom = if custom.is_empty() {
        None
    } else {
        Some(custom)
    };
    let conn = state.db.lock().await;
    let existing: Option<(String, i64, i64, Option<String>, String)> = conn
        .query_row(
            "SELECT wishlist_item_id, account_id, purchasable_item_id, custom_avatar_item_id, created_at
             FROM econ_wishlist WHERE account_id = ?1 AND purchasable_item_id = ?2
             AND COALESCE(custom_avatar_item_id, '') = COALESCE(?3, '') ORDER BY seq DESC LIMIT 1",
            params![id, purchasable, custom],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
        )
        .optional()?;
    if let Some(entry) = &existing {
        conn.execute(
            "DELETE FROM econ_wishlist WHERE wishlist_item_id = ?1",
            params![entry.0],
        )?;
    }
    ok(wishlist_envelope(
        existing.map(wishlist_entry).unwrap_or(Value::Null),
        true,
        Value::Null,
    ))
}

async fn wishlist_ison_bulk(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let _ = auth_id(&state, &headers).await?;
    let value = parse_body_value(&headers, &body);
    let fields = parse_fields(&headers, &body);
    // The client sends repeated `accountIds` (or one comma-separated value). JSON is
    // accepted too, either as a bare list or under an ids field.
    let mut accounts: Vec<i64> = Vec::new();
    for v in crate::util::form_all(&fields, "accountIds") {
        for part in v.split(',') {
            if let Ok(id) = part.trim().parse::<i64>() {
                accounts.push(id);
            }
        }
    }
    if accounts.is_empty() {
        accounts = if let Some(arr) = value.as_array() {
            arr.iter().filter_map(Value::as_i64).collect()
        } else {
            value
                .get("AccountIds")
                .or_else(|| value.get("accountIds"))
                .or_else(|| value.get("Ids"))
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(Value::as_i64).collect())
                .unwrap_or_default()
        };
    }
    let purchasable: i64 = body_field(
        &headers,
        &body,
        &["PurchasableItemId", "purchasableItemId"],
        &["purchasableItemId"],
    )
    .trim()
    .parse()
    .unwrap_or(0);
    let custom = body_field(
        &headers,
        &body,
        &["CustomAvatarItemId", "customAvatarItemId"],
        &["customAvatarItemId"],
    )
    .trim()
    .to_lowercase();
    let has_item = purchasable != 0 || !custom.is_empty();
    ensure_schema(&state).await?;
    let conn = state.db.lock().await;
    let mut out = Vec::new();
    for account_id in accounts {
        let exists: bool = has_item && conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM econ_wishlist WHERE account_id = ?1 AND purchasable_item_id = ?2
             AND COALESCE(custom_avatar_item_id, '') = ?3)",
            params![account_id, purchasable, custom],
            |row| row.get(0),
        )?;
        out.push(exists);
    }
    ok(out)
}

// ---------------------------------------------------------------------------
// Objectives, checklist, challenges, consumables, keys
// ---------------------------------------------------------------------------

async fn my_progress() -> ApiResult {
    let value: Value = serde_json::from_str(MY_PROGRESS_JSON).unwrap_or_else(|_| json!({}));
    ok(value)
}

async fn update_objective(headers: HeaderMap, body: Bytes) -> ApiResult {
    let value = parse_body_value(&headers, &body);
    let group = match value.get("Group") {
        Some(Value::String(s)) => s.parse::<i64>().unwrap_or(0),
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
        _ => 0,
    };
    ok(json!({ "group": group, "isCompleted": false, "clearedAt": now_iso() }))
}

async fn cleargroup(headers: HeaderMap, body: Bytes) -> ApiResult {
    // 2026 client expects a single ObjectiveGroupProgress, not an array.
    let value = parse_body_value(&headers, &body);
    let group = match value.get("Group").or_else(|| value.get("group")) {
        Some(Value::Number(number)) => number.as_i64().unwrap_or(0),
        Some(Value::String(text)) => text.parse::<i64>().unwrap_or(0),
        _ => 0,
    };
    ok(json!({
        "Group": group,
        "IsCompleted": true,
        "ClearedAt": now_iso()
    }))
}

async fn checklist_current(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let _ = auth_id(&state, &headers).await?;
    ok(default_checklist())
}

async fn checklist_complete(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let _ = auth_id(&state, &headers).await?;
    ok(json!({
        "BalanceUpdates": [{ "UpdateResponse": 303, "Data": [] }],
        "Balance": 0,
        "CurrencyType": 2,
        "BalanceType": -2,
    }))
}

async fn challenge_current() -> ApiResult {
    let value: Value = serde_json::from_str(WEEKLY_CHALLENGE_JSON).unwrap_or_else(|_| json!({}));
    ok(value)
}

async fn challenge_progress() -> ApiResult {
    ok(json!({ "success": true }))
}

async fn game_rewards_pending() -> ApiResult {
    ok(json!([]))
}

async fn game_rewards_request(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let _ = auth_id(&state, &headers).await?;
    ok(json!({ "Success": true, "Results": [] }))
}

async fn consumables_all() -> ApiResult {
    let value: Value = serde_json::from_str(CONSUMABLES_JSON).unwrap_or_else(|_| json!([]));
    ok(value)
}

async fn consumables_unlocked(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let id = auth_id(&state, &headers).await?;
    let conn = state.db.lock().await;
    let mut stmt = conn.prepare("SELECT data FROM player_inventory WHERE account_id = ?1 AND item_key LIKE 'consumable:%' ORDER BY rowid")?;
    let rows = stmt.query_map(params![id], |row| row.get::<_, String>(0))?;
    let mut out = Vec::new();
    for row in rows {
        if let Ok(v) = serde_json::from_str::<Value>(&row?) {
            out.push(v);
        }
    }
    ok(out)
}

async fn consumables_resolve() -> ApiResult {
    ok(json!([]))
}

async fn consumables_consume(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let id = auth_id(&state, &headers).await?;
    let item_desc = body_field(
        &headers,
        &body,
        &["ConsumableItemDesc", "consumableItemDesc"],
        &["ConsumableItemDesc", "consumableItemDesc"],
    );
    let key = format!("consumable:{item_desc}");
    let conn = state.db.lock().await;
    let existing: Option<String> = conn
        .query_row(
            "SELECT data FROM player_inventory WHERE account_id = ?1 AND item_key = ?2",
            params![id, key],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(existing) = existing {
        if let Ok(mut v) = serde_json::from_str::<Value>(&existing) {
            let count = v.get("Count").and_then(Value::as_i64).unwrap_or(1);
            if count <= 1 {
                conn.execute(
                    "DELETE FROM player_inventory WHERE account_id = ?1 AND item_key = ?2",
                    params![id, key],
                )?;
            } else if let Some(obj) = v.as_object_mut() {
                obj.insert("Count".into(), json!(count - 1));
                conn.execute(
                    "UPDATE player_inventory SET data = ?3 WHERE account_id = ?1 AND item_key = ?2",
                    params![id, key, v.to_string()],
                )?;
            }
        }
    }
    ok(json!([]))
}

async fn consumables_update_active() -> ApiResult {
    Ok(StatusCode::OK.into_response())
}

async fn roomkeys_mine(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let id = auth_id(&state, &headers).await?;
    let conn = state.db.lock().await;
    let mut stmt = conn.prepare("SELECT data FROM player_inventory WHERE account_id = ?1 AND item_key LIKE 'roomkey:%' ORDER BY rowid")?;
    let rows = stmt.query_map(params![id], |row| row.get::<_, String>(0))?;
    let mut out = Vec::new();
    for row in rows {
        if let Ok(v) = serde_json::from_str::<Value>(&row?) {
            out.push(v);
        }
    }
    ok(out)
}

async fn key_stub_array() -> ApiResult {
    ok(json!([]))
}
async fn key_stub_true() -> ApiResult {
    ok(json!(true))
}
async fn key_stub_envelope() -> ApiResult {
    ok(json!({ "Success": true, "Error": "", "Value": null }))
}

// ---------------------------------------------------------------------------
// Room-scoped economy
// ---------------------------------------------------------------------------

async fn room_list_consumables(
    State(state): State<AppState>,
    Path(room_id): Path<String>,
) -> ApiResult {
    let room_id: i64 = room_id.parse().unwrap_or(0);
    ensure_schema(&state).await?;
    let conn = state.db.lock().await;
    let mut stmt = conn.prepare(
        "SELECT data FROM econ_room_consumables WHERE room_id = ?1 ORDER BY consumable_id",
    )?;
    let rows = stmt.query_map(params![room_id], |row| row.get::<_, String>(0))?;
    let mut out = Vec::new();
    for row in rows {
        if let Ok(v) = serde_json::from_str::<Value>(&row?) {
            out.push(v);
        }
    }
    ok(out)
}

async fn room_put_consumable(
    State(state): State<AppState>,
    Path(extra): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let _ = auth_id(&state, &headers).await?;
    ensure_schema(&state).await?;
    if path_is_update(&extra) {
        return room_put_consumable_impl(State(state), headers, body).await;
    }
    let _: i64 = extra.parse().unwrap_or(0);
    room_put_consumable_impl(State(state), headers, body).await
}

fn path_is_update(path: &str) -> bool {
    // `PUT /api/roomconsumables/v1/roomConsumable` has no extra path segment; axum routes
    // that separately, so this helper is only a placeholder for shared code.
    path.starts_with("item-")
}

async fn room_put_consumable_impl(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let _ = auth_id(&state, &headers).await?;
    ensure_schema(&state).await?;
    let value = parse_body_value(&headers, &body);
    let room_id = value.get("RoomId").and_then(Value::as_i64).unwrap_or(0);
    let consumable_id = value
        .get("ConsumableItemId")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if room_id == 0 || consumable_id == 0 {
        return Err(ApiError::bad_request(
            "RoomId and ConsumableItemId are required",
        ));
    }
    {
        let conn = state.db.lock().await;
        conn.execute(
            "INSERT INTO econ_room_consumables (room_id, consumable_id, data) VALUES (?1, ?2, ?3)
             ON CONFLICT(room_id, consumable_id) DO UPDATE SET data = excluded.data",
            params![room_id, consumable_id, value.to_string()],
        )?;
    }
    ok(value)
}

async fn room_delete_consumable(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> ApiResult {
    let _ = auth_id(&state, &headers).await?;
    ensure_schema(&state).await?;
    let id: i64 = id.parse().unwrap_or(0);
    let conn = state.db.lock().await;
    let existing: Option<String> = conn
        .query_row(
            "SELECT data FROM econ_room_consumables WHERE consumable_id = ?1 LIMIT 1",
            params![id],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(data) = &existing {
        conn.execute(
            "DELETE FROM econ_room_consumables WHERE consumable_id = ?1",
            params![id],
        )?;
        let v = serde_json::from_str::<Value>(data).unwrap_or(Value::Null);
        return ok(json!({ "Status": 0, "Consumable": v }));
    }
    ok(json!({ "Status": 0, "Consumable": null }))
}

async fn room_consumable_award_bulk(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> ApiResult {
    let _ = auth_id(&state, &headers).await?;
    ok(json!({ "Success": true, "Results": [] }))
}

async fn room_consumable_consume(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let _ = auth_id(&state, &headers).await?;
    ok(json!({ "Success": true }))
}

async fn room_consumable_misc() -> ApiResult {
    ok(json!(false))
}

async fn room_list_currencies(State(state): State<AppState>, uri: Uri) -> ApiResult {
    ensure_schema(&state).await?;
    let room_id: i64 = query_get(uri.query(), "roomId")
        .or_else(|| query_get(uri.query(), "room_id"))
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    if room_id == 0 {
        return ok(json!([]));
    }
    let conn = state.db.lock().await;
    let mut stmt = conn
        .prepare("SELECT data FROM econ_room_currencies WHERE room_id = ?1 ORDER BY currency_id")?;
    let rows = stmt.query_map(params![room_id], |row| row.get::<_, String>(0))?;
    let mut out = Vec::new();
    for row in rows {
        if let Ok(v) = serde_json::from_str::<Value>(&row?) {
            out.push(v);
        }
    }
    ok(out)
}

async fn room_create_currency(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let _ = auth_id(&state, &headers).await?;
    ensure_schema(&state).await?;
    let mut value = parse_body_value(&headers, &body);
    let Some(obj) = value.as_object_mut() else {
        return Err(ApiError::bad_request("invalid currency"));
    };
    let room_id = obj.get("RoomId").and_then(Value::as_i64).unwrap_or(0);
    let currency_id = obj
        .get("RoomCurrencyId")
        .and_then(Value::as_i64)
        .unwrap_or_else(|| now_secs() % 1_000_000);
    obj.entry("RoomCurrencyId").or_insert(json!(currency_id));
    obj.entry("RoomId").or_insert(json!(room_id));
    obj.entry("IsActive").or_insert(json!(true));
    {
        let conn = state.db.lock().await;
        conn.execute(
            "INSERT INTO econ_room_currencies (room_id, currency_id, data) VALUES (?1, ?2, ?3)
             ON CONFLICT(room_id, currency_id) DO UPDATE SET data = excluded.data",
            params![room_id, currency_id, value.to_string()],
        )?;
    }
    ok(value)
}

async fn room_update_currency(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    room_create_currency(State(state), headers, body).await
}

async fn room_all_balances(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let _ = auth_id(&state, &headers).await?;
    ok(json!([]))
}

async fn room_balance(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let _ = auth_id(&state, &headers).await?;
    ok(json!(0))
}

async fn room_award_currency(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let _ = auth_id(&state, &headers).await?;
    ok(json!({ "Success": true, "Results": [] }))
}

async fn room_purchase_currency(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let _ = auth_id(&state, &headers).await?;
    ok(json!({ "Success": true }))
}

async fn room_offer_currencies() -> ApiResult {
    ok(json!([]))
}

async fn room_currency_delete_offer(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> ApiResult {
    let _ = auth_id(&state, &headers).await?;
    ok(json!({ "Success": true }))
}

async fn empty_array() -> ApiResult {
    ok(json!([]))
}

async fn empty_object() -> ApiResult {
    ok(json!({}))
}

async fn true_value() -> ApiResult {
    ok(json!(true))
}

async fn zero_value() -> ApiResult {
    ok(json!(0))
}

async fn room_econ_config(Path(room_id): Path<String>) -> ApiResult {
    let room_id: i64 = room_id.parse().unwrap_or(0);
    ok(json!({
        "RoomId": room_id,
        "IsSortingTabsDisabled": true,
        "IsBuyingTabsDisabled": false,
        "IsGiftingTabsDisabled": false,
    }))
}

async fn room_giftdrop_shops(Path(_room): Path<String>) -> ApiResult {
    ok(json!([]))
}

async fn room_inventory_items(Path(_room): Path<String>) -> ApiResult {
    ok(json!([]))
}
async fn room_inventory_item_create(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let _ = auth_id(&state, &headers).await?;
    let value = parse_body_value(&headers, &body);
    ok(json!({ "Success": true, "Error": "", "Value": value }))
}
async fn room_inventory_item_update(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    room_inventory_item_create(State(state), headers, body).await
}
async fn room_inventory_item_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> ApiResult {
    let _ = auth_id(&state, &headers).await?;
    ok(json!({ "Success": true, "Error": "" }))
}
async fn room_inventory_award(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let _ = auth_id(&state, &headers).await?;
    ok(json!({ "Success": true, "Results": [] }))
}
async fn room_offers(Path(_room): Path<String>, uri: Uri) -> ApiResult {
    let _ = uri;
    ok(json!([]))
}
async fn room_offer_create(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let _ = auth_id(&state, &headers).await?;
    let value = parse_body_value(&headers, &body);
    ok(json!({ "Success": true, "Error": "", "Value": value }))
}
async fn room_offer_update(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    room_offer_create(State(state), headers, body).await
}
async fn room_offer_delete(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let _ = auth_id(&state, &headers).await?;
    ok(json!({ "Success": true, "Error": "" }))
}
async fn room_offer_purchase(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let _ = auth_id(&state, &headers).await?;
    ok(json!({ "Success": true, "Error": "", "Value": null }))
}
async fn room_offer_purchase_counts() -> ApiResult {
    ok(json!({ "Success": true, "Value": [] }))
}
async fn room_offer_recent() -> ApiResult {
    ok(json!({ "Success": true, "Value": [] }))
}
async fn ugc_room_items(Path(_room): Path<String>) -> ApiResult {
    ok(json!([]))
}
async fn ugc_bulk(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> ApiResult {
    let _ = auth_id(&state, &headers).await?;
    let value = parse_body_value(&headers, &body);
    let room_id = value.get("RoomId").and_then(Value::as_i64).unwrap_or(0);
    ok(json!({ "Result": [], "RoomId": room_id }))
}
async fn paintball_battle_pass() -> ApiResult {
    ok(json!({ "SeasonId": 1, "IsActive": false, "Tiers": [] }))
}
async fn timed_currency_grant(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let _ = auth_id(&state, &headers).await?;
    ok(json!({ "Success": true, "Grant": null }))
}
async fn distance_track() -> ApiResult {
    Ok(StatusCode::OK.into_response())
}
async fn ad_carousel() -> ApiResult {
    ok(json!([]))
}
async fn subscription_season() -> ApiResult {
    // 2026 builds decode an object; older builds expect []. The game builds here are
    // 2025/2026, so serve the empty season object upstream uses for 2026.
    ok(json!({
        "SubscriptionSeasonId": "00000000-0000-0000-0000-000000000000",
        "Name": "",
        "ImageName": "",
        "StartAt": "0001-01-01T00:00:00Z",
        "NextSeasonStart": null,
        "Milestones": []
    }))
}
async fn campus_card_signup() -> ApiResult {
    ok(json!({ "HasClaimed": false, "IsSubscribed": false }))
}
async fn campus_card_update() -> ApiResult {
    // Bare SubscriptionInfoDTO. `{}` is read as null by the 2026 client and fails the
    // boot sequence. Auth is optional upstream: an anonymous caller is not subscribed.
    ok(json!({
        "Subscription": null,
        "PlatformAccountSubscribedPlayerId": null
    }))
}
async fn time_limited_events() -> ApiResult {
    ok(json!([]))
}
async fn time_limited_event(Path(id): Path<String>) -> ApiResult {
    // Bare 7-key TimeLimitedEventDTO. `null` is rejected by the 2026 client. Keep the
    // event inactive so the TLA recipes feature does not request extra sub-routes.
    let (event_id, replication_id) = match id.parse::<i64>() {
        Ok(event_id) => (event_id, "cbe9582c-6314-4ba3-ad0e-57d220b79aff".to_string()),
        Err(_) => (1, id.to_ascii_lowercase()),
    };
    ok(json!({
        "TimeLimitedEventId": event_id,
        "ReplicationId": replication_id,
        "Name": "Recipes",
        "StartTime": "2025-01-01T00:00:00Z",
        "EndTime": "2025-01-02T00:00:00Z",
        "ConfigJson": "{\"CurrencyGrant\":null,\"XpSinks\":[],\"TeamConfig\":null}",
        "Metadata": null
    }))
}
async fn makerai_trial() -> ApiResult {
    ok(json!({ "IsEligible": false }))
}
async fn referral_progress() -> ApiResult {
    ok(json!({ "Progress": 0, "Goal": 0 }))
}
async fn influencers_list() -> ApiResult {
    ok(json!([]))
}
async fn influencer_me() -> ApiResult {
    ok(json!(null))
}
async fn influencer_action() -> ApiResult {
    ok(json!({ "Success": true }))
}
async fn openapi() -> ApiResult {
    ok(json!({
        "openapi": "3.1.0",
        "info": { "title": "recflare econ (Rust)", "version": env!("CARGO_PKG_VERSION") },
        "paths": {}
    }))
}

pub fn router() -> Router<AppState> {
    Router::new()
        // Avatar
        .route("/api/avatar/v1/defaultunlocked", get(default_unlocked))
        .route(
            "/api/avatar/v1/defaultbaseavataritems",
            get(default_base_items),
        )
        .route(
            "/api/avatar/v1/lockeditems/bulk",
            post(avatar_locked_items_bulk),
        )
        .route("/api/avatar/v4/items", get(avatar_items))
        .route(
            "/econ/customAvatarItems/v1/owned",
            get(custom_avatar_items_owned),
        )
        .route(
            "/econ/customAvatarItems/v1/ownedby/{account_id}",
            get(custom_avatar_items_ownedby),
        )
        .route(
            "/circuitsRoomRewards/grantRoomBadge",
            post(grant_room_badge),
        )
        .route("/api/timeLimitedEvents", get(time_limited_events))
        .route("/api/timeLimitedEvents/{id}", get(time_limited_event))
        .route("/api/avatar/v2", get(avatar_get))
        .route("/api/avatar/v2/set", post(avatar_set))
        .route("/api/avatar/v2/gifts", get(gifts_get))
        .route("/api/avatar/v2/gifts/consume", post(gift_consume))
        .route("/api/avatar/v2/{id}", get(avatar_by_id))
        .route("/api/avatar/v3/saved", get(saved_outfits_get))
        .route("/api/avatar/v3/saved/set", post(saved_v3_set))
        .route("/api/avatar/v4/saved/set", post(saved_v4_set))
        // Equipment
        .route("/api/equipment/v2/getUnlocked", get(equipment_unlocked))
        .route("/api/equipment/v2/favorite", put(equipment_favorite))
        // Balance / storefront
        .route("/api/storefronts/v4/balance/{currency}", get(balance_get))
        .route(
            "/api/storefronts/v3/giftdropstore/{id}",
            get(storefront_get),
        )
        .route(
            "/api/storefronts/v1/purchasableitems",
            post(purchasable_items).get(purchasable_items),
        )
        .route("/api/storefronts/v2/buyItem", post(buy_item))
        .route("/api/storefronts/v2/buyInvention", post(buy_invention))
        .route("/api/storefronts/v3/buyInvention", post(buy_invention))
        .route(
            "/api/storefronts/v1/trialInvention/duration",
            get(zero_value),
        )
        .route("/api/storefronts/v1/adcarouselitems", get(ad_carousel))
        .route("/api/storefronts/v1/buyRoomKey", get(key_stub_array))
        .route(
            "/api/storefronts/v1/PurchaseRoomKeyWithCurrency",
            post(key_stub_envelope),
        )
        .route("/api/items/purchaseInfos", post(purchase_infos))
        .route("/api/items/bulkpurchase", post(bulk_purchase))
        // Wishlist
        .route("/api/itemWishlists/v1/wishlist/me", get(wishlist_get_me))
        .route("/api/itemWishlists/v1/wishlist/{who}", get(wishlist_get))
        .route("/api/itemWishlists/v1/wishlist/add", post(wishlist_add))
        .route(
            "/api/itemWishlists/v1/wishlist/remove",
            post(wishlist_remove),
        )
        .route(
            "/api/itemWishlists/v1/isonwishlist/bulk",
            post(wishlist_ison_bulk),
        )
        .route(
            "/api/purchasePromotions/v2/promotion",
            get(empty_value_null),
        )
        // Objectives / challenges / checklist
        .route("/api/objectives/v1/myprogress", get(my_progress))
        .route("/api/objectives/v1/updateobjective", post(update_objective))
        .route(
            "/api/objectives/v1/cleargroup",
            get(cleargroup).post(cleargroup),
        )
        .route("/api/checklist/v1/current", get(checklist_current))
        .route("/api/checklist/v2/current", get(checklist_current))
        .route("/api/checklist/v1/complete", post(checklist_complete))
        .route("/api/checklist/v2/complete", post(checklist_complete))
        .route("/api/challenge/v2/getCurrent", get(challenge_current))
        .route("/api/challenge/v2/updateProgress", post(challenge_progress))
        .route("/api/gamerewards/v1/pending", get(game_rewards_pending))
        .route("/api/gamerewards/v1/request", post(game_rewards_request))
        // Consumables
        .route("/api/consumables/v1/all", get(consumables_all))
        .route("/api/consumables/v1/query/bulk", post(consumables_resolve))
        .route("/api/consumables/v2/getUnlocked", get(consumables_unlocked))
        .route("/api/consumables/v1/consume", post(consumables_consume))
        .route(
            "/api/consumables/v1/updateActive",
            post(consumables_update_active),
        )
        // Room keys
        .route("/api/roomkeys/v1/mine", get(roomkeys_mine))
        .route("/api/roomkeys/v1/room", get(key_stub_array))
        .route("/api/roomkeys/v1/purchased/{id}", get(key_stub_array))
        .route("/api/roomkeys/v1/owns/bulk", post(key_stub_array))
        .route("/api/roomkeys/v1/awardbulk", post(key_stub_array))
        .route("/api/roomkeys/v1/create", post(key_stub_envelope))
        .route("/api/roomkeys/v1/delete/{id}", delete(key_stub_envelope))
        .route("/api/roomkeys/v1/updateAll", put(key_stub_envelope))
        // Room-scoped consumables
        .route(
            "/api/roomconsumables/v1/roomConsumable/room/{room_id}",
            get(room_list_consumables),
        )
        .route(
            "/api/roomconsumables/v1/roomConsumable/room/{room_id}/me",
            get(room_consumable_misc),
        )
        .route(
            "/api/roomconsumables/v1/roomConsumable",
            put(room_put_consumable_impl),
        )
        .route(
            "/api/roomconsumables/v1/roomConsumable/awardBulk",
            post(room_consumable_award_bulk),
        )
        .route(
            "/api/roomconsumables/v1/roomConsumable/{id}/isOwned",
            get(room_consumable_misc),
        )
        .route(
            "/api/roomconsumables/v1/roomConsumable/{id}/consume",
            put(room_consumable_consume),
        )
        .route(
            "/api/roomconsumables/v1/roomConsumable/{id}",
            delete(room_delete_consumable),
        )
        // Room-scoped currencies
        .route(
            "/api/roomcurrencies/v1/currencies",
            get(room_list_currencies),
        )
        .route(
            "/api/roomcurrencies/v1/getAllBalances",
            get(room_all_balances),
        )
        .route("/api/roomcurrencies/v1/getBalance", get(room_balance))
        .route(
            "/api/roomcurrencies/v1/createCurrency",
            post(room_create_currency),
        )
        .route(
            "/api/roomcurrencies/v1/updateCurrency",
            post(room_update_currency),
        )
        .route(
            "/api/roomcurrencies/v1/awardCurrency/bulk",
            post(room_award_currency),
        )
        .route(
            "/api/roomcurrencies/v1/createPurchaseOffer",
            post(room_create_currency),
        )
        .route(
            "/api/roomcurrencies/v1/deletePurchaseOffer",
            post(room_currency_delete_offer),
        )
        .route(
            "/api/roomcurrencies/v1/getPurchaseOffersBatch",
            get(empty_array),
        )
        .route(
            "/api/roomCurrencies/v2/purchase",
            post(room_purchase_currency),
        )
        .route(
            "/api/roomEarningsDistributions/v1/earningsDistribution/{room_id}",
            get(room_currency_delete_offer_get),
        )
        .route(
            "/api/roomEarningsDistributions/v1/earningsDistribution",
            post(room_currency_delete_offer),
        )
        // Room inventory / offers / UGC
        .route(
            "/econ/roomInventory/room/{room_id}",
            get(room_inventory_items).post(room_inventory_item_create),
        )
        .route(
            "/econ/roomInventory/room/{room_id}/player",
            get(room_inventory_items),
        )
        .route("/econ/roomInventory/v2/award", post(room_inventory_award))
        .route(
            "/econ/roomInventory/items/{room_id}/{origin_id}",
            put(room_inventory_item_update).delete(room_inventory_item_delete),
        )
        .route(
            "/econ/roomInventoryItemTags/room/{room_id}",
            get(empty_array),
        )
        .route(
            "/econ/roomOffer/room/{room_id}",
            get(room_offers).post(room_offer_create),
        )
        .route(
            "/econ/roomOffer/room/{room_id}/purchaseCounts",
            get(room_offer_purchase_counts),
        )
        .route(
            "/econ/roomOffer/room/{room_id}/recentPurchases",
            get(room_offer_recent),
        )
        .route(
            "/econ/roomOffer/{room_id}/{origin_id}",
            put(room_offer_update).delete(room_offer_delete),
        )
        .route(
            "/econ/roomOffer/{room_id}/{origin_id}/purchase",
            post(room_offer_purchase),
        )
        .route(
            "/econ/roomGiftDropShops/room/{room_id}",
            get(room_giftdrop_shops),
        )
        .route("/econ/roomEconConfig/{room_id}", get(room_econ_config))
        .route(
            "/api/ugcPurchasables/v1/items/room/{room_id}",
            get(ugc_room_items),
        )
        .route("/api/ugcPurchasables/v1/items/bulk", post(ugc_bulk))
        // Stubs that answer static shapes the client expects
        .route("/paintball-battle-pass/config", get(paintball_battle_pass))
        .route(
            "/api/timedCurrencyGrants/update",
            post(timed_currency_grant),
        )
        .route(
            "/api/distanceMovedRewardTracks/distance",
            post(distance_track),
        )
        .route("/api/CampusCard/v1/SignUpBonus", get(campus_card_signup))
        .route(
            "/api/CampusCard/v1/UpdateAndGetSubscription",
            post(campus_card_update),
        )
        .route(
            "/api/subscriptionseasons/v1/seasons/current",
            get(subscription_season),
        )
        .route("/api/makerai/checkfreetrialeligibility", get(makerai_trial))
        .route(
            "/api/incentivizedreferrals/progress",
            get(referral_progress),
        )
        .route(
            "/api/influencerpartnerprogram/influencers",
            get(influencers_list),
        )
        .route(
            "/api/influencerpartnerprogram/influencer",
            get(influencer_me),
        )
        .route(
            "/api/influencerpartnerprogram/myinfluencer",
            get(influencer_me),
        )
        .route(
            "/api/influencerpartnerprogram/support",
            post(influencer_action),
        )
        .route(
            "/api/influencerpartnerprogram/remove",
            post(influencer_action),
        )
        .route("/openapi.json", get(openapi))
        .fallback(econ_not_found)
}

async fn room_currency_delete_offer_get(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> ApiResult {
    let _ = auth_id(&state, &headers).await?;
    ok(json!({ "RoomId": 0, "Distribution": [] }))
}

async fn empty_value_null() -> ApiResult {
    ok(Value::Null)
}

async fn custom_avatar_items_owned(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
) -> ApiResult {
    let id = auth_id(&state, &headers).await?;
    let conn = state.db.lock().await;
    crate::services::avatar_items::ensure_schema_sync(&conn).map_err(ApiError::from)?;
    let owned =
        crate::services::avatar_items::owned_items_sync(&conn, id).map_err(ApiError::from)?;
    let quest = query_get(uri.query(), "unityAssetTarget").as_deref() == Some("2");
    let results: Vec<Value> = owned
        .into_iter()
        .map(|item| {
            if quest {
                crate::services::avatar_items::quest_item_sync(item)
            } else {
                item
            }
        })
        .collect();
    let total = results.len();
    ok(json!({ "Results": results, "TotalResults": total }))
}

async fn custom_avatar_items_ownedby(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(account_id): Path<i64>,
    uri: Uri,
) -> ApiResult {
    let viewer = auth_id(&state, &headers).await?;
    let conn = state.db.lock().await;
    crate::services::avatar_items::ensure_schema_sync(&conn).map_err(ApiError::from)?;
    let owned = crate::services::avatar_items::owned_items_sync(&conn, account_id)
        .map_err(ApiError::from)?;
    let outfit_types: Vec<i64> = crate::util::query_pairs(uri.query())
        .into_iter()
        .filter(|(k, _)| {
            k.eq_ignore_ascii_case("outfitType") || k.eq_ignore_ascii_case("outfitTypes")
        })
        .flat_map(|(_, v)| {
            v.split(',')
                .filter_map(|s| s.trim().parse::<i64>().ok())
                .collect::<Vec<_>>()
        })
        .collect();
    let mut filtered: Vec<Value> = owned
        .into_iter()
        .filter(|item| {
            let accessibility = item
                .get("Accessibility")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            if viewer != account_id && accessibility == 0 {
                return false;
            }
            let outfit = item.get("OutfitType").and_then(Value::as_i64).unwrap_or(0);
            outfit_types.is_empty() || outfit_types.contains(&outfit)
        })
        .collect();
    let total = filtered.len();
    let skip = query_get(uri.query(), "skip")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    let take = query_get(uri.query(), "take")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(100)
        .clamp(1, 1000);
    filtered = filtered.into_iter().skip(skip).take(take).collect();
    let quest = query_get(uri.query(), "unityAssetTarget").as_deref() == Some("2");
    if quest {
        filtered = filtered
            .into_iter()
            .map(crate::services::avatar_items::quest_item_sync)
            .collect();
    }
    ok(json!({ "Results": filtered, "TotalResults": total }))
}

async fn grant_room_badge(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let _ = auth_id(&state, &headers).await?;
    let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let failed = |message: &str| json!({ "ResponseCode": 2, "ErrorMessage": message });
    let target = parsed.get("TargetAccountId").and_then(Value::as_i64);
    let item_id = parsed
        .get("BadgeCustomAvatarItemId")
        .and_then(Value::as_str);
    let (Some(target), Some(item_id)) = (target, item_id) else {
        return ok(failed("Badge grant is not valid."));
    };
    let conn = state.db.lock().await;
    crate::services::avatar_items::ensure_schema_sync(&conn).map_err(ApiError::from)?;
    let Some(item) = crate::services::avatar_items::get_item_pub_sync(&conn, item_id) else {
        return ok(failed("Badge not found."));
    };
    let badge = item.get("OutfitType").and_then(Value::as_i64) == Some(1000);
    let published = item
        .get("Accessibility")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        != 0;
    if !badge || !published {
        return ok(failed("Badge not found."));
    }
    let granted = crate::services::avatar_items::grant_item_sync(
        &conn,
        target,
        &crate::services::avatar_items::get_item_pub_sync(&conn, item_id)
            .and_then(|v| {
                v.get("CustomAvatarItemId")
                    .and_then(Value::as_str)
                    .map(String::from)
            })
            .unwrap_or_else(|| item_id.to_string()),
    )
    .unwrap_or(false);
    ok(json!({
        "ResponseCode": if granted { 0 } else { 1 },
        "ErrorMessage": Value::Null
    }))
}

async fn econ_not_found() -> ApiError {
    ApiError::not_found("not_found")
}
