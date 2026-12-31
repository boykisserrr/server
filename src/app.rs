use std::collections::HashMap;

use axum::{
    Router,
    body::Body,
    extract::State,
    http::{HeaderValue, Method, Request, StatusCode, Uri, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
};
use tower::ServiceExt;

use crate::{
    error::ApiError,
    services,
    state::{AppState, Config},
    util::{html_escape, with_cors},
};

pub const SERVICE_NAMES: &[&str] = &[
    "accounts",
    "ai",
    "api",
    "auth",
    "cards",
    "cdn",
    "chat",
    "clubs",
    "commerce",
    "datacollection",
    "discovery",
    "econ",
    "img",
    "leaderboard",
    "link",
    "lists",
    "match",
    "moderation",
    "notify",
    "ns",
    "platformnotifications",
    "playersettings",
    "roomcomments",
    "rooms",
    "storage",
    "studio",
    "www",
];

fn canonical_service(name: &str) -> Option<&'static str> {
    match name {
        "accounts" => Some("accounts"),
        "ai" | "roomieintegrations" => Some("ai"),
        "api" | "bugreporting" | "gamelogs" | "data" | "geo" | "moderation" => Some("api"),
        "auth" => Some("auth"),
        "cards" => Some("cards"),
        "cdn" | "studiocdn" | "strings" | "strings-cdn" | "videos" => Some("cdn"),
        "chat" => Some("chat"),
        "clubs" => Some("clubs"),
        "commerce" => Some("commerce"),
        "cms" | "strings-cdn2" => Some("api"),
        "datacollection" => Some("datacollection"),
        "discovery" => Some("discovery"),
        "econ" => Some("econ"),
        "img" | "images" => Some("img"),
        "leaderboard" => Some("leaderboard"),
        "link" => Some("link"),
        "lists" => Some("lists"),
        "match" | "matchmaking" => Some("match"),
        "notify" | "notifications" => Some("notify"),
        "ns" => Some("ns"),
        "platformnotifications" => Some("platformnotifications"),
        "playersettings" => Some("playersettings"),
        "roomcomments" => Some("roomcomments"),
        "rooms" => Some("rooms"),
        "storage" => Some("storage"),
        "studio" | "thorn" => Some("studio"),
        "www" => Some("www"),
        _ => None,
    }
}

fn build_services(state: &AppState) -> HashMap<&'static str, Router> {
    let mut map = HashMap::new();
    map.insert("ns", services::ns::router().with_state(state.clone()));
    map.insert("auth", services::auth::router().with_state(state.clone()));
    map.insert(
        "accounts",
        services::accounts::router().with_state(state.clone()),
    );
    map.insert("api", services::api::router().with_state(state.clone()));
    map.insert("rooms", services::rooms::router().with_state(state.clone()));
    map.insert(
        "match",
        services::matchmaking::router().with_state(state.clone()),
    );
    map.insert("chat", services::chat::router().with_state(state.clone()));
    map.insert("clubs", services::clubs::router().with_state(state.clone()));
    map.insert("econ", services::econ::router().with_state(state.clone()));
    map.insert(
        "playersettings",
        services::playersettings::router().with_state(state.clone()),
    );
    map.insert(
        "notify",
        services::misc::notify_router().with_state(state.clone()),
    );
    map.insert("lists", services::lists::router().with_state(state.clone()));
    map.insert(
        "discovery",
        services::discovery::router().with_state(state.clone()),
    );
    map.insert(
        "leaderboard",
        services::leaderboard::router().with_state(state.clone()),
    );
    map.insert(
        "roomcomments",
        services::roomcomments::router().with_state(state.clone()),
    );
    map.insert(
        "commerce",
        services::commerce::router().with_state(state.clone()),
    );
    map.insert("cdn", services::cdn::router().with_state(state.clone()));
    map.insert(
        "storage",
        services::storage::router().with_state(state.clone()),
    );
    map.insert("img", services::img::router().with_state(state.clone()));
    map.insert("link", services::link::router().with_state(state.clone()));
    map.insert("cards", services::cards::router().with_state(state.clone()));
    map.insert(
        "datacollection",
        services::datacollection::router().with_state(state.clone()),
    );
    map.insert(
        "platformnotifications",
        services::platformnotifications::router().with_state(state.clone()),
    );
    map.insert(
        "studio",
        services::studio::router().with_state(state.clone()),
    );
    map.insert("ai", services::misc::ai_router().with_state(state.clone()));
    map.insert("www", services::www::router().with_state(state.clone()));
    map
}

/// Build the complete HTTP application.
pub fn build_app(state: AppState) -> Router {
    let services = build_services(&state);
    Router::new()
        .fallback(dispatch)
        .layer(middleware::from_fn(log_request))
        .with_state(DispatchState { state, services })
}

async fn log_request(req: axum::extract::Request, next: Next) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let response = next.run(req).await;
    eprintln!("[req] {method} {path} -> {}", response.status().as_u16());
    response
}

#[derive(Clone)]
struct DispatchState {
    state: AppState,
    services: HashMap<&'static str, Router>,
}

async fn dispatch(State(ds): State<DispatchState>, req: Request<Body>) -> Response {
    if req.method() == Method::OPTIONS {
        return with_cors(StatusCode::NO_CONTENT.into_response());
    }
    let raw_path = req.uri().path().to_string();
    let query = req.uri().query().map(str::to_string);

    // The HTML status page lives at /landing.
    if raw_path == "/landing" {
        return with_cors(Html(landing_page(&ds.state)).into_response());
    }
    let is_besthttp = req
        .headers()
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ua| ua.to_ascii_lowercase().contains("besthttp"));
    let wants_html = req.method() == Method::GET
        && req
            .headers()
            .get(header::ACCEPT)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|accept| accept.to_ascii_lowercase().contains("text/html"));
    if raw_path == "/favicon.ico" {
        return StatusCode::NO_CONTENT.into_response();
    }

    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let host_service = host
        .split('.')
        .next()
        .and_then(canonical_service)
        .filter(|name| host.contains('.'));

    let mut selected: Option<(&'static str, String)> = None;
    if let Some(svc) = host_service {
        let path = if raw_path.is_empty() {
            "/"
        } else {
            raw_path.as_str()
        };
        selected = Some((svc, path.to_string()));
    } else {
        let trimmed = raw_path.trim_start_matches('/');
        let (first, rest) = match trimmed.split_once('/') {
            Some((a, b)) => (a, format!("/{b}")),
            None => (trimmed, "/".to_string()),
        };
        if raw_path == "/" {
            // The Rec Room client (BestHTTP) gets the nameserver document at the root.
            // Browsers and other tools get the public website instead.
            if is_besthttp {
                selected = Some(("ns", "/".to_string()));
            } else {
                selected = Some(("www", "/".to_string()));
            }
        } else if wants_html && !raw_path.starts_with("/www") {
            // Browser page navigation on the root domain stays on the root paths
            // (for example /rooms or /download) instead of moving under /www.
            selected = Some(("www", raw_path.clone()));
        } else if let Some(svc) = canonical_service(&first.to_ascii_lowercase()) {
            selected = Some((svc, rest));
        } else if trimmed == "health" || trimmed == "status" {
            return with_cors(
                axum::Json(serde_json::json!({
                    "status": "ok",
                    "server": "recflare-rust",
                    "version": env!("CARGO_PKG_VERSION"),
                    "services": SERVICE_NAMES,
                }))
                .into_response(),
            );
        }
    }

    let Some((name, new_path)) = selected else {
        let body = serde_json::json!({
            "error": "unknown_service",
            "hint": "Prefix the path with a service name (/auth/connect/token) or use a service subdomain.",
            "services": SERVICE_NAMES,
        });
        return with_cors((StatusCode::NOT_FOUND, axum::Json(body)).into_response());
    };

    let Some(service) = ds.services.get(name).cloned() else {
        return with_cors(
            ApiError::not_found(format!("service '{name}' is not available")).into_response(),
        );
    };

    let (mut parts, body) = req.into_parts();
    let full_path = match query {
        Some(q) => format!("{new_path}?{q}"),
        None => new_path,
    };
    let Ok(uri) = full_path.parse::<Uri>() else {
        return with_cors(ApiError::bad_request("invalid request path").into_response());
    };
    parts.uri = uri;
    let forwarded = Request::from_parts(parts, body);

    let response = match service.oneshot(forwarded).await {
        Ok(resp) => resp,
        Err(never) => match never {},
    };
    let mut response = with_cors(response);
    response
        .headers_mut()
        .insert("x-powered-by", HeaderValue::from_static("recflare-rust"));
    response
}

fn landing_page(state: &AppState) -> String {
    let base = html_escape(&state.config.public_url);
    let db = html_escape(&state.config.database_path.display().to_string());
    let services: String = SERVICE_NAMES
        .iter()
        .map(|name| {
            format!(
                "<li><a href=\"/{0}/\"><code>{0}</code></a></li>",
                html_escape(name)
            )
        })
        .collect();
    format!(
        r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>RustRec</title>
<style>
:root {{ color-scheme: dark; --bg:#10131a; --card:#181d27; --text:#eef2f8; --muted:#98a2b3; --accent:#ff7a45; }}
* {{ box-sizing:border-box; }}
body {{ margin:0; font:16px/1.55 system-ui,sans-serif; background:var(--bg); color:var(--text); }}
main {{ max-width:920px; margin:0 auto; padding:48px 24px 64px; }}
h1 {{ font-size:2.1rem; margin:0 0 8px; }} h2 {{ margin-top:36px; }}
p.lead {{ color:var(--muted); margin:0 0 24px; }}
.cards {{ display:grid; grid-template-columns:repeat(auto-fit,minmax(220px,1fr)); gap:14px; }}
.card {{ background:var(--card); border:1px solid #293142; border-radius:12px; padding:16px 18px; }}
.card h3 {{ margin:0 0 6px; font-size:.95rem; color:var(--muted); font-weight:600; }}
.card .value {{ font-size:1.15rem; word-break:break-word; }}
code, pre {{ font-family:ui-monospace,SFMono-Regular,Consolas,monospace; }}
pre {{ background:var(--card); border:1px solid #293142; border-radius:10px; padding:14px; overflow:auto; }}
ul {{ columns:3; padding-left:20px; }} a {{ color:#ffa27a; }}
.note {{ border-left:3px solid var(--accent); padding:8px 14px; background:#231a17; border-radius:4px; }}
</style></head>
<body><main>
<h1><span style="color:var(--accent)">Rust</span>Rec</h1>
<p class="lead">RustRec is a Rust revival of the RecFlare private Rec Room server.</p>
<div class="cards">
  <div class="card"><h3>Status</h3><div class="value">Running</div></div>
  <div class="card"><h3>Public URL</h3><div class="value"><code>{base}</code></div></div>
  <div class="card"><h3>Database</h3><div class="value"><code>{db}</code></div></div>
  <div class="card"><h3>Version</h3><div class="value">{version}</div></div>
</div>
<h2>Quick start</h2>
<p class="note">A local admin account is seeded as <code>admin</code> with password <code>admin</code>. Change it before you expose this server to a network.</p>
<pre>curl {base}/
curl -X POST {base}/auth/connect/token \\
  -d 'grant_type=password&amp;username=admin&amp;password=admin&amp;ver=20230414'
curl {base}/api/api/config/v2
curl {base}/rooms/rooms/hot
curl {base}/accounts/account/me -H "Authorization: Bearer TOKEN"</pre>
<h2>Services</h2>
<ul>{services}</ul>
<h2>Notes</h2>
<p>The game client can use this server with a nameserver patch pointing at <code>{base}/</code> (or <code>{base}/ns/</code>). Every service is also reachable by subdomain (for example <code>auth.localhost</code>) and by path prefix (for example <code>/auth/connect/token</code>).</p>
<p>This is a fan-made preservation project. It is not affiliated with Rec Room Inc.</p>
</main></body></html>"#,
        version = env!("CARGO_PKG_VERSION")
    )
}

/// Start the HTTP server. Used by the binary entry point.
pub async fn run() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let config = Config::from_env();
    let addr = format!("{}:{}", config.bind, config.port);
    let public_url = config.public_url.clone();
    let state = AppState::new(config)?;
    let app = build_app(state);
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    tracing::info!("RustRec listening on http://{addr} (public URL: {public_url})");
    axum::serve(listener, app).await?;
    Ok(())
}
