use std::collections::HashSet;

use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use rusqlite::params;
use serde_json::{Value, json};

use crate::{
    auth::optional_claims,
    error::ApiResult,
    state::AppState,
    util::{now_secs, ok},
};

const UNRANKED: i64 = 99_999;
const MAX_WINDOW: i64 = 10;

#[derive(Clone, Copy)]
struct Board {
    room_id: i64,
    stat_channel: i64,
    friends_of: Option<i64>,
}

impl Board {
    fn key(&self) -> String {
        format!("room:{}:channel:{}", self.room_id, self.stat_channel)
    }
}

fn board_from_body(body: &Value) -> Option<Board> {
    let obj = body.as_object()?;
    let int = |name: &str, fallback: i64| obj.get(name).and_then(Value::as_i64).unwrap_or(fallback);
    let is_2026 = obj.contains_key("PrimaryKey")
        || obj.contains_key("SecondaryKey")
        || obj.contains_key("LeaderboardType");
    let (room_id, stat_channel) = if is_2026 {
        if int("LeaderboardType", 0) != 0 {
            return None;
        }
        let primary = obj.get("PrimaryKey").and_then(Value::as_i64)?;
        let secondary = obj.get("SecondaryKey").and_then(Value::as_i64)?;
        (primary, secondary)
    } else {
        (int("RoomId", 0), int("StatChannel", 0))
    };
    let player_id = int("PlayerId", 0);
    let friends_of = if int("FilterType", 0) == 1 && player_id != 0 {
        Some(player_id)
    } else {
        None
    };
    Some(Board {
        room_id,
        stat_channel,
        friends_of,
    })
}

#[derive(Clone)]
struct Entry {
    player_id: i64,
    score: i64,
}

fn friend_ids(conn: &rusqlite::Connection, account_id: i64) -> rusqlite::Result<HashSet<i64>> {
    let mut set = HashSet::new();
    set.insert(account_id);
    let mut stmt = conn.prepare(
        "SELECT CASE WHEN account_id = ?1 THEN other_account_id ELSE account_id END
         FROM relationships WHERE relationship_type = 3 AND (account_id = ?1 OR other_account_id = ?1)",
    )?;
    let ids = stmt.query_map(params![account_id], |row| row.get(0))?;
    for id in ids {
        set.insert(id?);
    }
    Ok(set)
}

fn sorted_board(
    conn: &rusqlite::Connection,
    board: Board,
    ascending: bool,
) -> rusqlite::Result<Vec<Entry>> {
    let mut stmt = conn.prepare(
        "SELECT account_id, CAST(score AS INTEGER) FROM leaderboard_entries WHERE leaderboard_id = ?1",
    )?;
    let rows = stmt.query_map(params![board.key()], |row| {
        Ok(Entry {
            player_id: row.get(0)?,
            score: row.get(1)?,
        })
    })?;
    let mut out: Vec<Entry> = rows.collect::<Result<_, _>>()?;
    if let Some(viewer) = board.friends_of {
        let friends = friend_ids(conn, viewer)?;
        out.retain(|e| friends.contains(&e.player_id));
    }
    if ascending {
        out.sort_by(|a, b| a.score.cmp(&b.score).then(a.player_id.cmp(&b.player_id)));
    } else {
        out.sort_by(|a, b| b.score.cmp(&a.score).then(a.player_id.cmp(&b.player_id)));
    }
    Ok(out)
}

fn row(entry: &Entry, rank: usize) -> Value {
    json!({ "PlayerId": entry.player_id, "Score": entry.score, "Rank": rank as i64 })
}

fn ranks(
    conn: &rusqlite::Connection,
    board: Board,
    start: i64,
    end: i64,
    ascending: bool,
) -> rusqlite::Result<Vec<Value>> {
    let start = start.max(0);
    let limit = end - start + 1;
    if limit <= 0 {
        return Ok(Vec::new());
    }
    let entries = sorted_board(conn, board, ascending)?;
    let out = entries
        .iter()
        .enumerate()
        .skip(start as usize)
        .take(limit as usize)
        .map(|(i, e)| row(e, i))
        .collect();
    Ok(out)
}

fn player_rank(
    conn: &rusqlite::Connection,
    board: Board,
    player_id: i64,
    ascending: bool,
) -> rusqlite::Result<Value> {
    let entries = sorted_board(conn, board, ascending)?;
    match entries.iter().position(|e| e.player_id == player_id) {
        Some(i) => Ok(row(&entries[i], i)),
        None => Ok(json!({ "PlayerId": player_id, "Score": 0, "Rank": UNRANKED })),
    }
}

fn parse_json_body(body: &Bytes) -> Value {
    serde_json::from_slice(body).unwrap_or(Value::Null)
}

async fn health() -> Response {
    (
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        "hello, world!",
    )
        .into_response()
}

async fn get_ranks(State(state): State<AppState>, body: Bytes) -> ApiResult {
    let value = parse_json_body(&body);
    let Some(board) = board_from_body(&value) else {
        return ok(json!({ "Rows": [] }));
    };
    let obj = value.as_object().cloned().unwrap_or_default();
    let start = obj.get("RankStart").and_then(Value::as_i64).unwrap_or(0);
    let end = obj.get("RankEnd").and_then(Value::as_i64).unwrap_or(9);
    let ascending = obj
        .get("SortAscending")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let conn = state.db.lock().await;
    let rows = ranks(&conn, board, start, end, ascending)?;
    ok(json!({ "Rows": rows }))
}

async fn get_player_rank(State(state): State<AppState>, body: Bytes) -> ApiResult {
    let value = parse_json_body(&body);
    let player_id = value.get("PlayerId").and_then(Value::as_i64).unwrap_or(0);
    let Some(board) = board_from_body(&value) else {
        return ok(json!({ "PlayerId": player_id, "Score": 0, "Rank": UNRANKED }));
    };
    if player_id == 0 {
        return ok(json!({ "PlayerId": player_id, "Score": 0, "Rank": UNRANKED }));
    }
    let ascending = value
        .get("SortAscending")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let conn = state.db.lock().await;
    ok(player_rank(&conn, board, player_id, ascending)?)
}

async fn get_nearby_scores(State(state): State<AppState>, body: Bytes) -> ApiResult {
    let value = parse_json_body(&body);
    let Some(board) = board_from_body(&value) else {
        return ok(json!({ "Rows": [] }));
    };
    let obj = value.as_object().cloned().unwrap_or_default();
    let player_id = obj.get("PlayerId").and_then(Value::as_i64).unwrap_or(0);
    let ascending = obj
        .get("SortAscending")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let window = obj
        .get("WindowSize")
        .and_then(Value::as_i64)
        .unwrap_or(MAX_WINDOW)
        .clamp(1, MAX_WINDOW);
    let conn = state.db.lock().await;
    let entries = sorted_board(&conn, board, ascending)?;
    let rows: Vec<Value> = match entries.iter().position(|e| e.player_id == player_id) {
        Some(rank) => {
            let start = (rank as i64 - window).max(0) as usize;
            let end = ((rank as i64 + window + 1) as usize).min(entries.len());
            (start..end).map(|i| row(&entries[i], i)).collect()
        }
        None => (0..entries.len().min((window * 2 + 1) as usize))
            .map(|i| row(&entries[i], i))
            .collect(),
    };
    ok(json!({ "Rows": rows }))
}

async fn check_and_set_stat(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let Some(claims) = optional_claims(&state, &headers) else {
        return Err(crate::error::ApiError::new(StatusCode::UNAUTHORIZED, ""));
    };
    let Some(account_id) = claims.account_id() else {
        return Err(crate::error::ApiError::new(StatusCode::UNAUTHORIZED, ""));
    };
    let value = parse_json_body(&body);
    let obj = value.as_object().cloned().unwrap_or_default();
    let room_id = obj.get("RoomId").and_then(Value::as_i64).unwrap_or(0);
    let channel = obj.get("StatChannel").and_then(Value::as_i64).unwrap_or(0);
    let stat_value = obj
        .get("StatValue")
        .and_then(|v| v.as_f64())
        .map(|v| v.trunc() as i64);
    if room_id != 0 {
        if let Some(stat_value) = stat_value {
            let expected = obj.get("CurrentStatValue").and_then(|v| {
                if v.is_null() {
                    None
                } else {
                    v.as_f64().map(|n| n.trunc() as i64)
                }
            });
            let key = format!("room:{room_id}:channel:{channel}");
            let conn = state.db.lock().await;
            let existing: Option<i64> = conn
                .query_row(
                    "SELECT CAST(score AS INTEGER) FROM leaderboard_entries WHERE leaderboard_id = ?1 AND account_id = ?2",
                    params![key, account_id],
                    |row| row.get(0),
                )
                .ok();
            let allowed = match expected {
                Some(want) => existing == Some(want),
                None => true,
            };
            if allowed {
                conn.execute(
                    "INSERT INTO leaderboard_entries (leaderboard_id, account_id, score, data, updated_at)
                     VALUES (?1, ?2, ?3, '{}', ?4)
                     ON CONFLICT(leaderboard_id, account_id) DO UPDATE SET score = excluded.score, updated_at = excluded.updated_at",
                    params![key, account_id, stat_value as f64, now_secs()],
                )?;
            }
        }
    }
    ok(0)
}

async fn openapi() -> ApiResult {
    ok(json!({
        "openapi": "3.1.0",
        "info": { "title": "recflare leaderboard (Rust)", "version": env!("CARGO_PKG_VERSION") },
        "paths": {}
    }))
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(health))
        .route("/leaderboard/GetRanks", post(get_ranks))
        .route("/leaderboard/GetPlayerRank", post(get_player_rank))
        .route("/leaderboard/GetNearbyScores", post(get_nearby_scores))
        .route("/leaderboard/CheckAndSetStat", post(check_and_set_stat))
        .route("/openapi.json", get(openapi))
}
