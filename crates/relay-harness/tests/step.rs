use std::{
    convert::Infallible,
    future::Future,
    pin::{Pin, pin},
    sync::Mutex,
    task::{Context, Poll, Waker},
};

use futures_core::{Stream, future::BoxFuture};
use futures_executor::block_on;
use relay_harness::{
    Agent, Model, ModelOutput, ModelReply, PartialItem, StepError, StepRunError, StepUpdate,
    ToolRequest,
};
use relay_protocol::{
    AssistantContent, ConversionLoss, Error, MetadataScope, Request, Response, StopReason,
    StreamDelta, StreamEvent, StreamItem, Timestamp, Usage, Version,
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

struct RecordedEvents<I>(I);

impl<I: Iterator<Item = Result<StreamEvent, &'static str>> + Unpin> Stream for RecordedEvents<I> {
    type Item = Result<StreamEvent, &'static str>;

    fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Poll::Ready(self.0.next())
    }
}

fn run_stream(
    events: Vec<Result<StreamEvent, &'static str>>,
    on_event: impl FnMut(&StreamEvent),
) -> relay_harness::Step<&'static str> {
    let (agent, request) = scripted(ModelOutput::Stream(Box::pin(RecordedEvents(
        events.into_iter(),
    ))));
    block_on(agent.step_with_events(&request, on_event))
}

fn scripted(output: ModelOutput<&'static str>) -> (Agent<ScriptedModel>, Request) {
    let request: Request = serde_json::from_value(json!({
        "version": "1",
        "model": "requested",
        "messages": [{"role": "user", "content": [{"type": "text", "text": "hello"}]}],
        "delivery": {"stream": true, "stream_usage": false}
    }))
    .expect("request");
    let model = ScriptedModel {
        reply: Mutex::new(Some(ModelReply {
            output,
            losses: vec![ConversionLoss {
                path: "/parameters/temperature".into(),
                message: "unsupported sampling".into(),
            }],
        })),
        expected: request.clone(),
    };
    (Agent::new(model), request)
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

#[test]
fn completion_updates_follow_item_end_and_final_response_follows_start_order() {
    let events = [
        start(),
        item(2, StreamItem::Text),
        tool(8, "lookup"),
        arguments(8, "{}"),
        StreamEvent::Delta {
            index: 8,
            delta: StreamDelta::Unknown {
                value: json!({"extra": true}),
            },
        },
        StreamEvent::ItemEnd { index: 8 },
        StreamEvent::ItemEnd { index: 2 },
        StreamEvent::Stop {
            stop_reason: StopReason::ToolUse,
            usage: None,
        },
    ];
    let source = RecordedEvents(events.clone().into_iter().map(Ok));
    let (agent, request) = scripted(ModelOutput::Stream(Box::pin(source)));
    let mut observed = Vec::new();
    let result = block_on(agent.step_with_observer(&request, |update| {
        let StepUpdate::Event {
            event,
            completed_item,
        } = update
        else {
            panic!("expected a stream update");
        };
        observed.push(event.clone());
        match event {
            StreamEvent::ItemEnd { index: 8 } => {
                let completed = completed_item.expect("assembled tool");
                assert_eq!(completed.index, 8);
                assert!(matches!(
                    completed.content,
                    [
                        AssistantContent::ToolCall { arguments, .. },
                        AssistantContent::Unknown { id, value, .. },
                    ] if arguments == "{}" && id == "item-8:unknown" && value == &json!({"extra": true})
                ));
            }
            StreamEvent::ItemEnd { index: 2 } => {
                let completed = completed_item.expect("assembled text");
                assert_eq!(completed.index, 2);
                assert!(matches!(completed.content, [AssistantContent::Text { .. }]));
            }
            _ => assert_eq!(completed_item, None),
        }
        Ok::<_, Infallible>(())
    }));
    assert_eq!(observed, events);
    assert_eq!(
        result.tool_requests().next().expect("tool request").name,
        "lookup"
    );
    assert!(matches!(
        &result.outcome.expect("response").content[..],
        [
            AssistantContent::Text { .. },
            AssistantContent::ToolCall { .. },
            AssistantContent::Unknown { .. }
        ]
    ));
}

#[test]
fn transport_failure_recovers_completed_items_and_unfinished_tool_arguments() {
    let events = [
        Ok(start()),
        Ok(item(3, StreamItem::Text)),
        Ok(item(
            5,
            StreamItem::ToolCall {
                call_id: None,
                name: None,
            },
        )),
        Ok(arguments(5, r#"{"key":"#)),
        Ok(StreamEvent::ItemEnd { index: 3 }),
        Err("transport dropped"),
    ];
    let (agent, request) = scripted(ModelOutput::Stream(Box::pin(RecordedEvents(
        events.into_iter(),
    ))));
    let result = block_on(async { agent.start_step(&request).await.finish().await });
    assert_eq!(
        result.outcome,
        Err(StepRunError::Step(StepError::Model("transport dropped")))
    );
    assert!(result.tool_requests().next().is_none());
    let [completed, unfinished] = &result.partial[..] else {
        panic!("expected two recoverable items");
    };
    assert_eq!((completed.index, completed.complete), (3, true));
    assert_eq!((unfinished.index, unfinished.complete), (5, false));
    assert!(matches!(
        &unfinished.content[..],
        [AssistantContent::ToolCall { arguments, call_id, name, .. }]
            if arguments == r#"{"key":"# && call_id.is_empty() && name.is_empty()
    ));
}

#[test]
fn stream_observer_rejection_does_not_poll_for_another_event() {
    let events = [
        start(),
        tool(1, "lookup"),
        arguments(1, "{}"),
        StreamEvent::ItemEnd { index: 1 },
    ];
    let source = RecordedEvents(events.into_iter().map(Ok).chain(std::iter::from_fn(|| {
        panic!("polled after observer rejected the item")
    })));
    let (agent, request) = scripted(ModelOutput::Stream(Box::pin(source)));
    let result = block_on(agent.step_with_observer(&request, |update| match update {
        StepUpdate::Event {
            completed_item: Some(_),
            ..
        } => Err("observer rejected item"),
        _ => Ok(()),
    }));
    assert_eq!(
        result.outcome,
        Err(StepRunError::Observer("observer rejected item"))
    );
    assert_eq!(
        result.events.last(),
        Some(&StreamEvent::ItemEnd { index: 1 })
    );
    assert!(matches!(
        &result.partial[..],
        [PartialItem {
            index: 1,
            complete: true,
            ..
        }]
    ));
    assert!(result.tool_requests().next().is_none());
}

#[test]
fn abort_recovers_open_content_after_a_pending_poll_is_dropped() {
    struct PendingAfter<I>(I);

    impl<I: Iterator<Item = StreamEvent> + Unpin> Stream for PendingAfter<I> {
        type Item = Result<StreamEvent, &'static str>;

        fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            match self.0.next() {
                Some(event) => Poll::Ready(Some(Ok(event))),
                None => Poll::Pending,
            }
        }
    }

    let events = [
        start(),
        item(4, StreamItem::Text),
        StreamEvent::Delta {
            index: 4,
            delta: StreamDelta::Text {
                text: "unfinished".into(),
            },
        },
    ];
    let mut events = events.into_iter();
    let mut pending = false;
    let source = PendingAfter(std::iter::from_fn(move || {
        if let Some(event) = events.next() {
            return Some(event);
        }
        assert!(!pending, "polled the source again during abort");
        pending = true;
        None
    }));
    let (agent, request) = scripted(ModelOutput::Stream(Box::pin(source)));
    let result = block_on(async {
        let mut step = agent.start_step(&request).await;
        for _ in 0..3 {
            assert!(step.next_update().await.is_some());
        }
        {
            let mut next = pin!(step.next_update());
            assert!(
                next.as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending()
            );
        }
        step.abort()
    });
    assert_eq!(result.outcome, Err(StepRunError::Cancelled));
    let [
        PartialItem {
            index: 4,
            complete: false,
            content,
        },
    ] = &result.partial[..]
    else {
        panic!("expected one unfinished item");
    };
    assert!(matches!(
        &content[..],
        [AssistantContent::Text { text, .. }] if text == "unfinished"
    ));
}

#[test]
fn a_plain_response_is_observed_without_synthetic_events_and_can_be_rejected() {
    let response = Response {
        version: Version::V1,
        id: "plain".into(),
        provider_id: None,
        created_at: Timestamp {
            observed_at: 1,
            provider_created_at: None,
        },
        model: "requested".into(),
        content: vec![AssistantContent::Text {
            id: "text".into(),
            provider_id: None,
            text: "hello".into(),
            cache_control: None,
        }],
        stop_reason: StopReason::EndTurn,
        usage: None,
    };
    let (agent, request) = scripted(ModelOutput::Response(response.clone()));
    let result = block_on(agent.step_with_observer(&request, |update| {
        assert_eq!(update, StepUpdate::Response(&response));
        Err("cannot record response")
    }));
    assert_eq!(
        result.outcome,
        Err(StepRunError::Observer("cannot record response"))
    );
    assert!(result.events.is_empty());
    assert_eq!(
        result.partial,
        [PartialItem {
            index: 0,
            content: response.content.clone(),
            complete: true
        }]
    );
    let (agent, request) = scripted(ModelOutput::Response(response.clone()));
    let result = block_on(agent.step_with_events(&request, |_| panic!("synthetic stream event")));
    assert_eq!(result.outcome, Ok(response));
}

#[test]
fn legacy_observer_still_receives_raw_events_after_an_assembly_error() {
    let events = [start(), arguments(3, "{}"), item(3, StreamItem::Text)];
    let input = events
        .clone()
        .into_iter()
        .map(Ok)
        .chain([Err("transport dropped")]);
    let mut observed = Vec::new();
    let result = run_stream(input.collect(), |event| observed.push(event.clone()));
    assert_eq!(observed, events);
    assert_eq!(result.outcome, Err(StepError::Model("transport dropped")));
}

#[test]
fn an_event_after_stop_cannot_be_observed_or_overwrite_the_accepted_prefix() {
    let accepted = [
        start(),
        item(1, StreamItem::Text),
        StreamEvent::ItemEnd { index: 1 },
        StreamEvent::Stop {
            stop_reason: StopReason::EndTurn,
            usage: None,
        },
    ];
    let source = RecordedEvents(
        accepted
            .clone()
            .into_iter()
            .chain([item(2, StreamItem::Text)])
            .map(Ok)
            .chain(std::iter::from_fn(|| panic!("polled after invalid event"))),
    );
    let (agent, request) = scripted(ModelOutput::Stream(Box::pin(source)));
    let mut observed = Vec::new();
    let result = block_on(agent.step_with_observer(&request, |update| {
        if let StepUpdate::Event { event, .. } = update {
            observed.push(event.clone());
        }
        Ok::<_, Infallible>(())
    }));
    assert_eq!(observed, accepted);
    assert!(matches!(
        result.outcome,
        Err(StepRunError::Step(StepError::Stream(Error::Decode(error))))
            if error.path == "/events/4"
    ));
    assert!(matches!(
        &result.partial[..],
        [PartialItem {
            index: 1,
            complete: true,
            ..
        }]
    ));
}

#[test]
fn incremental_stop_does_not_turn_a_late_source_error_into_success() {
    let events = [
        Ok(start()),
        Ok(tool(0, "lookup")),
        Ok(arguments(0, "{}")),
        Ok(StreamEvent::ItemEnd { index: 0 }),
        Ok(StreamEvent::Stop {
            stop_reason: StopReason::ToolUse,
            usage: None,
        }),
        Err("transport dropped"),
    ];
    let (agent, request) = scripted(ModelOutput::Stream(Box::pin(RecordedEvents(
        events.into_iter(),
    ))));
    let result = block_on(async { agent.start_step(&request).await.finish().await });
    assert_eq!(
        result.outcome,
        Err(StepRunError::Step(StepError::Model("transport dropped")))
    );
    assert!(result.tool_requests().next().is_none());
    assert!(matches!(
        &result.partial[..],
        [PartialItem {
            index: 0,
            complete: true,
            ..
        }]
    ));
}
