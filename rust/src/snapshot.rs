//! Storage layout for profile snapshots.
//!
//! An account's profiles are prepared once, at retrieval, so cached reads
//! never call the API or depend on reference catalogs that changed since.
//! Normalized sections are verbose by design: every decoded item carries its
//! structured attributes and catalog definition, several sections list the
//! same items and reported fields again, and the storage ledger repeats every
//! item. Storing all of an account's profiles (up to eight) normalized, as
//! one document, outgrows the snapshot store for established players, even
//! though a query reads a single profile and usually a single section.
//!
//! A snapshot is stored in the compact form of [`normalize::Profile`]
//! instead, as an index value and named parts beside it (see
//! [`crate::cache::Entry`]):
//!
//! - the index: each profile's identity and its sections' statuses and
//!   reason codes, and the number of its reported fields in each domain;
//! - `p{i}/s/{section}`: each section with its derived lists left `null`;
//! - `p{i}/c/{container}`: each decoded container, once, with compact items;
//! - `p{i}/fields`: the compact reported field map;
//! - `p{i}/catalog`: the item catalog definitions its items refer to;
//! - `p{i}/overview`: the overview summaries of equipment and accessories.
//!
//! A query reads only the parts its sections need from the selected profile,
//! restores their lists with [`normalize::fill`] and completes the entries it
//! returns with [`normalize::finish`], so responses equal the normalized
//! profile exactly, whatever the storage layout.

use crate::{
    cache::{Cache, Entry},
    factual::{field_domain, stamp},
    normalize::{self, Profile},
    service::{accessories_summary, equipment_summary},
    types::*,
};
use serde_json::{Map, Value, json};
use std::collections::{BTreeSet, HashMap};

/// Layout marker stored in every snapshot index.
pub const LAYOUT: &str = "profile_parts_v1";

/// Cache key of an owner's profile snapshot.
///
/// The key differs from those of earlier layouts, so a snapshot stored by an
/// earlier version is never read: it is a miss, and expires on its own.
pub fn cache_key(namespace: &str, owner: &str) -> String {
    format!("v13:{namespace}:profile-parts:{owner}")
}

/// Prepares the stored form of an owner's raw `profiles`, retrieved at
/// `retrieved`, from the reference catalogs they are normalized with.
pub fn build(
    profiles: &[Value],
    owner: &str,
    skills: &Value,
    items: &Value,
    metadata: &Value,
    collections: &Value,
    retrieved: i64,
) -> Result<Entry> {
    let mut index = vec![];
    let mut parts = vec![];
    for (i, raw) in profiles.iter().enumerate() {
        let profile = normalize::prepare(raw, owner, skills, items, metadata, collections)?;
        let (entry, profile_parts) = store_profile(i, profile, items, retrieved);
        index.push(entry);
        parts.extend(profile_parts);
    }
    Ok(Entry {
        value: json!({"layout":LAYOUT,"retrievedAt":retrieved,"profiles":index}),
        parts,
    })
}

/// The index entry and parts of the `i`th profile.
fn store_profile(
    i: usize,
    profile: Profile,
    items: &Value,
    retrieved: i64,
) -> (Value, Vec<(String, Value)>) {
    let Profile {
        identity,
        mut sections,
        containers,
        fields,
    } = profile;
    for section in sections.values_mut() {
        stamp(section, retrieved);
    }
    let mut parts = vec![];
    // Catalog definitions of the items whose descriptions sections list.
    let mut ids = BTreeSet::new();
    for name in ["equipment", "accessories"] {
        for role in normalize::needs(name).containers.unwrap_or(&[]) {
            for item in containers
                .get(*role)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(id) = item["id"].as_str() {
                    ids.insert(id);
                }
            }
        }
    }
    let definitions = ids
        .into_iter()
        .filter_map(|id| items["items"].get(id).map(|d| (id.to_owned(), d.clone())))
        .collect::<Map<_, _>>();
    let catalog = json!({"items":definitions});
    let overview = overview_part(&sections, &containers, &catalog, retrieved);
    let mut statuses = Map::new();
    for (name, section) in &sections {
        let mut status = json!({"status":section["status"]});
        if let Some(code) = section["data"]["reasonCode"].as_str() {
            status["reasonCode"] = json!(code);
        }
        statuses.insert(name.clone(), status);
    }
    let mut domains = Map::new();
    for entry in fields.values().filter_map(Value::as_array).flatten() {
        let count = domains.entry(field_domain(entry)).or_insert(json!(0));
        *count = json!(count.as_u64().unwrap_or(0) + 1);
    }
    let entry = merge(
        identity,
        json!({"sections":statuses,"fieldDomains":domains}),
    );
    parts.push((format!("p{i}/overview"), overview));
    parts.push((format!("p{i}/catalog"), catalog));
    parts.push((format!("p{i}/fields"), Value::Object(fields)));
    for (name, container) in containers {
        parts.push((format!("p{i}/c/{name}"), container));
    }
    for (name, section) in sections {
        parts.push((format!("p{i}/s/{name}"), section));
    }
    let parts = parts
        .into_iter()
        .map(|(name, value)| (name, seal(value)))
        .collect();
    (entry, parts)
}

/// The stored form of a part: `[value, exact]`, where `exact` lists the
/// JSON pointer and bits of each float in `value` that reading its JSON
/// text would not restore exactly, so parts read back bit for bit.
fn seal(value: Value) -> Value {
    fn visit(v: &Value, path: &mut Vec<String>, exact: &mut Vec<Value>) {
        match v {
            Value::Number(n) if n.is_f64() => {
                let f = n.as_f64().unwrap_or_default();
                let read = serde_json::to_string(n)
                    .ok()
                    .and_then(|text| serde_json::from_str::<f64>(&text).ok());
                if read.map(f64::to_bits) != Some(f.to_bits()) {
                    exact.push(json!([path.concat(), f.to_bits()]));
                }
            }
            Value::Array(a) => {
                for (i, v) in a.iter().enumerate() {
                    path.push(format!("/{i}"));
                    visit(v, path, exact);
                    path.pop();
                }
            }
            Value::Object(o) => {
                for (k, v) in o {
                    path.push(format!("/{}", k.replace('~', "~0").replace('/', "~1")));
                    visit(v, path, exact);
                    path.pop();
                }
            }
            _ => {}
        }
    }
    let mut exact = vec![];
    visit(&value, &mut vec![], &mut exact);
    json!([value, exact])
}

/// The value of a stored part.
fn open(stored: Value) -> Result<Value> {
    let Value::Array(mut stored) = stored else {
        return Err(unreadable());
    };
    let (Some(Value::Array(exact)), Some(mut value), None) =
        (stored.pop(), stored.pop(), stored.pop())
    else {
        return Err(unreadable());
    };
    for float in exact {
        let (Some(pointer), Some(bits)) = (float[0].as_str(), float[1].as_u64()) else {
            return Err(unreadable());
        };
        match (
            value.pointer_mut(pointer),
            serde_json::Number::from_f64(f64::from_bits(bits)),
        ) {
            (Some(target @ Value::Number(_)), Some(n)) => *target = Value::Number(n),
            _ => return Err(unreadable()),
        }
    }
    Ok(value)
}

/// The equipment and accessories summaries of the overview, which list few
/// of the items of these sections and count the rest.
fn overview_part(
    sections: &Map<String, Value>,
    containers: &Map<String, Value>,
    catalog: &Value,
    retrieved: i64,
) -> Value {
    let empty = Map::new();
    let container = |role: &str| containers.get(role).unwrap_or(&Value::Null);
    let mut equipment = sections["equipment"].clone();
    for key in ["armor", "equipment"] {
        equipment["data"][key] = container(key)
            .as_array()
            .map(|a| Value::Array(a.iter().take(8).cloned().collect()))
            .unwrap_or(Value::Null);
    }
    normalize::finish(
        "equipment",
        &mut equipment["data"],
        Some(retrieved),
        catalog,
    );
    let length = |key: &str| {
        normalize::EQUIPMENT_LISTS
            .iter()
            .find(|(list, _)| *list == key)
            .and_then(|(_, role)| container(role).as_array().map(Vec::len))
    };
    let mut accessories = sections["accessories"].clone();
    normalize::fill("accessories", &mut accessories, containers, &empty, catalog);
    json!({"equipment":equipment_summary(&equipment, length),"accessories":accessories_summary(&accessories)})
}

/// The profiles of a snapshot index.
pub fn profiles(index: &Value) -> Result<&[Value]> {
    if index["layout"] != LAYOUT {
        return Err(unreadable());
    }
    index["profiles"]
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(unreadable)
}

fn unreadable() -> AppError {
    AppError::new("CACHE_INVALID", "The cached snapshot could not be read.")
}

/// Reads parts of one stored snapshot.
pub struct Snapshot<'a> {
    pub cache: &'a Cache,
    pub key: &'a str,
    pub fetched_at: i64,
}
/// Sections of one profile read from a snapshot, the item catalog
/// [`normalize::finish`] completes them with, and other parts asked for.
pub struct Read {
    pub sections: Map<String, Value>,
    pub catalog: Value,
    pub parts: HashMap<String, Value>,
}
impl Snapshot<'_> {
    /// The named `sections` of the `i`th profile, their lists restored with
    /// compact entries, the `shells` of others, their lists left `null`,
    /// and its other `parts`, such as `overview`, in one consistent read.
    /// Every section must be stored; other parts may be absent.
    pub fn read(
        &self,
        i: usize,
        sections: &[&str],
        shells: &[&str],
        parts: &[&str],
    ) -> Result<Read> {
        let mut selectors = shells
            .iter()
            .map(|name| format!("p{i}/s/{name}"))
            .collect::<Vec<_>>();
        let (mut containers, mut fields, mut catalog) = (false, false, false);
        for name in sections {
            selectors.push(format!("p{i}/s/{name}"));
            let needs = normalize::needs(name);
            match needs.containers {
                None => containers = true,
                Some(roles) => selectors.extend(roles.iter().map(|role| format!("p{i}/c/{role}"))),
            }
            fields |= needs.fields;
            catalog |= needs.catalog;
        }
        if containers {
            selectors.push(format!("p{i}/c/"));
        }
        if fields {
            selectors.push(format!("p{i}/fields"));
        }
        if catalog {
            selectors.push(format!("p{i}/catalog"));
        }
        selectors.extend(parts.iter().map(|part| format!("p{i}/{part}")));
        selectors.sort();
        selectors.dedup();
        let prefix = format!("p{i}/");
        let mut read = Read {
            sections: Map::new(),
            catalog: Value::Null,
            parts: HashMap::new(),
        };
        let mut stored = Map::new();
        for (name, value) in self.cache.parts(self.key, self.fetched_at, &selectors)? {
            let name = name.strip_prefix(&prefix).ok_or_else(unreadable)?;
            let value = open(value)?;
            if let Some(container) = name.strip_prefix("c/") {
                stored.insert(container.to_owned(), value);
            } else if let Some(section) = name.strip_prefix("s/") {
                read.sections.insert(section.to_owned(), value);
            } else {
                read.parts.insert(name.to_owned(), value);
            }
        }
        // Every part of a snapshot is stored with its sections.
        let fields = match read.parts.remove("fields") {
            Some(Value::Object(fields)) => fields,
            None if !fields => Map::new(),
            _ => return Err(unreadable()),
        };
        read.catalog = match read.parts.remove("catalog") {
            Some(catalog) => catalog,
            None if !catalog => Value::Null,
            None => return Err(unreadable()),
        };
        for name in shells {
            read.sections.get(*name).ok_or_else(unreadable)?;
        }
        for name in sections {
            let section = read.sections.get_mut(*name).ok_or_else(unreadable)?;
            normalize::fill(name, section, &stored, &fields, &read.catalog);
        }
        Ok(read)
    }
    /// The `i`th profile's section `name`, complete, as normalized.
    pub fn section(&self, i: usize, name: &str, retrieved: i64) -> Result<Value> {
        let mut read = self.read(i, &[name], &[], &[])?;
        let mut section = read.sections.remove(name).ok_or_else(unreadable)?;
        normalize::finish(name, &mut section["data"], Some(retrieved), &read.catalog);
        Ok(section)
    }
}
