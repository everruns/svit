use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{Map, Value as Json, json};
use svit::{Port, PortContext, PortDescriptor, PortResult};

use crate::checks;

/// Simulated state the agent reaches only through host ports.
pub trait World: Send + Sync {
    /// The ports to attach to the agent's process, by name.
    fn ports(&self) -> Vec<(String, Box<dyn Port>)>;
    /// The current state, for checks and reports.
    fn state(&self) -> Json;
    /// Every call in order. Entries carry `service`, `action`, `input`,
    /// `mutating`, and `ok`, so checks can query them as the `log`
    /// collection.
    fn log(&self) -> Vec<Json>;
}

/// A generic world over one JSON object.
///
/// Every top-level array becomes a port of the same name with `list`
/// (optional `where`, in the [`checks`] condition language), `get {id}`,
/// `create {...}`, `update {id, ...}`, and `delete {id}`. Every top-level
/// object becomes a port with `get {}` and `update {...}`. It needs no Rust
/// to describe a new idea: a scenario file is enough.
#[derive(Clone)]
pub struct JsonWorld {
    inner: Arc<Mutex<Inner>>,
}

struct Inner {
    state: Map<String, Json>,
    log: Vec<Json>,
    next_id: u64,
}

impl JsonWorld {
    /// A world over `state`, which must be a JSON object.
    pub fn new(state: Json) -> Result<Self, String> {
        let Json::Object(state) = state else {
            return Err("a world must be a JSON object".into());
        };
        Ok(Self {
            inner: Arc::new(Mutex::new(Inner {
                state,
                log: Vec::new(),
                next_id: 1,
            })),
        })
    }

    /// Performs one call on a collection and logs it.
    pub fn call(&self, service: &str, input: &Json) -> Result<Json, String> {
        let mut inner = self.inner.lock().expect("world lock");
        let action = input["action"].as_str().unwrap_or_default().to_owned();
        let result = inner.dispatch(service, &action, input);
        let seq = inner.log.len() + 1;
        let mut entry = json!({
            "seq": seq,
            "service": service,
            "action": action,
            "input": input,
            "mutating": !matches!(action.as_str(), "list" | "get"),
            "ok": result.is_ok(),
        });
        if let Err(error) = &result {
            entry["error"] = json!(error);
        }
        inner.log.push(entry);
        result
    }
}

impl Inner {
    fn dispatch(&mut self, service: &str, action: &str, input: &Json) -> Result<Json, String> {
        let fields = || {
            let mut fields = input.as_object().cloned().unwrap_or_default();
            fields.remove("action");
            fields
        };
        let id = || {
            input["id"]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| "id is required".to_owned())
        };
        let next_id = self.next_id;
        match self.state.get_mut(service) {
            Some(Json::Array(items)) => match action {
                "list" => Ok(Json::Array(
                    items
                        .iter()
                        .filter(|item| checks::matches(item, &input["where"]))
                        .cloned()
                        .collect(),
                )),
                "get" => {
                    let id = id()?;
                    find(items, &id).map(|index| items[index].clone())
                }
                "create" => {
                    let mut item = fields();
                    if !item.contains_key("id") {
                        item.insert("id".into(), json!(format!("{service}-{next_id}")));
                        self.next_id += 1;
                    }
                    items.push(Json::Object(item.clone()));
                    Ok(Json::Object(item))
                }
                "update" => {
                    let index = find(items, &id()?)?;
                    let item = items[index]
                        .as_object_mut()
                        .ok_or("item is not an object")?;
                    item.extend(fields());
                    Ok(items[index].clone())
                }
                "delete" => {
                    let index = find(items, &id()?)?;
                    Ok(items.remove(index))
                }
                _ => Err(format!(
                    "unknown action {action:?}; use list, get, create, update, or delete"
                )),
            },
            Some(Json::Object(object)) => match action {
                "get" => Ok(Json::Object(object.clone())),
                "update" => {
                    object.extend(fields());
                    Ok(Json::Object(object.clone()))
                }
                _ => Err(format!("unknown action {action:?}; use get or update")),
            },
            _ => Err(format!("no {service} in this world")),
        }
    }
}

fn find(items: &[Json], id: &str) -> Result<usize, String> {
    items
        .iter()
        .position(|item| item["id"].as_str() == Some(id))
        .ok_or_else(|| format!("no item with id {id}"))
}

impl World for JsonWorld {
    fn ports(&self) -> Vec<(String, Box<dyn Port>)> {
        let inner = self.inner.lock().expect("world lock");
        inner
            .state
            .iter()
            .filter(|(_, value)| value.is_array() || value.is_object())
            .map(|(name, value)| {
                let port = CollectionPort {
                    world: self.clone(),
                    service: name.clone(),
                    list: value.is_array(),
                };
                (name.clone(), Box::new(port) as Box<dyn Port>)
            })
            .collect()
    }

    fn state(&self) -> Json {
        Json::Object(self.inner.lock().expect("world lock").state.clone())
    }

    fn log(&self) -> Vec<Json> {
        self.inner.lock().expect("world lock").log.clone()
    }
}

struct CollectionPort {
    world: JsonWorld,
    service: String,
    list: bool,
}

#[async_trait]
impl Port for CollectionPort {
    fn descriptor(&self) -> PortDescriptor {
        let description = if self.list {
            format!(
                "The {} collection. Actions: list {{where?}}; get {{id}}; create {{...fields}}; update {{id, ...fields}}; delete {{id}}.",
                self.service
            )
        } else {
            format!(
                "The {} record. Actions: get {{}}; update {{...fields}}.",
                self.service
            )
        };
        PortDescriptor::new(
            description,
            json!({
                "type": "object",
                "properties": {"action": {"type": "string"}},
                "required": ["action"],
                "additionalProperties": true
            }),
        )
        .effect("external")
        .output("JSON result of the action, or an error message.")
    }

    async fn execute(&self, _context: PortContext, input: Json) -> PortResult {
        match self.world.call(&self.service, &input) {
            Ok(value) => PortResult::success(value),
            Err(error) => PortResult::error(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_world_collections_support_crud_and_log_every_call() {
        let world = JsonWorld::new(json!({
            "tickets": [{"id": "t1", "status": "open"}],
            "profile": {"name": "Ada"}
        }))
        .unwrap();
        assert_eq!(world.ports().len(), 2);
        let open = json!({"action": "list", "where": {"status": "open"}});
        assert_eq!(
            world
                .call("tickets", &open)
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let created = world
            .call("tickets", &json!({"action": "create", "status": "new"}))
            .unwrap();
        assert_eq!(created["id"], "tickets-1");
        world
            .call(
                "tickets",
                &json!({"action": "update", "id": "t1", "status": "closed"}),
            )
            .unwrap();
        world
            .call("profile", &json!({"action": "update", "plan": "pro"}))
            .unwrap();
        assert!(
            world
                .call("tickets", &json!({"action": "get", "id": "zz"}))
                .is_err()
        );
        assert!(world.call("nothing", &json!({"action": "get"})).is_err());

        let state = world.state();
        assert_eq!(state["tickets"][0]["status"], "closed");
        assert_eq!(state["profile"]["plan"], "pro");
        let log = world.log();
        assert_eq!(log.len(), 6);
        assert_eq!(log[0]["mutating"], false);
        assert_eq!(log[1]["mutating"], true);
        assert_eq!(log[4]["ok"], false);
    }
}
