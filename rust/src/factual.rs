use crate::types::*;
use regex::Regex;
use serde_json::{Value, json};
use std::sync::LazyLock;
pub static ROOTS: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../fixtures/contracts/domain-roots.json")).unwrap()
});
pub static REQUIREMENTS: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../fixtures/contracts/requirements.json")).unwrap()
});
pub static DEFINITIONS: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!(
        "../../fixtures/domain/systems-definitions.json"
    ))
    .unwrap()
});
pub static TREE_RULES: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../fixtures/domain/skill-trees.json")).unwrap()
});
static PRIVATE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|_)(?:private|uuid|uniqueid|player_id|player_uuid|email|ip|token|secret|password|session|sessions|chat|messages|social_media|coop_invitation|deletion_notice|last_login|last_logout|first_login|first_join|participants|teammates|started_by|claimed_by|who_started|initiator|initiator_name|owner|owners|donator|originator)(?:$|_)").unwrap()
});
fn private(k: &str, v: &Value) -> bool {
    // This exact bestiary mob ID names a dungeon Secret Bat, not a credential.
    // Accept only a nonnegative safe integer; similarly named keys and text
    // values must still pass through the private-field filter.
    if k == "dungeon_secret_bat_1"
        && n(v).is_some_and(|v| v >= 0. && v.fract() == 0. && v <= 9007199254740991.)
    {
        return false;
    }
    !(n(v).is_some() && ["secret_count", "secrets_found", "token_count"].contains(&k))
        && PRIVATE.is_match(k)
}
pub fn stamp(v: &mut Value, t: i64) {
    match v {
        Value::Object(o) => {
            for (k, v) in o {
                if k == "observedAt" && v == "see_response_metadata.retrievedAt" {
                    *v = json!(iso(t));
                } else {
                    stamp(v, t);
                }
            }
        }
        Value::Array(a) => {
            for v in a {
                stamp(v, t)
            }
        }
        _ => {}
    }
}
/// Domain roots in fixture order, as `(root, domain)`.
static DOMAIN_ROOTS: LazyLock<Vec<(&'static str, &'static str)>> = LazyLock::new(|| {
    ROOTS
        .as_object()
        .unwrap()
        .iter()
        .flat_map(|(domain, roots)| {
            roots
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|r| Some((r.as_str()?, domain.as_str())))
        })
        .collect()
});
pub fn domain(path: &str) -> String {
    domain_of(path).into()
}
/// The domain whose longest root contains `path`.
fn domain_of(path: &str) -> &'static str {
    let p = path.strip_prefix("member.").unwrap_or(path);
    let mut best = (0, "other_game_systems");
    for &(r, domain) in DOMAIN_ROOTS.iter() {
        if r.len() > best.0
            && p.strip_prefix(r)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
        {
            best = (r.len(), domain);
        }
    }
    best.1
}
static UNITS: LazyLock<[(Regex, &'static str); 5]> = LazyLock::new(|| {
    [
        (r"(?:^|\.)enchantments\.[a-z0-9_]+$", "enchantment level"),
        (
            r"(?:coin_purse|bank_account|\.balance|\.amount_coins|coins_paid)$",
            "SkyBlock coins",
        ),
        (r"(?:experience|\.xp|_xp|\.exp)$", "XP"),
        (
            r"(?:powder_(?:mithril|gemstone|glacite)(?:_total)?|powder_spent_(?:mithril|gemstone|glacite))$",
            "powder",
        ),
        (r"(?:\.collection\.[A-Z0-9_:]+|\.amount_owned)$", "items"),
    ]
    .map(|(pattern, unit)| (Regex::new(pattern).unwrap(), unit))
});
pub fn unit(path: &str) -> Option<&'static str> {
    UNITS
        .iter()
        .find(|(pattern, _)| pattern.is_match(path))
        .map(|(_, unit)| *unit)
        .or_else(|| (path.ends_with(".current") && path.contains(".essence.")).then_some("essence"))
}
pub fn project_own(v: &Value, depth: usize) -> Result<Value> {
    if depth > 32 {
        return Err(AppError::new(
            "UPSTREAM_INVALID",
            "Game projection exceeds supported nesting depth.",
        ));
    }
    Ok(match v {
        Value::String(s) if uuid(s).is_some() || s.contains('@') => Value::Null,
        Value::Array(a) => Value::Array(
            a.iter()
                .map(|v| project_own(v, depth + 1))
                .collect::<Result<_>>()?,
        ),
        Value::Object(o) => Value::Object(
            o.iter()
                .filter(|(k, v)| {
                    !private(k, v) && uuid(k).is_none() && re("^[A-Za-z0-9_: .+-]{1,96}$", k)
                })
                .map(|(k, v)| Ok((k.clone(), project_own(v, depth + 1)?)))
                .collect::<Result<_>>()?,
        ),
        _ => v.clone(),
    })
}
static KEY: LazyLock<Regex> = LazyLock::new(|| Regex::new("^[A-Za-z0-9_: .+-]{1,96}$").unwrap());
static ADDRESS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d{1,3}(?:\.\d{1,3}){3}$").unwrap());
static ENCODED: LazyLock<Regex> = LazyLock::new(|| Regex::new("^[A-Za-z0-9+/]+=*$").unwrap());
static SECRET: LazyLock<Regex> =
    LazyLock::new(|| Regex::new("(?:Bearer |sk-[A-Za-z0-9]|-----BEGIN)").unwrap());
/// The game fields of a value, as [`map_fields`] reports them, before each
/// field is described.
///
/// Its compact form, which snapshots store, is the reported object with each
/// field written as `[path, value]`, or as `[path]` for an encoded inventory;
/// [`FieldMap::expand`] restores the reported object. Every other part of a
/// field's description follows from its path, value and scope.
pub struct FieldMap {
    /// Each field's path and value; `None` marks an encoded inventory.
    fields: Vec<(String, Option<Value>)>,
    coverage: Value,
}
impl FieldMap {
    pub fn walk(v: &Value, prefix: &str, max: usize) -> Self {
        let _span = crate::diagnostics::current_span("field_map");
        struct Walker {
            fields: Vec<(String, Option<Value>)>,
            omissions: Vec<Value>,
            nodes: usize,
            leaves: usize,
            truncated: bool,
            max: usize,
        }
        impl Walker {
            fn omit(&mut self, path: &str, why: &str) {
                if self.omissions.len() < 128 {
                    self.omissions.push(json!({"path":path,"reasonCode":why}))
                }
            }
            fn record(&mut self, path: &str, v: Option<Value>) {
                if self.fields.len() >= self.max {
                    self.truncated = true;
                    return;
                }
                self.fields.push((path.to_owned(), v));
            }
            fn visit(&mut self, v: &Value, path: &str, depth: usize) {
                self.nodes += 1;
                if self.nodes > 100000 || depth > 20 {
                    self.truncated = true;
                    self.omit(path, "projection_budget");
                    return;
                }
                let key = path.rsplit('.').next().unwrap_or("");
                if private(key, v) || uuid(key).is_some() || ADDRESS.is_match(key) {
                    self.omit(path, "identity_or_non_game_private_field");
                    return;
                }
                if v.is_object() && v["data"].as_str().is_some_and(|s| ENCODED.is_match(s)) {
                    if self.fields.len() < self.max {
                        self.leaves += 1;
                        self.record(path, None);
                    } else {
                        self.truncated = true
                    }
                    return;
                }
                if v.is_object() || v.is_array() {
                    let entries: Vec<(String, &Value)> = match v {
                        Value::Object(o) => o.iter().map(|(k, v)| (k.clone(), v)).collect(),
                        Value::Array(a) => a
                            .iter()
                            .enumerate()
                            .map(|(i, v)| (i.to_string(), v))
                            .collect(),
                        _ => vec![],
                    };
                    if entries.is_empty() {
                        self.leaves += 1;
                        self.record(path, Some(v.clone()));
                    }
                    for (k, v) in entries {
                        if KEY.is_match(&k) {
                            self.visit(v, &format!("{path}.{k}"), depth + 1)
                        } else {
                            self.omit(&format!("{path}.[invalid_key]"), "invalid_key")
                        }
                    }
                    return;
                }
                self.leaves += 1;
                if self.fields.len() >= self.max {
                    self.truncated = true;
                    return;
                }
                if let Value::String(s) = v
                    && (uuid(s).is_some()
                        || s.contains('@')
                        || s.chars().count() > 512
                        || SECRET.is_match(s))
                {
                    self.omit(path, "identity_private_or_unbounded_text");
                    return;
                }
                let value = if v.is_string() {
                    json!(text(v, 512))
                } else {
                    v.clone()
                };
                self.record(path, Some(value));
            }
        }
        let mut w = Walker {
            fields: vec![],
            omissions: vec![],
            nodes: 0,
            leaves: 0,
            truncated: false,
            max,
        };
        w.visit(v, prefix, 0);
        let coverage = json!({"returned":w.fields.len(),"visitedLeafFields":w.leaves,"omissions":w.omissions,"omissionsLimited":w.omissions.len()==128,"truncated":w.truncated,"completeGameFieldEnumeration":!w.truncated,"privateIdentitiesExcluded":true,"encodedInventoriesExported":false,"allSemanticsVerified":false});
        Self {
            fields: w.fields,
            coverage,
        }
    }
    /// The reported object: every field described within `scope`.
    pub fn report(&self, scope: &str) -> Value {
        json!({"fields":self.fields.iter().map(|(path,value)|describe_field(path,value.as_ref(),scope)).collect::<Vec<_>>(),"coverage":self.coverage})
    }
    /// The compact form of the reported object.
    pub fn compact(self) -> Value {
        let fields = self
            .fields
            .into_iter()
            .map(|(path, value)| match value {
                Some(value) => json!([path, value]),
                None => json!([path]),
            })
            .collect::<Vec<_>>();
        json!({"fields":fields,"coverage":self.coverage})
    }
    /// The reported object of a compact one, with every field described
    /// within `scope`. Fields that are already described stay unchanged.
    pub fn expand(compact: &Value, scope: &str) -> Value {
        let mut out = compact.clone();
        if let Some(fields) = out["fields"].as_array_mut() {
            for field in fields {
                if field.is_array() {
                    *field = expand_field(field, scope);
                }
            }
        }
        out
    }
}
/// The described field of a compact field entry.
pub fn expand_field(entry: &Value, scope: &str) -> Value {
    describe_field(entry[0].as_str().unwrap_or(""), entry.get(1), scope)
}
/// The domain a compact field entry belongs to.
pub fn field_domain(entry: &Value) -> &'static str {
    domain_of(entry[0].as_str().unwrap_or(""))
}
fn describe_field(path: &str, value: Option<&Value>, scope: &str) -> Value {
    let record = |v: &Value, extra: Value| {
        merge(
            json!({"path":path,"status":if v.is_null(){"unknown"}else{"known"},"value":v,"domain":domain_of(path),"scope":scope,"unit":unit(path),"observedAt":"see_response_metadata.retrievedAt","gameUpdatedAt":null}),
            extra,
        )
    };
    match value {
        None => record(
            &Value::Null,
            json!({"status":"partial","valueType":"encoded_inventory","unit":null,"meaning":"Encoded item container; see storage.items and decoded equipment locations.","reasonCode":"encoded_inventory_not_exported"}),
        ),
        Some(v) if v.is_object() || v.is_array() => record(
            v,
            json!({"valueType":if v.is_array(){"array"}else{"object"},"unit":null,"meaning":"Explicit empty game field; not inferred from absence."}),
        ),
        Some(v) => {
            let u = unit(path);
            let kind = match v {
                Value::Null => "null",
                Value::Bool(_) => "boolean",
                Value::Number(_) => "number",
                _ => "string",
            };
            record(
                v,
                json!({"valueType":kind,"meaning":u.map(|u|format!("Reported {u} value.")).unwrap_or_else(||"Reported game field; exact unit or game semantics are not inferred.".into()),"semanticStatus":if u.is_some(){"unit_mapped"}else{"reported_field_semantics_unverified"},"reasonCode":if v.is_null(){json!("api_returned_null")}else{Value::Null}}),
            )
        }
    }
}
pub fn map_fields(v: &Value, prefix: &str, scope: &str, max: usize) -> Value {
    FieldMap::walk(v, prefix, max).report(scope)
}
pub fn game_evidence(v: &Value) -> Value {
    fn visit(v: &Value, depth: usize, budget: &mut i32, truncated: &mut bool) -> Value {
        *budget -= 1;
        if *budget < 0 || depth > 10 {
            *truncated = true;
            return Value::Null;
        }
        match v {
            Value::String(s) => {
                if s.chars().count() > 128 {
                    *truncated = true
                }
                if uuid(s).is_some() {
                    Value::Null
                } else {
                    json!(text(v, 128))
                }
            }
            Value::Array(a) => {
                if a.len() > 2048 {
                    *truncated = true
                }
                json!(
                    a.iter()
                        .take(2048)
                        .map(|v| visit(v, depth + 1, budget, truncated))
                        .collect::<Vec<_>>()
                )
            }
            Value::Object(o) => {
                if o.len() > 2048 {
                    *truncated = true
                }
                Value::Object(o.iter().take(2048).filter(|(k,_)|re(r"^[A-Za-z0-9_: .-]{1,96}$",k)&&!re(r"(?i)^(?:uuid|player_uuid|player_id|display_name|teammates|participants|members|session|sessions|last_login|last_logout|first_join|chat|messages|data|email|token|access_token|started_by|claimed_by|who_started)$",k)&&uuid(k).is_none()).map(|(k,v)|(k.clone(),visit(v,depth+1,budget,truncated))).collect())
            }
            _ => v.clone(),
        }
    }
    let mut budget = 2048;
    let mut truncated = false;
    let value = visit(v, 0, &mut budget, &mut truncated);
    json!({"value":value,"truncated":truncated})
}
pub fn field(v: Value, source: &str, unit: Option<&str>, scope: &str) -> Value {
    json!({"status":if v.is_null(){"unknown"}else{"known"},"value":v,"unit":unit,"scope":scope,"source":source,"reasonCode":if v.is_null(){json!("not_exposed_or_not_verified")}else{Value::Null},"observedAt":"see_response_metadata.retrievedAt","gameUpdatedAt":null})
}
pub fn evidence(v: &Value, path: &str) -> Value {
    let e = game_evidence(v);
    let mut f = field(
        e["value"].clone(),
        path,
        None,
        if path.starts_with("profile.") {
            "shared_profile"
        } else {
            "member"
        },
    );
    if e["truncated"] == true {
        f["reasonCode"] = json!("evidence_projection_truncated");
        if !e["value"].is_null() {
            f["status"] = json!("partial")
        }
    }
    merge(
        f,
        json!({"truncated":e["truncated"],"interpretation":"Reported game fields; missing values are not zero, and undocumented counters and timestamps are not inferred to be current completions or unlocks."}),
    )
}
