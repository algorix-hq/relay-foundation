use std::collections::BTreeMap;

use relay_protocol::{
    AssistantContent, DecodeError, Error, IncompleteStream, MetadataScope, Request, Response,
    StopReason, StreamDelta, StreamEvent, StreamItem, Timestamp, Usage, Version,
};
use serde_json::Value;

use crate::{CompletedItem, PartialItem};

pub(super) struct Assembly {
    version: Version,
    model: String,
    start: Option<Start>,
    items: BTreeMap<u32, ItemState>,
    stop: Option<(StopReason, Option<Usage>)>,
}

struct Start {
    id: String,
    provider_id: Option<String>,
    created_at: Timestamp,
}

impl Assembly {
    pub(super) fn new(request: &Request) -> Self {
        Self {
            version: request.version,
            model: request.model.clone(),
            start: None,
            items: BTreeMap::new(),
            stop: None,
        }
    }

    pub(super) fn push(
        &mut self,
        event: &StreamEvent,
        offset: usize,
    ) -> Result<Option<CompletedItem<'_>>, Error> {
        if self.stop.is_some() {
            return Err(invalid(format!("/events/{offset}"), "event after stop"));
        }
        if self.start.is_none() && !matches!(event, StreamEvent::Start { .. }) {
            return Err(invalid("/events/0", "expected a stream start"));
        }

        match event {
            StreamEvent::Start {
                response_id,
                provider_id,
                created_at,
                model,
            } => {
                if self.start.is_some() {
                    return Err(invalid(format!("/events/{offset}"), "duplicate start"));
                }
                self.start = Some(Start {
                    id: response_id.clone(),
                    provider_id: provider_id.clone(),
                    created_at: *created_at,
                });
                if let Some(model) = model {
                    self.model.clone_from(model);
                }
            }
            StreamEvent::Metadata(MetadataScope::Response { model: update, .. }) => {
                if let Some(update) = update {
                    self.model.clone_from(update);
                }
            }
            StreamEvent::ItemStart {
                index,
                id,
                provider_id,
                item,
            } => {
                if self
                    .items
                    .last_key_value()
                    .is_some_and(|(last, _)| last >= index)
                {
                    return Err(invalid(
                        format!("/items/{index}"),
                        "item start out of order",
                    ));
                }
                self.items
                    .insert(*index, ItemState::Open(Item::new(id, provider_id, item)));
            }
            StreamEvent::Metadata(MetadataScope::Item {
                index,
                provider_id,
                call_id,
                name,
            }) => {
                let item = self.open_item(*index)?;
                if let ItemContent::ToolCall {
                    call_id: current_id,
                    name: current_name,
                    ..
                } = &mut item.content
                {
                    if let Some(call_id) = call_id {
                        *current_id = Some(call_id.clone());
                    }
                    if let Some(name) = name {
                        *current_name = Some(name.clone());
                    }
                } else if call_id.is_some() || name.is_some() {
                    return Err(invalid(
                        format!("/items/{index}"),
                        "unexpected tool metadata",
                    ));
                }
                if let Some(provider_id) = provider_id {
                    item.provider_id = Some(provider_id.clone());
                }
            }
            StreamEvent::Delta { index, delta } => self.open_item(*index)?.update(*index, delta)?,
            StreamEvent::ItemEnd { index } => {
                if !matches!(self.items.get(index), Some(ItemState::Open(_))) {
                    return Err(expected_open(*index));
                }
                let Some(ItemState::Open(item)) = self.items.remove(index) else {
                    return Err(expected_open(*index));
                };
                if !item.has_required_metadata() {
                    // The legacy response validates terminal item state only after a clean EOF.
                    self.items.insert(*index, ItemState::InvalidEnd(item));
                    return Ok(None);
                }
                let content = self
                    .items
                    .entry(*index)
                    .or_insert_with(|| ItemState::Complete(item.into_content()));
                if let ItemState::Complete(content) = content {
                    return Ok(Some(CompletedItem {
                        index: *index,
                        content,
                    }));
                }
            }
            StreamEvent::Stop { stop_reason, usage } => {
                self.stop = Some((stop_reason.clone(), usage.clone()));
            }
        }
        Ok(None)
    }

    fn open_item(&mut self, index: u32) -> Result<&mut Item, Error> {
        match self.items.get_mut(&index) {
            Some(ItemState::Open(item)) => Ok(item),
            _ => Err(expected_open(index)),
        }
    }

    pub(super) fn finish(&mut self) -> Result<Response, Error> {
        let start = self
            .start
            .as_ref()
            .ok_or_else(|| incomplete("stream ended without a start"))?;
        let (stop_reason, usage) = self
            .stop
            .as_ref()
            .ok_or_else(|| incomplete("stream ended without a stop"))?;
        for (index, item) in &self.items {
            match item {
                ItemState::Open(_) => {
                    return Err(incomplete(format!("stream stopped with item {index} open")));
                }
                ItemState::InvalidEnd(_) => {
                    return Err(invalid(
                        format!("/items/{index}"),
                        "missing tool call ID or name",
                    ));
                }
                ItemState::Complete(_) => {}
            }
        }

        let content = std::mem::take(&mut self.items)
            .into_values()
            .filter_map(|item| match item {
                ItemState::Complete(content) => Some(content),
                _ => None,
            })
            .flatten()
            .collect();
        Ok(Response {
            version: self.version,
            id: start.id.clone(),
            provider_id: start.provider_id.clone(),
            created_at: start.created_at,
            model: std::mem::take(&mut self.model),
            content,
            stop_reason: stop_reason.clone(),
            usage: usage.clone(),
        })
    }

    pub(super) fn into_partial(self) -> Vec<PartialItem> {
        self.items
            .into_iter()
            .map(|(index, item)| {
                let (content, complete) = match item {
                    ItemState::Complete(content) => (content, true),
                    ItemState::Open(item) | ItemState::InvalidEnd(item) => {
                        (item.into_content(), false)
                    }
                };
                PartialItem {
                    index,
                    content,
                    complete,
                }
            })
            .collect()
    }
}

enum ItemState {
    Open(Item),
    InvalidEnd(Item),
    Complete(Vec<AssistantContent>),
}

struct Item {
    id: String,
    provider_id: Option<String>,
    content: ItemContent,
    unknown: Vec<Value>,
}

enum ItemContent {
    Text(String),
    ToolCall {
        call_id: Option<String>,
        name: Option<String>,
        arguments: String,
    },
    Reasoning {
        text: Option<String>,
        summary: BTreeMap<u32, String>,
        opaque: Option<String>,
    },
    Unknown,
}

impl Item {
    fn new(id: &str, provider_id: &Option<String>, kind: &StreamItem) -> Self {
        let content = match kind {
            StreamItem::Text => ItemContent::Text(String::new()),
            StreamItem::ToolCall { call_id, name } => ItemContent::ToolCall {
                call_id: call_id.clone(),
                name: name.clone(),
                arguments: String::new(),
            },
            StreamItem::Reasoning => ItemContent::Reasoning {
                text: None,
                summary: BTreeMap::new(),
                opaque: None,
            },
            StreamItem::Unknown => ItemContent::Unknown,
        };
        Self {
            id: id.to_owned(),
            provider_id: provider_id.clone(),
            content,
            unknown: Vec::new(),
        }
    }

    fn update(&mut self, index: u32, delta: &StreamDelta) -> Result<(), Error> {
        match (&mut self.content, delta) {
            (ItemContent::Text(content), StreamDelta::Text { text }) => content.push_str(text),
            (ItemContent::ToolCall { arguments, .. }, StreamDelta::ToolCallArguments { text }) => {
                arguments.push_str(text);
            }
            (
                ItemContent::Reasoning { text, .. },
                StreamDelta::ReasoningText { text: fragment },
            ) => {
                text.get_or_insert_default().push_str(fragment);
            }
            (
                ItemContent::Reasoning { summary, .. },
                StreamDelta::ReasoningSummary {
                    summary_index,
                    text,
                },
            ) => summary.entry(*summary_index).or_default().push_str(text),
            (ItemContent::Reasoning { opaque, .. }, StreamDelta::ReasoningOpaque { value }) => {
                *opaque = Some(value.clone());
            }
            (_, StreamDelta::Unknown { value }) => self.unknown.push(value.clone()),
            _ => {
                return Err(invalid(format!("/items/{index}"), "mismatched delta"));
            }
        }
        Ok(())
    }

    fn has_required_metadata(&self) -> bool {
        !matches!(
            self.content,
            ItemContent::ToolCall { call_id: None, .. } | ItemContent::ToolCall { name: None, .. }
        )
    }

    fn into_content(self) -> Vec<AssistantContent> {
        let Self {
            id,
            provider_id,
            content,
            unknown,
        } = self;
        let extra = (!matches!(content, ItemContent::Unknown) && !unknown.is_empty())
            .then(|| (format!("{id}:unknown"), provider_id.clone()));
        let primary = match content {
            ItemContent::Text(text) => AssistantContent::Text {
                id,
                provider_id,
                text,
                cache_control: None,
            },
            ItemContent::ToolCall {
                call_id,
                name,
                arguments,
            } => AssistantContent::ToolCall {
                id,
                provider_id,
                call_id: call_id.unwrap_or_default(),
                name: name.unwrap_or_default(),
                arguments,
                cache_control: None,
            },
            ItemContent::Reasoning {
                text,
                summary,
                opaque,
            } => AssistantContent::Reasoning {
                id,
                provider_id,
                text,
                summary: summary.into_values().collect(),
                opaque,
            },
            ItemContent::Unknown => return vec![unknown_content(id, provider_id, unknown)],
        };
        let mut output = vec![primary];
        if let Some((id, provider_id)) = extra {
            output.push(unknown_content(id, provider_id, unknown));
        }
        output
    }
}

fn expected_open(index: u32) -> Error {
    invalid(format!("/items/{index}"), "expected an open item")
}

fn unknown_content(
    id: String,
    provider_id: Option<String>,
    mut values: Vec<Value>,
) -> AssistantContent {
    let value = if values.len() == 1 {
        values.pop().unwrap_or_default()
    } else {
        Value::Array(values)
    };
    AssistantContent::Unknown {
        id,
        provider_id,
        value,
    }
}

fn invalid(path: impl Into<String>, message: impl Into<String>) -> Error {
    DecodeError {
        path: path.into(),
        message: message.into(),
    }
    .into()
}

fn incomplete(message: impl Into<String>) -> Error {
    IncompleteStream {
        message: message.into(),
    }
    .into()
}
