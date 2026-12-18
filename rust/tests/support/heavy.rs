//! Synthetic accounts the size of long-played ones: deterministic raw
//! profiles with stocked containers, and an item catalog.
#![allow(dead_code)]
use base64::{Engine, engine::general_purpose::STANDARD};
use blockcontext::upstream::DEMO_UUID;
use serde_json::{Map, Value, json};
use std::{collections::HashMap, io::Write};
/// Deterministic pseudo-random numbers, so payloads are not trivially
/// compressible and every run measures the same bytes.
pub struct Rng(pub u64);
impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    pub fn hex(&mut self, len: usize) -> String {
        (0..len)
            .map(|_| char::from_digit(self.below(16) as u32, 16).unwrap())
            .collect()
    }
}

const RARITIES: &[&str] = &["COMMON", "UNCOMMON", "RARE", "EPIC", "LEGENDARY", "MYTHIC"];
const CATEGORIES: &[&str] = &[
    "SWORD",
    "HELMET",
    "CHESTPLATE",
    "LEGGINGS",
    "BOOTS",
    "ACCESSORY",
    "PICKAXE",
    "DRILL",
    "BOW",
    "FISHING ROD",
    "NECKLACE",
    "CLOAK",
    "BELT",
    "GLOVES",
];
const STATS: &[&str] = &[
    "DAMAGE",
    "STRENGTH",
    "CRITICAL_DAMAGE",
    "CRITICAL_CHANCE",
    "HEALTH",
    "DEFENSE",
    "INTELLIGENCE",
    "SPEED",
    "MINING_SPEED",
    "MINING_FORTUNE",
];
const ENCHANTS: &[&str] = &[
    "sharpness",
    "critical",
    "ender_slayer",
    "giant_killer",
    "looting",
    "luck",
    "scavenger",
    "vampirism",
    "venomous",
    "protection",
    "growth",
    "rejuvenate",
    "efficiency",
    "fortune",
    "ultimate_wise",
    "ultimate_legion",
];

pub fn catalog_id(i: usize) -> String {
    format!(
        "{}_ITEM_{i}",
        CATEGORIES[i % CATEGORIES.len()].replace(' ', "_")
    )
}

/// A projected item catalog shaped like `Upstream::items`, about 5 MiB.
pub fn item_catalog(rng: &mut Rng) -> Value {
    let mut items = Map::new();
    for i in 0..5000 {
        let category = CATEGORIES[i % CATEGORIES.len()];
        let mut stats = Map::new();
        for s in STATS {
            if rng.below(2) == 0 {
                stats.insert(s.to_string(), json!(rng.below(400)));
            }
        }
        items.insert(catalog_id(i), json!({
            "material":"DIAMOND_SWORD","durability":rng.below(1500),"skin":{"value":STANDARD.encode(rng.hex(96)),"signature":rng.hex(64)},
            "name":format!("Catalog Item {i}"),"category":category,"tier":RARITIES[i % RARITIES.len()],
            "stats":stats,"npcSellPrice":rng.below(100000),"npc_sell_price":rng.below(100000),
            "requirements":[{"type":"SKILL","skill":"COMBAT","level":rng.below(50)},{"type":"DUNGEON_TIER","dungeon_type":"CATACOMBS","tier":rng.below(7)}],
            "gemstone_slots":[{"slot_type":"JASPER","costs":[{"type":"COINS","coins":250000},{"type":"ITEM","item_id":"FINE_JASPER_GEM","amount":20}]},{"slot_type":"COMBAT","costs":[{"type":"COINS","coins":250000}]}],
            "upgrade_costs":(0..5).map(|t|json!([{"type":"ESSENCE","essence_type":"WITHER","amount":100*(t+1)}])).collect::<Vec<_>>(),
            "salvages":[{"type":"ESSENCE","essence_type":"WITHER","amount":rng.below(300)}],
            "dungeon_item":rng.below(2)==0,"can_auction":true,"can_trade":true,"museum":rng.below(2)==0,
            "ability_damage_scaling":0.3,"description":format!("A catalog description number {i} with flavour text for the item."),
        }));
    }
    json!({"lastUpdated":1765000000000_i64,"items":items})
}

/// One item stack. Popular item types recur across containers, as gear sets,
/// accessories and materials do in real profiles; attributes and lore follow
/// the item type, while each piece of gear has its own UUID and timestamp.
pub fn nbt_item(rng: &mut Rng, catalog: usize) -> fastnbt::Value {
    use fastnbt::Value as N;
    let i = if rng.below(10) < 6 {
        rng.below(150) as usize
    } else {
        rng.below(catalog as u64) as usize
    };
    let mut kind = Rng(0x2545f4914f6cdd1d ^ (i as u64 + 1).wrapping_mul(0x9e3779b97f4a7c15));
    let rarity = RARITIES[i % RARITIES.len()];
    let gear = i % 3 != 0;
    let mut extra = HashMap::new();
    extra.insert("id".into(), N::String(catalog_id(i)));
    if gear {
        extra.insert(
            "uuid".into(),
            N::String(format!(
                "{}-{}-{}-{}-{}",
                rng.hex(8),
                rng.hex(4),
                rng.hex(4),
                rng.hex(4),
                rng.hex(12)
            )),
        );
        extra.insert(
            "timestamp".into(),
            N::Long(1600000000000 + rng.below(1 << 36) as i64),
        );
        let mut enchantments = HashMap::new();
        for e in ENCHANTS {
            if kind.below(3) == 0 {
                enchantments.insert(e.to_string(), N::Int(1 + kind.below(7) as i32));
            }
        }
        let mut gems = HashMap::new();
        gems.insert("JASPER_0".into(), N::String("PERFECT".into()));
        gems.insert("COMBAT_0".into(), N::String("FLAWLESS".into()));
        extra.insert("modifier".into(), N::String("fabled".into()));
        extra.insert("hot_potato_count".into(), N::Int(10 + rng.below(6) as i32));
        extra.insert("rarity_upgrades".into(), N::Int(1));
        extra.insert("upgrade_level".into(), N::Int(rng.below(6) as i32));
        extra.insert(
            "originTag".into(),
            N::String("CRAFTING_GRID_COLLECT".into()),
        );
        extra.insert("enchantments".into(), N::Compound(enchantments));
        extra.insert("gems".into(), N::Compound(gems));
        if rng.below(10) == 0 {
            extra.insert(
                "champion_combat_xp".into(),
                N::Double(rng.below(1 << 30) as f64 / 7.),
            );
        }
    }
    let mut lore = (0..if gear { 12 } else { 3 })
        .map(|l| {
            N::String(format!(
                "§7{}: §c+{}",
                [
                    "Damage",
                    "Strength",
                    "Crit Damage",
                    "Health",
                    "Defense",
                    "Speed"
                ][l % 6],
                kind.below(500)
            ))
        })
        .collect::<Vec<_>>();
    if gear {
        lore.push(N::String(format!(
            "§7Ability: Rend {}  §e§lRIGHT CLICK",
            kind.hex(6)
        )));
    }
    lore.push(N::String(format!(
        "§6§l{rarity} {}",
        CATEGORIES[i % CATEGORIES.len()]
    )));
    let mut display = HashMap::new();
    display.insert("Name".into(), N::String(format!("§6Fabled Item {i}")));
    display.insert("Lore".into(), N::List(lore));
    let mut tag = HashMap::new();
    tag.insert("display".into(), N::Compound(display));
    tag.insert("ExtraAttributes".into(), N::Compound(extra));
    let mut item = HashMap::new();
    item.insert("id".into(), N::Short(276));
    item.insert(
        "Count".into(),
        N::Byte(if gear { 1 } else { 1 + rng.below(64) as i8 }),
    );
    item.insert("Damage".into(), N::Short(0));
    item.insert("tag".into(), N::Compound(tag));
    N::Compound(item)
}

/// An encoded inventory container (`{"type":0,"data":base64(gzip(nbt))}`)
/// with `slots` slots of which `filled` hold items.
pub fn container(rng: &mut Rng, slots: usize, filled: usize, catalog: usize) -> Value {
    use fastnbt::Value as N;
    let list = (0..slots)
        .map(|s| {
            if s < filled {
                nbt_item(rng, catalog)
            } else {
                N::Compound(HashMap::new())
            }
        })
        .collect::<Vec<_>>();
    let mut root = HashMap::new();
    root.insert("i".to_string(), N::List(list));
    let bytes = fastnbt::to_bytes(&Sorted(&N::Compound(root))).unwrap();
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(&bytes).unwrap();
    json!({"type":0,"data":STANDARD.encode(gz.finish().unwrap())})
}

/// Serializes NBT with compound keys in sorted order, so payloads do not
/// depend on `HashMap` iteration order.
struct Sorted<'a>(&'a fastnbt::Value);
impl serde::Serialize for Sorted<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        match self.0 {
            fastnbt::Value::Compound(map) => {
                let mut keys = map.keys().collect::<Vec<_>>();
                keys.sort();
                let mut out = s.serialize_map(Some(keys.len()))?;
                for k in keys {
                    out.serialize_entry(k, &Sorted(&map[k]))?;
                }
                out.end()
            }
            fastnbt::Value::List(list) => s.collect_seq(list.iter().map(Sorted)),
            other => other.serialize(s),
        }
    }
}

/// One long-played profile's raw API data, already projected to the owner's
/// membership as `Upstream::profiles` returns it. At `fill` 1 every storage
/// is nearly full and the member reports over 12,000 game fields; smaller
/// fills scale item and field counts down.
pub fn heavy_profile(rng: &mut Rng, index: usize, catalog: usize, fill: f64) -> Value {
    let k = |n: usize| (n as f64 * fill).ceil() as usize;
    let mut backpacks = Map::new();
    let mut icons = Map::new();
    for b in 0..k(18) {
        backpacks.insert(b.to_string(), container(rng, 45, k(40), catalog));
        icons.insert(b.to_string(), container(rng, 1, 1, catalog));
    }
    let collection = (0..k(320))
        .map(|c| (format!("COLLECTION_{c}"), json!(rng.below(5_000_000))))
        .collect::<Map<_, _>>();
    let kills = (0..k(700))
        .map(|c| {
            (
                format!("mob_{c}_{}", rng.below(600)),
                json!(rng.below(50000)),
            )
        })
        .collect::<Map<_, _>>();
    let objectives = (0..k(700))
        .map(|c| {
            (
                format!("objective_{c}"),
                json!({"status":"COMPLETE","progress":rng.below(100),"completed_at":1600000000000_u64+rng.below(1<<36)}),
            )
        })
        .collect::<Map<_, _>>();
    let quests = (0..k(400))
        .map(|c| {
            (
                format!("quest_{c}"),
                json!({"status":"COMPLETE","activated_at":1600000000000_u64+rng.below(1<<36),"completed_at":1600000000000_u64+rng.below(1<<36)}),
            )
        })
        .collect::<Map<_, _>>();
    let stats = (0..k(2500))
        .map(|c| (format!("stat_{c}"), json!(rng.below(1 << 40) as f64 / 3.)))
        .collect::<Map<_, _>>();
    let pets = (0..k(350))
        .map(|p| {
            json!({"uuid":null,"type":(["ENDER_DRAGON","GOLDEN_DRAGON","BEE","ELEPHANT","GRIFFIN"][p%5]),"exp":rng.below(1<<32) as f64,"active":p==0,"tier":RARITIES[p%RARITIES.len()],"heldItem":"PET_ITEM_TEXTBOOK","candyUsed":0,"skin":null})
        })
        .collect::<Vec<_>>();
    let sacks = (0..k(600))
        .map(|s| (format!("SACK_ITEM_{s}"), json!(rng.below(100000))))
        .collect::<Map<_, _>>();
    let nodes = (0..k(120))
        .map(|n| (format!("node_{n}"), json!(rng.below(50))))
        .collect::<Map<_, _>>();
    let member = json!({
        "leveling":{"experience":40000+rng.below(10000),"completions":objectives.clone()},
        "player_data":{"experience":{"SKILL_COMBAT":5.5e7,"SKILL_MINING":5.5e7,"SKILL_FARMING":5.5e7},"crafted_generators":(0..k(600)).map(|g|format!("GENERATOR_{g}")).collect::<Vec<_>>(),"bits":12000,"fame":100},
        "currencies":{"coin_purse":rng.below(1<<34) as f64/7.,"motes_purse":rng.below(100000),"essence":{"WITHER":{"current":rng.below(100000)},"DRAGON":{"current":rng.below(100000)}}},
        "profile":{"bank_account":rng.below(1<<30)},
        "fairy_soul":{"total_collected":247},
        "collection":collection,
        "bestiary":{"kills":kills,"deaths":(0..k(300)).map(|c|(format!("mob_{c}"),json!(rng.below(500)))).collect::<Map<_,_>>(),"milestone":{"last_claimed_milestone":31}},
        "objectives":objectives,
        "quests":{"quest_data":quests},
        "player_stats":stats,
        "mining_core":{"nodes":nodes,"powder_mithril":rng.below(1<<24),"powder_gemstone":rng.below(1<<24)},
        "pets_data":{"pets":pets,"autopet":{"rules_limit":12}},
        "slayer":{"slayer_bosses":{"zombie":{"xp":1000000},"spider":{"xp":1000000},"wolf":{"xp":1000000},"enderman":{"xp":1000000}}},
        "accessory_bag_storage":{"selected_power":"silky","highest_magical_power":1300,"unlocked_powers":["silky","bloody","sighted"],"tuning":{"slot_0":{"health":20,"strength":40}}},
        "inventory":{
            "inv_contents":container(rng,36,k(34),catalog),
            "inv_armor":container(rng,4,4,catalog),
            "equipment_contents":container(rng,4,4,catalog),
            "ender_chest_contents":container(rng,405,k(380),catalog),
            "personal_vault_contents":container(rng,27,k(25),catalog),
            "wardrobe_contents":container(rng,72,k(64),catalog),
            "bag_contents":{"talisman_bag":container(rng,135,k(120),catalog),"potion_bag":container(rng,45,k(30),catalog),"fishing_bag":container(rng,45,k(30),catalog),"quiver":container(rng,45,k(20),catalog),"sacks_bag":container(rng,45,k(20),catalog)},
            "backpack_contents":backpacks,
            "backpack_icons":icons,
            "sacks_counts":sacks,
        },
    });
    json!({"profile_id":format!("{:032x}",0xabc0_u128+index as u128),"cute_name":(NAMES[index]),"selected":index==0,"game_mode":null,
        "banking":{"balance":rng.below(1<<32),"transactions":(0..100).map(|t|json!({"amount":rng.below(1<<24),"timestamp":1600000000000_u64+t,"action":"DEPOSIT","initiator_name":"someone"})).collect::<Vec<_>>()},
        "community_upgrades":{"currently_upgrading":null,"upgrade_states":(0..40).map(|u|json!({"upgrade":"island_size","tier":u,"started_ms":1600000000000_u64+u})).collect::<Vec<_>>()},
        "members":{DEMO_UUID:member}})
}

pub const NAMES: &[&str] = &[
    "Apple",
    "Banana",
    "Blueberry",
    "Coconut",
    "Cucumber",
    "Grapes",
    "Kiwi",
    "Lemon",
];
