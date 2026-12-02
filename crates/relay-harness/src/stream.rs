use std::collections::BTreeMap;

use relay_protocol::{
    AssistantContent, DecodeError, Error, IncompleteStream, MetadataScope, Request, Response,
    StreamDelta, StreamEvent, StreamItem,
};
use serde_json::Value;

pub(super) fn assemble(request: &Request, events: &[StreamEvent]) -> Result<Response, Error> {
    let Some((first, rest)) = events.split_first() else {
        return Err(incomplete("stream ended without a start"));
    };
    let StreamEvent::Start {
        response_id,
        provider_id,
        created_at,
        model,
    } = first
    else {
        return Err(invalid("/events/0", "expected a stream start"));
    };
    let mut model = model.as_ref().unwrap_or(&request.model);
    let mut items = Vec::<Item>::new();
    let mut stop = None;
    for (offset, event) in rest.iter().enumerate() {
        if stop.is_some() {
            return Err(invalid(
                format!("/events/{}", offset + 1),
                "event after stop",
            ));
        }
        match event {
            StreamEvent::Start { .. } => {
                return Err(invalid(
                    format!("/events/{}", offset + 1),
                    "duplicate start",
                ));
            }
            StreamEvent::Metadata(MetadataScope::Response { model: update, .. }) => {
                if let Some(update) = update {
                    model = update;
                }
            }
            StreamEvent::ItemStart {
                index,
                id,
                provider_id,
                item,
            } => {
                if items
                    .last()
                    .is_some_and(|previous| previous.index >= *index)
                {
                    return Err(invalid(
                        format!("/items/{index}"),
                        "item start out of order",
                    ));
                }
                items.push(Item::new(*index, id, provider_id, item));
            }
            StreamEvent::Metadata(MetadataScope::Item {
                index,
                provider_id,
                call_id,
                name,
            }) => {
                let item = open_item(&mut items, *index)?;
                if let Some(provider_id) = provider_id {
                    item.provider_id = Some(provider_id.clone());
                }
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
            }
            StreamEvent::Delta { index, delta } => open_item(&mut items, *index)?.update(delta)?,
            StreamEvent::ItemEnd { index } => open_item(&mut items, *index)?.ended = true,
            StreamEvent::Stop { stop_reason, usage } => stop = Some((stop_reason, usage)),
        }
    }
    let Some((stop_reason, usage)) = stop else {
        return Err(incomplete("stream ended without a stop"));
    };
    let mut content = Vec::new();
    for item in items {
        item.finish(&mut content)?;
    }

    Ok(Response {
        version: request.version,
        id: response_id.clone(),
        provider_id: provider_id.clone(),
        created_at: *created_at,
        model: model.clone(),
        content,
        stop_reason: stop_reason.clone(),
        usage: usage.clone(),
    })
}

fn open_item(items: &mut [Item], index: u32) -> Result<&mut Item, Error> {
    items
        .binary_search_by_key(&index, |item| item.index)
        .ok()
        .and_then(|position| items.get_mut(position))
        .filter(|item| !item.ended)
        .ok_or_else(|| invalid(format!("/items/{index}"), "expected an open item"))
}

struct Item {
    index: u32,
    id: String,
    provider_id: Option<String>,
    content: ItemContent,
    unknown: Vec<Value>,
    ended: bool,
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
    fn new(index: u32, id: &str, provider_id: &Option<String>, kind: &StreamItem) -> Self {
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
            index,
            id: id.to_owned(),
            provider_id: provider_id.clone(),
            content,
            unknown: Vec::new(),
            ended: false,
        }
    }

    fn update(&mut self, delta: &StreamDelta) -> Result<(), Error> {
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
                return Err(invalid(
                    format!("/items/{}", self.index),
                    "mismatched delta",
                ));
            }
        }
        Ok(())
    }

    fn finish(self, output: &mut Vec<AssistantContent>) -> Result<(), Error> {
        if !self.ended {
            return Err(incomplete(format!(
                "stream stopped with item {} open",
                self.index
            )));
        }
        let Self {
            index,
            id,
            provider_id,
            content,
            unknown,
            ..
        } = self;
        if matches!(content, ItemContent::Unknown) {
            output.push(unknown_content(id, provider_id, unknown));
            return Ok(());
        }
        let unknown = (!unknown.is_empty())
            .then(|| unknown_content(format!("{id}:unknown"), provider_id.clone(), unknown));
        output.push(match content {
            ItemContent::Text(text) => AssistantContent::Text {
                id,
                provider_id,
                text,
                cache_control: None,
            },
            ItemContent::ToolCall {
                call_id: Some(call_id),
                name: Some(name),
                arguments,
            } => AssistantContent::ToolCall {
                id,
                provider_id,
                call_id,
                name,
                arguments,
                cache_control: None,
            },
            ItemContent::ToolCall { .. } => {
                return Err(invalid(
                    format!("/items/{index}"),
                    "missing tool call ID or name",
                ));
            }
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
            ItemContent::Unknown => return Ok(()),
        });
        output.extend(unknown);
        Ok(())
    }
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
