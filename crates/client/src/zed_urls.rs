//! Contains helper functions for constructing URLs to various Zed-related pages.

/// Returns the URL to the docs on installing agents from the ACP registry.
pub fn acp_registry_docs() -> String {
    release_channel::docs_url("ai/external-agents")
}
