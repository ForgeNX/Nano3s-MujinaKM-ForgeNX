//! A password for changes, set from the device's own dashboard.
//!
//! Before this, writes were open to anyone on the network unless an API token
//! was put on the device by hand (`MUJINA_API_TOKEN`, or the file
//! `/data/userconfig/api_token`). That still works. Alongside it the owner
//! can now set a password from the dashboard; once set, every change (any
//! request other than GET/HEAD/OPTIONS, firmware uploads included) needs
//! `Authorization: Bearer <credential>`, where the credential is any of:
//!
//! - the API token, if one is configured;
//! - a session token from `POST /api/v0/auth/login`, good for 24 hours, which
//!   is what the dashboard uses (the password itself is never kept in the
//!   browser);
//! - the password itself, for scripts and other tools.
//!
//! The password is kept only as a salted PBKDF2-HMAC-SHA256 hash, owner-only,
//! in [`PASSWORD_FILE`]. Five wrong passwords within a minute lock logins
//! for the rest of that minute.
//!
//! Endpoints (outside the OpenAPI v0 set, like the dashboard's own routes):
//! - `GET  /api/v0/auth`: `{"password_set", "token_set"}` (open).
//! - `POST /api/v0/auth/login`: `{"password"}` -> `{"token", "expires_in"}`.
//! - `POST /api/v0/auth/logout`: drops the session in the request.
//! - `POST /api/v0/auth/password`: `{"current", "new"}` sets or changes it
//!   (`current` is needed once one is set); `"new": null` removes it.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::{
    extract::State,
    http::{header::AUTHORIZATION, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing, Json, Router,
};
use bitcoin::hashes::{sha256, Hash, HashEngine, Hmac, HmacEngine};
use serde::Deserialize;
use serde_json::json;

/// Where the password hash is kept on the Nano 3S (the writable /data
/// partition). `MUJINA_API_PASSWORD_FILE` overrides it.
pub(crate) const PASSWORD_FILE: &str = "/data/userconfig/api_password";

/// PBKDF2 rounds: slow enough to make guessing a stolen hash costly, quick
/// enough on the K230's Linux core for a login.
const ITERATIONS: u32 = 20_000;
const SESSION_LIFE: Duration = Duration::from_secs(24 * 3600);
const MAX_SESSIONS: usize = 32;
const LOCKOUT_FAILURES: usize = 5;
const LOCKOUT_WINDOW: Duration = Duration::from_secs(60);
/// A password sent as the bearer is checked once, then remembered (as its
/// SHA-256) for this long, so a tool sending it on every change doesn't
/// pay for PBKDF2 each time.
const BEARER_CACHE: Duration = Duration::from_secs(600);
const MIN_LEN: usize = 8;
const MAX_LEN: usize = 128;

#[derive(Clone, Debug, PartialEq, Eq)]
struct PasswordHash {
    iterations: u32,
    salt: [u8; 16],
    hash: [u8; 32],
}

impl PasswordHash {
    fn new(password: &str) -> Self {
        let salt = random_bytes::<16>();
        Self {
            iterations: ITERATIONS,
            salt,
            hash: pbkdf2_sha256(password.as_bytes(), &salt, ITERATIONS),
        }
    }

    fn verify(&self, password: &str) -> bool {
        ct_eq(
            &pbkdf2_sha256(password.as_bytes(), &self.salt, self.iterations),
            &self.hash,
        )
    }

    fn encode(&self) -> String {
        format!(
            "pbkdf2-sha256${}${}${}\n",
            self.iterations,
            hex::encode(self.salt),
            hex::encode(self.hash)
        )
    }

    fn decode(text: &str) -> Option<Self> {
        let mut parts = text.trim().split('$');
        if parts.next()? != "pbkdf2-sha256" {
            return None;
        }
        let iterations: u32 = parts.next()?.parse().ok().filter(|i| *i > 0)?;
        let salt = hex::decode(parts.next()?).ok()?.try_into().ok()?;
        let hash = hex::decode(parts.next()?).ok()?.try_into().ok()?;
        parts.next().is_none().then_some(Self {
            iterations,
            salt,
            hash,
        })
    }
}

/// PBKDF2-HMAC-SHA256 with one 32-byte block (RFC 8018).
fn pbkdf2_sha256(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
    let prf = |data: &[&[u8]]| {
        let mut e = HmacEngine::<sha256::Hash>::new(password);
        for d in data {
            e.input(d);
        }
        Hmac::<sha256::Hash>::from_engine(e).to_byte_array()
    };
    let mut u = prf(&[salt, &1u32.to_be_bytes()]);
    let mut out = u;
    for _ in 1..iterations {
        u = prf(&[&u]);
        for (o, x) in out.iter_mut().zip(u.iter()) {
            *o ^= x;
        }
    }
    out
}

/// Byte comparison whose time doesn't depend on where the inputs differ.
pub(crate) fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn random_bytes<const N: usize>() -> [u8; N] {
    let mut out = [0u8; N];
    #[cfg(unix)]
    {
        use std::io::Read;
        if std::fs::File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(&mut out))
            .is_ok()
        {
            return out;
        }
    }
    // No /dev/urandom (Windows host builds): the OS-seeded hasher keys,
    // the clock and a counter, through SHA-256.
    use std::hash::{BuildHasher, Hasher};
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let mut filled = 0;
    while filled < N {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
        h.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
        );
        let block = sha256::Hash::hash(&h.finish().to_le_bytes()).to_byte_array();
        let n = (N - filled).min(32);
        out[filled..filled + n].copy_from_slice(&block[..n]);
        filled += n;
    }
    out
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AuthError {
    /// No password is set, so there is nothing to log in with.
    NoPassword,
    /// The password (or the current one, for a change) is wrong.
    Wrong,
    /// Too many wrong passwords lately.
    Locked,
    /// The new password is too short or too long.
    BadNew(&'static str),
    /// It couldn't be saved.
    Io(String),
}

#[derive(Default)]
struct Inner {
    hash: Option<PasswordHash>,
    sessions: HashMap<String, Instant>,
    failures: VecDeque<Instant>,
    bearer_ok: Option<([u8; 32], Instant)>,
}

/// Who may make changes: the configured API token, and the password set from
/// the dashboard with its login sessions.
pub(crate) struct Auth {
    token: Option<Arc<str>>,
    path: PathBuf,
    inner: Mutex<Inner>,
}

impl Auth {
    pub(crate) fn load(token: Option<Arc<str>>, path: PathBuf) -> Arc<Self> {
        let hash = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| PasswordHash::decode(&t));
        Arc::new(Self {
            token,
            path,
            inner: Mutex::new(Inner {
                hash,
                ..Default::default()
            }),
        })
    }

    /// The password file in use: `MUJINA_API_PASSWORD_FILE`, else [`PASSWORD_FILE`].
    pub(crate) fn default_path() -> PathBuf {
        std::env::var("MUJINA_API_PASSWORD_FILE")
            .unwrap_or_else(|_| PASSWORD_FILE.into())
            .into()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn password_set(&self) -> bool {
        self.lock().hash.is_some()
    }

    pub(crate) fn token_set(&self) -> bool {
        self.token.is_some()
    }

    /// Whether changes need a credential at all.
    pub(crate) fn required(&self) -> bool {
        self.token_set() || self.password_set()
    }

    fn locked(inner: &mut Inner, now: Instant) -> bool {
        while inner
            .failures
            .front()
            .is_some_and(|t| now.duration_since(*t) > LOCKOUT_WINDOW)
        {
            inner.failures.pop_front();
        }
        inner.failures.len() >= LOCKOUT_FAILURES
    }

    /// Checks a password, counting a wrong one towards the lockout.
    fn check_password(inner: &mut Inner, password: &str, now: Instant) -> Result<(), AuthError> {
        let Some(hash) = inner.hash.clone() else {
            return Err(AuthError::NoPassword);
        };
        if Self::locked(inner, now) {
            return Err(AuthError::Locked);
        }
        if hash.verify(password) {
            Ok(())
        } else {
            inner.failures.push_back(now);
            Err(AuthError::Wrong)
        }
    }

    /// Whether a bearer credential allows a change.
    pub(crate) fn allows(&self, bearer: &str) -> bool {
        if self
            .token
            .as_deref()
            .is_some_and(|t| ct_eq(bearer.as_bytes(), t.as_bytes()))
        {
            return true;
        }
        let now = Instant::now();
        let mut inner = self.lock();
        inner.sessions.retain(|_, until| *until > now);
        if inner
            .sessions
            .keys()
            .any(|s| ct_eq(s.as_bytes(), bearer.as_bytes()))
        {
            return true;
        }
        let digest = sha256::Hash::hash(bearer.as_bytes()).to_byte_array();
        if inner
            .bearer_ok
            .is_some_and(|(d, until)| until > now && ct_eq(&d, &digest))
        {
            return true;
        }
        if Self::check_password(&mut inner, bearer, now).is_ok() {
            inner.bearer_ok = Some((digest, now + BEARER_CACHE));
            return true;
        }
        false
    }

    /// Logs in with the password: a session token good for 24 hours.
    pub(crate) fn login(&self, password: &str) -> Result<String, AuthError> {
        let now = Instant::now();
        let mut inner = self.lock();
        Self::check_password(&mut inner, password, now)?;
        inner.sessions.retain(|_, until| *until > now);
        if inner.sessions.len() >= MAX_SESSIONS {
            // The oldest makes way.
            if let Some(oldest) = inner
                .sessions
                .iter()
                .min_by_key(|(_, u)| **u)
                .map(|(k, _)| k.clone())
            {
                inner.sessions.remove(&oldest);
            }
        }
        let token = hex::encode(random_bytes::<24>());
        inner.sessions.insert(token.clone(), now + SESSION_LIFE);
        Ok(token)
    }

    pub(crate) fn logout(&self, bearer: &str) {
        self.lock()
            .sessions
            .retain(|s, _| !ct_eq(s.as_bytes(), bearer.as_bytes()));
    }

    /// Sets, changes (`current` needed once one is set) or removes (`new`
    /// `None`) the password. Every session ends with a change.
    pub(crate) fn set_password(
        &self,
        current: Option<&str>,
        new: Option<&str>,
    ) -> Result<(), AuthError> {
        let now = Instant::now();
        let mut inner = self.lock();
        if inner.hash.is_some() {
            Self::check_password(&mut inner, current.unwrap_or(""), now)?;
        } else if new.is_none() {
            return Ok(());
        }
        let next = match new {
            Some(p) => {
                let n = p.chars().count();
                if n < MIN_LEN {
                    return Err(AuthError::BadNew(
                        "the password needs at least 8 characters",
                    ));
                }
                if n > MAX_LEN {
                    return Err(AuthError::BadNew(
                        "the password can be at most 128 characters",
                    ));
                }
                Some(PasswordHash::new(p))
            }
            None => None,
        };
        match &next {
            Some(h) => write_owner_only(&self.path, &h.encode()).map_err(AuthError::Io)?,
            None => match std::fs::remove_file(&self.path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(AuthError::Io(e.to_string())),
            },
        }
        inner.hash = next;
        inner.sessions.clear();
        inner.bearer_ok = None;
        Ok(())
    }
}

/// Writes a file only its owner can read, through a temporary file.
fn write_owner_only(path: &std::path::Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("tmp");
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    {
        use std::io::Write;
        let mut f = opts.open(&tmp).map_err(|e| e.to_string())?;
        f.write_all(content.as_bytes()).map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;
    }
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())
}

/// The bearer credential in a request, if any.
pub(crate) fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
}

/// Routes the auth endpoints check for themselves, so the change check lets
/// them through.
pub(crate) fn is_auth_route(path: &str) -> bool {
    matches!(path, "/api/v0/auth/login" | "/api/v0/auth/password")
}

fn refused(e: AuthError) -> Response {
    let (code, msg) = match e {
        AuthError::NoPassword => (StatusCode::BAD_REQUEST, "no password is set".to_string()),
        AuthError::Wrong => (StatusCode::UNAUTHORIZED, "wrong password".to_string()),
        AuthError::Locked => (
            StatusCode::TOO_MANY_REQUESTS,
            "too many wrong passwords: wait a minute".to_string(),
        ),
        AuthError::BadNew(m) => (StatusCode::BAD_REQUEST, m.to_string()),
        AuthError::Io(m) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("couldn't save it: {m}"),
        ),
    };
    (code, Json(json!({ "error": msg }))).into_response()
}

#[derive(Deserialize)]
struct LoginRequest {
    password: String,
}

#[derive(Deserialize)]
struct PasswordRequest {
    #[serde(default)]
    current: Option<String>,
    // Present and null removes the password; absent is an error. Plain
    // serde reads null as absent, so keep the two apart.
    #[serde(default, deserialize_with = "present")]
    new: Option<Option<String>>,
}

fn present<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(d).map(Some)
}

async fn get_auth(State(auth): State<Arc<Auth>>) -> Response {
    Json(json!({ "password_set": auth.password_set(), "token_set": auth.token_set() }))
        .into_response()
}

async fn post_login(State(auth): State<Arc<Auth>>, Json(req): Json<LoginRequest>) -> Response {
    match auth.login(&req.password) {
        Ok(token) => {
            Json(json!({ "token": token, "expires_in": SESSION_LIFE.as_secs() })).into_response()
        }
        Err(e) => refused(e),
    }
}

async fn post_logout(State(auth): State<Arc<Auth>>, headers: HeaderMap) -> Response {
    if let Some(b) = bearer(&headers) {
        auth.logout(b);
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn post_password(
    State(auth): State<Arc<Auth>>,
    headers: HeaderMap,
    Json(req): Json<PasswordRequest>,
) -> Response {
    let Some(new) = req.new else {
        return refused(AuthError::BadNew(
            "say the new password, or null to remove it",
        ));
    };
    // With an API token configured and no password yet, setting the first
    // password needs the token: the device was already locked down.
    if !auth.password_set() && auth.token_set() && !bearer(&headers).is_some_and(|b| auth.allows(b))
    {
        return (StatusCode::UNAUTHORIZED, "API token required").into_response();
    }
    match auth.set_password(req.current.as_deref(), new.as_deref()) {
        Ok(()) => Json(json!({ "password_set": auth.password_set() })).into_response(),
        Err(e) => refused(e),
    }
}

/// The auth endpoints, merged into the main router.
pub(crate) fn routes(auth: Arc<Auth>) -> Router {
    Router::new()
        .route("/api/v0/auth", routing::get(get_auth))
        .route("/api/v0/auth/login", routing::post(post_login))
        .route("/api/v0/auth/logout", routing::post(post_logout))
        .route("/api/v0/auth/password", routing::post(post_password))
        .with_state(auth)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_auth(token: Option<&str>) -> (Arc<Auth>, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("mujina-auth-{}", hex::encode(random_bytes::<6>())));
        let path = dir.join("api_password");
        (Auth::load(token.map(Arc::from), path.clone()), path)
    }

    #[test]
    fn pbkdf2_matches_rfc_7914_vector() {
        // RFC 7914 section 11: PBKDF2-HMAC-SHA256("passwd", "salt", c=1).
        let out = pbkdf2_sha256(b"passwd", b"salt", 1);
        assert_eq!(
            hex::encode(out),
            "55ac046e56e3089fec1691c22544b605f94185216dde0465e68b9d57c20dacbc"
        );
    }

    #[test]
    fn hash_round_trips_and_rejects_damage() {
        let h = PasswordHash::new("correct horse");
        let back = PasswordHash::decode(&h.encode()).unwrap();
        assert_eq!(back, h);
        assert!(back.verify("correct horse"));
        assert!(!back.verify("correct horsf"));
        assert!(PasswordHash::decode("pbkdf2-sha256$0$00$00").is_none());
        assert!(PasswordHash::decode("plain-text-password").is_none());
        assert!(PasswordHash::decode(&format!("{}$extra", h.encode().trim())).is_none());
    }

    #[test]
    fn set_login_change_remove() {
        let (auth, path) = temp_auth(None);
        assert!(!auth.required());
        assert_eq!(auth.login("anything"), Err(AuthError::NoPassword));
        assert_eq!(
            auth.set_password(None, Some("short")),
            Err(AuthError::BadNew(
                "the password needs at least 8 characters"
            ))
        );
        auth.set_password(None, Some("first-pass-1")).unwrap();
        assert!(auth.required() && auth.password_set());
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("pbkdf2-sha256$") && !text.contains("first-pass-1"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        // A restart reads it back.
        let again = Auth::load(None, path.clone());
        assert!(again.password_set());

        let session = auth.login("first-pass-1").unwrap();
        assert!(auth.allows(&session));
        assert!(auth.allows("first-pass-1"));
        assert!(!auth.allows("wrong-pass"));

        // Changing needs the current one, and ends every session.
        assert_eq!(
            auth.set_password(Some("nope-nope"), Some("second-pass-2")),
            Err(AuthError::Wrong)
        );
        auth.set_password(Some("first-pass-1"), Some("second-pass-2"))
            .unwrap();
        assert!(!auth.allows(&session));
        assert!(!auth.allows("first-pass-1"));
        assert!(auth.allows("second-pass-2"));

        auth.logout("x");
        auth.set_password(Some("second-pass-2"), None).unwrap();
        assert!(!auth.required() && !path.exists());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn five_wrong_passwords_lock_logins() {
        let (auth, path) = temp_auth(None);
        auth.set_password(None, Some("right-pass-9")).unwrap();
        for _ in 0..5 {
            assert_eq!(auth.login("wrong-pass"), Err(AuthError::Wrong));
        }
        assert_eq!(auth.login("right-pass-9"), Err(AuthError::Locked));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn the_api_token_still_works() {
        let (auth, path) = temp_auth(Some("tok-abc"));
        assert!(auth.required() && auth.allows("tok-abc") && !auth.allows("tok-abd"));
        auth.set_password(None, Some("pass-word-1")).unwrap();
        assert!(auth.allows("tok-abc") && auth.allows("pass-word-1"));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn null_new_means_remove_and_absent_means_missing() {
        let r: PasswordRequest = serde_json::from_str(r#"{"current":"x","new":null}"#).unwrap();
        assert_eq!(r.new, Some(None));
        let r: PasswordRequest = serde_json::from_str(r#"{"current":"x"}"#).unwrap();
        assert_eq!(r.new, None);
        let r: PasswordRequest = serde_json::from_str(r#"{"new":"abcdefgh"}"#).unwrap();
        assert_eq!(r.new, Some(Some("abcdefgh".into())));
    }
}
