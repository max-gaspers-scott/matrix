# Bens Chat ↔ WhatsApp / Google Messages Bridge — Implementation Plan

> Handoff document for an agent picking up this work. Read it fully before writing code.
>
> **Current state (2026-12-13):** the bridge works end to end on real WhatsApp (in-app linking, auto chats + initial copy, messages both ways, edits). Bridge account is `msg_bot`. bens_chat `main` (`0642241`) has everything the bridge needs (JWT sockets, reconnect, membership check). Next: deploy the bridge to the production server (Phase 6 → runbook), and the setup website for WhatsApp linking (Phase 4 → Option B, decided 2026-12-27). Sections below "Session N" are history; the Status table, runbook and Blockers are current.

## Status (2026-12-13, updated session 7)

| Phase | State |
|---|---|
| 1. Infra (homeserver + bridges) | **Done** — stack runs; real WhatsApp QR link done 2026-11-28, relinked fresh 2026-12-04 (user's phone, Bens Chat user `bridgetest`) |
| 2. Bridge service skeleton | **Done** — `bridge/`, in compose |
| 3. Text messages both directions | **Done, confirmed end to end on real WhatsApp 2026-12-04** (Bens Chat → Dad/Brian arrived on the phone, replies came back) |
| 4. Account linking + auto-created chats + initial chat copy | **Done, tested on real WhatsApp 2026-12-13**: in-app linking (chat with `msg_bot`, `connect whatsapp +<number>`, pairing code), 15 chats auto-created with initial copy, relink handover, `split_portals` on. CLI `bc-bridge link` still works. **Next (decided 2026-12-27): setup website (Option B)** — Dioxus site in `setup_ui/`, served by the bridge's axum, where users sign in with Bens Chat and link WhatsApp or Google Messages (added 2026-12-29, not tested on a real phone). Option A2 (AI assistant) unchanged |
| 5. Replies, media, edits, reactions | **Edits WhatsApp → Bens Chat done, tested 2026-12-13** (Meta AI answer grows in place; human edits). Two-way chat with friends confirmed. Rest not started (replies, media → `[image] name` placeholder, Bens Chat → WhatsApp edits, deletes, reactions) |
| 6. Deploy | **Next.** Stack is production-ready (memory limits, log rotation, healthy tuwunel, `scripts/backup.sh`, configurable network/paths); runbook under Phase 6. Not yet on the server |

## What exists now (session 2)

| Path | What |
|---|---|
| `scripts/setup.sh` | Idempotent: secrets → `.env`, generates + patches mautrix configs (SQLite, no federation, info logs to stdout, permissions for `bridge.local`), registrations, `config/tuwunel.toml`. Re-run after editing it; then `docker compose up -d` and **restart tuwunel** if registrations changed. |
| `docker-compose.yml` | `tuwunel` (8008 on 127.0.0.1 only), `whatsapp`, `gmessages`, `bridge` (our service). The bridge reaches Bens Chat at `BENS_CHAT_URL`, by default the public address `https://bens-chat.team-stingray.com` (through Cloudflare, like any client). `docker-compose.local.yml` (enabled only via `COMPOSE_FILE` in the local `.env`) switches local dev to `http://app:8081` on the `bens_chat_default` network. |
| `bridge/` | Rust appservice `bc-bridge`. `src/outgoing.rs` = Path A, `src/incoming.rs` = Path B (axum endpoint + worker), `src/cli.rs` = admin commands, `src/portal.rs` = Phase 4 auto chat creation + initial copy, `src/edits.rs` = Phase 5 edit coalescing, `migrations/` = SQLite schema. |
| `.env` | All secrets + `MATRIX_ADMIN_PASSWORD` for `@admin:bridge.local` (test login for Element at http://localhost:8008). |

Admin commands (run in the container): `docker compose exec -it bridge /bc-bridge help`
- `link whatsapp <bens_user>` — QR in the terminal via the mautrix provisioning API (`/_matrix/provision/v3/login/{flows,start,step}` — verified against the running bridges). `link whatsapp <user> phone` for a pairing code.
- Chats are created automatically for new portal rooms (session 4). `rooms <user>` → `create-chat <room_id> <user> whatsapp` remains for manual fixes; no restart needed any more (backend joins sockets on chat creation / `POST /user-chats`).

Measured idle RAM (`docker stats`, 2026-11-25): tuwunel 80 MB, whatsapp 14 MB, gmessages 11 MB, bridge 5 MB → **~110 MB total**. Tuwunel was 146 MB before capping `cpus: 2` + small RocksDB/cache/pool settings (its pools scale with core count; the dev box has 15).

Tested (simulated portal: `@admin` in a Matrix room ↔ Bens Chat user `bridgetest`): Matrix→Bens Chat (`admin: hello from whatsapp`), Bens Chat→Matrix as `@bc_bridgetest`, nested reply resolved via the message→chat cache, bridge-account post not forwarded (loop A), puppet's own event not re-posted (loop B), no duplicates. Puppet invite auto-accepted.

Test data created in the user's dev Bens Chat DB: user `bridgetest` (password `bridgetest`) and chat `Mom (test portal) (WhatsApp)` owned by t0.

### Decisions / deviations made in session 2
- **No ruma**: Matrix types are plain `serde_json` (we only touch ~6 endpoints and 2 event types); smaller build. Add ruma if the event handling grows in phase 5.
- **Bridge runs in compose, not on the host**: the dev box's firewall drops container→host traffic, so tuwunel can't reach a `cargo run` bridge on the host. The bridge reaches the backend as `http://app:8081` (`BENS_CHAT_URL` in compose); the shared crate's `Bot` reads the same variable (the old localhost:9821 shim was removed 2026-12-09).
- **Dev identity**: `BENS_CHAT_USER` (default `t0`) is passed to `Bot::new(name)`, so the socket joins chats as that user. Since Path A skips the bridge account's messages, the *owner* of a bridged chat must be another user (tested with `bridgetest`). Once the shared crate reads the password from env, create a dedicated `whatsapp_bridge` account and set `BENS_CHAT_USER`/`BENS_CHAT_PASSWORD`.
- If the `Bot` thread panics (bad payload / backend down at start) the bridge exits so docker restarts it. A silent socket *disconnect* is not detectable from outside `Bot` → still needs reconnect in the shared crate.
- Puppet localparts escape usernames (`A`→`_a`, `_`→`__`, other → `=xx`), e.g. `bc_t0`.

### Decisions made in session 3 (2026-11-29)
- **Shared crate API change**: `Bot::new(name)` + `bot.no_responce(..)` (method). Bridge passes `BENS_CHAT_USER`; the "always joins as t0" warning is gone. Password still hard-coded (user moving it to env; no impact on this repo).
- **Chats, not contacts**: only conversations that have messages are bridged; contacts never messaged are not copied.
- **WhatsApp group chats are bridged** (sender-name prefix already handles multiple senders).
- **Auto chat creation**: every new portal room → Bens Chat chat created by the bridge account, owner added, mapping stored. Skip the bridge's management/status room (e.g. `WhatsApp (+1410…)`).
- **Initial copy on link**: the **50 most recent chats** from WhatsApp's history sync, each with its **last 3 messages** re-posted (oldest first, timestamped now, prefixed with the original date, e.g. `(Nov 12) Guy: …`; media → `[image] name` placeholder). No full history import.
- **Wait for the socket change**: don't build auto-create / initial copy until the user's backend socket-join change lands (no restart-based workaround).
- **Fresh start is OK**: all data is local test data. Before Phase 4 testing: remove the linked device on the phone, wipe tuwunel/whatsapp/gmessages/bridge data, re-run `setup.sh` with backfill enabled, relink. Bens Chat dev DB test data (`bridgetest`, `Brian (WA)`, `Mom (test portal)`) is the user's call.
- **Sizing (estimates)**: see Phase 6.

### Session 4 (2026-12-03): Phase 4 bridge side — auto chats + initial copy
The user's backend socket-join change landed (bens_chat `0055e4a`: `join_chats` also joins `user:<name>`; root `POST /messages` joins the creator's sockets to the new chat; `POST /user-chats` joins the added user's sockets, emits `added_to_chat`, and returns 403 unless the caller is already a participant). Built on top of it:

**`scripts/setup.sh`** — backfill on, capped (keys verified against upstream source, not guessed):
| Key (in `config/<bridge>/config.yaml`) | Value | Source |
|---|---|---|
| `backfill.enabled` | `true` | mautrix/go `bridgev2/matrix/mxmain/example-config.yaml` (default `false`) |
| `backfill.max_initial_messages` | `5` | same file (default 50); used by `bridgev2/portalbackfill.go` `doForwardBackfill` for new rooms |
| `network.history_sync.max_initial_conversations` (WhatsApp) | `50` | mautrix/whatsapp `pkg/connector/example-config.yaml` (default `-1` = all); used in `pkg/connector/backfill.go` `createPortalsFromHistorySync` |
| `network.initial_chat_sync_count` (Google Messages) | `50` | mautrix/gmessages `pkg/connector/example-config.yaml` (default 25) |
| `encryption.allow` | `false` (unchanged, still asserted) | mautrix/go example config |
Network-specific options live under `network:` (4-space indent; `mxmain/config.go` `makeFullExampleConfig`). The patch uses a small indentation-aware YAML key setter and then asserts every value above, so a renamed key fails the script. Tested against configs assembled from the upstream example files (incl. re-run idempotency); not run against the real images. `max_catchup_messages` (500, for restarts) is left at its default.

**Bridge (`bridge/src/portal.rs`, new; wired into the Path B worker in `incoming.rs`)**
- **Auto chat creation.** On a puppet invite (after auto-join), the bridge reads the room's full state as the puppet: no `m.bridge`/`uk.half-shot.bridge` state → not a portal (the mautrix management/status room) → stored in `ignored_rooms`; `m.room.create` type `m.space` (bridgev2's personal filtering space) → ignored too. Network = `m.bridge` `protocol.id` (fallback: bridge bot localpart). Title = `m.room.name` (fallback: other members' display names, then `Chat`) + ` (WhatsApp)` / ` (Google Messages)`. Owner = the Bens Chat user whose puppet was invited (`users` table, written by `link`). Then: `POST /messages` (`parent_id: null`, `{"title"}`) as the bridge account → mapping stored immediately → `POST /user-chats` for the owner (skipped if the owner *is* the bridge account). DMs and groups alike.
- **Initial copy.** Scheduled `INITIAL_COPY_DELAY_SECS` (default 30) after the chat is created, because mautrix backfills *after* creating the room and inviting the puppet (`portal.go` `createMatrixRoomInLoop` → `doForwardBackfill`). It runs inside the same worker (`tokio::select!` between the transaction queue and a timer), so it never races live handling. It fetches the newest 50 `m.room.message` events (`GET /rooms/{id}/messages?dir=b&filter={"types":["m.room.message"]}` as the puppet), drops puppet senders and edits, and posts oldest first: the last **3** from before the chat existed as `(<Mon D>) <name>: <text>` (UTC date; media → `[image] name` etc. via the existing `body_text`), then anything that arrived since, without the date. Each post records its event id (`messages.event_id`).
- **"Before the chat existed"** = `origin_server_ts` older than the invite event's timestamp (stored as `chats.created_at`). mautrix sends backfill with the original timestamps (appservice `ts` massaging), so backfill is older than the invite.
- **Live path changes** (`on_message`): while a chat's copy is pending, its room's messages are left to the copy; afterwards, events older than `created_at` are skipped (late backfill), and recorded event ids are skipped (copied messages re-delivered via transactions).
- **Restart safety** (migration `0002_auto_chats.sql`): `chats.owner_added` (failed `POST /user-chats` retried on startup), `chats.copy_after`/`copy_attempts` (pending copy survives restarts; failed copy retried every minute, 5 attempts), posted event ids skipped on retry, `ignored_rooms` (management room / space / `unmap`ped rooms never get a chat). On startup the worker also sweeps every puppet's joined rooms and creates chats for unmapped, un-ignored portals (covers invites that failed, e.g. backend down). `add_participant` treats "duplicate key" (already a participant) as success.
- CLI: `map` clears an ignore; `unmap` adds one; usage text no longer says to restart.
- Unit tests (`cargo test` in `bridge/`): room classification, copy planning (order, 3-cap, puppet/edit filtering, live vs history), date formatting.

**Deviations / known limits**
- `backfill.max_initial_messages` is 5 (not 3) so that a non-text event or an edit among the latest doesn't leave fewer than 3 copyable messages; only 3 are ever posted.
- If tuwunel ignored the appservice `ts` parameter, backfilled events would carry "now" timestamps: they'd count as post-creation messages and up to 5 per chat would be posted without the date prefix (still no duplicates). **Verify on the first relink** (see below).
- A crash between `POST /messages` and storing the mapping leaves an orphan Bens Chat chat and a second one is created on restart (tiny window).
- Messages in the copy are timestamped "now" in Bens Chat (by design); the date prefix is UTC.
- `docker-compose.yml` doesn't set `INITIAL_COPY_DELAY_SECS`; raise it if large history syncs take longer than 30 s to backfill a room.

**How to test (fresh start, per the session-3 decision)**
1. On the phone: WhatsApp → Linked devices → remove the old bridge device.
2. `docker compose down`; wipe state: `data/tuwunel/`, `data/bridge/`, and the bridge DBs in `config/whatsapp/` + `config/gmessages/` (`*.db*`; they're root-owned — e.g. `docker run --rm -v "$PWD/config:/c" alpine sh -c 'rm -f /c/whatsapp/*.db* /c/gmessages/*.db*'`). Keep `.env` (or delete it too and also delete `config/*/registration.yaml` + `config/registrations/` for fresh tokens).
3. `scripts/setup.sh` — must finish with `ok: config/whatsapp` / `ok: config/gmessages`; a failure names the missing key. Check: `grep -n "max_initial_conversations\|^    enabled: true\|^    max_initial_messages" config/whatsapp/config.yaml`.
4. Backend running with the socket-join change; `docker compose up -d --build`; restart tuwunel if registrations changed.
5. Relink: `docker compose exec -it bridge /bc-bridge link whatsapp <bens_user>` and scan the QR. History sync arrives over ~1–2 min (`dispatch_wait: 1m`).
6. Watch `docker compose logs -f bridge`: `created Bens Chat chat for portal` per conversation (≤ 50), `not bridging room … management room?` for the status room and `space` for the personal space, then ~30 s later `initial copy done messages=N`.
7. In Bens Chat (frontend open, no reload): each chat appears (`added_to_chat`) with ≤ 3 messages `(Nov 12) Name: …` oldest first. `docker compose exec bridge /bc-bridge chats` lists the mappings.
8. Send a WhatsApp message into a bridged chat → appears once without a date prefix; reply from Bens Chat → arrives on WhatsApp. `docker compose restart bridge` → nothing re-posted, no new chats.
9. Verify the timestamp assumption: copied lines should show the *original* dates; if they show today's date or arrive with no date prefix, tuwunel ignored `ts` (see deviations).
10. `docker stats` during and after the history sync; record the spike in Phase 6.

### Session 5 (2026-12-04 → 12-07): first real test of Phase 4
- **Result:** ~15 chats auto-created with correct original dates, round trip works. WhatsApp's first history sync held 61 conversations but mautrix only made portals for 16 (the ones with recent stored messages) — expected, not a bug.
- **Missing chat** (`Brian (WA)`, 2nd most recent): the wipe hadn't happened, so `data/bridge/bridge.db` still mapped Brian's (reused) portal room to a Bens Chat chat that died with the Bens Chat DB → skipped as "already bridged". Fixed by deleting the 2 stale `chats` rows (+ their `messages`) and restarting: the startup sweep created the chat. **Lesson:** a fresh start must wipe `data/bridge/` *and* `data/tuwunel/` together, and whenever the Bens Chat DB is wiped, `data/bridge/` must be wiped too (mappings point at Bens Chat ids). `docker compose down -v` does nothing here — everything is bind mounts.
- **Outgoing didn't work:** the shared crate's `BASE_URL` had been switched to production (`https://bens-chat.team-stingray.com`, bens_chat `43bc654`), so the bridge's `Bot` socket was listening on **prod** as `t0`. The user switched it back to `localhost:9821` locally (uncommitted) → works. Proper fix stays on the blockers list (URL from env).
- `docker-compose.yml`: `RUST_LOG` is now `${RUST_LOG:-bc_bridge=info}`, so `RUST_LOG=bc_bridge=debug docker compose up -d bridge` works.
- **Edits are lost:** Meta AI streams its answer as one message + ~15 `m.replace` edits (up to ~2,000 chars); the bridge skips edits (`incoming.rs`), so only the first fragment (`To break into tech in`) reached Bens Chat. Same for any human edit. Agreed fix: real edits (Phase 5 → "Edits"). Meta AI also sends a few empty-body `m.room.message` events (citations) — the bridge should skip empty bodies.

### Session 6 (2026-12-12): in-app linking tested, relink handover, split portals
- **In-app linking works** (`t4`, pairing code) after `docker compose pull whatsapp` (Dec 3 image: `missing <link_code_pairing_wrapped_primary_ephemeral_pub>` on the phone's reply; many failed attempts may also have rate-limited). Earlier attempts used `4107397474` without the `1` → read as `+41` (Switzerland) → "can't link device". Fixed 2026-12-13 (`src/phone.rs`): the pairing-code message names the number and country (`+1 4107397474 (US/Canada)`); unknown country codes and numbers with a 0 right after the country code (the `+41 07…` mistake; Italy etc. excepted) are refused with a hint; `cancel` aborts a pending login (drops the bridge's open request to mautrix; whether mautrix also kills the code immediately is untested — otherwise it expires on its own after ~3.5 min).
- **Relink bug, fixed:** mautrix reuses portal rooms when the same WhatsApp account logs in again (here: phone previously linked as `bridgetest`, now `t4`); the bridge saw them as already mapped and created nothing. `portal::auto_create` now hands a mapped room to the new user when the old owner's puppet is no longer joined (mautrix kicks it on logout): new chat + initial copy, old mapping and its message ids deleted, a note posted in the old chat. If the old puppet is still joined (shared group portal) it logs a warning and skips. Verified live: 12 rooms moved from `bridgetest` to `t4` on restart via the startup sweep.
- **`bridge.split_portals: true`** in `setup.sh` (both bridges): with the default `false`, a WhatsApp group shared by two Bens Chat users is one room, so the second user never gets a chat. mautrix calls flipping it with existing portals irreversible, so `setup.sh` refuses while `<bridge>.db` exists and the setting is off — needs the fresh start (Phase 4 test steps). **Not yet applied to the running stack.**
- ~~WhatsApp Status Broadcast gets a chat~~ → fixed 2026-12-13: `network.enable_status_broadcast: false` in `setup.sh`. ~~`tuwunel` shows `unhealthy`~~ → fixed: the image's healthcheck (`tuwunel --health-check`) didn't get our config; compose now sets `TUWUNEL_CONFIG`.

### Session 7 (2026-12-13): dedicated bridge account + fresh start
- Bridge account is now **`msg_bot`** (exists on prod; created locally via `POST /users` with the same password). `BENS_CHAT_USER` / `BENS_CHAT_PASSWORD` are **required** (no `t0`/`aaa` fallback) and live only in the git-ignored `.env`; `config.rs` copies the password into `BOT_PASSWORD` for the shared crate's socket. Users link by adding **`msg_bot`** (not `t0`) to a chat.
- Fresh start done locally (needed because existing chats were created by `t0`, so `msg_bot` couldn't post/edit there, and for `split_portals`): t4's WhatsApp login was already `BAD_CREDENTIALS` and was logged out via provisioning; `data/tuwunel`, `data/bridge`, bridge DBs wiped; `setup.sh` re-run → `split_portals: true` on both bridges. Stack up, bridge `bot socket connected as msg_bot`. Relinked as `t4` 2026-12-13: 15 chats posted by `msg_bot`, messages both ways with friends, Meta AI edits grow in place (coalesced into one PATCH). Old `t0`-created chats remain in the local Bens Chat DB (leftovers, not bridged). **Production: back up `data/bridge/` with Postgres; never wipe one without the other** (the bridge DB maps rooms → Bens Chat chats; losing it duplicates every chat).
- bens_chat (user's side): `POST /users` returns the new user's `password_hash` in its response — reported.

### Session 8 (2026-12-13): shared crate from crates.io, Bens Chat via Cloudflare
- `bens-chat-shared = "0.2.4"` from crates.io (bridge + test_bot); the image no longer needs the bens_chat repo.
- **Decided:** the bridge reaches Bens Chat through the public URL (Cloudflare), not a shared Docker network, so the bridge stack (bridge + tuwunel + mautrix, which must stay together on their private network) can later move to its own VM. Cost: ~20–80 ms per request, and Cloudflare bot protection must not challenge it (runbook step 5). Security unchanged: HTTPS, JWT and membership checks as for any client. Local dev keeps the direct network via `docker-compose.local.yml`, which also builds the bridge from source (`bc-bridge:dev`); the server only pulls `maxthemerman/bc-bridge:<version>` from Docker Hub. Verified: the image has CA certs + libssl (both TLS stacks in use: rustls for reqwest, OpenSSL via rust_socketio); a real HTTPS run is first done on the server.

### Findings for later phases
- **Google Messages login is cookie-based now**: the gmessages bridge only offers the `google` flow (`cookies` step: SSID, APISID, SAPISID, OSID, … from accounts.google.com), then an emoji confirmation on the phone. No QR flow. The CLI prompts for the cookies, but an in-app UX will need a browser-side cookie grab or a manual paste form. Not tested.
- WhatsApp offers `qr` and `phone` (pairing code) flows.

## Goal

A Beeper-like setup: users of **Bens Chat** (the user's own Rust chat app) see their WhatsApp and Google Messages (SMS/RCS) conversations inside Bens Chat, and can reply from there.

- A message sent in a bridged Bens Chat chat → forwarded to WhatsApp / Google Messages.
- A message arriving on WhatsApp / Google Messages → posted into the matching Bens Chat chat.

## Hard requirements from the user

1. **Minimal RAM/CPU** — it will run on a small paid VPS. Target total stack < ~250 MB RAM idle.
2. **Prefer prebuilt Docker images and existing libraries.**
3. **Custom logic is written in Rust.**
4. **Do not modify the shared crate (`/home/mgs/bens_chat/shared`) or the chat app backend.** The user is making those changes themselves. If something is needed there, document it and tell the user — don't implement it.
5. Fire-and-forget, event-driven design: two independent paths (outgoing and incoming); nothing blocks waiting on a human.

## Key paths

| Path | What |
|---|---|
| `/home/mgs/matrix/` | **This project.** All new code/config goes here. |
| `/home/mgs/matrix/setup_ui/` | User's Dioxus web app for the setup website (Option B); `dx bundle --web --release` → static `public/` served by the bridge. The user writes the pages. |
| `/home/mgs/matrix/test_bot/` | User's working example: `Bot::new(name).no_responce(..)` printing every incoming message (name from `BENS_CHAT_USER`, default `t0`; it is the user's example, not part of the bridge). |
| `/home/mgs/bens_chat/shared/src/lib.rs` | Shared crate `bens-chat-shared` (structs + `Bot`). Read-only for us. |
| `/home/mgs/bens_chat/backend/src/` | Chat app backend (axum + socketioxide + Postgres). Read-only for us. |

Depend on the shared crate from crates.io: `bens-chat-shared = "0.2.4"` (since 2026-12-13; `Cargo.lock` pins the exact version). The source is still `/home/mgs/bens_chat/shared`.

## How Bens Chat works (findings from reading the code)

- **Backend**: axum on `http://localhost:9821`, Postgres, socket.io via `socketioxide`.
- **Auth**: `POST /auth/login` `{username, password}` → `{status, payload: {token, username}}`. Protected routes take `Authorization: Bearer <jwt>`.
- **Messages are a tree** (Reddit/WhatsApp-reply style):
  - A **chat = a root message** (`parent_id = NULL`, content usually `{"title": "..."}`). Its `message_id` is the chat id.
  - A reply's `parent_id` is the message it replies to — **not necessarily the chat root**.
  - Backend computes the root via `get_root_chat_id` (uses an `ancestors` column not exposed in the shared `Message` struct).
- **Message struct** (`bens_chat_shared::Message`): `message_id: Uuid, sender_name: String, parent_id: Option<Uuid>, content: serde_json::Value, sent_at`.
- **Content** is JSON, matching `SendableContent` (untagged): `{"text": ..}`, `{"url": ..}` (image), `{"title": ..}`, Connect4 board, unsupported.
- **Sending**: `SendMessage { sender_name, parent_id, content }.send(token, url)` → `POST /messages`. **The server ignores `sender_name` and uses the JWT user** (trusted).
- **Creating a chat**: `POST /messages` with `parent_id: null` → creates root message + adds the poster as participant.
- **Adding a participant**: `POST /user-chats` `{chat_id, user_name}`.
- **Reading a chat**: `GET /messages?parent=<chat_id>` → root + entire subtree, ordered by `sent_at` (requires membership).
- **Realtime**: the client connects socket.io namespace `/` with `auth: {token: <jwt>}`; the server validates it, joins the socket to `user:<name>` and to every chat room of that user, and joins it to new chats when the user is added (`added_to_chat`) or creates one. No `join_chats` event any more (bens_chat `02126d9`). New messages: `new_message` `{"res": "success", "data": <Message>}`; edits: `update_message` with the bare `Message`.
- **`Bot::new(name).no_responce(F)`** (method, consumes the `Bot`, never returns) where `F: Fn(Message) + Send + 'static`: logs in as `name` with `BOT_PASSWORD` (fresh JWT on every connect), connects with the async `rust_socketio` client on a private runtime, calls `F` on the calling thread for each `new_message`, and reconnects on close/error (3 s pause, login retried, no panics). Server from `BENS_CHAT_URL` (default prod). Missed messages while disconnected are not replayed.

## Architecture

```
            Bens Chat backend (:9821)
                 ▲            │ socket.io new_message
   POST /messages│            ▼
┌───────────────────────────────────────────────┐
│ bridge service (Rust, this repo)              │
│                                               │
│  Path A (outgoing): Bot::no_responce thread   │
│    → mpsc channel → per-chat ordered worker   │
│    → Matrix client-server API (as puppet)     │
│                                               │
│  Path B (incoming): axum appservice endpoint  │
│    PUT /_matrix/app/v1/transactions/{txn}     │
│    → map room→chat → SendMessage::send()      │
└───────────────────────────────────────────────┘
                 ▲            │ Matrix appservice API (private docker network)
                 │            ▼
           Tuwunel homeserver (Rust, federation OFF)
                 ▲            │
                 │            ▼
   mautrix-whatsapp     mautrix-gmessages      (official prebuilt images, SQLite)
        │                      │
     WhatsApp          Google Messages (Android phone)
```

The bridge service is a **standalone binary** (like `test_bot`), not embedded in the backend. It talks to Bens Chat as a normal client.

### Components

| Component | Choice | Notes | Est. RAM |
|---|---|---|---|
| Homeserver | **Tuwunel** (Rust conduwuit fork; Continuwuity is the alternative fork) | Single binary, embedded RocksDB. Federation disabled. Not exposed publicly. Verify current image name/tag in its docs. | 30–80 MB |
| WhatsApp | **mautrix-whatsapp** `dock.mau.dev/mautrix/whatsapp` | bridgev2, SQLite DB. | 30–80 MB |
| Google Messages | **mautrix-gmessages** `dock.mau.dev/mautrix/gmessages` | bridgev2, SQLite DB. | 20–50 MB |
| Bridge service | Rust, this repo | ~5–15 MB, distroless/scratch image. | 5–15 MB |

Resource settings: federation off, SQLite (no Postgres for bridges), history backfill limited (50 chats, few messages — Phase 4), disable bridge↔Matrix E2EE (all on one private network).

### Bridge service — Rust stack

- `tokio` (current-thread runtime), `axum`, `ruma` (appservice + client API types; do **not** use deprecated `matrix-sdk-appservice`), `reqwest` (rustls), `sqlx` + SQLite, `serde`, `tracing`.
- Release profile: `lto = true`, `strip = true`, `codegen-units = 1`, `opt-level = "z"` or `3` (measure).
- It is a **Matrix Application Service**: registers an exclusive user namespace (e.g. `@bc_.*:<server>`), receives events pushed by the homeserver (no `/sync` loop), and can act as any user in its namespace via `?user_id=` masquerading.

### Identity mapping

- Bens Chat user `alice` ↔ Matrix puppet `@bc_alice:<server>`. That Matrix user is the one logged into mautrix-whatsapp / gmessages for alice.
- The bridge posts into Bens Chat as a dedicated account (e.g. `whatsapp_bridge`), which is a participant in every bridged chat.
- Remote senders (esp. groups) are shown by prefixing text: `Mom: hey`.

### State (SQLite, bridge service)

- `users`: bens_chat_user ↔ matrix_user_id
- `chats`: bens_chat_chat_id (root message id) ↔ matrix_room_id ↔ network ↔ owner user
- `messages`: bens_chat_message_id ↔ matrix_event_id ↔ chat_id (dedupe, reply mapping, chat lookup)
- `txns`: processed appservice transaction ids (homeserver retries)

## Correctness rules (must implement)

1. **Loop A (WhatsApp → Bens Chat → WhatsApp):** Path A must skip any message where `sender_name == <bridge account>`. Server-enforced, so reliable.
2. **Loop B (Bens Chat → Matrix → Bens Chat duplicate):** Path B must ignore Matrix events sent by our own puppets (`@bc_.*`) / events whose txn id we generated.
3. **Ordering:** the `Bot` callback only pushes onto an mpsc channel and returns. A worker per chat (or single worker) drains in order. Never `tokio::spawn` each send independently.
4. **Chat lookup for replies:** `new_message` lacks the root chat id. Until the backend adds it, keep a `message_id → chat_id` cache: on startup load each bridged chat via `GET /messages?parent=<chat_id>`; add every message seen/sent. Unknown parent → refetch or log and drop.
5. **Idempotent transactions:** record appservice txn ids; return 200 fast; skip duplicates.
6. **Never panic on bad input**; log and skip. Log failed sends (later: surface failure in UI).
7. Running the sync `Bot::no_responce` alongside tokio:
   ```rust
   let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Message>();
   std::thread::spawn(move || Bot::new(name).no_responce(move |m| { let _ = tx.send(m); }));
   ```

## Phases

### Phase 1 — Infra
- `docker-compose.yml` with Tuwunel, mautrix-whatsapp, mautrix-gmessages on a private network.
- `config/tuwunel.toml`, `config/whatsapp/config.yaml`, `config/gmessages/config.yaml`, `config/registrations/*.yaml` (generate bridge configs with the images' generate step, then edit).
- Federation off; SQLite; backfill limited; E2EE off; bridge permissions allow the local server's users.
- `scripts/setup.sh` to generate secrets/registrations.
- **Done when:** the user can log into the homeserver with any Matrix client, link WhatsApp via the bridge bot QR, and send/receive a message. Record measured idle RAM (`docker stats`) here.

### Phase 2 — Bridge service skeleton (`/home/mgs/matrix/bridge/`)
- Cargo project, depends on `bens-chat-shared` (by path until 2026-12-13, now crates.io).
- Appservice registration YAML for the bridge service; axum endpoint for transactions; puppet user provisioning (register `@bc_*` users via appservice).
- SQLite schema + migrations.
- `Bot::no_responce` thread → channel → worker (logs only for now).
- Config via env vars (homeserver URL, as/hs tokens, Bens Chat URL + bridge account creds).
- Multi-stage Dockerfile → distroless; add to compose.

### Phase 3 — Text both directions (existing chats)
- Mapping for a manually configured chat ↔ portal room (seed via CLI/env/SQL).
- Path A: `{"text"}` → `m.room.message` `m.text` in the portal room as the user's puppet. `{"url"}` → send as link for now. Skip title/Connect4.
- Path B: `m.room.message` from remote ghost users → `SendMessage` with `parent_id = chat_id`, content `{"text": "<name>: <body>"}`.
- All correctness rules above.
- **Done when:** a message typed in Bens Chat arrives on WhatsApp and a reply appears back in Bens Chat, with no echoes/duplicates.
- Needs the user's env-var login change to run as the dedicated bridge account (can test as `t0` before).

### Phase 4 — Account linking + auto chat creation + initial copy — **bridge side built (session 4)**; in-app linking UI open
- Proxy the bridgev2 provisioning API (`/_matrix/provision/v3/login/...`, verify against mautrix docs) so a user can link WhatsApp / Google Messages from Bens Chat (QR / pairing code shown in the app).
- When the bridge invites the puppet to a new portal room (DMs **and groups**; skip the bridge's management room): create a Bens Chat chat (`POST /messages`, `parent_id: null`, `{"title": "<name> (WhatsApp)"}`), add the user via `POST /user-chats`, store mapping.
- **Initial copy**: enable mautrix-whatsapp backfill in `setup.sh`, capped to the **50 most recent conversations** and a few messages each. For each new portal, the bridge fetches the room's last **3** `m.room.message` events via the client-server `/messages` API and posts them oldest first as `(<orig date>) <name>: <text>`, recording their event ids so they aren't re-posted when they also arrive via transactions. Then relink (history sync is only sent at link time) — fresh start per the session-3 decisions.
- **Done (session 4)** — auto chat creation, initial copy and the backfill cap; details and test steps under "Session 4" above. Remaining: in-app linking (below).
- *(Resolved)* **Was waiting because:** Bens Chat sockets only join chat rooms at `join_chats` time. After the bridge creates a chat, neither the bridge's `Bot` socket nor the user's open frontend receives messages for it until reconnect, and `Bot::no_responce` doesn't expose the socket to re-emit `join_chats`. Agreed fix (user implements, backend): on `join_chats` also join the socket to a personal room `user:<name>`; when `POST /user-chats` adds a user, server-side join every socket in `user:<name>` to the chat's room (same for the creator when a root message is posted); optionally emit `chat_added` to `user:<name>` for the frontend. Trigger is "user added to chat", not root-message creation, because the bridge adds the owner *after* creating the root.
- Also the place to decide the UX for login (where the QR is shown in Bens Chat).

#### In-app linking — Option A: setup chat with the bridge account (built 2026-12-09)
Decided 2026-12-09: a chat with the bridge account first (no backend/frontend work); a settings-page button (Option B: bridge endpoints + backend proxy route + frontend modal) later, reusing `provision.rs`.
- **User flow:** make a chat, add `msg_bot` (the bridge account; was `t0` before 2026-12-13), send `connect whatsapp +1 555 123 4567` → the bridge replies with an 8-character pairing code → on the phone: WhatsApp → Settings → Linked devices → Link a device → "Link with phone number instead" → enter it → bridge replies "✅ WhatsApp connected", and Phase 4 creates the chats. Works on a phone (a QR can't be scanned from the same phone).
- **Commands** (case-insensitive, optional leading `/`): `help`; `cancel` (2026-12-13); `connect whatsapp <number>` (also `link wa …`; number needs the country code, normalised to `+digits`, 8–15 digits); `whatsapp status` / `status`; `disconnect whatsapp`. Anything else is ignored. Only messages in **non-bridged** chats with a `parent_id` and a `text` are looked at (`outgoing.rs` → `setup::handle` when `resolve_chat` finds no mapping); the bridge account's own messages are ignored. Replies go to the same parent.
- **Code:** `src/provision.rs` = mautrix provisioning v3 client (`flows`, `start`, `submit`, `logins` via `/whoami`, `logout` via `/logout/{id}`), shared with `bc-bridge link` (refactored onto it). `src/setup.rs` = command parsing, phone normalisation, the `phone` login driven in a background task (10-min cap), one login at a time per user (`State.linking`). `ensure_puppet` records the user → puppet mapping before the login so invites are recognised.
- Verified against the running mautrix-whatsapp: `/whoami` returns `logins[]` (`id`, `name`, `state.state_event`), `phone` flow's first step is `user_input` with field `phone_number`. Not yet seen live: the `display_and_wait` step (`type: "code"`) and `complete` — confirm on the first real test.
- Tests: `setup::tests::{parses_commands, phones}`.
- **Caveats / later:** the pairing code is posted in the chat, so anyone else in it sees it (help text says to use a 1:1 chat with the bridge). The user has to add `msg_bot` themselves; creating the setup chat at signup would need a backend change. `disconnect` → mautrix may clean up portals; relinking could then create duplicate chats (untested). Google Messages now also links in-app: **connect gmessages** opens the Google-account cookie flow, walks through pasting a browser cURL/Cookie header, and shows the confirmation emoji; Google has retired QR pairing. CLI `link gmessages` still works. Pairing-code phishing (someone requests a code for another person's number and convinces them to type it) is inherent to WhatsApp's flow; WhatsApp warns the phone owner.
- **Test:** as your own Bens Chat user (not linked yet, or `disconnect whatsapp` first): new chat → add `msg_bot` → `help` → `connect whatsapp +<number>` → enter the code → watch `docker compose logs -f bridge` for `setup command`, `whatsapp linked`, then `created Bens Chat chat for portal`.

#### In-app linking — Option A2: `msg_bot` as an AI chat assistant (proposed 2026-12-19, not started)
**Why:** when the app was shown to people, they talked to `msg_bot` in plain language ("hi, how do I connect my WhatsApp?") instead of sending keywords like `help`, and anything that isn't a command is ignored today. Make `msg_bot` a chatbot (Claude) that understands normal messages, calls tools to do the linking, and walks the user through finding the button in WhatsApp.
- **Where it gets built — probably Bens Chat, not the bridge (user, 2026-12-19):** the user expects to build this in Bens Chat itself (an AI assistant chat in the app), so it is listed under the user's items below. Then the bridge only has to expose the linking actions as tools the Bens Chat assistant can call: e.g. a small authenticated HTTP API on the bridge (`POST /link/whatsapp {phone}`, `GET /link/status`, `POST /link/cancel`, `POST /link/disconnect`), with the Bens Chat user taken from a token the backend signs, never from the request body. The bridge still posts the pairing code into the chat itself. The rest of this section (flow, tools, system prompt, limits) applies wherever it is built; if it ends up in the bridge, it plugs in as described next.
- **User flow:** user writes anything to `msg_bot` → the assistant explains what it can do and asks for their WhatsApp number (with country code) → calls `connect_whatsapp` → the bridge posts the pairing code → the assistant explains where to enter it, step by step, and answers follow-ups ("I can't find Linked devices", "it says the code is wrong") → "✅ WhatsApp connected" as now.
- **Where it plugs in:** same entry point as Option A (`outgoing.rs` → `setup::handle` for non-bridged chats with `msg_bot`). Keep the existing keyword parser as a fast path: an exact command still runs directly (no API call); everything else goes to the assistant. If the API key is missing or the API is down, fall back to today's behaviour plus a short "send `help`" reply.
- **Tools (thin wrappers over `setup.rs` / `provision.rs`, no new linking logic):**
  - `connect_whatsapp(phone_number)` — normalise and validate in code (as `setup::phones`), start the phone login. The **bridge posts the pairing code itself**, word for word; the model only gets "code sent" back, so it can never mistype the code.
  - `whatsapp_status()` — linked / not linked / linking in progress.
  - `cancel_linking()`.
  - `disconnect_whatsapp()` — only after the user has clearly confirmed; the bridge also asks for a yes before it acts.
  - Every tool acts on the **sender of the message** (taken from the Bens Chat message, never from the model's arguments), so a prompt can't make it act on someone else's account.
- **System prompt content:** what Bens Chat and the bridge do; the exact steps to find the linking screen — Android: WhatsApp → ⋮ (top right) → Linked devices → Link a device → "Link with phone number instead"; iPhone: WhatsApp → Settings (bottom right) → Linked devices → Link a device → "Link with phone number instead"; the code expires after a few minutes; the number needs the country code; tips for "wrong code" / "too many attempts"; recommend a 1:1 chat with `msg_bot` because the code is visible to everyone in the chat. Stay on topic (linking and using the bridge); politely decline anything else. Reply in the user's language. Short messages (it's a chat).
- **Conversation memory:** last ~20 messages of the setup chat (in memory per chat, or re-read from Bens Chat), capped by size. Linking state comes from `State.linking` / `whatsapp_status`, not from what the model remembers.
- **Implementation notes:** Rust has no official Anthropic SDK → raw HTTP (`reqwest`) to `POST /v1/messages` with a hand-written tool loop (max ~5 rounds per user message). Tools with `strict: true`, `tool_choice: auto` (forced tool choice is rejected on current models), `thinking: {type: "adaptive"}` with low effort for chat, check `stop_reason` (including `refusal`) before using the reply. Config in the git-ignored `.env`: `ANTHROPIC_API_KEY`, optional `CLAUDE_MODEL` (default `claude-opus-5-5`; `claude-haiku-5-5` is much cheaper and probably enough for this — **user's decision**). Per-user rate limit (e.g. 30 messages/hour) and a daily spend cap so a chatty or malicious user can't run up the bill. Log tool calls, not message text.
- **Optional:** send a greeting when a user adds `msg_bot` to a chat (needs the bridge to see "user added to chat" events). Later, the same assistant could answer "why didn't my message arrive?" using bridge status.
- **Open questions for the user:** which model (cost vs quality); keep the keyword commands visible in the help text or hide them; store setup-chat history or keep it in memory only.
- **Tests:** unit tests for tool argument validation and the "acts only on the sender" rule; a mocked-API test of the tool loop (connect → code posted by bridge → status); manual test on real WhatsApp with a non-technical message like "hey can you connect my whatsapp".

#### In-app linking — Option B: setup website served by the bridge (decided 2026-12-27; bridge side built 2026-12-27, not tested live)
**Decided (user, 2026-12-27):** linking moves to a website. The user enters their Bens Chat login and their WhatsApp number on a web page; the bridge does the linking and then creates the proxy chats exactly as today (Phase 4). The site is a **Dioxus** web app (`setup_ui/`, started by the user) built with `dx bundle --web --release` into a static `public/` folder, which the **bridge's own axum server serves** (one binary, monolithic). The page's form posts to JSON endpoints on the same server, which call the existing linking code. WhatsApp first; Google Messages was added to the site 2026-12-29 (see below). Option A keeps working (same engine); Option A2's status is unchanged (user's call).

**New user flow (WhatsApp)**
1. The user opens the setup site (e.g. `https://link.bens-chat.team-stingray.com`, hostname TBD).
2. **Sign in:** Bens Chat username + password → `POST /api/login`. The bridge checks them with Bens Chat's existing `POST /auth/login` (as `benschat.rs` does for `msg_bot`) and, on success, sets its own session cookie. Wrong login → "username or password is wrong".
3. **Status:** the page calls `GET /api/status` and shows "WhatsApp: not connected" (or "connected as +1 …" with a **Disconnect** button, which asks for confirmation).
4. **Number:** the user enters their WhatsApp number with country code → `POST /api/link/whatsapp {phone}`. The bridge validates it with the existing `phone.rs` rules (unknown country code / `+41 07…` mistakes refused with the same hints) before starting anything.
5. **Pairing code:** the page shows the 8-character code large, the number it's for with its country (`+1 4107397474 (US/Canada)`, as `describe_phone`), and the steps: Android: WhatsApp → ⋮ → Linked devices → Link a device → "Link with phone number instead"; iPhone: WhatsApp → Settings → Linked devices → Link a device → "Link with phone number instead". A **Cancel** button (`POST /api/link/cancel`) and a note that the code expires in a few minutes.
6. **Done:** once the code is entered on the phone, the page shows "✅ WhatsApp connected — open Bens Chat, your chats appear within a minute or two." Nothing changes after this point: mautrix invites the puppet to the portal rooms, `portal.rs` creates the Bens Chat chats (owned by `msg_bot`, the user added) with the initial copy, and an open Bens Chat tab gets them live via `added_to_chat`.
7. **Failures:** timeout (10-min cap, as `LINK_TIMEOUT`) or a mautrix error → message plus a **Get a new code** button. Already connected → the page says so instead of starting a login (same `clear_dead_logins` check as today). A login already running for this user (from the site or `msg_bot`) → the page picks it up and shows its current step instead of starting a second.
- Later, optional: on a computer, offer a QR code instead of the pairing code (WhatsApp `qr` flow; `qr_svg` already exists).

**Bridge side (to build)**
- **Second listener**, e.g. `SETUP_LISTEN_ADDR=0.0.0.0:29401`, with its own router. The appservice endpoints on 29400 stay private (only tuwunel reaches them); only 29401 is exposed, through the Cloudflare tunnel on the server.
- **Static files (decided 2026-12-27):** the bundled `public/` folder is **copied into the bridge's container image** (not embedded in the binary) and served directly by the bridge's axum at `/` — **no nginx or other proxy**. Directory from env `SETUP_UI_DIR` (default `/public` in the image), `index.html` as the fallback for unknown non-`/api` paths so client-side routes work. `tower-http` `ServeDir` (new dependency, `fs` feature).
- **API** (JSON, same origin, so no CORS):
  | Endpoint | Does |
  |---|---|
  | `POST /api/login {username, password}` | check with Bens Chat `/auth/login` → session cookie (`HttpOnly`, `Secure`, `SameSite=Strict`), ~1 h expiry |
  | `POST /api/logout` | drop the session |
  | `GET /api/status` | WhatsApp linked / not linked / linking in progress (as `status_one`) |
  | `POST /api/link/whatsapp {phone}` | start the `phone` login for the session's user |
  | `GET /api/link/state` | current step of the running login: `waiting`, `code {code, phone}`, `done`, `failed {message}`; the page polls it every ~2 s |
  | `POST /api/link/cancel` | as `setup::cancel` |
  | `POST /api/disconnect/whatsapp` | as `setup::disconnect` |
- **The Bens Chat user always comes from the session**, never from the request body. Sessions in memory (lost on restart → sign in again; fine).
- **Separate the linking engine from the chat:** `drive_link` (`setup.rs`) currently posts every prompt with `reply(st, job.parent, …)`. Change it to emit events (`Prompt`, `Code`, `Qr`, `Done`, `Failed`) to a sink: the **chat sink** posts them to Bens Chat as today (Option A unchanged), the **web sink** stores the latest state in the user's `ActiveLink` for `/api/link/state`. `Job.parent` becomes part of the chat sink. Answers (only needed for Google Messages later) keep using the existing `tx` channel.
- **Polling, not SSE/websocket:** simplest from Dioxus and avoids Cloudflare closing idle connections (~100 s) during the wait for the code.
- **Security:** don't log or store the password or request bodies; rate-limit `/api/login` per IP and per username (e.g. 10/15 min); the password is only forwarded to Bens Chat over HTTPS. Note: users give their Bens Chat password to the bridge's page. The cleaner long-term option is a "Link WhatsApp" button in Bens Chat that hands the bridge a token signed by the backend (backend change → user's side), which would replace step 2.
- **Compose / deploy:** expose 29401 on the bridge service (dev: `127.0.0.1:29401`; server: on the tunnel's network) and add a tunnel hostname → `bridge:29401` in the runbook (the tunnel points straight at the bridge; no nginx). **Image (decided 2026-12-27):** the Dioxus bundle goes into the same container as the bridge binary, at `/public`. The Docker build context must therefore include `setup_ui/` (or its bundled output); `scripts/release-bridge.sh` and the local `build:` in `docker-compose.local.yml` both produce an image with the site in it. Check where `dx bundle --web --release` writes its output (Dioxus 0.7: probably `setup_ui/target/dx/setup_ui/release/web/public/`).
- **Tests:** unit tests for the session/"user from session only" rule and the web sink state transitions; manual: sign in on the site, link a real WhatsApp, chats appear in Bens Chat; wrong password; bad number; cancel; timeout; already linked; disconnect.

**Dioxus app (`setup_ui/`, user's)** — currently a text input + button whose `post()` only `println!`s. Needs: sign-in form, status view, number form, code + instructions view, polling `/api/link/state`. In the browser it calls the API with relative URLs (`/api/...`) so the session cookie is sent; `println!` doesn't reach the browser console in wasm (use `web_sys::console` / `tracing` for logs) and `reqwest` or `gloo-net` work in wasm for the requests. For `dx serve` during development, either proxy `/api` to `localhost:29401` (`Dioxus.toml` `[[web.proxy]]`) or test against the bridge serving the bundle. `setup_ui/` is a plain folder of this repo (its own `.git` removed 2026-12-27). The current `post()` is a placeholder.

**Estimate:** bridge side (engine/sink split, second router, sessions, API, static serving, compose + release script) ~2–3 h of agent work; Dioxus pages on the user's side; ~1 h real-phone testing together.

**Built (2026-12-27, uncommitted):**
- **Code:** `bridge/src/web.rs` holds the router, sessions, rate limit and static serving. **The exact API contract is in its top doc comment**; build the Dioxus forms against it.
  - `setup.rs`: the engine emits `LinkEvent`s to `Sink::Chat(parent)` (the chat flow is unchanged word for word) or `Sink::Web`; state lives in `setup::Links`. `benschat.rs` has `check_login`; `main.rs` binds the second listener.
  - Every response is JSON `{"ok":…}`; errors are `{"ok":false,"error":"…"}` with 400/401/404/409/429/502.
  - `/api/link/state` returns one of `idle | waiting | code{code,phone,phone_label} | done{message} | failed{message}`. Finished results are kept for 30 min.
  - `/api/link/whatsapp` picks up a login already running for the user (`resumed:true`) instead of starting a second one.
- **Env vars:** `SETUP_LISTEN_ADDR` (default `0.0.0.0:29401`; `off` disables it), `SETUP_UI_DIR` (`/public`), `SETUP_COOKIE_SECURE` (default `true`; Chrome and Firefox accept Secure cookies on `http://localhost`, set `false` for Safari or plain http elsewhere).
- **Security:**
  - Cookie `bc_setup`: HttpOnly, SameSite=Strict, fixed 1 h.
  - Sign-in rate limit: 10 per 15 min, per IP and per username. `CF-Connecting-IP` is trusted only from a loopback or private peer; fine because the port is published on 127.0.0.1 only. `X-Forwarded-For` is ignored.
  - No password or request body is logged.
  - A web login that mautrix asks for extra input fails with a pointer to the `msg_bot` chat.
- **Image:**
  - `bridge/Dockerfile` has a `ui` stage that runs dx (pinned `DX_VERSION=0.7.12`, sha256-checked, x86_64 only) and copies the bundle to `/public`; the image grows by about 0.7 MB.
  - The build context is the repo root: the root `.dockerignore` is an allowlist and `bridge/.dockerignore` is deleted. `docker-compose.local.yml` builds with `context: .`.
  - The base `docker-compose.yml` sets `SETUP_LISTEN_ADDR` and publishes `127.0.0.1:${SETUP_PORT:-29401}`.
  - `release-bridge.sh` also requires `setup_ui/` and `.dockerignore` to be clean.
  - dx logs a harmless "dx and dioxus versions are incompatible" (dioxus 0.7.10 in `setup_ui/Cargo.lock`); `cargo update -p dioxus` silences it (user's call).
  - The bundle is written to `setup_ui/target/dx/setup_ui/release/web/public/` (about 710 KB, must be served at `/`).
- **Verified:**
  - `cargo test`: 25/25 pass; `clippy --all-targets` is clean.
  - Image built; in an isolated container: `/` → 200 html, an unknown route falls back to `index.html`, `.wasm` is served as `application/wasm`, `/api/status` without a session → 401, unknown `/api` → JSON 404, the appservice port is not reachable.
  - **Not verified:** a real Bens Chat sign-in (the local backend container was crash-looping during the test) and a real WhatsApp link. The release binary's RAM/size is not measured.
- **Open:** the tunnel target. The runbook says Bens Chat's tunnel goes to `127.0.0.1:9821`, so cloudflared looks host-installed → use `http://127.0.0.1:29401`. If it runs in a container, use `http://bridge:29401` on a shared network and drop the port line.

**Runbook addition (Phase 6, setup website):**
- The image already contains the site and nothing is needed on the server beyond `git pull` (for the new env var and port) plus the usual image pull.
- In the Cloudflare Tunnel, add a public hostname (e.g. `link.bens-chat.team-stingray.com`, TBD) → `http://127.0.0.1:29401`.
- Keep "Always Use HTTPS" on (the cookie is Secure). Don't put Bot Fight Mode or a challenge on `/api/*`, because the page polls every ~2 s. A WAF rate-limit rule on `/api/login` is a fine extra.
- Check on the server: `curl -sI http://127.0.0.1:29401/` → 200, then sign in from a browser.

**Dioxus pages built (2026-12-27, uncommitted):** `setup_ui/src/main.rs` covers sign in, status (signed in as / sign out), the number form, the waiting step, the code view with the Android and iPhone steps, polling `/api/link/state` every 2 s, done → status reload → "Connected as …" with Disconnect (asks to confirm), failed → message + **Get a new code**, cancel, and a note when a Google Messages login is running in the chat. A 401 at any point goes back to sign-in. New dependencies: `gloo-net`, `gloo-timers`, `serde`, `serde_json`, `web-sys`. Styles are plain CSS in `assets/main.css` (the Tailwind file is no longer linked). `Dioxus.toml` proxies `/api` to `127.0.0.1:29401` for `dx serve`. Checked: clippy (wasm32) is clean, `dx bundle --web --release` works, and every state rendered in headless Chromium against a mock API, including polling from code to connected on its own. **Not checked:** the real bridge. The running local bridge container doesn't answer on 29401 (old image, rebuild needed), and the Bens Chat backend is crash-looping because it can't resolve `db`.

**Google Messages on the site (2026-12-29):** the user pastes the `config` request (Copy as cURL) from a signed-in private window → `POST /api/link/gmessages {cookies}` → the page shows the emoji (`emoji{emoji}` state) → they tap it on the phone → connected.
- The cookies go only to mautrix (which stores them for the session): not logged, not in the bridge DB, and not in a chat, unlike Option A. An incomplete paste fails with the names of the missing cookies.
- `/api/link/state` now has `network`; `/api/link/cancel` cancels either network; `/api/status` has `gmessages`, and a mautrix bridge that is down shows as `unavailable` instead of failing the whole page.
- Google may demand a browser check (BotGuard; inferred from the log of the first real login, 2026-12-30). mautrix then sends a second `cookies` step (`botguard_token`) with a script. The site shows it (`check{script}` state), the user runs it in the console of the signed-in window and pastes the result → `POST /api/link/gmessages/check`. In the chat the login ends with a pointer to the site. A browser extension would be friendlier for other users.
- Fixed: a non-ASCII paste could panic the cookie parser (and with `panic = "abort"`, the bridge). Chrome's `$'…'` and Windows' `^"…^"` cURL quoting are understood.
- **Not tested:** a full link with a real Google account and phone (cookies are accepted; the browser check is not tried yet).

**Next steps:**
1. ~~The user writes the Dioxus pages.~~ Done (see above).
2. Fix the local Bens Chat backend (its `db` container), rebuild the bridge image (`docker compose build bridge`), then test sign-in and a real WhatsApp link through the site.
3. Commit (including `setup_ui/` and `.dockerignore`) and release.

### Phase 5 — Rich features

#### Edits (WhatsApp → Bens Chat) — agreed 2026-12-07, do this first
Goal: when a WhatsApp message is edited (a person fixing a typo, or Meta AI streaming its answer), the **same** Bens Chat message is updated in place.

**Why a new backend route:** nothing in Bens Chat can change a message by id and notify open clients. `PATCH /messages` is Connect 4 (`update_connect`, finds the newest message by `content.name` and applies a game move). The unrouted `update_message` handler also finds by `content.name`, has no sender check and emits no socket event. Fixing and routing `update_message` instead is fine, as long as it meets the requirements below.

**User's part (bens_chat repo) — do these, then tell the agent:**
1. **Backend: `PATCH /messages/:id`** (protected route; axum 0.7 path syntax. Keep the existing `PATCH /messages` = Connect 4 `update_connect` untouched).
   - Body: `{"content": {...}}` (the full new content, same shape as on `POST /messages`, e.g. `{"text": "..."}`).
   - Only the original sender may edit: `UPDATE messages SET content = $1 WHERE message_id = $2 AND sender_name = $3 RETURNING *`. No row → `404` if the message doesn't exist, `403` if it isn't theirs.
   - Response: `{"res": "success", "data": <Message>}` (same shape as `POST /messages`).
   - Then emit **`message_updated`** to the message's chat room (`get_root_chat_id` → `io.to(root_id)`), payload `{"res": "success", "data": <Message>}` — same shape as `new_message`, so clients reuse their parsing.
   - Optional: an `edited_at TIMESTAMPTZ` column set on update (migration), returned in `Message`, so the UI can show "(edited)". If added, it must be `Option` in the shared crate's `Message` so old payloads still parse.
2. **Frontend:** listen for `message_updated` on the socket; replace the message with the same `message_id` in state (text only; keep its position — `sent_at` doesn't change). Optional "(edited)" marker.
3. **Shared crate:** nothing required. (`Message` gets `edited_at` only if you add the column.) The bridge does **not** need to receive `message_updated`.
4. Restart the backend; tell the agent the route + event name (if they differ from the above).

**What the user built (bens_chat `cdec68c` + `801d598`, checked 2026-12-09) — differs from the spec above, the bridge must follow this:**
- Route: **`PATCH /messages?id=<uuid>`** (query param, not a path segment), protected. Handler `update_message` in `backend/src/axum_handelers.rs`. Body `{"content": {...}}` (full new content).
- Sender check: `UPDATE … WHERE message_id = $2 AND sender_name = $3 RETURNING *`.
- Response is always HTTP 200: `{"status": "success", "data": <Message>}` (key is **`status`**, not `res`); no matching row (missing *or* not yours) → `{"status": "failed"}`; DB error → `{"status": "error"}`. No 404/403 — the bridge must check the `status` field.
- Socket event: **`update_message`** (not `message_updated`), emitted to the root chat room; payload is the **bare `Message`** (no `{res, data}` wrapper, unlike `new_message`).
- Frontend: `App.js` listens for `update_message` → `messageUpdated` window event → `ChatView.js` replaces the message with the same `message_id` in place. No "(edited)" marker, no `edited_at` column.
- ⚠️ **Side effect: Connect 4 is broken.** `PATCH /messages` used to be `update_connect`; it now routes to `update_message`, and `Connect4Board.js` still sends `PATCH /messages?name=<game>` with `{content: colIndex}` → rejected (missing `id`). Tell the user; not ours to fix.
- The shared crate now reads `BENS_CHAT_URL` (default prod) for `login_token` and the `Bot` socket (`801d598`). The bridge sets `BENS_CHAT_URL` to its own `bc_url` at startup (`config.rs`), so the Bot and the bridge's REST calls always hit the same server; the localhost:9821 shim and `LOCALHOST_SHIM_TARGET` are deleted.

**Agent's part (bridge) — built 2026-12-09:**
- `incoming.rs`: instead of dropping `m.replace`, look up the target event (`m.relates_to.event_id`) in `messages.event_id` → Bens Chat `bc_message_id` (already recorded for live messages and the initial copy). Unknown target (e.g. edit of a message older than the bridge) → skip.
- Build the new text exactly like the original post (`<sender name>: <m.new_content body>`; keep the `(<Mon D>) ` prefix if the target was posted by the initial copy) and `PATCH /messages?id=<bc_message_id>` with `{"content": {"text": …}}` as the bridge account (it is the sender of every bridged message, so the sender check passes). Treat anything but `"status": "success"` as a failure (log + drop).
- **Coalesce bursts:** keep only the latest edit per target and send it once no new edit has arrived for ~2 s (cap ~10 s since the first pending edit), so Meta AI's ~15 edits become 1–3 PATCHes. Pending edits live in memory; on restart, late edits just arrive again via transactions or are lost (acceptable).
- Edit that arrives while the target's initial copy is still pending → let the copy post the latest text (fetch `m.new_content` via `/messages`' bundled `m.relations` / or apply after the copy).
- Skip `m.room.message` events with an empty body (Meta AI citation events).
- Edit of an edit: Matrix always points `m.replace` at the *original* event, so the mapping above is enough.
- Tests: unit tests for target lookup, text building, coalescing; manual test = ask Meta AI something long in WhatsApp, expect one Bens Chat message that grows to the full answer.

**As built (bridge):**
- `migrations/0003_edits.sql`: `messages.prefix` (the text put before the body, e.g. `(Nov 12) Mom: `) and `messages.sender` (Matrix sender). Written by `Db::record_incoming` for every live message and initial-copy message; an edit rebuilds `prefix + new body`, so the date prefix and name stay exactly as first posted. Rows from before the migration have NULLs → fallback prefix `<displayname>: `, no sender check.
- `src/edits.rs`: `edit_of` (m.replace → target + `body_text(m.new_content)`), `Pending` coalescer (`QUIET` 2 s, `MAX_WAIT` 10 s, latest text wins, memory only).
- `incoming.rs`: `on_message` routes edits to `on_edit` (target lookup via `Db::edit_target`, same room + same sender required, unknown target → skip); the worker's `select!` also wakes for the next due edit and `flush_edits` sends `BensChat::edit` (`PATCH /messages?id=`; `"failed"` → warn, not retried).
- `portal.rs`: the initial copy uses `latest_edits` over the same `/messages` page, so a message edited before/while the copy was pending is posted with its latest text. Live edits for a chat whose copy is still pending are skipped (the copy covers them).
- Empty-body events were already skipped by `body_text`.
- Tests: `edits::tests::{parses_edits, coalesces_bursts}`, `portal::tests::latest_edit_wins`.

**Test steps:**
1. ~~Rebuild the Bens Chat backend~~ — done 2026-12-09 (`docker compose up -d --build app` in bens_chat); `PATCH /messages?id=<unknown>` → `{"status":"failed"}` confirmed. Reload the frontend. (Backend restarts no longer need a bridge restart: the shared crate reconnects since `ca960f2`.)
2. `docker compose up -d --build bridge` here (done 2026-12-09; bridge starts clean, migration applied). `RUST_LOG=bc_bridge=debug` shows `edit queued`.
3. Edit a message on the phone in a bridged chat → within ~2 s the Bens Chat message changes in place (log: `edit → bens chat`).
4. Ask Meta AI something long → one Bens Chat message that grows (a PATCH every ≤ 10 s) and ends as the full answer.
5. Edit a message older than the bridge → nothing happens (debug log: `edit of a message we never bridged`).

**Later (not now):** Bens Chat → WhatsApp edits (the shared crate's `Bot` would need to forward `update_message`; the bridge sends `m.replace` as the puppet), and deletes (same pattern: `DELETE /messages/:id` + `message_deleted` ↔ `m.room.redaction`).

#### Sender names: phone number → contact name (2026-12-13)
mautrix names a ghost after its phone number (`+1415… (WA)`) until WhatsApp sends a name: address-book contacts arrive by app state sync *after* the history sync, push names with the sender's first message, and mautrix renames the ghost in a goroutine (`handlewhatsapp.go`: `events.Contact`/`events.PushName` → `syncGhost`). The bridge used to cache the first name forever, so the initial copy and early messages kept the number. `src/names.rs` now:
- updates the name cache from ghosts' `m.room.member` displayname events, and re-fetches a cached name that is still a phone number;
- when a ghost goes from a phone number to a real name, edits the Bens Chat messages already posted under the number (newest 500 of that sender, via `messages.sender`/`prefix`; pending coalesced edits are fixed in place) — migration `0004` indexes `messages.sender`.
- Limit: someone with no saved contact and no push name has no name on WhatsApp either; they stay a number. Untested live (stack was down): relink, then check that `phone number → contact name` log lines appear and numbers in the copied chats turn into names.

#### Other rich features
- Replies: Bens Chat `parent_id` ≠ chat root ↔ WhatsApp quoted reply (`m.relates_to.m.in_reply_to`).
- Images: Bens Chat uses MinIO URLs (`/minio-fetch`, `/minio-post`) ↔ Matrix media repo.
- Deletes, reactions, read receipts, typing (as Bens Chat supports them).
- Optional simplification once backend includes `chat_id` in `new_message`: drop the message→chat cache.

### Phase 6 — Deploy
- Target: **Linode 4 GB** + 1–2 GB swap; `mem_limit` on bridge containers so one can't starve Postgres; add a Linode block-storage volume for media (RustFS) when needed.
- RAM estimate for 5–10 moderate users (only the WhatsApp per-login figure is measured: +17 MB for one login): tuwunel 100–400 MB, mautrix-whatsapp ~15–30 MB/login, mautrix-gmessages ~15–25 MB/login, mautrix-meta (Instagram, possible later) ~20–40 MB/login, bc-bridge < 30 MB, Bens Chat app+Postgres+RustFS 250–450 MB, OS+Docker 300–400 MB → **~0.8–1.5 GB WhatsApp only, ~1.2–2.2 GB with all three**; history-sync spikes on first link (+100–300 MB per bridge, briefly). Re-measure with `docker stats` after each real login.
- Measured 2026-11-28 (one WhatsApp login, idle): tuwunel 31 MB, whatsapp 31 MB, gmessages 11 MB, bridge 3 MB, Bens Chat app 7 MB, Postgres 20 MB, RustFS 117 MB.
- Backups (Tuwunel DB, bridge SQLite files, bridge service DB), log rotation, health endpoint, restart policies, final RAM measurement.

### Deploying to the production server (runbook, 2026-12-13)
Bens Chat already runs there from `prod.yaml` (service `app`, port 8081; Cloudflare Tunnel → `127.0.0.1:9821`). The bridge stack runs next to it and is never exposed: tuwunel listens on `127.0.0.1:8008` only, nothing else publishes a port.
1. **`msg_bot` exists on prod** (done). It must be a normal account; users add it to a chat to link.
2. **Image and code:** nothing is built on the server. From the laptop, `scripts/release-bridge.sh` builds the bridge and pushes `maxthemerman/bc-bridge:<version>` (version from `bridge/Cargo.toml`; refuses an existing tag or uncommitted `bridge/` changes). On the server, clone this repo (compose file, `scripts/setup.sh`, `scripts/backup.sh`); `docker-compose.yml` pulls `maxthemerman/bc-bridge:0.1.0` (override with `BRIDGE_IMAGE` in `.env`). If the Docker Hub repo is private, `docker login` on the server first.
3. **`.env`** (git-ignored, `chmod 600`): run `scripts/setup.sh` once to generate secrets, configs and registrations (it also sets `split_portals`, the backfill caps and no status broadcast). Then add:
   - `BENS_CHAT_USER=msg_bot`, `BENS_CHAT_PASSWORD='…'` (required; the bridge refuses to start without them)
   - Nothing for the Bens Chat connection: the bridge uses `https://bens-chat.team-stingray.com` by default (no shared Docker network, so the bridge stack could move to its own VM). Do **not** set `COMPOSE_FILE` here; `docker-compose.local.yml` is for local dev only.
4. `docker compose pull && docker compose up -d`. Check: `docker compose ps` (tuwunel `healthy`), `docker compose logs bridge` → `bridge running … bens_chat_user="msg_bot"` and `bot socket connected as msg_bot`.
5. **Cloudflare must let the bridge through.** Its requests come from the server's IP without a browser, so Bot Fight Mode / Super Bot Fight Mode, WAF challenges or rate limits on `bens-chat.team-stingray.com` would answer with a challenge page (the bridge then logs login/POST failures, or a JSON parse error, and messages stop). Check the zone's Security settings, or add a WAF skip rule for the server's IP. Expected overhead: ~20–80 ms per request (estimate; compare `curl -w '%{time_total}'` on the public URL vs `127.0.0.1:9821/health`); the socket stays open through Cloudflare (socket.io pings every 25 s, under Cloudflare's 100 s idle limit).
6. Smoke test with one account: chat with `msg_bot` → `connect whatsapp +<number>` → chats appear → message both ways.
7. **Backups:** `scripts/backup.sh /path/to/backups` nightly (cron, e.g. 04:00; stops the stack ~10 s, keeps 14, file is `0600` because it holds `.env`), at the same time as a Postgres `pg_dump`. Restore both together: `data/bridge` maps rooms to Bens Chat chat ids, so restoring one without the other duplicates or orphans chats. Copy backups off the server.
8. **Memory limits** (compose): tuwunel 512m, whatsapp 512m, gmessages 256m, bridge 128m; logs rotate at 3×10 MB per container. Measured locally with one login: tuwunel ~90 MB, whatsapp 17 MB, gmessages 13 MB, bridge 5 MB.
9. **Updates:** the tuwunel and mautrix images are `:latest`. `docker compose pull && docker compose up -d` when WhatsApp breaks (the pairing failure on 2026-12-12 was fixed by pulling); back up first. **Bridge releases:** bump `version` in `bridge/Cargo.toml`, commit, `scripts/release-bridge.sh`, update the default `BRIDGE_IMAGE` tag in `docker-compose.yml`, then on the server `git pull && docker compose pull bridge && docker compose up -d bridge`. After a new `bens-chat-shared` release: `cargo update -p bens-chat-shared` in `bridge/` first. Roll back by pointing `BRIDGE_IMAGE` at the previous tag.
10. **Never** wipe `data/bridge` (or tuwunel / the mautrix DBs) on prod without wiping or cleaning the Bens Chat side too, and never flip `split_portals` back.

## Blockers / pending changes owned by the user (do not implement)

bens_chat `main` = `0642241` (2026-12-13, `sockets` merged): normal bridge builds work again.

| Item | Where | Needed by |
|---|---|---|
| `POST /users` returns the new user's `password_hash` in its response (live on prod) → return only the name / `{"res": "success"}` | backend | Soon (security) |
| Connect 4 broken: `PATCH /messages` goes to `update_message`; `Connect4Board.js` still calls it with `?name=` → give `update_connect` its own route | backend + frontend | User's app regression, not the bridge |
| Include `chat_id` (root id) in `new_message` payload | backend | Optional, Phase 5 simplification |
| AI chat assistant for linking (Option A2: plain-language chat, calls tools to add the phone number, explains where "Link a device" is in WhatsApp) | backend (+ bridge tool API) | Phase 4 polish, after deploy |
| Bens Chat → WhatsApp edits/deletes: the `Bot` would need to forward `update_message` (and a delete event) | shared crate (+ backend for deletes) | Phase 5 later |
| Setup website pages (Option B): sign-in, status, number, code view, polling — the bridge only serves the bundle and the `/api` | `setup_ui/` (Dioxus) | Option B |
| Optional: "Link WhatsApp" button in Bens Chat that passes a backend-signed token to the setup site, so users don't type their password into the bridge's page | backend + frontend | Option B later |

Done (for reference): `PATCH /messages?id=` + `update_message` (`801d598`); sockets joined on add (`0055e4a`); JWT socket auth (`02126d9`); bot password from `BOT_PASSWORD` + socket reconnect + no `unwrap` (`ca960f2`, `b56fda9`); membership check on nested `POST /messages` (`77e22f4`); `Bot::start` removed; RustFS creds from env, ports on 127.0.0.1 (`fe27a26`).

### Security issues reported to the user
- ~~`join_chats` accepts a bare username with no auth~~ → fixed: sockets authenticate with the JWT (`02126d9`).
- ~~`POST /user-chats` lets any authenticated user add anyone to any chat~~ → fixed in `0055e4a`.
- ~~Nested `POST /messages` doesn't verify the poster is a participant~~ → fixed in `77e22f4` (403).
- `POST /users` leaks the bcrypt hash in its response (open, see table).
- Production: `JWT_SECRET` set on the server; RustFS has real keys and listens on 127.0.0.1 only (Cloudflare Tunnel → `media-bens-chat…`).

## Risks to keep in mind
- WhatsApp/Google Messages bridges use reverse-engineered protocols: small ban risk, occasional breakage after upstream changes.
- Messages are stored unencrypted on the server (inherent to bridging).
- WhatsApp phone must come online ~every 14 days; Google Messages needs the Android phone online.
- iMessage out of scope.
