//! `memory_graph`: the links between things in long-term memory, for questions that need
//! several steps ("if Supplier A is late, whose orders are hit?").
//!
//! The graph itself is [`clite_memory::graph`]; consolidation fills it from finished
//! conversations, and this tool lets the model add a link it just learned, end one that stopped
//! holding, and walk the graph.

use std::sync::Arc;

use clite_core::{Tool, ToolContext, async_trait, tool_error, tool_result};
use clite_memory::graph::{MAX_HOPS, NewRelation, steps_text};
use serde_json::{Value, json};

use crate::memory::MemoryManager;

pub const NAME: &str = "memory_graph";

pub struct MemoryGraphTool {
    pub manager: Arc<MemoryManager>,
}

const DESCRIPTION: &str = "The links between things in long-term memory (people, customers, suppliers, products, \
materials, places, projects), for questions that need more than one step: who is affected if X changes, how two \
things are connected, what depends on what. Actions: 'explore' (entity, hops: everything linked to it, up to \
hops links away, either direction), 'path' (from, to, hops: the shortest chain of links between two things), \
'relate' (subject, predicate, object, origin: store one link the user told you, e.g. 'Supplier A' 'memasok' \
'resin PLA'; use the same names each time, a short verb as predicate), 'unrelate' (id, or subject+predicate+object, \
origin: a link stopped holding; it is kept as history), 'alias' (alias, entity: two names of one thing), \
'names' (query, optional: the names memory already uses for things, most linked first; check them before \
relate so one thing keeps one name). \
Links about the things a message names are already attached to it; use this to go further. Answer from the \
links, and say which link each step of your reasoning rests on.";

fn s(args: &Value, key: &str) -> String {
    args.get(key).and_then(Value::as_str).unwrap_or("").trim().to_string()
}

fn hops(args: &Value, default: usize) -> usize {
    args.get("hops")
        .and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok())))
        .map(|h| h as usize)
        .unwrap_or(default)
        .clamp(1, MAX_HOPS)
}

/// Who a link comes from: what the model says, never stronger than the user's own word.
fn origin(args: &Value) -> String {
    match s(args, "origin").as_str() {
        o @ ("user_said" | "user_confirmed" | "observed" | "web") => o.to_string(),
        _ => "inferred".to_string(),
    }
}

#[async_trait]
impl Tool for MemoryGraphTool {
    fn name(&self) -> &str {
        NAME
    }
    fn toolset(&self) -> &str {
        "memory"
    }
    fn description(&self) -> &str {
        DESCRIPTION
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["explore", "path", "relate", "unrelate", "alias", "names"]},
                "query": {"type": "string", "description": "For names: only names like this (default: all)."},
                "entity": {"type": "string", "description": "For explore: where to start. For alias: the main name."},
                "hops": {"type": "integer", "description": "For explore and path: how many links away at most (default 2 for explore, 4 for path, at most 6)."},
                "from": {"type": "string", "description": "For path: one end."},
                "to": {"type": "string", "description": "For path: the other end."},
                "subject": {"type": "string", "description": "For relate/unrelate: the thing the link starts from."},
                "predicate": {"type": "string", "description": "For relate/unrelate: a short verb, in the user's language."},
                "object": {"type": "string", "description": "For relate/unrelate: the thing the link points to."},
                "id": {"type": "integer", "description": "For unrelate: the link's id, as explore shows it."},
                "alias": {"type": "string", "description": "For alias: the other name."},
                "origin": {
                    "type": "string",
                    "enum": ["user_said", "user_confirmed", "inferred", "observed"],
                    "description": "For relate/unrelate: who it comes from. user_said only for what the user said in this conversation (default inferred)."
                }
            },
            "required": ["action"]
        })
    }
    async fn call(&self, args: Value, _ctx: &ToolContext) -> String {
        let Some(vault) = self.manager.vault() else {
            return tool_error("Long-term memory is not available in this session.");
        };
        match s(&args, "action").as_str() {
            "explore" => {
                let entity = s(&args, "entity");
                if entity.is_empty() {
                    return tool_error("explore needs entity");
                }
                let steps = vault.explore(&entity, hops(&args, 2));
                if steps.is_empty() {
                    let like: Vec<String> =
                        vault.entity_names(Some(&entity), 8).into_iter().map(|(name, _)| name).collect();
                    let mut out = json!({"entity": entity, "links": 0,
                        "note": "Nothing is linked to this name. Try another name for it, or recall for facts."});
                    if !like.is_empty() {
                        out["did_you_mean"] = json!(like);
                        out["note"] = json!(
                            "Nothing is linked to this exact name; memory knows these similar names. \
                            If one is the same thing, explore it, and add an alias so both names lead there."
                        );
                    }
                    return tool_result(out);
                }
                tool_result(json!({"entity": entity, "links": steps.len(), "graph": steps_text(&steps)}))
            }
            "path" => {
                let (from, to) = (s(&args, "from"), s(&args, "to"));
                if from.is_empty() || to.is_empty() {
                    return tool_error("path needs from and to");
                }
                let hops = hops(&args, 4);
                match vault.path(&from, &to, hops) {
                    Some(chain) => tool_result(json!({
                        "from": from, "to": to, "steps": chain.len(),
                        "path": chain.iter().map(|r| format!("{} (id {})", r.line(), r.id)).collect::<Vec<_>>(),
                    })),
                    None => tool_result(json!({"from": from, "to": to, "connected": false,
                        "note": format!("Not connected within {hops} links.")})),
                }
            }
            "relate" => {
                let new = NewRelation::new(&s(&args, "subject"), &s(&args, "predicate"), &s(&args, "object"))
                    .source("memory_graph")
                    .origin(&origin(&args));
                match vault.relate(new) {
                    Ok((id, created)) => {
                        let line = vault.relation(id).map(|r| r.line()).unwrap_or_default();
                        tool_result(json!({"success": true, "id": id, "new": created, "link": line}))
                    }
                    Err(e) => tool_result(json!({"success": false, "error": e.to_string()})),
                }
            }
            "unrelate" => {
                let origin = origin(&args);
                let ended =
                    match args.get("id").and_then(|v| v.as_i64().or_else(|| v.as_str()?.trim().parse().ok()))
                    {
                        Some(id) => vault.unrelate(id, &origin, None),
                        None => vault.unrelate_named(
                            &s(&args, "subject"),
                            &s(&args, "predicate"),
                            &s(&args, "object"),
                            &origin,
                            None,
                        ),
                    };
                match ended {
                    Ok(true) => tool_result(json!({"success": true})),
                    Ok(false) => tool_result(json!({"success": false, "error": "no such active link"})),
                    Err(e) => tool_result(json!({"success": false, "error": e.to_string()})),
                }
            }
            "alias" => match vault.alias(&s(&args, "alias"), &s(&args, "entity")) {
                Ok(changed) => tool_result(json!({"success": true, "changed": changed})),
                Err(e) => tool_result(json!({"success": false, "error": e.to_string()})),
            },
            "names" => {
                let query = s(&args, "query");
                let names = vault.entity_names((!query.is_empty()).then_some(query.as_str()), 60);
                let (links, things) = vault.graph_counts();
                tool_result(json!({
                    "things": things,
                    "links": links,
                    "names": names.iter().map(|(name, n)| json!({"name": name, "links": n})).collect::<Vec<_>>(),
                }))
            }
            "" => tool_error("action is required"),
            other => tool_error(format!(
                "unknown action {other:?}; use explore, path, relate, unrelate, alias or names"
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use clite_core::{Config, Paths, Tool, ToolContext};
    use clite_memory::MemoryVault;
    use serde_json::{Value, json};

    use super::*;
    use crate::memory::{FileMemory, MemoryApi};

    fn setup() -> (tempfile::TempDir, MemoryGraphTool, Arc<MemoryManager>, ToolContext) {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path().join("home"));
        let memories = paths.memories_dir();
        let vault = Arc::new(MemoryVault::open_in(&memories, 256).unwrap().with_hook_home(None));
        let api: Arc<dyn MemoryApi> = Arc::new(FileMemory::open(&memories, 2200, 1375));
        let config = Config::from_yaml("").unwrap();
        let manager =
            Arc::new(MemoryManager::new(&config, Some(api), Some(memories)).with_vault(Some(vault)));
        let ctx = ToolContext::for_test(dir.path().to_path_buf(), paths);
        (dir, MemoryGraphTool { manager: manager.clone() }, manager, ctx)
    }

    async fn call(tool: &MemoryGraphTool, ctx: &ToolContext, args: Value) -> Value {
        serde_json::from_str(&tool.call(args, ctx).await).unwrap()
    }

    #[tokio::test]
    async fn links_are_stored_walked_and_ended() {
        let (_d, tool, manager, ctx) = setup();
        for (s, p, o) in [
            ("Supplier A", "memasok", "resin PLA"),
            ("resin PLA", "bahan untuk", "bracket rak"),
            ("Toko Maju", "memesan", "bracket rak"),
        ] {
            let out = call(
                &tool,
                &ctx,
                json!({"action": "relate", "subject": s, "predicate": p, "object": o, "origin": "user_said"}),
            )
            .await;
            assert_eq!(out["success"], true, "{out}");
        }
        let out = call(&tool, &ctx, json!({"action": "explore", "entity": "Supplier A", "hops": 3})).await;
        assert_eq!(out["links"], 3);
        assert!(out["graph"].as_str().unwrap().contains("Toko Maju —memesan→ bracket rak"));
        let out = call(&tool, &ctx, json!({"action": "path", "from": "Supplier A", "to": "Toko Maju"})).await;
        assert_eq!(out["steps"], 3);
        // A guess does not end what the user said.
        let end = json!({"action": "unrelate", "subject": "Toko Maju", "predicate": "memesan", "object": "bracket rak"});
        let out = call(&tool, &ctx, end.clone()).await;
        assert_eq!(out["success"], false);
        let mut by_user = end;
        by_user["origin"] = json!("user_said");
        assert_eq!(call(&tool, &ctx, by_user).await["success"], true);
        let out = call(&tool, &ctx, json!({"action": "path", "from": "Supplier A", "to": "Toko Maju"})).await;
        assert_eq!(out["connected"], false);
        // The next message that names Supplier A carries its link once.
        manager.initialize("s1");
        let attached = manager.prefetch("Supplier A telat kirim minggu ini", "s1", None);
        assert!(attached.contains("Supplier A —memasok→ resin PLA"), "{attached}");
        let again = manager.prefetch("Supplier A telat lagi", "s1", None);
        assert!(!again.contains("—memasok→"));
    }

    #[tokio::test]
    async fn names_and_near_misses_keep_one_name_per_thing() {
        let (_d, tool, _m, ctx) = setup();
        let relate = json!({"action": "relate", "subject": "PT Maju Jaya", "predicate": "memesan", "object": "bracket rak"});
        call(&tool, &ctx, relate).await;
        let out = call(&tool, &ctx, json!({"action": "names"})).await;
        assert_eq!(out["things"], 2);
        assert_eq!(out["names"][0]["links"], 1);
        let out = call(&tool, &ctx, json!({"action": "explore", "entity": "Maju Jaya"})).await;
        assert_eq!(out["links"], 0);
        assert_eq!(out["did_you_mean"], json!(["PT Maju Jaya"]));
        let out =
            call(&tool, &ctx, json!({"action": "alias", "alias": "Maju Jaya", "entity": "PT Maju Jaya"}))
                .await;
        assert_eq!(out["changed"], true);
        assert_eq!(call(&tool, &ctx, json!({"action": "explore", "entity": "Maju Jaya"})).await["links"], 1);
    }

    #[tokio::test]
    async fn bad_calls_say_what_is_missing() {
        let (_d, tool, _m, ctx) = setup();
        assert!(tool.call(json!({"action": "explore"}), &ctx).await.contains("needs entity"));
        assert!(tool.call(json!({"action": "path", "from": "a"}), &ctx).await.contains("needs from and to"));
        assert!(tool.call(json!({"action": "fly"}), &ctx).await.contains("unknown action"));
        let out =
            call(&tool, &ctx, json!({"action": "relate", "subject": "a", "predicate": "", "object": "b"}))
                .await;
        assert_eq!(out["success"], false);
    }
}
