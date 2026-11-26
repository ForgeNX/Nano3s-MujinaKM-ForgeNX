//! Persisted pool configuration, read at daemon startup and writable live
//! via `PATCH /api/v0/pool` without editing the boot script by hand.
//!
//! Stored at `/data/userconfig/pool.conf`, the same persistent partition
//! `bin/ble_setup.rs` uses for WiFi credentials (`wpa_supplicant.conf`).
//! Plain `key=value` lines -- `url`, `user`, `pass` -- to match that
//! file's own simplicity rather than pull in a TOML/JSON dependency for
//! three fields.
//!
//! Precedence at startup (see `daemon.rs`): a field set here overrides the
//! `MUJINA_POOL_*` env vars; any field left unset falls back to the env
//! var, then to the daemon's own default. `PUT /api/v0/pools` writes
//! `pools.conf` and applies the change in-process. `pool.conf` remains
//! pool 1, for `PATCH /api/v0/pool`.

use std::io;
use std::path::Path;

use crate::tracing::prelude::*;

pub const POOL_CONFIG_PATH: &str = "/data/userconfig/pool.conf";
/// Up to four pools. Written atomically. An old `pool.conf` is read as
/// pool 1 at 100% when this file is absent.
pub const POOLS_CONFIG_PATH: &str = "/data/userconfig/pools.conf";
pub const MAX_POOLS: usize = 4;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct PoolConfig {
    pub url: Option<String>,
    pub user: Option<String>,
    pub pass: Option<String>,
}

/// Directory that holds `pool.conf` and `pools.conf`. Tests point this at a
/// temp dir with `MUJINA_USERCONFIG`; the device uses `/data/userconfig`.
pub fn userconfig_dir() -> std::path::PathBuf {
    std::env::var("MUJINA_USERCONFIG")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from("/data/userconfig"))
}

fn pool_path() -> std::path::PathBuf {
    userconfig_dir().join("pool.conf")
}

fn pools_path() -> std::path::PathBuf {
    userconfig_dir().join("pools.conf")
}

/// Reads the persisted pool config file, if present. A missing file or an
/// unparseable/blank line is treated as "no override" for that field, not
/// an error -- callers fall back to env vars/defaults regardless.
pub fn load() -> PoolConfig {
    load_from(&pool_path())
}

/// Merges the given fields onto the currently persisted config (`None`
/// keeps the current persisted value for that field) and writes the
/// result, returning the merged config.
pub fn save_merged(
    url: Option<&str>,
    user: Option<&str>,
    pass: Option<&str>,
) -> io::Result<PoolConfig> {
    save_merged_to(&pool_path(), url, user, pass)
}

fn load_from(path: &Path) -> PoolConfig {
    let mut cfg = PoolConfig::default();
    let Ok(contents) = std::fs::read_to_string(path) else {
        return cfg;
    };
    for line in contents.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        match key.trim() {
            "url" => cfg.url = Some(value.to_string()),
            "user" => cfg.user = Some(value.to_string()),
            "pass" => cfg.pass = Some(value.to_string()),
            _ => {}
        }
    }
    cfg
}

fn save_merged_to(
    path: &Path,
    url: Option<&str>,
    user: Option<&str>,
    pass: Option<&str>,
) -> io::Result<PoolConfig> {
    let mut cfg = load_from(path);
    if let Some(url) = url {
        cfg.url = Some(url.to_string());
    }
    if let Some(user) = user {
        cfg.user = Some(user.to_string());
    }
    if let Some(pass) = pass {
        cfg.pass = Some(pass.to_string());
    }

    let mut out = String::new();
    if let Some(u) = &cfg.url {
        out.push_str(&format!("url={u}\n"));
    }
    if let Some(u) = &cfg.user {
        out.push_str(&format!("user={u}\n"));
    }
    if let Some(p) = &cfg.pass {
        out.push_str(&format!("pass={p}\n"));
    }
    atomic_write(path, out.as_bytes())?;
    Ok(cfg)
}

/// One configured pool. `weight` is a percent of hash time. 0 means the
/// pool is a failover backup and is not in the normal rotation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolEntry {
    pub url: String,
    pub user: String,
    pub pass: String,
    pub weight: u16,
}

/// Error for a TLS stratum URL. Stratum over TLS is not implemented, so
/// such a URL is refused instead of being dialed as plaintext TCP.
pub const TLS_UNSUPPORTED: &str =
    "stratum+ssl:// (TLS) is not supported yet; use a stratum+tcp:// URL";

/// Rejects a set that is not 1..=4 pools, whose weights do not sum to 100,
/// or whose URL is not `stratum+tcp://` or a Stratum V2
/// `stratum2+tcp://host:port/<authority_key>` with a valid Base58Check key.
/// A TLS URL gets its own message: it is refused, never downgraded.
pub fn validate(pools: &[PoolEntry]) -> Result<(), &'static str> {
    if pools.is_empty() || pools.len() > MAX_POOLS {
        return Err("need 1 to 4 pools");
    }
    let sum: u32 = pools.iter().map(|p| u32::from(p.weight)).sum();
    if sum != 100 {
        return Err("weights must sum to 100");
    }
    for pool in pools {
        check_url(&pool.url)?;
    }
    Ok(())
}

/// Accepts `stratum+tcp://host...` and valid `stratum2+tcp://` URLs. A TLS
/// scheme is an error rather than a silent downgrade to plaintext.
pub fn check_url(url: &str) -> Result<(), &'static str> {
    match pool_url_error(url) {
        None => Ok(()),
        Some(reason) => Err(reason),
    }
}

pub fn stratum_url(url: &str) -> bool {
    pool_url_error(url).is_none()
}

/// True for a `stratum2+tcp://` URL (Noise-encrypted Stratum V2).
pub fn is_sv2_url(url: &str) -> bool {
    url.starts_with("stratum2+tcp://")
}

/// Why `url` cannot be used as a pool URL, or `None` if it can.
///
/// Stratum V2 URLs are parsed in full so a mistyped authority key (its
/// Base58Check checksum fails) or a missing port is caught at save time
/// instead of as a failed handshake later.
pub fn pool_url_error(url: &str) -> Option<&'static str> {
    use crate::job_source::upstream::{Endpoint, ParseEndpointError};
    if is_sv2_url(url) {
        return match Endpoint::parse(url) {
            Ok(_) => None,
            Err(ParseEndpointError::MissingAuthorityKey) => Some(
                "stratum2+tcp:// needs the pool's authority key: stratum2+tcp://host:port/<key>",
            ),
            Err(ParseEndpointError::InvalidAuthorityKey(_)) => Some(
                "stratum2+tcp:// authority key is not a valid Base58Check pool key (check for a typo)",
            ),
            Err(_) => Some("stratum2+tcp:// url must be stratum2+tcp://host:port/<key>"),
        };
    }
    if tls_url(url) {
        return Some(TLS_UNSUPPORTED);
    }
    match url.strip_prefix("stratum+tcp://") {
        Some(host) if !host.is_empty() => None,
        _ => Some("url must be stratum+tcp:// or stratum2+tcp://host:port/<key>"),
    }
}

/// A URL whose scheme asks for TLS: `stratum+ssl://`, `stratum+tls://`,
/// `ssl://`, `tls://` and the like, in any case.
pub fn tls_url(url: &str) -> bool {
    let Some((scheme, _)) = url.split_once("://") else {
        return false;
    };
    scheme
        .to_ascii_lowercase()
        .split('+')
        .any(|part| part == "ssl" || part == "tls")
}

/// Loads `pools.conf`, or migrates a legacy `pool.conf` into one pool at
/// 100%. A missing file is an empty list; the daemon then uses
/// `MUJINA_POOL_*`.
pub fn load_pools() -> Vec<PoolEntry> {
    load_pools_from(&pools_path(), &pool_path())
}

/// What the daemon should connect to. A saved file wins. With no file, one
/// pool at 100% is built from `MUJINA_POOL_URL`, `MUJINA_POOL_USER` and
/// `MUJINA_POOL_PASS`. Nothing is baked into the binary.
pub fn effective_pools() -> Vec<PoolEntry> {
    let mut pools = usable_pools(load_pools());
    if pools.is_empty() {
        if let Ok(url) = std::env::var("MUJINA_POOL_URL")
            && accept_at_startup(&url)
        {
            pools.push(PoolEntry {
                url,
                user: std::env::var("MUJINA_POOL_USER")
                    .unwrap_or_else(|_| "mujina-testing".to_string()),
                pass: std::env::var("MUJINA_POOL_PASS").unwrap_or_else(|_| "x".to_string()),
                weight: 100,
            });
        }
        return pools;
    }
    if pools[0].user.is_empty()
        && let Ok(user) = std::env::var("MUJINA_POOL_USER")
    {
        pools[0].user = user;
    }
    if pools[0].pass.is_empty()
        && let Ok(pass) = std::env::var("MUJINA_POOL_PASS")
    {
        pools[0].pass = pass;
    }
    pools
}

/// Drops saved pools the daemon cannot dial, logging why. A file written
/// before TLS was refused may still hold a `stratum+ssl://` pool; it is
/// skipped with an error instead of being dialed as plaintext TCP.
pub fn usable_pools(mut pools: Vec<PoolEntry>) -> Vec<PoolEntry> {
    pools.retain(|pool| accept_at_startup(&pool.url));
    pools
}

fn accept_at_startup(url: &str) -> bool {
    match check_url(url) {
        Ok(()) => true,
        Err(reason) => {
            error!(url = %url, reason, "Pool url refused");
            false
        }
    }
}

pub fn load_pools_from(pools_path: &Path, legacy_path: &Path) -> Vec<PoolEntry> {
    if let Some(pools) = read_pools_file(pools_path) {
        return pools;
    }
    let legacy = load_from(legacy_path);
    match legacy.url {
        Some(url) => vec![PoolEntry {
            url,
            user: legacy.user.unwrap_or_default(),
            pass: legacy.pass.unwrap_or_default(),
            weight: 100,
        }],
        None => Vec::new(),
    }
}

/// Validates, writes `pools.conf` atomically, and mirrors pool 1 into
/// `pool.conf` so older readers still see it.
pub fn save_pools(pools: &[PoolEntry]) -> io::Result<()> {
    validate(pools).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    save_pools_to(&pools_path(), &pool_path(), pools)
}

pub fn save_pools_to(pools_path: &Path, legacy_path: &Path, pools: &[PoolEntry]) -> io::Result<()> {
    validate(pools).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    atomic_write(pools_path, &encode_pools(pools))?;
    let first = &pools[0];
    save_merged_to(
        legacy_path,
        Some(&first.url),
        Some(&first.user),
        Some(&first.pass),
    )?;
    Ok(())
}

fn encode_pools(pools: &[PoolEntry]) -> Vec<u8> {
    let mut out = String::new();
    for (i, pool) in pools.iter().enumerate() {
        out.push_str(&format!(
            "{i}.url={}\n{i}.user={}\n{i}.pass={}\n{i}.weight={}\n",
            pool.url, pool.user, pool.pass, pool.weight
        ));
    }
    out.into_bytes()
}

fn read_pools_file(path: &Path) -> Option<Vec<PoolEntry>> {
    let contents = std::fs::read_to_string(path).ok()?;
    let mut slots: Vec<Option<PoolEntry>> = Vec::new();
    for line in contents.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let Some((idx, field)) = key.trim().split_once('.') else {
            continue;
        };
        let Ok(idx) = idx.parse::<usize>() else {
            continue;
        };
        if idx >= MAX_POOLS {
            continue;
        }
        if slots.len() <= idx {
            slots.resize(idx + 1, None);
        }
        let entry = slots[idx].get_or_insert(PoolEntry {
            url: String::new(),
            user: String::new(),
            pass: String::new(),
            weight: 0,
        });
        match field {
            "url" => entry.url = value.trim().to_string(),
            "user" => entry.user = value.trim().to_string(),
            "pass" => entry.pass = value.trim().to_string(),
            "weight" => entry.weight = value.trim().parse().unwrap_or(0),
            _ => {}
        }
    }
    let pools: Vec<PoolEntry> = slots
        .into_iter()
        .flatten()
        .filter(|p| !p.url.is_empty())
        .collect();
    if pools.is_empty() { None } else { Some(pools) }
}

fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("conf.tmp");
    {
        use std::io::Write;
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && let Ok(dir) = std::fs::File::open(parent)
    {
        let _ = dir.sync_all();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "mujina_pool_config_test_{name}_{:?}",
            std::thread::current().id()
        ))
    }

    #[test]
    fn missing_file_loads_as_default() {
        let path = temp_path("missing");
        let _ = std::fs::remove_file(&path);
        assert_eq!(load_from(&path), PoolConfig::default());
    }

    #[test]
    fn round_trips_all_fields() {
        let path = temp_path("roundtrip");
        let cfg = save_merged_to(
            &path,
            Some("stratum+tcp://pool:3333"),
            Some("wallet.worker"),
            Some("x"),
        )
        .unwrap();
        assert_eq!(cfg.url.as_deref(), Some("stratum+tcp://pool:3333"));
        assert_eq!(cfg.user.as_deref(), Some("wallet.worker"));
        assert_eq!(cfg.pass.as_deref(), Some("x"));
        assert_eq!(load_from(&path), cfg);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn unset_fields_keep_previous_value() {
        let path = temp_path("merge");
        save_merged_to(&path, Some("stratum+tcp://a:3333"), Some("user-a"), None).unwrap();
        let cfg = save_merged_to(&path, Some("stratum+tcp://b:3333"), None, None).unwrap();
        assert_eq!(cfg.url.as_deref(), Some("stratum+tcp://b:3333"));
        assert_eq!(cfg.user.as_deref(), Some("user-a"));
        assert_eq!(cfg.pass, None);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn legacy_pool_conf_becomes_pool_one_at_100_percent() {
        let dir = temp_path("migrate");
        std::fs::create_dir_all(&dir).unwrap();
        let legacy = dir.join("pool.conf");
        let pools = dir.join("pools.conf");
        std::fs::write(
            &legacy,
            "url=stratum+tcp://old.example:3333\nuser=legacy.worker\npass=secret\n",
        )
        .unwrap();
        let loaded = load_pools_from(&pools, &legacy);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].url, "stratum+tcp://old.example:3333");
        assert_eq!(loaded[0].user, "legacy.worker");
        assert_eq!(loaded[0].pass, "secret");
        assert_eq!(loaded[0].weight, 100);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pools_file_round_trips_and_rejects_a_bad_set() {
        let dir = temp_path("multi");
        std::fs::create_dir_all(&dir).unwrap();
        let legacy = dir.join("pool.conf");
        let pools_path = dir.join("pools.conf");
        let pools = vec![
            PoolEntry {
                url: "stratum+tcp://a.example:3333".into(),
                user: "a.worker".into(),
                pass: "x".into(),
                weight: 60,
            },
            PoolEntry {
                url: "stratum+tcp://b.example:3334".into(),
                user: "b.worker".into(),
                pass: "y".into(),
                weight: 40,
            },
        ];
        save_pools_to(&pools_path, &legacy, &pools).unwrap();
        assert_eq!(load_pools_from(&pools_path, &legacy), pools);
        let text = std::fs::read_to_string(&legacy).unwrap();
        assert!(text.contains("url=stratum+tcp://a.example:3333"));
        assert!(
            validate(&[PoolEntry {
                url: "http://nope".into(),
                user: "a".into(),
                pass: "x".into(),
                weight: 100,
            }])
            .is_err()
        );
        assert!(validate(&[]).is_err());
        let mut five = pools.clone();
        five.push(pools[0].clone());
        five.push(pools[0].clone());
        five.push(pools[0].clone());
        assert!(validate(&five).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    const SV2_KEY: &str = "9bDuixKmZqAJnrmP746n8zU1wyAQRrus7th9dxnkPg6RzQvCnan";

    #[test]
    fn sv2_url_validation_checks_the_authority_key() {
        assert_eq!(
            pool_url_error(&format!("stratum2+tcp://sv2.example:3336/{SV2_KEY}")),
            None
        );
        assert_eq!(
            pool_url_error(&format!("stratum2+tcp://[::1]:3336/{SV2_KEY}")),
            None
        );
        // Solo CKPool's published SV2 endpoint (solo.ckpool.org).
        assert_eq!(
            pool_url_error(
                "stratum2+tcp://stratum.ckpool.org:3336/9anrRNhBh7869XtNnFcCuGBRZP51E635qGbu457J5kHdszhfRc3"
            ),
            None
        );
        assert!(is_sv2_url("stratum2+tcp://x"));
        assert!(!is_sv2_url("stratum+tcp://x:1"));
        // Last character changed: checksum fails.
        let typo = format!(
            "stratum2+tcp://sv2.example:3336/{}m",
            &SV2_KEY[..SV2_KEY.len() - 1]
        );
        assert!(pool_url_error(&typo).unwrap().contains("Base58Check"));
        assert!(
            pool_url_error("stratum2+tcp://sv2.example:3336")
                .unwrap()
                .contains("authority key")
        );
        assert!(pool_url_error("stratum2+tcp://sv2.example:3336/").is_some());
        assert!(pool_url_error(&format!("stratum2+tcp://sv2.example/{SV2_KEY}")).is_some());
        assert!(
            pool_url_error(&format!("stratum2+tcp://sv2.example:3336/{SV2_KEY}/extra")).is_some()
        );
        assert!(pool_url_error("stratum2+ssl://sv2.example:3336").is_some());
        // V1 behaviour is unchanged.
        assert_eq!(pool_url_error("stratum+tcp://a.example:3333"), None);
        assert_eq!(pool_url_error("stratum+ssl://a.example:3333"), Some(TLS_UNSUPPORTED));
        assert!(pool_url_error("stratum+tcp://").is_some());
        assert!(pool_url_error("http://nope").is_some());
    }

    #[test]
    fn sv2_pool_round_trips_through_pools_conf() {
        let dir = temp_path("sv2_roundtrip_dir");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pools_path = dir.join("pools.conf");
        let legacy = dir.join("pool.conf");
        let pools = vec![
            PoolEntry {
                url: format!("stratum2+tcp://sv2.example:3336/{SV2_KEY}"),
                user: "a.worker".into(),
                pass: String::new(),
                weight: 70,
            },
            PoolEntry {
                url: "stratum+tcp://b.example:3333".into(),
                user: "b.worker".into(),
                pass: "x".into(),
                weight: 30,
            },
        ];
        save_pools_to(&pools_path, &legacy, &pools).unwrap();
        assert_eq!(load_pools_from(&pools_path, &legacy), pools);
        let bad = vec![PoolEntry {
            url: "stratum2+tcp://sv2.example:3336/notakey".into(),
            user: "a.worker".into(),
            pass: String::new(),
            weight: 100,
        }];
        assert!(save_pools_to(&pools_path, &legacy, &bad).is_err());
        // The rejected save left the good file in place.
        assert_eq!(load_pools_from(&pools_path, &legacy), pools);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tls_urls_are_refused_not_downgraded() {
        for url in [
            "stratum+ssl://pool.example:3333",
            "STRATUM+SSL://pool.example:3333",
            "stratum+tls://pool.example:3333",
            "ssl://pool.example:3333",
            "tls://pool.example:3333",
        ] {
            assert!(tls_url(url), "{url}");
            assert_eq!(check_url(url), Err(TLS_UNSUPPORTED), "{url}");
        }
        assert_eq!(check_url("stratum+tcp://pool.example:3333"), Ok(()));
        assert!(!tls_url("stratum+tcp://ssl.example:3333"));
        let set = [PoolEntry {
            url: "stratum+ssl://pool.example:3333".into(),
            user: "worker".into(),
            pass: "x".into(),
            weight: 100,
        }];
        assert_eq!(validate(&set), Err(TLS_UNSUPPORTED));
    }

    #[test]
    fn a_saved_tls_pool_is_skipped_at_startup() {
        let dir = temp_path("tls_parse");
        std::fs::create_dir_all(&dir).unwrap();
        let legacy = dir.join("pool.conf");
        let pools_path = dir.join("pools.conf");
        // Written by hand: save_pools would refuse this set.
        std::fs::write(
            &pools_path,
            "0.url=stratum+ssl://a.example:3333\n0.user=worker\n0.pass=x\n0.weight=60\n\
             1.url=stratum+tcp://b.example:3333\n1.user=worker\n1.pass=x\n1.weight=40\n",
        )
        .unwrap();
        let loaded = load_pools_from(&pools_path, &legacy);
        assert_eq!(loaded.len(), 2);
        let usable = usable_pools(loaded);
        assert_eq!(usable.len(), 1);
        assert_eq!(usable[0].url, "stratum+tcp://b.example:3333");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
