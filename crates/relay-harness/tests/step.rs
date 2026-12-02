use std::{
    pin::Pin,
    sync::Mutex,
    task::{Context, Poll},
};

use futures_core::{Stream, future::BoxFuture};
use futures_executor::block_on;
use relay_harness::{Agent, Model, ModelOutput, ModelReply, StepError, ToolRequest};
use relay_protocol::{
    AssistantContent, ConversionLoss, Error, MetadataScope, Request, StopReason, StreamDelta,
    StreamEvent, StreamItem, Timestamp, Usage, Version,
};
use serde_json::json;

struct ScriptedModel {
    reply: Mutex<Option<ModelReply<&'static str>>>,
    expected: Request,
}

impl Model for ScriptedModel {
    type Error = &'static str;

    fn call<'a>(
        &'a self,
        request: &'a Request,
    ) -> BoxFuture<'a, Result<ModelReply<Self::Error>, Self::Error>> {
        assert_eq!(request, &self.expected);
        Box::pin(async move {
            Ok(self
                .reply
                .lock()
                .expect("script lock")
                .take()
                .expect("one model call"))
        })
    }
}

struct RecordedEvents(std::vec::IntoIter<Result<StreamEvent, &'static str>>);

impl Stream for RecordedEvents {
    type Item = Result<StreamEvent, &'static str>;

    fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Poll::Ready(self.0.next())
    }
}

fn run_stream(
    events: Vec<Result<StreamEvent, &'static str>>,
    on_event: impl FnMut(&StreamEvent),
) -> relay_harness::Step<&'static str> {
    let request: Request = serde_json::from_value(json!({
        "version": "1",
        "model": "requested",
        "messages": [{"role": "user", "content": [{"type": "text", "text": "hello"}]}],
        "delivery": {"stream": true, "stream_usage": false}
    }))
    .expect("request");
    let model = ScriptedModel {
        reply: Mutex::new(Some(ModelReply {
            output: ModelOutput::Stream(Box::pin(RecordedEvents(events.into_iter()))),
            losses: vec![ConversionLoss {
                path: "/parameters/temperature".into(),
                message: "unsupported sampling".into(),
            }],
        })),
        expected: request.clone(),
    };
    block_on(Agent::new(model).step_with_events(&request, on_event))
}

fn start() -> StreamEvent {
    StreamEvent::Start {
        response_id: "response".into(),
        provider_id: Some("provider-response".into()),
        created_at: Timestamp {
            observed_at: 1,
            provider_created_at: None,
        },
        model: None,
    }
}

fn item(index: u32, kind: StreamItem) -> StreamEvent {
    StreamEvent::ItemStart {
        index,
        id: format!("item-{index}"),
        provider_id: None,
        item: kind,
    }
}

fn tool(index: u32, name: &str) -> StreamEvent {
    item(
        index,
        StreamItem::ToolCall {
            call_id: Some(format!("call-{index}")),
            name: Some(name.into()),
        },
    )
}

fn arguments(index: u32, text: &str) -> StreamEvent {
    StreamEvent::Delta {
        index,
        delta: StreamDelta::ToolCallArguments { text: text.into() },
    }
}

#[test]
fn streaming_step_preserves_mixed_interleaved_output_and_late_metadata() {
    let events = vec![
        start(),
        item(0, StreamItem::Reasoning),
        item(1, StreamItem::Text),
        item(
            2,
            StreamItem::ToolCall {
                call_id: None,
                name: None,
            },
        ),
        tool(3, "second"),
        arguments(2, r#"{ "key":1,"#),
        StreamEvent::Delta {
            index: 1,
            delta: StreamDelta::Text {
                text: "Wait".into(),
            },
        },
        StreamEvent::Metadata(MetadataScope::Item {
            index: 2,
            provider_id: Some("provider-item".into()),
            call_id: Some("call-2".into()),
            name: Some("first".into()),
        }),
        StreamEvent::Delta {
            index: 0,
            delta: StreamDelta::ReasoningText {
                text: String::new(),
            },
        },
        StreamEvent::Delta {
            index: 0,
            delta: StreamDelta::ReasoningOpaque {
                value: "signature".into(),
            },
        },
        arguments(3, "{}"),
        StreamEvent::ItemEnd { index: 3 },
        arguments(2, r#" "key": 2 }"#),
        StreamEvent::ItemEnd { index: 2 },
        StreamEvent::ItemEnd { index: 0 },
        StreamEvent::ItemEnd { index: 1 },
        StreamEvent::Metadata(MetadataScope::Response {
            model: Some("served".into()),
            usage: Some(Usage {
                input_tokens: 7,
                output_tokens: 0,
                cache_read_tokens: None,
                cache_write_tokens: None,
                reasoning_tokens: None,
            }),
        }),
        StreamEvent::Stop {
            stop_reason: StopReason::EndTurn,
            usage: None,
        },
    ];
    let mut observed = Vec::new();
    let step = run_stream(events.iter().cloned().map(Ok).collect(), |event| {
        observed.push(event.clone());
    });
    assert_eq!(observed, events);
    assert_eq!(step.events, events);
    assert_eq!(step.losses[0].path, "/parameters/temperature");
    assert_eq!(
        step.tool_requests().collect::<Vec<_>>(),
        [
            ToolRequest {
                call_id: "call-2",
                name: "first",
                arguments: r#"{ "key":1, "key": 2 }"#,
            },
            ToolRequest {
                call_id: "call-3",
                name: "second",
                arguments: "{}",
            }
        ]
    );
    let response = step.outcome.expect("assembled response");
    assert_eq!(response.model, "served");
    assert_eq!(response.version, Version::V1);
    assert_eq!(response.usage, None);
    assert!(matches!(
        &response.content[..],
        [
            AssistantContent::Reasoning { text: Some(reasoning), opaque: Some(opaque), .. },
            AssistantContent::Text { text, .. },
            AssistantContent::ToolCall { provider_id: Some(provider_id), .. },
            AssistantContent::ToolCall { .. }
        ] if reasoning.is_empty() && opaque == "signature" && text == "Wait"
            && provider_id == "provider-item"
    ));
}

#[test]
fn source_failure_preserves_events_even_after_a_provisional_stop() {
    let events = vec![
        start(),
        tool(0, "lookup"),
        arguments(0, "{}"),
        StreamEvent::ItemEnd { index: 0 },
        StreamEvent::Stop {
            stop_reason: StopReason::ToolUse,
            usage: None,
        },
    ];
    let input = events
        .iter()
        .cloned()
        .map(Ok)
        .chain([Err("transport dropped")]);
    let step = run_stream(input.collect(), |_| {});
    assert_eq!(step.outcome, Err(StepError::Model("transport dropped")));
    assert_eq!(step.events, events);
    assert!(step.tool_requests().next().is_none());
}

#[test]
fn stream_without_stop_or_item_end_cannot_publish_a_tool_request() {
    let prefix = [start(), tool(0, "lookup"), arguments(0, "{}")];
    let suffixes = [
        vec![StreamEvent::ItemEnd { index: 0 }],
        vec![StreamEvent::Stop {
            stop_reason: StopReason::ToolUse,
            usage: None,
        }],
    ];
    for suffix in suffixes {
        let events: Vec<_> = prefix.iter().cloned().chain(suffix).collect();
        let step = run_stream(events.iter().cloned().map(Ok).collect(), |_| {});
        assert!(matches!(
            step.outcome,
            Err(StepError::Stream(Error::IncompleteStream(_)))
        ));
        assert_eq!(step.events, events);
        assert!(step.tool_requests().next().is_none());
    }
}

#[test]
fn incomplete_arguments_stay_in_the_response_without_becoming_tool_requests() {
    let step = run_stream(
        vec![
            start(),
            tool(0, "incomplete"),
            arguments(0, r#"{"key":"#),
            StreamEvent::ItemEnd { index: 0 },
            tool(1, "valid"),
            arguments(1, "{}"),
            StreamEvent::ItemEnd { index: 1 },
            StreamEvent::Stop {
                stop_reason: StopReason::ToolUse,
                usage: None,
            },
        ]
        .into_iter()
        .map(Ok)
        .collect(),
        |_| {},
    );
    assert_eq!(
        step.tool_requests()
            .map(|tool| tool.name)
            .collect::<Vec<_>>(),
        ["valid"]
    );
    assert!(matches!(
        &step.outcome.expect("response").content[0],
        AssistantContent::ToolCall { arguments, .. } if arguments == r#"{"key":"#
    ));
}

#[test]
fn model_truncation_keeps_syntactically_valid_arguments_without_releasing_them() {
    let step = run_stream(
        vec![
            start(),
            tool(0, "lookup"),
            arguments(0, "{}"),
            StreamEvent::ItemEnd { index: 0 },
            StreamEvent::Stop {
                stop_reason: StopReason::MaxTokens,
                usage: None,
            },
        ]
        .into_iter()
        .map(Ok)
        .collect(),
        |_| {},
    );
    assert!(step.tool_requests().next().is_none());
    let response = step.outcome.expect("truncated model response");
    assert_eq!(response.stop_reason, StopReason::MaxTokens);
    assert!(matches!(
        &response.content[0],
        AssistantContent::ToolCall { arguments, .. } if arguments == "{}"
    ));
}
