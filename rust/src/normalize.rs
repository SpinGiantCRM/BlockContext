use crate::{
    factual::{FieldMap, expand_field, field_domain, game_evidence, stamp},
    inventory::{self as inv, StorageContainer},
    progression as p, systems,
    types::*,
};
use serde_json::{Map, Value, json};
fn section(data: Value, present: bool, mut warnings: Vec<String>) -> Value {
    if !present {
        warnings.insert(
            0,
            "Not available in the API response; this does not mean zero.".into(),
        )
    }
    json!({"status":if !present{"unavailable"}else if warnings.is_empty(){"available"}else{"partial"},"data":data,"warnings":warnings})
}
fn inventory(m: &Value, paths: &[&str]) -> Value {
    for path in paths {
        let path = format!("inventory.{path}");
        if !has(m, &path) {
            continue;
        }
        let value = at(m, &path);
        if !has(value, "data") {
            return json!({"items":null,"reasonCode":"invalid_api_value","warnings":["Inventory field is present but its encoding is missing or invalid."]});
        }
        return match inv::decode_compact(value) {
            Ok(items) => json!({"items":items,"warnings":[],"reasonCode":null}),
            Err(_) => {
                json!({"items":null,"reasonCode":"decode_or_safety_limit","warnings":["Inventory data was present but could not be decoded safely."]})
            }
        };
    }
    json!({"items":null,"reasonCode":"not_exposed","warnings":["Inventory data not present; it may be disabled or unavailable."]})
}
fn warnings(v: &Value) -> Vec<String> {
    arr(&v["warnings"])
        .iter()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect()
}
/// Normalizes the owner's membership of one raw profile into its stored
/// form; see [`Profile`].
pub fn prepare(
    raw: &Value,
    owner: &str,
    catalog: &Value,
    items: &Value,
    metadata: &Value,
    collections: &Value,
) -> Result<Profile> {
    let id = raw["profile_id"].as_str().and_then(uuid).ok_or_else(|| {
        AppError::new(
            "UPSTREAM_INVALID",
            "The requested profile or membership is invalid.",
        )
    })?;
    let m = &raw["members"][owner];
    if obj(m).is_empty() {
        return Err(AppError::new(
            "UPSTREAM_INVALID",
            "The requested profile or membership is invalid.",
        ));
    }
    let xp = nonnegative(at(m, "leveling.experience"));
    let fairy = nonnegative(at(m, "fairy_soul.total_collected"));
    let mut stats = section(
        json!({"skyBlockExperience":xp,"skyBlockLevel":xp.map(|x|(x/100.).floor()),"experienceToNextSkyBlockLevel":xp.map(|x|100.-x%100.),"fairySoulsCollected":fairy,"fieldCoverage":{"level":{"status":if xp.is_some(){"available"}else{"unavailable"},"reasonCode":if xp.is_some(){Value::Null}else{json!("not_exposed_or_invalid")}},"fairySouls":{"status":if fairy.is_some(){"available"}else{"unavailable"},"reasonCode":if fairy.is_some(){Value::Null}else{json!("not_exposed_or_invalid")}}}}),
        xp.is_some() || fairy.is_some(),
        if xp.is_none() || fairy.is_none() {
            vec!["Some SkyBlock level or fairy soul fields are unavailable or invalid.".into()]
        } else {
            vec![]
        },
    );
    let buff = p::buffs(m);
    let coverage = merge(
        stats["data"]["fieldCoverage"].clone(),
        buff["fieldCoverage"].clone(),
    );
    stats["data"] = merge(stats["data"].clone(), buff["data"].clone());
    stats["data"]["fieldCoverage"] = coverage;
    stats["status"] = json!(
        if stats["status"] == "unavailable" && buff["anyAvailable"] != true {
            "unavailable"
        } else if stats["status"] != "available" || buff["incomplete"] == true {
            "partial"
        } else {
            "available"
        }
    );
    stats["warnings"]
        .as_array_mut()
        .unwrap()
        .extend(arr(&buff["warnings"]));
    let mut money = json!({});
    let mut money_coverage = json!({});
    for (key, v, present, source) in [
        (
            "purseCoins",
            at(m, "currencies.coin_purse"),
            has(m, "currencies.coin_purse"),
            "member.currencies.coin_purse",
        ),
        (
            "sharedProfileBankCoins",
            at(raw, "banking.balance"),
            has(raw, "banking.balance"),
            "profile.banking.balance",
        ),
        (
            "personalBankCoins",
            at(m, "profile.bank_account"),
            has(m, "profile.bank_account"),
            "member.profile.bank_account",
        ),
        (
            "motes",
            at(m, "currencies.motes_purse"),
            has(m, "currencies.motes_purse"),
            "member.currencies.motes_purse",
        ),
    ] {
        let n = nonnegative(v);
        money[key] = json!(n);
        money_coverage[key] = json!({"status":if n.is_some(){"available"}else{"unavailable"},"reasonCode":if !present{json!("not_exposed")}else if n.is_none(){json!("invalid_api_value")}else{Value::Null},"source":source});
    }
    let money_present = obj(&money).values().any(|v| !v.is_null());
    let money_incomplete = obj(&money_coverage)
        .values()
        .any(|v| v["status"] != "available");
    money = merge(
        money,
        json!({"fieldCoverage":money_coverage,"reportedCurrencies":game_evidence(&m["currencies"]),"bits":game_evidence(at(m,"player_data.bits")),"fame":game_evidence(at(m,"player_data.fame")),"copper":n(at(m,"garden_player_data.copper")),"committedCoins":null,"netWorth":null,"valuationReasonCode":"storage_and_variant_valuations_incomplete"}),
    );
    let currencies = section(
        money,
        money_present,
        if money_incomplete {
            vec!["Some balances are not exposed or invalid; they remain unknown. Personal and shared profile bank balances are separate. Missing API data alone does not establish whether a privacy setting is disabled.".into()]
        } else {
            vec![]
        },
    );
    let slayers = section(
        json!({"bosses":p::slayers(m),"activeQuest":game_evidence(at(m,"slayer.slayer_quest"))}),
        has(m, "slayer.slayer_bosses"),
        vec![],
    );
    let mut pets = p::pets_section(at(m, "pets_data.pets"), has(m, "pets_data.pets"));
    pets["data"]["autopetEvidence"] = game_evidence(at(m, "pets_data.autopet"));
    pets["data"]["petSystemEvidence"] = game_evidence(&Value::Object(
        obj(&m["pets_data"])
            .into_iter()
            .filter(|(k, _)| k != "pets")
            .collect(),
    ));
    let generators = m["player_data"]
        .get("crafted_generators")
        .filter(|v| !v.is_null())
        .unwrap_or(&m["crafted_generators"]);
    let minions = section(
        json!({"craftedGenerators":generators.as_array().map(|a|a.iter().take(2048).filter_map(|v|text(v,96)).filter(|s|!s.is_empty()).collect::<Vec<_>>()),"placedMinions":null}),
        generators.is_array(),
        vec![
            "Crafted generators are unlock history, not the currently placed minion setup.".into(),
        ],
    );
    let armor = inventory(m, &["inv_armor"]);
    let equipment = inventory(m, &["equipment_contents"]);
    let carried = inventory(m, &["inv_contents"]);
    let accessories = inventory(m, &["bag_contents.talisman_bag", "talisman_bag"]);
    let ender = inventory(m, &["ender_chest_contents"]);
    let vault = inventory(m, &["personal_vault_contents"]);
    let invalid_loadout = has(m, "loadout") && !m["loadout"].is_object();
    let modern_armor = inv::loadouts_compact(
        if invalid_loadout {
            &Value::Null
        } else {
            at(m, "loadout.armor")
        },
        invalid_loadout || has(m, "loadout.armor"),
        "armor",
    );
    let modern_equipment = inv::loadouts_compact(
        if invalid_loadout {
            &Value::Null
        } else {
            at(m, "loadout.equipment")
        },
        invalid_loadout || has(m, "loadout.equipment"),
        "equipment",
    );
    let legacy = (!invalid_loadout && !has(m, "loadout.armor"))
        .then(|| inventory(m, &["wardrobe_contents"]));
    let wardrobe = legacy.as_ref().unwrap_or(&modern_armor);
    let backpack = inv::backpacks_compact(
        at(m, "inventory.backpack_contents"),
        has(m, "inventory.backpack_contents"),
    );
    let sacks_raw = m["inventory"]
        .get("sacks_counts")
        .filter(|v| !v.is_null())
        .unwrap_or(&m["sack_counts"]);
    let sacks = if sacks_raw.is_object() {
        numeric_map(sacks_raw, 2048)
    } else {
        Value::Null
    };
    let sacks_present = sacks_raw.is_object();
    let mut storage_coverage = json!({});
    for (key, v) in [
        ("enderChestItems", &ender),
        ("personalVaultItems", &vault),
        ("wardrobeItems", wardrobe),
    ] {
        storage_coverage[key] = json!(if v["items"].is_null() {
            "unavailable"
        } else {
            "available"
        });
    }
    storage_coverage["equipmentWardrobeItems"] = modern_equipment["status"].clone();
    if legacy.is_none() {
        storage_coverage["wardrobeItems"] = modern_armor["status"].clone();
    }
    storage_coverage["sackCounts"] = json!(if sacks_present {
        "available"
    } else {
        "unavailable"
    });
    storage_coverage["backpackItems"] = backpack["status"].clone();
    let catalog_available = items["items"].as_object().is_some_and(|o| !o.is_empty());
    // Only items reporting a stored weapon can be Huntaxe reports.
    let reports = [(&carried, "carried_inventory"), (&ender, "ender_chest")]
        .into_iter()
        .flat_map(|(list, location)| {
            arr_ref(&list["items"])
                .iter()
                .filter(|i| !i["storedWeapon"].is_null())
                .map(move |i| merge(i.clone(), json!({"location":location})))
        })
        .collect::<Vec<_>>();
    let huntaxe = inv::huntaxe(&json!(reports));
    let mut field_coverage = json!({});
    for (key, v) in [
        ("armor", &armor),
        ("equipment", &equipment),
        ("carriedItems", &carried),
        ("enderChestItems", &ender),
        ("personalVaultItems", &vault),
        ("wardrobeItems", wardrobe),
        ("equipmentWardrobeItems", &modern_equipment),
    ] {
        field_coverage[key] = json!({"status":v["status"].as_str().unwrap_or(if v["items"].is_null(){"unavailable"}else{"available"}),"reasonCode":v["reasonCode"],"source":if key=="wardrobeItems"{if legacy.is_some(){"inventory.wardrobe_contents"}else{"loadout.armor"}}else if key=="equipmentWardrobeItems"{"loadout.equipment"}else{"inventory"}});
    }
    field_coverage["backpackItems"] = json!({"status":backpack["status"],"reasonCode":if backpack["status"]=="available"{Value::Null}else if !has(m,"inventory.backpack_contents"){json!("not_exposed")}else{json!("decode_or_invalid_api_value")},"source":"inventory.backpack_contents"});
    field_coverage["huntaxeStoredWeapon"] = json!({"status":huntaxe["status"],"reasonCode":text(&huntaxe["reasonCode"],96),"source":text(&huntaxe["source"],96).unwrap_or("Hypixel profile inventory item lore".into())});
    field_coverage["sackCounts"] = json!({"status":if sacks_present{"available"}else{"unavailable"},"reasonCode":if sacks_present{Value::Null}else{json!("not_exposed_or_invalid")},"source":"inventory.sacks_counts"});
    let mut storage_warnings = vec![];
    for (label, v) in [
        ("Ender Chest", &ender),
        ("Personal vault", &vault),
        ("Wardrobe", wardrobe),
    ] {
        storage_warnings.extend(warnings(v).into_iter().map(|w| format!("{label}: {w}")));
    }
    storage_warnings.extend(warnings(&modern_equipment));
    storage_warnings.extend(warnings(&backpack));
    let mut eq_warnings = vec![];
    for (label, v) in [
        ("Armor", &armor),
        ("Equipment", &equipment),
        ("Carried inventory", &carried),
    ] {
        eq_warnings.extend(warnings(v).into_iter().map(|w| format!("{label}: {w}")));
    }
    eq_warnings.push(if huntaxe["status"]=="unavailable"{"No stored-weapon identity was exposed in the observed Huntaxe item lore; this does not establish an empty slot."}else{"Stored-weapon tooltip reports provide a name and displayed stars only; full absorbed-weapon enchantments and upgrades remain unknown. Check for conflicting reports."}.into());
    if obj(&storage_coverage).values().any(|v| v != "available") {
        eq_warnings.push("Some storage fields are unavailable or partial; inspect fieldCoverage and storageWarnings.".into())
    }
    let mut equipment_data = json!({"huntaxeStoredWeapon":huntaxe,"fieldCoverage":field_coverage,"wardrobeSets":if legacy.is_some(){Value::Null}else{modern_armor["sets"].clone()},"equipmentWardrobeSets":modern_equipment["sets"],"equipmentWardrobeItems":null,"wardrobeItemCount":if storage_coverage["wardrobeItems"]=="available"{wardrobe["items"].as_array().map(Vec::len)}else{None},"knownWardrobeItemCount":wardrobe["items"].as_array().map(Vec::len),"sackCounts":sacks,"backpackItems":null,"backpackContainers":backpack["containers"],"backpackItemCount":if backpack["status"]=="available"{backpack["items"].as_array().map(Vec::len)}else{None},"knownBackpackItemCount":backpack["items"].as_array().map(Vec::len),"storageCoverage":storage_coverage,"storageWarnings":storage_warnings,"itemCatalogLastUpdated":n(&items["lastUpdated"]),"itemCatalogAvailable":catalog_available});
    // Item lists follow the other fields; `fill` restores them.
    for key in [
        "armor",
        "equipment",
        "carriedItems",
        "enderChestItems",
        "personalVaultItems",
        "wardrobeItems",
    ] {
        equipment_data[key] = Value::Null;
    }
    let eq_present = [
        &armor,
        &equipment,
        &carried,
        wardrobe,
        &modern_equipment,
        &backpack,
    ]
    .iter()
    .any(|v| !v["items"].is_null());
    let equipment_section = section(equipment_data, eq_present, eq_warnings);
    let storage = &m["accessory_bag_storage"];
    let bag = inv::describe(&accessories["items"], items);
    let power = inv::magical_power(&bag, m);
    let diagnostics = inv::accessory_diagnostics(&bag, &inv::describe(&carried["items"], items));
    let mut acc_warnings = warnings(&accessories);
    acc_warnings.push("Highest recorded magical power is historical and may differ from the current snapshot calculation. The calculation applies outside Dungeons and uses pinned community rules.".into());
    acc_warnings.extend(
        arr(&power["reasons"])
            .iter()
            .filter_map(|v| v.as_str().map(str::to_owned)),
    );
    acc_warnings.push("Carried accessory lists include only items identified by the catalog or a structured footer. Stored or carried items do not add bag magical power.".into());
    let mut accessory = section(
        merge(
            merge(
                json!({"bagItems":null,"selectedPower":text(&storage["selected_power"],96),"unlockedPowers":storage["unlocked_powers"].as_array().map(|a|a.iter().take(256).filter_map(|v|text(v,96)).filter(|s|!s.is_empty()).collect::<Vec<_>>()),"tuning":if has(storage,"tuning.slot_0"){numeric_map(at(storage,"tuning.slot_0"),32)}else{Value::Null},"highestRecordedMagicalPower":n(&storage["highest_magical_power"]),"itemCatalogLastUpdated":n(&items["lastUpdated"]),"itemCatalogAvailable":catalog_available,"unclassifiedCarriedItems":inv::describe(&carried["items"],items).as_array().map(|a|a.iter().filter(|i|i["category"].is_null()).count())}),
                diagnostics,
            ),
            power,
        ),
        !accessories["items"].is_null() || !obj(storage).is_empty(),
        acc_warnings,
    );
    for key in ["carriedAccessories", "carriedAccessoriesAbsentFromBag"] {
        accessory["data"][key] = Value::Null;
    }
    let mut garden = p::garden(&Value::Null);
    garden["data"]["greenhouse"] = p::greenhouse(m);
    let backpack_ids = arr_ref(&backpack["containers"])
        .iter()
        .map(|c| c["containerId"].as_str().unwrap_or("").to_owned())
        .collect::<Vec<_>>();
    let mut paths = LOCATIONS
        .iter()
        .map(|(_, path)| path.to_string())
        .chain(backpack_ids.iter().map(|id| format!("{BACKPACK}{id}")))
        .collect::<Vec<_>>();
    if legacy.is_some() {
        paths.push(LEGACY_WARDROBE.into());
    }
    let (scanned, truncated) =
        inv::scan_storage(m, &paths.iter().map(String::as_str).collect::<Vec<_>>());
    let wardrobe = wardrobe["items"].clone();
    let mut containers = Map::new();
    for (role, items) in [
        ("carried", carried),
        ("armor", armor),
        ("equipment", equipment),
        ("ender", ender),
        ("vault", vault),
        ("accessories", accessories),
        ("equipmentWardrobe", modern_equipment),
        ("backpacks", backpack),
    ]
    .map(|(role, mut list)| (role, list["items"].take()))
    .into_iter()
    .chain([("wardrobe", wardrobe)])
    {
        containers.insert(role.into(), items);
    }
    let mut reasons = vec![];
    for (path, items, reason) in scanned {
        reasons.push((path.clone(), reason));
        containers.insert(path, items);
    }
    let ledger = inv::storage_ledger(
        &paths
            .into_iter()
            .map(|path| {
                let items = stored_items(&containers, &path);
                StorageContainer::known(path, items)
            })
            .chain(reasons.into_iter().map(|(path, reason)| StorageContainer {
                items: stored_items(&containers, &path),
                path,
                reason,
            }))
            .collect::<Vec<_>>(),
        truncated,
    );
    let fields = [
        ("member", FieldMap::walk(m, "member", 12000)),
        (
            "shared_profile",
            FieldMap::walk(
                &Value::Object(
                    raw.as_object()
                        .into_iter()
                        .flatten()
                        .filter(|(k, _)| {
                            ![
                                "members",
                                "profile_id",
                                "cute_name",
                                "selected",
                                "game_mode",
                            ]
                            .contains(&k.as_str())
                        })
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect(),
                ),
                "profile",
                12000,
            ),
        ),
        ("account", FieldMap::walk(metadata, "account", 12000)),
    ]
    .map(|(scope, map)| (scope, map.compact()));
    let mut sections = merge(
        json!({"stats":stats,"skills":p::skills(m,catalog,metadata),"currencies":currencies,"slayers":slayers,"dungeons":p::dungeons(m,Some(owner)),"pets":pets,"collections":p::collections(m,collections),"minions":minions,"equipment":equipment_section,"accessories":accessory,"garden":garden}),
        systems::game_systems(m, raw),
    );
    sections["api_fields"] = json!({"status":"partial","data":{"fields":null,"coverage":{"member":fields[0].1["coverage"],"sharedProfile":fields[1].1["coverage"],"account":fields[2].1["coverage"]},"newFieldsRetained":true},"warnings":["Every retained game field is mapped by source path, type and scope. Undocumented semantics stay unverified; identities and encoded inventory payloads are excluded."]});
    let fields = fields
        .into_iter()
        .map(|(scope, mut map)| (scope.to_owned(), map["fields"].take()))
        .collect::<Map<_, _>>();
    let reported = fields
        .values()
        .flat_map(arr_ref)
        .flat_map(|entry| {
            [
                Some(field_domain(entry)),
                is_upgrade(entry).then_some("profile_upgrades"),
            ]
        })
        .flatten()
        .collect::<std::collections::HashSet<_>>();
    for domain in FIELD_DOMAINS {
        let found = reported.contains(domain);
        sections[domain] = if domain == "bestiary" {
            systems::bestiary(m)
        } else {
            json!({"status":if found{"partial"}else{"unavailable"},"data":{"fields":null,"complete":false,"reasonCode":if found{"reported_game_fields"}else{"not_exposed_in_profile_snapshot"}},"warnings":["No absence is interpreted as zero, empty holdings, locked or uncompleted. Separate endpoints and manually viewed menus may provide more evidence."]})
        };
    }
    sections["storage"] = json!({"status":"partial","data":ledger,"warnings":["Physical item records and view duplicates are distinct. Unidentified duplicate views and unobserved locations prevent a complete ownership total."]});
    sections["data_contract"] = json!({"status":"partial","data":{},"warnings":[]});
    let registry=SECTIONS.iter().filter(|s|**s!="systems").map(|s|json!({"id":s,"status":sections[*s]["status"],"source":"profile_API_or_separately_labeled_client_observations","fullyImplemented":false,"coverage":sections[*s]["data"]["fieldCoverage"]})).collect::<Vec<_>>();
    sections["systems"]["data"]["registry"] = json!(registry);
    let Value::Object(sections) = sections else {
        unreachable!("sections are an object")
    };
    Ok(Profile {
        identity: json!({"id":id,"name":text(&raw["cute_name"],32).unwrap_or("Unnamed".into()),"selected":raw["selected"]==true,"gameMode":text(&raw["game_mode"],32)}),
        sections,
        containers,
        fields,
    })
}
/// Normalizes the owner's membership of one raw profile.
pub fn normalize(
    raw: &Value,
    owner: &str,
    catalog: &Value,
    items: &Value,
    metadata: &Value,
    collections: &Value,
) -> Result<Value> {
    Ok(prepare(raw, owner, catalog, items, metadata, collections)?.into_normalized(items))
}
fn arr_ref(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or(&[])
}
/// Sections that list the reported fields of one domain. The domain lists
/// of the bestiary are replaced by its own section.
const FIELD_DOMAINS: [&str; 7] = [
    "fishing",
    "bestiary",
    "travel",
    "profile_upgrades",
    "events",
    "orders",
    "museum",
];
fn in_domain(entry: &Value, domain: &str) -> bool {
    field_domain(entry) == domain || domain == "profile_upgrades" && is_upgrade(entry)
}
fn is_upgrade(entry: &Value) -> bool {
    entry[0]
        .as_str()
        .is_some_and(|s| s.starts_with("profile.community_upgrades"))
}
/// Storage locations of the decoded containers sections read, by role.
const LOCATIONS: [(&str, &str); 6] = [
    ("carried", "inventory.inv_contents"),
    ("armor", "inventory.inv_armor"),
    ("equipment", "inventory.equipment_contents"),
    ("ender", "inventory.ender_chest_contents"),
    ("vault", "inventory.personal_vault_contents"),
    ("accessories", "inventory.bag_contents.talisman_bag"),
];
/// Storage location prefix of a backpack, followed by its container ID.
const BACKPACK: &str = "inventory.backpack_contents.";
/// Storage location of a wardrobe without loadouts.
const LEGACY_WARDROBE: &str = "inventory.wardrobe_contents";
/// Equipment lists and the containers they describe.
pub const EQUIPMENT_LISTS: [(&str, &str); 8] = [
    ("equipmentWardrobeItems", "equipmentWardrobe"),
    ("backpackItems", "backpacks"),
    ("armor", "armor"),
    ("equipment", "equipment"),
    ("carriedItems", "carried"),
    ("enderChestItems", "ender"),
    ("personalVaultItems", "vault"),
    ("wardrobeItems", "wardrobe"),
];

/// A normalized profile in the compact form snapshots store.
///
/// Three things make normalized profiles large: decoded items, which several
/// sections list and which each carry structured attributes and a catalog
/// definition; the reported field map, which several sections list again;
/// and the storage ledger, which lists every decoded item once more. A
/// `Profile` keeps each decoded container and each field map once, compact,
/// and leaves the lists derived from them `null` in its sections.
///
/// To read a section, [`fill`] restores its lists from the containers, the
/// field maps and the item catalog, with entries still compact; [`finish`]
/// then completes the entries that are returned, which can follow
/// pagination. [`normalize`] applies both to every section, so it and a
/// stored profile always agree.
pub struct Profile {
    /// `id`, `name`, `selected` and `gameMode`.
    pub identity: Value,
    /// Every section in output order, with its derived lists `null`.
    pub sections: Map<String, Value>,
    /// Decoded items with compact structured attributes: the lists sections
    /// read by role, and other storage containers by location.
    pub containers: Map<String, Value>,
    /// Compact field entries by scope: `member`, `shared_profile` and
    /// `account`.
    pub fields: Map<String, Value>,
}
impl Profile {
    /// The normalized profile, every section filled and finished.
    pub fn into_normalized(mut self, catalog: &Value) -> Value {
        for (name, section) in &mut self.sections {
            fill(name, section, &self.containers, &self.fields, catalog);
            finish(name, &mut section["data"], None, catalog);
        }
        merge(self.identity, json!({"sections":self.sections}))
    }
}
/// What [`fill`] reads to restore a section's lists.
#[derive(Debug, PartialEq)]
pub struct Needs {
    /// Container roles, or `None` for every container.
    pub containers: Option<&'static [&'static str]>,
    /// Whether it lists reported fields.
    pub fields: bool,
    /// Whether its items are described from the item catalog.
    pub catalog: bool,
}
pub fn needs(section: &str) -> Needs {
    const EQUIPMENT: &[&str] = &[
        "equipmentWardrobe",
        "backpacks",
        "armor",
        "equipment",
        "carried",
        "ender",
        "vault",
        "wardrobe",
    ];
    let (containers, fields, catalog) = match section {
        "equipment" => (Some(EQUIPMENT), false, true),
        "accessories" => (Some(&["accessories", "carried"][..]), false, true),
        "storage" => (None, false, false),
        "api_fields" => (Some(&[][..]), true, false),
        s if FIELD_DOMAINS.contains(&s) && s != "bestiary" => (Some(&[][..]), true, false),
        _ => (Some(&[][..]), false, false),
    };
    Needs {
        containers,
        fields,
        catalog,
    }
}
/// The lists [`fill`] restores in a section's data.
fn lists(section: &str) -> &'static [&'static str] {
    match section {
        "equipment" => &[
            "equipmentWardrobeItems",
            "backpackItems",
            "armor",
            "equipment",
            "carriedItems",
            "enderChestItems",
            "personalVaultItems",
            "wardrobeItems",
        ],
        "accessories" => &[
            "bagItems",
            "carriedAccessories",
            "carriedAccessoriesAbsentFromBag",
        ],
        "storage" => &["items"],
        s if s == "api_fields" || FIELD_DOMAINS.contains(&s) && s != "bestiary" => &["fields"],
        _ => &[],
    }
}
/// Restores the lists of a stored `section` from the profile's containers,
/// field entries and the item `catalog`, as [`needs`] names them. Items keep
/// compact structured attributes, equipment lacks its catalog descriptions
/// and fields stay `[scope, entry]` pairs until [`finish`] completes them.
pub fn fill(
    name: &str,
    section: &mut Value,
    containers: &Map<String, Value>,
    fields: &Map<String, Value>,
    catalog: &Value,
) {
    let container = |role: &str| containers.get(role).unwrap_or(&Value::Null);
    let data = &mut section["data"];
    match name {
        "equipment" => {
            for (key, role) in EQUIPMENT_LISTS {
                data[key] = match container(role) {
                    Value::Array(items) => Value::Array(items.clone()),
                    _ => Value::Null,
                };
            }
        }
        "accessories" => {
            let bag = inv::describe(container("accessories"), catalog);
            let mut diagnostics =
                inv::accessory_diagnostics(&bag, &inv::describe(container("carried"), catalog));
            data["bagItems"] = bag;
            for key in ["carriedAccessories", "carriedAccessoriesAbsentFromBag"] {
                data[key] = diagnostics[key].take();
            }
        }
        "storage" => {
            let records = arr_ref(&data["containers"])
                .iter()
                .filter_map(|c| c["id"].as_str())
                .flat_map(|path| {
                    stored_items(containers, path)
                        .unwrap_or_default()
                        .into_iter()
                        .map(move |item| inv::storage_record(item.clone(), path))
                })
                .collect::<Vec<_>>();
            data["items"] = json!(records);
        }
        _ if lists(name) == ["fields"] => {
            let entries = fields.iter().flat_map(|(scope, entries)| {
                arr_ref(entries)
                    .iter()
                    .filter(|entry| name == "api_fields" || in_domain(entry, name))
                    .map(move |entry| json!([scope, entry]))
            });
            data["fields"] = json!(entries.collect::<Vec<_>>());
        }
        _ => {}
    }
}
/// The items stored at a storage location, `None` when they are unknown.
fn stored_items<'a>(containers: &'a Map<String, Value>, path: &str) -> Option<Vec<&'a Value>> {
    let list = |items: &'a Value| items.as_array().map(|a| a.iter().collect());
    let role = |role: &str| containers.get(role).and_then(list);
    if let Some(items) = containers.get(path) {
        list(items)
    } else if let Some((r, _)) = LOCATIONS.iter().find(|(_, p)| *p == path) {
        role(r)
    } else if let Some(id) = path.strip_prefix(BACKPACK) {
        Some(
            containers
                .get("backpacks")
                .map(arr_ref)
                .unwrap_or(&[])
                .iter()
                .filter(|i| i["containerId"] == id)
                .collect(),
        )
    } else if path == LEGACY_WARDROBE {
        role("wardrobe")
    } else {
        None
    }
}
/// Completes the entries of a filled section's lists, as far as `data`
/// still holds them: items get their structured attributes, equipment its
/// description from the item `catalog`, and fields their description. With
/// `retrieved`, the completed entries are stamped with the snapshot time,
/// like the rest of a stored profile.
pub fn finish(name: &str, data: &mut Value, retrieved: Option<i64>, catalog: &Value) {
    for key in lists(name) {
        let Some(entries) = data.get_mut(*key).and_then(Value::as_array_mut) else {
            continue;
        };
        for entry in entries {
            if entry.is_array() {
                *entry = expand_field(&entry[1], entry[0].as_str().unwrap_or(""));
            } else {
                if name == "equipment" {
                    *entry = inv::describe_item(entry.take(), catalog);
                }
                inv::expand_item(entry);
            }
            if let Some(t) = retrieved {
                stamp(entry, t);
            }
        }
    }
}
