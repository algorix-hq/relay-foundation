use std::collections::{BTreeMap, VecDeque};

use relay_protocol::*;
use serde_json::{Value, json};

use super::{
    reasoning::{
        DetailValue, ReasoningDetail, WireReasoning, append_details, as_decode_error, write_details,
    },
    response::*,
    *,
};
use crate::Frame;

const REASONING_DETAILS_PATH: &str = "/choices/0/delta/reasoning_details";

pub(super) struct Decoder {
    context: DecodeContext,
    reasoning_config: ReasoningConfig,
    response_id: Option<String>,
    model: Option<String>,
    done: bool,
    next_index: u32,
    text: Option<u32>,
    reasoning: Option<u32>,
    reasoning_opaque_seen: bool,
    reasoning_details: DecodedDetails,
    refusal: Option<u32>,
    tools: BTreeMap<u32, DecodedTool>,
    open: Vec<u32>,
    reason: Option<StopReason>,
    usage: Option<Usage>,
}

struct DecodedTool {
    index: u32,
    call_id: Option<String>,
    name: Option<String>,
    unknown: bool,
}

#[derive(Default)]
struct DecodedDetails {
    indexed: Option<bool>,
    entries: BTreeMap<DetailKey, DecodedDetail>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum DetailKind {
    Text,
    Summary,
    Encrypted,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum DetailKey {
    Index(usize),
    Unindexed(DetailKind, usize),
}

struct DecodedDetail {
    index: u32,
    kind: DetailKind,
    opaque: Option<String>,
}

impl Decoder {
    pub(super) fn new(context: DecodeContext, reasoning_config: ReasoningConfig) -> Self {
        Self {
            context,
            reasoning_config,
            response_id: None,
            model: None,
            done: false,
            next_index: 0,
            text: None,
            reasoning: None,
            reasoning_opaque_seen: false,
            reasoning_details: DecodedDetails::default(),
            refusal: None,
            tools: BTreeMap::new(),
            open: Vec::new(),
            reason: None,
            usage: None,
        }
    }

    fn reasoning(&mut self, delta: &Value, out: &mut Vec<StreamEvent>) -> Result<(), BridgeError> {
        let opaque = self
            .reasoning_config
            .decode_opaque(delta, "/choices/0/delta")
            .map_err(as_decode_error)?;
        match self
            .reasoning_config
            .decode(delta, "/choices/0/delta", true)
            .map_err(as_decode_error)?
        {
            WireReasoning::Plain(None) => {}
            WireReasoning::Plain(Some(text)) => {
                if !self.reasoning_details.entries.is_empty() {
                    return Err(decode_error(
                        REASONING_DETAILS_PATH,
                        "plain reasoning requires matching details in the same delta",
                    ));
                }
                let index = match self.reasoning {
                    Some(index) => index,
                    None => {
                        let index = self.start_item(StreamItem::Reasoning, out)?;
                        self.reasoning = Some(index);
                        index
                    }
                };
                out.push(StreamEvent::Delta {
                    index,
                    delta: StreamDelta::ReasoningText { text: text.into() },
                });
            }
            WireReasoning::Details(details) => {
                if self.reasoning.is_some() {
                    return Err(decode_error(
                        REASONING_DETAILS_PATH,
                        "structured details follow a plain-only reasoning delta",
                    ));
                }
                self.reasoning_details(details, out)?;
            }
        }
        if let Some(opaque) = opaque {
            self.reasoning_opaque(opaque, out)?;
        }
        Ok(())
    }

    fn reasoning_opaque(
        &mut self,
        opaque: &str,
        out: &mut Vec<StreamEvent>,
    ) -> Result<(), BridgeError> {
        let path = format!("/choices/0/delta/{}", super::reasoning::OPAQUE_FIELD);
        if !self.reasoning_details.entries.is_empty() {
            return Err(decode_error(
                &path,
                "reasoning opaque carrier cannot accompany reasoning details",
            ));
        }
        if self.reasoning_opaque_seen {
            return Err(decode_error(&path, "reasoning opaque carrier repeated"));
        }
        let index = match self.reasoning {
            Some(index) => index,
            None => {
                let index = self.start_item(StreamItem::Reasoning, out)?;
                self.reasoning = Some(index);
                index
            }
        };
        self.reasoning_opaque_seen = true;
        out.push(StreamEvent::Delta {
            index,
            delta: StreamDelta::ReasoningOpaque {
                value: opaque.into(),
            },
        });
        Ok(())
    }

    fn reasoning_details(
        &mut self,
        details: Vec<ReasoningDetail<'_>>,
        out: &mut Vec<StreamEvent>,
    ) -> Result<(), BridgeError> {
        let mut unindexed_positions = BTreeMap::new();
        for (position, detail) in details.into_iter().enumerate() {
            let path = format!("{REASONING_DETAILS_PATH}/{position}");
            let (kind, delta, opaque) = match detail.value {
                DetailValue::Text { text, signature } => (
                    DetailKind::Text,
                    text.map(|text| StreamDelta::ReasoningText { text: text.into() }),
                    signature,
                ),
                DetailValue::Summary(summary) => (
                    DetailKind::Summary,
                    Some(StreamDelta::ReasoningSummary {
                        summary_index: 0,
                        text: summary.into(),
                    }),
                    None,
                ),
                DetailValue::Encrypted(data) => (DetailKind::Encrypted, None, Some(data)),
            };
            let indexed = detail.index.is_some();
            if *self.reasoning_details.indexed.get_or_insert(indexed) != indexed {
                return Err(decode_error(
                    &path,
                    "cannot mix indexed and unindexed reasoning details",
                ));
            }
            let key = match detail.index {
                Some(index) => DetailKey::Index(index),
                None => {
                    let position = unindexed_positions.entry(kind).or_insert(0);
                    let key = DetailKey::Unindexed(kind, *position);
                    *position += 1;
                    key
                }
            };
            if !self.reasoning_details.entries.contains_key(&key) {
                if indexed
                    && self
                        .reasoning_details
                        .entries
                        .last_key_value()
                        .is_some_and(|(last, _)| *last > key)
                {
                    return Err(decode_error(
                        &path,
                        "new reasoning detail indices must arrive in order",
                    ));
                }
                if kind == DetailKind::Text && delta.is_none() {
                    return Err(decode_error(&path, "signature update requires prior text"));
                }
                let index = self.start_item(StreamItem::Reasoning, out)?;
                self.reasoning_details.entries.insert(
                    key,
                    DecodedDetail {
                        index,
                        kind,
                        opaque: None,
                    },
                );
            }
            let entry = self
                .reasoning_details
                .entries
                .get_mut(&key)
                .ok_or_else(|| decode_error(&path, "reasoning detail state missing"))?;
            if entry.kind != kind {
                return Err(decode_error(&path, "reasoning detail type changed"));
            }
            if let Some(opaque) = opaque
                && entry
                    .opaque
                    .as_deref()
                    .is_some_and(|previous| previous != opaque)
            {
                return Err(decode_error(&path, "reasoning opaque value changed"));
            }
            if let Some(delta) = delta {
                out.push(StreamEvent::Delta {
                    index: entry.index,
                    delta,
                });
            }
            if let Some(opaque) = opaque.filter(|_| entry.opaque.is_none()) {
                entry.opaque = Some(opaque.into());
                out.push(StreamEvent::Delta {
                    index: entry.index,
                    delta: StreamDelta::ReasoningOpaque {
                        value: opaque.into(),
                    },
                });
            }
        }
        Ok(())
    }

    fn start_item(
        &mut self,
        item: StreamItem,
        out: &mut Vec<StreamEvent>,
    ) -> Result<u32, BridgeError> {
        let index = self.next_index;
        self.next_index = index
            .checked_add(1)
            .ok_or_else(|| decode_error("/choices/0/delta", "too many content items"))?;
        let response_id = self
            .response_id
            .as_ref()
            .ok_or_else(|| decode_error("/id", "Start required before items"))?;
        out.push(StreamEvent::ItemStart {
            index,
            id: format!("{response_id}:{index}"),
            provider_id: None,
            item,
        });
        self.open.push(index);
        Ok(index)
    }

    fn tool(&mut self, call: &Value, out: &mut Vec<StreamEvent>) -> Result<(), BridgeError> {
        let wire_index: u32 = read(&call["index"], "/choices/0/delta/tool_calls/index")?;
        let path = format!("/choices/0/delta/tool_calls/{wire_index}");
        let call_id: Option<String> = read(&call["id"], &format!("{path}/id"))?;
        let name: Option<String> =
            read(&call["function"]["name"], &format!("{path}/function/name"))?;
        if !self.tools.contains_key(&wire_index) {
            let unknown = call.get("type").is_some_and(|kind| kind != "function");
            let item = if unknown {
                StreamItem::Unknown
            } else {
                StreamItem::ToolCall {
                    call_id: call_id.clone(),
                    name: name.clone(),
                }
            };
            let index = self.start_item(item, out)?;
            self.tools.insert(
                wire_index,
                DecodedTool {
                    index,
                    call_id: call_id.clone(),
                    name: name.clone(),
                    unknown,
                },
            );
        }
        let tool = self
            .tools
            .get_mut(&wire_index)
            .ok_or_else(|| decode_error(&path, "tool state missing"))?;
        if tool.unknown {
            out.push(StreamEvent::Delta {
                index: tool.index,
                delta: StreamDelta::Unknown {
                    value: call.clone(),
                },
            });
            return Ok(());
        }
        if call.get("type").is_some_and(|kind| kind != "function") || call.get("custom").is_some() {
            return Err(decode_error(&path, "tool kind changed after item start"));
        }
        let call_id = call_id.filter(|call_id| tool.call_id.as_ref() != Some(call_id));
        let name = name.filter(|name| tool.name.as_ref() != Some(name));
        if call_id.is_some() || name.is_some() {
            if let Some(call_id) = &call_id {
                tool.call_id = Some(call_id.clone());
            }
            if let Some(name) = &name {
                tool.name = Some(name.clone());
            }
            out.push(StreamEvent::Metadata(MetadataScope::Item {
                index: tool.index,
                provider_id: None,
                call_id,
                name,
            }));
        }
        if let Some(text) = read::<Option<String>>(
            &call["function"]["arguments"],
            &format!("{path}/function/arguments"),
        )? {
            out.push(StreamEvent::Delta {
                index: tool.index,
                delta: StreamDelta::ToolCallArguments { text },
            });
        }
        Ok(())
    }
}

impl StreamDecoder for Decoder {
    fn push(&mut self, frame: Frame, out: &mut Vec<StreamEvent>) -> Result<(), BridgeError> {
        if self.done {
            return Err(decode_error("", "frame after [DONE]"));
        }
        if frame.data.trim() == "[DONE]" {
            let stop_reason = self.reason.clone().ok_or_else(|| {
                decode_error("/choices/0/finish_reason", "[DONE] without finish_reason")
            })?;
            for index in self.open.drain(..) {
                out.push(StreamEvent::ItemEnd { index });
            }
            out.push(StreamEvent::Stop {
                stop_reason,
                usage: self.usage.clone(),
            });
            self.done = true;
            return Ok(());
        }
        let value: Value =
            serde_json::from_str(&frame.data).map_err(|e| decode_error("", e.to_string()))?;
        if value.get("error").is_some() {
            return Err(decode_error(
                "/error",
                "error payload should have been removed by the adapter",
            ));
        }
        let provider_created_at = read(&value["created"], "/created")?;
        if value["object"] != "chat.completion.chunk" {
            return Err(decode_error("/object", "expected chat.completion.chunk"));
        }
        let (id, provider_id) = response_identity(&value, &self.context)?;
        let model: String = read(&value["model"], "/model")?;
        let choices: Vec<Value> = read(&value["choices"], "/choices")?;
        if choices.len() > 1 {
            return Err(decode_error("/choices", "multiple choices are unsupported"));
        }
        if self.response_id.is_none() {
            out.push(StreamEvent::Start {
                response_id: id.clone(),
                provider_id,
                created_at: Timestamp {
                    observed_at: self.context.observed_at,
                    provider_created_at,
                },
                model: Some(model.clone()),
            });
            self.response_id = Some(id);
            self.model = Some(model.clone());
        } else if self.model.as_ref() != Some(&model) {
            out.push(StreamEvent::Metadata(MetadataScope::Response {
                usage: None,
                model: Some(model.clone()),
            }));
            self.model = Some(model);
        }
        if let Some(usage) = decode_usage(&value["usage"])? {
            self.usage = Some(usage);
        }
        let Some(choice) = choices.first() else {
            return Ok(());
        };
        let delta = &choice["delta"];
        if !delta.is_object() {
            return Err(decode_error(
                "/choices/0/delta",
                "required delta object missing",
            ));
        }
        if let Some(reason) =
            read::<Option<String>>(&choice["finish_reason"], "/choices/0/finish_reason")?
        {
            self.reason = Some(stop_reason(&reason));
        }
        self.reasoning(delta, out)?;
        if let Some(text) = read::<Option<String>>(&delta["content"], "/choices/0/delta/content")? {
            let index = match self.text {
                Some(index) => index,
                None => {
                    let index = self.start_item(StreamItem::Text, out)?;
                    self.text = Some(index);
                    index
                }
            };
            out.push(StreamEvent::Delta {
                index,
                delta: StreamDelta::Text { text },
            });
        }
        if delta["refusal"].is_string() || delta.get("function_call").is_some() {
            let index = match self.refusal {
                Some(index) => index,
                None => {
                    let index = self.start_item(StreamItem::Unknown, out)?;
                    self.refusal = Some(index);
                    index
                }
            };
            let mut value = serde_json::Map::new();
            if delta["refusal"].is_string() {
                value.insert("refusal".into(), delta["refusal"].clone());
            }
            if let Some(call) = delta.get("function_call") {
                value.insert("function_call".into(), call.clone());
            }
            let value = Value::Object(value);
            out.push(StreamEvent::Delta {
                index,
                delta: StreamDelta::Unknown { value },
            });
        }
        if let Some(calls) = delta.get("tool_calls") {
            for call in read::<Vec<Value>>(calls, "/choices/0/delta/tool_calls")? {
                self.tool(&call, out)?;
            }
        }
        Ok(())
    }

    fn finish(&mut self, _out: &mut Vec<StreamEvent>) -> Result<(), BridgeError> {
        if !self.done {
            return Err(IncompleteStream {
                message: "Chat Completions stream ended without [DONE]".into(),
            }
            .into());
        }
        Ok(())
    }
}

pub(super) struct Encoder {
    options: ConversionOptions,
    reasoning_config: ReasoningConfig,
    header: Option<Value>,
    items: BTreeMap<u32, EncodedItem>,
    next_tool_index: u32,
    next_detail_index: usize,
    stopped: bool,
    pending: VecDeque<PendingFrame>,
}

enum PendingFrame {
    Wire {
        reasoning_index: Option<u32>,
        frame: Frame,
    },
    Details {
        index: u32,
        header: Value,
    },
}

struct EncodedItem {
    kind: EncodedKind,
    ended: bool,
}
enum EncodedKind {
    Text,
    Tool(u32),
    Reasoning {
        has_text: bool,
        lost: Option<&'static str>,
    },
    ReasoningDetails(BufferedReasoning),
    Omitted(LossScope),
}

#[derive(Default)]
struct BufferedReasoning {
    text: Option<String>,
    summaries: BTreeMap<u32, String>,
    opaque: Option<String>,
}

impl Encoder {
    pub(super) fn new(options: ConversionOptions, reasoning_config: ReasoningConfig) -> Self {
        Self {
            options,
            reasoning_config,
            header: None,
            items: BTreeMap::new(),
            next_tool_index: 0,
            next_detail_index: 0,
            stopped: false,
            pending: VecDeque::new(),
        }
    }

    fn chunk(
        &self,
        choices: Value,
        usage: Option<Value>,
        out: &mut Vec<Frame>,
    ) -> Result<(), BridgeError> {
        let mut chunk = self
            .header
            .clone()
            .ok_or_else(|| invalid("", "Start required before stream content"))?;
        chunk["choices"] = choices;
        if let Some(usage) = usage {
            chunk["usage"] = usage;
        }
        out.push(Frame {
            event: None,
            data: chunk.to_string(),
        });
        Ok(())
    }

    fn delta(&self, delta: Value, out: &mut Vec<Frame>) -> Result<(), BridgeError> {
        self.chunk(delta_choices(delta), None, out)
    }
}

fn delta_choices(delta: Value) -> Value {
    json!([{"index":0,"delta":delta,"finish_reason":null}])
}

impl Encoder {
    fn encode(
        &mut self,
        event: &StreamEvent,
        out: &mut Vec<Frame>,
        losses: &mut Vec<ConversionLoss>,
    ) -> Result<(), BridgeError> {
        if self.stopped {
            return Err(invalid("", "event after Stop"));
        }
        match event {
            StreamEvent::Start {
                response_id,
                created_at,
                model,
                ..
            } => {
                if self.header.is_some() {
                    return Err(invalid("", "duplicate Start"));
                }
                let model = model
                    .as_ref()
                    .ok_or_else(|| unrepresentable("/model", "required model missing"))?;
                let created = created_at
                    .provider_created_at
                    .unwrap_or(created_at.observed_at);
                self.header = Some(
                    json!({"id":response_id,"model":model,"created":created,"object":"chat.completion.chunk"}),
                );
                self.delta(json!({"role":"assistant"}), out)?;
            }
            StreamEvent::Metadata(scope) => {
                if self.header.is_none() {
                    return Err(invalid("", "Start required before metadata"));
                }
                match scope {
                    MetadataScope::Response { model, .. } => {
                        if let Some(model) = model {
                            if let Some(header) = &mut self.header {
                                header["model"] = json!(model);
                            }
                            self.chunk(json!([]), None, out)?;
                        }
                    }
                    MetadataScope::Item {
                        index,
                        provider_id,
                        call_id,
                        name,
                    } => {
                        let path = format!("/items/{index}");
                        let item = self
                            .items
                            .get(index)
                            .ok_or_else(|| invalid(&path, "metadata requires a started item"))?;
                        if call_id.is_some() || name.is_some() {
                            let EncodedKind::Tool(wire_index) = item.kind else {
                                return Err(invalid(&path, "tool metadata requires a tool call"));
                            };
                            let mut call = json!({"index":wire_index,"function":{}});
                            if let Some(call_id) = call_id {
                                call["id"] = json!(call_id);
                            }
                            if let Some(name) = name {
                                call["function"]["name"] = json!(name);
                            }
                            self.delta(json!({"tool_calls":[call]}), out)?;
                        }
                        if provider_id.is_some()
                            && matches!(
                                item.kind,
                                EncodedKind::Reasoning { .. } | EncodedKind::ReasoningDetails(_)
                            )
                        {
                            if item.ended {
                                return Err(invalid(&path, "metadata requires an open item"));
                            }
                            let streamed =
                                matches!(item.kind, EncodedKind::Reasoning { has_text: true, .. });
                            if streamed {
                                if !self.options.allow_loss.contains(&LossScope::Reasoning) {
                                    return Err(unrepresentable(
                                        &path,
                                        "no Chat Completions representation",
                                    ));
                                }
                                if let Some(EncodedItem {
                                    kind: EncodedKind::Reasoning { lost, .. },
                                    ..
                                }) = self.items.get_mut(index)
                                {
                                    lost.get_or_insert("provider_id");
                                }
                            } else {
                                omit(&self.options, losses, LossScope::Reasoning, &path)?;
                                if let Some(item) = self.items.get_mut(index) {
                                    item.kind = EncodedKind::Omitted(LossScope::Reasoning);
                                }
                            }
                        }
                    }
                }
            }
            StreamEvent::ItemStart {
                index,
                provider_id,
                item,
                ..
            } => {
                let header = self
                    .header
                    .as_ref()
                    .ok_or_else(|| invalid("", "Start required before stream content"))?;
                let path = format!("/items/{index}");
                if self.items.contains_key(index) {
                    return Err(invalid(&path, "duplicate item index"));
                }
                if usize::try_from(*index).ok() != Some(self.items.len()) {
                    return Err(invalid(&path, "index must follow ItemStart order"));
                }
                let kind = match item {
                    StreamItem::Text => {
                        self.delta(json!({"content":""}), out)?;
                        EncodedKind::Text
                    }
                    StreamItem::ToolCall { call_id, name } => {
                        let wire_index = self.next_tool_index;
                        self.next_tool_index = wire_index
                            .checked_add(1)
                            .ok_or_else(|| invalid(&path, "too many tools"))?;
                        let mut call = json!({"index":wire_index,"type":"function","function":{}});
                        if let Some(id) = call_id {
                            call["id"] = json!(id);
                        }
                        if let Some(name) = name {
                            call["function"]["name"] = json!(name);
                        }
                        self.delta(json!({"tool_calls":[call]}), out)?;
                        EncodedKind::Tool(wire_index)
                    }
                    StreamItem::Reasoning
                        if self.reasoning_config.details && provider_id.is_none() =>
                    {
                        self.pending.push_back(PendingFrame::Details {
                            index: *index,
                            header: header.clone(),
                        });
                        EncodedKind::ReasoningDetails(BufferedReasoning::default())
                    }
                    StreamItem::Reasoning => {
                        let multiple = self
                            .items
                            .values()
                            .any(|item| matches!(item.kind, EncodedKind::Reasoning { .. }));
                        if !self.reasoning_config.details
                            && let Some(field) = self.reasoning_config.field.name()
                            && provider_id.is_none()
                            && !multiple
                        {
                            self.delta(json!({field:""}), out)?;
                            EncodedKind::Reasoning {
                                has_text: false,
                                lost: None,
                            }
                        } else {
                            omit(&self.options, losses, LossScope::Reasoning, &path)?;
                            EncodedKind::Omitted(LossScope::Reasoning)
                        }
                    }
                    StreamItem::Unknown => {
                        omit(&self.options, losses, LossScope::UnknownContent, &path)?;
                        EncodedKind::Omitted(LossScope::UnknownContent)
                    }
                };
                self.items
                    .insert(*index, EncodedItem { kind, ended: false });
            }
            StreamEvent::Delta { index, delta } => {
                let path = format!("/items/{index}");
                let item = self
                    .items
                    .get_mut(index)
                    .filter(|item| !item.ended)
                    .ok_or_else(|| invalid(&path, "delta requires an open item"))?;
                let delta = match (&mut item.kind, delta) {
                    (EncodedKind::Text, StreamDelta::Text { text }) => {
                        Some(json!({"content":text}))
                    }
                    (EncodedKind::Tool(index), StreamDelta::ToolCallArguments { text }) => {
                        Some(json!({"tool_calls":[{"index":index,"function":{"arguments":text}}]}))
                    }
                    (
                        EncodedKind::Reasoning { has_text, .. },
                        StreamDelta::ReasoningText { text },
                    ) => {
                        *has_text = true;
                        let field = self
                            .reasoning_config
                            .field
                            .name()
                            .ok_or_else(|| invalid(&path, "reasoning field is disabled"))?;
                        Some(json!({field:text}))
                    }
                    (
                        EncodedKind::Reasoning {
                            has_text: true,
                            lost,
                        },
                        StreamDelta::ReasoningSummary { .. },
                    ) => {
                        if !self.options.allow_loss.contains(&LossScope::Reasoning) {
                            return Err(unrepresentable(
                                &path,
                                "no Chat Completions representation",
                            ));
                        }
                        lost.get_or_insert("summary");
                        None
                    }
                    (
                        EncodedKind::ReasoningDetails(detail),
                        StreamDelta::ReasoningText { text },
                    ) => {
                        detail.text.get_or_insert_default().push_str(text);
                        None
                    }
                    (
                        EncodedKind::ReasoningDetails(detail),
                        StreamDelta::ReasoningSummary {
                            summary_index,
                            text,
                        },
                    ) => {
                        detail
                            .summaries
                            .entry(*summary_index)
                            .or_default()
                            .push_str(text);
                        None
                    }
                    (
                        EncodedKind::ReasoningDetails(detail),
                        StreamDelta::ReasoningOpaque { value },
                    ) => {
                        if detail
                            .opaque
                            .as_ref()
                            .is_some_and(|previous| previous != value)
                        {
                            return Err(invalid(
                                &format!("{path}/opaque"),
                                "reasoning opaque value changed",
                            ));
                        }
                        if detail.opaque.is_none() {
                            detail.opaque = Some(value.clone());
                        }
                        None
                    }
                    (EncodedKind::Reasoning { lost, .. }, StreamDelta::ReasoningOpaque { .. }) => {
                        if !self.options.allow_loss.contains(&LossScope::Reasoning) {
                            return Err(unrepresentable(
                                &format!("{path}/opaque"),
                                "no Chat Completions representation",
                            ));
                        }
                        lost.get_or_insert("opaque");
                        None
                    }
                    (
                        kind @ EncodedKind::Reasoning { .. },
                        StreamDelta::ReasoningSummary { .. },
                    ) => {
                        omit(&self.options, losses, LossScope::Reasoning, &path)?;
                        *kind = EncodedKind::Omitted(LossScope::Reasoning);
                        None
                    }
                    (
                        EncodedKind::Omitted(LossScope::Reasoning),
                        StreamDelta::ReasoningText { .. }
                        | StreamDelta::ReasoningSummary { .. }
                        | StreamDelta::ReasoningOpaque { .. },
                    ) => None,
                    (
                        EncodedKind::Omitted(LossScope::UnknownContent),
                        StreamDelta::Unknown { .. },
                    ) => None,
                    _ => return Err(invalid(&path, "delta does not match item kind")),
                };
                if let Some(delta) = delta {
                    self.delta(delta, out)?;
                }
            }
            StreamEvent::ItemEnd { index } => {
                let path = format!("/items/{index}");
                let item = self
                    .items
                    .get_mut(index)
                    .filter(|item| !item.ended)
                    .ok_or_else(|| invalid(&path, "ItemEnd requires an open item"))?;
                match &item.kind {
                    EncodedKind::ReasoningDetails(detail) => {
                        if detail.text.is_none()
                            && detail.opaque.is_none()
                            && detail.summaries.is_empty()
                        {
                            omit(&self.options, losses, LossScope::Reasoning, &path)?;
                            item.kind = EncodedKind::Omitted(LossScope::Reasoning);
                        } else if detail
                            .summaries
                            .keys()
                            .zip(0..)
                            .any(|(actual, expected)| *actual != expected)
                        {
                            return Err(invalid(
                                &path,
                                "reasoning summary indices must be contiguous from zero",
                            ));
                        }
                    }
                    EncodedKind::Reasoning {
                        has_text: false, ..
                    } => {
                        omit(&self.options, losses, LossScope::Reasoning, &path)?;
                        item.kind = EncodedKind::Omitted(LossScope::Reasoning);
                    }
                    EncodedKind::Reasoning {
                        lost: Some(part), ..
                    } => omit(
                        &self.options,
                        losses,
                        LossScope::Reasoning,
                        &format!("{path}/{part}"),
                    )?,
                    _ => {}
                }
                item.ended = true;
            }
            StreamEvent::Stop { stop_reason, usage } => {
                if self.items.values().any(|item| !item.ended) {
                    return Err(invalid("/items", "Stop requires all items to end"));
                }
                let reason = finish_reason(stop_reason)?;
                let usage = usage.as_ref().map(encode_usage).transpose()?;
                self.chunk(
                    json!([{"index":0,"delta":{},"finish_reason":reason}]),
                    None,
                    out,
                )?;
                if let Some(usage) = usage {
                    self.chunk(json!([]), Some(usage), out)?;
                }
                out.push(Frame {
                    event: None,
                    data: "[DONE]".into(),
                });
                self.stopped = true;
            }
        }
        Ok(())
    }
}

impl StreamEncoder for Encoder {
    fn push(
        &mut self,
        event: &StreamEvent,
        out: &mut Vec<Frame>,
        losses: &mut Vec<ConversionLoss>,
    ) -> Result<(), BridgeError> {
        let mut frames = Vec::new();
        let result = self.encode(event, &mut frames, losses);
        let reasoning_index = match event {
            StreamEvent::ItemStart {
                index,
                item: StreamItem::Reasoning,
                ..
            }
            | StreamEvent::Delta {
                index,
                delta: StreamDelta::ReasoningText { .. },
            } => Some(*index),
            _ => None,
        };
        self.pending
            .extend(frames.into_iter().map(|frame| PendingFrame::Wire {
                reasoning_index,
                frame,
            }));
        while let Some(pending) = self.pending.front_mut() {
            if let PendingFrame::Details { index, header } = pending {
                let item = self.items.get_mut(index).ok_or_else(|| {
                    invalid(&format!("/items/{index}"), "reasoning state missing")
                })?;
                if let EncodedKind::ReasoningDetails(detail) = &mut item.kind {
                    if !item.ended {
                        break;
                    }
                    let detail = std::mem::take(detail);
                    let mut details = Vec::new();
                    append_details(
                        &mut details,
                        detail.text.as_deref(),
                        detail.summaries.values(),
                        detail.opaque.as_deref(),
                    );
                    let count = details.len();
                    let mut delta = json!({});
                    write_details(
                        &mut delta,
                        self.reasoning_config.field,
                        details,
                        self.next_detail_index,
                    );
                    self.next_detail_index += count;
                    let mut chunk = std::mem::take(header);
                    chunk["choices"] = delta_choices(delta);
                    out.push(Frame {
                        event: None,
                        data: chunk.to_string(),
                    });
                }
                self.pending.pop_front();
                continue;
            }
            if let PendingFrame::Wire {
                reasoning_index: Some(index),
                ..
            } = pending
            {
                let item = self.items.get(index).ok_or_else(|| {
                    invalid(&format!("/items/{index}"), "reasoning state missing")
                })?;
                if let EncodedKind::Reasoning {
                    has_text: false, ..
                } = item.kind
                    && !item.ended
                {
                    break;
                }
                if matches!(item.kind, EncodedKind::Omitted(LossScope::Reasoning)) {
                    self.pending.pop_front();
                    continue;
                }
            }
            if let Some(PendingFrame::Wire { frame, .. }) = self.pending.pop_front() {
                out.push(frame);
            }
        }
        result
    }

    fn finish(
        &mut self,
        _out: &mut Vec<Frame>,
        _losses: &mut Vec<ConversionLoss>,
    ) -> Result<(), BridgeError> {
        if !self.stopped {
            return Err(invalid("", "stream ended without Stop"));
        }
        Ok(())
    }
}
