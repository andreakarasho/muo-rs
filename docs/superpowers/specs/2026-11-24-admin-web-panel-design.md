# Admin web panel — design

## Intent

A web page for the shard owner and staff, so they can watch the server and moderate players without a UO client.
The owner wants to check the server's health; staff want to see where players are and act on them.

## Goals

- **Server view**: players online, uptime, loop health (the core loop's late-wake/backoff state), time of last save;
  buttons for Save now and Broadcast.
- **Map view**: per facet, an overview image of the map with one dot per online player, refreshed every 2 s.
  Clicking a dot (or a name in a player list) opens a player panel.
- **Player panel**: name, account name, access level, location (map + x,y,z + region name), time online.
  Actions: Kick, Ban, Jail, Squelch/Unsquelch, Message.
- **Help pages**: the help page queue (`muo_engines::help::PageQueue`) as a read-only list: sender, type, message, age,
  location. Clicking one selects that player.
- **Audit log**: every action taken from the panel is logged with the staff account, the target, and the time.

## Non-goals (for now)

- A free-form command box (option B, below). Most commands need an in-game target cursor or gump, which a web page can't
  answer.
- Editing items, mobiles, or properties; account management (create/delete/change password); historical charts.
- Built-in HTTPS. Deployments that expose the panel put a reverse proxy (Caddy, nginx) in front of it.
- Handling pages (claiming/resolving a page). Viewing only.

## Anti-goals

- The panel must not let anyone do more than their game account could do in game. A Counselor who can't ban in game
  can't ban from the web.
- It must not slow the game loop: no blocking work on the loop, and no world access from the HTTP thread.
- It must not open a hole on a default install: by default it listens on localhost only.

## Approaches considered

- **A. Fixed actions (chosen).** Each button calls the same server code the matching in-game command uses, on the
  selected player. Safe, easy to audit, no confusing half-failures. Anything else still needs the game client.
- **B. Buttons plus a command box** that runs `[command` text as the staff member's character. More flexible, but
  every targeting/gump command fails in a web context. Can be added later if staff miss it.

The user chose A.

## Design

### Threading

One HTTP thread runs `tiny_http` (a new dependency: a small, synchronous server; the codebase has no async runtime).
For each request that needs game state, the thread sends a closure with `EventLoopContext::post`, which runs on the game
loop with `&mut World`. The closure replies through a `std::sync::mpsc` channel. The HTTP thread waits for the
reply with a timeout (5 s) and answers 503 if it expires. The HTTP thread never touches `World`.

Static files (the page itself, cached map images) are served without the loop.

### Configuration

Server config settings, read with `w.config.get_setting`:

- `admin.enabled` (default `false`; nothing starts unless enabled).
- `admin.address` (default `127.0.0.1:2594`).
- `admin.trustedProxy` (default empty). When a request comes from this address, the client IP is taken from the last
  `X-Forwarded-For` entry and the session cookie gets `Secure`. Otherwise `X-Forwarded-For` is ignored, so it can't be
  forged to get around the rate limit.

### Login and sessions

- `POST /api/login` with account name and password. The account lookup and access-level check run on the game loop.
  The password check uses the existing password code (`accounting::check_password`, or the password worker when it is
  enabled, so argon2 does not run on the loop).
- **Acting character** (user's choice). In game, commands check the character's level, not the account's, and the two
  can differ. So after the password check, staff pick which of the account's characters they act as. Only characters
  at Counselor or above are offered. If there is exactly one, it's picked automatically. If there are none, login fails
  with the same message as a wrong password.
- The session acts with that character's level, exactly as in game, and the character is the `from` for every action.
- Success creates a session: a random 32-byte token (hex) held in memory with the account and character ids, sent as an
  `HttpOnly; SameSite=Strict` cookie. Sessions expire after 8 h idle and are lost on restart.
- Failed logins are rate-limited per IP (e.g. 5 per minute), the way the game login is.
- Every API call re-reads the acting character's current level and the account's ban state on the loop. A demotion
  or ban takes effect immediately, and a character that drops below Counselor or is deleted ends the session.
- State-changing calls are `POST` and require the header `X-Requested-With: muo-admin`, as CSRF protection on top of
  `SameSite`.

### Actions

Each action checks the same access level as its in-game command, then calls the existing server code:

| Action | Server code |
|---|---|
| Kick | disconnect the player's NetState, as the `Kick` command does |
| Ban | as the `Ban` command: `accounting::set_banned` + kick, with a duration (see below) |
| Jail | `systems::jail::jail_player(from, player, reason)` |
| Squelch / Unsquelch | set `squelched`, as the `Squelch` command does |
| Message | send a system message to the player (Counselor) |
| Broadcast | the `BCast` command's behaviour |
| Save now | the `Save` command's behaviour |

**Levels**: each action requires exactly the level of its in-game command (e.g. `BCast` is GameMaster, `Save` is
Administrator), read from the command's registration rather than hard-coded. The in-game rules about acting only on
someone of lower level apply too.

**Shared code**: the in-game commands (`muo_commands`, e.g. `KickCommand::execute`) only act when the staff character
is online and take command arguments. Their effect is pulled out into plain functions (`kick_player(w, from, target)`
etc.) that both the command and the panel call. That restructures shipped command code without changing what it does.

**Ban duration**: in game, Ban opens a duration gump after banning. The panel asks for the duration in its own form
(including "permanent") and stores it on the account the same way the gump does.

**`from`**: the session's acting character, online or not.

### What staff can see

"No more than in game" applies to reads as well as actions:
- `account` appears in `/api/players` and the player panel only for viewers who can read a mobile's `Account` property
  in game (GameMaster).
- Hidden staff whose level is above the viewer's are left out of the map and the player list.

### Map images

There is one image per map file, so instanced maps (Practice, Hideout copies) share their file's image. The facet
picker lists only maps that have players on them, plus the main facets.

Nothing reads `radarcol.mul` yet; a reader for it is added to `muo_data`.

The first time a map file's image is requested, the server renders it from the client files:
- Each pixel covers 2×2 tiles and takes the radar colour (`radarcol.mul`) of the top static, or else the land tile.
- It reads map and statics through the existing `muo_data` tile matrix.
- The result is written as a PNG under the save directory (`Saves/AdminMaps/<map>.png`) and served from there afterwards.

Rendering runs on a worker thread, not the loop. It reads the client files itself rather than `World`. PNG encoding uses
`flate2` (already a dependency) or the `png` crate, whichever is less code.

### API (JSON)

- `GET /api/status` → online count, uptime, loop health, last save.
- `GET /api/players?map=<name>` → `[ {serial, name, account, x, y, z, map, region, online_since} ]`.
- `GET /api/player/<serial>` → the panel details.
- `GET /api/pages` → the page queue.
- `GET /maps/<name>.png` → the facet image.
- `POST /api/login` → a session, or the list of eligible characters when there are several. Picking one
  (`POST /api/login` again with the character's serial) completes the login.
- `POST /api/logout`, `/api/player/<serial>/{kick,ban,jail,squelch,unsquelch,message}`, `/api/broadcast`,
  `/api/save`.

### Page

One HTML file with inline JS and CSS, embedded in the binary with `include_str!`. No build tools or framework.
It has a login form and three areas:
- server status and actions;
- the map with dots, and the player panel;
- the page list.

It polls `/api/status` and `/api/players` every 2 s.

```
┌ Server ─────────────┐┌ Felucca ▾ ─────────────────────────┐
│ Online 42   Up 3d4h ││   ·    ·        ·                  │
│ Loop OK  Save 12m   ││      ·●Bob         ·               │
│ [Save] [Broadcast…] ││  ·         ·                       │
├ Pages (3) ──────────┤├ Bob (acct bob99) ──────────────────┤
│ Ann: stuck in wall  ││ Britain 1432,1690  online 2h       │
│ …                   ││ [Kick][Jail][Squelch][Ban][Msg]    │
└─────────────────────┘└────────────────────────────────────┘
```

### Audit log

Each action writes a `tracing` line at info level (`admin: <account> <action> <target> <args>`) and appends to
`Logs/admin.log`, so moderation stays traceable after a restart.

## Constraints

- Rust 2024, the workspace's existing crates; no async runtime.
- Game state is touched only on the loop thread.
- The existing golden/save tests must keep passing. The panel adds nothing to saves.

## Left to the builder

- The panel lives in the `muo` crate. It needs `muo_commands` (kick, ban, squelch) and `muo_engines` (the page queue),
  and both of those depend on `muo_content`, so `muo_content` can't host it.
- The time of the last save isn't tracked yet; record it when a save finishes.
- Shutdown: stop the HTTP thread from the existing `LoopHooks::shutdown` path.
- Exact loop-health numbers: whatever `CoreLoop` already tracks.
- Tests: a loop-side test for each action's access check; an HTTP test that a Player account is refused and a
  Counselor can't ban.
