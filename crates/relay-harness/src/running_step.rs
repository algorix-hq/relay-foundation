use std::{convert::Infallible, future::poll_fn};

use futures_core::stream::BoxStream;
use relay_protocol::{AssistantContent, ConversionLoss, Error, Request, Response, StreamEvent};

use crate::{
    ModelOutput, ModelReply, Step, StepError, ToolRequest, stream::Assembly, tool_requests,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompletedItem<'a> {
    pub index: u32,
    /// A typed item may have an additional unknown content part at the same index.
    pub content: &'a [AssistantContent],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PartialItem {
    pub index: u32,
    pub content: Vec<AssistantContent>,
    pub complete: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepUpdate<'a> {
    Response(&'a Response),
    Event {
        event: &'a StreamEvent,
        completed_item: Option<CompletedItem<'a>>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StepRunError<E, O = Infallible> {
    Step(StepError<E>),
    Observer(O),
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StepResult<E, O = Infallible> {
    pub outcome: Result<Response, StepRunError<E, O>>,
    pub events: Vec<StreamEvent>,
    pub losses: Vec<ConversionLoss>,
    /// Recoverable items on interruption, in start order. Missing tool metadata
    /// in incomplete items is represented by empty strings.
    pub partial: Vec<PartialItem>,
}

impl<E, O> StepResult<E, O> {
    pub fn tool_requests(&self) -> impl Iterator<Item = ToolRequest<'_>> {
        tool_requests(self.outcome.as_ref().ok())
    }
}

pub struct RunningStep<E> {
    assembly: Assembly,
    source: Option<BoxStream<'static, Result<StreamEvent, E>>>,
    response: Option<Response>,
    response_observed: bool,
    model_error: Option<E>,
    stream_error: Option<Error>,
    events: Vec<StreamEvent>,
    losses: Vec<ConversionLoss>,
}

impl<E> RunningStep<E> {
    pub(super) fn new(request: &Request, reply: Result<ModelReply<E>, E>) -> Self {
        let mut step = Self {
            assembly: Assembly::new(request),
            source: None,
            response: None,
            response_observed: false,
            model_error: None,
            stream_error: None,
            events: Vec::new(),
            losses: Vec::new(),
        };
        match reply {
            Ok(ModelReply { output, losses }) => {
                step.losses = losses;
                match output {
                    ModelOutput::Response(response) => step.response = Some(response),
                    ModelOutput::Stream(source) => step.source = Some(source),
                }
            }
            Err(error) => step.model_error = Some(error),
        }
        step
    }

    /// Returns one accepted update. A stream's `Stop` remains provisional until
    /// clean EOF. After `None`, call [`Self::finish`] for the terminal outcome.
    pub async fn next_update(&mut self) -> Option<StepUpdate<'_>> {
        if self.response.is_some() && !self.response_observed {
            self.response_observed = true;
            return self.response.as_ref().map(StepUpdate::Response);
        }
        self.next_event(false)
            .await
            .map(|(event, completed_item)| StepUpdate::Event {
                event,
                completed_item,
            })
    }

    pub async fn finish(mut self) -> StepResult<E> {
        while self.next_update().await.is_some() {}
        self.into_result()
    }

    /// Cancels without polling the source again. A caller selecting against
    /// cancellation can drop a pending [`Self::next_update`] future, then abort.
    pub fn abort(self) -> StepResult<E> {
        self.interrupt(StepRunError::Cancelled)
    }

    pub(super) async fn next_event(
        &mut self,
        include_invalid: bool,
    ) -> Option<(&StreamEvent, Option<CompletedItem<'_>>)> {
        let source = self.source.as_mut()?;
        let event = match poll_fn(|context| source.as_mut().poll_next(context)).await {
            Some(Ok(event)) => event,
            Some(Err(error)) => {
                self.model_error = Some(error);
                self.source = None;
                return None;
            }
            None => {
                self.source = None;
                return None;
            }
        };
        let completed_item = if self.stream_error.is_some() {
            None
        } else {
            match self.assembly.push(&event, self.events.len()) {
                Ok(completed_item) => completed_item,
                Err(error) => {
                    self.stream_error = Some(error);
                    if !include_invalid {
                        self.source = None;
                        self.events.push(event);
                        return None;
                    }
                    None
                }
            }
        };
        self.events.push(event);
        Some((self.events.last()?, completed_item))
    }

    pub(super) fn into_step(mut self) -> Step<E> {
        Step {
            outcome: self.outcome(),
            events: self.events,
            losses: self.losses,
        }
    }

    pub(super) fn into_result<O>(mut self) -> StepResult<E, O> {
        match self.outcome() {
            Ok(response) => StepResult {
                outcome: Ok(response),
                events: self.events,
                losses: self.losses,
                partial: Vec::new(),
            },
            Err(error) => self.interrupt(StepRunError::Step(error)),
        }
    }

    pub(super) fn interrupt<O>(self, error: StepRunError<E, O>) -> StepResult<E, O> {
        let partial = match self.response {
            Some(response) if self.response_observed => (0..=u32::MAX)
                .zip(response.content)
                .map(|(index, content)| PartialItem {
                    index,
                    content: vec![content],
                    complete: true,
                })
                .collect(),
            _ => self.assembly.into_partial(),
        };
        StepResult {
            outcome: Err(error),
            events: self.events,
            losses: self.losses,
            partial,
        }
    }

    fn outcome(&mut self) -> Result<Response, StepError<E>> {
        if let Some(error) = self.model_error.take() {
            return Err(StepError::Model(error));
        }
        if let Some(error) = self.stream_error.take() {
            return Err(StepError::Stream(error));
        }
        match self.response.take() {
            Some(response) => Ok(response),
            None => self.assembly.finish().map_err(StepError::Stream),
        }
    }
}
