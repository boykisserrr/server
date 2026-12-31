use axum::{Router, response::Html, routing::get};

use crate::state::AppState;

async fn index() -> Html<&'static str> {
    Html(
        r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>RecFlare Rust</title>
<style>body{font:16px/1.5 system-ui,sans-serif;background:#10131a;color:#eef2f8;max-width:760px;margin:48px auto;padding:0 20px}a{color:#ffa27a}code,pre{font-family:ui-monospace,monospace}pre{background:#181d27;padding:14px;border-radius:10px;overflow:auto}</style>
</head><body><h1>RecFlare <span style="color:#ff7a45">Rust</span></h1>
<p>This local server implements the RecFlare services in Rust. The API is served under service prefixes such as <code>/auth</code>, <code>/accounts</code>, <code>/api</code>, <code>/rooms</code>, and <code>/match</code>.</p>
<pre>curl http://127.0.0.1:8787/ns/
curl -X POST http://127.0.0.1:8787/auth/connect/token -d 'grant_type=password&amp;username=admin&amp;password=admin&amp;ver=20230414'</pre>
<p>Fan-made preservation project. Not affiliated with Rec Room Inc.</p></body></html>"#,
    )
}

pub fn router() -> Router<AppState> {
    Router::new().route("/", get(index))
}
