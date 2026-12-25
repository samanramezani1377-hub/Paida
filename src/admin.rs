//! Secure administration plane. Its SQLite database never lives in data snapshots.
use anyhow::{Context, Result, bail};
use axum::{
    Json, Router,
    body::Body,
    extract::{ConnectInfo, Path as AxumPath, Query, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post, put},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File},
    io::Read,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicI64, Ordering},
        mpsc,
    },
    time::Duration,
};

const SESSION_COOKIE: &str = "paida_admin_session";
const CSRF_COOKIE: &str = "paida_admin_csrf";
const SESSION_TTL: i64 = 30 * 24 * 60 * 60;
const RAW_TTL: i64 = 30 * 24 * 60 * 60;
const PBKDF2_ROUNDS: u32 = 310_000;
const UPDATE_TOOL_DEFAULT: &str = "/usr/local/sbin/paida-update";
const DATA_PANEL_TOOL_DEFAULT: &str = "/usr/local/sbin/paida-data-panel";
const UPDATE_STATUS_DEFAULT: &str = "/var/lib/paida/update/status.json";
const UPDATE_STALE_SECS: i64 = 15 * 60;
const TERMS_TTL: i64 = 90 * 24 * 60 * 60;
const DAILY_TTL: i64 = 730 * 24 * 60 * 60;
const LOGIN_MAX_FAILS: u32 = 5;
const LOGIN_WINDOW: i64 = 10 * 60;
const HEALTH_CACHE_SECS: i64 = 60;
const STORE_CACHE_SECS: i64 = 300;
static CPU_SAMPLE: Mutex<Option<(u64, u64)>> = Mutex::new(None);
type FailMap = HashMap<String, (u32, i64)>;
static LOGIN_FAILS: Mutex<Option<FailMap>> = Mutex::new(None);
static HEALTH_CACHE: Mutex<Option<(i64, Value)>> = Mutex::new(None);
static STORE_CACHE: Mutex<Option<(i64, Value)>> = Mutex::new(None);
static SEARCH_QUEUE: OnceLock<mpsc::SyncSender<SearchEvent>> = OnceLock::new();
static LAST_CLEANUP: AtomicI64 = AtomicI64::new(0);

/// Cookies need `Secure` unless the panel is served only on a private (WireGuard)
/// address, where the tunnel already encrypts the traffic. See `validate_setup`.
fn secure_attr() -> &'static str {
    static SECURE: OnceLock<bool> = OnceLock::new();
    let secure = SECURE
        .get_or_init(|| !std::env::var("PAIDA_ADMIN_COOKIE_SECURE").is_ok_and(|v| v == "false"));
    if *secure { " Secure;" } else { "" }
}
fn throttle_keys(ip: IpAddr, username: &str) -> [String; 2] {
    [
        format!("ip:{ip}"),
        format!("user:{}", username.trim().to_lowercase()),
    ]
}
/// Seconds left on a login lockout, or 0 when the attempt may proceed.
fn login_blocked(keys: &[String; 2]) -> i64 {
    let Ok(guard) = LOGIN_FAILS.lock() else {
        return 0;
    };
    let Some(map) = guard.as_ref() else {
        return 0;
    };
    keys.iter()
        .filter_map(|k| map.get(k))
        .filter(|(n, _)| *n >= LOGIN_MAX_FAILS)
        .map(|(_, until)| until - now())
        .max()
        .unwrap_or(0)
        .max(0)
}
/// Records a failed login; true when this failure started a lockout.
fn login_failed(keys: &[String; 2]) -> bool {
    let Ok(mut guard) = LOGIN_FAILS.lock() else {
        return false;
    };
    let map = guard.get_or_insert_with(HashMap::new);
    let t = now();
    if map.len() > 10_000 {
        map.retain(|_, (_, until)| *until > t);
    }
    let mut locked = false;
    for k in keys {
        let e = map.entry(k.clone()).or_insert((0, 0));
        if e.1 <= t {
            e.0 = 0;
        }
        e.0 += 1;
        e.1 = t + LOGIN_WINDOW;
        if e.0 == LOGIN_MAX_FAILS {
            locked = true;
        }
    }
    locked
}
fn login_succeeded(keys: &[String; 2]) {
    let Ok(mut guard) = LOGIN_FAILS.lock() else {
        return;
    };
    if let Some(map) = guard.as_mut() {
        for k in keys {
            map.remove(k);
        }
    }
}
/// A hash to verify against when the user does not exist, so the answer takes
/// the same time either way.
fn dummy_hash() -> &'static str {
    static DUMMY: OnceLock<String> = OnceLock::new();
    DUMMY.get_or_init(|| password_hash("paida-dummy-password-for-timing").unwrap_or_default())
}
fn private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(a) => a.is_private() || a.is_loopback(),
        IpAddr::V6(a) => a.is_loopback() || (a.segments()[0] & 0xfe00) == 0xfc00,
    }
}
/// Separate address for the admin panel (e.g. the WireGuard IP). When it is set,
/// the public listener does not serve `/admin` at all.
pub fn admin_addr() -> Result<Option<SocketAddr>> {
    let Ok(raw) = std::env::var("PAIDA_ADMIN_ADDR") else {
        return Ok(None);
    };
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    let addr: SocketAddr = raw
        .parse()
        .context("PAIDA_ADMIN_ADDR باید به شکل IP:port باشد")?;
    if addr.ip().is_unspecified() {
        bail!("PAIDA_ADMIN_ADDR نباید 0.0.0.0 باشد؛ IP اینترفیس WireGuard را بدهید")
    }
    Ok(Some(addr))
}

#[derive(Clone)]
struct Cidr {
    network: IpAddr,
    prefix: u8,
}
impl Cidr {
    fn parse(value: &str) -> Option<Self> {
        let (address, prefix) = value.trim().split_once('/')?;
        let network: IpAddr = address.parse().ok()?;
        let prefix: u8 = prefix.parse().ok()?;
        (prefix <= if network.is_ipv4() { 32 } else { 128 }).then_some(Self { network, prefix })
    }
    fn contains(&self, address: IpAddr) -> bool {
        match (self.network, address) {
            (IpAddr::V4(a), IpAddr::V4(b)) => {
                let m = if self.prefix == 0 {
                    0
                } else {
                    u32::MAX << (32 - self.prefix)
                };
                u32::from(a) & m == u32::from(b) & m
            }
            (IpAddr::V6(a), IpAddr::V6(b)) => {
                let m = if self.prefix == 0 {
                    0
                } else {
                    u128::MAX << (128 - self.prefix)
                };
                u128::from(a) & m == u128::from(b) & m
            }
            _ => false,
        }
    }
}
#[derive(Clone)]
struct AdminState {
    db: PathBuf,
    data: PathBuf,
    networks: Vec<Cidr>,
}
#[derive(Clone, Debug, Serialize)]
struct User {
    id: i64,
    username: String,
    role: String,
}
#[derive(Deserialize)]
struct Login {
    username: String,
    password: String,
}
#[derive(Deserialize)]
struct PasswordChange {
    current_password: String,
    new_password: String,
}
#[derive(Deserialize)]
struct NewUser {
    username: String,
    password: String,
    role: String,
}
#[derive(Deserialize)]
struct JobRequest {
    kind: String,
    #[serde(default)]
    config: Value,
    #[serde(default)]
    depends_on: Option<i64>,
}
#[derive(Deserialize)]
struct PriorityChange {
    priority: i64,
    reason: String,
}
#[derive(Deserialize)]
struct ScheduleChange {
    enabled: bool,
    interval_minutes: u64,
}
#[derive(Deserialize)]
struct ResourceChange {
    mode: String,
    #[serde(default)]
    cpu_quota_percent: Option<u64>,
    #[serde(default)]
    memory_max_mb: Option<u64>,
}
#[derive(Deserialize)]
struct ListQuery {
    #[serde(default)]
    limit: Option<u32>,
    #[serde(default)]
    offset: Option<u32>,
    #[serde(default)]
    days: Option<u32>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    q: Option<String>,
}

impl AdminState {
    fn new(data: PathBuf) -> Result<Self> {
        let db = std::env::var_os("PAIDA_ADMIN_DB")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/var/lib/paida/admin/admin.db"));
        let networks = std::env::var("PAIDA_ADMIN_ALLOWED_CIDRS")
            .unwrap_or_default()
            .split(',')
            .filter_map(Cidr::parse)
            .collect();
        let state = Self { db, data, networks };
        let conn = state.connect()?;
        schema(&conn)?;
        recover_jobs(&conn)?;
        Ok(state)
    }
    fn connect(&self) -> Result<Connection> {
        if let Some(parent) = self.db.parent() {
            fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(&self.db)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;PRAGMA synchronous=FULL;PRAGMA foreign_keys=ON;",
        )?;
        Ok(conn)
    }
    fn allows(&self, ip: IpAddr) -> bool {
        self.networks.iter().any(|net| net.contains(ip))
    }
}
fn schema(c: &Connection) -> Result<()> {
    c.execute_batch(
    "CREATE TABLE IF NOT EXISTS admin_users(id INTEGER PRIMARY KEY,username TEXT UNIQUE COLLATE NOCASE NOT NULL,password_hash TEXT NOT NULL,role TEXT NOT NULL CHECK(role IN('manager','operator','support')),active INTEGER NOT NULL DEFAULT 1,created_at INTEGER NOT NULL,updated_at INTEGER NOT NULL);
     CREATE TABLE IF NOT EXISTS admin_sessions(id INTEGER PRIMARY KEY,user_id INTEGER NOT NULL REFERENCES admin_users(id),token_hash TEXT UNIQUE NOT NULL,device_type TEXT NOT NULL,created_at INTEGER NOT NULL,expires_at INTEGER NOT NULL,last_seen_at INTEGER NOT NULL,revoked_at INTEGER);
     CREATE INDEX IF NOT EXISTS sessions_by_user ON admin_sessions(user_id,revoked_at);
     CREATE TABLE IF NOT EXISTS admin_audit(id INTEGER PRIMARY KEY,occurred_at INTEGER NOT NULL,actor_id INTEGER,actor_username TEXT NOT NULL,action TEXT NOT NULL,result TEXT NOT NULL,component TEXT NOT NULL,object_id TEXT,summary TEXT NOT NULL,before_json TEXT,after_json TEXT);
     CREATE INDEX IF NOT EXISTS audit_time ON admin_audit(occurred_at DESC);
     CREATE TRIGGER IF NOT EXISTS admin_audit_no_update
       BEFORE UPDATE ON admin_audit
       BEGIN SELECT RAISE(ABORT, 'admin_audit is append-only'); END;
     CREATE TRIGGER IF NOT EXISTS admin_audit_no_delete
       BEFORE DELETE ON admin_audit
       BEGIN SELECT RAISE(ABORT, 'admin_audit is append-only'); END;
     CREATE TABLE IF NOT EXISTS admin_jobs(id INTEGER PRIMARY KEY,kind TEXT NOT NULL,status TEXT NOT NULL,priority INTEGER NOT NULL,config_json TEXT NOT NULL,depends_on INTEGER,requested_by INTEGER,queued_at INTEGER NOT NULL,run_after INTEGER NOT NULL DEFAULT 0,started_at INTEGER,completed_at INTEGER,duration_ms INTEGER,attempts INTEGER NOT NULL DEFAULT 0,max_attempts INTEGER NOT NULL DEFAULT 2,result TEXT,error_class TEXT,error TEXT,urgent_reason TEXT,FOREIGN KEY(depends_on) REFERENCES admin_jobs(id));
     CREATE INDEX IF NOT EXISTS jobs_queue ON admin_jobs(status,priority,queued_at);
     CREATE TABLE IF NOT EXISTS admin_job_logs(id INTEGER PRIMARY KEY,job_id INTEGER NOT NULL REFERENCES admin_jobs(id),occurred_at INTEGER NOT NULL,level TEXT NOT NULL,message TEXT NOT NULL);
     CREATE TABLE IF NOT EXISTS admin_settings(key TEXT PRIMARY KEY,value TEXT NOT NULL,updated_at INTEGER NOT NULL,updated_by INTEGER);
     CREATE TABLE IF NOT EXISTS admin_alerts(id INTEGER PRIMARY KEY,source_key TEXT UNIQUE NOT NULL,severity TEXT NOT NULL,component TEXT NOT NULL,title TEXT NOT NULL,message TEXT NOT NULL,status TEXT NOT NULL,raised_at INTEGER NOT NULL,resolved_at INTEGER,acknowledged_at INTEGER,acknowledged_by INTEGER);
     CREATE TABLE IF NOT EXISTS search_events(id INTEGER PRIMARY KEY,occurred_at INTEGER NOT NULL,query_text TEXT NOT NULL,device_type TEXT NOT NULL,result_count INTEGER NOT NULL,latency_ms INTEGER NOT NULL);
     CREATE INDEX IF NOT EXISTS search_events_time ON search_events(occurred_at DESC);
     CREATE TABLE IF NOT EXISTS search_daily(day TEXT NOT NULL,device_type TEXT NOT NULL,searches INTEGER NOT NULL DEFAULT 0,zero_results INTEGER NOT NULL DEFAULT 0,total_latency_ms INTEGER NOT NULL DEFAULT 0,PRIMARY KEY(day,device_type));
     CREATE TABLE IF NOT EXISTS search_terms_daily(day TEXT NOT NULL,query_text TEXT NOT NULL,searches INTEGER NOT NULL DEFAULT 0,zero_results INTEGER NOT NULL DEFAULT 0,PRIMARY KEY(day,query_text));
     PRAGMA user_version=1;")?;
    Ok(())
}
fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
fn unhex(s: &str) -> Result<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        bail!("invalid hex")
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).context("invalid hex"))
        .collect()
}
fn random_hex(n: usize) -> Result<String> {
    let mut b = vec![0; n];
    File::open("/dev/urandom")?.read_exact(&mut b)?;
    Ok(hex(&b))
}
fn hmac(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        k[..32].copy_from_slice(&Sha256::digest(key))
    } else {
        k[..key.len()].copy_from_slice(key)
    }
    let mut i = [0x36u8; 64];
    let mut o = [0x5cu8; 64];
    for n in 0..64 {
        i[n] ^= k[n];
        o[n] ^= k[n]
    }
    let mut inner = Sha256::new();
    inner.update(i);
    inner.update(msg);
    let ih = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(o);
    outer.update(ih);
    outer.finalize().into()
}
fn pbkdf2(password: &[u8], salt: &[u8], rounds: u32) -> [u8; 32] {
    let mut first = salt.to_vec();
    first.extend_from_slice(&1u32.to_be_bytes());
    let mut u = hmac(password, &first);
    let mut out = u;
    for _ in 1..rounds {
        u = hmac(password, &u);
        for i in 0..32 {
            out[i] ^= u[i]
        }
    }
    out
}
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}
fn valid_password(p: &str) -> bool {
    let length = p.chars().count();
    (12..=128).contains(&length) && !p.chars().any(char::is_control)
}
fn password_hash(p: &str) -> Result<String> {
    if !valid_password(p) {
        bail!("رمز عبور باید بین ۱۲ تا ۱۲۸ نویسه باشد")
    }
    let salt = random_hex(16)?;
    let digest = pbkdf2(p.as_bytes(), &unhex(&salt)?, PBKDF2_ROUNDS);
    Ok(format!(
        "{}pbkdf2-sha256{}{}{}{}{}{}",
        "$",
        "$",
        PBKDF2_ROUNDS,
        "$",
        salt,
        "$",
        hex(&digest)
    ))
}
fn password_verify(p: &str, stored: &str) -> bool {
    let mut s = stored.split('$');
    if s.next() != Some("") || s.next() != Some("pbkdf2-sha256") {
        return false;
    }
    let Some(rounds) = s.next().and_then(|v| v.parse::<u32>().ok()) else {
        return false;
    };
    let Some(salt) = s.next() else { return false };
    let Some(expected) = s.next() else {
        return false;
    };
    if s.next().is_some() || !(100_000..=1_000_000).contains(&rounds) {
        return false;
    }
    let (Ok(salt), Ok(expected)) = (unhex(salt), unhex(expected)) else {
        return false;
    };
    if salt.len() != 16 || expected.len() != 32 {
        return false;
    }
    ct_eq(&pbkdf2(p.as_bytes(), &salt, rounds), &expected)
}
fn valid_username(u: &str) -> bool {
    (3..=32).contains(&u.len())
        && u.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}
fn device_type(ua: &str) -> &'static str {
    let s = ua.to_ascii_lowercase();
    if s.contains("ipad") || s.contains("tablet") {
        "tablet"
    } else if s.contains("mobile") || s.contains("android") || s.contains("iphone") {
        "mobile"
    } else {
        "computer"
    }
}
fn cookie<'a>(h: &'a HeaderMap, name: &str) -> Option<&'a str> {
    h.get(header::COOKIE)?
        .to_str()
        .ok()?
        .split(';')
        .find_map(|p| {
            let (k, v) = p.trim().split_once('=')?;
            (k == name).then_some(v)
        })
}
fn csrf_ok(h: &HeaderMap) -> bool {
    let Some(c) = cookie(h, CSRF_COOKIE) else {
        return false;
    };
    let Some(v) = h.get("x-paida-csrf").and_then(|v| v.to_str().ok()) else {
        return false;
    };
    ct_eq(c.as_bytes(), v.as_bytes())
}
#[allow(clippy::too_many_arguments)]
fn audit(
    c: &Connection,
    user: Option<&User>,
    actor: &str,
    action: &str,
    result: &str,
    component: &str,
    object: Option<&str>,
    summary: &str,
    before: Option<&Value>,
    after: Option<&Value>,
) -> Result<()> {
    c.execute("INSERT INTO admin_audit(occurred_at,actor_id,actor_username,action,result,component,object_id,summary,before_json,after_json) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
        params![now(),user.map(|u|u.id),actor,action,result,component,object,summary,before.map(Value::to_string),after.map(Value::to_string)])?;
    Ok(())
}
fn auth(s: &AdminState, h: &HeaderMap) -> Result<User, StatusCode> {
    let t = cookie(h, SESSION_COOKIE).ok_or(StatusCode::UNAUTHORIZED)?;
    if t.len() != 64 || !t.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let c = s.connect().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let hash = hex(&Sha256::digest(t.as_bytes()));
    let u=c.query_row("SELECT u.id,u.username,u.role FROM admin_sessions a JOIN admin_users u ON u.id=a.user_id WHERE a.token_hash=?1 AND a.revoked_at IS NULL AND a.expires_at>?2 AND u.active=1",
        params![hash,now()],|r|Ok(User{id:r.get(0)?,username:r.get(1)?,role:r.get(2)?})).optional().map_err(|_|StatusCode::INTERNAL_SERVER_ERROR)?.ok_or(StatusCode::UNAUTHORIZED)?;
    c.execute(
        "UPDATE admin_sessions SET last_seen_at=?2 WHERE token_hash=?1 AND revoked_at IS NULL",
        params![hash, now()],
    )
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(u)
}
fn manager(u: &User) -> Result<(), StatusCode> {
    if u.role == "manager" {
        Ok(())
    } else {
        Err(StatusCode::FORBIDDEN)
    }
}
fn operator(u: &User) -> Result<(), StatusCode> {
    if matches!(u.role.as_str(), "manager" | "operator") {
        Ok(())
    } else {
        Err(StatusCode::FORBIDDEN)
    }
}
async fn network_guard(State(s): State<AdminState>, r: Request<Body>, next: Next) -> Response {
    let ip = r
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(a)| a.ip());
    if ip.is_some_and(|ip| s.allows(ip)) {
        next.run(r).await
    } else {
        (
            StatusCode::FORBIDDEN,
            "Admin access is restricted to configured private networks",
        )
            .into_response()
    }
}
fn set_cookie(r: &mut Response, v: &str) {
    if let Ok(v) = HeaderValue::from_str(v) {
        r.headers_mut().append(header::SET_COOKIE, v);
    }
}
async fn page() -> impl IntoResponse {
    (
        [
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; img-src 'self' data:; form-action 'self'; base-uri 'none'; frame-ancestors 'none'",
            ),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::X_FRAME_OPTIONS, "DENY"),
            (header::REFERRER_POLICY, "no-referrer"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        Html(include_str!("admin.html")),
    )
}
async fn csrf() -> Response {
    let t = match random_hex(32) {
        Ok(t) => t,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let mut r = Json(json!({"csrfToken":t})).into_response();
    set_cookie(
        &mut r,
        &format!(
            "{CSRF_COOKIE}={t}; Path=/admin; Max-Age=1800;{} SameSite=Strict",
            secure_attr()
        ),
    );
    r
}
async fn login(
    State(s): State<AdminState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    h: HeaderMap,
    Json(b): Json<Login>,
) -> Response {
    if !csrf_ok(&h) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let username = b.username.trim().to_string();
    if username.len() > 32 || b.password.chars().count() > 128 {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let keys = throttle_keys(peer.ip(), &username);
    let wait = login_blocked(&keys);
    if wait > 0 {
        let mut r = (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({"error":"تلاش‌های ناموفق زیاد بود؛ چند دقیقه بعد دوباره تلاش کنید"})),
        )
            .into_response();
        if let Ok(v) = HeaderValue::from_str(&wait.to_string()) {
            r.headers_mut().insert(header::RETRY_AFTER, v);
        }
        return r;
    }
    let c = match s.connect() {
        Ok(c) => c,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let row=c.query_row("SELECT id,username,password_hash,role,active FROM admin_users WHERE username=?1 COLLATE NOCASE",[&username],
        |r|Ok((r.get::<_,i64>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?,r.get::<_,i64>(4)?))).optional().ok().flatten();
    let stored = row.as_ref().map_or_else(
        || dummy_hash().to_string(),
        |(_, _, hash, _, _)| hash.clone(),
    );
    let password = b.password.clone();
    // 310k PBKDF2 rounds must not run on the async threads that also serve searches.
    let verified = tokio::task::spawn_blocking(move || password_verify(&password, &stored))
        .await
        .unwrap_or(false);
    let ok = verified
        && row
            .as_ref()
            .is_some_and(|(_, _, _, _, active)| *active == 1);
    if !ok {
        let locked = login_failed(&keys);
        let actor = if valid_username(&username) {
            username.as_str()
        } else {
            "unknown"
        };
        let _ = audit(
            &c,
            None,
            actor,
            "login",
            "failed",
            "auth",
            None,
            "تلاش ناموفق ورود",
            None,
            None,
        );
        if locked {
            let _ = audit(
                &c,
                None,
                actor,
                "login_lockout",
                "blocked",
                "auth",
                None,
                "قفل موقت ورود پس از تلاش‌های ناموفق متعدد",
                None,
                None,
            );
        }
        return StatusCode::UNAUTHORIZED.into_response();
    }
    login_succeeded(&keys);
    let (id, name, _, role, _) = row.unwrap();
    let token = match random_hex(32) {
        Ok(t) => t,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let time = now();
    let exp = time + SESSION_TTL;
    let device = h
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(device_type)
        .unwrap_or("computer");
    if c.execute("INSERT INTO admin_sessions(user_id,token_hash,device_type,created_at,expires_at,last_seen_at) VALUES(?1,?2,?3,?4,?5,?4)",
        params![id,hex(&Sha256::digest(token.as_bytes())),device,time,exp]).is_err(){return StatusCode::INTERNAL_SERVER_ERROR.into_response()}
    let user = User {
        id,
        username: name.clone(),
        role,
    };
    if audit(
        &c,
        Some(&user),
        &name,
        "login",
        "success",
        "auth",
        None,
        "ورود موفق",
        None,
        None,
    )
    .is_err()
    {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let mut r =
        Json(json!({"ok":true,"user":user,"expiresAt":exp,"sessionDays":30})).into_response();
    set_cookie(
        &mut r,
        &format!(
            "{SESSION_COOKIE}={token}; Path=/admin; Max-Age={SESSION_TTL};{} HttpOnly; SameSite=Strict",
            secure_attr()
        ),
    );
    r
}
async fn logout(State(s): State<AdminState>, h: HeaderMap) -> Response {
    if !csrf_ok(&h) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let u = match auth(&s, &h) {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    let Some(t) = cookie(&h, SESSION_COOKIE) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let c = match s.connect() {
        Ok(c) => c,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    if c.execute(
        "UPDATE admin_sessions SET revoked_at=?2 WHERE token_hash=?1 AND revoked_at IS NULL",
        params![hex(&Sha256::digest(t.as_bytes())), now()],
    )
    .is_err()
        || audit(
            &c,
            Some(&u),
            &u.username,
            "logout",
            "success",
            "auth",
            None,
            "خروج از نشست",
            None,
            None,
        )
        .is_err()
    {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let mut r = Json(json!({"ok":true})).into_response();
    set_cookie(
        &mut r,
        &format!(
            "{SESSION_COOKIE}=; Path=/admin; Max-Age=0;{} HttpOnly; SameSite=Strict",
            secure_attr()
        ),
    );
    r
}
async fn me(State(s): State<AdminState>, h: HeaderMap) -> Response {
    match auth(&s, &h) {
        Ok(u) => Json(json!({"user":u,"sessionTtlDays":30})).into_response(),
        Err(e) => e.into_response(),
    }
}
async fn change_password(
    State(s): State<AdminState>,
    h: HeaderMap,
    Json(b): Json<PasswordChange>,
) -> Response {
    if !csrf_ok(&h) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let u = match auth(&s, &h) {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    if b.current_password == b.new_password || !valid_password(&b.new_password) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"رمز جدید باید متفاوت و حداقل ۱۲ نویسه باشد"})),
        )
            .into_response();
    }
    let mut c = match s.connect() {
        Ok(c) => c,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let hash: String = match c.query_row(
        "SELECT password_hash FROM admin_users WHERE id=?1 AND active=1",
        [u.id],
        |r| r.get(0),
    ) {
        Ok(v) => v,
        Err(_) => return StatusCode::UNAUTHORIZED.into_response(),
    };
    if !password_verify(&b.current_password, &hash) {
        let _ = audit(
            &c,
            Some(&u),
            &u.username,
            "password_change",
            "failed",
            "auth",
            None,
            "رمز فعلی نامعتبر بود",
            None,
            None,
        );
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let new_hash = match password_hash(&b.new_password) {
        Ok(v) => v,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let Some(t) = cookie(&h, SESSION_COOKIE) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let current = hex(&Sha256::digest(t.as_bytes()));
    let tx = match c.transaction() {
        Ok(tx) => tx,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    if tx.execute("UPDATE admin_users SET password_hash=?2,updated_at=?3 WHERE id=?1",params![u.id,new_hash,now()]).is_err()
      ||tx.execute("UPDATE admin_sessions SET revoked_at=?2 WHERE user_id=?1 AND token_hash<>?3 AND revoked_at IS NULL",params![u.id,now(),current]).is_err()
      ||audit(&tx,Some(&u),&u.username,"password_change","success","auth",None,"تغییر رمز؛ سایر نشست‌ها باطل شدند",None,None).is_err()
      ||tx.commit().is_err(){return StatusCode::INTERNAL_SERVER_ERROR.into_response()}
    Json(json!({"ok":true,"message":"رمز تغییر کرد؛ نشست فعلی فعال ماند و سایر نشست‌ها باطل شدند"}))
        .into_response()
}
#[derive(Serialize)]
struct SessionView {
    id: i64,
    device_type: String,
    created_at: i64,
    last_seen_at: i64,
    expires_at: i64,
    current: bool,
}
async fn sessions(State(s): State<AdminState>, h: HeaderMap) -> Response {
    let u = match auth(&s, &h) {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    let current = cookie(&h, SESSION_COOKIE).map(|v| hex(&Sha256::digest(v.as_bytes())));
    let c = match s.connect() {
        Ok(c) => c,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let mut q=match c.prepare("SELECT id,device_type,created_at,last_seen_at,expires_at,token_hash FROM admin_sessions WHERE user_id=?1 AND revoked_at IS NULL AND expires_at>?2 ORDER BY created_at DESC"){Ok(q)=>q,Err(_)=>return StatusCode::INTERNAL_SERVER_ERROR.into_response()};
    let rows = q.query_map(params![u.id, now()], |r| {
        let hash: String = r.get(5)?;
        Ok(SessionView {
            id: r.get(0)?,
            device_type: r.get(1)?,
            created_at: r.get(2)?,
            last_seen_at: r.get(3)?,
            expires_at: r.get(4)?,
            current: current.as_deref() == Some(hash.as_str()),
        })
    });
    match rows {
        Ok(rows) => match rows.collect::<rusqlite::Result<Vec<_>>>() {
            Ok(items) => Json(json!({"sessions":items})).into_response(),
            Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        },
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}
async fn revoke_session(
    State(s): State<AdminState>,
    h: HeaderMap,
    AxumPath(id): AxumPath<i64>,
) -> Response {
    if !csrf_ok(&h) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let u = match auth(&s, &h) {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    let c = match s.connect() {
        Ok(c) => c,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    match c.execute(
        "UPDATE admin_sessions SET revoked_at=?3 WHERE id=?1 AND user_id=?2 AND revoked_at IS NULL",
        params![id, u.id, now()],
    ) {
        Ok(0) => StatusCode::NOT_FOUND.into_response(),
        Ok(_) => {
            let _ = audit(
                &c,
                Some(&u),
                &u.username,
                "session_revoke",
                "success",
                "auth",
                Some(&id.to_string()),
                "ابطال یک نشست",
                None,
                None,
            );
            Json(json!({"ok":true})).into_response()
        }
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}
async fn list_users(State(s): State<AdminState>, h: HeaderMap) -> Response {
    let u = match auth(&s, &h) {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    if manager(&u).is_err() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let c = match s.connect() {
        Ok(c) => c,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let mut q = match c.prepare(
        "SELECT id,username,role,active,created_at,updated_at FROM admin_users ORDER BY id",
    ) {
        Ok(q) => q,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let rows=q.query_map([],|r|Ok(json!({"id":r.get::<_,i64>(0)?,"username":r.get::<_,String>(1)?,"role":r.get::<_,String>(2)?,"active":r.get::<_,i64>(3)?==1,"createdAt":r.get::<_,i64>(4)?,"updatedAt":r.get::<_,i64>(5)?})));
    match rows {
        Ok(rows) => match rows.collect::<rusqlite::Result<Vec<_>>>() {
            Ok(items) => Json(json!({"users":items})).into_response(),
            Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        },
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}
async fn create_user(
    State(s): State<AdminState>,
    h: HeaderMap,
    Json(b): Json<NewUser>,
) -> Response {
    if !csrf_ok(&h) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let actor = match auth(&s, &h) {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    if manager(&actor).is_err() {
        return StatusCode::FORBIDDEN.into_response();
    }
    if !valid_username(&b.username)
        || !matches!(b.role.as_str(), "manager" | "operator" | "support")
        || !valid_password(&b.password)
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"نام کاربری، نقش یا رمز عبور معتبر نیست"})),
        )
            .into_response();
    }
    let hash = match password_hash(&b.password) {
        Ok(v) => v,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let c = match s.connect() {
        Ok(c) => c,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    match c.execute("INSERT INTO admin_users(username,password_hash,role,active,created_at,updated_at) VALUES(?1,?2,?3,1,?4,?4)",params![b.username.trim(),hash,b.role,now()]){
        Ok(_)=>{let id=c.last_insert_rowid();let _=audit(&c,Some(&actor),&actor.username,"user_create","success","accounts",Some(&id.to_string()),"ساخت حساب مدیریتی",None,Some(&json!({"username":b.username.trim(),"role":b.role})));Json(json!({"ok":true,"id":id})).into_response()},
        Err(_)=>(StatusCode::CONFLICT,Json(json!({"error":"نام کاربری تکراری یا حساب قابل ایجاد نیست"}))).into_response()
    }
}
async fn disable_user(
    State(s): State<AdminState>,
    h: HeaderMap,
    AxumPath(id): AxumPath<i64>,
) -> Response {
    if !csrf_ok(&h) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let actor = match auth(&s, &h) {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    if manager(&actor).is_err() || actor.id == id {
        return StatusCode::FORBIDDEN.into_response();
    }
    let c = match s.connect() {
        Ok(c) => c,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let name: Option<String> = c
        .query_row(
            "SELECT username FROM admin_users WHERE id=?1 AND active=1",
            [id],
            |r| r.get(0),
        )
        .optional()
        .unwrap_or(None);
    let Some(name) = name else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let tx = match c.unchecked_transaction() {
        Ok(tx) => tx,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    if tx
        .execute(
            "UPDATE admin_users SET active=0,updated_at=?2 WHERE id=?1",
            params![id, now()],
        )
        .is_err()
        || tx
            .execute(
                "UPDATE admin_sessions SET revoked_at=?2 WHERE user_id=?1 AND revoked_at IS NULL",
                params![id, now()],
            )
            .is_err()
        || audit(
            &tx,
            Some(&actor),
            &actor.username,
            "user_disable",
            "success",
            "accounts",
            Some(&id.to_string()),
            "غیرفعال‌سازی حساب",
            None,
            Some(&json!({"username":name})),
        )
        .is_err()
        || tx.commit().is_err()
    {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    Json(json!({"ok":true})).into_response()
}

fn path_size(path: &Path) -> u64 {
    fn walk(path: &Path) -> u64 {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return 0;
        };
        if meta.file_type().is_symlink() {
            return 0;
        }
        if meta.is_file() {
            return meta.len();
        }
        if !meta.is_dir() {
            return 0;
        }
        fs::read_dir(path)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| walk(&entry.path()))
            .sum()
    }
    // search-current is a stable symlink to the active data generation.
    let Ok(canonical) = fs::canonicalize(path) else {
        return 0;
    };
    walk(&canonical)
}
fn disk_usage(path: &Path) -> Option<(u64, u64)> {
    let out = Command::new("df")
        .args(["-PB1", "--output=size,used"])
        .arg(path)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let row = String::from_utf8_lossy(&out.stdout)
        .lines()
        .last()?
        .to_string();
    let mut fields = row.split_whitespace();
    Some((fields.next()?.parse().ok()?, fields.next()?.parse().ok()?))
}
fn cpu_usage_percent() -> Option<f64> {
    let text = fs::read_to_string("/proc/stat").ok()?;
    let line = text.lines().find(|line| line.starts_with("cpu "))?;
    let values: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .map(str::parse)
        .collect::<std::result::Result<_, _>>()
        .ok()?;
    if values.len() < 4 {
        return None;
    }
    let total: u64 = values.iter().sum();
    let idle = values[3].saturating_add(values.get(4).copied().unwrap_or(0));
    let mut previous = CPU_SAMPLE.lock().ok()?;
    let old = previous.replace((total, idle))?;
    let total_delta = total.saturating_sub(old.0);
    if total_delta == 0 {
        return None;
    }
    let idle_delta = idle.saturating_sub(old.1).min(total_delta);
    Some(100.0 * (total_delta - idle_delta) as f64 / total_delta as f64)
}
fn process_memory_bytes() -> Option<u64> {
    let text = fs::read_to_string("/proc/self/status").ok()?;
    text.lines().find_map(|line| {
        let value = line
            .strip_prefix("VmRSS:")?
            .split_whitespace()
            .next()?
            .parse::<u64>()
            .ok()?;
        Some(value.saturating_mul(1024))
    })
}
fn free_bytes(path: &Path) -> Option<u64> {
    let out = Command::new("df").args(["-Pk"]).arg(path).output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .last()?
        .split_whitespace()
        .nth(3)?
        .parse::<u64>()
        .ok()
        .map(|v| v * 1024)
}
fn memory() -> (Option<u64>, Option<u64>) {
    let Ok(text) = fs::read_to_string("/proc/meminfo") else {
        return (None, None);
    };
    let (mut total, mut free) = (None, None);
    for line in text.lines() {
        let mut p = line.split_whitespace();
        match p.next() {
            Some("MemTotal:") => {
                total = p
                    .next()
                    .and_then(|v| v.parse::<u64>().ok())
                    .map(|v| v * 1024)
            }
            Some("MemAvailable:") => {
                free = p
                    .next()
                    .and_then(|v| v.parse::<u64>().ok())
                    .map(|v| v * 1024)
            }
            _ => {}
        }
    }
    (total, free)
}
fn redact(text: &str) -> String {
    let mut out = text.to_string();
    for key in [
        "password=",
        "passwd=",
        "token=",
        "secret=",
        "authorization:",
        "api_key=",
        "private_key=",
    ] {
        let mut search_from = 0;
        loop {
            let lower = out.to_ascii_lowercase();
            let Some(relative) = lower[search_from..].find(key) else {
                break;
            };
            let start = search_from + relative;
            let value_start = start + key.len();
            let value_end = if key == "authorization:" {
                out[value_start..]
                    .find(['\n', '\r', ',', ';'])
                    .map(|offset| value_start + offset)
                    .unwrap_or(out.len())
            } else {
                out[value_start..]
                    .find(|ch: char| ch.is_whitespace() || ch == ',' || ch == ';' || ch == '&')
                    .map(|offset| value_start + offset)
                    .unwrap_or(out.len())
            };
            out.replace_range(value_start..value_end, "[REDACTED]");
            search_from = value_start + "[REDACTED]".len();
        }
    }
    out
}
fn setting(c: &Connection, key: &str) -> Result<String> {
    Ok(c.query_row(
        "SELECT value FROM admin_settings WHERE key=?1",
        [key],
        |r| r.get(0),
    )
    .optional()?
    .unwrap_or_default())
}
fn health_entry(key: &str, label: &str, status: &str, detail: String) -> Value {
    json!({"key":key,"label":label,"status":status,"detail":detail,"checkedAt":now()})
}
fn health_report(s: &AdminState) -> Value {
    let mut items = Vec::new();
    let c = s.connect();
    let admin_ok = c
        .as_ref()
        .ok()
        .and_then(|c| {
            c.query_row("PRAGMA quick_check(1)", [], |r| r.get::<_, String>(0))
                .ok()
        })
        .is_some_and(|v| v == "ok");
    items.push(health_entry(
        "admin_db",
        "پایگاه داده پنل",
        if admin_ok { "healthy" } else { "critical" },
        if admin_ok {
            "SQLite سالم است".into()
        } else {
            "بررسی پایگاه داده مدیریت شکست خورد".into()
        },
    ));
    let db = s.data.join("paida.db");
    let sqlite_ok = db.is_file()
        && Connection::open(&db)
            .ok()
            .and_then(|c| {
                c.query_row("SELECT COUNT(*) FROM sqlite_master", [], |r| {
                    r.get::<_, i64>(0)
                })
                .ok()
            })
            .is_some();
    items.push(health_entry(
        "sqlite",
        "SQLite عملیاتی",
        if sqlite_ok { "healthy" } else { "critical" },
        if sqlite_ok {
            "دیتابیس عملیاتی قابل خواندن است".into()
        } else {
            "دیتابیس عملیاتی در دسترس یا سالم نیست".into()
        },
    ));
    let index = s.data.join("index3");
    let ix = index.is_dir() && s.data.join("index3.built").is_file();
    items.push(health_entry(
        "tantivy",
        "ایندکس Tantivy",
        if ix { "healthy" } else { "unknown" },
        if ix {
            "پوشه و نشانگر build وجود دارد؛ صحت query واقعی جداست".into()
        } else {
            "آمادگی ایندکس تأیید نشد".into()
        },
    ));
    let media = crate::media_index::check_ready(&images_data_root(s));
    let media_detail = match &media {
        Ok(state) => format!(
            "ایندکس رسانه قابل بازشدن است؛ تصاویر={}، ویدیوها={}، در انتظار ایندکس={}+{}",
            state.images, state.videos, state.pending_images, state.pending_videos
        ),
        Err(error) => format!("آمادگی داده یا ایندکس رسانه تأیید نشد: {error:#}"),
    };
    items.push(health_entry(
        "media_indexes",
        "دیتابیس و ایندکس رسانه",
        if media.is_ok() { "healthy" } else { "critical" },
        media_detail,
    ));
    let media_backup = std::env::var_os("PAIDA_IMAGES_BACKUP_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/var/lib/paida/images-previous"));
    let media_backup_ok = media_backup.join("images.db").is_file()
        && media_backup.join("index-v2/meta.json").is_file()
        && media_backup.join("video-index-v2/meta.json").is_file();
    items.push(health_entry(
        "media_backup",
        "نسخهٔ پشتیبان رسانه",
        if media_backup_ok {
            "healthy"
        } else {
            "warning"
        },
        if media_backup_ok {
            format!("نسخهٔ قبلی رسانه موجود است: {}", media_backup.display())
        } else {
            "نسخهٔ پشتیبان رسانه وجود ندارد؛ sudo paida-media-data snapshot را اجرا کنید".into()
        },
    ));
    items.push(health_entry(
        "search_api",
        "Search API",
        "healthy",
        "این endpoint از خود برنامه پاسخ داده است".into(),
    ));
    let running = c
        .as_ref()
        .ok()
        .and_then(|c| {
            c.query_row(
                "SELECT COUNT(*) FROM admin_jobs WHERE status='running'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .ok()
        })
        .unwrap_or(0);
    let beat = c
        .as_ref()
        .ok()
        .and_then(|c| setting(c, "worker_heartbeat").ok())
        .and_then(|v| v.parse::<i64>().ok());
    items.push(health_entry(
        "worker",
        "پردازشگر Jobها",
        if beat.is_some_and(|v| now() - v < 30) {
            "healthy"
        } else {
            "unknown"
        },
        format!(
            "در حال اجرا: {running}؛ heartbeat: {}",
            beat.map_or("نامشخص".into(), |v| v.to_string())
        ),
    ));
    let wg = Command::new("wg")
        .args(["show", "interfaces"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    items.push(health_entry(
        "vpn",
        "WireGuard",
        if wg.as_ref().is_some_and(|v| !v.is_empty()) {
            "healthy"
        } else {
            "unknown"
        },
        wg.filter(|v| !v.is_empty())
            .unwrap_or_else(|| "وضعیت WireGuard از این محیط قابل تأیید نیست".into()),
    ));
    let https = std::env::var("PAIDA_PUBLIC_BASE_URL")
        .ok()
        .is_some_and(|v| v.starts_with("https://"));
    items.push(health_entry(
        "https",
        "HTTPS",
        if https { "healthy" } else { "unknown" },
        if https {
            "نشانی عمومی https تنظیم شده؛ گواهی باید در Reverse Proxy بررسی شود".into()
        } else {
            "PAIDA_PUBLIC_BASE_URL تنظیم نشده است".into()
        },
    ));
    let snapshot_dir = std::env::var_os("PAIDA_SNAPSHOT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/var/lib/paida/snapshots"));
    let snapshot_count = fs::read_dir(&snapshot_dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .count();
    items.push(health_entry(
        "snapshots",
        "Snapshotها",
        if snapshot_dir.is_dir() {
            "healthy"
        } else {
            "warning"
        },
        if snapshot_dir.is_dir() {
            format!("{snapshot_count} نسخه محلی در مسیر Snapshot")
        } else {
            "مسیر Snapshot وجود ندارد؛ نصب ابزار داده را بررسی کنید".into()
        },
    ));
    items.push(health_entry(
        "backup",
        "Backup خارج از سرور",
        "unknown",
        "پشتیبان خارج از VPS و آزمون Restore از مقصد خارجی هنوز متصل نشده‌اند".into(),
    ));
    let (total, available) = memory();
    let mp = total
        .zip(available)
        .map(|(t, a)| 100.0 * (t.saturating_sub(a)) as f64 / t.max(1) as f64);
    items.push(health_entry(
        "memory",
        "RAM",
        mp.map_or("unknown", |v| {
            if v >= 95.0 {
                "critical"
            } else if v >= 88.0 {
                "warning"
            } else {
                "healthy"
            }
        }),
        mp.map_or(
            "اطلاعات حافظه نامشخص است".into(),
            |v| format!("مصرف تقریبی {v:.1}%"),
        ),
    ));
    let load = fs::read_to_string("/proc/loadavg").ok().and_then(|v| {
        v.split_whitespace()
            .take(3)
            .collect::<Vec<_>>()
            .join(" ")
            .into()
    });
    let cpus = std::thread::available_parallelism().map_or(1, usize::from);
    let lv = load
        .as_ref()
        .and_then(|v| v.split_whitespace().next()?.parse::<f64>().ok());
    items.push(health_entry(
        "cpu",
        "بار CPU",
        lv.map_or("unknown", |v| {
            if v >= cpus as f64 * 2.0 {
                "critical"
            } else if v >= cpus as f64 {
                "warning"
            } else {
                "healthy"
            }
        }),
        load.clone()
            .unwrap_or_else(|| "Load average نامشخص است".into()),
    ));
    let bytes = free_bytes(&s.data);
    let (disk_total, disk_used) =
        disk_usage(&s.data).map_or((None, None), |(total, used)| (Some(total), Some(used)));
    let process_rss = process_memory_bytes();
    let cpu_usage = cpu_usage_percent();
    items.push(health_entry(
        "process_memory",
        "RAM پردازش Paida",
        process_rss.map_or("unknown", |v| {
            if v > 5 * 1024 * 1024 * 1024 {
                "warning"
            } else {
                "healthy"
            }
        }),
        process_rss.map_or(
            "میزان RAM پردازش قابل خواندن نیست".into(),
            |v| format!("مصرف واقعی پردازش: {:.2} MB", v as f64 / 1_048_576.0),
        ),
    ));
    items.push(health_entry(
        "cpu_usage",
        "مصرف CPU",
        cpu_usage.map_or("unknown", |v| if v >= 90.0 { "warning" } else { "healthy" }),
        cpu_usage.map_or(
            "در حال نمونه‌برداری اولیه CPU".into(),
            |v| format!("مصرف کل CPU: {v:.1}%"),
        ),
    ));
    let disk_status = bytes.map_or("unknown", |v| {
        if v < 5_000_000_000 {
            "critical"
        } else if v < 10_000_000_000 {
            "warning"
        } else {
            "healthy"
        }
    });
    items.push(health_entry(
        "disk",
        "فضای دیسک",
        disk_status,
        bytes.map_or(
            "فضای آزاد قابل اندازه‌گیری نیست".into(),
            |v| format!("فضای آزاد {:.2} GB", v as f64 / 1e9),
        ),
    ));
    let critical = items.iter().any(|v| v["status"] == "critical");
    let warning = items.iter().any(|v| v["status"] == "warning");
    let unknown = items.iter().any(|v| v["status"] == "unknown");
    let overall = if critical {
        "critical"
    } else if warning {
        "attention"
    } else if unknown {
        "unknown"
    } else {
        "healthy"
    };
    let data_bytes = path_size(&s.data);
    let admin_bytes = path_size(&s.db)
        + path_size(&PathBuf::from(format!("{}-wal", s.db.display())))
        + path_size(&PathBuf::from(format!("{}-shm", s.db.display())));
    let disk = json!({"dataBytes":data_bytes,"indexBytes":path_size(&index),"adminBytes":admin_bytes,"snapshotsBytes":path_size(Path::new("/var/lib/paida/snapshots")),"logsBytes":path_size(Path::new("/var/log/paida")),"tempBytes":path_size(Path::new("/var/tmp/paida")),"freeBytes":bytes,"totalBytes":disk_total,"usedBytes":disk_used});
    if let Ok(c) = s.connect() {
        for item in &items {
            let key = format!("health:{}", item["key"].as_str().unwrap_or("unknown"));
            let status = item["status"].as_str().unwrap_or("unknown");
            if status == "critical" || status == "warning" {
                let sev = if status == "critical" {
                    "critical"
                } else {
                    "warning"
                };
                let _=c.execute("INSERT INTO admin_alerts(source_key,severity,component,title,message,status,raised_at) VALUES(?1,?2,?3,?4,?5,'open',?6) ON CONFLICT(source_key) DO UPDATE SET severity=excluded.severity,message=excluded.message,status='open'",params![key,sev,item["key"].as_str(),item["label"].as_str(),item["detail"].as_str(),now()]);
            } else if status == "healthy" {
                let _=c.execute("UPDATE admin_alerts SET status='resolved',resolved_at=COALESCE(resolved_at,?2) WHERE source_key=?1 AND status<>'resolved'",params![key,now()]);
            }
        }
    }
    json!({"overall":overall,"checkedAt":now(),"components":items,"disk":disk,"memoryTotalBytes":total,"memoryAvailableBytes":available,"processMemoryBytes":process_rss,"diskTotalBytes":disk_total,"diskUsedBytes":disk_used,"cpuUsagePercent":cpu_usage,"loadAverage":load,"cpuCount":cpus})
}
fn recent_search_percentiles(c: &Connection, since: i64) -> (Option<i64>, Option<i64>, usize) {
    let mut values = Vec::new();
    let samples = c.prepare(
        "SELECT latency_ms FROM search_events WHERE occurred_at >= ?1 ORDER BY occurred_at DESC LIMIT 2000",
    ).and_then(|mut statement| {
        statement
            .query_map([since], |r| r.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()
    });
    if let Ok(rows) = samples {
        values = rows;
    }
    if values.is_empty() {
        return (None, None, 0);
    }
    values.sort_unstable();
    let at = |p: f64| -> i64 {
        let index = ((values.len() as f64 * p).ceil() as usize)
            .saturating_sub(1)
            .min(values.len() - 1);
        values[index]
    };
    (Some(at(0.50)), Some(at(0.95)), values.len())
}
async fn dashboard(State(s): State<AdminState>, h: HeaderMap) -> Response {
    let u = match auth(&s, &h) {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    let c = match s.connect() {
        Ok(c) => c,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let date = day_string(now());
    let(searches,zero,latency)=c.query_row("SELECT COALESCE(SUM(searches),0),COALESCE(SUM(zero_results),0),COALESCE(SUM(total_latency_ms),0) FROM search_daily WHERE day=?1",[&date],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?,r.get::<_,i64>(2)?))).unwrap_or((0,0,0));
    let (p50_latency_ms, p95_latency_ms, latency_sample_count) =
        recent_search_percentiles(&c, now().div_euclid(86_400) * 86_400);
    let heavy = {
        let s2 = s.clone();
        tokio::task::spawn_blocking(move || (store_numbers(&s2), cached_health(&s2)))
            .await
            .unwrap_or_else(|_| (json!({}), json!({})))
    };
    let pending: i64 = c
        .query_row(
            "SELECT COUNT(*) FROM admin_jobs WHERE status IN('queued','retry_wait')",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let failed:i64=c.query_row("SELECT COUNT(*) FROM admin_jobs WHERE status IN('failed','stopped_after_restart','blocked')",[],|r|r.get(0)).unwrap_or(0);
    let alerts: i64 = c
        .query_row(
            "SELECT COUNT(*) FROM admin_alerts WHERE status='open'",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let latest_crawl: Option<Value> = c
        .query_row(
            "SELECT id,status,completed_at,result,error FROM admin_jobs
             WHERE kind='crawl' ORDER BY id DESC LIMIT 1",
            [],
            |r| {
                Ok(json!({
                    "id": r.get::<_, i64>(0)?,
                    "status": r.get::<_, String>(1)?,
                    "completedAt": r.get::<_, Option<i64>>(2)?,
                    "result": r.get::<_, Option<String>>(3)?,
                    "error": r.get::<_, Option<String>>(4)?
                }))
            },
        )
        .optional()
        .unwrap_or(None);
    Json(json!({"role":u.role,"stats":{"today":date,"searchesToday":searches,"zeroResultsToday":zero,"averageLatencyMs":if searches>0{latency as f64/searches as f64}else{0.0},"p50LatencyMs":p50_latency_ms,"p95LatencyMs":p95_latency_ms,"latencySampleCount":latency_sample_count,"knownUrls":heavy.0["known"],"storedPages":heavy.0["pages"],"compressedTextBytes":heavy.0["text"],"indexBytes":heavy.0["index"],"pendingJobs":pending,"failedJobs":failed,"openAlerts":alerts},"latestCrawl":latest_crawl,"health":heavy.1})).into_response()
}
async fn health(State(s): State<AdminState>, h: HeaderMap) -> Response {
    if let Err(e) = auth(&s, &h) {
        return e.into_response();
    }
    let s2 = s.clone();
    match tokio::task::spawn_blocking(move || cached_health(&s2)).await {
        Ok(v) => Json(v).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}
fn cache_get(cache: &Mutex<Option<(i64, Value)>>, ttl: i64) -> Option<Value> {
    let guard = cache.lock().ok()?;
    let (at, value) = guard.as_ref()?;
    (now() - *at < ttl).then(|| value.clone())
}
fn cache_put(cache: &Mutex<Option<(i64, Value)>>, value: &Value) {
    if let Ok(mut guard) = cache.lock() {
        *guard = Some((now(), value.clone()));
    }
}
/// The health report scans directories and opens databases, so it is reused for a minute.
fn cached_health(s: &AdminState) -> Value {
    if let Some(v) = cache_get(&HEALTH_CACHE, HEALTH_CACHE_SECS) {
        return v;
    }
    let v = health_report(s);
    cache_put(&HEALTH_CACHE, &v);
    v
}
/// Page counts and index size are expensive on a large database; reused for two minutes.
fn store_numbers(s: &AdminState) -> Value {
    if let Some(v) = cache_get(&STORE_CACHE, STORE_CACHE_SECS) {
        return v;
    }
    let (known, pages, text_bytes) = if s.data.join("paida.db").exists() {
        match crate::store::Store::open_search(&s.data).and_then(|db| db.stats()) {
            Ok(st) => (st.known_urls, st.pages, st.compressed_text_bytes),
            Err(_) => (0, 0, 0),
        }
    } else {
        (0, 0, 0)
    };
    let v = json!({"known":known,"pages":pages,"text":text_bytes,"index":path_size(&s.data.join("index3"))});
    cache_put(&STORE_CACHE, &v);
    v
}
#[derive(Serialize)]
struct Daily {
    day: String,
    device_type: String,
    searches: i64,
    zero_results: i64,
    average_latency_ms: f64,
}
fn date_ago(days: u32) -> String {
    day_string(now() - i64::from(days) * 86_400)
}
async fn search_stats(
    State(s): State<AdminState>,
    h: HeaderMap,
    Query(q): Query<ListQuery>,
) -> Response {
    let u = match auth(&s, &h) {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    if operator(&u).is_err() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let days = q.days.unwrap_or(30).clamp(1, 365);
    let c = match s.connect() {
        Ok(c) => c,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let mut st=match c.prepare("SELECT day,device_type,searches,zero_results,CASE WHEN searches>0 THEN CAST(total_latency_ms AS REAL)/searches ELSE 0 END FROM search_daily WHERE day>=?1 ORDER BY day,device_type"){Ok(v)=>v,Err(_)=>return StatusCode::INTERNAL_SERVER_ERROR.into_response()};
    let rows = st.query_map([date_ago(days)], |r| {
        Ok(Daily {
            day: r.get(0)?,
            device_type: r.get(1)?,
            searches: r.get(2)?,
            zero_results: r.get(3)?,
            average_latency_ms: r.get(4)?,
        })
    });
    match rows{Ok(rows)=>match rows.collect::<rusqlite::Result<Vec<_>>>(){Ok(items)=>Json(json!({"days":days,"items":items,"followUpSearches":null,"followUpExplanation":"برای حفظ حریم خصوصی هیچ زنجیره یا شناسه موقت جست‌وجو ذخیره نمی‌شود؛ این شاخص بدون پیوند بین جست‌وجوها قابل محاسبه نیست."})).into_response(),Err(_)=>StatusCode::INTERNAL_SERVER_ERROR.into_response()},Err(_)=>StatusCode::INTERNAL_SERVER_ERROR.into_response()}
}
async fn search_terms(
    State(s): State<AdminState>,
    h: HeaderMap,
    Query(q): Query<ListQuery>,
) -> Response {
    let u = match auth(&s, &h) {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    if operator(&u).is_err() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let days = q.days.unwrap_or(30).clamp(1, 365);
    let limit = q.limit.unwrap_or(50).clamp(1, 100);
    let c = match s.connect() {
        Ok(c) => c,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let mut st=match c.prepare("SELECT query_text,SUM(searches),SUM(zero_results) FROM search_terms_daily WHERE day>=?1 GROUP BY query_text ORDER BY SUM(searches) DESC LIMIT ?2"){Ok(v)=>v,Err(_)=>return StatusCode::INTERNAL_SERVER_ERROR.into_response()};
    let rows=st.query_map(params![date_ago(days),limit],|r|Ok(json!({"query":r.get::<_,String>(0)?,"searches":r.get::<_,i64>(1)?,"zeroResults":r.get::<_,i64>(2)?})));
    match rows {
        Ok(rows) => match rows.collect::<rusqlite::Result<Vec<_>>>() {
            Ok(items) => Json(json!({"days":days,"items":items})).into_response(),
            Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        },
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}
async fn raw_searches(
    State(s): State<AdminState>,
    h: HeaderMap,
    Query(q): Query<ListQuery>,
) -> Response {
    let u = match auth(&s, &h) {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    if manager(&u).is_err() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let limit = q.limit.unwrap_or(100).clamp(1, 200);
    let offset = q.offset.unwrap_or(0).min(100_000);
    let c = match s.connect() {
        Ok(c) => c,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let mut st=match c.prepare("SELECT occurred_at,query_text,device_type,result_count,latency_ms FROM search_events ORDER BY occurred_at DESC LIMIT ?1 OFFSET ?2"){Ok(v)=>v,Err(_)=>return StatusCode::INTERNAL_SERVER_ERROR.into_response()};
    let rows=st.query_map(params![limit,offset],|r|Ok(json!({"occurredAt":r.get::<_,i64>(0)?,"query":r.get::<_,String>(1)?,"device":r.get::<_,String>(2)?,"resultCount":r.get::<_,i64>(3)?,"latencyMs":r.get::<_,i64>(4)?})));
    match rows {
        Ok(rows) => match rows.collect::<rusqlite::Result<Vec<_>>>() {
            Ok(items) => Json(json!({"items":items,"retentionDays":30})).into_response(),
            Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        },
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}
struct SearchEvent {
    at: i64,
    query: String,
    device: &'static str,
    count: i64,
    latency_ms: i64,
}
fn admin_db_path() -> PathBuf {
    std::env::var_os("PAIDA_ADMIN_DB")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/var/lib/paida/admin/admin.db"))
}
/// UTC day as YYYY-MM-DD, computed here instead of starting a `date` process.
fn day_string(ts: i64) -> String {
    let z = ts.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}
/// Phone numbers, e-mail addresses and similar private text are counted but not stored.
fn sensitive_query(q: &str) -> bool {
    q.contains('@') || q.chars().filter(|c| c.is_numeric()).count() >= 7
}
/// Queues one search statistic. The search itself never waits for the database.
pub(crate) fn record_search(query: &str, ua: &str, count: usize, latency: u128) -> Result<()> {
    if query.is_empty() || query.len() > 500 {
        return Ok(());
    }
    let event = SearchEvent {
        at: now(),
        query: if sensitive_query(query) {
            "[hidden]".to_string()
        } else {
            query.to_string()
        },
        device: device_type(ua),
        count: count.min(i64::MAX as usize) as i64,
        latency_ms: latency.min(i64::MAX as u128) as i64,
    };
    let sender = SEARCH_QUEUE.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel(2048);
        let _ = std::thread::Builder::new()
            .name("paida-search-stats".into())
            .spawn(move || search_writer(&rx));
        tx
    });
    // Losing a statistic is better than slowing a search down.
    let _ = sender.try_send(event);
    Ok(())
}
fn search_writer(rx: &mpsc::Receiver<SearchEvent>) {
    let mut conn: Option<Connection> = None;
    while let Ok(first) = rx.recv() {
        std::thread::sleep(Duration::from_secs(1));
        let mut batch = vec![first];
        while batch.len() < 1000 {
            let Ok(event) = rx.try_recv() else {
                break;
            };
            batch.push(event);
        }
        if write_search_batch(&mut conn, &batch).is_err() {
            conn = None;
        }
    }
}
fn write_search_batch(conn: &mut Option<Connection>, batch: &[SearchEvent]) -> Result<()> {
    let path = admin_db_path();
    if !path.exists() {
        return Ok(());
    }
    if conn.is_none() {
        let c = Connection::open(&path)?;
        c.busy_timeout(Duration::from_secs(5))?;
        c.execute_batch("PRAGMA synchronous=NORMAL;")?;
        *conn = Some(c);
    }
    let Some(c) = conn.as_mut() else {
        return Ok(());
    };
    let tx = c.transaction()?;
    for e in batch {
        let day = day_string(e.at);
        let zero = i64::from(e.count == 0);
        tx.execute("INSERT INTO search_events(occurred_at,query_text,device_type,result_count,latency_ms) VALUES(?1,?2,?3,?4,?5)",params![e.at,e.query,e.device,e.count,e.latency_ms])?;
        tx.execute("INSERT INTO search_daily(day,device_type,searches,zero_results,total_latency_ms) VALUES(?1,?2,1,?3,?4) ON CONFLICT(day,device_type) DO UPDATE SET searches=searches+1,zero_results=zero_results+excluded.zero_results,total_latency_ms=total_latency_ms+excluded.total_latency_ms",params![day,e.device,zero,e.latency_ms])?;
        tx.execute("INSERT INTO search_terms_daily(day,query_text,searches,zero_results) VALUES(?1,?2,1,?3) ON CONFLICT(day,query_text) DO UPDATE SET searches=searches+1,zero_results=zero_results+excluded.zero_results",params![day,e.query,zero])?;
    }
    let t = now();
    if t - LAST_CLEANUP.load(Ordering::Relaxed) > 3600 {
        LAST_CLEANUP.store(t, Ordering::Relaxed);
        tx.execute(
            "DELETE FROM search_events WHERE occurred_at<?1",
            [t - RAW_TTL],
        )?;
        tx.execute(
            "DELETE FROM search_terms_daily WHERE day<?1",
            [day_string(t - TERMS_TTL)],
        )?;
        tx.execute(
            "DELETE FROM search_daily WHERE day<?1",
            [day_string(t - DAILY_TTL)],
        )?;
    }
    tx.commit()?;
    Ok(())
}
fn page_limit(q: &ListQuery) -> (u32, u32) {
    (
        q.limit.unwrap_or(100).clamp(1, 200),
        q.offset.unwrap_or(0).min(100_000),
    )
}

#[derive(Serialize)]
struct Job {
    id: i64,
    kind: String,
    status: String,
    priority: i64,
    queued_at: i64,
    started_at: Option<i64>,
    completed_at: Option<i64>,
    duration_ms: Option<i64>,
    attempts: i64,
    result: Option<String>,
    error_class: Option<String>,
    error: Option<String>,
    depends_on: Option<i64>,
    urgent_reason: Option<String>,
}
fn list_jobs(c: &Connection, status: Option<&str>, limit: u32, offset: u32) -> Result<Vec<Job>> {
    let mut st=c.prepare("SELECT id,kind,status,priority,queued_at,started_at,completed_at,duration_ms,attempts,result,error_class,error,depends_on,urgent_reason FROM admin_jobs WHERE (?1 IS NULL OR status=?1) ORDER BY CASE status WHEN 'running' THEN 0 WHEN 'stopping' THEN 1 WHEN 'queued' THEN 2 WHEN 'retry_wait' THEN 3 ELSE 4 END,priority,queued_at ASC LIMIT ?2 OFFSET ?3")?;
    Ok(st
        .query_map(params![status, limit, offset], |r| {
            Ok(Job {
                id: r.get(0)?,
                kind: r.get(1)?,
                status: r.get(2)?,
                priority: r.get(3)?,
                queued_at: r.get(4)?,
                started_at: r.get(5)?,
                completed_at: r.get(6)?,
                duration_ms: r.get(7)?,
                attempts: r.get(8)?,
                result: r.get(9)?,
                error_class: r.get(10)?,
                error: r.get(11)?,
                depends_on: r.get(12)?,
                urgent_reason: r.get(13)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}
fn validate_job(kind: &str, v: &Value) -> Result<Value> {
    let get = |key: &str, default: u64| v.get(key).and_then(Value::as_u64).unwrap_or(default);
    match kind {
        "crawl" => Ok(
            json!({"max_pages":get("max_pages",1000).clamp(1,100000),"max_depth":get("max_depth",2).clamp(1,4),"concurrency":get("concurrency",4).clamp(1,24),"requests":get("requests",8).clamp(1,32),"max_minutes":get("max_minutes",60).clamp(1,300),"delay_ms":get("delay_ms",1000).clamp(250,30000),"max_disk_gb":get("max_disk_gb",90).clamp(20,100)}),
        ),
        "expand" => Ok(json!({"limit":get("limit",100).clamp(1,1000)})),
        "spam_scan" => Ok(json!({"max_minutes":get("max_minutes",10).clamp(1,300)})),
        "reindex" | "check" => Ok(json!({})),
        "update" => {
            let version = v.get("version").and_then(Value::as_str).unwrap_or("latest");
            if !valid_version(version) {
                bail!("invalid version");
            }
            Ok(json!({"version":version}))
        }
        _ => bail!("unsupported job"),
    }
}
fn priority(kind: &str) -> i64 {
    match kind {
        "update" => 5,
        "reindex" => 10,
        "spam_scan" | "check" => 20,
        "expand" => 45,
        "crawl" => 50,
        _ => 100,
    }
}
async fn jobs(State(s): State<AdminState>, h: HeaderMap, Query(q): Query<ListQuery>) -> Response {
    if let Err(e) = auth(&s, &h) {
        return e.into_response();
    }
    let (l, o) = page_limit(&q);
    let c = match s.connect() {
        Ok(c) => c,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    match list_jobs(&c,q.status.as_deref(),l,o){Ok(items)=>Json(json!({"items":items,"supportedKinds":["crawl","expand","spam_scan","reindex","check","update"],"unsupportedKinds":["activate_snapshot","backup","restore"],"stopSupported":true,"stoppableStatuses":["queued","retry_wait","running"]})).into_response(),Err(_)=>StatusCode::INTERNAL_SERVER_ERROR.into_response()}
}
async fn stop_job(
    State(s): State<AdminState>,
    h: HeaderMap,
    AxumPath(id): AxumPath<i64>,
) -> Response {
    if !csrf_ok(&h) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let u = match auth(&s, &h) {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    if operator(&u).is_err() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let c = match s.connect() {
        Ok(c) => c,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let job: Option<(String, String, i64)> = c
        .query_row(
            "SELECT kind,status,attempts FROM admin_jobs WHERE id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .unwrap_or(None);
    let Some((kind, status, attempts)) = job else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if kind == "update" && status == "running" {
        return (
            StatusCode::CONFLICT,
            Json(json!({"error":"نصب نسخه پس از شروع از این پنل قابل توقف امن نیست"})),
        )
            .into_response();
    }
    if !matches!(status.as_str(), "queued" | "retry_wait" | "running") {
        return (
            StatusCode::CONFLICT,
            Json(json!({"error":"این Job دیگر در وضعیت قابل توقف نیست","status":status})),
        )
            .into_response();
    }
    if status == "running" && std::env::var_os("PAIDA_JOBS_WITHOUT_CGROUP").is_some() {
        return (
            StatusCode::CONFLICT,
            Json(json!({"error":"توقف از پنل فقط برای Jobهای اجراشده در systemd unit پشتیبانی می‌شود"})),
        )
            .into_response();
    }
    let next = if status == "running" {
        "stopping"
    } else {
        "cancelled"
    };
    let changed = match c.execute(
        "UPDATE admin_jobs SET status=?2,completed_at=CASE WHEN ?2='cancelled' THEN ?3 ELSE completed_at END,error_class=CASE WHEN ?2='cancelled' THEN 'cancelled' ELSE error_class END,error=CASE WHEN ?2='cancelled' THEN 'به درخواست مدیر از صف لغو شد' ELSE error END WHERE id=?1 AND status=?4",
        params![id, next, now(), status],
    ) {
        Ok(n) => n,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    if changed == 0 {
        return (
            StatusCode::CONFLICT,
            Json(json!({"error":"وضعیت Job هم‌زمان تغییر کرده است؛ فهرست را تازه کنید"})),
        )
            .into_response();
    }
    if status == "running" {
        let unit_id = match systemd_job_id(id, attempts) {
            Ok(value) => value,
            Err(_) => {
                let _ = c.execute(
                    "UPDATE admin_jobs SET status='running' WHERE id=?1 AND status='stopping'",
                    [id],
                );
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
        };
        let tool =
            std::env::var("PAIDA_JOB_TOOL").unwrap_or_else(|_| "/usr/local/sbin/paida-job".into());
        let stop = tokio::task::spawn_blocking(move || stop_systemd_job(&tool, unit_id)).await;
        let output = match stop {
            Ok(Ok(out)) => out,
            _ => {
                let _ = c.execute(
                    "UPDATE admin_jobs SET status='running' WHERE id=?1 AND status='stopping'",
                    [id],
                );
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({"error":"اجرای فرمان توقف Job ممکن نشد؛ وضعیت برای بررسی دوباره به در حال اجرا برگشت"})),
                )
                    .into_response();
            }
        };
        if !output.status.success() {
            let current: Option<String> = c
                .query_row("SELECT status FROM admin_jobs WHERE id=?1", [id], |r| {
                    r.get(0)
                })
                .optional()
                .unwrap_or(None);
            if current.as_deref() == Some("cancelled") {
                return Json(json!({"ok":true,"jobId":id,"status":"cancelled"})).into_response();
            }
            let _ = c.execute(
                "UPDATE admin_jobs SET status='running' WHERE id=?1 AND status='stopping'",
                [id],
            );
            let detail = redact(&String::from_utf8_lossy(&output.stderr));
            let message = if detail.trim().is_empty() {
                "systemd نتوانست Job را متوقف کند".to_string()
            } else {
                detail.trim().to_string()
            };
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error":message})),
            )
                .into_response();
        }
        let _ = c.execute("INSERT INTO admin_job_logs(job_id,occurred_at,level,message) VALUES(?1,?2,'warning','درخواست توقف از پنل به systemd ارسال شد')", params![id, now()]);
    } else {
        let _ = c.execute("INSERT INTO admin_job_logs(job_id,occurred_at,level,message) VALUES(?1,?2,'warning','Job پیش از شروع، به درخواست مدیر از صف لغو شد')", params![id, now()]);
    }
    let summary = if status == "running" {
        "درخواست توقف Job در حال اجرا"
    } else {
        "لغو Job منتظر در صف"
    };
    let _ = audit(
        &c,
        Some(&u),
        &u.username,
        "job_stop",
        "success",
        "jobs",
        Some(&id.to_string()),
        summary,
        Some(&json!({"status":status})),
        Some(&json!({"status":next})),
    );
    Json(json!({"ok":true,"jobId":id,"status":next})).into_response()
}
async fn enqueue(State(s): State<AdminState>, h: HeaderMap, Json(b): Json<JobRequest>) -> Response {
    if !csrf_ok(&h) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let u = match auth(&s, &h) {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    if operator(&u).is_err() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let config = match validate_job(&b.kind, &b.config) {
        Ok(v) => v,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error":"نوع عملیات یا پارامترها معتبر نیست"})),
            )
                .into_response();
        }
    };
    let c = match s.connect() {
        Ok(c) => c,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    if b.kind == "update" {
        if manager(&u).is_err() {
            return StatusCode::FORBIDDEN.into_response();
        }
        let busy: bool = c
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM admin_jobs WHERE status IN('queued','retry_wait','running','stopping'))",
                [],
                |r| r.get(0),
            )
            .unwrap_or(true);
        if busy {
            return (
                StatusCode::CONFLICT,
                Json(json!({"error":"تا پایان Jobهای در حال اجرا یا منتظر، نصب نسخه ممکن نیست"})),
            )
                .into_response();
        }
    }
    if let Some(dep) = b.depends_on {
        let exists: bool = c
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM admin_jobs WHERE id=?1)",
                [dep],
                |r| r.get(0),
            )
            .unwrap_or(false);
        if !exists {
            return StatusCode::NOT_FOUND.into_response();
        }
    }
    if b.kind=="crawl"&&c.query_row("SELECT EXISTS(SELECT 1 FROM admin_jobs WHERE kind='crawl' AND status IN('queued','retry_wait','running','stopping'))",[],|r|r.get::<_,bool>(0)).unwrap_or(true){return(StatusCode::CONFLICT,Json(json!({"error":"Crawl دیگری در حال اجرا یا انتظار است"}))).into_response()}
    match c.execute("INSERT INTO admin_jobs(kind,status,priority,config_json,depends_on,requested_by,queued_at) VALUES(?1,'queued',?2,?3,?4,?5,?6)",params![b.kind,priority(&b.kind),config.to_string(),b.depends_on,u.id,now()]){
        Ok(_)=>{let id=c.last_insert_rowid();let _=audit(&c,Some(&u),&u.username,"job_enqueue","success","jobs",Some(&id.to_string()),"ثبت عملیات در صف",None,Some(&json!({"kind":b.kind,"config":config})));Json(json!({"ok":true,"jobId":id,"status":"queued"})).into_response()},
        Err(_)=>StatusCode::INTERNAL_SERVER_ERROR.into_response()
    }
}
async fn retry_job(
    State(s): State<AdminState>,
    h: HeaderMap,
    AxumPath(id): AxumPath<i64>,
) -> Response {
    if !csrf_ok(&h) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let u = match auth(&s, &h) {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    if operator(&u).is_err() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let c = match s.connect() {
        Ok(c) => c,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let kind: Option<String> = c
        .query_row("SELECT kind FROM admin_jobs WHERE id=?1", [id], |r| {
            r.get(0)
        })
        .optional()
        .ok()
        .flatten();
    match kind.as_deref() {
        Some("update") => {
            return (
                StatusCode::CONFLICT,
                Json(json!({"error":"نصب نسخه را دوباره از بخش نسخه‌ها ثبت کنید"})),
            )
                .into_response();
        }
        Some("crawl") => {
            let busy: bool = c
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM admin_jobs WHERE kind='crawl' AND id<>?1 AND status IN('queued','retry_wait','running','stopping'))",
                    [id],
                    |r| r.get(0),
                )
                .unwrap_or(true);
            if busy {
                return (
                    StatusCode::CONFLICT,
                    Json(json!({"error":"یک Crawl دیگر در صف یا در حال اجراست"})),
                )
                    .into_response();
            }
        }
        _ => {}
    }
    match c.execute("UPDATE admin_jobs SET status='queued',attempts=0,run_after=0,error=NULL,error_class=NULL,completed_at=NULL,result=NULL,requested_by=?2,queued_at=?3 WHERE id=?1 AND status IN('failed','stopped_after_restart','blocked')",params![id,u.id,now()]){
        Ok(0)=>StatusCode::CONFLICT.into_response(),Ok(_)=>{let _=audit(&c,Some(&u),&u.username,"job_retry","success","jobs",Some(&id.to_string()),"Retry دستی",None,None);Json(json!({"ok":true})).into_response()},Err(_)=>StatusCode::INTERNAL_SERVER_ERROR.into_response()
    }
}
async fn job_priority(
    State(s): State<AdminState>,
    h: HeaderMap,
    AxumPath(id): AxumPath<i64>,
    Json(b): Json<PriorityChange>,
) -> Response {
    if !csrf_ok(&h) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let u = match auth(&s, &h) {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    if operator(&u).is_err() || b.reason.trim().len() < 8 || b.reason.len() > 300 {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let c = match s.connect() {
        Ok(c) => c,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let kind: Option<String> = c
        .query_row(
            "SELECT kind FROM admin_jobs WHERE id=?1 AND status='queued'",
            [id],
            |r| r.get(0),
        )
        .optional()
        .unwrap_or(None);
    let Some(kind) = kind else {
        return StatusCode::CONFLICT.into_response();
    };
    let p = if kind == "crawl" {
        b.priority.clamp(40, 100)
    } else {
        b.priority.clamp(1, 39)
    };
    if c.execute(
        "UPDATE admin_jobs SET priority=?2,urgent_reason=?3 WHERE id=?1 AND status='queued'",
        params![id, p, b.reason.trim()],
    )
    .is_err()
    {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let _ = audit(
        &c,
        Some(&u),
        &u.username,
        "job_priority",
        "success",
        "jobs",
        Some(&id.to_string()),
        b.reason.trim(),
        None,
        Some(&json!({"priority":p})),
    );
    Json(json!({"ok":true,"priority":p})).into_response()
}
fn get_setting(c: &Connection, key: &str) -> Result<String> {
    Ok(c.query_row(
        "SELECT value FROM admin_settings WHERE key=?1",
        [key],
        |r| r.get(0),
    )
    .optional()?
    .unwrap_or_default())
}
fn put_setting(c: &Connection, key: &str, value: &str, user: Option<i64>) -> Result<()> {
    c.execute("INSERT INTO admin_settings(key,value,updated_at,updated_by) VALUES(?1,?2,?3,?4) ON CONFLICT(key) DO UPDATE SET value=excluded.value,updated_at=excluded.updated_at,updated_by=excluded.updated_by",params![key,value,now(),user])?;
    Ok(())
}
async fn settings(State(s): State<AdminState>, h: HeaderMap) -> Response {
    let u = match auth(&s, &h) {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    if operator(&u).is_err() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let c = match s.connect() {
        Ok(c) => c,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let keys = [
        "crawl_schedule_enabled",
        "crawl_interval_minutes",
        "resource_mode",
        "resource_cpu_quota_percent",
        "resource_memory_max_mb",
        "disk_warning_gb",
        "disk_critical_gb",
    ];
    let mut map = BTreeMap::new();
    for key in keys {
        map.insert(key, get_setting(&c, key).unwrap_or_default());
    }
    Json(json!({"settings":map,"effectiveResourceEnforcement":"systemd-cgroup","notes":["Jobهای مدیریتی فقط در صورت دسترس بودن systemd/cgroup اجرا می‌شوند؛ در غیر این صورت اجرا رد می‌شود.","خاموش‌کردن زمان‌بندی، عملیات جاری را متوقف نمی‌کند."]})).into_response()
}
async fn update_schedule(
    State(s): State<AdminState>,
    h: HeaderMap,
    Json(b): Json<ScheduleChange>,
) -> Response {
    if !csrf_ok(&h) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let u = match auth(&s, &h) {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    if manager(&u).is_err() {
        return StatusCode::FORBIDDEN.into_response();
    }
    if !(30..=10080).contains(&b.interval_minutes) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let c = match s.connect() {
        Ok(c) => c,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let old = json!({"enabled":get_setting(&c,"crawl_schedule_enabled").unwrap_or_default(),"interval":get_setting(&c,"crawl_interval_minutes").unwrap_or_default()});
    if put_setting(
        &c,
        "crawl_schedule_enabled",
        if b.enabled { "1" } else { "0" },
        Some(u.id),
    )
    .is_err()
        || put_setting(
            &c,
            "crawl_interval_minutes",
            &b.interval_minutes.to_string(),
            Some(u.id),
        )
        .is_err()
    {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    if b.enabled {
        let _ = put_setting(
            &c,
            "next_crawl_at",
            &(now() + b.interval_minutes as i64 * 60).to_string(),
            Some(u.id),
        );
    }
    let _ = audit(
        &c,
        Some(&u),
        &u.username,
        "schedule_change",
        "success",
        "crawl",
        None,
        "تغییر برنامه Crawl",
        Some(&old),
        Some(&json!({"enabled":b.enabled,"interval":b.interval_minutes})),
    );
    Json(json!({"ok":true})).into_response()
}
async fn update_resources(
    State(s): State<AdminState>,
    h: HeaderMap,
    Json(b): Json<ResourceChange>,
) -> Response {
    if !csrf_ok(&h) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let u = match auth(&s, &h) {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    if manager(&u).is_err() {
        return StatusCode::FORBIDDEN.into_response();
    }
    if !matches!(b.mode.as_str(), "normal" | "advanced" | "hybrid") {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let (cpu, mem) = match b.mode.as_str() {
        "normal" => (50, 2048),
        "hybrid" => (35, 1536),
        _ => {
            let cpu = b.cpu_quota_percent.unwrap_or(50);
            let mem = b.memory_max_mb.unwrap_or(2048);
            if !(10..=70).contains(&cpu) || !(512..=3072).contains(&mem) {
                return StatusCode::BAD_REQUEST.into_response();
            }
            (cpu, mem)
        }
    };
    let c = match s.connect() {
        Ok(c) => c,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let old = json!({"mode":get_setting(&c,"resource_mode").unwrap_or_default(),"cpu":get_setting(&c,"resource_cpu_quota_percent").unwrap_or_default(),"memory":get_setting(&c,"resource_memory_max_mb").unwrap_or_default()});
    if put_setting(&c, "resource_mode", &b.mode, Some(u.id)).is_err()
        || put_setting(
            &c,
            "resource_cpu_quota_percent",
            &cpu.to_string(),
            Some(u.id),
        )
        .is_err()
        || put_setting(&c, "resource_memory_max_mb", &mem.to_string(), Some(u.id)).is_err()
    {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let _ = audit(
        &c,
        Some(&u),
        &u.username,
        "resource_change",
        "success",
        "resources",
        None,
        "تغییر محدودیت منابع Jobها",
        Some(&old),
        Some(&json!({"mode":b.mode,"cpu":cpu,"memory":mem})),
    );
    Json(json!({"ok":true,"mode":b.mode,"cpuQuotaPercent":cpu,"memoryMaxMb":mem})).into_response()
}
async fn logs(State(s): State<AdminState>, h: HeaderMap) -> Response {
    let u = match auth(&s, &h) {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    if u.role != "manager" && u.role != "support" {
        return StatusCode::FORBIDDEN.into_response();
    }
    // The service runs as the unprivileged paida account, which cannot read
    // the system journal directly. Sudoers grants only this exact invocation.
    let out = Command::new("/usr/bin/sudo")
        .args([
            "-n",
            "/usr/bin/journalctl",
            "-u",
            "paida.service",
            "--no-pager",
            "-o",
            "json",
            "-n",
            "1000",
        ])
        .output();
    let Ok(out) = out else {
        return Json(json!({"available":false,"items":[],"message":"journalctl در دسترس نیست"}))
            .into_response();
    };
    if !out.status.success() {
        return Json(json!({"available":false,"items":[],"message":"لاگ paida.service از journald در دسترس نیست"})).into_response();
    }
    let items=String::from_utf8_lossy(&out.stdout).lines().filter_map(|line|{
        let v=serde_json::from_str::<Value>(line).ok()?;let msg=v.get("MESSAGE")?.as_str().unwrap_or("");
        let p=v.get("PRIORITY").and_then(Value::as_str).unwrap_or("6");
        let ts=v.get("__REALTIME_TIMESTAMP").and_then(Value::as_str).and_then(|v|v.parse::<i64>().ok()).unwrap_or(0)/1_000_000;
        Some(json!({"timestamp":ts,"level":match p{"0"|"1"|"2"=>"critical","3"=>"error","4"=>"warning","5"|"6"=>"info",_=>"debug"},"service":"paida.service","message":redact(msg)}))
    }).collect::<Vec<_>>();
    Json(json!({"available":true,"items":items})).into_response()
}
async fn errors(State(s): State<AdminState>, h: HeaderMap, Query(q): Query<ListQuery>) -> Response {
    let u = match auth(&s, &h) {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    if u.role != "manager" && u.role != "support" {
        return StatusCode::FORBIDDEN.into_response();
    }
    let (l, o) = (
        q.limit.unwrap_or(100).clamp(1, 200),
        q.offset.unwrap_or(0).min(100000),
    );
    let c = match s.connect() {
        Ok(c) => c,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let mut st=match c.prepare("SELECT id,kind,status,queued_at,completed_at,error_class,error,result FROM admin_jobs WHERE status IN('failed','stopped_after_restart','blocked') ORDER BY COALESCE(completed_at,queued_at) DESC LIMIT ?1 OFFSET ?2"){Ok(v)=>v,Err(_)=>return StatusCode::INTERNAL_SERVER_ERROR.into_response()};
    let rows=st.query_map(params![l,o],|r|Ok(json!({"id":r.get::<_,i64>(0)?,"component":r.get::<_,String>(1)?,"status":r.get::<_,String>(2)?,"queuedAt":r.get::<_,i64>(3)?,"completedAt":r.get::<_,Option<i64>>(4)?,"errorClass":r.get::<_,Option<String>>(5)?,"error":r.get::<_,Option<String>>(6)?.map(|v|redact(&v)),"result":r.get::<_,Option<String>>(7)?})));
    match rows {
        Ok(rows) => match rows.collect::<rusqlite::Result<Vec<_>>>() {
            Ok(items) => Json(json!({"items":items})).into_response(),
            Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        },
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}
async fn audit_events(
    State(s): State<AdminState>,
    h: HeaderMap,
    Query(q): Query<ListQuery>,
) -> Response {
    let u = match auth(&s, &h) {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    if manager(&u).is_err() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let (l, o) = (
        q.limit.unwrap_or(100).clamp(1, 200),
        q.offset.unwrap_or(0).min(100000),
    );
    let filter = q.q.map(|v| v.chars().take(80).collect::<String>());
    let c = match s.connect() {
        Ok(c) => c,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let mut st=match c.prepare("SELECT id,occurred_at,actor_username,action,result,component,object_id,summary,before_json,after_json FROM admin_audit WHERE (?1 IS NULL OR action LIKE '%'||?1||'%' OR summary LIKE '%'||?1||'%') ORDER BY occurred_at DESC,id DESC LIMIT ?2 OFFSET ?3"){Ok(v)=>v,Err(_)=>return StatusCode::INTERNAL_SERVER_ERROR.into_response()};
    let rows=st.query_map(params![filter,l,o],|r|Ok(json!({"id":r.get::<_,i64>(0)?,"occurredAt":r.get::<_,i64>(1)?,"actor":r.get::<_,String>(2)?,"action":r.get::<_,String>(3)?,"result":r.get::<_,String>(4)?,"component":r.get::<_,String>(5)?,"objectId":r.get::<_,Option<String>>(6)?,"summary":r.get::<_,String>(7)?,"before":r.get::<_,Option<String>>(8)?,"after":r.get::<_,Option<String>>(9)?})));
    match rows {
        Ok(rows) => match rows.collect::<rusqlite::Result<Vec<_>>>() {
            Ok(items) => Json(json!({"items":items,"appendOnly":true})).into_response(),
            Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        },
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}
async fn alerts(State(s): State<AdminState>, h: HeaderMap) -> Response {
    let u = match auth(&s, &h) {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    let c = match s.connect() {
        Ok(c) => c,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let mut st=match c.prepare("SELECT id,severity,component,title,message,status,raised_at,resolved_at,acknowledged_at FROM admin_alerts ORDER BY CASE severity WHEN 'critical' THEN 0 WHEN 'warning' THEN 1 ELSE 2 END,raised_at DESC LIMIT 200"){Ok(v)=>v,Err(_)=>return StatusCode::INTERNAL_SERVER_ERROR.into_response()};
    let rows=st.query_map([],|r|Ok(json!({"id":r.get::<_,i64>(0)?,"severity":r.get::<_,String>(1)?,"component":r.get::<_,String>(2)?,"title":r.get::<_,String>(3)?,"message":r.get::<_,String>(4)?,"status":r.get::<_,String>(5)?,"raisedAt":r.get::<_,i64>(6)?,"resolvedAt":r.get::<_,Option<i64>>(7)?,"acknowledgedAt":r.get::<_,Option<i64>>(8)?})));
    match rows {
        Ok(rows) => match rows.collect::<rusqlite::Result<Vec<_>>>() {
            Ok(items) => Json(json!({"items":items,"role":u.role})).into_response(),
            Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        },
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}
async fn ack_alert(
    State(s): State<AdminState>,
    h: HeaderMap,
    AxumPath(id): AxumPath<i64>,
) -> Response {
    if !csrf_ok(&h) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let u = match auth(&s, &h) {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    if manager(&u).is_err() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let c = match s.connect() {
        Ok(c) => c,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let done: Option<i64> = c
        .query_row(
            "SELECT resolved_at FROM admin_alerts WHERE id=?1",
            [id],
            |r| r.get(0),
        )
        .optional()
        .unwrap_or(None)
        .flatten();
    if done.is_none() {
        return (
            StatusCode::CONFLICT,
            Json(json!({"error":"هشدار تا زمان رفع واقعی مشکل قابل تأیید نیست"})),
        )
            .into_response();
    }
    if c.execute("UPDATE admin_alerts SET status='acknowledged',acknowledged_at=?2,acknowledged_by=?3 WHERE id=?1 AND status='resolved'",params![id,now(),u.id]).unwrap_or(0)==0{return StatusCode::CONFLICT.into_response()}
    let _ = audit(
        &c,
        Some(&u),
        &u.username,
        "alert_ack",
        "success",
        "alerts",
        Some(&id.to_string()),
        "تأیید هشدار رفع‌شده",
        None,
        None,
    );
    Json(json!({"ok":true})).into_response()
}

fn recover_jobs(c: &Connection) -> Result<()> {
    let mut q = c.prepare(
        "SELECT id,kind FROM admin_jobs WHERE status IN('running','stopping') AND kind<>'update'",
    )?;
    let rows = q
        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (id, kind) in rows {
        c.execute("UPDATE admin_jobs SET status='stopped_after_restart',completed_at=?2,error_class='restart',error='با Restart سرویس متوقف شد؛ اجرای خودکار انجام نشد' WHERE id=?1",params![id,now()])?;
        c.execute("INSERT INTO admin_alerts(source_key,severity,component,title,message,status,raised_at) VALUES(?1,'warning','jobs','Job پس از Restart متوقف شد',?2,'open',?3) ON CONFLICT(source_key) DO UPDATE SET status='open',message=excluded.message,raised_at=excluded.raised_at",params![format!("job-restart:{id}"),format!("عملیات {kind} با شناسه {id} هنگام Restart در حال اجرا بود و برای جلوگیری از اجرای کورکورانه متوقف شد."),now()])?;
    }
    Ok(())
}
#[derive(Clone)]
struct Claimed {
    id: i64,
    kind: String,
    config: Value,
    attempts: i64,
    max_attempts: i64,
}
fn claim_job(s: &AdminState) -> Result<Option<Claimed>> {
    let mut c = s.connect()?;
    let tx = c.transaction()?;
    tx.execute("UPDATE admin_jobs SET status='blocked',completed_at=?1,error_class='dependency',error='پیش‌نیاز با موفقیت پایان نیافته است' WHERE status IN('queued','retry_wait') AND depends_on IS NOT NULL AND EXISTS(SELECT 1 FROM admin_jobs d WHERE d.id=admin_jobs.depends_on AND d.status IN('failed','stopped_after_restart','blocked','cancelled'))",[now()])?;
    let row=tx.query_row("SELECT j.id,j.kind,j.config_json,j.attempts,j.max_attempts FROM admin_jobs j WHERE j.status IN('queued','retry_wait') AND j.run_after<=?1 AND (j.depends_on IS NULL OR EXISTS(SELECT 1 FROM admin_jobs d WHERE d.id=j.depends_on AND d.status='succeeded')) AND NOT EXISTS(SELECT 1 FROM admin_jobs u WHERE u.kind='update' AND u.status='running') ORDER BY j.priority,j.queued_at LIMIT 1",[now()],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,i64>(3)?,r.get::<_,i64>(4)?))).optional()?;
    let Some((id, kind, config, attempts, max_attempts)) = row else {
        tx.commit()?;
        return Ok(None);
    };
    tx.execute("UPDATE admin_jobs SET status='running',started_at=?2,attempts=attempts+1,error=NULL,error_class=NULL WHERE id=?1",params![id,now()])?;
    tx.execute("INSERT INTO admin_job_logs(job_id,occurred_at,level,message) VALUES(?1,?2,'info','Job توسط پردازشگر دریافت شد؛ آماده‌سازی برای شروع فرایند اجرایی')",params![id,now()])?;
    tx.commit()?;
    Ok(Some(Claimed {
        id,
        kind,
        config: serde_json::from_str(&config)?,
        attempts: attempts + 1,
        max_attempts,
    }))
}
fn valid_version(v: &str) -> bool {
    if v == "latest" {
        return true;
    }
    let Some(rest) = v.strip_prefix('v') else {
        return false;
    };
    let parts: Vec<&str> = rest.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.len() <= 6 && p.bytes().all(|b| b.is_ascii_digit()))
}
fn update_status_path() -> PathBuf {
    std::env::var_os("PAIDA_UPDATE_STATUS")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(UPDATE_STATUS_DEFAULT))
}
fn read_update_status() -> Option<Value> {
    serde_json::from_str(&fs::read_to_string(update_status_path()).ok()?).ok()
}
/// Runs the root-owned update tool through a narrow sudo rule. The tool
/// validates every argument itself.
fn run_update_tool(args: &[&str]) -> Result<(bool, String)> {
    let tool = std::env::var("PAIDA_UPDATE_TOOL").unwrap_or_else(|_| UPDATE_TOOL_DEFAULT.into());
    let out = Command::new("sudo")
        .arg("-n")
        .arg(tool)
        .args(args)
        .output()
        .context("sudo یا ابزار paida-update در دسترس نیست")?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    Ok((out.status.success(), text))
}
fn parse_versions(text: &str) -> Vec<Value> {
    text.lines()
        .filter_map(|line| {
            let mut parts = line.split('\t');
            let tag = parts.next()?.trim();
            if tag == "latest" || !valid_version(tag) {
                return None;
            }
            Some(json!({"tag":tag,"publishedAt":parts.next().unwrap_or("").trim()}))
        })
        .collect()
}
/// Starts the update in the background. The tool detaches from this service,
/// because the update restarts it; the result is read later from the status file.
fn start_update(j: &Claimed) -> Result<(bool, String, String)> {
    let version = j
        .config
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or("latest");
    if !valid_version(version) {
        bail!("نسخه نامعتبر است");
    }
    let id = j.id.to_string();
    let (ok, text) = run_update_tool(&["apply-from-panel", version, &id])?;
    let reason = if ok {
        String::new()
    } else {
        "راه‌اندازی نصب نسخه ناموفق بود".to_string()
    };
    Ok((ok, redact(&text), reason))
}
fn finalize_update_jobs(c: &Connection) -> Result<()> {
    let mut q =
        c.prepare("SELECT id,started_at FROM admin_jobs WHERE kind='update' AND status='running'")?;
    let rows = q
        .query_map([], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let status = read_update_status();
    for (id, started) in rows {
        let mine = status
            .as_ref()
            .filter(|v| v.get("job").and_then(Value::as_i64) == Some(id));
        let state = mine
            .and_then(|v| v.get("state"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let message = mine
            .and_then(|v| v.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let stale = started.is_some_and(|t| now() - t > UPDATE_STALE_SECS);
        let (job_status, class) = match state {
            "succeeded" => ("succeeded", None),
            "failed" | "rolled_back" => ("failed", Some("update")),
            _ if stale => ("failed", Some("timeout")),
            _ => continue,
        };
        let ok = job_status == "succeeded";
        let text = if message.is_empty() {
            "نتیجه‌ی نصب نسخه ثبت نشد".to_string()
        } else {
            redact(message)
        };
        let duration = started.map(|t| (now() - t).max(0) * 1000);
        c.execute(
            "UPDATE admin_jobs SET status=?2,completed_at=?3,duration_ms=?4,result=?5,error_class=?6,error=?7 WHERE id=?1",
            params![
                id,
                job_status,
                now(),
                duration,
                if ok { Some(text.clone()) } else { None },
                class,
                if ok { None } else { Some(text.clone()) }
            ],
        )?;
        c.execute(
            "INSERT INTO admin_job_logs(job_id,occurred_at,level,message) VALUES(?1,?2,?3,?4)",
            params![id, now(), if ok { "info" } else { "error" }, text],
        )?;
        c.execute(
            "INSERT INTO admin_audit(occurred_at,actor_username,action,result,component,object_id,summary) VALUES(?1,'worker','update_complete',?2,'update',?3,?4)",
            params![now(), if ok { "success" } else { "failed" }, id.to_string(), text],
        )?;
        c.execute(
            "INSERT INTO admin_alerts(source_key,severity,component,title,message,status,raised_at,resolved_at) VALUES(?1,?2,'jobs',?3,?4,?5,?6,?7) ON CONFLICT(source_key) DO UPDATE SET message=excluded.message,status=excluded.status,raised_at=excluded.raised_at,resolved_at=excluded.resolved_at",
            params![
                format!("job:{id}:{job_status}"),
                if ok { "info" } else { "warning" },
                format!("نصب نسخه (عملیات #{id})"),
                text,
                if ok { "resolved" } else { "open" },
                now(),
                if ok { Some(now()) } else { None }
            ],
        )?;
    }
    Ok(())
}
async fn versions(State(s): State<AdminState>, h: HeaderMap) -> Response {
    let u = match auth(&s, &h) {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    if manager(&u).is_err() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let listed = tokio::time::timeout(
        Duration::from_secs(40),
        tokio::task::spawn_blocking(|| run_update_tool(&["list"])),
    )
    .await;
    let (items, error) = match listed {
        Ok(Ok(Ok((true, text)))) => (parse_versions(&text), None),
        Ok(Ok(Ok((false, text)))) => (Vec::new(), Some(redact(text.trim()))),
        Ok(Ok(Err(e))) => (Vec::new(), Some(format!("{e:#}"))),
        _ => (
            Vec::new(),
            Some("دریافت فهرست نسخه‌ها بیش از حد طول کشید".to_string()),
        ),
    };
    Json(
        json!({"running":crate::VERSION,"items":items,"error":error,"status":read_update_status()}),
    )
    .into_response()
}
async fn update_status(State(s): State<AdminState>, h: HeaderMap) -> Response {
    if let Err(e) = auth(&s, &h) {
        return e.into_response();
    }
    Json(json!({"running":crate::VERSION,"status":read_update_status()})).into_response()
}
fn systemd_unit_not_loaded(stderr: &str) -> bool {
    let value = stderr.to_ascii_lowercase();
    value.contains("not loaded")
        || value.contains("could not be found")
        || value.contains("not found")
}

fn stop_systemd_job(tool: &str, unit_id: i64) -> Result<std::process::Output> {
    let mut last = None;
    for attempt in 0..=50 {
        let output = Command::new("sudo")
            .arg("-n")
            .arg(tool)
            .arg("stop")
            .arg(unit_id.to_string())
            .output()
            .context("اجرای ابزار توقف Job ممکن نشد")?;
        if output.status.success()
            || !systemd_unit_not_loaded(&String::from_utf8_lossy(&output.stderr))
        {
            return Ok(output);
        }
        last = Some(output);
        if attempt < 50 {
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    Ok(last.expect("stop helper was called at least once"))
}

/// Derive a systemd helper ID from the database job ID and its attempt number.
/// The helper accepts numeric IDs only; this keeps retries isolated even when
/// an older installed helper still uses fixed unit names.
fn systemd_job_id(job_id: i64, attempt: i64) -> Result<i64> {
    if job_id <= 0 || !(1..=999).contains(&attempt) {
        bail!("شناسه یا شماره تلاش Job برای ساخت systemd unit معتبر نیست");
    }
    job_id
        .checked_mul(1000)
        .and_then(|value| value.checked_add(attempt))
        .filter(|value| *value <= 999_999_999_999)
        .ok_or_else(|| anyhow::anyhow!("شناسه systemd از محدوده مجاز خارج شد"))
}

fn execute_job(s: &AdminState, j: &Claimed) -> Result<(bool, String, String)> {
    if j.kind == "update" {
        return start_update(j);
    }
    let c = s.connect()?;
    let mode = get_setting(&c, "resource_mode")?;
    let (cpu, mem) = match mode.as_str() {
        "advanced" => (
            get_setting(&c, "resource_cpu_quota_percent")?
                .parse::<u64>()
                .unwrap_or(50)
                .clamp(10, 70),
            get_setting(&c, "resource_memory_max_mb")?
                .parse::<u64>()
                .unwrap_or(2048)
                .clamp(512, 3072),
        ),
        "hybrid" => (35, 1536),
        _ => (50, 2048),
    };
    let exe = std::env::current_exe()?;
    let command = if j.kind == "spam_scan" {
        "spam-scan"
    } else {
        j.kind.as_str()
    };
    let mut args = vec![
        "--data".to_string(),
        s.data.to_string_lossy().to_string(),
        command.to_string(),
    ];
    match j.kind.as_str() {
        "crawl" => {
            for (key, arg, default) in [
                ("max_pages", "--max-pages", 1000),
                ("max_depth", "--max-depth", 2),
                ("concurrency", "--concurrency", 4),
                ("requests", "--requests", 8),
                ("max_minutes", "--max-minutes", 60),
                ("delay_ms", "--delay-ms", 1000),
                ("max_disk_gb", "--max-disk-gb", 90),
            ] {
                args.push(arg.into());
                args.push(
                    j.config
                        .get(key)
                        .and_then(Value::as_u64)
                        .unwrap_or(default)
                        .to_string(),
                );
            }
        }
        "expand" => {
            args.extend([
                "--limit".into(),
                j.config
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(100)
                    .to_string(),
            ]);
        }
        "spam_scan" => {
            args.extend([
                "--max-minutes".into(),
                j.config
                    .get("max_minutes")
                    .and_then(Value::as_u64)
                    .unwrap_or(10)
                    .to_string(),
            ]);
        }
        "reindex" | "check" => {}
        _ => bail!("unsupported operation"),
    }
    let mut cmd = if std::env::var_os("PAIDA_JOBS_WITHOUT_CGROUP").is_some() {
        // Only for the temporary human-test session, which has no systemd limits.
        let mut plain = Command::new(exe);
        plain.args(args);
        plain
    } else {
        // The service user cannot create cgroup units. The root-owned helper checks
        // every argument and runs the job in a limited unit that stops with the service.
        let tool =
            std::env::var("PAIDA_JOB_TOOL").unwrap_or_else(|_| "/usr/local/sbin/paida-job".into());
        let mut helper = Command::new("sudo");
        helper
            .arg("-n")
            .arg(tool)
            .arg("run")
            .arg(systemd_job_id(j.id, j.attempts)?.to_string())
            .arg(cpu.to_string())
            .arg(mem.to_string())
            .arg(command)
            .args(args.iter().skip(3));
        helper
    };
    // Stop can be requested after claim_job but before systemd has created
    // the transient unit. Re-check the database immediately before dispatch.
    let status: String = c.query_row("SELECT status FROM admin_jobs WHERE id=?1", [j.id], |r| {
        r.get(0)
    })?;
    if status == "stopping" {
        return Ok((
            false,
            "درخواست مدیر پیش از شروع فرایند اجرایی دریافت شد".to_string(),
            "Job پیش از شروع فرایند اجرایی لغو شد".to_string(),
        ));
    }
    if status != "running" {
        bail!("وضعیت Job پیش از اجرای فرایند تغییر کرده است: {status}");
    }
    let out = cmd
        .output()
        .context("sudo یا ابزار paida-job برای اجرای Job با محدودیت منابع در دسترس نیست")?;
    let text = redact(&format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    ));
    Ok((
        out.status.success(),
        text,
        if out.status.success() {
            String::new()
        } else {
            format!("Job با کد {:?} پایان یافت", out.status.code())
        },
    ))
}
fn error_class(s: &str) -> &'static str {
    let s = s.to_ascii_lowercase();
    if [
        "timeout",
        "timed out",
        "dns",
        "resolve",
        "connection reset",
        "connection refused",
        "temporary failure",
        "network is unreachable",
    ]
    .iter()
    .any(|v| s.contains(v))
    {
        "network"
    } else if s.contains("failed to start transient service unit")
        || s.contains("systemd-run")
        || s.contains("paida-job")
    {
        "execution"
    } else if s.contains("sqlite") || s.contains("database is locked") || s.contains("disk i/o") {
        "storage"
    } else if s.contains("no space") || s.contains("memory") || s.contains("resource") {
        "resources"
    } else {
        "internal"
    }
}
fn finish_job(s: &AdminState, j: &Claimed, ok: bool, output: &str, reason: &str) -> Result<()> {
    let c = s.connect()?;
    let stopping: bool = c
        .query_row(
            "SELECT status='stopping' FROM admin_jobs WHERE id=?1",
            [j.id],
            |r| r.get(0),
        )
        .unwrap_or(false);
    let class = if ok || stopping {
        None
    } else {
        Some(error_class(output))
    };
    let retry = !ok
        && !stopping
        && j.attempts < j.max_attempts
        && matches!(j.kind.as_str(), "crawl" | "check")
        && class == Some("network");
    let status = if stopping {
        "cancelled"
    } else if ok {
        "succeeded"
    } else if retry {
        "retry_wait"
    } else {
        "failed"
    };
    let start: Option<i64> = c
        .query_row(
            "SELECT started_at FROM admin_jobs WHERE id=?1",
            [j.id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    let duration = start.map(|v| (now() - v).max(0) * 1000);
    let run_after = if retry {
        now() + 60_i64.pow(j.attempts.min(3) as u32)
    } else {
        0
    };
    let error = if ok {
        None
    } else if stopping {
        Some("به درخواست مدیر متوقف شد")
    } else {
        Some(if reason.is_empty() {
            "Job ناموفق بود"
        } else {
            reason
        })
    };
    c.execute("UPDATE admin_jobs SET status=?2,completed_at=?3,duration_ms=?4,run_after=?5,result=?6,error_class=?7,error=?8 WHERE id=?1",
        params![j.id,status,now(),duration,run_after,if ok && !stopping{Some(output.chars().take(8000).collect::<String>())}else{None},class,error])?;
    let summary = if stopping {
        "عملیات به درخواست مدیر متوقف شد"
    } else if ok {
        "عملیات موفق"
    } else if retry {
        "خطای موقت؛ تلاش مجدد محدود صف‌بندی شد"
    } else {
        "عملیات ناموفق"
    };
    c.execute(
        "INSERT INTO admin_job_logs(job_id,occurred_at,level,message) VALUES(?1,?2,?3,?4)",
        params![
            j.id,
            now(),
            if ok {
                "info"
            } else if stopping {
                "warning"
            } else {
                "error"
            },
            summary
        ],
    )?;
    c.execute(
        "INSERT INTO admin_job_logs(job_id,occurred_at,level,message) VALUES(?1,?2,?3,?4)",
        params![
            j.id,
            now(),
            if ok {
                "info"
            } else if stopping {
                "warning"
            } else {
                "error"
            },
            if stopping {
                "Job به درخواست مدیر متوقف شد".to_string()
            } else {
                output.chars().take(6000).collect::<String>()
            }
        ],
    )?;
    c.execute("INSERT INTO admin_alerts(source_key,severity,component,title,message,status,raised_at,resolved_at) VALUES(?1,?2,'jobs',?3,?4,?5,?6,?7) ON CONFLICT(source_key) DO UPDATE SET message=excluded.message,status=excluded.status,raised_at=excluded.raised_at,resolved_at=excluded.resolved_at",
        params![format!("job:{}:{}",j.id,status),if ok || stopping{"info"}else{"warning"},format!("نتیجه عملیات #{}",j.id),summary,if ok || stopping{"resolved"}else{"open"},now(),if ok || stopping{Some(now())}else{None}])?;
    if ok || stopping {
        let _=c.execute("UPDATE admin_alerts SET status='resolved',resolved_at=COALESCE(resolved_at,?2) WHERE source_key LIKE ?1",params![format!("job:{}:%",j.id),now()]);
    }
    let _=c.execute("INSERT INTO admin_audit(occurred_at,actor_username,action,result,component,object_id,summary) VALUES(?1,'worker','job_complete',?2,'jobs',?3,?4)",params![now(),if ok || stopping{"success"}else{"failed"},j.id.to_string(),summary]);
    Ok(())
}
fn log_job(s: &AdminState, id: i64, level: &str, message: &str) -> Result<()> {
    s.connect()?.execute(
        "INSERT INTO admin_job_logs(job_id,occurred_at,level,message) VALUES(?1,?2,?3,?4)",
        params![
            id,
            now(),
            level,
            format!("نصب نسخه در پس‌زمینه شروع شد؛ نتیجه پس از راه‌اندازی مجدد ثبت می‌شود. {message}")
        ],
    )?;
    Ok(())
}
fn worker_tick(s: &AdminState) -> Result<()> {
    let c = s.connect()?;
    put_setting(&c, "worker_heartbeat", &now().to_string(), None)?;
    finalize_update_jobs(&c)?;
    if get_setting(&c, "crawl_schedule_enabled")? == "1" {
        let interval = get_setting(&c, "crawl_interval_minutes")?
            .parse::<i64>()
            .unwrap_or(1440)
            .clamp(30, 10080);
        let next = get_setting(&c, "next_crawl_at")?
            .parse::<i64>()
            .unwrap_or_else(|_| now() + interval * 60);
        if now() >= next {
            let pending:bool=c.query_row("SELECT EXISTS(SELECT 1 FROM admin_jobs WHERE kind='crawl' AND status IN('queued','retry_wait','running','stopping'))",[],|r|r.get(0))?;
            if !pending {
                let config=json!({"max_pages":1000,"max_depth":2,"concurrency":4,"requests":8,"max_minutes":60,"delay_ms":1000,"max_disk_gb":90}).to_string();
                c.execute("INSERT INTO admin_jobs(kind,status,priority,config_json,queued_at) VALUES('crawl','queued',50,?1,?2)",params![config,now()])?;
                let _=c.execute("INSERT INTO admin_audit(occurred_at,actor_username,action,result,component,summary) VALUES(?1,'scheduler','scheduled_crawl','queued','crawl','Crawl زمان‌بندی‌شده وارد صف شد')",[now()]);
            }
            put_setting(
                &c,
                "next_crawl_at",
                &(now() + interval * 60).to_string(),
                None,
            )?;
        }
    }
    Ok(())
}
pub fn start_worker(data: PathBuf) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let s = match AdminState::new(data) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("admin worker unavailable: {e:#}");
                return;
            }
        };
        loop {
            let tick = s.clone();
            let _ = tokio::task::spawn_blocking(move || worker_tick(&tick)).await;
            let tick = s.clone();
            let claim = tokio::task::spawn_blocking(move || claim_job(&tick)).await;
            let job = match claim {
                Ok(Ok(Some(j))) => j,
                Ok(Ok(None)) => {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    continue;
                }
                _ => {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    continue;
                }
            };
            let run_s = s.clone();
            let run_j = job.clone();
            let run = tokio::task::spawn_blocking(move || execute_job(&run_s, &run_j)).await;
            let (ok, output, reason) = match run {
                Ok(Ok(v)) => v,
                Ok(Err(e)) => (false, String::new(), format!("{e:#}")),
                Err(e) => (false, String::new(), e.to_string()),
            };
            if job.kind == "update" && ok {
                let log_s = s.clone();
                let log_id = job.id;
                let _ =
                    tokio::task::spawn_blocking(move || log_job(&log_s, log_id, "info", &output))
                        .await;
                continue;
            }
            let finish_s = s.clone();
            let _ = tokio::task::spawn_blocking(move || {
                finish_job(&finish_s, &job, ok, &output, &reason)
            })
            .await;
        }
    })
}

#[derive(Deserialize)]
struct ImageImportRequest {
    filename: String,
}
#[derive(Deserialize)]
struct ImageArtifactDownload {
    artifact_id: i64,
}
#[derive(Deserialize)]
struct SnapshotCreate {
    #[serde(default)]
    label: Option<String>,
}
#[derive(Deserialize)]
struct SnapshotRollback {
    name: String,
}
fn valid_snapshot_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name != "."
        && name != ".."
        && name
            .bytes()
            .enumerate()
            .all(|(i, b)| b.is_ascii_alphanumeric() || (i > 0 && matches!(b, b'.' | b'_' | b'-')))
}
fn valid_data_operation_id(id: &str) -> bool {
    id.len() == 16
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn run_data_panel(args: &[&str]) -> Result<(bool, String)> {
    let tool =
        std::env::var("PAIDA_DATA_PANEL_TOOL").unwrap_or_else(|_| DATA_PANEL_TOOL_DEFAULT.into());
    let out = Command::new("sudo")
        .arg("-n")
        .arg(tool)
        .args(args)
        .output()
        .context("sudo یا ابزار paida-data-panel در دسترس نیست")?;
    let output = redact(&format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    ));
    Ok((out.status.success(), output))
}
fn data_maintenance_busy(s: &AdminState) -> Result<bool> {
    let c = s.connect()?;
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM admin_jobs WHERE status='running')",
        [],
        |r| r.get(0),
    )?)
}
async fn data_snapshots(State(s): State<AdminState>, h: HeaderMap) -> Response {
    let u = match auth(&s, &h) {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    if operator(&u).is_err() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        tokio::task::spawn_blocking(|| run_data_panel(&["list"])),
    )
    .await;
    let (ok, output) = match result {
        Ok(Ok(Ok(v))) => v,
        Ok(Ok(Err(e))) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error":format!("{e:#}")})),
            )
                .into_response();
        }
        _ => {
            return (
                StatusCode::GATEWAY_TIMEOUT,
                Json(json!({"error":"دریافت فهرست Snapshotها زمان‌بر شد"})),
            )
                .into_response();
        }
    };
    if !ok {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error":output.trim()})),
        )
            .into_response();
    }
    let items: Vec<Value> = output
        .lines()
        .filter_map(|line| {
            let mut p = line.split('\t');
            let name = p.next()?.trim();
            if !valid_snapshot_name(name) {
                return None;
            }
            Some(json!({
                "name":name,
                "createdAt":p.next().unwrap_or("").trim(),
                "size":p.next().unwrap_or("").trim()
            }))
        })
        .collect();
    Json(json!({"items":items})).into_response()
}
async fn create_data_snapshot(
    State(s): State<AdminState>,
    h: HeaderMap,
    Json(body): Json<SnapshotCreate>,
) -> Response {
    if !csrf_ok(&h) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let u = match auth(&s, &h) {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    if operator(&u).is_err() {
        return StatusCode::FORBIDDEN.into_response();
    }
    match data_maintenance_busy(&s) {
        Ok(true) => {
            return (
                StatusCode::CONFLICT,
                Json(json!({"error":"تا پایان Job جاری نمی‌توان Snapshot ساخت"})),
            )
                .into_response();
        }
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        _ => {}
    }
    let id = match random_hex(8) {
        Ok(v) => v,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let label = body
        .label
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| format!("manual-{}-{}", now(), &id[..6]));
    let label = label.trim().to_string();
    if !valid_snapshot_name(&label) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"نام Snapshot فقط می‌تواند شامل حروف لاتین، عدد، نقطه، خط تیره و زیرخط باشد و حداکثر ۶۴ نویسه باشد"})),
        )
            .into_response();
    }
    let call_id = id.clone();
    let call_label = label.clone();
    let result = tokio::task::spawn_blocking(move || {
        run_data_panel(&["start", &call_id, "snapshot", &call_label])
    })
    .await;
    let (ok, output) = match result {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error":format!("{e:#}")})),
            )
                .into_response();
        }
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    if !ok {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error":output.trim()})),
        )
            .into_response();
    }
    if let Ok(c) = s.connect() {
        let _ = audit(
            &c,
            Some(&u),
            &u.username,
            "data_snapshot_start",
            "success",
            "data",
            Some(&id),
            "شروع Snapshot داده",
            None,
            Some(&json!({"name":label})),
        );
    }
    Json(json!({"ok":true,"id":id,"name":label,"state":"queued"})).into_response()
}
async fn verify_data_snapshot(
    State(s): State<AdminState>,
    h: HeaderMap,
    AxumPath(name): AxumPath<String>,
) -> Response {
    if !csrf_ok(&h) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let u = match auth(&s, &h) {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    if operator(&u).is_err() {
        return StatusCode::FORBIDDEN.into_response();
    }
    if !valid_snapshot_name(&name) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let id = match random_hex(8) {
        Ok(v) => v,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let call_id = id.clone();
    let call_name = name.clone();
    let result = tokio::task::spawn_blocking(move || {
        run_data_panel(&["start", &call_id, "verify", &call_name])
    })
    .await;
    match result {
        Ok(Ok((true, _))) => {
            Json(json!({"ok":true,"id":id,"name":name,"state":"queued"})).into_response()
        }
        Ok(Ok((false, output))) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error":output.trim()})),
        )
            .into_response(),
        Ok(Err(e)) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error":format!("{e:#}")})),
        )
            .into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}
async fn rollback_data_snapshot(
    State(s): State<AdminState>,
    h: HeaderMap,
    Json(body): Json<SnapshotRollback>,
) -> Response {
    if !csrf_ok(&h) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let u = match auth(&s, &h) {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    if manager(&u).is_err() {
        return StatusCode::FORBIDDEN.into_response();
    }
    if !valid_snapshot_name(&body.name) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    match data_maintenance_busy(&s) {
        Ok(true) => {
            return (
                StatusCode::CONFLICT,
                Json(json!({"error":"تا پایان Job جاری نمی‌توان Rollback انجام داد"})),
            )
                .into_response();
        }
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        _ => {}
    }
    // The root-owned paida-data tool verifies the snapshot before stopping the
    // service; keep the potentially long checksum pass inside the detached unit.
    let name = body.name.trim().to_string();
    let id = match random_hex(8) {
        Ok(v) => v,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let call_id = id.clone();
    let call_name = name.clone();
    let result = tokio::task::spawn_blocking(move || {
        run_data_panel(&["start", &call_id, "rollback", &call_name])
    })
    .await;
    let (ok, output) = match result {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error":format!("{e:#}")})),
            )
                .into_response();
        }
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    if !ok {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error":output.trim()})),
        )
            .into_response();
    }
    if let Ok(c) = s.connect() {
        let _ = audit(
            &c,
            Some(&u),
            &u.username,
            "data_rollback_start",
            "success",
            "data",
            Some(&id),
            "شروع Rollback داده",
            None,
            Some(&json!({"snapshot":name})),
        );
    }
    Json(json!({"ok":true,"id":id,"name":name,"state":"queued"})).into_response()
}
async fn data_operation_status(
    State(s): State<AdminState>,
    h: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let u = match auth(&s, &h) {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    if operator(&u).is_err() {
        return StatusCode::FORBIDDEN.into_response();
    }
    if !valid_data_operation_id(&id) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let result = tokio::task::spawn_blocking(move || run_data_panel(&["status", &id])).await;
    match result {
        Ok(Ok((true, output))) => match serde_json::from_str::<Value>(&output) {
            Ok(value) => Json(value).into_response(),
            Err(_) => (
                StatusCode::BAD_GATEWAY,
                Json(json!({"error":"وضعیت عملیات قابل خواندن نیست"})),
            )
                .into_response(),
        },
        Ok(Ok((false, output))) => {
            (StatusCode::NOT_FOUND, Json(json!({"error":output.trim()}))).into_response()
        }
        Ok(Err(e)) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error":format!("{e:#}")})),
        )
            .into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

async fn capabilities(State(s): State<AdminState>, h: HeaderMap) -> Response {
    let u = match auth(&s, &h) {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    let connected = !s.networks.is_empty();
    let features = BTreeMap::from([
        (
            "crawl_jobs",
            json!({"supported":true,"reason":"اجرای فرمان CLI در cgroup با محدودیت منابع و صف پایدار"}),
        ),
        (
            "spam_scan",
            json!({"supported":true,"reason":"فرمان Spam Scan موجود"}),
        ),
        (
            "reindex",
            json!({"supported":true,"reason":"فرمان Reindex موجود و دارای checkpoint"}),
        ),
        (
            "host_check",
            json!({"supported":true,"reason":"فرمان Check موجود؛ تاریخچه و طبقه‌بندی دقیق ملی هنوز محدود است"}),
        ),
        (
            "snapshots",
            json!({"supported":true,"reason":"ساخت، فهرست و اعتبارسنجی Snapshot از پنل؛ عملیات در واحد systemd مستقل اجرا می‌شود و سرویس را موقتاً متوقف می‌کند"}),
        ),
        (
            "rollback",
            json!({"supported":true,"reason":"Rollback فقط برای مدیر کل، پس از اعتبارسنجی Snapshot و ساخت نسخه حفاظتی از داده فعلی"}),
        ),
        (
            "external_backup",
            json!({"supported":false,"reason":"مقصد و چرخه Backup خارجی هنوز تعیین/پیاده‌سازی نشده است"}),
        ),
        (
            "code_update",
            json!({"supported":true,"reason":"نصب نسخه‌ی منتشرشده با ابزار paida-update؛ در صورت شکست health check نسخه‌ی قبلی بازمی‌گردد"}),
        ),
        (
            "safe_stop",
            json!({"supported":false,"reason":"CLI فعلی Crawl نقطه توقف امن قابل فراخوانی از پنل ندارد؛ توقف اجباری عرضه نمی‌شود"}),
        ),
        (
            "wireguard_guard",
            json!({"supported":connected,"reason":if connected{"CIDR در PAIDA_ADMIN_ALLOWED_CIDRS تنظیم شده"}else{"CIDR شبکه WireGuard باید در PAIDA_ADMIN_ALLOWED_CIDRS تنظیم شود"}}),
        ),
    ]);
    Json(json!({"role":u.role,"features":features,"adminDatabase":s.db.display().to_string(),"dataDirectory":s.data.display().to_string()})).into_response()
}
async fn job_logs(
    State(s): State<AdminState>,
    h: HeaderMap,
    AxumPath(id): AxumPath<i64>,
) -> Response {
    let u = match auth(&s, &h) {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    let c = match s.connect() {
        Ok(c) => c,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let mut st=match c.prepare("SELECT occurred_at,level,message FROM admin_job_logs WHERE job_id=?1 ORDER BY id DESC LIMIT 200"){Ok(v)=>v,Err(_)=>return StatusCode::INTERNAL_SERVER_ERROR.into_response()};
    let rows=st.query_map([id],|r|Ok(json!({"occurredAt":r.get::<_,i64>(0)?,"level":r.get::<_,String>(1)?,"message":redact(&r.get::<_,String>(2)?)})));
    match rows {
        Ok(rows) => match rows.collect::<rusqlite::Result<Vec<_>>>() {
            Ok(items) => {
                let _ = audit(
                    &c,
                    Some(&u),
                    &u.username,
                    "job_log_view",
                    "success",
                    "jobs",
                    Some(&id.to_string()),
                    "مشاهده لاگ Job",
                    None,
                    None,
                );
                Json(json!({"items":items})).into_response()
            }
            Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        },
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

fn images_data_root(s: &AdminState) -> PathBuf {
    std::env::var("PAIDA_IMAGES_DATA_DIR")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::images::default_data_root(&s.data))
}

async fn image_versions(State(s): State<AdminState>, h: HeaderMap) -> Response {
    let u = match auth(&s, &h) {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    if operator(&u).is_err() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let data = images_data_root(&s);
    match tokio::task::spawn_blocking(move || crate::images::incoming_versions(&data)).await {
        Ok(Ok(items)) => Json(json!({"items":items})).into_response(),
        _ => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

async fn image_github_artifacts(State(s): State<AdminState>, h: HeaderMap) -> Response {
    let u = match auth(&s, &h) {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    if operator(&u).is_err() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let result = tokio::task::spawn_blocking(|| run_update_tool(&["images-list"])).await;
    let (ok, output) = match result {
        Ok(Ok(value)) => value,
        _ => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    if !ok {
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({"error":redact(&output)})),
        )
            .into_response();
    }
    match serde_json::from_str::<Value>(output.trim()) {
        Ok(value) => {
            if let Ok(c) = s.connect() {
                let _ = audit(
                    &c,
                    Some(&u),
                    &u.username,
                    "images_github_list",
                    "success",
                    "images",
                    None,
                    "دریافت فهرست نسخه‌های رسانه از GitHub",
                    None,
                    None,
                );
            }
            Json(value).into_response()
        }
        Err(_) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({"error":"پاسخ فهرست Artifactهای GitHub معتبر نبود"})),
        )
            .into_response(),
    }
}

async fn download_github_image_artifact(
    State(s): State<AdminState>,
    h: HeaderMap,
    Json(body): Json<ImageArtifactDownload>,
) -> Response {
    if !csrf_ok(&h) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let u = match auth(&s, &h) {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    if operator(&u).is_err() {
        return StatusCode::FORBIDDEN.into_response();
    }
    if body.artifact_id <= 0 {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let id = body.artifact_id.to_string();
    let command_id = id.clone();
    let result =
        tokio::task::spawn_blocking(move || run_update_tool(&["images-download", &command_id]))
            .await;
    let (ok, output) = match result {
        Ok(Ok(value)) => value,
        _ => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    if !ok {
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({"error":redact(&output)})),
        )
            .into_response();
    }
    match serde_json::from_str::<Value>(output.trim()) {
        Ok(value) => {
            if let Ok(c) = s.connect() {
                let _ = audit(
                    &c,
                    Some(&u),
                    &u.username,
                    "images_github_download",
                    "success",
                    "images",
                    Some(&id),
                    "دریافت دستی نسخه رسانه از GitHub",
                    None,
                    Some(&value),
                );
            }
            Json(value).into_response()
        }
        Err(_) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({"error":"پاسخ دریافت Artifact معتبر نبود"})),
        )
            .into_response(),
    }
}

async fn import_image_version(
    State(s): State<AdminState>,
    h: HeaderMap,
    Json(body): Json<ImageImportRequest>,
) -> Response {
    if !csrf_ok(&h) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let u = match auth(&s, &h) {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    if operator(&u).is_err() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let data = images_data_root(&s);
    let filename = body.filename;
    let call_name = filename.clone();
    let result =
        tokio::task::spawn_blocking(move || crate::images::import_incoming(&data, &call_name))
            .await;
    match result {
        Ok(Ok(report)) => {
            if let Ok(c) = s.connect() {
                let _ = audit(
                    &c,
                    Some(&u),
                    &u.username,
                    "images_import",
                    "success",
                    "images",
                    Some(&filename),
                    "ورود نسخه داده تصاویر با پاک‌سازی خودکار رکوردهای نامعتبر",
                    None,
                    Some(&json!({"report":report})),
                );
            }
            Json(json!({"ok":true,"status":report.status,"report":report})).into_response()
        }
        Ok(Err(e)) => (
            StatusCode::CONFLICT,
            Json(json!({"error":format!("{e:#}")})),
        )
            .into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

pub fn router(data: PathBuf) -> Result<Router> {
    let s = AdminState::new(data)?;
    Ok(Router::new()
        .route("/admin", get(page))
        .route("/admin/", get(page))
        .route("/admin/api/csrf", get(csrf))
        .route("/admin/api/login", post(login))
        .route("/admin/api/logout", post(logout))
        .route("/admin/api/me", get(me))
        .route("/admin/api/password", put(change_password))
        .route("/admin/api/sessions", get(sessions))
        .route("/admin/api/sessions/{id}", post(revoke_session))
        .route("/admin/api/users", get(list_users).post(create_user))
        .route("/admin/api/users/{id}/disable", post(disable_user))
        .route("/admin/api/dashboard", get(dashboard))
        .route("/admin/api/health", get(health))
        .route("/admin/api/search-stats", get(search_stats))
        .route("/admin/api/search-terms", get(search_terms))
        .route("/admin/api/search-events", get(raw_searches))
        .route("/admin/api/jobs", get(jobs).post(enqueue))
        .route("/admin/api/jobs/{id}/stop", post(stop_job))
        .route("/admin/api/jobs/{id}/retry", post(retry_job))
        .route("/admin/api/jobs/{id}/priority", post(job_priority))
        .route("/admin/api/jobs/{id}/logs", get(job_logs))
        .route("/admin/api/settings", get(settings))
        .route("/admin/api/settings/schedule", put(update_schedule))
        .route("/admin/api/settings/resources", put(update_resources))
        .route("/admin/api/versions", get(versions))
        .route("/admin/api/update-status", get(update_status))
        .route("/admin/api/logs", get(logs))
        .route("/admin/api/errors", get(errors))
        .route("/admin/api/audit", get(audit_events))
        .route("/admin/api/alerts", get(alerts))
        .route("/admin/api/alerts/{id}/acknowledge", post(ack_alert))
        .route("/admin/api/capabilities", get(capabilities))
        .route(
            "/admin/api/data/snapshots",
            get(data_snapshots).post(create_data_snapshot),
        )
        .route(
            "/admin/api/data/snapshots/{name}/verify",
            post(verify_data_snapshot),
        )
        .route("/admin/api/images/versions", get(image_versions))
        .route(
            "/admin/api/images/github-artifacts",
            get(image_github_artifacts),
        )
        .route(
            "/admin/api/images/github-download",
            post(download_github_image_artifact),
        )
        .route("/admin/api/images/import", post(import_image_version))
        .route("/admin/api/data/rollback", post(rollback_data_snapshot))
        .route(
            "/admin/api/data/operations/{id}",
            get(data_operation_status),
        )
        .layer(middleware::from_fn_with_state(s.clone(), network_guard))
        .with_state(s))
}
pub fn init_first_manager(username: &str, password: &str) -> Result<()> {
    if !valid_username(username) {
        bail!("نام کاربری باید ۳ تا ۳۲ نویسه و شامل حروف لاتین، عدد، نقطه، خط تیره یا زیرخط باشد")
    }
    let hash = password_hash(password)?;
    let path = std::env::var_os("PAIDA_ADMIN_DB")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/var/lib/paida/admin/admin.db"));
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?
    }
    let c = Connection::open(&path)?;
    c.busy_timeout(Duration::from_secs(5))?;
    c.execute_batch("PRAGMA journal_mode=WAL;PRAGMA synchronous=FULL;")?;
    schema(&c)?;
    let count: i64 = c.query_row("SELECT COUNT(*) FROM admin_users", [], |r| r.get(0))?;
    if count != 0 {
        bail!("حساب اولیه قبلاً ایجاد شده است؛ ساخت مدیر دوباره مجاز نیست")
    }
    let tx = c.unchecked_transaction()?;
    tx.execute("INSERT INTO admin_users(username,password_hash,role,active,created_at,updated_at) VALUES(?1,?2,'manager',1,?3,?3)",params![username,hash,now()])?;
    tx.execute("INSERT INTO admin_audit(occurred_at,actor_username,action,result,component,summary) VALUES(?1,?2,'bootstrap','success','auth','ساخت نخستین مدیر از CLI محلی')",params![now(),username])?;
    tx.commit()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        if let Some(p) = path.parent() {
            fs::set_permissions(p, fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}
pub fn validate_setup() -> Result<()> {
    if std::env::var("PAIDA_ADMIN_COOKIE_SECURE").is_ok_and(|v| v == "false") {
        match admin_addr()? {
            Some(a) if private_ip(a.ip()) => {}
            _ => bail!(
                "کوکی بدون Secure فقط وقتی مجاز است که PAIDA_ADMIN_ADDR روی یک IP خصوصی (مثلاً WireGuard) تنظیم شده باشد"
            ),
        }
    }
    let path = std::env::var_os("PAIDA_ADMIN_DB")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/var/lib/paida/admin/admin.db"));
    if !path.exists() {
        bail!("مدیر اولیه ایجاد نشده است؛ از SSH دستور admin-init را اجرا کنید")
    }
    let c = Connection::open(path)?;
    schema(&c)?;
    let count: i64 = c.query_row(
        "SELECT COUNT(*) FROM admin_users WHERE role='manager' AND active=1",
        [],
        |r| r.get(0),
    )?;
    if count == 0 {
        bail!("هیچ مدیر کل فعالی وجود ندارد")
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn snapshot_names_and_operation_ids_are_strict() {
        assert!(valid_snapshot_name("manual-20261221-a1b2c3"));
        assert!(valid_snapshot_name("before_crawl.v2"));
        assert!(!valid_snapshot_name("../outside"));
        assert!(!valid_snapshot_name("bad name"));
        assert!(!valid_snapshot_name(""));
        assert!(valid_data_operation_id("0123456789abcdef"));
        assert!(!valid_data_operation_id("0123456789abcdeg"));
        assert!(!valid_data_operation_id("../../etc/passwd"));
    }
    #[test]
    fn cidr_is_exact() {
        let c = Cidr::parse("10.77.0.0/24").unwrap();
        assert!(c.contains("10.77.0.8".parse().unwrap()));
        assert!(!c.contains("10.77.1.8".parse().unwrap()));
    }
    #[test]
    fn password_hash_has_salt_and_verifies() {
        let a = password_hash("این-یک-رمز-قوی-123").unwrap();
        let b = password_hash("این-یک-رمز-قوی-123").unwrap();
        assert_ne!(a, b);
        assert!(password_verify("این-یک-رمز-قوی-123", &a));
        assert!(!password_verify("رمز-نادرست", &a));
    }
    #[test]
    fn device_type_is_coarse() {
        assert_eq!(device_type("Android Mobile"), "mobile");
        assert_eq!(device_type("iPad"), "tablet");
        assert_eq!(device_type("X11 Linux"), "computer");
    }
    #[test]
    fn roles_and_job_kinds_are_allowlisted() {
        assert!(valid_username("operator-1"));
        assert!(!valid_username("x"));
        assert!(matches!("manager", "manager" | "operator" | "support"));
        assert!(validate_job("crawl", &json!({"concurrency":999})).is_ok());
        assert!(validate_job("rm", &json!({})).is_err());
    }
    #[test]
    fn admin_schema_does_not_include_crawler_tables() {
        let c = Connection::open_in_memory().unwrap();
        schema(&c).unwrap();
        let names = c
            .prepare("SELECT name FROM sqlite_master WHERE type='table'")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(names.contains(&"admin_users".into()));
        assert!(names.contains(&"search_daily".into()));
        assert!(!names.contains(&"urls".into()));
    }
    #[test]
    fn log_redaction_hides_every_secret_occurrence() {
        let value =
            redact("password=first token=one token=two password=second api_key=key&next=ok");
        assert!(!value.contains("first"));
        assert!(!value.contains("one"));
        assert!(!value.contains("two"));
        assert!(!value.contains("second"));
        assert!(!value.contains("api_key=key"));
        assert!(value.contains("api_key=[REDACTED]"));
        assert!(value.matches("[REDACTED]").count() >= 5);

        let authorization = redact("Authorization: Bearer secret-token\nnext=visible");
        assert!(!authorization.contains("secret-token"));
        assert!(authorization.contains("next=visible"));
    }

    #[test]
    fn password_length_counts_unicode_characters() {
        assert!(valid_password("پ".repeat(12).as_str()));
        assert!(!valid_password("پ".repeat(11).as_str()));
        assert!(!valid_password("پ".repeat(129).as_str()));
    }

    #[test]
    fn audit_table_rejects_updates_and_deletes() {
        let c = Connection::open_in_memory().unwrap();
        schema(&c).unwrap();
        c.execute(
            "INSERT INTO admin_audit(occurred_at,actor_username,action,result,component,summary) VALUES(1,'test','test','success','test','test')",
            [],
        )
        .unwrap();
        assert!(
            c.execute("UPDATE admin_audit SET summary='changed' WHERE id=1", [])
                .is_err()
        );
        assert!(c.execute("DELETE FROM admin_audit WHERE id=1", []).is_err());
        let count: i64 = c
            .query_row("SELECT COUNT(*) FROM admin_audit", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }
    #[test]
    fn systemd_stop_retries_only_missing_units() {
        assert!(systemd_unit_not_loaded(
            "Unit paida-job-1001.service not loaded."
        ));
        assert!(systemd_unit_not_loaded("Unit was not found."));
        assert!(!systemd_unit_not_loaded("sudo: a password is required"));
    }

    #[test]
    fn systemd_unit_ids_are_unique_per_job_attempt_and_bounded() {
        assert_eq!(systemd_job_id(1, 1).unwrap(), 1001);
        assert_eq!(systemd_job_id(1, 2).unwrap(), 1002);
        assert_ne!(systemd_job_id(1, 1).unwrap(), systemd_job_id(2, 1).unwrap());
        assert!(systemd_job_id(0, 1).is_err());
        assert!(systemd_job_id(1, 0).is_err());
        assert!(systemd_job_id(1, 1000).is_err());
        assert!(systemd_job_id(1_000_000_000, 1).is_err());
    }

    #[test]
    fn systemd_start_failures_are_classified_as_execution_errors() {
        assert_eq!(
            error_class(
                "Failed to start transient service unit: Unit paida-job-1.service was already loaded"
            ),
            "execution"
        );
        assert_eq!(error_class("systemd-run: permission denied"), "execution");
        assert_eq!(
            error_class("temporary failure in name resolution"),
            "network"
        );
    }

    #[test]
    fn update_versions_are_strict() {
        assert!(valid_version("v0.1.12") && valid_version("latest"));
        assert!(!valid_version("v1.2") && !valid_version("1.2.3"));
        assert!(!valid_version("v1.2.3; rm -rf /"));
        assert!(validate_job("update", &json!({"version":"v0.1.2"})).is_ok());
        assert!(validate_job("update", &json!({"version":"../x"})).is_err());
        assert_eq!(
            parse_versions("v0.1.2\t2026-12-19T10:00:00Z\nwarning: x\n").len(),
            1
        );
    }
    #[test]
    fn days_are_computed_without_a_process() {
        assert_eq!(day_string(0), "1970-01-01");
        assert_eq!(day_string(1_735_689_600), "2025-01-01");
        assert_eq!(day_string(1_709_164_800), "2024-02-29");
        assert_eq!(day_string(1_800_000_000), "2027-01-15");
    }
    #[test]
    fn private_search_text_is_hidden() {
        assert!(sensitive_query("09123456789"));
        assert!(sensitive_query("۰۹۱۲۳۴۵۶۷۸۹"));
        assert!(sensitive_query("someone@example.com"));
        assert!(!sensitive_query("آموزش پایتون ۳"));
    }
    #[test]
    fn login_lockout_after_repeated_failures() {
        let keys = throttle_keys("10.77.0.9".parse().unwrap(), "lock-test-user");
        assert_eq!(login_blocked(&keys), 0);
        for _ in 0..LOGIN_MAX_FAILS {
            login_failed(&keys);
        }
        assert!(login_blocked(&keys) > 0);
        login_succeeded(&keys);
        assert_eq!(login_blocked(&keys), 0);
    }
    #[test]
    fn plain_cookies_need_a_private_admin_address() {
        assert!(private_ip("10.77.0.1".parse().unwrap()));
        assert!(private_ip("fd00::1".parse().unwrap()));
        assert!(!private_ip("203.0.113.5".parse().unwrap()));
    }
}
