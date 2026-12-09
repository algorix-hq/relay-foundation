use relay_bridge::{
    Bridge, BridgeError, ConversionOptions, DecodeContext, Frame, LossScope,
    chat_completions::{ChatCompletionsBridge, MaxTokensField, ReasoningField},
};
use relay_protocol::*;
use serde_json::{Value, json};

fn fields() -> [(ReasoningField, &'static str, &'static str); 2] {
    [
        (
            ReasoningField::ReasoningContent,
            "reasoning_content",
            "reasoning",
        ),
        (ReasoningField::Reasoning, "reasoning", "reasoning_content"),
    ]
}

fn context() -> DecodeContext {
    DecodeContext {
        response_id: Some("fallback".into()),
        observed_at: 20,
    }
}

fn request(content: Value) -> Request {
    serde_json::from_value(json!({
        "version":"1","model":"m",
        "messages":[{"role":"assistant","content":content}],
        "parameters":{"max_output_tokens":32},
        "reasoning":{"effort":"high"},
        "delivery":{"stream":true,"stream_usage":true}
    }))
    .expect("protocol request")
}

fn response(content: Value) -> Response {
    serde_json::from_value(json!({
        "version":"1","id":"r","model":"m",
        "created_at":{"observed_at":20,"provider_created_at":10},
        "content":content,"stop_reason":"end_turn",
        "usage":{"input_tokens":11,"output_tokens":7,"reasoning_tokens":5}
    }))
    .expect("protocol response")
}

fn wire_usage() -> Value {
    json!({
        "prompt_tokens":11,"completion_tokens":7,"total_tokens":18,
        "completion_tokens_details":{"reasoning_tokens":5}
    })
}

fn wire_response(message: Value) -> Value {
    json!({
        "id":"r","object":"chat.completion","model":"m","created":10,
        "choices":[{"index":0,"message":message,"finish_reason":"stop"}],
        "usage":wire_usage()
    })
}

fn chunk(delta: Value) -> Frame {
    Frame {
        event: None,
        data: json!({
            "id":"r","object":"chat.completion.chunk","model":"m","created":10,
            "choices":[{"index":0,"delta":delta,"finish_reason":null}]
        })
        .to_string(),
    }
}

fn start() -> StreamEvent {
    StreamEvent::Start {
        response_id: "r".into(),
        provider_id: None,
        created_at: Timestamp {
            observed_at: 20,
            provider_created_at: Some(10),
        },
        model: Some("m".into()),
    }
}

fn reasoning_start(index: u32) -> StreamEvent {
    StreamEvent::ItemStart {
        index,
        id: format!("r:{index}"),
        provider_id: None,
        item: StreamItem::Reasoning,
    }
}

fn reasoning_text(index: u32, text: &str) -> StreamEvent {
    StreamEvent::Delta {
        index,
        delta: StreamDelta::ReasoningText { text: text.into() },
    }
}

fn reasoning_summary(index: u32, summary_index: u32, text: &str) -> StreamEvent {
    StreamEvent::Delta {
        index,
        delta: StreamDelta::ReasoningSummary {
            summary_index,
            text: text.into(),
        },
    }
}

fn reasoning_opaque(index: u32, value: &str) -> StreamEvent {
    StreamEvent::Delta {
        index,
        delta: StreamDelta::ReasoningOpaque {
            value: value.into(),
        },
    }
}

fn stop() -> StreamEvent {
    StreamEvent::Stop {
        stop_reason: StopReason::EndTurn,
        usage: response(json!([])).usage,
    }
}

fn chunks(frames: &[Frame]) -> Vec<Value> {
    frames
        .iter()
        .filter(|frame| frame.data != "[DONE]")
        .map(|frame| serde_json::from_str(&frame.data).expect("chunk JSON"))
        .collect()
}

fn assert_unrepresentable(error: BridgeError) {
    assert!(
        matches!(
            error,
            BridgeError::Conversion(ConversionError {
                kind: ConversionErrorKind::Unrepresentable,
                ..
            })
        ),
        "{error:?}"
    );
}

#[test]
fn selected_history_field_preserves_exact_text_and_independent_request_settings() {
    for (field, key, other) in fields() {
        let bridge = ChatCompletionsBridge::with_max_tokens_field(MaxTokensField::MaxTokens)
            .with_reasoning_field(field);
        for text in [" \n考える\t", ""] {
            let mut message = json!({"role":"assistant","content":"answer"});
            message[key] = json!(text);
            let wire = json!({
                "model":"m","messages":[message.clone(), message],
                "reasoning_effort":"high","max_tokens":32
            });
            let decoded = bridge
                .decode_request(&serde_json::to_vec(&wire).expect("JSON"))
                .expect("reasoning history");
            for (index, message) in decoded.messages.iter().enumerate() {
                let Message::Assistant { content } = message else {
                    panic!("assistant history")
                };
                assert_eq!(
                    content,
                    &[
                        AssistantContent::Reasoning {
                            id: format!("/messages/{index}:0"),
                            provider_id: None,
                            text: Some(text.into()),
                            summary: Vec::new(),
                            opaque: None,
                        },
                        AssistantContent::Text {
                            id: format!("/messages/{index}:1"),
                            provider_id: None,
                            text: "answer".into(),
                            cache_control: None,
                        },
                    ]
                );
            }
            assert_eq!(
                decoded.reasoning.as_ref().expect("reasoning").effort,
                Some(ReasoningEffort("high".into()))
            );

            let input = request(json!([
                {"type":"reasoning","id":"thought","text":text},
                {"type":"text","id":"answer","text":"answer"}
            ]));
            let encoded = bridge
                .encode_request(&input, &ConversionOptions::default())
                .expect("encode history");
            assert_eq!(encoded.body["messages"][0][key], text);
            assert!(encoded.body["messages"][0].get(other).is_none());
            assert_eq!(encoded.body["messages"][0]["content"], "answer");
            assert_eq!(encoded.body["reasoning_effort"], "high");
            assert_eq!(encoded.body["max_tokens"], 32);
            assert!(encoded.body.get("max_completion_tokens").is_none());
            assert!(encoded.losses.is_empty());
        }
    }
}

#[test]
fn selected_response_field_preserves_exact_text_and_token_usage() {
    for (field, key, other) in fields() {
        let bridge = ChatCompletionsBridge::new().with_reasoning_field(field);
        for text in [" \n考える\t", ""] {
            let mut message = json!({"role":"assistant","content":"answer"});
            message[key] = json!(text);
            let decoded = bridge
                .decode_response(
                    &serde_json::to_vec(&wire_response(message)).expect("JSON"),
                    &context(),
                )
                .expect("reasoning response");
            let expected = response(json!([
                {"type":"reasoning","id":"thought","text":text},
                {"type":"text","id":"answer","text":"answer"}
            ]));
            assert_eq!(decoded.usage, expected.usage);
            assert_eq!(
                decoded
                    .content
                    .iter()
                    .filter_map(|item| match item {
                        AssistantContent::Reasoning { text, .. } => Some(text.as_deref()),
                        _ => None,
                    })
                    .collect::<Vec<_>>(),
                [Some(text)]
            );
            let encoded = bridge
                .encode_response(
                    &request(json!([])),
                    &expected,
                    &ConversionOptions::default(),
                )
                .expect("encode reasoning response");
            assert_eq!(encoded.body["choices"][0]["message"][key], text);
            assert!(encoded.body["choices"][0]["message"].get(other).is_none());
            assert_eq!(encoded.body["choices"][0]["message"]["content"], "answer");
            assert_eq!(encoded.body["usage"], wire_usage());
            assert!(encoded.losses.is_empty());
        }
    }
}

#[test]
fn ingress_rejects_disabled_unselected_conflicting_and_structured_reasoning() {
    for selection in [
        None,
        Some(ReasoningField::Disabled),
        Some(ReasoningField::ReasoningContent),
        Some(ReasoningField::Reasoning),
    ] {
        let bridge = match selection {
            Some(field) => ChatCompletionsBridge::new().with_reasoning_field(field),
            None => ChatCompletionsBridge::new(),
        };
        let mut invalid = vec![
            json!({"reasoning_content":"same","reasoning":"same"}),
            json!({"reasoning_details":[{"type":"reasoning.text","text":"private"}]}),
        ];
        for (field, key, _) in fields() {
            if selection != Some(field) {
                for text in ["private", ""] {
                    let mut data = json!({});
                    data[key] = json!(text);
                    invalid.push(data);
                }
            } else {
                for role in ["user", "system", "developer", "tool"] {
                    let mut message = json!({"role":role,"content":"answer"});
                    if role == "tool" {
                        message["tool_call_id"] = json!("call");
                    }
                    message[key] = json!("private");
                    assert!(matches!(
                        bridge.decode_request(
                            &serde_json::to_vec(&json!({"model":"m","messages":[message]}))
                                .expect("JSON")
                        ),
                        Err(BridgeError::Conversion(_))
                    ));
                }
                for value in [json!(1), json!([]), json!({})] {
                    let mut data = json!({});
                    data[key] = value;
                    invalid.push(data);
                }
            }
        }
        for data in invalid {
            let mut message = data.clone();
            message["role"] = json!("assistant");
            message["content"] = json!("answer");
            let wire = json!({"model":"m","messages":[message.clone()]});
            assert!(
                matches!(
                    bridge.decode_request(&serde_json::to_vec(&wire).expect("JSON")),
                    Err(BridgeError::Conversion(_))
                ),
                "{selection:?}: {data}"
            );
            assert!(
                matches!(
                    bridge.decode_response(
                        &serde_json::to_vec(&wire_response(message)).expect("JSON"),
                        &context()
                    ),
                    Err(BridgeError::Decode(_))
                ),
                "{selection:?}: {data}"
            );
            let mut decoder = bridge.stream_decoder(&context());
            assert!(
                matches!(
                    decoder.push(chunk(data.clone()), &mut Vec::new()),
                    Err(BridgeError::Decode(_))
                ),
                "{selection:?}: {data}"
            );
        }
    }
}

#[test]
fn null_reasoning_fields_and_empty_details_are_absent_even_when_disabled() {
    for field in [
        ReasoningField::Disabled,
        ReasoningField::ReasoningContent,
        ReasoningField::Reasoning,
    ] {
        let bridge = ChatCompletionsBridge::new().with_reasoning_field(field);
        let delta = json!({
            "reasoning":null,"reasoning_content":null,"reasoning_details":[],
            "content":"answer"
        });
        let mut message = delta.clone();
        message["role"] = json!("assistant");
        let input = bridge
            .decode_request(
                &serde_json::to_vec(&json!({"model":"m","messages":[message.clone()]}))
                    .expect("JSON"),
            )
            .expect("absent history reasoning");
        assert!(matches!(
            input.messages.as_slice(),
            [Message::Assistant { content }]
                if matches!(content.as_slice(), [AssistantContent::Text { text, .. }] if text == "answer")
        ));
        let output = bridge
            .decode_response(
                &serde_json::to_vec(&wire_response(message)).expect("JSON"),
                &context(),
            )
            .expect("absent response reasoning");
        assert!(matches!(
            output.content.as_slice(),
            [AssistantContent::Text { text, .. }] if text == "answer"
        ));
        let mut decoder = bridge.stream_decoder(&context());
        let mut events = Vec::new();
        decoder
            .push(chunk(delta), &mut events)
            .expect("absent stream reasoning");
        assert!(matches!(
            events.as_slice(),
            [
                StreamEvent::Start { .. },
                StreamEvent::ItemStart { item: StreamItem::Text, .. },
                StreamEvent::Delta { delta: StreamDelta::Text { text }, .. }
            ] if text == "answer"
        ));
    }
}

#[test]
fn unsupported_reasoning_is_rejected_or_omitted_as_a_whole_item() {
    let options = ConversionOptions {
        allow_loss: [LossScope::Reasoning].into(),
    };
    for (field, key, _) in fields() {
        let bridge = ChatCompletionsBridge::new().with_reasoning_field(field);
        for extra in [
            json!({"summary":[""]}),
            json!({"provider_id":""}),
            json!({"text":null}),
            json!({"text":null,"opaque":"signature"}),
        ] {
            let mut reasoning = json!({"type":"reasoning","id":"thought","text":"must not leak"});
            reasoning
                .as_object_mut()
                .expect("reasoning object")
                .extend(extra.as_object().expect("extra fields").clone());
            let content = json!([reasoning, {"type":"text","id":"answer","text":"answer"}]);
            let input = request(content.clone());
            let output = response(content);
            assert_unrepresentable(
                bridge
                    .encode_request(&input, &ConversionOptions::default())
                    .expect_err("strict history"),
            );
            assert_unrepresentable(
                bridge
                    .encode_response(&input, &output, &ConversionOptions::default())
                    .expect_err("strict response"),
            );
            let encoded_request = bridge
                .encode_request(&input, &options)
                .expect("permitted history loss");
            let encoded_response = bridge
                .encode_response(&input, &output, &options)
                .expect("permitted response loss");
            for (encoded, message, path) in [
                (
                    &encoded_request,
                    &encoded_request.body["messages"][0],
                    "/messages/0/content/0",
                ),
                (
                    &encoded_response,
                    &encoded_response.body["choices"][0]["message"],
                    "/content/0",
                ),
            ] {
                assert!(message.get(key).is_none(), "{extra}");
                assert_eq!(message["content"], "answer");
                assert_eq!(
                    encoded
                        .losses
                        .iter()
                        .map(|loss| loss.path.as_str())
                        .collect::<Vec<_>>(),
                    [path]
                );
            }
        }
    }
}

#[test]
fn opaque_value_is_the_only_loss_when_reasoning_also_has_text() {
    let options = ConversionOptions {
        allow_loss: [LossScope::Reasoning].into(),
    };
    for ((field, key, _), opaque) in fields().into_iter().zip(["signature", ""]) {
        let bridge = ChatCompletionsBridge::new().with_reasoning_field(field);
        let content = json!([
            {"type":"reasoning","id":"thought","text":"thinking","opaque":opaque},
            {"type":"text","id":"answer","text":"answer"}
        ]);
        let input = request(content.clone());
        let output = response(content);
        assert_unrepresentable(
            bridge
                .encode_request(&input, &ConversionOptions::default())
                .expect_err("strict history"),
        );
        assert_unrepresentable(
            bridge
                .encode_response(&input, &output, &ConversionOptions::default())
                .expect_err("strict response"),
        );
        let encoded_request = bridge
            .encode_request(&input, &options)
            .expect("permitted history loss");
        let encoded_response = bridge
            .encode_response(&input, &output, &options)
            .expect("permitted response loss");
        for (encoded, message, path) in [
            (
                &encoded_request,
                &encoded_request.body["messages"][0],
                "/messages/0/content/0/opaque",
            ),
            (
                &encoded_response,
                &encoded_response.body["choices"][0]["message"],
                "/content/0/opaque",
            ),
        ] {
            assert_eq!(message[key], "thinking");
            assert_eq!(message["content"], "answer");
            assert_eq!(
                encoded
                    .losses
                    .iter()
                    .map(|loss| loss.path.as_str())
                    .collect::<Vec<_>>(),
                [path]
            );
        }
    }
}

#[test]
fn stream_drops_only_the_opaque_value_of_reasoning_that_has_text() {
    for ((field, key, _), value) in fields().into_iter().zip(["signature", ""]) {
        let opaque = || StreamEvent::Delta {
            index: 0,
            delta: StreamDelta::ReasoningOpaque {
                value: value.into(),
            },
        };
        let bridge = ChatCompletionsBridge::new().with_reasoning_field(field);
        for (deltas, expected_text, loss_path) in [
            (
                vec![
                    reasoning_text(0, "thin"),
                    reasoning_text(0, "king"),
                    opaque(),
                ],
                Some("thinking"),
                "/items/0/opaque",
            ),
            (
                vec![opaque(), reasoning_text(0, "thinking")],
                Some("thinking"),
                "/items/0/opaque",
            ),
            (vec![opaque()], None, "/items/0"),
        ] {
            let mut strict =
                bridge.stream_encoder(&request(json!([])), &ConversionOptions::default());
            let mut frames = Vec::new();
            let mut losses = Vec::new();
            let events = [start(), reasoning_start(0)]
                .into_iter()
                .chain(deltas)
                .chain([StreamEvent::ItemEnd { index: 0 }, stop()])
                .collect::<Vec<_>>();
            let error = events
                .iter()
                .find_map(|event| strict.push(event, &mut frames, &mut losses).err())
                .expect("strict opaque value");
            assert_unrepresentable(error);
            assert!(losses.is_empty());

            let options = ConversionOptions {
                allow_loss: [LossScope::Reasoning].into(),
            };
            let mut encoder = bridge.stream_encoder(&request(json!([])), &options);
            frames.clear();
            for event in &events {
                encoder
                    .push(event, &mut frames, &mut losses)
                    .expect("permitted opaque loss");
            }
            encoder
                .finish(&mut frames, &mut losses)
                .expect("complete stream");
            assert_eq!(
                losses
                    .iter()
                    .map(|loss| loss.path.as_str())
                    .collect::<Vec<_>>(),
                [loss_path]
            );
            let values = chunks(&frames);
            let fragments = values
                .iter()
                .filter_map(|value| value["choices"][0]["delta"].get(key))
                .map(|value| value.as_str().expect("reasoning text"))
                .collect::<Vec<_>>();
            match expected_text {
                Some(text) => assert_eq!(fragments.concat(), text),
                None => assert!(fragments.is_empty()),
            }
        }
    }
}

#[test]
fn additional_reasoning_blocks_require_loss_permission_instead_of_concatenation() {
    for (field, key, _) in fields() {
        let bridge = ChatCompletionsBridge::new().with_reasoning_field(field);
        let content = json!([
            {"type":"reasoning","id":"first","text":"first"},
            {"type":"reasoning","id":"second","text":"second"}
        ]);
        let input = request(content.clone());
        let output = response(content);
        assert_unrepresentable(
            bridge
                .encode_request(&input, &ConversionOptions::default())
                .expect_err("multiple history blocks"),
        );
        assert_unrepresentable(
            bridge
                .encode_response(&input, &output, &ConversionOptions::default())
                .expect_err("multiple response blocks"),
        );
        let options = ConversionOptions {
            allow_loss: [LossScope::Reasoning].into(),
        };
        let encoded_request = bridge
            .encode_request(&input, &options)
            .expect("history loss");
        let encoded_response = bridge
            .encode_response(&input, &output, &options)
            .expect("response loss");
        assert_eq!(encoded_request.body["messages"][0][key], "first");
        assert_eq!(encoded_response.body["choices"][0]["message"][key], "first");
        assert_eq!(encoded_request.losses.len(), 1);
        assert_eq!(encoded_request.losses[0].path, "/messages/0/content/1");
        assert_eq!(encoded_response.losses.len(), 1);
        assert_eq!(encoded_response.losses[0].path, "/content/1");
    }
}

#[test]
fn stream_decoder_preserves_empty_and_fragmented_reasoning_with_late_usage() {
    for (field, key, _) in fields() {
        let bridge = ChatCompletionsBridge::new().with_reasoning_field(field);
        let mut decoder = bridge.stream_decoder(&context());
        let mut events = Vec::new();
        for (index, text) in ["", " \n", "考える\t"].into_iter().enumerate() {
            let mut delta = json!({});
            delta[key] = json!(text);
            decoder
                .push(chunk(delta), &mut events)
                .expect("reasoning fragment");
            if index == 0 {
                decoder
                    .push(chunk(json!({"content":"answer"})), &mut events)
                    .expect("interleaved answer");
            }
            if index == 1 {
                decoder
                    .push(
                        chunk(json!({"tool_calls":[{
                            "index":0,"id":"call","type":"function",
                            "function":{"name":"lookup","arguments":"{\"x\":"}
                        }]})),
                        &mut events,
                    )
                    .expect("interleaved tool");
            }
        }
        decoder
            .push(
                chunk(json!({"tool_calls":[{"index":0,"function":{"arguments":"1}"}}]})),
                &mut events,
            )
            .expect("tool continuation");
        let mut finish = chunks(&[chunk(json!({}))]).remove(0);
        finish["choices"][0]["finish_reason"] = json!("stop");
        decoder
            .push(
                Frame {
                    event: None,
                    data: finish.to_string(),
                },
                &mut events,
            )
            .expect("finish reason");
        finish["choices"] = json!([]);
        finish["usage"] = wire_usage();
        decoder
            .push(
                Frame {
                    event: None,
                    data: finish.to_string(),
                },
                &mut events,
            )
            .expect("late usage");
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, StreamEvent::Stop { .. }))
        );
        decoder
            .push(
                Frame {
                    event: None,
                    data: "[DONE]".into(),
                },
                &mut events,
            )
            .expect("done");
        decoder.finish(&mut events).expect("complete stream");
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(
                    event,
                    StreamEvent::ItemStart {
                        item: StreamItem::Reasoning,
                        ..
                    }
                ))
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter_map(|event| match event {
                    StreamEvent::Delta {
                        index: 0,
                        delta: StreamDelta::ReasoningText { text },
                    } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            ["", " \n", "考える\t"]
        );
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::ItemStart {
                index: 2,
                item: StreamItem::ToolCall { call_id: Some(call_id), name: Some(name) },
                ..
            } if call_id == "call" && name == "lookup"
        )));
        assert_eq!(
            events
                .iter()
                .filter_map(|event| match event {
                    StreamEvent::Delta {
                        index: 2,
                        delta: StreamDelta::ToolCallArguments { text },
                    } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<String>(),
            "{\"x\":1}"
        );
        assert!(events.iter().any(|event| matches!(event, StreamEvent::Delta { delta: StreamDelta::Text { text }, .. } if text == "answer")));
        assert_eq!(events.last(), Some(&stop()));
    }
}

#[test]
fn stream_encoder_preserves_reasoning_presence_text_and_token_usage() {
    for (field, key, other) in fields() {
        let bridge = ChatCompletionsBridge::new().with_reasoning_field(field);
        for text in [" \n考える\t", ""] {
            let mut encoder =
                bridge.stream_encoder(&request(json!([])), &ConversionOptions::default());
            let mut frames = Vec::new();
            let mut losses = Vec::new();
            for event in [
                start(),
                reasoning_start(0),
                reasoning_text(0, text),
                StreamEvent::ItemStart {
                    index: 1,
                    id: "r:1".into(),
                    provider_id: None,
                    item: StreamItem::ToolCall {
                        call_id: Some("call".into()),
                        name: Some("lookup".into()),
                    },
                },
                StreamEvent::Delta {
                    index: 1,
                    delta: StreamDelta::ToolCallArguments { text: "{}".into() },
                },
                StreamEvent::ItemEnd { index: 1 },
                StreamEvent::ItemEnd { index: 0 },
                stop(),
            ] {
                encoder
                    .push(&event, &mut frames, &mut losses)
                    .expect("reasoning event");
            }
            encoder
                .finish(&mut frames, &mut losses)
                .expect("complete stream");
            assert!(losses.is_empty());
            assert_eq!(frames.last().expect("done").data, "[DONE]");
            let values = chunks(&frames);
            let fragments = values
                .iter()
                .filter_map(|value| value["choices"][0]["delta"].get(key))
                .collect::<Vec<_>>();
            assert!(!fragments.is_empty(), "empty reasoning is present");
            assert_eq!(
                fragments
                    .iter()
                    .map(|value| value.as_str().expect("reasoning string"))
                    .collect::<String>(),
                text
            );
            assert!(
                values
                    .iter()
                    .all(|value| value["choices"][0]["delta"].get(other).is_none())
            );
            assert_eq!(
                values.iter().find_map(|value| value.get("usage")),
                Some(&wire_usage())
            );
            let tool_calls = values
                .iter()
                .filter_map(|value| value["choices"][0]["delta"]["tool_calls"].as_array())
                .flatten()
                .collect::<Vec<_>>();
            assert!(!tool_calls.is_empty());
            assert!(tool_calls.iter().all(|call| call["index"] == 0));
            assert_eq!(
                tool_calls
                    .iter()
                    .filter_map(|call| call["function"]["arguments"].as_str())
                    .collect::<String>(),
                "{}"
            );
        }
    }
}

#[test]
fn later_unsupported_stream_data_errors_or_is_lost_after_the_streamed_text() {
    for (field, key, _) in fields() {
        let bridge = ChatCompletionsBridge::new().with_reasoning_field(field);
        for (unsupported, lost) in [
            (
                StreamEvent::Delta {
                    index: 0,
                    delta: StreamDelta::ReasoningSummary {
                        summary_index: 0,
                        text: "".into(),
                    },
                },
                "/items/0/summary",
            ),
            (
                StreamEvent::Delta {
                    index: 0,
                    delta: StreamDelta::ReasoningOpaque { value: "".into() },
                },
                "/items/0/opaque",
            ),
            (
                StreamEvent::Metadata(MetadataScope::Item {
                    index: 0,
                    provider_id: Some("provider-item".into()),
                    call_id: None,
                    name: None,
                }),
                "/items/0/provider_id",
            ),
        ] {
            for allow_loss in [false, true] {
                let options = ConversionOptions {
                    allow_loss: if allow_loss {
                        [LossScope::Reasoning].into()
                    } else {
                        Default::default()
                    },
                };
                let mut encoder = bridge.stream_encoder(&request(json!([])), &options);
                let mut frames = Vec::new();
                let mut losses = Vec::new();
                for event in [start(), reasoning_start(0), reasoning_text(0, "streamed")] {
                    encoder
                        .push(&event, &mut frames, &mut losses)
                        .expect("representable prefix");
                }
                let result = encoder.push(&unsupported, &mut frames, &mut losses);
                if allow_loss {
                    result.expect("permitted whole-item loss");
                    for event in [
                        reasoning_text(0, " too"),
                        StreamEvent::ItemEnd { index: 0 },
                        StreamEvent::ItemStart {
                            index: 1,
                            id: "r:1".into(),
                            provider_id: None,
                            item: StreamItem::Text,
                        },
                        StreamEvent::Delta {
                            index: 1,
                            delta: StreamDelta::Text {
                                text: "answer".into(),
                            },
                        },
                        StreamEvent::ItemEnd { index: 1 },
                        stop(),
                    ] {
                        encoder
                            .push(&event, &mut frames, &mut losses)
                            .expect("remaining stream");
                    }
                    encoder
                        .finish(&mut frames, &mut losses)
                        .expect("complete stream");
                    assert_eq!(losses.len(), 1);
                    assert_eq!(losses[0].path, lost);
                    let values = chunks(&frames);
                    assert!(
                        values
                            .iter()
                            .any(|value| value["choices"][0]["delta"]["content"] == "answer")
                    );
                    let reasoning: String = values
                        .iter()
                        .filter_map(|value| value["choices"][0]["delta"][key].as_str())
                        .collect();
                    assert_eq!(reasoning, "streamed too");
                } else {
                    assert_unrepresentable(result.expect_err("strict unsupported stream item"));
                }
            }
        }
    }
}

#[test]
fn streams_reject_or_report_reasoning_without_text_identity_and_extra_blocks() {
    for (field, key, _) in fields() {
        let bridge = ChatCompletionsBridge::new().with_reasoning_field(field);
        let mut identified_start = reasoning_start(0);
        if let StreamEvent::ItemStart { provider_id, .. } = &mut identified_start {
            *provider_id = Some("provider-item".into());
        }
        for (events, omitted_index, expected_text) in [
            (
                vec![
                    start(),
                    reasoning_start(0),
                    StreamEvent::ItemEnd { index: 0 },
                ],
                0,
                None,
            ),
            (
                vec![
                    start(),
                    identified_start,
                    reasoning_text(0, "must not leak"),
                    StreamEvent::ItemEnd { index: 0 },
                ],
                0,
                None,
            ),
            (
                vec![
                    start(),
                    reasoning_start(0),
                    reasoning_text(0, "first"),
                    StreamEvent::ItemEnd { index: 0 },
                    reasoning_start(1),
                    reasoning_text(1, "second"),
                    StreamEvent::ItemEnd { index: 1 },
                ],
                1,
                Some("first"),
            ),
        ] {
            let mut strict =
                bridge.stream_encoder(&request(json!([])), &ConversionOptions::default());
            let mut frames = Vec::new();
            let mut losses = Vec::new();
            let error = events
                .iter()
                .find_map(|event| strict.push(event, &mut frames, &mut losses).err())
                .expect("strict unsupported reasoning");
            assert_unrepresentable(error);

            let options = ConversionOptions {
                allow_loss: [LossScope::Reasoning].into(),
            };
            let mut encoder = bridge.stream_encoder(&request(json!([])), &options);
            frames.clear();
            losses.clear();
            for event in events.iter().chain(std::iter::once(&stop())) {
                encoder
                    .push(event, &mut frames, &mut losses)
                    .expect("permitted stream loss");
            }
            encoder
                .finish(&mut frames, &mut losses)
                .expect("complete stream");
            assert_eq!(losses.len(), 1);
            assert_eq!(losses[0].path, format!("/items/{omitted_index}"));
            let values = chunks(&frames);
            let fragments = values
                .iter()
                .filter_map(|value| value["choices"][0]["delta"].get(key))
                .collect::<Vec<_>>();
            match expected_text {
                Some(text) => assert_eq!(
                    fragments
                        .iter()
                        .map(|value| value.as_str().expect("reasoning text"))
                        .collect::<String>(),
                    text
                ),
                None => assert!(fragments.is_empty()),
            }
        }
    }
}

#[test]
fn structured_response_keeps_array_order_and_replays_on_the_next_request() {
    let bridge = ChatCompletionsBridge::new()
        .with_reasoning_details(true)
        .with_reasoning_field(ReasoningField::Reasoning);
    let output = bridge
        .decode_response(
            wire_response(json!({
                "role":"assistant","content":"answer","reasoning":"first second",
                "reasoning_details":[
                    {"type":"reasoning.text","text":"first","signature":"offline-signature",
                        "index":9,"format":"anthropic-claude-v1"},
                    {"type":"reasoning.encrypted","data":"offline-encrypted","index":3},
                    {"type":"reasoning.summary","summary":"overview","format":"openai-responses-v1"},
                    {"type":"reasoning.text","text":" second"}
                ]
            })).to_string().as_bytes(),
            &context(),
        )
        .expect("structured provider response");
    assert_eq!(
        output.content,
        response(json!([
            {"type":"reasoning","id":"r:0","text":"first","opaque":"offline-signature"},
            {"type":"reasoning","id":"r:1","opaque":"offline-encrypted"},
            {"type":"reasoning","id":"r:2","summary":["overview"]},
            {"type":"reasoning","id":"r:3","text":" second"},
            {"type":"text","id":"r:4","text":"answer"}
        ]))
        .content
    );

    let mut next = request(json!([]));
    next.messages = vec![
        Message::Assistant {
            content: output.content,
        },
        Message::User {
            content: vec![UserContent::Text(TextPart {
                text: "follow-up".into(),
                cache_control: None,
            })],
        },
    ];
    let encoded = bridge
        .encode_request(&next, &ConversionOptions::default())
        .expect("strict replay");
    assert!(encoded.losses.is_empty());
    let history = &encoded.body["messages"][0];
    assert_eq!(history["reasoning"], "first second");
    assert_eq!(
        history["reasoning_details"],
        json!([
            {"type":"reasoning.text","text":"first","signature":"offline-signature","index":0,"format":"unknown"},
            {"type":"reasoning.encrypted","data":"offline-encrypted","index":1,"format":"unknown"},
            {"type":"reasoning.summary","summary":"overview","index":2,"format":"unknown"},
            {"type":"reasoning.text","text":" second","index":3,"format":"unknown"}
        ])
    );
    let replayed = bridge
        .decode_request(encoded.body.to_string().as_bytes())
        .expect("decode replay");
    let expected_history: Message = serde_json::from_value(json!({
        "role":"assistant","content":[
            {"type":"reasoning","id":"/messages/0:0","text":"first","opaque":"offline-signature"},
            {"type":"reasoning","id":"/messages/0:1","opaque":"offline-encrypted"},
            {"type":"reasoning","id":"/messages/0:2","summary":["overview"]},
            {"type":"reasoning","id":"/messages/0:3","text":" second"},
            {"type":"text","id":"/messages/0:4","text":"answer"}
        ]
    }))
    .expect("expected history");
    assert_eq!(replayed.messages[0], expected_history);
}

#[test]
fn structured_response_encoding_normalizes_compound_items_without_a_plain_field() {
    let bridge = ChatCompletionsBridge::new().with_reasoning_details(true);
    let input = request(json!([]));
    let output = response(json!([
        {"type":"reasoning","id":"signed","summary":["first","second"],"text":"thought","opaque":"signature"},
        {"type":"reasoning","id":"hidden","summary":["third"],"opaque":"encrypted"},
        {"type":"reasoning","id":"empty_text","text":""}
    ]));
    let encoded = bridge
        .encode_response(&input, &output, &ConversionOptions::default())
        .expect("strict details response");
    assert!(encoded.losses.is_empty());
    let message = &encoded.body["choices"][0]["message"];
    assert!(message.get("reasoning").is_none() && message.get("reasoning_content").is_none());
    assert_eq!(
        message["reasoning_details"],
        json!([
            {"type":"reasoning.summary","summary":"first","index":0,"format":"unknown"},
            {"type":"reasoning.summary","summary":"second","index":1,"format":"unknown"},
            {"type":"reasoning.text","text":"thought","signature":"signature","index":2,"format":"unknown"},
            {"type":"reasoning.summary","summary":"third","index":3,"format":"unknown"},
            {"type":"reasoning.encrypted","data":"encrypted","index":4,"format":"unknown"},
            {"type":"reasoning.text","text":"","index":5,"format":"unknown"}
        ])
    );
    let roundtrip = bridge
        .decode_response(encoded.body.to_string().as_bytes(), &context())
        .expect("decode normalized response");
    assert_eq!(
        roundtrip.content,
        response(json!([
            {"type":"reasoning","id":"r:0","summary":["first"]},
            {"type":"reasoning","id":"r:1","summary":["second"]},
            {"type":"reasoning","id":"r:2","text":"thought","opaque":"signature"},
            {"type":"reasoning","id":"r:3","summary":["third"]},
            {"type":"reasoning","id":"r:4","opaque":"encrypted"},
            {"type":"reasoning","id":"r:5","text":""}
        ]))
        .content
    );
}

#[test]
fn structured_reasoning_rejects_conflicts_malformed_entries_and_unreplayable_metadata() {
    let bridge = ChatCompletionsBridge::new()
        .with_reasoning_field(ReasoningField::Reasoning)
        .with_reasoning_details(true);
    use ConversionErrorKind::{Invalid, Unrepresentable};
    for (extra, suffix, kind) in [
        (
            json!({"reasoning":"different","reasoning_details":[{"type":"reasoning.text","text":"thought"}]}),
            "/reasoning_details",
            Invalid,
        ),
        (
            json!({"reasoning_content":"thought","reasoning_details":[{"type":"reasoning.text","text":"thought"}]}),
            "/reasoning_content",
            Unrepresentable,
        ),
        (
            json!({"reasoning_details":[{"type":"reasoning.text","text":"thought","id":"provider-item"}]}),
            "/reasoning_details/0/id",
            Unrepresentable,
        ),
        (
            json!({"reasoning_details":[{"type":"reasoning.text","text":"thought","id":null}]}),
            "/reasoning_details/0/id",
            Unrepresentable,
        ),
        (
            json!({"reasoning_details":[{"type":"reasoning.text","text":"thought","format":4}]}),
            "/reasoning_details/0/format",
            Invalid,
        ),
        (
            json!({"reasoning_details":[{"type":"reasoning.text","text":"thought","index":-1}]}),
            "/reasoning_details/0/index",
            Invalid,
        ),
        (
            json!({"reasoning_details":[{"type":"reasoning.text","text":"thought","signature":false}]}),
            "/reasoning_details/0/signature",
            Invalid,
        ),
        (
            json!({"reasoning_details":[{"type":"reasoning.encrypted","data":null}]}),
            "/reasoning_details/0/data",
            Invalid,
        ),
        (
            json!({"reasoning_details":[{"type":"reasoning.summary"}]}),
            "/reasoning_details/0/summary",
            Invalid,
        ),
        (
            json!({"reasoning_details":[{"type":"reasoning.future","data":"offline"}]}),
            "/reasoning_details/0/type",
            Unrepresentable,
        ),
        (
            json!({"reasoning_details":[{"type":"reasoning.summary","summary":"s","data":"offline"}]}),
            "/reasoning_details/0/data",
            Unrepresentable,
        ),
        (
            json!({"reasoning_details":[null]}),
            "/reasoning_details/0",
            Invalid,
        ),
    ] {
        let mut message = extra.clone();
        message["role"] = json!("assistant");
        message["content"] = Value::Null;
        let input = json!({"model":"m","messages":[message.clone()]});
        assert!(
            matches!(
                bridge.decode_request(input.to_string().as_bytes()),
                Err(BridgeError::Conversion(error))
                    if error.kind == kind && error.path == format!("/messages/0{suffix}")
            ),
            "history {extra}"
        );
        assert!(
            matches!(
                bridge.decode_response(wire_response(message).to_string().as_bytes(), &context()),
                Err(BridgeError::Decode(error)) if error.path == format!("/choices/0/message{suffix}")
            ),
            "response {extra}"
        );
    }
}

#[test]
fn enabled_details_treat_null_and_empty_array_as_absent() {
    let bridge = ChatCompletionsBridge::new()
        .with_reasoning_field(ReasoningField::ReasoningContent)
        .with_reasoning_details(true);
    for details in [Value::Null, json!([])] {
        let message = json!({"role":"assistant","content":"answer","reasoning_details":details});
        let wire = json!({"model":"m","messages":[message.clone()]});
        let input = bridge
            .decode_request(wire.to_string().as_bytes())
            .expect("history");
        let output = bridge
            .decode_response(wire_response(message).to_string().as_bytes(), &context())
            .expect("response");
        assert!(matches!(&input.messages[0], Message::Assistant { content }
            if matches!(content.as_slice(), [AssistantContent::Text { text, .. }] if text == "answer")));
        assert!(
            matches!(output.content.as_slice(), [AssistantContent::Text { text, .. }] if text == "answer")
        );
        let encoded = bridge
            .encode_response(&input, &output, &ConversionOptions::default())
            .expect("encode response");
        assert!(
            encoded.body["choices"][0]["message"]
                .get("reasoning_details")
                .is_none()
        );

        let mut decoder = bridge.stream_decoder(&context());
        let mut events = Vec::new();
        decoder
            .push(chunk(json!({"reasoning_details":details})), &mut events)
            .expect("empty details");
        assert!(matches!(events.as_slice(), [StreamEvent::Start { .. }]));
    }
}

#[test]
fn provider_reasoning_identity_requires_explicit_loss_even_with_details_enabled() {
    let bridge = ChatCompletionsBridge::new().with_reasoning_details(true);
    let input = request(json!([
        {"type":"reasoning","id":"neutral","provider_id":"provider","opaque":"must-not-leak"}
    ]));
    assert_unrepresentable(
        bridge
            .encode_request(&input, &ConversionOptions::default())
            .expect_err("identity is unrepresentable"),
    );
    let encoded = bridge
        .encode_request(
            &input,
            &ConversionOptions {
                allow_loss: [LossScope::Reasoning].into(),
            },
        )
        .expect("allowed omission");
    assert_eq!(encoded.losses[0].path, "/messages/0/content/0");
    assert!(
        encoded.body["messages"][0]
            .get("reasoning_details")
            .is_none()
    );
}

#[test]
fn indexed_details_stream_text_summary_and_late_opaque_once_in_item_order() {
    let bridge = ChatCompletionsBridge::new()
        .with_reasoning_field(ReasoningField::Reasoning)
        .with_reasoning_details(true);
    let mut decoder = bridge.stream_decoder(&context());
    let mut events = Vec::new();
    decoder
        .push(chunk(json!({"role":"assistant"})), &mut events)
        .expect("start");
    events.clear();
    for (delta, expected) in [
        (
            json!({"reasoning":"thin","reasoning_details":[
                {"type":"reasoning.text","index":3,"text":"thin","format":"anthropic-claude-v1"}
            ]}),
            vec![reasoning_start(0), reasoning_text(0, "thin")],
        ),
        (
            json!({"reasoning":"king","reasoning_details":[
                {"type":"reasoning.text","index":3,"text":"king"},
                {"type":"reasoning.summary","index":7,"summary":"sum"}
            ]}),
            vec![
                reasoning_text(0, "king"),
                reasoning_start(1),
                reasoning_summary(1, 0, "sum"),
            ],
        ),
        (
            json!({"reasoning_details":[
                {"type":"reasoning.text","index":3,"signature":"offline-signature"},
                {"type":"reasoning.summary","index":7,"summary":"mary"}
            ]}),
            vec![
                reasoning_opaque(0, "offline-signature"),
                reasoning_summary(1, 0, "mary"),
            ],
        ),
        (
            json!({"reasoning_details":[
                {"type":"reasoning.text","index":3,"text":null,"signature":"offline-signature"}
            ]}),
            vec![],
        ),
    ] {
        decoder
            .push(chunk(delta), &mut events)
            .expect("reasoning delta");
        assert_eq!(events, expected);
        events.clear();
    }
    let encrypted = json!({"reasoning_details":[
        {"type":"reasoning.encrypted","index":9,"data":"offline-encrypted"}
    ]});
    let mut finish = chunks(&[chunk(encrypted.clone())]).remove(0);
    finish["choices"][0]["finish_reason"] = json!("stop");
    decoder
        .push(
            Frame {
                event: None,
                data: finish.to_string(),
            },
            &mut events,
        )
        .expect("terminal data");
    assert_eq!(
        events,
        [reasoning_start(2), reasoning_opaque(2, "offline-encrypted")]
    );
    events.clear();
    decoder
        .push(chunk(encrypted), &mut events)
        .expect("repeated encrypted value");
    assert!(events.is_empty());
    decoder
        .push(
            Frame {
                event: None,
                data: "[DONE]".into(),
            },
            &mut events,
        )
        .expect("done");
    decoder.finish(&mut events).expect("complete");
    assert_eq!(
        events,
        [
            StreamEvent::ItemEnd { index: 0 },
            StreamEvent::ItemEnd { index: 1 },
            StreamEvent::ItemEnd { index: 2 },
            StreamEvent::Stop {
                stop_reason: StopReason::EndTurn,
                usage: None
            }
        ]
    );
}

#[test]
fn unindexed_stream_details_use_stable_positions_within_each_kind() {
    let bridge = ChatCompletionsBridge::new().with_reasoning_details(true);
    let mut decoder = bridge.stream_decoder(&context());
    let mut events = Vec::new();
    decoder
        .push(chunk(json!({"role":"assistant"})), &mut events)
        .expect("start");
    events.clear();
    decoder
        .push(
            chunk(json!({"reasoning_details":[
                {"type":"reasoning.text","text":"first"},
                {"type":"reasoning.text","text":"second"}
            ]})),
            &mut events,
        )
        .expect("two unindexed starts");
    assert_eq!(
        events,
        [
            reasoning_start(0),
            reasoning_text(0, "first"),
            reasoning_start(1),
            reasoning_text(1, "second")
        ]
    );
    events.clear();
    decoder
        .push(
            chunk(json!({"reasoning_details":[
                {"type":"reasoning.encrypted","data":"terminal"},
                {"type":"reasoning.text","text":" continued"},
                {"type":"reasoning.text","signature":"second-signature"}
            ]})),
            &mut events,
        )
        .expect("unindexed continuations");
    assert_eq!(
        events,
        [
            reasoning_start(2),
            reasoning_opaque(2, "terminal"),
            reasoning_text(0, " continued"),
            reasoning_opaque(1, "second-signature"),
        ]
    );
}

#[test]
fn streaming_rejects_ambiguous_correlation_and_contradictory_updates() {
    let bridge = ChatCompletionsBridge::new()
        .with_reasoning_field(ReasoningField::Reasoning)
        .with_reasoning_details(true);
    let signed = json!({"reasoning_details":[
        {"type":"reasoning.text","index":2,"text":"thought","signature":"first"}
    ]});
    for (prefix, conflicting) in [
        (
            signed.clone(),
            json!({"reasoning_details":[{"type":"reasoning.text","index":2,"signature":"changed"}]}),
        ),
        (
            signed.clone(),
            json!({"reasoning_details":[{"type":"reasoning.encrypted","index":2,"data":"first"}]}),
        ),
        (
            signed.clone(),
            json!({"reasoning_details":[{"type":"reasoning.summary","index":1,"summary":"too late"}]}),
        ),
        (
            signed.clone(),
            json!({"reasoning_details":[{"type":"reasoning.text","text":"no index"}]}),
        ),
        (signed.clone(), json!({"reasoning":"unmatched plain delta"})),
        (json!({"reasoning":"plain first"}), signed.clone()),
        (
            json!({}),
            json!({"reasoning":"different","reasoning_details":[{"type":"reasoning.text","text":"thought"}]}),
        ),
        (
            json!({}),
            json!({"reasoning_details":[{"type":"reasoning.text","index":2,"signature":"orphan"}]}),
        ),
    ] {
        let mut decoder = bridge.stream_decoder(&context());
        let mut events = Vec::new();
        decoder
            .push(chunk(prefix), &mut events)
            .expect("valid prefix");
        assert!(
            matches!(decoder.push(chunk(conflicting.clone()), &mut events),
            Err(BridgeError::Decode(error)) if error.path.starts_with("/choices/0/delta/reasoning_details")),
            "{conflicting}"
        );
    }
}

#[test]
fn streaming_encoder_buffers_complete_details_and_preserves_item_start_order() {
    let bridge = ChatCompletionsBridge::new()
        .with_reasoning_field(ReasoningField::ReasoningContent)
        .with_reasoning_details(true);
    let mut encoder = bridge.stream_encoder(&request(json!([])), &ConversionOptions::default());
    let mut frames = Vec::new();
    let mut losses = Vec::new();
    for event in [
        start(),
        reasoning_start(0),
        reasoning_text(0, "thin"),
        reasoning_start(1),
        reasoning_opaque(1, "offline-encrypted"),
        StreamEvent::ItemEnd { index: 1 },
        StreamEvent::ItemStart {
            index: 2,
            id: "r:2".into(),
            provider_id: None,
            item: StreamItem::Text,
        },
        StreamEvent::Delta {
            index: 2,
            delta: StreamDelta::Text {
                text: "answer".into(),
            },
        },
        StreamEvent::ItemEnd { index: 2 },
        reasoning_summary(0, 1, "second"),
        reasoning_summary(0, 0, "first "),
        reasoning_summary(0, 0, "summary"),
        reasoning_text(0, "king"),
        reasoning_opaque(0, "offline-signature"),
        reasoning_opaque(0, "offline-signature"),
    ] {
        encoder
            .push(&event, &mut frames, &mut losses)
            .expect("buffered stream");
        assert_eq!(frames.len(), 1, "only role until the first item ends");
    }
    for event in [StreamEvent::ItemEnd { index: 0 }, stop()] {
        encoder
            .push(&event, &mut frames, &mut losses)
            .expect("complete stream");
    }
    encoder
        .finish(&mut frames, &mut losses)
        .expect("finished stream");
    assert!(losses.is_empty());
    let values = chunks(&frames);
    assert_eq!(
        values[1]["choices"][0]["delta"],
        json!({
            "reasoning_content":"thinking",
            "reasoning_details":[
                {"type":"reasoning.summary","summary":"first summary","index":0,"format":"unknown"},
                {"type":"reasoning.summary","summary":"second","index":1,"format":"unknown"},
                {"type":"reasoning.text","text":"thinking","signature":"offline-signature","index":2,"format":"unknown"}
            ]
        })
    );
    assert_eq!(
        values[2]["choices"][0]["delta"],
        json!({
            "reasoning_details":[{"type":"reasoning.encrypted","data":"offline-encrypted","index":3,"format":"unknown"}]
        })
    );
    assert_eq!(values[4]["choices"][0]["delta"]["content"], "answer");

    let mut decoder = bridge.stream_decoder(&context());
    let mut events = Vec::new();
    for frame in frames {
        decoder
            .push(frame, &mut events)
            .expect("decode normalized stream");
    }
    decoder.finish(&mut events).expect("complete stream");
    let reasoning_deltas = events
        .into_iter()
        .filter(|event| {
            matches!(
                event,
                StreamEvent::Delta {
                    delta: StreamDelta::ReasoningText { .. }
                        | StreamDelta::ReasoningSummary { .. }
                        | StreamDelta::ReasoningOpaque { .. },
                    ..
                }
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        reasoning_deltas,
        [
            reasoning_summary(0, 0, "first summary"),
            reasoning_summary(1, 0, "second"),
            reasoning_text(2, "thinking"),
            reasoning_opaque(2, "offline-signature"),
            reasoning_opaque(3, "offline-encrypted"),
        ]
    );
}

#[test]
fn late_provider_identity_drops_the_whole_buffered_reasoning_item_only_with_permission() {
    let bridge = ChatCompletionsBridge::new().with_reasoning_details(true);
    for allow_loss in [false, true] {
        let options = ConversionOptions {
            allow_loss: if allow_loss {
                [LossScope::Reasoning].into()
            } else {
                Default::default()
            },
        };
        let mut encoder = bridge.stream_encoder(&request(json!([])), &options);
        let mut frames = Vec::new();
        let mut losses = Vec::new();
        for event in [
            start(),
            reasoning_start(0),
            reasoning_text(0, "must not leak"),
        ] {
            encoder
                .push(&event, &mut frames, &mut losses)
                .expect("buffer prefix");
        }
        let result = encoder.push(
            &StreamEvent::Metadata(MetadataScope::Item {
                index: 0,
                provider_id: Some("unreplayable".into()),
                call_id: None,
                name: None,
            }),
            &mut frames,
            &mut losses,
        );
        if allow_loss {
            result.expect("explicit loss");
            for event in [
                StreamEvent::ItemEnd { index: 0 },
                reasoning_start(1),
                reasoning_text(1, "kept"),
                StreamEvent::ItemEnd { index: 1 },
                stop(),
            ] {
                encoder
                    .push(&event, &mut frames, &mut losses)
                    .expect("encode remainder");
            }
            let values = chunks(&frames);
            assert_eq!(
                values[1]["choices"][0]["delta"]["reasoning_details"][0],
                json!({"type":"reasoning.text","text":"kept","index":0,"format":"unknown"})
            );
            assert_eq!(losses.len(), 1);
            assert_eq!(losses[0].path, "/items/0");
        } else {
            assert_unrepresentable(result.expect_err("strict identity"));
            assert!(losses.is_empty());
        }
        assert!(
            frames
                .iter()
                .all(|frame| !frame.data.contains("must not leak"))
        );
    }
}

#[test]
fn summary_alias_decodes_as_one_summary_and_one_encrypted_item_in_history_and_response() {
    let bridge = ChatCompletionsBridge::new()
        .with_reasoning_field(ReasoningField::Reasoning)
        .with_reasoning_details(true);
    let mut message = json!({
        "role":"assistant","content":null,"reasoning":"Let me calculate...",
        "reasoning_details":[
            {"type":"reasoning.summary","summary":"Let me calculate...","format":"openai-responses-v1"},
            {"type":"reasoning.encrypted","data":"offline-encrypted","format":"openai-responses-v1"}
        ]
    });
    let wire = json!({"model":"m","messages":[message.clone()]});
    let input = bridge
        .decode_request(wire.to_string().as_bytes())
        .expect("history summary alias");
    let output = bridge
        .decode_response(
            wire_response(message.clone()).to_string().as_bytes(),
            &context(),
        )
        .expect("response summary alias");
    let Message::Assistant { content } = &input.messages[0] else {
        panic!("assistant history");
    };
    for content in [content, &output.content] {
        assert!(matches!(content.as_slice(), [
            AssistantContent::Reasoning { text: None, summary, opaque: None, .. },
            AssistantContent::Reasoning { text: None, opaque: Some(data), .. },
        ] if summary == &["Let me calculate..."] && data == "offline-encrypted"));
    }

    message["reasoning"] = json!("Let me calculate... extra");
    assert!(matches!(
        bridge.decode_response(wire_response(message).to_string().as_bytes(), &context()),
        Err(BridgeError::Decode(error)) if error.path == "/choices/0/message/reasoning_details"
    ));
}

#[test]
fn summary_alias_encodes_from_ordered_summaries_in_history_and_response() {
    let bridge = ChatCompletionsBridge::new()
        .with_reasoning_field(ReasoningField::Reasoning)
        .with_reasoning_details(true);
    let content = json!([
        {"type":"reasoning","id":"summary","summary":["Let me ", "calculate..."]},
        {"type":"reasoning","id":"encrypted","opaque":"offline-encrypted"}
    ]);
    let input = request(content.clone());
    let output = response(content);
    let history = bridge
        .encode_request(&input, &ConversionOptions::default())
        .expect("encode history");
    let encoded = bridge
        .encode_response(&input, &output, &ConversionOptions::default())
        .expect("encode response");
    assert!(history.losses.is_empty() && encoded.losses.is_empty());
    for message in [
        &history.body["messages"][0],
        &encoded.body["choices"][0]["message"],
    ] {
        assert_eq!(message["reasoning"], "Let me calculate...");
        assert_eq!(
            message["reasoning_details"],
            json!([
                {"type":"reasoning.summary","summary":"Let me ","format":"unknown","index":0},
                {"type":"reasoning.summary","summary":"calculate...","format":"unknown","index":1},
                {"type":"reasoning.encrypted","data":"offline-encrypted","format":"unknown","index":2}
            ])
        );
    }
    let decoded = bridge
        .decode_request(history.body.to_string().as_bytes())
        .expect("replay summary alias");
    assert!(
        matches!(&decoded.messages[0], Message::Assistant { content } if matches!(content.as_slice(), [
        AssistantContent::Reasoning { text: None, summary: first, .. },
        AssistantContent::Reasoning { text: None, summary: second, .. },
        AssistantContent::Reasoning { text: None, opaque: Some(data), .. },
    ] if first == &["Let me "] && second == &["calculate..."] && data == "offline-encrypted"))
    );
}

#[test]
fn summary_alias_streams_summary_fragments_without_duplicate_text() {
    let bridge = ChatCompletionsBridge::new()
        .with_reasoning_field(ReasoningField::Reasoning)
        .with_reasoning_details(true);
    let mut decoder = bridge.stream_decoder(&context());
    let mut events = Vec::new();
    decoder
        .push(chunk(json!({"role":"assistant"})), &mut events)
        .expect("start");
    events.clear();
    decoder
        .push(
            chunk(json!({
                "reasoning":"Let me ",
                "reasoning_details":[{"type":"reasoning.summary","summary":"Let me ","index":0}]
            })),
            &mut events,
        )
        .expect("summary fragment");
    assert_eq!(
        events,
        [reasoning_start(0), reasoning_summary(0, 0, "Let me ")]
    );
    events.clear();
    decoder
        .push(
            chunk(json!({
                "reasoning":"calculate...",
                "reasoning_details":[
                    {"type":"reasoning.summary","summary":"calculate...","index":0},
                    {"type":"reasoning.encrypted","data":"offline-encrypted","index":1}
                ]
            })),
            &mut events,
        )
        .expect("summary and encrypted delta");
    assert_eq!(
        events,
        [
            reasoning_summary(0, 0, "calculate..."),
            reasoning_start(1),
            reasoning_opaque(1, "offline-encrypted"),
        ]
    );
}
