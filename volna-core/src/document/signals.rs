//! Shared raw signal loads. Only consumers retain a completed history.

use super::{Document, LoadRequest, TraceId, TraceRequest, Traced};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use volna_trace::data::{SignalHistory, SignalRef};

type Id = Traced<SignalRef>;
type History = Arc<dyn SignalHistory>;

#[derive(Clone, Default)]
pub(crate) enum SignalState {
    #[default]
    Loading,
    Ready(History),
    Failed(String),
}

#[derive(Clone, Default)]
pub(crate) struct SignalHandle(Arc<Mutex<SignalState>>);

impl SignalHandle {
    pub fn state(&self) -> SignalState {
        self.0.lock().unwrap().clone()
    }
}

struct Pending {
    handle: SignalHandle,
    // Clocks consume the history once to extract edges, without retaining it.
    clock: bool,
}

#[derive(Default)]
pub(super) struct Signals {
    pending: HashMap<Id, Pending>,
    completed: HashMap<Id, Weak<Mutex<SignalState>>>,
    until_prune: usize,
    retried: bool,
}

impl Signals {
    pub(super) fn remove_trace(&mut self, trace: TraceId) {
        self.pending.retain(|id, _| id.trace != trace);
        self.completed.retain(|id, _| id.trace != trace);
    }

    pub(super) fn finish(&mut self, id: Id, result: anyhow::Result<History>) {
        let Some(load) = self.pending.remove(&id) else {
            return;
        };
        if Arc::strong_count(&load.handle.0) == 1 {
            return;
        }
        *load.handle.0.lock().unwrap() = match result {
            Ok(history) => SignalState::Ready(history),
            Err(error) => SignalState::Failed(error.to_string()),
        };
        // Amortize cleanup even when a full registry loses one reader at a time.
        if self.until_prune == 0 {
            self.completed.retain(|_, handle| handle.strong_count() > 0);
            self.until_prune = self.completed.capacity().max(64);
        }
        self.until_prune -= 1;
        self.completed.insert(id, Arc::downgrade(&load.handle.0));
    }
}

impl Document {
    pub(crate) fn acquire_signal(&mut self, id: Id) -> SignalHandle {
        if let Some(load) = self.signals.pending.get(&id) {
            return load.handle.clone();
        }
        if let Some(handle) = self.signals.completed.get(&id).and_then(Weak::upgrade) {
            return SignalHandle(handle);
        }
        let handle = SignalHandle::default();
        self.queue_signal(id, handle.clone());
        handle
    }

    pub(crate) fn retry_signal(&mut self, id: Id) -> bool {
        let Some(handle) = self.signals.completed.get(&id).and_then(Weak::upgrade) else {
            return false;
        };
        {
            let mut state = handle.lock().unwrap();
            if !matches!(*state, SignalState::Failed(_)) {
                return false;
            }
            *state = SignalState::Loading;
        }
        self.signals.retried = true;
        self.signals.completed.remove(&id);
        self.queue_signal(id, SignalHandle(handle));
        true
    }

    pub(crate) fn take_signal_retry(&mut self) -> bool {
        std::mem::take(&mut self.signals.retried)
    }

    fn queue_signal(&mut self, signal: Id, handle: SignalHandle) {
        let Some((generation, session)) = self
            .traces
            .get(signal.trace)
            .and_then(|slot| Some((slot.generation, slot.session()?)))
        else {
            *handle.0.lock().unwrap() =
                SignalState::Failed(format!("Trace {} is unavailable", signal.trace));
            return;
        };
        self.signals.pending.insert(
            signal,
            Pending {
                handle,
                clock: false,
            },
        );
        if let Some(LoadRequest::Trace(TraceRequest::Signals {
            tag: trace,
            signals,
            generation: g,
            ..
        })) = self.requests.last_mut()
            && (*trace, *g) == (signal.trace, generation)
        {
            signals.push(signal.item);
        } else {
            self.requests
                .push(LoadRequest::Trace(TraceRequest::Signals {
                    tag: signal.trace,
                    generation,
                    session: session.clone(),
                    signals: vec![signal.item],
                }));
        }
    }

    #[must_use]
    pub fn is_pending(&self, signal: Traced<SignalRef>) -> bool {
        self.signals.pending.contains_key(&signal)
    }

    pub(super) fn request_clock_signals(&mut self, trace: TraceId) {
        let signals: Vec<_> = self
            .clocks
            .iter()
            .filter(|clock| clock.trace == trace)
            .filter_map(|clock| clock.source.signal())
            .collect();
        for signal in signals {
            let id = Traced::new(trace, signal);
            self.acquire_signal(id);
            if let Some(load) = self.signals.pending.get_mut(&id) {
                load.clock = true;
            }
        }
    }

    pub(crate) fn retain_queued_signals(
        &mut self,
        trace: TraceId,
        generation: u64,
        signals: &mut Vec<SignalRef>,
    ) -> bool {
        if !self.current(trace, generation) {
            return false;
        }
        signals.retain(|&signal| {
            let signal = Traced::new(trace, signal);
            if self
                .signals
                .pending
                .get(&signal)
                .is_some_and(|load| load.clock || Arc::strong_count(&load.handle.0) > 1)
            {
                true
            } else {
                self.signals.pending.remove(&signal);
                false
            }
        });
        !signals.is_empty()
    }

    #[must_use]
    pub fn pending_count(&self) -> usize {
        self.signals.pending.len()
    }
}
