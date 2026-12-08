//! The admin web panel: a page for staff to watch the server and moderate players without a client.
//!
//! One HTTP thread serves it. Anything that needs the world is posted to the game loop (`EventLoopContext::post`)
//! and the thread waits for the answer, so the world is only ever touched on the loop. Off unless `admin.enabled`;
//! it listens on `admin.address` (localhost by default). HTTPS is left to a reverse proxy named by
//! `admin.trustedProxy`. Design: `docs/superpowers/specs/2026-11-24-admin-web-panel-design.md`.

mod game;
mod map_image;

use std::collections::{HashMap, HashSet};
use std::io::{Cursor, Read, Write as _};
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use muo_server::World;
use muo_server::core_loop::EventLoopContext;
use serde_json::{Value, json};
use tiny_http::{Header, Method, Request, Response, StatusCode};

use game::Staff;

const PAGE: &str = include_str!("page.html");
const COOKIE: &str = "muo_admin";
/// Every POST must carry it: a plain cross-site form can't set a header.
const CSRF_HEADER: (&str, &str) = ("X-Requested-With", "muo-admin");
const SESSION_IDLE: Duration = Duration::from_secs(8 * 3600);
const LOOP_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_FAILED_LOGINS: usize = 5;
const FAILED_LOGIN_WINDOW: Duration = Duration::from_secs(60);
const MAX_BODY: u64 = 64 * 1024;

/// The running panel; `stop` ends its thread.
pub struct AdminServer {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl AdminServer {
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Reads the `admin.*` settings and starts the panel when it is enabled.
pub fn start(w: &mut World) -> Option<AdminServer> {
    let cfg = &mut w.config;
    let enabled = cfg
        .get_or_update_setting("admin.enabled", false)
        .unwrap_or(false);
    let address = cfg
        .get_or_update_setting("admin.address", "127.0.0.1:2594".to_owned())
        .unwrap_or_else(|_| "127.0.0.1:2594".to_owned());
    let proxy = cfg
        .get_or_update_setting("admin.trustedProxy", String::new())
        .unwrap_or_default();
    if !enabled {
        return None;
    }
    let trusted_proxy = match proxy.trim() {
        "" => None,
        p => match p.parse::<IpAddr>() {
            Ok(ip) => Some(ip),
            Err(_) => {
                tracing::error!(
                    "admin.trustedProxy '{p}' is not an IP address; the admin panel is off."
                );
                return None;
            }
        },
    };
    let server = match tiny_http::Server::http(&address) {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("The admin panel could not listen on {address}: {e}");
            return None;
        }
    };
    tracing::info!("Admin panel: http://{address}/");
    let base = w.core.base_directory.clone();
    let mut panel = Panel {
        loop_ctx: w.core.loop_context.clone(),
        trusted_proxy,
        map_cache: base.join("Cache").join("AdminMaps"),
        audit_path: base.join("Logs").join("admin.log"),
        sessions: HashMap::new(),
        failed_logins: HashMap::new(),
        rendering: Arc::default(),
    };
    let stop = Arc::new(AtomicBool::new(false));
    let stopping = stop.clone();
    let thread = std::thread::Builder::new()
        .name("admin-http".into())
        .spawn(move || {
            while !stopping.load(Ordering::SeqCst) {
                match server.recv_timeout(Duration::from_millis(500)) {
                    Ok(Some(req)) => panel.handle(req),
                    Ok(None) => {}
                    Err(e) => {
                        tracing::error!("The admin panel stopped: {e}");
                        break;
                    }
                }
            }
        });
    match thread {
        Ok(t) => Some(AdminServer {
            stop,
            thread: Some(t),
        }),
        Err(e) => {
            tracing::error!("Could not start the admin panel thread: {e}");
            None
        }
    }
}

struct Session {
    staff: Staff,
    /// "account/character", for the audit log.
    who: String,
    last_seen: Instant,
}

struct Panel {
    loop_ctx: EventLoopContext,
    trusted_proxy: Option<IpAddr>,
    map_cache: PathBuf,
    audit_path: PathBuf,
    sessions: HashMap<String, Session>,
    failed_logins: HashMap<IpAddr, Vec<Instant>>,
    /// Map files whose image a thread is drawing.
    rendering: Arc<Mutex<HashSet<i32>>>,
}

type Resp = Response<Cursor<Vec<u8>>>;

fn header(name: &str, value: &str) -> Header {
    Header::from_bytes(name.as_bytes(), value.as_bytes()).expect("ASCII header")
}

fn reply(status: u16, content_type: &str, body: Vec<u8>) -> Resp {
    Response::from_data(body)
        .with_status_code(StatusCode(status))
        .with_header(header("Content-Type", content_type))
        .with_header(header("Cache-Control", "no-store"))
}

fn json_reply(status: u16, v: &Value) -> Resp {
    reply(status, "application/json", v.to_string().into_bytes())
}

fn error(status: u16, message: &str) -> Resp {
    json_reply(status, &json!({ "error": message }))
}

fn header_value<'a>(req: &'a Request, name: &str) -> Option<&'a str> {
    req.headers()
        .iter()
        .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name))
        .map(|h| h.value.as_str())
}

impl Panel {
    /// Runs `f` on the game loop and waits for its answer; `None` when the loop doesn't answer in time.
    fn on_loop<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut World) -> T + Send + 'static,
    ) -> Option<T> {
        let (tx, rx) = mpsc::channel();
        self.loop_ctx.post(move |w| {
            let _ = tx.send(f(w));
        });
        rx.recv_timeout(LOOP_TIMEOUT).ok()
    }

    /// The client's address. Behind the trusted proxy it's the last `X-Forwarded-For` hop (what the proxy saw);
    /// from anyone else the header is ignored, so it can't be forged to dodge the login limit.
    fn client_ip(&self, req: &Request) -> Option<IpAddr> {
        let peer = req.remote_addr()?.ip();
        if Some(peer) != self.trusted_proxy {
            return Some(peer);
        }
        header_value(req, "X-Forwarded-For")
            .and_then(|v| v.rsplit(',').next())
            .and_then(|v| v.trim().parse().ok())
            .or(Some(peer))
    }

    fn handle(&mut self, mut req: Request) {
        let path = req.url().split('?').next().unwrap_or_default().to_owned();
        let resp = match (req.method(), path.as_str()) {
            (Method::Get, "/") => reply(200, "text/html; charset=utf-8", PAGE.into()),
            _ => self.api(&mut req, &path),
        };
        let _ = req.respond(resp);
    }

    fn api(&mut self, req: &mut Request, path: &str) -> Resp {
        let post = *req.method() == Method::Post;
        if post && header_value(req, CSRF_HEADER.0) != Some(CSRF_HEADER.1) {
            return error(403, "Missing request header.");
        }
        if post && path == "/api/login" {
            return self.login(req);
        }
        let Some((token, staff)) = self.session(req) else {
            return error(401, "Please sign in.");
        };
        let Some(level) = self.on_loop(move |w| game::staff_level(w, staff)) else {
            return error(503, "The server is busy; try again.");
        };
        let Some(level) = level else {
            self.sessions.remove(&token);
            return error(401, "Your access has changed; please sign in again.");
        };
        match (post, path) {
            (false, "/api/status") => {
                let posted = Instant::now();
                match self.on_loop(move |w| (posted.elapsed(), game::status(w))) {
                    Some((wait, mut v)) => {
                        // How long a request waited for the loop: the loop's health as staff feel it.
                        v["loop_wait_ms"] = json!(wait.as_millis() as u64);
                        json_reply(200, &v)
                    }
                    None => error(503, "The server is busy; try again."),
                }
            }
            (false, "/api/players") => self.loop_json(move |w| game::players(w, level)),
            (false, "/api/pages") => self.loop_json(|w| game::pages(w)),
            (false, p) if p.starts_with("/maps/") && p.ends_with(".png") => {
                self.map_image(&p["/maps/".len()..p.len() - ".png".len()])
            }
            (true, "/api/logout") => {
                self.sessions.remove(&token);
                json_reply(200, &json!({}))
            }
            (true, "/api/action") => self.action(req, token, staff, level),
            _ => error(404, "Not found."),
        }
    }

    fn loop_json(&self, f: impl FnOnce(&mut World) -> Value + Send + 'static) -> Resp {
        match self.on_loop(f) {
            Some(v) => json_reply(200, &v),
            None => error(503, "The server is busy; try again."),
        }
    }

    fn session(&mut self, req: &Request) -> Option<(String, Staff)> {
        let cookies = header_value(req, "Cookie")?;
        let token = cookies
            .split(';')
            .filter_map(|c| c.trim().split_once('='))
            .find(|(k, _)| *k == COOKIE)?
            .1
            .to_owned();
        let s = self.sessions.get_mut(&token)?;
        if s.last_seen.elapsed() > SESSION_IDLE {
            self.sessions.remove(&token);
            return None;
        }
        s.last_seen = Instant::now();
        Some((token, s.staff))
    }

    fn too_many_failures(&mut self, ip: IpAddr) -> bool {
        let list = self.failed_logins.entry(ip).or_default();
        list.retain(|t| t.elapsed() < FAILED_LOGIN_WINDOW);
        list.len() >= MAX_FAILED_LOGINS
    }

    fn login(&mut self, req: &mut Request) -> Resp {
        let Some(ip) = self.client_ip(req) else {
            return error(400, "Unknown client address.");
        };
        if self.too_many_failures(ip) {
            return error(429, "Too many failed sign-ins; wait a minute.");
        }
        let body = read_json(req);
        let username = body["username"].as_str().unwrap_or_default().to_owned();
        let password = body["password"].as_str().unwrap_or_default().to_owned();
        let user = username.clone();
        let Some(info) = self.on_loop(move |w| game::login_info(w, &user)) else {
            return error(503, "The server is busy; try again.");
        };
        // The hash runs here, not on the loop.
        // shortcut: unlike a game login, a stored hash in an old algorithm is not upgraded on success.
        let info = info.filter(|i| {
            use muo_content::accounting::security::{derive_phrase, validate_password};
            let phrase = derive_phrase(i.algorithm, &i.username, &password);
            validate_password(i.algorithm, &i.stored, &phrase) && !i.characters.is_empty()
        });
        let Some(info) = info else {
            self.failed_logins
                .entry(ip)
                .or_default()
                .push(Instant::now());
            tracing::warn!("admin: failed sign-in for '{username}' from {ip}");
            return error(401, "Wrong account name or password.");
        };
        let chosen = match body["character"].as_u64() {
            Some(serial) => info
                .characters
                .iter()
                .find(|c| u64::from(c.0.0.value()) == serial),
            None if info.characters.len() == 1 => info.characters.first(),
            None => {
                let list: Vec<Value> = info
                    .characters
                    .iter()
                    .map(|(m, name, level)| {
                        json!({ "serial": m.0.value(), "name": name, "level": format!("{level:?}") })
                    })
                    .collect();
                return json_reply(200, &json!({ "choose": list }));
            }
        };
        let Some((character, name, _)) = chosen else {
            return error(400, "That character can't be used here.");
        };
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).expect("the operating system's random number generator failed");
        let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        self.sessions
            .retain(|_, s| s.last_seen.elapsed() <= SESSION_IDLE);
        let who = format!("{}/{name}", info.username);
        audit(&self.audit_path, &who, &format!("signed in from {ip}"));
        self.sessions.insert(
            token.clone(),
            Session {
                staff: Staff {
                    account: info.account,
                    character: *character,
                },
                who,
                last_seen: Instant::now(),
            },
        );
        // Through the HTTPS proxy the cookie must never travel over plain HTTP.
        let secure = if req.remote_addr().map(|a| a.ip()) == self.trusted_proxy
            && self.trusted_proxy.is_some()
        {
            "; Secure"
        } else {
            ""
        };
        json_reply(200, &json!({ "name": name })).with_header(header(
            "Set-Cookie",
            &format!("{COOKIE}={token}; HttpOnly; SameSite=Strict; Path=/{secure}"),
        ))
    }

    fn action(
        &mut self,
        req: &mut Request,
        token: String,
        staff: Staff,
        level: muo_server::mobile::AccessLevel,
    ) -> Resp {
        let body = read_json(req);
        let who = self
            .sessions
            .get(&token)
            .map_or_else(String::new, |s| s.who.clone());
        // Logged where it runs: a loop too slow to answer in time still runs the action later.
        let path = self.audit_path.clone();
        let Some(result) = self.on_loop(move |w| {
            let result = game::act(w, staff, level, &body);
            let outcome = match &result {
                Ok(m) => format!("ok: {m}"),
                Err(m) => format!("refused: {m}"),
            };
            audit(&path, &who, &format!("{body} -> {outcome}"));
            result
        }) else {
            return error(
                503,
                "The server is busy. The action may still happen: check before you try again.",
            );
        };
        match result {
            Ok(m) => json_reply(200, &json!({ "message": m })),
            Err(m) => error(400, &m),
        }
    }

    /// Serves the cached image, or starts drawing it and answers 503 until it's ready.
    fn map_image(&self, index: &str) -> Resp {
        let Ok(index) = index.parse::<u8>() else {
            return error(404, "Not found.");
        };
        let Some(source) = self.on_loop(move |w| game::map_source(w, index)) else {
            return error(503, "The server is busy; try again.");
        };
        let Some(source) = source else {
            return error(404, "That map has no client files.");
        };
        // One image per map file: instanced copies share it.
        // shortcut: the image is never redrawn; delete Cache/AdminMaps after the client files change.
        let path = self.map_cache.join(format!("map{}.png", source.file_index));
        if let Ok(bytes) = std::fs::read(&path) {
            return reply(200, "image/png", bytes)
                .with_header(header("Cache-Control", "private, max-age=3600"));
        }
        let mut rendering = self.rendering.lock().unwrap_or_else(|e| e.into_inner());
        if rendering.insert(source.file_index) {
            let busy = self.rendering.clone();
            std::thread::spawn(move || {
                tracing::info!("admin: drawing the image of map file {}", source.file_index);
                if let Err(e) = map_image::render(&source, &path) {
                    tracing::error!("admin: could not draw map file {}: {e}", source.file_index);
                }
                busy.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&source.file_index);
            });
        }
        error(503, "The map image is being drawn.").with_header(header("Retry-After", "5"))
    }
}

/// Every sign-in and action, to the log and to `Logs/admin.log`.
fn audit(path: &std::path::Path, who: &str, what: &str) {
    tracing::info!("admin: {who} {what}");
    let line = format!("{} {who} {what}\n", muo_primitives::DateTime::utc_now());
    let written = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
        })
        .and_then(|mut f| f.write_all(line.as_bytes()));
    if let Err(e) = written {
        tracing::error!("admin: could not write {}: {e}", path.display());
    }
}

fn read_json(req: &mut Request) -> Value {
    let mut s = String::new();
    let _ = req.as_reader().take(MAX_BODY).read_to_string(&mut s);
    serde_json::from_str(&s).unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::game::tests::{character, world};
    use muo_server::mobile::AccessLevel;
    use std::io::{Read, Write};
    use std::net::TcpStream;

    /// One request over a fresh connection: (status, the whole response).
    fn http(addr: &str, method: &str, path: &str, headers: &str, body: &str) -> (u16, String) {
        let mut s = TcpStream::connect(addr).unwrap();
        write!(
            s,
            "{method} {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Length: {}\r\n{headers}\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        (out[9..12].parse().unwrap(), out)
    }

    #[test]
    fn sign_in_and_session_rules() {
        let mut w = world();
        character(&mut w, "gm", AccessLevel::GameMaster, None);
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let addr = format!("127.0.0.1:{port}");
        w.config.set_setting("admin.enabled", &true).unwrap();
        w.config.set_setting("admin.address", &addr).unwrap();
        let mut admin = super::start(&mut w).unwrap();

        let client = std::thread::spawn(move || {
            let csrf = "X-Requested-With: muo-admin\r\n";
            let login = |pw: &str| format!(r#"{{"username":"gm","password":"{pw}"}}"#);
            // no CSRF header, wrong password, then right
            assert_eq!(
                http(&addr, "POST", "/api/login", "", &login("secret")).0,
                403
            );
            assert_eq!(
                http(&addr, "POST", "/api/login", csrf, &login("nope")).0,
                401
            );
            let (status, resp) = http(&addr, "POST", "/api/login", csrf, &login("secret"));
            assert_eq!(status, 200, "{resp}");
            let cookie_line = resp.lines().find(|l| l.starts_with("Set-Cookie")).unwrap();
            assert!(cookie_line.contains("HttpOnly") && cookie_line.contains("SameSite=Strict"));
            let token = cookie_line.split(['=', ';']).nth(1).unwrap().to_owned();
            let cookie = format!("Cookie: muo_admin={token}\r\n");

            assert_eq!(http(&addr, "GET", "/api/status", "", "").0, 401);
            let (status, resp) = http(&addr, "GET", "/api/status", &cookie, "");
            assert_eq!(status, 200, "{resp}");
            assert!(resp.contains("\"online\""));
            let save = r#"{"action":"save"}"#;
            assert_eq!(http(&addr, "POST", "/api/action", &cookie, save).0, 403);
            // a GM can't save (Administrator in game): refused, with the reason
            let (status, resp) = http(&addr, "POST", "/api/action", &(cookie + csrf), save);
            assert_eq!(status, 400);
            assert!(resp.contains("do not have access"));
            // the action is in the audit log, written where it ran
            let log = std::env::temp_dir().join("muo-admin-tests/Logs/admin.log");
            let log = std::fs::read_to_string(log).unwrap();
            assert!(
                log.lines()
                    .last()
                    .unwrap()
                    .contains(r#"{"action":"save"} -> refused"#)
            );
        });
        // This thread is the game loop: answer what the panel posts until the client is done.
        let tasks = w.core.loop_context.clone();
        while !client.is_finished() {
            tasks.execute_tasks(&mut w);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        admin.stop();
        client.join().unwrap();
    }
}
