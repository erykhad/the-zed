//! Turns a Thread's entries into the ACP session updates a Paired Device reads, first to replay
//! its history and then, entry by entry, as it changes.

use std::ops::Range;

use acp_thread::{
    AcpThread, AgentThreadEntry, AssistantMessageChunk, DiffPatch, MessageContent, PlanContent,
    ToolCall, ToolCallContent, ToolCallStatus,
};
use agent_client_protocol::{v1::schema as acp, v2::schema as acp_v2};
use gpui::App;

/// What a device has been sent of one Thread.
#[derive(Default)]
pub(crate) struct ThreadMirror {
    entries: Vec<MirroredEntry>,
    sent_plan: Option<acp::Plan>,
}

enum MirroredEntry {
    UserMessage(BlockCursor),
    AssistantMessage(Vec<BlockCursor>),
    ToolCall(acp::ToolCall),
    /// Entries the API doesn't carry yet.
    Other,
}

/// How much of a message's content blocks has been sent. Agents stream text by growing the last
/// text block, so only that block can grow after it was sent.
#[derive(Default)]
struct BlockCursor {
    sent_blocks: usize,
    sent_text_len: usize,
}

#[derive(Clone, Copy)]
enum ChunkKind {
    User,
    Agent,
    Thought,
}

impl ThreadMirror {
    /// The updates that replay the whole Thread to a device that has seen none of it.
    pub(crate) fn replay(&mut self, thread: &AcpThread, cx: &App) -> Vec<acp::SessionUpdate> {
        self.entries.clear();
        self.sent_plan = None;
        let mut updates = Vec::new();
        for index in 0..thread.entries().len() {
            self.sync_entry(thread, index, cx, &mut updates);
        }
        updates.extend(self.plan_updated(thread));
        updates
    }

    /// The update that brings the device's copy of the Thread's plan up to date, if it changed.
    /// Plans the agent keeps as Markdown aren't carried.
    pub(crate) fn plan_updated(&mut self, thread: &AcpThread) -> Option<acp::SessionUpdate> {
        let entries = match thread.plan().map(|plan| &plan.content) {
            Some(PlanContent::Items(entries)) => entries
                .iter()
                .filter_map(|entry| {
                    serde_json::to_value(&entry.source)
                        .and_then(serde_json::from_value::<acp::PlanEntry>)
                        .map_err(|error| {
                            log::debug!("Not sending a plan entry to a Paired Device: {error}")
                        })
                        .ok()
                })
                .collect(),
            Some(PlanContent::Markdown { .. }) | None => Vec::new(),
        };
        if self.sent_plan.is_none() && entries.is_empty() {
            return None;
        }
        let plan = acp::Plan::new(entries);
        if self.sent_plan.as_ref() == Some(&plan) {
            return None;
        }
        self.sent_plan = Some(plan.clone());
        Some(acp::SessionUpdate::Plan(plan))
    }

    /// The updates that bring the device up to date with the entry at `index`.
    pub(crate) fn entry_updated(
        &mut self,
        thread: &AcpThread,
        index: usize,
        cx: &App,
    ) -> Vec<acp::SessionUpdate> {
        let mut updates = Vec::new();
        // Entries are added at the end, so a gap means events the device missed.
        while self.entries.len() < index && self.entries.len() < thread.entries().len() {
            self.sync_entry(thread, self.entries.len(), cx, &mut updates);
        }
        self.sync_entry(thread, index, cx, &mut updates);
        updates
    }

    pub(crate) fn entries_removed(&mut self, range: Range<usize>) {
        let end = range.end.min(self.entries.len());
        let start = range.start.min(end);
        self.entries.drain(start..end);
    }

    fn sync_entry(
        &mut self,
        thread: &AcpThread,
        index: usize,
        cx: &App,
        updates: &mut Vec<acp::SessionUpdate>,
    ) {
        let Some(entry) = thread.entries().get(index) else {
            return;
        };
        if index > self.entries.len() {
            return;
        }
        if index == self.entries.len() {
            self.entries.push(match entry {
                AgentThreadEntry::UserMessage(_) => {
                    MirroredEntry::UserMessage(BlockCursor::default())
                }
                AgentThreadEntry::AssistantMessage(_) => {
                    MirroredEntry::AssistantMessage(Vec::new())
                }
                AgentThreadEntry::ToolCall(call) => {
                    let call = tool_call(call, cx);
                    updates.push(acp::SessionUpdate::ToolCall(call.clone()));
                    MirroredEntry::ToolCall(call)
                }
                AgentThreadEntry::SessionMessage(_)
                | AgentThreadEntry::Elicitation(_)
                | AgentThreadEntry::ContextCompaction(_) => MirroredEntry::Other,
            });
        }
        let Some(mirrored) = self.entries.get_mut(index) else {
            return;
        };

        let replaced = match (entry, &mut *mirrored) {
            (AgentThreadEntry::UserMessage(message), MirroredEntry::UserMessage(cursor)) => {
                sync_blocks(cursor, &message.content, ChunkKind::User, updates);
                false
            }
            (
                AgentThreadEntry::AssistantMessage(message),
                MirroredEntry::AssistantMessage(cursors),
            ) => {
                for (chunk_index, chunk) in message.chunks.iter().enumerate() {
                    if cursors.len() <= chunk_index {
                        cursors.push(BlockCursor::default());
                    }
                    let (content, kind) = match chunk {
                        AssistantMessageChunk::Message { block, .. } => (block, ChunkKind::Agent),
                        AssistantMessageChunk::Thought { block, .. } => (block, ChunkKind::Thought),
                    };
                    if let Some(cursor) = cursors.get_mut(chunk_index) {
                        sync_blocks(cursor, content, kind, updates);
                    }
                }
                false
            }
            (AgentThreadEntry::ToolCall(call), MirroredEntry::ToolCall(sent)) => {
                let call = tool_call(call, cx);
                let fields = changed_fields(sent, &call);
                if fields != acp::ToolCallUpdateFields::new() {
                    updates.push(acp::SessionUpdate::ToolCallUpdate(
                        acp::ToolCallUpdate::new(call.tool_call_id.clone(), fields),
                    ));
                    *sent = call;
                }
                false
            }
            (_, MirroredEntry::Other) => false,
            // The entry at this index was replaced by one of another kind. Devices can't remove
            // what they were sent, so only follow the entry from here on.
            _ => true,
        };
        if replaced {
            *mirrored = MirroredEntry::Other;
        }
    }
}

fn sync_blocks(
    cursor: &mut BlockCursor,
    content: &MessageContent,
    kind: ChunkKind,
    updates: &mut Vec<acp::SessionUpdate>,
) {
    let blocks = content.source_blocks();
    if let Some(acp_v2::ContentBlock::Text(text)) = cursor
        .sent_blocks
        .checked_sub(1)
        .and_then(|index| blocks.get(index))
        && let Some(delta) = text.text.get(cursor.sent_text_len..)
        && !delta.is_empty()
    {
        updates.push(chunk(
            kind,
            acp::ContentBlock::Text(acp::TextContent::new(delta)),
        ));
        cursor.sent_text_len = text.text.len();
    }
    for block in blocks.iter().skip(cursor.sent_blocks) {
        match acp_thread::content::to_v1(block.clone()) {
            Ok(block) => updates.push(chunk(kind, block)),
            Err(error) => log::debug!("Not sending a content block to a Paired Device: {error:#}"),
        }
        cursor.sent_text_len = match block {
            acp_v2::ContentBlock::Text(text) => text.text.len(),
            _ => 0,
        };
        cursor.sent_blocks += 1;
    }
}

fn chunk(kind: ChunkKind, block: acp::ContentBlock) -> acp::SessionUpdate {
    let chunk = acp::ContentChunk::new(block);
    match kind {
        ChunkKind::User => acp::SessionUpdate::UserMessageChunk(chunk),
        ChunkKind::Agent => acp::SessionUpdate::AgentMessageChunk(chunk),
        ChunkKind::Thought => acp::SessionUpdate::AgentThoughtChunk(chunk),
    }
}

fn tool_call(call: &ToolCall, cx: &App) -> acp::ToolCall {
    acp::ToolCall::new(
        acp::ToolCallId::new(call.id.0.clone()),
        call.label.read(cx).source().to_string(),
    )
    .name(call.name.as_ref().map(ToString::to_string))
    .kind(tool_kind(call.kind()))
    .status(match call.status() {
        ToolCallStatus::Pending | ToolCallStatus::WaitingForConfirmation => {
            acp::ToolCallStatus::Pending
        }
        ToolCallStatus::InProgress | ToolCallStatus::Paused => acp::ToolCallStatus::InProgress,
        ToolCallStatus::Completed => acp::ToolCallStatus::Completed,
        ToolCallStatus::Failed | ToolCallStatus::Rejected | ToolCallStatus::Canceled => {
            acp::ToolCallStatus::Failed
        }
    })
    .content(
        call.content()
            .iter()
            .flat_map(|content| tool_call_content(content, cx))
            .collect(),
    )
    .locations(
        call.locations
            .iter()
            .map(|location| acp::ToolCallLocation::new(location.path.clone()).line(location.line))
            .collect(),
    )
    .raw_input(call.raw_input.clone())
    .raw_output(call.raw_output.clone())
}

fn tool_kind(kind: &acp_v2::ToolKind) -> acp::ToolKind {
    // Both protocol versions name the kinds the same way.
    serde_json::to_value(kind)
        .and_then(serde_json::from_value)
        .unwrap_or_default()
}

/// Tool call content a device can show. Terminals aren't carried yet.
fn tool_call_content(content: &ToolCallContent, cx: &App) -> Vec<acp::ToolCallContent> {
    match content {
        ToolCallContent::Text { fragments, .. } => {
            let text = fragments
                .iter()
                .map(|fragment| fragment.content.text.as_str())
                .collect::<String>();
            vec![text_content(text)]
        }
        ToolCallContent::ContentBlock { block, .. } => {
            vec![text_content(block.to_markdown(cx).to_string())]
        }
        ToolCallContent::Diff(diff) => {
            let diff = diff.read(cx);
            let Some(path) = diff.file_path(cx) else {
                return Vec::new();
            };
            vec![acp::ToolCallContent::Diff(
                acp::Diff::new(path, diff.new_text(cx)).old_text(
                    diff.base_text_exists()
                        .then(|| diff.base_text().to_string()),
                ),
            )]
        }
        ToolCallContent::LegacyDiff { source, .. } => {
            vec![acp::ToolCallContent::Diff(source.clone())]
        }
        ToolCallContent::DiffPatch { source, render } => {
            diff_patch_content(source, render).unwrap_or_else(|| {
                // A patch Zed can't split into hunks still shows, as the agent panel shows it.
                vec![text_content(content.to_markdown(cx))]
            })
        }
        ToolCallContent::Terminal { .. }
        | ToolCallContent::SessionReference(_)
        | ToolCallContent::Other { .. } => Vec::new(),
    }
}

/// A v2 patch as v1 diffs, one per hunk, each holding just the lines the hunk changes. ACP v1
/// diffs carry whole files, which a patch doesn't have. `None` when the patch has no hunks Zed
/// could read.
fn diff_patch_content(
    source: &acp_v2::Diff,
    render: &DiffPatch,
) -> Option<Vec<acp::ToolCallContent>> {
    if render.fallback.is_some() || render.files.iter().all(|file| file.hunks.is_empty()) {
        return None;
    }
    let mut contents = Vec::new();
    for file in &render.files {
        let Some(change) = source.changes.get(file.change_index) else {
            continue;
        };
        let (path, is_new) = match &change.operation {
            acp_v2::DiffChangeOperation::Add(change) => (change.path.0.clone(), true),
            acp_v2::DiffChangeOperation::Delete(change)
            | acp_v2::DiffChangeOperation::Modify(change) => (change.path.0.clone(), false),
            acp_v2::DiffChangeOperation::Move(change)
            | acp_v2::DiffChangeOperation::Copy(change) => (change.path.0.clone(), false),
            _ => {
                contents.push(text_content(acp_thread::diff_change_label(change)));
                continue;
            }
        };
        if file.hunks.is_empty() {
            contents.push(text_content(acp_thread::diff_change_label(change)));
        }
        for hunk in &file.hunks {
            contents.push(acp::ToolCallContent::Diff(
                acp::Diff::new(path.clone(), hunk.new_text.to_string())
                    .old_text((!is_new).then(|| hunk.old_text.to_string())),
            ));
        }
    }
    Some(contents)
}

fn text_content(text: String) -> acp::ToolCallContent {
    acp::ToolCallContent::Content(acp::Content::new(acp::ContentBlock::Text(
        acp::TextContent::new(text),
    )))
}

fn changed_fields(sent: &acp::ToolCall, call: &acp::ToolCall) -> acp::ToolCallUpdateFields {
    let mut fields = acp::ToolCallUpdateFields::new();
    if sent.title != call.title {
        fields = fields.title(call.title.clone());
    }
    if sent.kind != call.kind {
        fields = fields.kind(call.kind);
    }
    if sent.status != call.status {
        fields = fields.status(call.status);
    }
    if sent.content != call.content {
        fields = fields.content(call.content.clone());
    }
    if sent.locations != call.locations {
        fields = fields.locations(call.locations.clone());
    }
    if sent.raw_input != call.raw_input {
        fields = fields.raw_input(call.raw_input.clone());
    }
    if sent.raw_output != call.raw_output {
        fields = fields.raw_output(call.raw_output.clone());
    }
    fields
}
