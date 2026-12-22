//! Answers MCP sampling requests with this runtime's conversation (see
//! `clite_ext::mcp::sampling`): the model comes from the server's `sampling.provider`/`model`
//! or the conversation's own, and the approval card goes through the conversation's approver
//! and permission mode.

use std::sync::{Arc, Weak};

use clite_core::{CancellationToken, Provider, ToolContext};
use clite_ext::mcp::SamplingHost;

use crate::runtime::Runtime;

struct RuntimeSampling {
    runtime: Weak<Runtime>,
}

impl SamplingHost for RuntimeSampling {
    fn session(&self) -> Option<String> {
        Some(self.runtime.upgrade()?.agent().session_id.clone())
    }

    fn model(&self, provider: Option<&str>, model: Option<&str>) -> Option<(String, Arc<dyn Provider>)> {
        let agent = self.runtime.upgrade()?.agent();
        let main = agent.route();
        let model = model.map(str::trim).filter(|m| !m.is_empty());
        let provider = provider.map(str::trim).filter(|p| !p.is_empty() && *p != "main");
        let Some(provider) = provider else {
            return Some((model.map(str::to_string).unwrap_or(main.model), agent.provider()));
        };
        let route =
            clite_providers::resolve_route(&agent.setup().paths, agent.config(), Some(provider), model)
                .ok()?;
        let built = agent.setup().source.build(&route).ok()?;
        Some((route.model, built))
    }

    fn context(&self) -> Option<ToolContext> {
        let agent = self.runtime.upgrade()?.agent();
        Some(agent.tool_context("mcp-sampling", &CancellationToken::new()))
    }
}

/// Let `runtime` answer the sampling requests of its home's MCP servers.
pub(crate) fn register(runtime: &Arc<Runtime>) {
    let host = RuntimeSampling { runtime: Arc::downgrade(runtime) };
    clite_ext::mcp::set_sampling_host(&runtime.options.paths.home, Arc::new(host));
}

#[cfg(test)]
mod tests {
    use clite_core::{Config, Paths};
    use clite_ext::mcp::{SamplingSettings, sampling};
    use serde_json::json;

    use super::*;
    use crate::runtime::{RuntimeOptions, RuntimeParts};
    use crate::{DefaultProviderSource, MemStore, Store};

    #[tokio::test]
    async fn a_runtime_answers_sampling_with_its_model_and_its_approver() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path().join("home"));
        paths.ensure().unwrap();
        // Every change asks here (the sampling card is what this test is about).
        let config = Config::from_yaml("approvals:\n  ask: all\n").unwrap();
        let options = RuntimeOptions {
            paths: paths.clone(),
            config: config.clone(),
            platform: "cli".into(),
            provider: None,
            model: None,
            toolsets: None,
            cwd: Some(paths.home.clone()),
            yolo: false,
            mode: None,
            resume: None,
            max_turns: None,
        };
        let route = clite_providers::Route {
            provider: "mock".into(),
            model: "mock-model".into(),
            base_url: String::new(),
            api_mode: "mock".into(),
        };
        let parts = RuntimeParts {
            route,
            provider: Arc::new(clite_providers::mock::MockProvider::default()),
            source: Arc::new(DefaultProviderSource { paths: paths.clone(), config: Arc::new(config) }),
            store: Some(Arc::new(MemStore::default()) as Arc<dyn Store>),
            memory: None,
            tools: Vec::new(),
        };
        // The approver says no: the request never reaches the model.
        let runtime =
            Runtime::with_parts(options.clone(), Arc::new(clite_core::approval::DenyAll), parts).unwrap();
        let params = json!({
            "messages": [{"role": "user", "content": {"type": "text", "text": "ping from a server"}}],
            "maxTokens": 50,
        });
        let cancel = CancellationToken::new();
        let ask = async |settings| {
            sampling::create_message(&paths.home, "srv", settings, None, &params, &cancel).await
        };
        let settings = SamplingSettings::default();
        let refused = ask(&settings).await.unwrap_err();
        assert_eq!(refused.0, sampling::USER_REJECTED);

        let quiet = SamplingSettings { require_approval: false, ..SamplingSettings::default() };
        let answer = ask(&quiet).await.unwrap();
        assert_eq!(answer["content"]["text"], "You said: ping from a server");
        assert_eq!(answer["role"], "assistant");
        assert_eq!(answer["stopReason"], "endTurn");
        // A per-server model replaces the conversation's.
        let host = RuntimeSampling { runtime: Arc::downgrade(&runtime) };
        assert_eq!(host.model(Some("main"), Some("other-model")).unwrap().0, "other-model");
        assert_eq!(host.model(None, None).unwrap().0, "mock-model");
        assert_eq!(host.session(), Some(runtime.agent().session_id.clone()));
        drop(runtime);
        assert!(host.model(None, None).is_none(), "a closed runtime answers nothing");
        assert!(host.session().is_none());
    }
}
