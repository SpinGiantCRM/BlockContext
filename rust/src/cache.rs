use crate::{diagnostics::Diagnostics, types::*};
use futures::{
    FutureExt,
    future::{BoxFuture, Shared},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::{Read, Write},
    path::Path,
    sync::{Arc, Mutex, OnceLock},
};

/// Largest JSON form of a stored value or part. No row is stored larger, and
/// no read inflates a row beyond it.
pub const MAX_VALUE_BYTES: usize = 8 * 1024 * 1024;
/// Largest total of the parts of one entry, as stored.
pub const MAX_PARTS_BYTES: usize = 32 * 1024 * 1024;
/// Largest total JSON form of the parts one read inflates.
pub const MAX_READ_BYTES: usize = 64 * 1024 * 1024;
/// Values whose JSON form is at least this long are stored deflated.
const DEFLATE_FROM: usize = 64 * 1024;
/// Parts whose JSON form is at least this long are stored deflated. Parts
/// are only ever read by this version, and an entry has many small ones.
const PART_DEFLATE_FROM: usize = 1024;
/// Prefix of a deflated row. Such rows are BLOBs; plain JSON rows stay TEXT,
/// so rows written by earlier versions read unchanged, and earlier versions
/// treat deflated rows as misses.
const DEFLATED: &[u8] = b"BCZ1";

fn too_large() -> AppError {
    AppError::new(
        "RESPONSE_TOO_LARGE",
        "The normalized snapshot exceeded its storage limit.",
    )
}
fn invalid(_: impl std::error::Error) -> AppError {
    AppError::new("CACHE_INVALID", "Invalid snapshot.")
}
fn unreadable_part() -> AppError {
    AppError::new("CACHE_INVALID", "The cached snapshot could not be read.")
}
/// The stored forms of an entry's parts, within `limit` bytes in all.
fn encode_parts(
    parts: Vec<(String, Value)>,
    limit: usize,
) -> Result<Vec<(String, rusqlite::types::Value)>> {
    let mut total = 0;
    parts
        .into_iter()
        .map(|(name, value)| {
            let row = encode_row(&value, PART_DEFLATE_FROM)?;
            total += row_len(&row);
            if total > limit {
                return Err(too_large());
            }
            Ok((name, row))
        })
        .collect()
}

/// The stored form of a cached value: its JSON as TEXT, or deflated as a
/// BLOB from `deflate_from` bytes on when that is smaller.
fn encode_row(value: &Value, deflate_from: usize) -> Result<rusqlite::types::Value> {
    let json = serde_json::to_string(value).map_err(invalid)?;
    if json.len() > MAX_VALUE_BYTES {
        return Err(too_large());
    }
    if json.len() >= deflate_from {
        let mut encoder =
            flate2::write::DeflateEncoder::new(DEFLATED.to_vec(), flate2::Compression::new(6));
        encoder.write_all(json.as_bytes()).map_err(invalid)?;
        let deflated = encoder.finish().map_err(invalid)?;
        if deflated.len() < json.len() {
            return Ok(rusqlite::types::Value::Blob(deflated));
        }
    }
    Ok(rusqlite::types::Value::Text(json))
}

fn row_len(row: &rusqlite::types::Value) -> usize {
    match row {
        rusqlite::types::Value::Text(s) => s.len(),
        rusqlite::types::Value::Blob(b) => b.len(),
        _ => 0,
    }
}

/// The cached value of a stored row; unreadable rows are misses.
fn decode_row(row: &rusqlite::types::Value) -> Option<Value> {
    serde_json::from_slice(&inflate_row(row)?).ok()
}
/// The JSON form of a stored row, inflated within [`MAX_VALUE_BYTES`].
fn inflate_row(row: &rusqlite::types::Value) -> Option<std::borrow::Cow<'_, [u8]>> {
    match row {
        rusqlite::types::Value::Text(s) => Some(s.as_bytes().into()),
        rusqlite::types::Value::Blob(b) => {
            let deflated = b.strip_prefix(DEFLATED)?;
            let mut json = Vec::new();
            flate2::read::DeflateDecoder::new(deflated)
                .take(MAX_VALUE_BYTES as u64 + 1)
                .read_to_end(&mut json)
                .ok()?;
            (json.len() <= MAX_VALUE_BYTES).then_some(json.into())
        }
        _ => None,
    }
}

/// A value to cache with its parts: named values stored beside it and read
/// individually, such as the sections of a profile snapshot, so a read loads
/// only the parts it needs. Parts belong to the entry's retrieval time and
/// are replaced and evicted with the entry.
pub struct Entry {
    pub value: Value,
    pub parts: Vec<(String, Value)>,
}
impl From<Value> for Entry {
    fn from(value: Value) -> Self {
        Self {
            value,
            parts: vec![],
        }
    }
}
#[derive(Clone, Debug)]
pub struct Cached {
    pub value: Value,
    pub fetched_at: i64,
    pub cache: &'static str,
    pub warning: Option<String>,
}
type Flight = Shared<BoxFuture<'static, Result<Cached>>>;
pub struct Cache {
    db: Mutex<Connection>,
    flights: Mutex<HashMap<String, Flight>>,
    failures: Mutex<HashMap<String, (i64, AppError)>>,
    clock: Arc<dyn Fn() -> i64 + Send + Sync>,
    diagnostics: OnceLock<Arc<Diagnostics>>,
}
fn db_error(_: rusqlite::Error) -> AppError {
    AppError::new(
        "CACHE_UNAVAILABLE",
        "The private snapshot store is unavailable.",
    )
}
fn remove_orphan_parts(db: &Connection) -> Result<()> {
    db.execute(
        "DELETE FROM cache_parts WHERE key NOT IN (SELECT key FROM cache)",
        [],
    )
    .map_err(db_error)?;
    Ok(())
}
/// Stores an entry: its value, and its parts beside those of the entry it
/// replaces, which a reader that loaded that entry may still be reading.
/// Parts of older entries are removed.
fn write_entry(
    db: &mut Connection,
    key: &str,
    value: &rusqlite::types::Value,
    parts: &[(String, rusqlite::types::Value)],
    fetched_at: i64,
    max_age: i64,
) -> Result<usize> {
    let tx = db.transaction().map_err(db_error)?;
    let previous: Option<i64> = tx
        .query_row("SELECT fetched_at FROM cache WHERE key=?", [key], |r| {
            r.get(0)
        })
        .optional()
        .map_err(db_error)?;
    // A replacement retrieved at the same time replaces its parts too.
    let kept = previous.filter(|t| *t != fetched_at).unwrap_or(fetched_at);
    tx.execute(
        "DELETE FROM cache_parts WHERE key=? AND (fetched_at=? OR fetched_at<>?)",
        params![key, fetched_at, kept],
    )
    .map_err(db_error)?;
    {
        let mut insert = tx
            .prepare(
                "INSERT OR REPLACE INTO cache_parts(key,fetched_at,part,value) VALUES(?,?,?,?)",
            )
            .map_err(db_error)?;
        for (part, value) in parts {
            insert
                .execute(params![key, fetched_at, part, value])
                .map_err(db_error)?;
        }
    }
    tx.execute("INSERT INTO cache(key,value,fetched_at,expires_at) VALUES(?,?,?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value,fetched_at=excluded.fetched_at,expires_at=excluded.expires_at",params![key,value,fetched_at,fetched_at+max_age]).map_err(db_error)?;
    let removed = tx.execute("DELETE FROM cache WHERE key IN (SELECT key FROM cache ORDER BY fetched_at DESC,key LIMIT -1 OFFSET 512)",[]).map_err(db_error)?;
    if removed > 0 {
        remove_orphan_parts(&tx)?;
    }
    tx.commit().map_err(db_error)?;
    Ok(removed)
}
impl Cache {
    pub fn open(path: &Path) -> Result<Arc<Self>> {
        Self::with_clock(path, Arc::new(now))
    }
    pub fn with_clock(path: &Path, clock: Arc<dyn Fn() -> i64 + Send + Sync>) -> Result<Arc<Self>> {
        if path != Path::new(":memory:")
            && let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty())
        {
            crate::client::private_dir(parent).map_err(|_| {
                AppError::new(
                    "CACHE_UNAVAILABLE",
                    "Cannot create private cache directory.",
                )
            })?;
        }
        if path != Path::new(":memory:")
            && std::fs::symlink_metadata(path).is_ok_and(|m| !m.is_file())
        {
            return Err(AppError::new(
                "CACHE_UNAVAILABLE",
                "Cache must be a regular private file.",
            ));
        }
        let db = Connection::open(path).map_err(db_error)?;
        db.execute_batch("PRAGMA journal_mode=DELETE; CREATE TABLE IF NOT EXISTS snapshot_checks(key TEXT PRIMARY KEY,checked_at INTEGER NOT NULL); CREATE TABLE IF NOT EXISTS cache(key TEXT PRIMARY KEY,value TEXT NOT NULL,fetched_at INTEGER NOT NULL,expires_at INTEGER NOT NULL); CREATE TABLE IF NOT EXISTS deferred_poll_checks(owner TEXT NOT NULL,profile TEXT NOT NULL,id TEXT NOT NULL,target TEXT NOT NULL,cadence TEXT NOT NULL,created_at INTEGER NOT NULL,next_due INTEGER NOT NULL,last_evaluated INTEGER,last_due INTEGER,PRIMARY KEY(owner,profile,id)); CREATE TABLE IF NOT EXISTS cache_parts(key TEXT NOT NULL,fetched_at INTEGER NOT NULL,part TEXT NOT NULL,value NOT NULL,PRIMARY KEY(key,fetched_at,part));").map_err(db_error)?;
        // Earlier versions evict entries without their parts.
        remove_orphan_parts(&db)?;
        #[cfg(unix)]
        if path != Path::new(":memory:") {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(
                |_| AppError::new("CACHE_UNAVAILABLE", "Cannot protect private cache file."),
            )?;
        }
        Ok(Arc::new(Self {
            db: Mutex::new(db),
            flights: Mutex::new(HashMap::new()),
            failures: Mutex::new(HashMap::new()),
            clock,
            diagnostics: OnceLock::new(),
        }))
    }
    pub fn time(&self) -> i64 {
        (self.clock)()
    }
    pub fn set_diagnostics(&self, diagnostics: Arc<Diagnostics>) {
        let _ = self.diagnostics.set(diagnostics);
    }
    pub fn peek(&self, key: &str, max_age: i64) -> Option<Cached> {
        let _span = self.diagnostics.get().map(|d| d.span("cache_read"));
        let wait = self.diagnostics.get().map(|d| d.span("cache_lock_wait"));
        let db = self.db.lock().ok()?;
        drop(wait);
        let read = self.diagnostics.get().map(|d| d.span("sqlite_read"));
        let row: Option<(rusqlite::types::Value, i64)> = db
            .query_row(
                "SELECT value,fetched_at FROM cache WHERE key=?",
                [key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .ok()?;
        drop(read);
        let (s, t) = row?;
        if let Some(d) = self.diagnostics.get() {
            d.count("cache_read_bytes", row_len(&s) as u64);
        }
        let _json = self.diagnostics.get().map(|d| d.span("cache_json_parse"));
        if self.time() < t || self.time() - t >= max_age {
            return None;
        }
        Some(Cached {
            value: decode_row(&s)?,
            fetched_at: t,
            cache: "stale",
            warning: None,
        })
    }
    /// Parts of the entry for `key` retrieved at `fetched_at`, in name order:
    /// each selector names one part, or every part whose name starts with it
    /// when it ends in `/`. Absent parts are left out. The selectors are read
    /// together, so they see one stored state; an entry's parts stay readable
    /// until the entry after its replacement is stored.
    pub fn parts(
        &self,
        key: &str,
        fetched_at: i64,
        selectors: &[String],
    ) -> Result<Vec<(String, Value)>> {
        let _span = self.diagnostics.get().map(|d| d.span("cache_read"));
        let wait = self.diagnostics.get().map(|d| d.span("cache_lock_wait"));
        let db = self.db.lock().map_err(|_| unreadable_part())?;
        drop(wait);
        let read = self.diagnostics.get().map(|d| d.span("sqlite_read"));
        let mut rows: Vec<(String, rusqlite::types::Value)> = vec![];
        for selector in selectors {
            let mut query = if selector.ends_with('/') {
                db.prepare_cached("SELECT part,value FROM cache_parts WHERE key=?1 AND fetched_at=?2 AND part>=?3 AND part<?3||char(1114111) ORDER BY part")
            } else {
                db.prepare_cached("SELECT part,value FROM cache_parts WHERE key=?1 AND fetched_at=?2 AND part=?3")
            }
            .map_err(db_error)?;
            let found = query
                .query_map(params![key, fetched_at, selector], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .map_err(db_error)?;
            for row in found {
                rows.push(row.map_err(db_error)?);
            }
        }
        drop(db);
        drop(read);
        if let Some(d) = self.diagnostics.get() {
            d.count(
                "cache_read_bytes",
                rows.iter().map(|(_, v)| row_len(v)).sum::<usize>() as u64,
            );
        }
        let _json = self.diagnostics.get().map(|d| d.span("cache_json_parse"));
        let mut inflated = 0;
        rows.into_iter()
            .map(|(name, row)| {
                let json = inflate_row(&row).ok_or_else(unreadable_part)?;
                inflated += json.len();
                if inflated > MAX_READ_BYTES {
                    return Err(unreadable_part());
                }
                Ok((
                    name,
                    serde_json::from_slice(&json).map_err(|_| unreadable_part())?,
                ))
            })
            .collect()
    }
    pub async fn get<F>(
        self: &Arc<Self>,
        key: String,
        fresh: i64,
        max_age: i64,
        load: F,
        use_snapshot_time: bool,
    ) -> Result<Cached>
    where
        F: std::future::Future<Output = Result<Value>> + Send + 'static,
    {
        let load = async move { load.await.map(Entry::from) };
        self.get_entry(key, fresh, max_age, load, use_snapshot_time)
            .await
    }
    /// [`Cache::get`] for a value loaded with parts.
    pub async fn get_entry<F>(
        self: &Arc<Self>,
        key: String,
        fresh: i64,
        max_age: i64,
        load: F,
        use_snapshot_time: bool,
    ) -> Result<Cached>
    where
        F: std::future::Future<Output = Result<Entry>> + Send + 'static,
    {
        let time = self.time();
        {
            let db = self.db.lock().unwrap();
            let removed = db
                .execute("DELETE FROM cache WHERE expires_at<=?", [time])
                .map_err(db_error)?;
            if removed > 0 {
                remove_orphan_parts(&db)?;
            }
            if let Some(d) = self.diagnostics.get() {
                d.count("cache_expired_removed", removed as u64);
            }
        }
        let existing = self.peek(&key, max_age);
        if existing
            .as_ref()
            .is_some_and(|c| time - c.fetched_at < fresh)
        {
            let mut c = existing.expect("Fresh cache entry checked above");
            if let Some(d) = self.diagnostics.get() {
                d.count("cache_hits", 1);
            }
            c.cache = "fresh";
            return Ok(c);
        }
        if let Some((until, e)) = self.failures.lock().unwrap().get(&key).cloned()
            && until > time
        {
            if let Some(d) = self.diagnostics.get() {
                d.count("cache_cooldowns", 1);
            }
            return self.fallback(existing, e, max_age);
        }
        let flight = {
            let mut flights = self.flights.lock().unwrap();
            if let Some(f) = flights.get(&key) {
                if let Some(d) = self.diagnostics.get() {
                    d.count("cache_shared_loads", 1);
                }
                f.clone()
            } else {
                if let Some(d) = self.diagnostics.get() {
                    d.count("cache_misses", 1);
                }
                let this = self.clone();
                let k = key.clone();
                let future = async move {
                    let result = async {
                        let Entry { value, parts } = load.await?;
                        let fetched_at = if use_snapshot_time {
                            let retrieved = value
                                .get("retrievedAt")
                                .and_then(Value::as_i64)
                                .ok_or_else(|| {
                                    AppError::new("SNAPSHOT_EXPIRED", "Missing snapshot time.")
                                })?;
                            value
                                .get("updatedAt")
                                .and_then(Value::as_i64)
                                .map(|t| t.min(retrieved))
                                .unwrap_or(retrieved)
                        } else {
                            this.time()
                        };
                        if fetched_at > this.time() || this.time() - fetched_at >= max_age {
                            return Err(AppError::retry(
                                "SNAPSHOT_EXPIRED",
                                "The snapshot expired while being prepared.",
                                15,
                            ));
                        }
                        // Encoding and writing a large entry takes a while: keep it off the
                        // async workers.
                        let (store, key) = (this.clone(), k.clone());
                        let value = tokio::task::spawn_blocking(move || -> Result<Value> {
                            let _write_span =
                                store.diagnostics.get().map(|d| d.span("cache_write"));
                            let json_span = store
                                .diagnostics
                                .get()
                                .map(|d| d.span("cache_json_serialize"));
                            let s = encode_row(&value, DEFLATE_FROM)?;
                            let parts = encode_parts(parts, MAX_PARTS_BYTES)?;
                            drop(json_span);
                            if let Some(d) = store.diagnostics.get() {
                                d.count(
                                    "cache_write_bytes",
                                    (row_len(&s)
                                        + parts.iter().map(|(_, p)| row_len(p)).sum::<usize>())
                                        as u64,
                                );
                            }
                            let wait = store.diagnostics.get().map(|d| d.span("cache_lock_wait"));
                            let mut db = store.db.lock().unwrap();
                            drop(wait);
                            let _sql = store.diagnostics.get().map(|d| d.span("sqlite_write"));
                            let removed =
                                write_entry(&mut db, &key, &s, &parts, fetched_at, max_age)?;
                            if let Some(d) = store.diagnostics.get() {
                                d.count("cache_capacity_removed", removed as u64);
                            }
                            Ok(value)
                        })
                        .await
                        .map_err(|_| {
                            AppError::new("INTERNAL_ERROR", "The snapshot could not be stored.")
                        })??;
                        this.failures.lock().unwrap().remove(&k);
                        Ok(Cached {
                            value,
                            fetched_at,
                            cache: "miss",
                            warning: None,
                        })
                    }
                    .await;
                    let result = match result {
                        Ok(v) => Ok(v),
                        Err(e) => {
                            let mut failures = this.failures.lock().unwrap();
                            failures.insert(
                                k.clone(),
                                (
                                    this.time()
                                        + (e.retry_after_seconds.unwrap_or(0) * 1000)
                                            .clamp(15000, 300000)
                                            as i64,
                                    e.clone(),
                                ),
                            );
                            if failures.len() > 512
                                && let Some(key) = failures.keys().next().cloned()
                            {
                                failures.remove(&key);
                            }
                            drop(failures);
                            this.fallback(existing, e, max_age)
                        }
                    };
                    this.flights.lock().unwrap().remove(&k);
                    result
                }
                .boxed()
                .shared();
                flights.insert(key.clone(), future.clone());
                future
            }
        };
        flight.await
    }
    fn fallback(&self, existing: Option<Cached>, e: AppError, max_age: i64) -> Result<Cached> {
        if let Some(mut c) = existing
            && e.transient
            && self.time() >= c.fetched_at
            && self.time() - c.fetched_at < max_age
        {
            if let Some(d) = self.diagnostics.get() {
                d.count("cache_stale_fallbacks", 1);
            }
            c.cache = "stale";
            c.warning = Some(format!(
                "{}: refresh failed; using an explicitly stale snapshot.",
                e.code
            ));
            return Ok(c);
        }
        Err(e)
    }
    pub async fn snapshot<F>(
        self: &Arc<Self>,
        key: String,
        fresh: i64,
        max_age: i64,
        load: F,
        mode: &str,
    ) -> Result<Cached>
    where
        F: std::future::Future<Output = Result<Value>> + Send + 'static,
    {
        let load = async move { load.await.map(Entry::from) };
        self.snapshot_entry(key, fresh, max_age, load, mode).await
    }
    /// [`Cache::snapshot`] for a value loaded with parts.
    pub async fn snapshot_entry<F>(
        self: &Arc<Self>,
        key: String,
        fresh: i64,
        max_age: i64,
        load: F,
        mode: &str,
    ) -> Result<Cached>
    where
        F: std::future::Future<Output = Result<Entry>> + Send + 'static,
    {
        if mode == "cached" {
            if let Some(mut c) = self.peek(&key, max_age) {
                c.cache = if self.time() - c.fetched_at < fresh {
                    "fresh"
                } else {
                    "stale"
                };
                if c.cache == "stale" {
                    c.warning = Some("Cached player snapshot; no API refresh was attempted.".into())
                }
                return Ok(c);
            }
            let checked = self
                .db
                .lock()
                .unwrap()
                .query_row("SELECT key FROM snapshot_checks WHERE key=?", [&key], |r| {
                    r.get::<_, String>(0)
                })
                .optional()
                .map_err(db_error)?
                .is_some();
            if checked {
                return Err(AppError::new(
                    "SNAPSHOT_REFRESH_REQUIRED",
                    "The cached player snapshot has expired. Request snapshot mode for an explicit on-demand check; use collector live reads for polling.",
                ));
            }
        }
        let c = self
            .get_entry(key.clone(), fresh, max_age, load, true)
            .await?;
        let db = self.db.lock().unwrap();
        db.execute("INSERT INTO snapshot_checks(key,checked_at) VALUES(?,?) ON CONFLICT(key) DO UPDATE SET checked_at=excluded.checked_at",params![key,self.time()]).map_err(db_error)?;
        db.execute("DELETE FROM snapshot_checks WHERE key IN (SELECT key FROM snapshot_checks ORDER BY checked_at DESC LIMIT -1 OFFSET 2048)",[]).map_err(db_error)?;
        Ok(c)
    }
    fn valid_schedule(owner: &str, profile: &str, id: Option<&str>) -> Result<()> {
        if !re("^[a-z_]+:[a-f0-9]{32}$", owner)
            || !re("^[a-z][a-z ]{0,31}$", profile)
            || id.is_some_and(|v| !re("^[a-z0-9_-]{1,48}$", v))
        {
            return Err(AppError::new(
                "INVALID_SCHEDULE",
                "Use an exact profile name and a short check ID.",
            ));
        }
        Ok(())
    }
    pub fn schedule_set(
        &self,
        owner: &str,
        profile: &str,
        id: &str,
        target: &str,
        cadence: &Value,
    ) -> Result<Value> {
        Self::valid_schedule(owner, profile, Some(id))?;
        if !CHECK_TARGETS.contains(&target)
            || (cadence["kind"] == "hotm_reset_reference" && target != "hotm_bonus_commissions")
        {
            return Err(AppError::new(
                "INVALID_SCHEDULE",
                "Choose a supported profile-only check.",
            ));
        }
        let t = self.time();
        let next = next_check(cadence, t)?;
        {
            let db = self.db.lock().unwrap();
            let exists = db
                .query_row(
                    "SELECT id FROM deferred_poll_checks WHERE owner=? AND profile=? AND id=?",
                    params![owner, profile, id],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .map_err(db_error)?
                .is_some();
            if !exists {
                let local: i64 = db
                    .query_row(
                        "SELECT count(*) FROM deferred_poll_checks WHERE owner=? AND profile=?",
                        params![owner, profile],
                        |r| r.get(0),
                    )
                    .map_err(db_error)?;
                let total: i64 = db
                    .query_row("SELECT count(*) FROM deferred_poll_checks", [], |r| {
                        r.get(0)
                    })
                    .map_err(db_error)?;
                if local >= 16 || total >= 256 {
                    return Err(AppError::new(
                        "SCHEDULE_LIMIT",
                        "Remove an existing saved check before adding another.",
                    ));
                }
            }
            db.execute("INSERT INTO deferred_poll_checks(owner,profile,id,target,cadence,created_at,next_due) VALUES(?,?,?,?,?,?,?) ON CONFLICT(owner,profile,id) DO UPDATE SET target=excluded.target,cadence=excluded.cadence,created_at=excluded.created_at,next_due=excluded.next_due,last_evaluated=NULL,last_due=NULL",params![owner,profile,id,target,cadence.to_string(),t,next]).map_err(db_error)?;
        }
        Ok(self
            .schedule_list(owner, profile)?
            .into_iter()
            .find(|v| v["id"] == id)
            .unwrap())
    }
    pub fn schedule_list(&self, owner: &str, profile: &str) -> Result<Vec<Value>> {
        Self::valid_schedule(owner, profile, None)?;
        Ok(self.schedule_rows(owner,Some(profile),false)?.into_iter().map(|r|json!({"id":r.id,"target":r.target,"cadence":r.cadence,"nextDueAt":if r.next_due<0{None}else{Some(iso(r.next_due))},"due":r.next_due>=0&&r.next_due<=self.time()&&r.created_at<=self.time(),"lastEvaluatedAt":r.last_evaluated.map(iso),"lastDueAt":r.last_due.map(iso),"trigger":"next_explicit_profile_snapshot","backgroundPolling":false})).collect())
    }
    pub fn schedule_remove(&self, owner: &str, profile: &str, id: &str) -> Result<bool> {
        Self::valid_schedule(owner, profile, Some(id))?;
        Ok(self
            .db
            .lock()
            .unwrap()
            .execute(
                "DELETE FROM deferred_poll_checks WHERE owner=? AND profile=? AND id=?",
                params![owner, profile, id],
            )
            .map_err(db_error)?
            > 0)
    }
    pub fn schedule_due(&self, owner: &str, profile: Option<&str>) -> Result<Vec<Check>> {
        Self::valid_schedule(owner, profile.unwrap_or("any"), None)?;
        self.schedule_rows(owner, profile, true)
    }
    fn schedule_rows(&self, owner: &str, profile: Option<&str>, due: bool) -> Result<Vec<Check>> {
        let db = self.db.lock().unwrap();
        let mut statement=db.prepare("SELECT owner,profile,id,target,cadence,created_at,next_due,last_evaluated,last_due FROM deferred_poll_checks WHERE owner=? ORDER BY next_due,id").map_err(db_error)?;
        let rows = statement
            .query_map([owner], |r| {
                Ok(Check {
                    owner: r.get(0)?,
                    profile: r.get(1)?,
                    id: r.get(2)?,
                    target: r.get(3)?,
                    cadence: serde_json::from_str(&r.get::<_, String>(4)?).unwrap_or(Value::Null),
                    created_at: r.get(5)?,
                    next_due: r.get(6)?,
                    last_evaluated: r.get(7)?,
                    last_due: r.get(8)?,
                })
            })
            .map_err(db_error)?;
        rows.filter_map(|r| match r {
            Ok(v)
                if profile.is_none_or(|p| p == v.profile)
                    && (!due
                        || (v.next_due >= 0
                            && v.next_due <= self.time()
                            && v.created_at <= self.time())) =>
            {
                Some(Ok(v))
            }
            Ok(_) => None,
            Err(e) => Some(Err(db_error(e))),
        })
        .collect()
    }
    pub fn schedule_complete(&self, r: &Check, fetched_at: i64) -> Result<bool> {
        if fetched_at < r.next_due || fetched_at > self.time() {
            return Ok(false);
        }
        let next = if r.cadence["kind"] == "once" {
            -1
        } else {
            next_check(&r.cadence, self.time())?
        };
        Ok(self.db.lock().unwrap().execute("UPDATE deferred_poll_checks SET next_due=?,last_evaluated=?,last_due=? WHERE owner=? AND profile=? AND id=? AND next_due=? AND cadence=? AND created_at=?",params![next,self.time(),r.next_due,r.owner,r.profile,r.id,r.next_due,r.cadence.to_string(),r.created_at]).map_err(db_error)?>0)
    }
}
pub const CHECK_TARGETS: &[&str] = &[
    "hotm_bonus_commissions",
    "currencies",
    "stats",
    "skills",
    "mining",
    "dailies",
];
#[derive(Debug, Clone)]
pub struct Check {
    pub owner: String,
    pub profile: String,
    pub id: String,
    pub target: String,
    pub cadence: Value,
    pub created_at: i64,
    pub next_due: i64,
    pub last_evaluated: Option<i64>,
    pub last_due: Option<i64>,
}
pub fn next_check(c: &Value, t: i64) -> Result<i64> {
    let invalid = || {
        AppError::new(
            "INVALID_SCHEDULE",
            "Use a bounded ISO timestamp or HH:MM in UTC.",
        )
    };
    match c["kind"].as_str() {
        Some("once") => {
            let n = c["at"].as_str().and_then(parse_time).ok_or_else(invalid)?;
            if n < 0 || n > t + 366 * 86400000 {
                return Err(invalid());
            }
            Ok(n)
        }
        Some("daily_utc") | Some("hotm_reset_reference") => {
            let time = if c["kind"] == "hotm_reset_reference" {
                "05:00"
            } else {
                c["timeUtc"].as_str().ok_or_else(invalid)?
            };
            if !re("^([01][0-9]|2[0-3]):[0-5][0-9]$", time) {
                return Err(invalid());
            }
            let h: i64 = time[..2].parse().map_err(|_| invalid())?;
            let m: i64 = time[3..].parse().map_err(|_| invalid())?;
            let today = t.div_euclid(86400000) * 86400000 + h * 3600000 + m * 60000;
            Ok(if today > t { today } else { today + 86400000 })
        }
        _ => Err(invalid()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parts_stay_within_their_bounds() {
        let part = |n: usize| (format!("p{n}"), json!("x".repeat(4096)));
        // Parts deflate when that is smaller; an entry's parts are bounded
        // in all, as stored.
        let parts = encode_parts((0..4).map(part).collect(), 1 << 20).unwrap();
        let stored = parts.iter().map(|(_, row)| row_len(row)).sum::<usize>();
        assert!(stored < 4096, "{stored}");
        assert_eq!(
            encode_parts((0..4).map(part).collect(), stored - 1)
                .unwrap_err()
                .code,
            "RESPONSE_TOO_LARGE"
        );
        let noise = json!("0123456789");
        assert!(matches!(
            encode_row(&noise, 1).unwrap(),
            rusqlite::types::Value::Text(_)
        ));
        // A row that would inflate beyond the bound of one is unreadable.
        let mut encoder =
            flate2::write::DeflateEncoder::new(DEFLATED.to_vec(), flate2::Compression::new(6));
        encoder.write_all(b"\"").unwrap();
        encoder.write_all(&vec![b'x'; MAX_VALUE_BYTES]).unwrap();
        encoder.write_all(b"\"").unwrap();
        let bomb = rusqlite::types::Value::Blob(encoder.finish().unwrap());
        assert!(row_len(&bomb) < 64 * 1024);
        assert!(decode_row(&bomb).is_none());
    }
}
