mod capability;
mod stream;
mod transcript;

use std::future::poll_fn;

use futures_core::{future::BoxFuture, stream::BoxStream};
use relay_protocol::{
    AssistantContent, ConversionLoss, Error, Request, Response, StopReason, StreamEvent,
};

pub use capability::{Skill, SkillSource, ToolSource};
pub use transcript::{Compaction, Transcript, TranscriptEntry};

pub trait Model {
    type Error;

    fn call<'a>(
        &'a self,
        request: &'a Request,
    ) -> BoxFuture<'a, Result<ModelReply<Self::Error>, Self::Error>>;
}

pub struct ModelReply<E> {
    pub output: ModelOutput<E>,
    pub losses: Vec<ConversionLoss>,
}

pub enum ModelOutput<E> {
    Response(Response),
    Stream(BoxStream<'static, Result<StreamEvent, E>>),
}

#[derive(Clone, Debug)]
pub struct Agent<M> {
    model: M,
}

impl<M: Model> Agent<M> {
    pub fn new(model: M) -> Self {
        Self { model }
    }

    pub async fn step(&self, request: &Request) -> Step<M::Error> {
        self.step_with_events(request, |_| {}).await
    }

    pub async fn step_with_events(
        &self,
        request: &Request,
        mut on_event: impl FnMut(&StreamEvent),
    ) -> Step<M::Error> {
        let ModelReply { output, losses } = match self.model.call(request).await {
            Ok(reply) => reply,
            Err(error) => {
                return Step {
                    outcome: Err(StepError::Model(error)),
                    events: Vec::new(),
                    losses: Vec::new(),
                };
            }
        };
        let mut events = Vec::new();
        let outcome = match output {
            ModelOutput::Response(response) => Ok(response),
            ModelOutput::Stream(mut source) => loop {
                match poll_fn(|context| source.as_mut().poll_next(context)).await {
                    Some(Ok(event)) => {
                        on_event(&event);
                        events.push(event);
                    }
                    Some(Err(error)) => break Err(StepError::Model(error)),
                    None => break stream::assemble(request, &events).map_err(StepError::Stream),
                }
            },
        };
        Step {
            outcome,
            events,
            losses,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step<E> {
    pub outcome: Result<Response, StepError<E>>,
    pub events: Vec<StreamEvent>,
    pub losses: Vec<ConversionLoss>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StepError<E> {
    Model(E),
    Stream(Error),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToolRequest<'a> {
    pub call_id: &'a str,
    pub name: &'a str,
    pub arguments: &'a str,
}

impl<E> Step<E> {
    pub fn tool_requests(&self) -> impl Iterator<Item = ToolRequest<'_>> {
        self.outcome
            .as_ref()
            .ok()
            .filter(|response| {
                matches!(
                    response.stop_reason,
                    StopReason::EndTurn | StopReason::ToolUse | StopReason::StopSequence
                )
            })
            .into_iter()
            .flat_map(|response| &response.content)
            .filter_map(|part| {
                let AssistantContent::ToolCall {
                    call_id,
                    name,
                    arguments,
                    ..
                } = part
                else {
                    return None;
                };
                if call_id.trim().is_empty()
                    || name.trim().is_empty()
                    || !serde_json::from_str::<serde_json::Value>(arguments)
                        .is_ok_and(|value| value.is_object())
                {
                    return None;
                }
                Some(ToolRequest {
                    call_id,
                    name,
                    arguments,
                })
            })
    }
}
