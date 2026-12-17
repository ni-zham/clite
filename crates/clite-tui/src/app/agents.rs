//! The subagent panes' model: one slot per subagent of the running turn, fed by
//! `AgentEvent::Subagent` events. Pure: the renderer draws it, the App updates it.

use std::time::Instant;

use clite_core::SubagentEvent;
use serde_json::Value;

/// How much of a subagent's streamed answer a slot keeps (the pane shows the tail).
const TEXT_KEEP: usize = 2000;
/// How many tool calls a slot remembers (the pane shows the newest).
const TOOLS_KEEP: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotState {
    Running,
    Completed,
    Interrupted,
    Failed,
}

impl SlotState {
    pub fn label(self) -> &'static str {
        match self {
            SlotState::Running => "running",
            SlotState::Completed => "done",
            SlotState::Interrupted => "interrupted",
            SlotState::Failed => "failed",
        }
    }
}

/// One subagent, as its pane shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentSlot {
    pub spawn_id: String,
    /// The task's place in its delegate_task call (0-based).
    pub index: usize,
    /// Counted across the turn, from 1, in start order: what the pane is titled with.
    pub number: usize,
    pub goal: String,
    pub model: String,
    pub iteration: u64,
    pub state: SlotState,
    /// Tool calls, oldest first: (tool, one-line args).
    pub tools: Vec<(String, String)>,
    pub tool_count: usize,
    /// The streamed answer so far (its tail).
    pub text: String,
    pub started: Instant,
    pub ended: Option<Instant>,
    /// Started with background=true: it outlives the turn that started it.
    pub background: bool,
}

/// The subagents of the running turn.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Agents {
    pub slots: Vec<AgentSlot>,
    /// Whether the panes are shown (Ctrl+G toggles).
    pub hidden: bool,
}

impl Agents {
    /// Apply one subagent event.
    pub fn apply(&mut self, event: SubagentEvent, payload: &Value, now: Instant) {
        let get = |k: &str| payload.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let index = payload.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
        let spawn_id = match get("spawn_id") {
            id if !id.is_empty() => id,
            _ => format!("#{index}"),
        };
        let at = match self.slots.iter().position(|s| s.spawn_id == spawn_id) {
            Some(at) => at,
            None => {
                let number = self.slots.len() + 1;
                self.slots.push(AgentSlot {
                    spawn_id,
                    index,
                    number,
                    goal: String::new(),
                    model: String::new(),
                    iteration: 0,
                    state: SlotState::Running,
                    tools: Vec::new(),
                    tool_count: 0,
                    text: String::new(),
                    started: now,
                    ended: None,
                    background: false,
                });
                self.slots.len() - 1
            }
        };
        let slot = &mut self.slots[at];
        if payload.get("background").and_then(Value::as_bool) == Some(true) {
            slot.background = true;
        }
        let goal = get("goal");
        if !goal.is_empty() {
            slot.goal = goal;
        }
        let model = get("model");
        if !model.is_empty() {
            slot.model = model;
        }
        if let Some(i) = payload.get("iteration").and_then(Value::as_u64).filter(|i| *i > 0) {
            slot.iteration = i;
        }
        match event {
            SubagentEvent::Start => {}
            SubagentEvent::Tool => {
                let args = match payload.get("args") {
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Null) | None => String::new(),
                    Some(other) => other.to_string(),
                };
                slot.tools.push((get("tool"), args.replace('\n', " ")));
                if slot.tools.len() > TOOLS_KEEP {
                    slot.tools.remove(0);
                }
                slot.tool_count += 1;
                // A new step: what streamed before it was the step's preamble.
                slot.text.clear();
            }
            SubagentEvent::Text => {
                slot.text.push_str(&get("text"));
                if slot.text.len() > TEXT_KEEP {
                    let mut cut = slot.text.len() - TEXT_KEEP;
                    while !slot.text.is_char_boundary(cut) {
                        cut += 1;
                    }
                    slot.text.drain(..cut);
                }
            }
            SubagentEvent::Complete => {
                slot.state = match get("status").as_str() {
                    "completed" => SlotState::Completed,
                    "interrupted" => SlotState::Interrupted,
                    _ => SlotState::Failed,
                };
                slot.ended = Some(now);
            }
        }
    }

    /// The turn ended: whatever was still running was cut off (background subagents go on).
    pub fn end_turn(&mut self, now: Instant) {
        for slot in &mut self.slots {
            if slot.state == SlotState::Running && !slot.background {
                slot.state = SlotState::Interrupted;
                slot.ended = Some(now);
            }
        }
    }

    /// A new turn starts: the panes start empty but for background subagents still at work.
    pub fn clear(&mut self) {
        self.slots.retain(|s| s.background && s.state == SlotState::Running);
        for (i, slot) in self.slots.iter_mut().enumerate() {
            slot.number = i + 1;
        }
    }

    pub fn running(&self) -> usize {
        self.slots.iter().filter(|s| s.state == SlotState::Running).count()
    }

    /// Whether the panes take screen space: shown, and some subagent is at work.
    pub fn visible(&self) -> bool {
        !self.hidden && self.running() > 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn slots_follow_their_spawn_ids() {
        let now = Instant::now();
        let mut a = Agents::default();
        a.apply(
            SubagentEvent::Start,
            &json!({"index": 0, "spawn_id": "a", "goal": "read", "model": "m"}),
            now,
        );
        a.apply(SubagentEvent::Start, &json!({"index": 1, "spawn_id": "b", "goal": "write"}), now);
        // A second delegate_task call restarts the index; the spawn id keeps them apart.
        a.apply(SubagentEvent::Start, &json!({"index": 0, "spawn_id": "c", "goal": "again"}), now);
        assert_eq!(a.slots.iter().map(|s| s.number).collect::<Vec<_>>(), vec![1, 2, 3]);
        a.apply(SubagentEvent::Text, &json!({"spawn_id": "a", "text": "looking "}), now);
        a.apply(SubagentEvent::Text, &json!({"spawn_id": "a", "text": "around"}), now);
        assert_eq!(a.slots[0].text, "looking around");
        a.apply(
            SubagentEvent::Tool,
            &json!({"spawn_id": "a", "tool": "read_file", "args": "path=x.rs", "iteration": 2}),
            now,
        );
        assert_eq!(a.slots[0].tools, vec![("read_file".to_string(), "path=x.rs".to_string())]);
        assert_eq!(a.slots[0].iteration, 2);
        assert!(a.slots[0].text.is_empty());
        assert_eq!(a.running(), 3);
        a.apply(SubagentEvent::Complete, &json!({"spawn_id": "b", "status": "completed"}), now);
        a.apply(SubagentEvent::Complete, &json!({"spawn_id": "c", "status": "failed"}), now);
        assert_eq!(a.slots[1].state, SlotState::Completed);
        assert_eq!(a.slots[2].state, SlotState::Failed);
        assert!(a.visible());
        a.end_turn(now);
        assert_eq!(a.slots[0].state, SlotState::Interrupted);
        assert!(!a.visible());
    }

    #[test]
    fn background_slots_outlive_their_turn() {
        let now = Instant::now();
        let mut a = Agents::default();
        a.apply(SubagentEvent::Start, &json!({"spawn_id": "fg", "goal": "now"}), now);
        a.apply(SubagentEvent::Start, &json!({"spawn_id": "bg", "goal": "later", "background": true}), now);
        a.end_turn(now);
        assert_eq!(a.slots[0].state, SlotState::Interrupted);
        assert_eq!(a.slots[1].state, SlotState::Running);
        assert!(a.visible());
        a.clear();
        assert_eq!(a.slots.len(), 1);
        assert_eq!((a.slots[0].spawn_id.as_str(), a.slots[0].number), ("bg", 1));
        a.apply(SubagentEvent::Complete, &json!({"spawn_id": "bg", "status": "completed"}), now);
        assert_eq!(a.slots[0].state, SlotState::Completed);
        a.clear();
        assert!(a.slots.is_empty());
    }

    #[test]
    fn the_text_tail_is_bounded() {
        let now = Instant::now();
        let mut a = Agents::default();
        for _ in 0..500 {
            a.apply(SubagentEvent::Text, &json!({"spawn_id": "a", "text": "héllo wörld "}), now);
        }
        assert!(a.slots[0].text.len() <= TEXT_KEEP);
        assert!(a.slots[0].text.ends_with("wörld "));
    }
}
