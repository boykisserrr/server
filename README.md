# RustRec

RustRec is a Rust rewrite of [RecFlare](https://github.com/recflare/server), the private-server
implementation of the Rec Room backend. This repository is a fork of `recflare/server`:
the TypeScript Cloudflare Workers monorepo was replaced with one asynchronous Rust
binary that runs locally on your computer.

- **Fork:** <https://github.com/boykisserrr/server>
- **Upstream:** <https://github.com/recflare/server>
- **License:** MIT (see [LICENSE](LICENSE))

This is an unofficial fan project for preservation and experimentation. It is not
affiliated with, endorsed by, or connected to Rec Room Inc. "Rec Room" is a trademark of
its respective owner.

## What runs

The server is one process built with `axum`, `tokio`, and `rusqlite` (SQLite). It keeps
the upstream service layout: every service has its own host name and its own routes.

- **Storage:** SQLite replaces Cloudflare D1, the local filesystem plus SQLite replaces R2,
  and the `kv_store`, `player_settings`, and `files` tables replace KV and object storage.
- **Auth:** HS256 access tokens and single-use refresh tokens match the upstream claim
  shape and lifetime. New accounts, password login, cached-login pickers, roles, and the
  EAC challenge are implemented.
- **Routing:** every service is available at a path prefix (`/auth/connect/token`,
  `/accounts/account/me`, `/api/api/config/v2`, `/rooms/rooms/hot`, `/match/player/login`)
  and at a subdomain (`auth.localhost:8787`, `accounts.localhost:8787`, and so on).
- **Discovery:** `GET /` and `GET /ns/` always return the service map, even for browser
  requests. The HTML status page is at `GET /landing`. In this local rewrite the URLs in
  that map use the public base URL plus a path prefix, so no DNS setup is needed.

### Service status

| Service | Status |
| --- | --- |
| `ns`, `auth`, `accounts` | Core flows implemented: discovery, login/signup/refresh, roles, profile read and edit, lookup, bulk, email field, privacy and parental stubs |
| `api` | Config v2 and game-config catalogs (2023/2025), version check, community board, charades, friends/relationships, messages, player events, reputation/cheers, sanitize, images metadata, custom-avatar-item basics, safe defaults for unported routes |
| `rooms` | Room reads and feeds, search, dorm, favorites/cheers/visits, room management, subrooms, roles, bans, player data, featured rooms (gated to newer builds), and related routes |
| `match` | Player login/logout, heartbeat, presence, connection info, dorm and room matchmaking, room instances, invites, Photon auth token, Tachyon pool selection |
| `econ` | Avatar load/save, outfits, equipment, inventory, balances, item purchases, wishlist, consumables, challenges/objectives, room economy routes, catalog stubs |
| `chat`, `clubs`, `lists`, `discovery`, `leaderboard`, `roomcomments`, `playersettings` | Core read/write flows backed by SQLite |
| `cdn`, `storage`, `img`, `link`, `cards`, `datacollection`, `platformnotifications` | Local file store, static CDN data, image fallback, action links, and small upstream app routes |
| `notify` | SignalR WebSocket hub at `/notify/hub/v1` with handshake, subscriptions, pings, and live or queued notification delivery, plus the REST notification routes |
| `commerce`, `studio`, `ai`, `www` | Minimal or partial. The staff website, real AI calls, Studio cloud builds, and real platform purchase flows are not ported |

There are 18,000+ lines of Rust across 27 service modules. Unported API routes generally
return an upstream-shaped empty or no-op response so the client can keep loading; they do
not silently claim to have saved data. Check the handler in `src/services/` before relying
on a route for production use.

## Quick start

Requirements: Rust 1.85 or newer (edition 2024) and a C toolchain for the bundled SQLite.

```bash
cp .env.example .env
chmod +x run.sh
./run.sh
```

Or build and run directly:

```bash
cargo build --release
./target/release/recflare-server
```

The default address is <http://127.0.0.1:8787>. The root path returns the nameserver
document. The HTML status page is at <http://127.0.0.1:8787/landing>.

```bash
curl http://127.0.0.1:8787/
curl http://127.0.0.1:8787/ns/
```

A local administrator is seeded on first start:

- Username: `admin`
- Password: `admin`

The database is created at `data/recflare.db`. Delete that file (and the `-wal`/`-shm`
files) to reset the local server.

> **Security:** the default bind address is `127.0.0.1`, and the defaults allow password
> signup and unverified platform ids for easy local testing. Change
> `RECFLARE_JWT_SECRET`, change the admin password, and turn those signup options off
> before exposing the server to a network or the internet.

## Example requests

```bash
# Log in and save the token
TOKEN=$(curl -s -X POST http://127.0.0.1:8787/auth/connect/token \
  -d 'grant_type=password&username=admin&password=admin&ver=20230414' \
  | python3 -c 'import json,sys; print(json.load(sys.stdin)["access_token"])')

# Read your account
curl http://127.0.0.1:8787/accounts/account/me \
  -H "Authorization: Bearer $TOKEN"

# Client bootstrap data
curl http://127.0.0.1:8787/api/api/config/v2
curl http://127.0.0.1:8787/api/api/gameconfigs/v1/all
curl http://127.0.0.1:8787/api/api/versioncheck/v4?v=20230414

# Rooms and matchmaking
curl http://127.0.0.1:8787/rooms/rooms/hot
curl http://127.0.0.1:8787/rooms/rooms/2
curl -X POST http://127.0.0.1:8787/match/player/login \
  -H "Authorization: Bearer $TOKEN" \
  -d 'PlayerId=2&Platform=0&PlatformId=local-admin&GameVersion=20230414&DeviceClass=2'
curl http://127.0.0.1:8787/match/player/connection-info \
  -H "Authorization: Bearer $TOKEN"
```

## Connecting a game client

No game client is included. Patch the client's nameserver URL to
`http://<server-ip>:8787/ns/` using a RecFlare client patch or your own patch. If the
server is not on the same computer as the client, set `RECFLARE_BIND=0.0.0.0` and
`RECFLARE_PUBLIC_URL=http://<server-ip>:8787` in `.env`.

The auth and API layers understand the upstream client builds `20230414` (2023),
`20250718` (2025), and `20260323` (2026). The build in the token's `ver` selects the
2023 or 2025 game-config catalog and gates a few newer-build routes. Only a private
server bootstrap has been tested here; in-game compatibility with a real patched client
has not been verified in this workspace.

## Configuration

All settings live in `.env` (loaded at startup) or the process environment. See
[.env.example](.env.example). The most important ones:

| Variable | Default | Purpose |
| --- | --- | --- |
| `RECFLARE_BIND` | `127.0.0.1` | Listen address |
| `RECFLARE_PORT` | `8787` | Listen port |
| `RECFLARE_PUBLIC_URL` | `http://127.0.0.1:<port>` | Base URL returned by `ns` |
| `RECFLARE_DATABASE_PATH` | `data/recflare.db` | SQLite database file |
| `RECFLARE_JWT_SECRET` | development placeholder | Shared HS256 signing key |
| `RECFLARE_PASSWORD_SIGNUP` | `true` | Allow password accounts |
| `RECFLARE_ALLOW_INSECURE_SIGNUP` | `true` | Accept unverified platform ids locally |
| `RECFLARE_PHOTON_*_APP_ID` | empty | Photon realtime/voice/chat application ids |
| `RECFLARE_TACHYON_HOST_PORT` | empty | Tachyon voice server pool |

## What is not ported

Be aware of these gaps before using this as a public server:

- **Cloudflare infrastructure:** no Workers, D1, R2, KV, Durable Objects, cron triggers,
  or Wrangler deployment. Everything runs in one local process.
- **Platform proof:** Steam tickets and Meta nonces are not verified against live services.
  Local signup trusts `platform_id` while `RECFLARE_ALLOW_INSECURE_SIGNUP` is on.
- **Email, password recovery, and two-factor authentication:** no mail sender or TOTP
  enrollment is configured; these routes return safe disabled responses.
- **Realtime services:** the notifications SignalR hub is implemented, but room realtime
  uses external Photon and Tachyon services. Configure credentials/addresses if you run
  them.
- **Studio and AI:** cloud builds, artifact uploads, Roomie/Maker/Game AI model calls, and
  the staff/admin website are stubs or minimal routes.
- **Deep room/economy edge cases:** subroom permissions and unity assets, room boosts,
  many catalog items, room offers/currencies, subscriptions, and purchase flows are
  simplified. Some routes return empty upstream-shaped payloads.
- **Exact upstream parity:** this is a compact rewrite, not a line-for-line port. The
  upstream test suites were not run against the Rust server. The included smoke test
  covers only the main local flows.

## Development

```bash
cargo check
cargo build --release
cargo run --bin recflare-server
```

Source layout:

- `src/main.rs` — binary entry point
- `src/app.rs` — service dispatch, path prefixes, subdomains, CORS, landing page
- `src/state.rs` — configuration and shared state
- `src/db.rs` — SQLite schema and seed data
- `src/auth.rs` — JWT, password hashing, accounts, refresh tokens
- `src/services/` — one module per service
- `assets/` — static catalogs and media copied from the upstream project

A smoke test for the main local flows is in [scripts/smoke.py](scripts/smoke.py). Run it
against a freshly reset server:

```bash
rm -f data/recflare.db*
./run.sh          # in one terminal
python3 scripts/smoke.py   # in another terminal
```

## Credits

This rewrite is based on the design, wire formats, static catalogs, and client research
from [RecFlare](https://github.com/recflare/server). The original project credits
CannedNet, DorkNet, and the Rec Room preservation community. The Rust rewrite keeps the
upstream MIT license.
