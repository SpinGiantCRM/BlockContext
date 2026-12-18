//! Storage of profile snapshots for established accounts.
//!
//! These tests build accounts the size of long-played ones: profiles with
//! full inventories, ender chests, backpacks, wardrobes and accessory bags,
//! thousands of reported member fields and a full item catalog. Stored
//! snapshots must read back exactly as normalized, fit the store with
//! headroom, and keep the cache's modes, freshness and failure contract.
#[path = "support/heavy.rs"]
mod heavy;

use blockcontext::{
    activities,
    cache::{Cache, Entry, MAX_VALUE_BYTES},
    client,
    diagnostics::Diagnostics,
    factual::stamp,
    mcp::Server,
    normalize,
    service::{Service, accessories_summary, equipment_summary},
    snapshot::{self, Snapshot},
    types::{AppError, SECTIONS, now},
    upstream::{DEMO_UUID, Upstream},
};
use heavy::*;
use serde_json::{Map, Value, json};
use std::{
    collections::HashMap,
    path::Path,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicI64, Ordering},
    },
    time::Instant,
};

/// The storage limit of a snapshot stored as one document.
const LEGACY_LIMIT: usize = 8 * 1024 * 1024;

struct Account {
    raw: Vec<Value>,
    normalized: Vec<Value>,
    skills: Value,
    catalog: Value,
    metadata: Value,
    retrieved: i64,
}
impl Account {
    fn entry(&self) -> Entry {
        snapshot::build(
            &self.raw,
            DEMO_UUID,
            &self.skills,
            &self.catalog,
            &self.metadata,
            &json!({}),
            self.retrieved,
        )
        .unwrap()
    }
}

/// An account whose profiles are stocked to `fills`. The second profile
/// uses loadouts instead of a legacy wardrobe, has an unreadable backpack
/// and shares an inventory with its co-op.
fn build_account(fills: &[f64]) -> Account {
    let mut rng = Rng(0x9e3779b97f4a7c15);
    let catalog = item_catalog(&mut rng);
    let metadata = json!({"rank":null,"packageRank":"MVP_PLUS","newPackageRank":"MVP_PLUS","monthlyPackageRank":"NONE","skyblock":{"fields":(0..500).map(|f|(format!("field_{f}"),json!(f))).collect::<Map<_,_>>()},"achievements":(0..300).map(|a|(format!("skyblock_achievement_{a}"),json!(a))).collect::<Map<_,_>>()});
    let skills = json!({"skills":{"COMBAT":{"levels":(1..=60).map(|l|json!({"level":l,"totalExpRequired":l*l*1000})).collect::<Vec<_>>()}}});
    let raw = fills
        .iter()
        .enumerate()
        .map(|(i, fill)| {
            let mut raw = heavy_profile(&mut rng, i, 5000, *fill);
            if i == 1 {
                let m = &mut raw["members"][DEMO_UUID];
                let w = m["inventory"]["wardrobe_contents"].clone();
                m["loadout"] = json!({"armor":{"0":{"HELMET":w.clone()},"1":{"BOOTS":{"data":"bad"}},"equipped_set":0},"equipment":{"0":{"EQUIPMENT_SLOT_1":w}}});
                m["inventory"]["backpack_contents"]["3"] = json!({"data":"!!!!"});
                m["shared_inventory"] = json!({"candy_inventory_contents":m["inventory"]["bag_contents"]["quiver"].clone()});
            }
            raw
        })
        .collect::<Vec<_>>();
    let retrieved = now();
    let normalized = raw
        .iter()
        .map(|r| {
            let mut p =
                normalize::normalize(r, DEMO_UUID, &skills, &catalog, &metadata, &json!({}))
                    .unwrap();
            stamp(&mut p, retrieved);
            p
        })
        .collect();
    Account {
        raw,
        normalized,
        skills,
        catalog,
        metadata,
        retrieved,
    }
}

/// A stocked main profile and two others in decreasing use: small enough
/// for debug builds, large enough to page every list.
static ACCOUNT: LazyLock<Account> = LazyLock::new(|| build_account(&[0.6, 0.3, 0.05]));

async fn store(cache: &Arc<Cache>, key: &str, entry: Entry) -> Result<i64, AppError> {
    cache
        .snapshot_entry(
            key.into(),
            300000,
            1800000,
            async move { Ok(entry) },
            "snapshot",
        )
        .await
        .map(|c| c.fetched_at)
}

/// Bytes stored for `key`: its index row and its parts.
fn stored_bytes(path: &Path, key: &str) -> (usize, usize, usize) {
    let db = rusqlite::Connection::open(path).unwrap();
    let index = db
        .query_row("SELECT length(value) FROM cache WHERE key=?", [key], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap() as usize;
    let (parts, largest) = db
        .query_row(
            "SELECT coalesce(sum(length(value)),0),coalesce(max(length(value)),0) FROM cache_parts WHERE key=?",
            [key],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        )
        .unwrap();
    (index, parts as usize, largest as usize)
}

/// Every section of every profile of `account`, read from a stored
/// snapshot, equals the normalized section; so do the overview summaries
/// and the data contract derived from the index.
fn assert_reads_back(account: &Account, stored: &Snapshot) {
    let index = stored.cache.peek(stored.key, 1800000).unwrap().value;
    let profiles = snapshot::profiles(&index).unwrap();
    assert_eq!(profiles.len(), account.normalized.len());
    for (i, (entry, original)) in profiles.iter().zip(&account.normalized).enumerate() {
        for key in ["id", "name", "selected", "gameMode"] {
            assert_eq!(entry[key], original[key], "{key}");
        }
        let sections = &original["sections"];
        for s in SECTIONS {
            assert_eq!(
                entry["sections"][*s]["status"], sections[*s]["status"],
                "{s}"
            );
            let section = stored.section(i, s, account.retrieved).unwrap();
            assert_eq!(&section, &sections[*s], "profile {i} section {s}");
            assert_eq!(section.to_string(), sections[*s].to_string(), "{s}");
        }
        let overview = stored.read(i, &[], &[], &["overview"]).unwrap().parts["overview"].clone();
        let eq = &sections["equipment"]["data"];
        assert_eq!(
            overview["equipment"],
            equipment_summary(&sections["equipment"], |k| eq[k].as_array().map(Vec::len))
        );
        assert_eq!(
            overview["accessories"],
            accessories_summary(&sections["accessories"])
        );
        let mut full = sections.clone();
        full["garden"]["data"]["apiFields"] = json!({"fields":[{"domain":"x"},{"domain":"y"}]});
        let mut contract = Map::new();
        for (name, status) in entry["sections"].as_object().unwrap() {
            let mut section = json!({"status":status["status"]});
            if let Some(code) = status.get("reasonCode") {
                section["data"] = json!({"reasonCode":code});
            }
            contract.insert(name.clone(), section);
        }
        let mut shell = sections["api_fields"].clone();
        shell["data"]["fields"] = Value::Null;
        contract.insert("api_fields".into(), shell);
        contract.insert("garden".into(), full["garden"].clone());
        let domains = entry["fieldDomains"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(d, n)| (d.clone(), n.as_u64().unwrap() as usize))
            .collect::<HashMap<_, _>>();
        let client = json!({"observations":{"fishing":{},"bank:coop":{}}});
        assert_eq!(
            activities::data_contract_counted(&Value::Object(contract), &domains, &client),
            activities::data_contract(&full, &client)
        );
    }
}

#[tokio::test]
async fn stored_snapshots_read_back_exactly_as_normalized() {
    let account = &*ACCOUNT;
    let cache = Cache::open(Path::new(":memory:")).unwrap();
    let key = snapshot::cache_key("synthetic_demo", DEMO_UUID);
    let fetched_at = store(&cache, &key, account.entry()).await.unwrap();
    assert_reads_back(
        account,
        &Snapshot {
            cache: &cache,
            key: &key,
            fetched_at,
        },
    );
}

#[tokio::test]
async fn normalized_parity_cases_read_back_exactly() {
    let cases: Value =
        serde_json::from_str(include_str!("../../fixtures/contracts/rust-parity.json")).unwrap();
    let mut checked = 0;
    for case in cases.as_array().unwrap() {
        if case["name"] != "normalize" {
            continue;
        }
        let a = &case["args"];
        let mut normalized =
            normalize::normalize(&a[0], a[1].as_str().unwrap(), &a[2], &a[3], &a[4], &a[5])
                .unwrap();
        let retrieved = now();
        stamp(&mut normalized, retrieved);
        let entry = snapshot::build(
            std::slice::from_ref(&a[0]),
            a[1].as_str().unwrap(),
            &a[2],
            &a[3],
            &a[4],
            &a[5],
            retrieved,
        )
        .unwrap();
        let cache = Cache::open(Path::new(":memory:")).unwrap();
        let fetched_at = store(&cache, "parity", entry).await.unwrap();
        let stored = Snapshot {
            cache: &cache,
            key: "parity",
            fetched_at,
        };
        for s in SECTIONS {
            assert_eq!(
                stored.section(0, s, retrieved).unwrap(),
                normalized["sections"][*s],
                "{s}"
            );
        }
        checked += 1;
    }
    assert!(checked > 0);
}

/// Stores `account`, checks it reads back exactly and reports the bytes and
/// times involved. Returns the bytes stored.
async fn measure(account: &Account) -> usize {
    let raw_bytes = serde_json::to_vec(&account.raw).unwrap().len();
    let legacy = json!({"profiles":account.normalized,"retrievedAt":account.retrieved});
    let legacy_bytes = serde_json::to_vec(&legacy).unwrap().len();
    // The raw response stays within the upstream cap, as for real accounts,
    // yet the normalized profiles far exceed the storage limit.
    assert!(raw_bytes < 12 * 1024 * 1024);
    assert!(legacy_bytes > LEGACY_LIMIT);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cache.sqlite");
    let cache = Cache::open(&path).unwrap();
    let error = cache
        .snapshot(
            "legacy".into(),
            300000,
            1800000,
            async move { Ok(legacy) },
            "snapshot",
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, "RESPONSE_TOO_LARGE");

    let started = Instant::now();
    let entry = account.entry();
    let build_ms = started.elapsed().as_secs_f64() * 1000.;
    let json_bytes = serde_json::to_vec(&entry.value).unwrap().len()
        + entry
            .parts
            .iter()
            .map(|(_, v)| serde_json::to_vec(v).unwrap().len())
            .sum::<usize>();
    let key = snapshot::cache_key("synthetic_demo", DEMO_UUID);
    let started = Instant::now();
    let fetched_at = store(&cache, &key, entry).await.unwrap();
    let store_ms = started.elapsed().as_secs_f64() * 1000.;
    let (index, parts, largest) = stored_bytes(&path, &key);
    println!(
        "{} profiles; raw response {raw_bytes} B; normalized as one document {legacy_bytes} B \
         ({:.1}x the {LEGACY_LIMIT} B limit)\n\
         stored: {json_bytes} B as JSON, {} B in SQLite (index {index} B, largest part \
         {largest} B, {:.0}% of the part limit); preparing {build_ms:.0} ms, storing {store_ms:.0} ms",
        account.normalized.len(),
        legacy_bytes as f64 / LEGACY_LIMIT as f64,
        index + parts,
        largest as f64 * 100. / MAX_VALUE_BYTES as f64,
    );
    let stored = Snapshot {
        cache: &cache,
        key: &key,
        fetched_at,
    };
    for name in [
        "equipment",
        "storage",
        "api_fields",
        "accessories",
        "currencies",
    ] {
        let started = Instant::now();
        let mut read = stored.read(0, &[name], &[], &[]).unwrap();
        let read_ms = started.elapsed().as_secs_f64() * 1000.;
        let mut section = read.sections.remove(name).unwrap();
        let started = Instant::now();
        normalize::finish(name, &mut section["data"], Some(1), &read.catalog);
        println!(
            "main profile {name}: reading {read_ms:.1} ms, completing every entry {:.1} ms",
            started.elapsed().as_secs_f64() * 1000.
        );
    }
    assert_reads_back(account, &stored);
    index + parts
}

/// An established account: a fully stocked main profile and seven others in
/// decreasing use. Slow in debug builds; run with
/// `cargo test --release --test snapshots -- --ignored --nocapture`.
#[tokio::test]
#[ignore]
async fn established_multi_profile_account_fits_with_headroom() {
    let stored = measure(&build_account(&[1., 0.8, 0.6, 0.45, 0.3, 0.2, 0.15, 0.1])).await;
    assert!(stored * 3 < LEGACY_LIMIT, "{stored}");
}

/// The worst case: eight fully stocked profiles.
#[tokio::test]
#[ignore]
async fn eight_fully_stocked_profiles_still_fit() {
    let stored = measure(&build_account(&[1.; 8])).await;
    assert!(stored * 3 < LEGACY_LIMIT * 2, "{stored}");
}

#[tokio::test]
async fn stocked_profiles_store_in_small_parts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cache.sqlite");
    let cache = Cache::open(&path).unwrap();
    let key = snapshot::cache_key("synthetic_demo", DEMO_UUID);
    store(&cache, &key, ACCOUNT.entry()).await.unwrap();
    let (index, parts, largest) = stored_bytes(&path, &key);
    let legacy = serde_json::to_vec(&ACCOUNT.normalized).unwrap().len();
    // Each profile and section is stored once, compactly: a fraction of the
    // normalized size, in parts far below the limit of one.
    assert!((index + parts) * 10 < legacy, "{index} {parts} {legacy}");
    assert!(index < 16 * 1024, "{index}");
    assert!(largest * 32 < MAX_VALUE_BYTES, "{largest}");
}

#[tokio::test]
async fn oversized_parts_fail_closed() {
    // A part beyond the bound of one, however well it would deflate: reads
    // never inflate more.
    let parts = vec![(
        "p0/fields".to_owned(),
        json!(["x".repeat(MAX_VALUE_BYTES), []]),
    )];
    let cache = Cache::open(Path::new(":memory:")).unwrap();
    let error = store(
        &cache,
        "noise",
        Entry {
            value: json!({"layout":snapshot::LAYOUT,"retrievedAt":now(),"profiles":[]}),
            parts,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, "RESPONSE_TOO_LARGE");
    assert!(cache.peek("noise", 1800000).is_none());
}

fn demo_service(cache: Arc<Cache>) -> Arc<Service> {
    let logs = Arc::new(Diagnostics::new(None));
    Service::new(
        Upstream::new("demo", String::new(), None, 30, logs).unwrap(),
        cache,
        client::Client::default(),
    )
}

#[tokio::test]
async fn stored_snapshot_serves_every_section_and_page() {
    let account = &*ACCOUNT;
    let cache = Cache::open(Path::new(":memory:")).unwrap();
    store(
        &cache,
        &snapshot::cache_key("synthetic_demo", DEMO_UUID),
        account.entry(),
    )
    .await
    .unwrap();
    let server = Server {
        service: demo_service(cache),
    };
    let overview = server
        .execute(
            "skyblock_profile_context",
            json!({"player":"DemoPlayer","mode":"cached"}),
        )
        .await
        .unwrap();
    assert_eq!(overview["metadata"]["cache"], "fresh");
    assert_eq!(overview["profile"]["name"], NAMES[0]);
    assert_eq!(
        overview["availableProfiles"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["name"].as_str().unwrap())
            .collect::<Vec<_>>(),
        &NAMES[..3]
    );
    let main = &account.normalized[0]["sections"];
    for s in SECTIONS {
        if *s != "garden" {
            assert_eq!(overview["coverage"][*s], main[*s]["status"], "{s}");
        }
    }
    let armor = main["equipment"]["data"]["armor"].as_array().unwrap();
    assert_eq!(
        overview["summary"]["equipment"]["armorTotalItems"],
        armor.len()
    );
    assert_eq!(overview["summary"]["equipment"]["armor"][0], armor[0]);
    for (index, name) in NAMES[..2].iter().enumerate() {
        let expected = &account.normalized[index]["sections"];
        for s in SECTIONS {
            for offset in [0, 37] {
                let page = server
                    .execute(
                        "skyblock_profile_section",
                        json!({"player":"DemoPlayer","profile":name,"section":s,"mode":"cached","offset":offset,"limit":25}),
                    )
                    .await
                    .unwrap_or_else(|e| panic!("{name} {s} {offset}: {e}"));
                assert_eq!(page["section"], *s);
                assert_eq!(page["profile"]["name"], *name);
                if !["garden", "data_contract", "museum", "orders", "events"].contains(s) {
                    assert_eq!(page["result"]["status"], expected[*s]["status"], "{s}");
                    assert_eq!(page["result"]["warnings"], expected[*s]["warnings"], "{s}");
                }
            }
        }
        let items = expected["storage"]["data"]["items"].as_array().unwrap();
        assert!(items.len() > 100);
        let at = items.len() / 2;
        let storage = server
            .execute(
                "skyblock_profile_section",
                json!({"player":"DemoPlayer","profile":name,"section":"storage","mode":"cached","offset":at,"limit":7}),
            )
            .await
            .unwrap();
        assert_eq!(storage["pagination"]["items"]["total"], items.len());
        for key in ["location", "slot", "instanceId", "id"] {
            assert_eq!(storage["result"]["data"]["items"][0][key], items[at][key]);
        }
        let all = expected["api_fields"]["data"]["fields"].as_array().unwrap();
        assert!(all.len() > 2000);
        let at = all.len() / 2;
        let fields = server
            .execute(
                "skyblock_profile_section",
                json!({"player":"DemoPlayer","profile":name,"section":"api_fields","mode":"cached","offset":at,"limit":3}),
            )
            .await
            .unwrap();
        assert_eq!(fields["pagination"]["fields"]["total"], all.len());
        assert_eq!(fields["result"]["data"]["fields"][0], all[at]);
        let carried = expected["equipment"]["data"]["carriedItems"]
            .as_array()
            .unwrap();
        let equipment = server
            .execute(
                "skyblock_profile_section",
                json!({"player":"DemoPlayer","profile":name,"section":"equipment","mode":"cached","offset":3,"limit":2}),
            )
            .await
            .unwrap();
        assert_eq!(
            equipment["pagination"]["carriedItems"]["total"],
            carried.len()
        );
        let item = &equipment["result"]["data"]["carriedItems"][0];
        for key in ["id", "slot", "instanceId", "category", "catalogTier"] {
            assert_eq!(item[key], carried[3][key], "{key}");
        }
    }
}

/// A clock running `offset` milliseconds ahead of real time: snapshots are
/// stamped with the real retrieval time, so the clock ages them.
fn clock() -> (Arc<AtomicI64>, Arc<dyn Fn() -> i64 + Send + Sync>) {
    let offset = Arc::new(AtomicI64::new(0));
    let o = offset.clone();
    (offset, Arc::new(move || now() + o.load(Ordering::SeqCst)))
}

#[tokio::test]
async fn snapshot_modes_freshness_and_reopen_keep_their_contract() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cache.sqlite");
    let start = now();
    let (tick, time) = clock();
    // Rows in the layouts of earlier versions, in a store without parts.
    {
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch("CREATE TABLE cache(key TEXT PRIMARY KEY,value TEXT NOT NULL,fetched_at INTEGER NOT NULL,expires_at INTEGER NOT NULL); CREATE TABLE snapshot_checks(key TEXT PRIMARY KEY,checked_at INTEGER NOT NULL);").unwrap();
        for (kind, value) in [
            (
                "profiles",
                json!({"profiles":[{"id":"x","name":"Legacy","sections":{}}],"retrievedAt":start}),
            ),
            (
                "profile-sections",
                json!({"layout":"packed_sections_v1","profiles":[],"retrievedAt":start}),
            ),
        ] {
            let key = format!("v12:synthetic_demo:{kind}:{DEMO_UUID}");
            db.execute(
                "INSERT INTO cache VALUES(?,?,?,?)",
                rusqlite::params![key, value.to_string(), start, start + 1800000],
            )
            .unwrap();
            db.execute(
                "INSERT INTO snapshot_checks VALUES(?,?)",
                rusqlite::params![key, start],
            )
            .unwrap();
        }
    }
    let cache = Cache::with_clock(&path, time.clone()).unwrap();
    let server = Server {
        service: demo_service(cache.clone()),
    };
    let read = |mode: &str, section: &str| {
        let server = &server;
        let args =
            json!({"player":"DemoPlayer","profile":"Strawberry","section":section,"mode":mode});
        async move { server.execute("skyblock_profile_section", args).await }
    };
    // Earlier layouts are never read: the first explicit snapshot loads anew.
    let first = read("snapshot", "currencies").await.unwrap();
    assert_eq!(first["metadata"]["cache"], "miss");
    assert_eq!(first["availableProfiles"][0]["name"], "Strawberry");
    let stored = cache
        .peek(&snapshot::cache_key("synthetic_demo", DEMO_UUID), 1800000)
        .unwrap();
    assert_eq!(stored.value["layout"], snapshot::LAYOUT);
    let fresh = read("cached", "skills").await.unwrap();
    assert_eq!(fresh["metadata"]["cache"], "fresh");
    assert_eq!(
        fresh["metadata"]["retrievedAt"],
        first["metadata"]["retrievedAt"]
    );
    // Ageing past the refresh window keeps serving the snapshot in cached mode.
    tick.store(600000, Ordering::SeqCst);
    let stale = read("cached", "currencies").await.unwrap();
    assert_eq!(stale["metadata"]["cache"], "stale");
    assert_eq!(stale["metadata"]["stale"], true);
    assert!((600..605).contains(&stale["metadata"]["ageSeconds"].as_i64().unwrap()));
    assert_eq!(stale["result"], first["result"]);
    drop(server);
    drop(cache);
    // Reopening the store serves the same snapshot without a refresh.
    let cache = Cache::with_clock(&path, time.clone()).unwrap();
    let server = Server {
        service: demo_service(cache.clone()),
    };
    let reopened = server
        .execute(
            "skyblock_profile_section",
            json!({"player":"DemoPlayer","profile":"Strawberry","section":"currencies","mode":"cached"}),
        )
        .await
        .unwrap();
    assert_eq!(reopened["metadata"]["cache"], "stale");
    assert_eq!(reopened["result"], first["result"]);
    // After the maximum age, cached mode asks for an explicit snapshot.
    tick.store(1800000, Ordering::SeqCst);
    let error = server
        .execute(
            "skyblock_profile_context",
            json!({"player":"DemoPlayer","mode":"cached"}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, "SNAPSHOT_REFRESH_REQUIRED");
    // Rows of earlier layouts and of the expired snapshot, with its parts,
    // are removed by the next cache write, like any expired row.
    cache
        .get("probe".into(), 1000, 5000, async { Ok(json!({})) }, false)
        .await
        .unwrap();
    let db = rusqlite::Connection::open(&path).unwrap();
    let count = |sql: &str| db.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
    assert_eq!(
        count("SELECT count(*) FROM cache WHERE key LIKE '%:profile%'"),
        0
    );
    assert_eq!(count("SELECT count(*) FROM cache_parts"), 0);
}

#[tokio::test]
async fn stored_snapshots_fall_back_stale_only_on_transient_errors() {
    let account = &*ACCOUNT;
    let (tick, time) = clock();
    let cache = Cache::with_clock(Path::new(":memory:"), time).unwrap();
    let key = snapshot::cache_key("synthetic_demo", DEMO_UUID);
    let fetched_at = store(&cache, &key, account.entry()).await.unwrap();
    tick.store(400000, Ordering::SeqCst);
    let stale = cache
        .snapshot(
            key.clone(),
            300000,
            1800000,
            async { Err(AppError::retry("UPSTREAM_TIMEOUT", "Timeout.", 15)) },
            "snapshot",
        )
        .await
        .unwrap();
    assert_eq!(stale.cache, "stale");
    assert_eq!(stale.fetched_at, fetched_at);
    assert!(stale.warning.unwrap().starts_with("UPSTREAM_TIMEOUT"));
    let stored = Snapshot {
        cache: &cache,
        key: &key,
        fetched_at: stale.fetched_at,
    };
    assert_eq!(
        stored.section(1, "equipment", account.retrieved).unwrap(),
        account.normalized[1]["sections"]["equipment"]
    );
    // A key with no cooldown and a non-transient failure is rejected outright.
    let key = snapshot::cache_key("synthetic_demo", "fedcba9876543210fedcba9876543210");
    store(&cache, &key, account.entry()).await.unwrap();
    tick.store(800000, Ordering::SeqCst);
    let error = cache
        .snapshot(
            key,
            300000,
            1800000,
            async { Err(AppError::new("HYPIXEL_AUTH_FAILED", "Rejected.")) },
            "snapshot",
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, "HYPIXEL_AUTH_FAILED");
}

#[tokio::test]
async fn due_checks_evaluate_their_section_from_the_stored_snapshot() {
    let start = now();
    let (tick, time) = clock();
    let cache = Cache::with_clock(Path::new(":memory:"), time).unwrap();
    let server = Server {
        service: demo_service(cache.clone()),
    };
    let first = server
        .execute(
            "skyblock_profile_section",
            json!({"player":"DemoPlayer","profile":"Strawberry","section":"currencies","mode":"snapshot"}),
        )
        .await
        .unwrap();
    let set = server
        .execute(
            "skyblock_poll_schedule",
            json!({"player":DEMO_UUID,"profile":"Strawberry","operation":"set","id":"coins","target":"currencies","cadence":{"kind":"once","at":blockcontext::types::iso(start-1000)}}),
        )
        .await
        .unwrap();
    assert_eq!(set["checks"][0]["due"], true);
    tick.store(1000, Ordering::SeqCst);
    // The check is due, so an explicit snapshot refreshes despite a fresh
    // cached copy and evaluates the check against the post-due snapshot.
    let due = server
        .execute(
            "skyblock_profile_section",
            json!({"player":"DemoPlayer","profile":"Strawberry","section":"skills","mode":"snapshot"}),
        )
        .await
        .unwrap();
    assert_eq!(due["metadata"]["cache"], "miss");
    let check = &due["scheduledChecks"][0];
    assert_eq!(check["status"], "evaluated");
    assert_eq!(check["result"]["status"], first["result"]["status"]);
    let mut expected = first["result"]["data"].clone();
    expected
        .as_object_mut()
        .unwrap()
        .remove("clientObservations");
    assert_eq!(check["result"]["data"], expected);
    let listed = server
        .execute(
            "skyblock_poll_schedule",
            json!({"player":DEMO_UUID,"profile":"Strawberry","operation":"list"}),
        )
        .await
        .unwrap();
    assert!(listed["checks"][0]["nextDueAt"].is_null());
}

/// Stores `parts` for `key` as retrieved at `t`.
async fn put(cache: &Arc<Cache>, key: &str, t: i64, parts: &[(&str, Value)]) -> i64 {
    let entry = Entry {
        value: json!({"retrievedAt":t}),
        parts: parts
            .iter()
            .map(|(n, v)| (n.to_string(), v.clone()))
            .collect(),
    };
    cache
        .get_entry(key.into(), 0, 1800000, async move { Ok(entry) }, true)
        .await
        .unwrap()
        .fetched_at
}

#[tokio::test]
async fn parts_live_and_die_with_their_entry() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cache.sqlite");
    let (tick, time) = clock();
    let cache = Cache::with_clock(&path, time.clone()).unwrap();
    let names = |parts: Vec<(String, Value)>| parts.into_iter().map(|(n, _)| n).collect::<Vec<_>>();
    let all = ["a/".to_owned(), "b".to_owned()];
    let t = now() - 1000;
    put(
        &cache,
        "k",
        t - 2,
        &[("a/1", json!(1)), ("a/2", json!(2)), ("b", json!("b"))],
    )
    .await;
    put(&cache, "k", t - 1, &[("a/1", json!(3))]).await;
    // Readers of the replaced entry keep reading it until the next one.
    assert_eq!(
        names(cache.parts("k", t - 2, &all).unwrap()),
        ["a/1", "a/2", "b"]
    );
    assert_eq!(
        cache.parts("k", t - 1, &all).unwrap(),
        [("a/1".into(), json!(3))]
    );
    put(&cache, "k", t, &[("b", json!(4))]).await;
    assert!(cache.parts("k", t - 2, &all).unwrap().is_empty());
    assert_eq!(names(cache.parts("k", t - 1, &all).unwrap()), ["a/1"]);
    // A replacement retrieved at the same time replaces its parts.
    put(&cache, "k", t, &[("a/9", json!(9))]).await;
    assert_eq!(names(cache.parts("k", t, &all).unwrap()), ["a/9"]);
    assert_eq!(names(cache.parts("k", t, &["a/".into()]).unwrap()), ["a/9"]);
    assert!(cache.parts("k", t, &["a".into()]).unwrap().is_empty());
    // Large parts are deflated; unreadable parts fail closed.
    let large = json!((0..400).map(|i| format!("entry {i}")).collect::<Vec<_>>());
    put(&cache, "big", t, &[("x", large.clone()), ("y", json!([1]))]).await;
    assert_eq!(cache.parts("big", t, &["x".into()]).unwrap()[0].1, large);
    let db = rusqlite::Connection::open(&path).unwrap();
    let kind = |part: &str| {
        db.query_row(
            "SELECT typeof(value) FROM cache_parts WHERE key='big' AND part=?",
            [part],
            |r| r.get::<_, String>(0),
        )
        .unwrap()
    };
    assert_eq!((kind("x").as_str(), kind("y").as_str()), ("blob", "text"));
    db.execute(
        "UPDATE cache_parts SET value=? WHERE key='big' AND part='y'",
        [b"BCZ1broken".to_vec()],
    )
    .unwrap();
    assert_eq!(
        cache.parts("big", t, &["y".into()]).unwrap_err().code,
        "CACHE_INVALID"
    );
    // A snapshot read of an unknown or replaced entry fails closed too.
    let stored = Snapshot {
        cache: &cache,
        key: "k",
        fetched_at: t - 2,
    };
    assert_eq!(
        stored.section(0, "currencies", t).unwrap_err().code,
        "CACHE_INVALID"
    );
    // Parts left without their entry, as by earlier versions' eviction, are
    // removed when the store opens.
    db.execute(
        "INSERT INTO cache_parts VALUES('gone',1,'p0/s/stats','{}')",
        [],
    )
    .unwrap();
    drop(cache);
    let cache = Cache::with_clock(&path, time.clone()).unwrap();
    let count = |sql: &str| db.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
    assert_eq!(
        count("SELECT count(*) FROM cache_parts WHERE key='gone'"),
        0
    );
    // Expiry and capacity eviction remove parts with their entries.
    tick.store(1800000, Ordering::SeqCst);
    let now = time();
    put(&cache, "fresh", now - 600000, &[("z", json!(0))]).await;
    assert_eq!(
        count("SELECT count(*) FROM cache_parts WHERE key<>'fresh'"),
        0
    );
    for i in 0..512 {
        put(&cache, &format!("key{i:03}"), now - 1000 + i, &[]).await;
    }
    assert!(cache.peek("fresh", 1800000).is_none());
    assert_eq!(count("SELECT count(*) FROM cache_parts"), 0);
}

#[tokio::test]
async fn cache_rows_deflate_large_values_and_still_read_plain_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cache.sqlite");
    let cache = Cache::open(&path).unwrap();
    let kind = |key: &str| {
        rusqlite::Connection::open(&path)
            .unwrap()
            .query_row("SELECT typeof(value) FROM cache WHERE key=?", [key], |r| {
                r.get::<_, String>(0)
            })
            .unwrap()
    };
    let large = json!({"items":(0..20000).map(|i|json!({"slot":i,"meaning":"Reported game field; exact unit or game semantics are not inferred."})).collect::<Vec<_>>(),"retrievedAt":now()});
    let small = json!({"uuid":DEMO_UUID,"retrievedAt":now()});
    for (key, value) in [("large", &large), ("small", &small)] {
        let value = value.clone();
        cache
            .get(key.into(), 60000, 120000, async move { Ok(value) }, true)
            .await
            .unwrap();
    }
    assert_eq!(kind("large"), "blob");
    assert_eq!(kind("small"), "text");
    let stored = rusqlite::Connection::open(&path)
        .unwrap()
        .query_row(
            "SELECT length(value) FROM cache WHERE key='large'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap() as usize;
    assert!(stored * 20 < large.to_string().len());
    // Rows written before this layout are plain JSON text and read unchanged,
    // whatever their size; unreadable rows are misses.
    let db = rusqlite::Connection::open(&path).unwrap();
    let t = now();
    db.execute(
        "INSERT INTO cache VALUES('earlier',?,?,?)",
        rusqlite::params![large.to_string(), t, t + 120000],
    )
    .unwrap();
    db.execute(
        "INSERT INTO cache VALUES('corrupt',?,?,?)",
        rusqlite::params![b"BCZ1not deflate".to_vec(), t, t + 120000],
    )
    .unwrap();
    db.execute(
        "INSERT INTO cache VALUES('foreign',?,?,?)",
        rusqlite::params![vec![0u8, 1, 2], t, t + 120000],
    )
    .unwrap();
    drop(db);
    let cache = Cache::open(&path).unwrap();
    assert_eq!(cache.peek("large", 120000).unwrap().value, large);
    assert_eq!(cache.peek("small", 120000).unwrap().value, small);
    assert_eq!(cache.peek("earlier", 120000).unwrap().value, large);
    assert!(cache.peek("corrupt", 120000).is_none());
    assert!(cache.peek("foreign", 120000).is_none());
    // Values beyond the JSON bound are refused before compression.
    let huge = json!({"text":"x".repeat(blockcontext::cache::MAX_VALUE_BYTES),"retrievedAt":now()});
    let error = cache
        .get("huge".into(), 60000, 120000, async move { Ok(huge) }, true)
        .await
        .unwrap_err();
    assert_eq!(error.code, "RESPONSE_TOO_LARGE");
}
