//! Helpers shared by the crate's tests.

use std::sync::Mutex;

use async_trait::async_trait;

use crate::scheduler::{SideModel, SideReply};

/// Answers each call with the next scripted text and keeps the prompts.
pub struct Scripted {
    pub answers: Mutex<Vec<String>>,
    pub prompts: Mutex<Vec<(String, String)>>,
}

impl Scripted {
    pub fn new(answers: &[&str]) -> Self {
        Scripted {
            answers: Mutex::new(answers.iter().rev().map(|a| a.to_string()).collect()),
            prompts: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl SideModel for Scripted {
    async fn complete(&self, task: &str, prompt: &str, _max: u64, _t: f64) -> anyhow::Result<SideReply> {
        self.prompts.lock().unwrap().push((task.into(), prompt.into()));
        match self.answers.lock().unwrap().pop() {
            Some(text) => Ok(SideReply { text, tokens: 50, cost_usd: 0.001 }),
            None => anyhow::bail!("no answer scripted"),
        }
    }
}
