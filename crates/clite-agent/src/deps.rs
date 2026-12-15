//! The few calls into sibling crates that go beyond their declared core API, in one place.
//! Keeping them here means a renamed export is a one-line change.

use std::sync::Arc;

use clite_core::{Config, Paths, Provider, SessionState};
use clite_providers::Route;

/// Routes from `fallback_providers`, in order.
pub fn fallback_routes(paths: &Paths, config: &Config) -> Vec<Route> {
    clite_providers::fallback_routes(paths, config)
}

/// The context window of `route`'s model: config override, then the provider catalog, then
/// what the live provider reports.
pub fn context_length(config: &Config, route: &Route, provider: Option<&Arc<dyn Provider>>) -> u64 {
    let catalog = clite_providers::context_length(config, route);
    if config.get_u64("model.context_length").is_some_and(|v| v > 0) {
        return catalog;
    }
    provider.and_then(|p| p.context_length(&route.model)).filter(|v| *v > 0).unwrap_or(catalog)
}

/// Models offered for `provider`.
pub fn list_models(paths: &Paths, config: &Config, provider: &str) -> Vec<String> {
    clite_providers::list_models(paths, config, provider)
}

/// Cap a tool result before it enters the conversation.
pub fn truncate_output(text: &str, config: &Config) -> String {
    clite_tools::truncate_output(text, config)
}

/// The session's todo list as (id, content, status).
pub fn todo_items(state: &SessionState) -> Vec<(String, String, String)> {
    clite_tools::todo_items(state)
}

/// The route of the built-in mock provider.
pub fn mock_route() -> Route {
    clite_providers::mock_route()
}
