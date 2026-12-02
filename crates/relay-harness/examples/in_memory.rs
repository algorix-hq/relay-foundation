use std::convert::Infallible;

use futures_core::future::BoxFuture;
use futures_executor::block_on;
use relay_harness::{
    Agent, Compaction, Model, ModelOutput, ModelReply, Transcript, TranscriptEntry,
};
use relay_protocol::{
    AssistantContent, Message, Request, Response, StopReason, TextPart, Timestamp, Tool,
    ToolConfig, ToolResultContent, UserContent, Version,
};
use serde_json::json;

struct CityModel;

impl Model for CityModel {
    type Error = Infallible;

    fn call<'a>(
        &'a self,
        request: &'a Request,
    ) -> BoxFuture<'a, Result<ModelReply<Self::Error>, Self::Error>> {
        Box::pin(async move {
            let has_result = matches!(
                request.messages.last(),
                Some(Message::User { content }) if matches!(
                    content.as_slice(),
                    [UserContent::ToolResult { tool_call_id, .. }] if tool_call_id == "lookup-1"
                )
            );
            let (id, content, stop_reason) = if has_result {
                ("final", vec![assistant_text("Seoul")], StopReason::EndTurn)
            } else {
                let tool = AssistantContent::ToolCall {
                    id: "tool-item".into(),
                    provider_id: None,
                    call_id: "lookup-1".into(),
                    name: "lookup".into(),
                    arguments: "{}".into(),
                    cache_control: None,
                };
                (
                    "first",
                    vec![assistant_text("I’ll check."), tool],
                    StopReason::ToolUse,
                )
            };
            Ok(ModelReply {
                output: ModelOutput::Response(Response {
                    version: request.version,
                    id: id.into(),
                    provider_id: None,
                    created_at: Timestamp {
                        observed_at: 0,
                        provider_created_at: None,
                    },
                    model: request.model.clone(),
                    content,
                    stop_reason,
                    usage: None,
                }),
                losses: Vec::new(),
            })
        })
    }
}

fn text(value: &str) -> TextPart {
    TextPart {
        text: value.into(),
        cache_control: None,
    }
}

fn assistant_text(value: &str) -> AssistantContent {
    AssistantContent::Text {
        id: "text-item".into(),
        provider_id: None,
        text: value.into(),
        cache_control: None,
    }
}

async fn run_application() {
    let agent = Agent::new(CityModel);
    let mut history = Transcript::default();
    let user = Message::User {
        content: vec![UserContent::Text(text("What city is in our records?"))],
    };
    history.append(TranscriptEntry::Message(user.clone()));

    let mut request = Request {
        version: Version::V1,
        model: "city-model".into(),
        messages: vec![
            Message::System {
                content: vec![text("Use the lookup tool.")],
            },
            user,
        ],
        tools: Some(ToolConfig {
            definitions: vec![Tool::Function {
                name: "lookup".into(),
                description: Some("Find a city".into()),
                parameters: json!({"type": "object", "properties": {}}),
                strict: None,
                cache_control: None,
            }],
            choice: None,
            parallel: None,
        }),
        parameters: None,
        response_format: None,
        reasoning: None,
        delivery: None,
    };
    let step = agent.step(&request).await;
    let tool = step.tool_requests().next().expect("lookup tool request");
    assert_eq!((tool.name, tool.arguments), ("lookup", "{}"));
    let result = Message::User {
        content: vec![UserContent::ToolResult {
            tool_call_id: tool.call_id.to_owned(),
            content: vec![ToolResultContent::Text(text("Seoul"))],
            is_error: None,
            cache_control: None,
        }],
    };
    let assistant = Message::Assistant {
        content: step
            .outcome
            .as_ref()
            .expect("first response")
            .content
            .clone(),
    };
    history.append(TranscriptEntry::Step(Box::new(step)));
    history.append(TranscriptEntry::Message(result.clone()));

    let compaction = Compaction {
        entries: 0..1,
        replacement: vec![Message::User {
            content: vec![UserContent::Text(text(
                "User requested the city on record.",
            ))],
        }],
    };
    request.messages.truncate(1);
    request.messages.extend(compaction.replacement.clone());
    request.messages.extend([assistant, result]);
    history.append(TranscriptEntry::Compaction(compaction));
    let final_step = agent.step(&request).await;
    let response = final_step.outcome.as_ref().expect("final response");
    assert_eq!(response.content, [assistant_text("Seoul")]);
    history.append(TranscriptEntry::Step(Box::new(final_step)));
    assert!(matches!(
        &history.entries()[0],
        TranscriptEntry::Message(Message::User { content })
            if content == &[UserContent::Text(text("What city is in our records?"))]
    ));
    println!("Seoul");
}

fn main() {
    block_on(run_application());
}
