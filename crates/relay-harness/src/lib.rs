mod running_step;
mod stream;
mod transcript;

use futures_core::{future::BoxFuture, stream::BoxStream};
use relay_protocol::{
    AssistantContent, ConversionLoss, Error, Request, Response, StopReason, StreamEvent,
};

pub use running_step::{
    CompletedItem, PartialItem, RunningStep, StepResult, StepRunError, StepUpdate,
};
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
        let mut step = self.start_step(request).await;
        // A source error historically takes precedence over malformed events in this API.
        while let Some((event, _)) = step.next_event(true).await {
            on_event(event);
        }
        step.into_step()
    }

    pub async fn start_step(&self, request: &Request) -> RunningStep<M::Error> {
        RunningStep::new(request, self.model.call(request).await)
    }

    pub async fn step_with_observer<O>(
        &self,
        request: &Request,
        mut observe: impl FnMut(StepUpdate<'_>) -> Result<(), O>,
    ) -> StepResult<M::Error, O> {
        let mut step = self.start_step(request).await;
        while let Some(update) = step.next_update().await {
            if let Err(error) = observe(update) {
                return step.interrupt(StepRunError::Observer(error));
            }
        }
        step.into_result()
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
        tool_requests(self.outcome.as_ref().ok())
    }
}

fn tool_requests(response: Option<&Response>) -> impl Iterator<Item = ToolRequest<'_>> {
    response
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
