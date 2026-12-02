//! Contains helper functions for constructing URLs to various Zed-related pages.

/// Returns the URL to Zed's Agent sandboxing documentation.
///
/// `section` names the part of the page that explains the situation, for
/// example `Some("installing-bubblewrap")`. It isn't linked: the page's
/// headings use mdBook `{#custom-id}` anchors, which GitHub doesn't recognize.
pub fn sandboxing_docs(_section: Option<&str>) -> String {
    release_channel::docs_url("ai/sandboxing")
}

pub fn llm_provider_docs() -> String {
    release_channel::docs_url("ai/llm-providers")
}

/// Returns the URL to the docs on installing agents from the ACP registry.
pub fn acp_registry_docs() -> String {
    release_channel::docs_url("ai/external-agents")
}
