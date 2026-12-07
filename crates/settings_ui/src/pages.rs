mod audio_input_output_setup;
mod edit_prediction_provider_setup;
mod external_agents_page;
mod mcp_servers_page;
mod paired_devices_page;
mod skill_creator;
mod skills_setup;

pub(crate) use audio_input_output_setup::render_output_audio_device_dropdown;
pub(crate) use edit_prediction_provider_setup::render_edit_prediction_setup_page;
pub(crate) use external_agents_page::{
    CustomAgentForm, render_add_agent_popover, render_external_agents_page,
};
pub(crate) use mcp_servers_page::{
    McpServerForm, render_add_server_popover, render_mcp_servers_page,
};
pub(crate) use paired_devices_page::render_paired_devices_page;
pub use skill_creator::SkillCreatorOpenMode;
pub(crate) use skill_creator::{
    SkillCreatorEvent, SkillCreatorPage, render_skill_creator_page, skill_url_from_clipboard,
};
#[cfg(test)]
pub(crate) use skills_setup::displayed_skills;
pub(crate) use skills_setup::{DeletedSkill, render_skills_setup_page};
#[cfg(test)]
pub(crate) use skills_setup::{copy_skill_share_link, trash_skill};
