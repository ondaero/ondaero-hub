// SPDX-License-Identifier: GPL-3.0-or-later
//! Single-writer personal routines. Never use shared mesh, team feeds, tokens or shared settings.
use crate::{
    db::{Db, Result},
    hub::{Hub, State},
    py::Object,
    store::{Device, now_ms},
};
use serde_json::{Value, json};

const TTL: i64 = 15 * 60_000;
use crate::hub::{Mesh, mesh_get, mesh_put};
const KEY: &str = "routine:v1";

fn allowed(d: &Device, user: &str) -> bool {
    !user.is_empty() && d.user_id == user && d.is_owner() && matches!(d.kind.as_str(), "windows" | "gnome" | "web")
}
fn selected(st: &State, route: &Value, d: &Device) -> bool {
    allowed(d, &d.user_id)
        && route["peers"].as_array().is_some_and(|a| a.contains(&json!(d.id)))
        && route["phone"]
            .as_str()
            .and_then(|p| st.devices.get(p))
            .is_some_and(|p| p.user_id == d.user_id && p.is_owner() && p.kind == "phone")
}
fn snapshot(route: &Value, now: i64) -> Value {
    if route["until"].as_i64().unwrap_or(0) > now {
        route["state"].clone()
    } else {
        Value::Null
    }
}
fn fresh(e: &Value, now: i64) -> bool {
    e["at"].as_i64().is_some_and(|at| at <= now && now - at < TTL)
}

pub async fn read(db: &mut Db, d: &Device) -> Result<Value> {
    if !d.is_owner() || d.user_id.is_empty() {
        return Ok(Value::Null);
    }
    mesh_get(db, &Mesh::Person(d.user_id.clone()), KEY).await
}

pub fn welcome(st: &State, id: &str, route: &Value) -> Value {
    let Some(d) = st.devices.get(id) else {
        return Value::Null;
    };
    if !d.is_owner() || d.user_id.is_empty() {
        return Value::Null;
    }
    if d.kind == "phone" {
        let peers: Vec<_> = st
            .devices
            .values()
            .filter(|p| allowed(p, &d.user_id))
            .map(|p| &p.id)
            .collect();
        let busy = route["phone"]
            .as_str()
            .is_some_and(|p| p != id && st.devices.contains_key(p));
        return json!({"peers":peers,"busy":busy,"active":route["phone"]==id});
    }
    if selected(st, route, d) {
        snapshot(route, now_ms())
    } else {
        Value::Null
    }
}

// Keep the read, authorisation, update and notification in order with
// the other requests of this person. Never hold the state lock across I/O.
pub async fn handle(hub: &Hub, db: &mut Db, d: &Device, m: &Object) -> Result<bool> {
    if !d.is_owner() || d.user_id.is_empty() {
        return Ok(false);
    }
    let _turn = hub.turn(&format!("routine:{}", d.user_id)).await;
    let previous = read(db, d).await?;
    let Some((route, event)) = transition(hub, &hub.lock(), d, m, previous.clone()) else {
        return Ok(false);
    };
    mesh_put(db, &Mesh::Person(d.user_id.clone()), KEY, &route).await?;
    let st = &hub.lock();
    if let Some(event) = event {
        if let Some(phone) = route["phone"].as_str()
            && let Some(from) = st.devices.get(&d.id)
            && selected(st, &route, from)
        {
            hub.send_device(st, phone, &event);
        }
    } else {
        for p in st.devices.values().filter(|p| allowed(p, &d.user_id)) {
            if selected(st, &route, p) {
                hub.send_device(st, &p.id, &json!({"t":"routine","state":route["state"]}));
            } else if selected(st, &previous, p) {
                hub.send_device(st, &p.id, &json!({"t":"routine","state":null}));
            }
        }
        if m.get("pull") == Some(&Value::Bool(true)) {
            for e in route["events"].as_array().into_iter().flatten() {
                hub.send_device(st, &d.id, e)
            }
        }
    }
    Ok(true)
}

fn transition(hub: &Hub, st: &State, d: &Device, m: &Object, mut route: Value) -> Option<(Value, Option<Value>)> {
    let current = st.devices.get(&d.id)?;
    if !current.is_owner() || current.user_id != d.user_id || current.kind != d.kind {
        return None;
    }
    let now = now_ms();
    let op = m.get("op").and_then(Value::as_str).unwrap_or("");
    if d.kind == "phone" && matches!(op, "publish" | "clear") {
        if route["phone"]
            .as_str()
            .is_some_and(|id| id != d.id && st.devices.contains_key(id))
        {
            hub.send_device(st, &d.id, &json!({"t":"routine_busy"}));
            return None;
        }
        let previous = route.clone();
        if op == "clear" {
            if route["phone"] != d.id {
                return None;
            }
            route = Value::Null;
        } else {
            let peers: Vec<_> = m
                .get("peers")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .take(32)
                .filter_map(Value::as_str)
                .filter(|id| st.devices.get(*id).is_some_and(|p| allowed(p, &d.user_id)))
                .collect();
            let Some(s) = m.get("state").filter(|v| v.is_object()) else {
                return None;
            };
            let bounded = |name: &str, limit| s[name].as_str().unwrap_or("").chars().take(limit).collect::<String>();
            let state = json!({"title":bounded("title",100),"key":bounded("key",100),
                "phase":bounded("phase",16),"at":s["at"].as_i64().unwrap_or(0),
                "done":s["done"].as_u64().unwrap_or(0).min(100),
                "total":s["total"].as_u64().unwrap_or(0).min(100),"auto":s["auto"]==true});
            let mut pending = Vec::new();
            if previous["phone"] == d.id {
                for e in previous["events"].as_array().into_iter().flatten() {
                    if fresh(e, now)
                        && peers.contains(&e["from"].as_str().unwrap_or(""))
                        && m.get("ack") != Some(&e["id"])
                        && (state["auto"] == true || e["key"] != "")
                    {
                        pending.push(e.clone())
                    }
                }
            }
            route = json!({"phone":d.id,"peers":peers,"state":state,"events":pending,"until":now+48*3600000});
        }
        return Some((route, None));
    }
    if !selected(st, &route, d) {
        return None;
    }
    let state = snapshot(&route, now);
    let target = match op {
        "start" | "resume" | "shutdown" if d.kind != "web" && state["auto"] == true => "",
        "done" | "skip" | "later" if !state.is_null() && m.get("key") == Some(&state["key"]) && state["key"] != "" => {
            state["key"].as_str().unwrap_or("")
        }
        _ => return None,
    };
    let Some(nonce) = m
        .get("id")
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty() && v.len() <= 64)
    else {
        return None;
    };
    let id = format!("{}:{nonce}", d.id);
    let event = json!({"t":"routine_event","from":d.id,"at":now,"id":id,"op":op,"key":target});
    let Some(events) = route["events"].as_array_mut() else {
        return None;
    };
    events.retain(|e| fresh(e, now));
    if events.len() >= 32 || events.iter().any(|e| e["id"] == id) {
        return None;
    }
    events.push(event.clone());
    Some((route, Some(event)))
}
