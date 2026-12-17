//! Usage analytics over the session store and their plain-text report (port of
//! `state/insights.py`).
//!
//! Rules: subagent sessions (with a parent) count toward their parent, never as sessions of
//! their own; tokens and costs are summed per model and per day; a session nobody could price
//! is counted as unpriced, never as free.

use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use anyhow::Result;

use crate::SessionDb;

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Tokens {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub reasoning: u64,
    pub total: u64,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Cost {
    pub total_usd: f64,
    pub unpriced_sessions: u64,
    pub priced_sessions: u64,
    pub has_unpriced: bool,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ModelUsage {
    pub model: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub cost_usd: f64,
    pub unpriced_sessions: u64,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ToolUsage {
    pub name: String,
    pub count: u64,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct DayUsage {
    pub date: String,
    pub sessions: u64,
    pub tokens: u64,
    pub cost_usd: f64,
}

/// What `insights` reports, in the same JSON shape as the Python build.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Insights {
    pub days: i64,
    pub total_sessions: u64,
    pub total_subagents: u64,
    pub total_messages: u64,
    pub tokens: Tokens,
    pub cost: Cost,
    pub models: Vec<ModelUsage>,
    /// Root sessions per platform (source), by name.
    pub platforms: Vec<(String, u64)>,
    pub tools: Vec<ToolUsage>,
    pub daily: Vec<DayUsage>,
}

fn round6(value: f64) -> f64 {
    (value * 1e6).round() / 1e6
}

fn n(value: i64) -> u64 {
    value.max(0) as u64
}

impl SessionDb {
    /// Usage analytics for the last `days` days, or for all time when `days` is 0 or less.
    pub fn insights(&self, days: i64) -> Result<Insights> {
        let cutoff = if days > 0 { crate::now_secs() - days as f64 * 86_400.0 } else { 0.0 };
        collect(&self.conn(), days, cutoff)
    }
}

fn collect(conn: &Connection, days: i64, cutoff: f64) -> Result<Insights> {
    let mut platforms: Vec<(String, u64)> = conn
        .prepare(
            "SELECT source, COUNT(*) FROM sessions WHERE created_at >= ?1 AND parent_id IS NULL GROUP BY source",
        )?
        .query_map([cutoff], |r| Ok((r.get::<_, String>(0)?, n(r.get(1)?))))?
        .collect::<rusqlite::Result<_>>()?;
    // In the order SQLite groups them (by source), as the Python build lists them.
    platforms.sort_by(|a, b| a.0.cmp(&b.0));
    let subagents: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sessions WHERE created_at >= ?1 AND parent_id IS NOT NULL",
        [cutoff],
        |r| r.get(0),
    )?;
    let (tokens, messages, cost) = conn.query_row(
        "SELECT COALESCE(SUM(input_tokens), 0), COALESCE(SUM(output_tokens), 0), \
         COALESCE(SUM(cache_read_tokens), 0), COALESCE(SUM(cache_write_tokens), 0), \
         COALESCE(SUM(reasoning_tokens), 0), COALESCE(SUM(message_count), 0), \
         COALESCE(SUM(COALESCE(estimated_cost_usd, 0.0)), 0.0), \
         COUNT(CASE WHEN estimated_cost_usd IS NULL THEN 1 END), \
         COUNT(CASE WHEN estimated_cost_usd IS NOT NULL THEN 1 END) \
         FROM sessions WHERE created_at >= ?1",
        [cutoff],
        |r| {
            let (input, output) = (n(r.get(0)?), n(r.get(1)?));
            let unpriced = n(r.get(7)?);
            Ok((
                Tokens {
                    input,
                    output,
                    cache_read: n(r.get(2)?),
                    cache_write: n(r.get(3)?),
                    reasoning: n(r.get(4)?),
                    total: input + output,
                },
                n(r.get(5)?),
                Cost {
                    total_usd: round6(r.get(6)?),
                    unpriced_sessions: unpriced,
                    priced_sessions: n(r.get(8)?),
                    has_unpriced: unpriced > 0,
                },
            ))
        },
    )?;
    let models = conn
        .prepare(
            "SELECT model, COALESCE(SUM(input_tokens), 0), COALESCE(SUM(output_tokens), 0), \
             COALESCE(SUM(COALESCE(estimated_cost_usd, 0.0)), 0.0), \
             COUNT(CASE WHEN estimated_cost_usd IS NULL THEN 1 END) \
             FROM sessions WHERE created_at >= ?1 GROUP BY model \
             ORDER BY (SUM(input_tokens) + SUM(output_tokens)) DESC, model",
        )?
        .query_map([cutoff], |r| {
            let name: String = r.get(0)?;
            let (input, output) = (n(r.get(1)?), n(r.get(2)?));
            Ok(ModelUsage {
                model: if name.is_empty() { "unknown".into() } else { name },
                input_tokens: input,
                output_tokens: output,
                total_tokens: input + output,
                cost_usd: round6(r.get(3)?),
                unpriced_sessions: n(r.get(4)?),
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let tools = conn
        .prepare(
            "SELECT name, COUNT(*) AS cnt FROM messages \
             WHERE role = 'tool' AND name IS NOT NULL AND name != '' AND timestamp >= ?1 \
             GROUP BY name ORDER BY cnt DESC, name LIMIT 20",
        )?
        .query_map([cutoff], |r| Ok(ToolUsage { name: r.get(0)?, count: n(r.get(1)?) }))?
        .collect::<rusqlite::Result<_>>()?;
    let daily = conn
        .prepare(
            "SELECT date(created_at, 'unixepoch') AS day, \
             COUNT(CASE WHEN parent_id IS NULL THEN 1 END), \
             COALESCE(SUM(input_tokens + output_tokens), 0), \
             COALESCE(SUM(COALESCE(estimated_cost_usd, 0.0)), 0.0) \
             FROM sessions WHERE created_at >= ?1 GROUP BY day ORDER BY day DESC LIMIT 30",
        )?
        .query_map([cutoff], |r| {
            Ok(DayUsage {
                date: r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                sessions: n(r.get(1)?),
                tokens: n(r.get(2)?),
                cost_usd: round6(r.get(3)?),
            })
        })?
        .filter(|d| d.as_ref().map(|d| !d.date.is_empty()).unwrap_or(true))
        .collect::<rusqlite::Result<_>>()?;
    Ok(Insights {
        days,
        total_sessions: platforms.iter().map(|(_, c)| c).sum(),
        total_subagents: n(subagents),
        total_messages: messages,
        tokens,
        cost,
        models,
        platforms,
        tools,
        daily,
    })
}

/// `1234567` as `1,234,567`.
fn commas(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// The insights as a terminal report.
pub fn format_insights(data: &Insights) -> String {
    let mut lines = vec![format!("C-lite Usage Insights (Past {} Days)", data.days), "─".repeat(58)];
    let platforms = if data.platforms.is_empty() {
        "none".to_string()
    } else {
        data.platforms.iter().map(|(k, v)| format!("{k}: {v}")).collect::<Vec<_>>().join(", ")
    };
    lines.push(format!("Sessions:     {} ({platforms})", data.total_sessions));
    if data.total_subagents > 0 {
        lines.push(format!("Subagents:    {}", data.total_subagents));
    }
    lines.push(format!("Messages:     {}", commas(data.total_messages)));
    let t = &data.tokens;
    lines.push(format!(
        "Total Tokens: {} (in: {}, out: {})",
        commas(t.total),
        commas(t.input),
        commas(t.output)
    ));
    let mut cost = format!("${:.4}", data.cost.total_usd);
    if data.cost.unpriced_sessions > 0 {
        let plural = if data.cost.unpriced_sessions > 1 { "s" } else { "" };
        cost.push_str(&format!(" ({} unpriced session{plural})", data.cost.unpriced_sessions));
    }
    lines.push(format!("Cost:         {cost}"));
    if !data.models.is_empty() {
        lines.push("\nTop Models:".into());
        for m in data.models.iter().take(5) {
            let c = if m.cost_usd > 0.0 {
                format!("${:.4}", m.cost_usd)
            } else if m.unpriced_sessions > 0 {
                "(unpriced)".into()
            } else {
                "$0.00".into()
            };
            lines.push(format!("  • {:<20} {} tokens ({c})", m.model, commas(m.total_tokens)));
        }
    }
    if !data.tools.is_empty() {
        lines.push("\nTop Tools:".into());
        for t in data.tools.iter().take(5) {
            lines.push(format!("  • {:<20} {} calls", t.name, commas(t.count)));
        }
    }
    if !data.daily.is_empty() {
        lines.push("\nDaily Activity:".into());
        for d in data.daily.iter().take(7) {
            lines.push(format!(
                "  • {}: {} sessions, {} tokens, ${:.4}",
                d.date,
                d.sessions,
                commas(d.tokens),
                d.cost_usd
            ));
        }
    }
    lines.join("\n")
}

/// The insights as JSON in the Python build's shape (`platforms` is an object).
pub fn insights_json(data: &Insights) -> serde_json::Value {
    let mut value = serde_json::to_value(data).unwrap_or_default();
    let platforms: serde_json::Map<String, serde_json::Value> =
        data.platforms.iter().map(|(k, v)| (k.clone(), serde_json::json!(v))).collect();
    value["platforms"] = serde_json::Value::Object(platforms);
    value
}

#[cfg(test)]
mod tests {
    use clite_core::{Message, Usage};

    use super::*;

    #[test]
    fn insights_count_roots_tokens_costs_and_tools() {
        let db = SessionDb::open_in_memory().unwrap();
        db.create_session("a", "cli", "gpt-x", None).unwrap();
        db.create_session("b", "telegram", "gpt-x", None).unwrap();
        db.create_session("child", "cli", "small", Some("a")).unwrap();
        let tool = Message::tool_result("call-1", "terminal", "ok");
        db.append_messages("a", &[Message::user("hi"), Message::assistant("hello"), tool]).unwrap();
        db.add_usage_with(
            "a",
            &Usage { input_tokens: 1000, output_tokens: 200, ..Default::default() },
            1,
            Some(0.5),
        )
        .unwrap();
        db.add_usage("b", &Usage { input_tokens: 10, output_tokens: 5, ..Default::default() }).unwrap();
        let data = db.insights(30).unwrap();
        assert_eq!(data.total_sessions, 2);
        assert_eq!(data.total_subagents, 1);
        assert_eq!(data.tokens.total, 1215);
        assert_eq!(data.cost.total_usd, 0.5);
        assert_eq!(data.cost.priced_sessions, 1);
        assert_eq!(data.cost.unpriced_sessions, 2);
        assert_eq!(data.models[0].model, "gpt-x");
        assert_eq!(data.models[0].total_tokens, 1215);
        assert_eq!(data.tools, vec![ToolUsage { name: "terminal".into(), count: 1 }]);
        assert_eq!(data.daily.len(), 1);
        assert_eq!(data.daily[0].sessions, 2);
        let text = format_insights(&data);
        assert!(text.starts_with("C-lite Usage Insights (Past 30 Days)"), "{text}");
        assert!(text.contains("Sessions:     2 (cli: 1, telegram: 1)"), "{text}");
        assert!(text.contains("Subagents:    1"));
        assert!(text.contains("Total Tokens: 1,215 (in: 1,010, out: 205)"), "{text}");
        assert!(text.contains("Cost:         $0.5000 (2 unpriced sessions)"), "{text}");
        assert!(text.contains("• terminal             1 calls"), "{text}");
        let json = insights_json(&data);
        assert_eq!(json["platforms"]["cli"], 1);
        assert_eq!(json["tokens"]["total"], 1215);
    }

    #[test]
    fn platforms_are_listed_by_name_like_the_python_build() {
        let db = SessionDb::open_in_memory().unwrap();
        db.create_session("t1", "telegram", "m", None).unwrap();
        db.create_session("t2", "telegram", "m", None).unwrap();
        db.create_session("c1", "cli", "m", None).unwrap();
        let text = format_insights(&db.insights(30).unwrap());
        assert!(text.contains("Sessions:     3 (cli: 1, telegram: 2)"), "{text}");
    }

    #[test]
    fn an_empty_store_reports_none() {
        let db = SessionDb::open_in_memory().unwrap();
        let text = format_insights(&db.insights(7).unwrap());
        assert!(text.contains("Sessions:     0 (none)"));
        assert!(text.contains("Cost:         $0.0000"));
        assert_eq!(commas(1_234_567), "1,234,567");
    }
}
