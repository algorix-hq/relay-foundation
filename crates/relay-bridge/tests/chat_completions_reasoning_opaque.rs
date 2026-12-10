use relay_bridge::{
    Bridge, ConversionOptions, DecodeContext, Frame, LossScope,
    chat_completions::{ChatCompletionsBridge, ReasoningField},
};
use relay_protocol::*;
use serde_json::{Value, json};

fn bridge() -> ChatCompletionsBridge {
    ChatCompletionsBridge::new()
        .with_reasoning_field(ReasoningField::ReasoningContent)
        .with_reasoning_opaque(true)
}

fn context() -> DecodeContext {
    DecodeContext {
        response_id: None,
        observed_at: 20,
    }
}

fn reasoning(id: &str, text: Option<&str>, opaque: Option<&str>) -> AssistantContent {
    AssistantContent::Reasoning {
        id: id.into(),
        provider_id: None,
        text: text.map(str::to_owned),
        summary: Vec::new(),
        opaque: opaque.map(str::to_owned),
    }
}

fn text(id: &str, text: &str) -> AssistantContent {
    AssistantContent::Text {
        id: id.into(),
        provider_id: None,
        text: text.into(),
        cache_control: None,
    }
}

fn history(content: Vec<AssistantContent>) -> Request {
    let mut request: Request = serde_json::from_value(json!({
        "version":"1","model":"m","messages":[],
        "parameters":{"max_output_tokens":32},
        "delivery":{"stream":true,"stream_usage":true}
    }))
    .expect("protocol request");
    request.messages.push(Message::Assistant { content });
    request
}

fn chunk(delta: Value, finish: Option<&str>) -> Frame {
    Frame {
        event: None,
        data: json!({
            "id":"r","object":"chat.completion.chunk","model":"m","created":10,
            "choices":[{"index":0,"delta":delta,"finish_reason":finish}]
        })
        .to_string(),
    }
}

/// Returns the reasoning item's text and opaque value assembled from stream events.
fn stream(
    bridge: &ChatCompletionsBridge,
    deltas: Vec<Value>,
) -> Vec<(Option<String>, Option<String>)> {
    let mut decoder = bridge.stream_decoder(&context());
    let mut events = Vec::new();
    let last = deltas.len() - 1;
    for (position, delta) in deltas.into_iter().enumerate() {
        decoder
            .push(
                chunk(delta, (position == last).then_some("stop")),
                &mut events,
            )
            .expect("chunk");
    }
    decoder
        .push(
            Frame {
                event: None,
                data: "[DONE]".into(),
            },
            &mut events,
        )
        .expect("done");
    decoder.finish(&mut events).expect("finish");
    let mut items = std::collections::BTreeMap::new();
    for event in events {
        match event {
            StreamEvent::ItemStart {
                index,
                item: StreamItem::Reasoning,
                ..
            } => {
                items.insert(index, (None::<String>, None::<String>));
            }
            StreamEvent::Delta { index, delta } => {
                let Some((text, opaque)) = items.get_mut(&index) else {
                    continue;
                };
                match delta {
                    StreamDelta::ReasoningText { text: part } => {
                        text.get_or_insert_default().push_str(&part);
                    }
                    StreamDelta::ReasoningOpaque { value } => {
                        assert!(opaque.replace(value).is_none(), "one opaque value");
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
    items.into_values().collect()
}

#[test]
fn buffered_and_streamed_carriers_attach_to_reasoning_with_or_without_text() {
    for (reasoning_text, carrier) in [
        (Some("thinking"), "signed-carrier"),
        (None, "redacted-carrier"),
    ] {
        let mut message = json!({"role":"assistant","content":"answer","reasoning_opaque":carrier});
        if let Some(reasoning_text) = reasoning_text {
            message["reasoning_content"] = json!(reasoning_text);
        }
        let body = json!({
            "id":"r","object":"chat.completion","model":"m","created":10,
            "choices":[{"index":0,"message":message,"finish_reason":"stop"}]
        });
        let buffered = bridge()
            .decode_response(&serde_json::to_vec(&body).unwrap(), &context())
            .expect("buffered response");
        assert_eq!(
            buffered.content,
            [
                reasoning("r:0", reasoning_text, Some(carrier)),
                text("r:1", "answer")
            ]
        );

        let mut deltas = Vec::new();
        if let Some(reasoning_text) = reasoning_text {
            deltas.push(json!({"role":"assistant","reasoning_content":reasoning_text}));
        }
        deltas.push(json!({"content":"answer"}));
        deltas.push(json!({"reasoning_opaque":carrier}));
        assert_eq!(
            stream(&bridge(), deltas),
            [(reasoning_text.map(str::to_owned), Some(carrier.to_owned()))]
        );
    }
}

#[test]
fn history_returns_the_carrier_beside_its_reasoning_text_or_alone() {
    for (reasoning_text, carrier) in [
        (Some("thinking"), "signed-carrier"),
        (None, "redacted-carrier"),
    ] {
        let encoded = bridge()
            .encode_request(
                &history(vec![
                    reasoning("thought", reasoning_text, Some(carrier)),
                    text("answer", "answer"),
                ]),
                &ConversionOptions::default(),
            )
            .expect("history");
        let message = &encoded.body["messages"][0];
        assert_eq!(message["reasoning_opaque"], carrier);
        assert_eq!(
            message.get("reasoning_content").and_then(Value::as_str),
            reasoning_text
        );
        assert!(encoded.losses.is_empty(), "{:?}", encoded.losses);

        let decoded = bridge()
            .decode_request(&serde_json::to_vec(&encoded.body).unwrap())
            .expect("decoded history");
        let Message::Assistant { content } = &decoded.messages[0] else {
            panic!("assistant history");
        };
        assert_eq!(
            content[0],
            reasoning("/messages/0:0", reasoning_text, Some(carrier))
        );
    }
}

#[test]
fn without_opt_in_the_carrier_is_neither_read_nor_sent() {
    let bridge =
        ChatCompletionsBridge::new().with_reasoning_field(ReasoningField::ReasoningContent);
    let streamed = stream(
        &bridge,
        vec![
            json!({"role":"assistant","reasoning_content":"thinking"}),
            json!({"reasoning_opaque":"carrier"}),
        ],
    );
    assert_eq!(streamed, [(Some("thinking".to_owned()), None)]);

    let encoded = bridge
        .encode_request(
            &history(vec![reasoning(
                "thought",
                Some("thinking"),
                Some("carrier"),
            )]),
            &ConversionOptions {
                allow_loss: [LossScope::Reasoning].into(),
            },
        )
        .expect("history");
    assert!(
        encoded.body["messages"][0]
            .get("reasoning_opaque")
            .is_none()
    );
    assert_eq!(encoded.losses.len(), 1);
}

#[test]
fn only_one_carrier_is_sent_per_message() {
    let encoded = bridge()
        .encode_request(
            &history(vec![
                reasoning("first", Some("one"), Some("first-carrier")),
                reasoning("second", None, Some("second-carrier")),
            ]),
            &ConversionOptions {
                allow_loss: [LossScope::Reasoning].into(),
            },
        )
        .expect("history");
    assert_eq!(
        encoded.body["messages"][0]["reasoning_opaque"],
        "first-carrier"
    );
    assert_eq!(encoded.losses.len(), 1);
}
