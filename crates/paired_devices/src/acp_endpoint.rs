//! The Host's side of ACP. Toward each Paired Device the Host acts as an ACP
//! agent, and each Thread is an ACP session (ADR 0002).

use agent_client_protocol::{Agent, ConnectTo, schema::ProtocolVersion, v1::schema as acp};
use gpui::App;
use release_channel::AppVersion;

/// How the Host introduces itself in its `initialize` response.
pub(crate) fn host_info(host_name: Option<String>, cx: &App) -> acp::Implementation {
    acp::Implementation::new("zed", AppVersion::global(cx).to_string()).title(host_name)
}

/// Answers one device's ACP requests until the connection closes.
pub(crate) async fn serve(
    transport: impl ConnectTo<Agent> + 'static,
    host_info: acp::Implementation,
) -> agent_client_protocol::Result<()> {
    Agent
        .v1()
        .name("zed-paired-device-host")
        .on_receive_request(
            async move |_request: acp::InitializeRequest, responder, _connection| {
                // Paired Devices run no tools themselves, so the Host ignores
                // their client capabilities.
                responder.respond(
                    acp::InitializeResponse::new(ProtocolVersion::V1)
                        .agent_capabilities(acp::AgentCapabilities::new())
                        .agent_info(host_info.clone()),
                )
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_to(transport)
        .await
}
