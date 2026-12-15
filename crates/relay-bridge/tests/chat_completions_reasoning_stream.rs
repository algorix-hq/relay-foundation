use relay_bridge::{
    Bridge, ConversionOptions, LossScope,
    chat_completions::{ChatCompletionsBridge, ReasoningField},
};
use relay_protocol::{Request, StopReason, StreamDelta, StreamEvent, StreamItem, Timestamp};
use serde_json::{Value, json};

#[test]
fn strict_reasoning_streams_fragments_before_item_end_without_fabricating_initial_text() {
    let request: Request = serde_json::from_value(json!({
        "version":"1", "model":"model", "messages":[]
    }))
    .expect("protocol request");
    let bridge =
        ChatCompletionsBridge::new().with_reasoning_field(ReasoningField::ReasoningContent);
    let mut encoder = bridge.stream_encoder(&request, &ConversionOptions::default());
    let mut frames = Vec::new();
    let mut losses = Vec::new();
    for event in [
        StreamEvent::Start {
            response_id: "response".into(),
            provider_id: None,
            created_at: Timestamp {
                observed_at: 1,
                provider_created_at: None,
            },
            model: Some("model".into()),
        },
        StreamEvent::ItemStart {
            index: 0,
            id: "response:0".into(),
            provider_id: None,
            item: StreamItem::Reasoning,
        },
    ] {
        encoder
            .push(&event, &mut frames, &mut losses)
            .expect("start reasoning");
    }
    assert_eq!(frames.len(), 1, "start alone must not fabricate text");
    for text in ["fragment", " continuation"] {
        frames.clear();
        encoder
            .push(
                &StreamEvent::Delta {
                    index: 0,
                    delta: StreamDelta::ReasoningText { text: text.into() },
                },
                &mut frames,
                &mut losses,
            )
            .expect("incremental strict reasoning");
        let fragments: String = frames
            .iter()
            .filter_map(|frame| {
                let chunk: Value = serde_json::from_str(&frame.data).expect("chunk JSON");
                chunk["choices"][0]["delta"]["reasoning_content"]
                    .as_str()
                    .map(str::to_owned)
            })
            .collect();
        assert_eq!(fragments, text, "fragment must precede ItemEnd");
    }
    assert!(losses.is_empty());
}

#[test]
fn loss_permitted_reasoning_streams_in_push_order_and_loses_only_a_late_summary() {
    let request: Request = serde_json::from_value(json!({
        "version":"1", "model":"model", "messages":[]
    }))
    .expect("protocol request");
    for (field, name) in [
        (ReasoningField::ReasoningContent, "reasoning_content"),
        (ReasoningField::Reasoning, "reasoning"),
    ] {
        for omitted in [false, true] {
            let bridge = ChatCompletionsBridge::new().with_reasoning_field(field);
            let mut encoder = bridge.stream_encoder(
                &request,
                &ConversionOptions {
                    allow_loss: [LossScope::Reasoning].into(),
                },
            );
            let mut frames = Vec::new();
            let mut losses = Vec::new();
            let mut released = Vec::new();
            for event in [
                StreamEvent::Start {
                    response_id: "response".into(),
                    provider_id: None,
                    created_at: Timestamp {
                        observed_at: 1,
                        provider_created_at: None,
                    },
                    model: Some("model".into()),
                },
                StreamEvent::ItemStart {
                    index: 0,
                    id: "response:0".into(),
                    provider_id: None,
                    item: StreamItem::Reasoning,
                },
                StreamEvent::Delta {
                    index: 0,
                    delta: StreamDelta::ReasoningText {
                        text: String::new(),
                    },
                },
                StreamEvent::ItemStart {
                    index: 1,
                    id: "response:1".into(),
                    provider_id: None,
                    item: StreamItem::Text,
                },
                StreamEvent::Delta {
                    index: 1,
                    delta: StreamDelta::Text {
                        text: "answer".into(),
                    },
                },
                StreamEvent::Delta {
                    index: 0,
                    delta: StreamDelta::ReasoningText {
                        text: "thought".into(),
                    },
                },
            ] {
                let before = frames.len();
                encoder
                    .push(&event, &mut frames, &mut losses)
                    .expect("interleaved content");
                released.push(frames.len() - before);
            }
            // The reasoning start waits only for its first text fragment; everything else
            // is released by the push that carries it.
            assert_eq!(released, [1, 0, 2, 1, 1, 1]);
            if omitted {
                encoder
                    .push(
                        &StreamEvent::Delta {
                            index: 0,
                            delta: StreamDelta::ReasoningSummary {
                                summary_index: 0,
                                text: "summary".into(),
                            },
                        },
                        &mut frames,
                        &mut losses,
                    )
                    .expect("omit reasoning");
            }
            encoder
                .push(&StreamEvent::ItemEnd { index: 0 }, &mut frames, &mut losses)
                .expect("end reasoning");
            let deltas: Vec<Value> = frames
                .iter()
                .map(|frame| {
                    let chunk: Value = serde_json::from_str(&frame.data).expect("chunk JSON");
                    chunk["choices"][0]["delta"].clone()
                })
                .collect();
            assert_eq!(
                deltas,
                [
                    json!({"role":"assistant"}),
                    json!({name:""}),
                    json!({name:""}),
                    json!({"content":""}),
                    json!({"content":"answer"}),
                    json!({name:"thought"}),
                ]
            );
            let paths: Vec<_> = losses.iter().map(|loss| loss.path.as_str()).collect();
            if omitted {
                assert_eq!(paths, ["/items/0/summary"]);
            } else {
                assert!(paths.is_empty());
            }
            for event in [
                StreamEvent::ItemEnd { index: 1 },
                StreamEvent::Stop {
                    stop_reason: StopReason::EndTurn,
                    usage: None,
                },
            ] {
                encoder
                    .push(&event, &mut frames, &mut losses)
                    .expect("complete stream");
            }
            encoder
                .finish(&mut frames, &mut losses)
                .expect("finished stream");
        }
    }
}

fn reasoning_chunks(frames: &[relay_bridge::Frame]) -> Vec<Value> {
    frames
        .iter()
        .filter(|frame| frame.data != "[DONE]")
        .map(|frame| {
            let chunk: Value = serde_json::from_str(&frame.data).expect("chunk JSON");
            chunk["choices"][0]["delta"].clone()
        })
        .collect()
}

#[test]
fn loss_permitted_reasoning_releases_each_fragment_and_reports_later_losses_at_item_end() {
    let request: Request = serde_json::from_value(json!({
        "version":"1", "model":"model", "messages":[]
    }))
    .expect("protocol request");
    let bridge =
        ChatCompletionsBridge::new().with_reasoning_field(ReasoningField::ReasoningContent);
    for late in ["opaque", "summary", "none"] {
        let mut encoder = bridge.stream_encoder(
            &request,
            &ConversionOptions {
                allow_loss: [LossScope::Reasoning].into(),
            },
        );
        let mut frames = Vec::new();
        let mut losses = Vec::new();
        for event in [
            StreamEvent::Start {
                response_id: "response".into(),
                provider_id: None,
                created_at: Timestamp {
                    observed_at: 1,
                    provider_created_at: None,
                },
                model: Some("model".into()),
            },
            StreamEvent::ItemStart {
                index: 0,
                id: "response:0".into(),
                provider_id: None,
                item: StreamItem::Reasoning,
            },
        ] {
            encoder
                .push(&event, &mut frames, &mut losses)
                .expect("start reasoning");
        }
        assert_eq!(reasoning_chunks(&frames), [json!({"role":"assistant"})]);
        for text in ["first", " second"] {
            let before = frames.len();
            encoder
                .push(
                    &StreamEvent::Delta {
                        index: 0,
                        delta: StreamDelta::ReasoningText { text: text.into() },
                    },
                    &mut frames,
                    &mut losses,
                )
                .expect("reasoning fragment");
            assert_eq!(
                reasoning_chunks(&frames[before..]).last(),
                Some(&json!({"reasoning_content":text})),
                "fragment must be released when pushed"
            );
        }
        let late_delta = match late {
            "opaque" => Some(StreamDelta::ReasoningOpaque {
                value: "SIG".into(),
            }),
            "summary" => Some(StreamDelta::ReasoningSummary {
                summary_index: 0,
                text: "summary".into(),
            }),
            _ => None,
        };
        if let Some(delta) = late_delta {
            let before = frames.len();
            encoder
                .push(
                    &StreamEvent::Delta { index: 0, delta },
                    &mut frames,
                    &mut losses,
                )
                .expect("late unrepresentable part");
            assert_eq!(frames.len(), before, "{late} has no Chat Completions frame");
            encoder
                .push(
                    &StreamEvent::Delta {
                        index: 0,
                        delta: StreamDelta::ReasoningText {
                            text: " third".into(),
                        },
                    },
                    &mut frames,
                    &mut losses,
                )
                .expect("text after the lost part");
            assert_eq!(
                reasoning_chunks(&frames[before..]),
                [json!({"reasoning_content":" third"})]
            );
        }
        assert!(losses.is_empty(), "losses wait for ItemEnd");
        encoder
            .push(&StreamEvent::ItemEnd { index: 0 }, &mut frames, &mut losses)
            .expect("end reasoning");
        let paths: Vec<_> = losses.iter().map(|loss| loss.path.as_str()).collect();
        match late {
            "opaque" => assert_eq!(paths, ["/items/0/opaque"]),
            "summary" => assert_eq!(paths, ["/items/0/summary"]),
            _ => assert!(paths.is_empty()),
        }
        encoder
            .push(
                &StreamEvent::Stop {
                    stop_reason: StopReason::EndTurn,
                    usage: None,
                },
                &mut frames,
                &mut losses,
            )
            .expect("stop");
        encoder
            .finish(&mut frames, &mut losses)
            .expect("finished stream");
    }
}
