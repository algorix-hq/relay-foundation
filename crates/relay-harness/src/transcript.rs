use std::ops::Range;

use relay_protocol::Message;

use crate::Step;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TranscriptEntry<E> {
    Message(Message),
    Step(Box<Step<E>>),
    Compaction(Compaction),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Compaction {
    pub entries: Range<usize>,
    pub replacement: Vec<Message>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Transcript<E> {
    entries: Vec<TranscriptEntry<E>>,
}

impl<E> Default for Transcript<E> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
        }
    }
}

impl<E> Transcript<E> {
    pub fn append(&mut self, entry: TranscriptEntry<E>) {
        self.entries.push(entry);
    }

    pub fn entries(&self) -> &[TranscriptEntry<E>] {
        &self.entries
    }
}
