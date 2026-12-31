use rusqlite::{Connection, params};

use crate::state::anyhow_lite::{Error, Result};

/// Create the local SQLite schema. It follows the upstream JSON-blob style for accounts,
/// rooms, and presence, while keeping auth bookkeeping in small relational tables.
pub fn init(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
        PRAGMA journal_mode = WAL;
        PRAGMA foreign_keys = ON;

        CREATE TABLE IF NOT EXISTS accounts (
            account_id INTEGER PRIMARY KEY,
            data TEXT NOT NULL
        );
        CREATE UNIQUE INDEX IF NOT EXISTS idx_accounts_username
            ON accounts (lower(json_extract(data, '$.username')));
        CREATE UNIQUE INDEX IF NOT EXISTS idx_accounts_email
            ON accounts (lower(json_extract(data, '$.email')))
            WHERE json_extract(data, '$.email') IS NOT NULL AND json_extract(data, '$.email') != '';

        CREATE TABLE IF NOT EXISTS refresh_tokens (
            token_hash TEXT PRIMARY KEY,
            account_id INTEGER NOT NULL,
            created_at INTEGER NOT NULL,
            expires_at INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_refresh_account ON refresh_tokens(account_id);

        CREATE TABLE IF NOT EXISTS platform_accounts (
            platform INTEGER NOT NULL,
            platform_id TEXT NOT NULL,
            account_id INTEGER NOT NULL,
            created_at INTEGER NOT NULL,
            PRIMARY KEY (platform, platform_id, account_id)
        );

        CREATE TABLE IF NOT EXISTS rooms (
            room_id INTEGER PRIMARY KEY,
            data TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS subrooms (
            subroom_id INTEGER PRIMARY KEY,
            room_id INTEGER NOT NULL,
            data TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS room_instances (
            room_instance_id INTEGER PRIMARY KEY,
            room_id INTEGER NOT NULL,
            subroom_id INTEGER,
            data TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS presence (
            account_id INTEGER PRIMARY KEY,
            data TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS room_interactions (
            account_id INTEGER NOT NULL,
            room_id INTEGER NOT NULL,
            favorite INTEGER NOT NULL DEFAULT 0,
            cheer INTEGER NOT NULL DEFAULT 0,
            updated_at INTEGER NOT NULL,
            PRIMARY KEY (account_id, room_id)
        );
        CREATE TABLE IF NOT EXISTS room_visits (
            account_id INTEGER NOT NULL,
            room_id INTEGER NOT NULL,
            visited_at INTEGER NOT NULL,
            PRIMARY KEY (account_id, room_id)
        );
        CREATE TABLE IF NOT EXISTS room_bans (
            room_id INTEGER NOT NULL,
            account_id INTEGER NOT NULL,
            data TEXT NOT NULL,
            PRIMARY KEY (room_id, account_id)
        );
        CREATE TABLE IF NOT EXISTS room_player_data (
            room_id INTEGER NOT NULL,
            account_id INTEGER NOT NULL,
            data TEXT NOT NULL,
            PRIMARY KEY (room_id, account_id)
        );

        CREATE TABLE IF NOT EXISTS player_settings (
            account_id INTEGER NOT NULL,
            key TEXT NOT NULL,
            value TEXT NOT NULL,
            PRIMARY KEY (account_id, key)
        );
        CREATE TABLE IF NOT EXISTS relationships (
            account_id INTEGER NOT NULL,
            other_account_id INTEGER NOT NULL,
            relationship_type INTEGER NOT NULL,
            data TEXT NOT NULL DEFAULT '{}',
            updated_at INTEGER NOT NULL,
            PRIMARY KEY (account_id, other_account_id, relationship_type)
        );

        CREATE TABLE IF NOT EXISTS player_events (
            event_id INTEGER PRIMARY KEY,
            data TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS player_event_attendees (
            event_id INTEGER NOT NULL,
            account_id INTEGER NOT NULL,
            data TEXT NOT NULL DEFAULT '{}',
            PRIMARY KEY (event_id, account_id)
        );

        CREATE TABLE IF NOT EXISTS chat_threads (
            thread_id INTEGER PRIMARY KEY,
            data TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS chat_messages (
            message_id INTEGER PRIMARY KEY,
            thread_id INTEGER NOT NULL,
            data TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS chat_thread_members (
            thread_id INTEGER NOT NULL,
            account_id INTEGER NOT NULL,
            PRIMARY KEY (thread_id, account_id)
        );

        CREATE TABLE IF NOT EXISTS clubs (
            club_id INTEGER PRIMARY KEY,
            data TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS club_members (
            club_id INTEGER NOT NULL,
            account_id INTEGER NOT NULL,
            data TEXT NOT NULL DEFAULT '{}',
            PRIMARY KEY (club_id, account_id)
        );

        CREATE TABLE IF NOT EXISTS player_inventory (
            account_id INTEGER NOT NULL,
            item_key TEXT NOT NULL,
            data TEXT NOT NULL,
            PRIMARY KEY (account_id, item_key)
        );
        CREATE TABLE IF NOT EXISTS player_balances (
            account_id INTEGER NOT NULL,
            currency INTEGER NOT NULL,
            balance INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (account_id, currency)
        );
        CREATE TABLE IF NOT EXISTS player_loadouts (
            account_id INTEGER NOT NULL,
            slot TEXT NOT NULL,
            data TEXT NOT NULL,
            PRIMARY KEY (account_id, slot)
        );

        CREATE TABLE IF NOT EXISTS images (
            image_id INTEGER PRIMARY KEY,
            data TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS files (
            file_key TEXT PRIMARY KEY,
            content_type TEXT NOT NULL,
            data BLOB NOT NULL,
            created_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS kv_store (
            ns TEXT NOT NULL,
            key TEXT NOT NULL,
            value TEXT NOT NULL,
            PRIMARY KEY (ns, key)
        );
        CREATE TABLE IF NOT EXISTS notifications (
            notification_id INTEGER PRIMARY KEY AUTOINCREMENT,
            account_id INTEGER NOT NULL,
            data TEXT NOT NULL,
            read INTEGER NOT NULL DEFAULT 0,
            created_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS action_links (
            code TEXT PRIMARY KEY,
            data TEXT NOT NULL,
            created_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS room_comments (
            comment_id INTEGER PRIMARY KEY AUTOINCREMENT,
            room_id INTEGER NOT NULL,
            account_id INTEGER NOT NULL,
            data TEXT NOT NULL,
            created_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS leaderboard_entries (
            leaderboard_id TEXT NOT NULL,
            account_id INTEGER NOT NULL,
            score REAL NOT NULL DEFAULT 0,
            data TEXT NOT NULL DEFAULT '{}',
            updated_at INTEGER NOT NULL,
            PRIMARY KEY (leaderboard_id, account_id)
        );
        CREATE TABLE IF NOT EXISTS wishes (
            account_id INTEGER NOT NULL,
            item_key TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            PRIMARY KEY (account_id, item_key)
        );
        CREATE TABLE IF NOT EXISTS device_grants (
            device_code TEXT PRIMARY KEY,
            user_code TEXT NOT NULL,
            data TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            expires_at INTEGER NOT NULL
        );
        "#,
    )
    .map_err(|e| Error(format!("create schema: {e}")))?;

    seed_system_accounts(conn)?;
    seed_local_admin(conn)?;
    seed_default_rooms(conn)?;
    Ok(())
}

/// Seed a local administrator so a fresh install can sign in immediately. The account
/// uses the well-known `admin` / `admin` credential and is meant for `127.0.0.1` use.
fn seed_local_admin(conn: &Connection) -> Result<()> {
    let exists: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM accounts WHERE lower(json_extract(data, '$.username')) = 'admin')",
            [],
            |row| row.get(0),
        )
        .map_err(|e| Error(format!("check admin account: {e}")))?;
    if exists {
        return Ok(());
    }
    let mut admin = crate::auth::Account::new(
        2,
        "admin",
        Some(
            crate::auth::hash_password("admin")
                .map_err(|e| Error(format!("hash admin password: {e}")))?,
        ),
    );
    admin.display_name = "Admin".into();
    admin.roles = vec!["admin".into(), "developer".into(), "moderator".into()];
    admin.bio = "Local RecFlare administrator".into();
    admin.available_username_changes = 3;
    conn.execute(
        "INSERT OR IGNORE INTO accounts (account_id, data) VALUES (?1, ?2)",
        params![
            admin.account_id,
            serde_json::to_string(&admin).map_err(|e| Error(e.to_string()))?
        ],
    )
    .map_err(|e| Error(format!("seed admin account: {e}")))?;
    Ok(())
}

fn seed_system_accounts(conn: &Connection) -> Result<()> {
    let system = serde_json::json!({
        "accountId": 0,
        "username": "RecRoom",
        "displayName": "Rec Room",
        "profileImage": "DefaultProfileImage.jpg",
        "bannerImage": "",
        "displayEmoji": "",
        "isJunior": false,
        "platforms": 0,
        "personalPronouns": 0,
        "identityFlags": 0,
        "createdAt": "2016-01-01T00:00:00.000Z",
        "bio": ""
    });
    let coach = serde_json::json!({
        "accountId": 1,
        "username": "Coach",
        "displayName": "Coach",
        "profileImage": "DefaultProfileImage.jpg",
        "bannerImage": "",
        "displayEmoji": "",
        "isJunior": false,
        "platforms": 0,
        "personalPronouns": 0,
        "identityFlags": 0,
        "createdAt": "2016-01-01T00:00:00.000Z",
        "bio": "Welcome to Rec Room!"
    });
    for value in [system, coach] {
        let id = value["accountId"].as_i64().unwrap_or(0);
        conn.execute(
            "INSERT OR IGNORE INTO accounts (account_id, data) VALUES (?1, ?2)",
            params![id, value.to_string()],
        )
        .map_err(|e| Error(format!("seed account {id}: {e}")))?;
    }
    Ok(())
}

fn seed_default_rooms(conn: &Connection) -> Result<()> {
    let defaults: Vec<serde_json::Value> = vec![
        serde_json::json!({
            "roomId": 1, "name": "DormRoom", "description": "Your personal dorm room.",
            "creatorAccountId": 1, "imageName": "DormRoom", "roomType": 1,
            "maxPlayers": 8, "isDorm": true, "isPublic": false, "isPublished": true,
            "supportsJuniors": true, "supportsMobile": true, "supportsScreens": true,
            "supportsVR": true, "tags": [{"tag": "rro", "type": 2}], "createdAt": "2023-01-01T00:00:00.000Z"
        }),
        serde_json::json!({
            "roomId": 2, "name": "RecCenter", "description": "The social hub of Rec Room.",
            "creatorAccountId": 1, "imageName": "RecCenter", "roomType": 1,
            "maxPlayers": 16, "isDorm": false, "isPublic": true, "isPublished": true,
            "supportsJuniors": true, "supportsMobile": true, "supportsScreens": true,
            "supportsVR": true, "tags": [{"tag": "rro", "type": 2}], "createdAt": "2023-01-01T00:00:00.000Z"
        }),
        serde_json::json!({
            "roomId": 3, "name": "Orientation", "description": "Learn the basics of Rec Room.",
            "creatorAccountId": 1, "imageName": "Orientation", "roomType": 1,
            "maxPlayers": 8, "isDorm": false, "isPublic": true, "isPublished": true,
            "supportsJuniors": true, "supportsMobile": true, "supportsScreens": true,
            "supportsVR": true, "tags": [{"tag": "rro", "type": 2}], "createdAt": "2023-01-01T00:00:00.000Z"
        }),
        serde_json::json!({
            "roomId": 4, "name": "Paintball", "description": "Team paintball action.",
            "creatorAccountId": 1, "imageName": "Paintball", "roomType": 1,
            "maxPlayers": 12, "isDorm": false, "isPublic": true, "isPublished": true,
            "supportsJuniors": true, "supportsMobile": true, "supportsScreens": true,
            "supportsVR": true, "tags": [{"tag": "rro", "type": 2}], "createdAt": "2023-01-01T00:00:00.000Z"
        }),
    ];
    for room in defaults {
        let id = room["roomId"].as_i64().unwrap_or(0);
        conn.execute(
            "INSERT OR IGNORE INTO rooms (room_id, data) VALUES (?1, ?2)",
            params![id, room.to_string()],
        )
        .map_err(|e| Error(format!("seed room {id}: {e}")))?;
    }
    Ok(())
}
