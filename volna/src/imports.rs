//! Progress and cancellation for background opens on desktop and in the browser.

use anyhow::ensure;
use std::collections::BTreeMap;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use volna_core::session::{LoadRequest, LoadResult};
use volna_core::trace::TraceId;
use volna_trace::session::OpenSpec;

#[derive(Default)]
pub(crate) struct Imports {
    pending: BTreeMap<(TraceId, u64), Cancellation>,
}

impl Imports {
    pub fn retain_current(&mut self, doc: &volna_core::document::Document) {
        self.pending.retain(|&(trace, generation), _| {
            doc.traces()
                .get(trace)
                .is_some_and(|slot| slot.generation() == generation)
        });
    }

    #[cfg(test)]
    pub fn converting(&self, trace: TraceId) -> bool {
        self.pending.keys().any(|&(id, _)| id == trace)
    }

    pub fn snapshot(&self, trace: TraceId) -> Option<vtr_progress::Snapshot> {
        self.pending
            .iter()
            .find(|((id, _), _)| *id == trace)
            .map(|(_, job)| job.progress.lock().expect("import progress lock").clone())
    }

    pub fn active(&self) -> Vec<TraceId> {
        self.pending.keys().map(|&(trace, _)| trace).collect()
    }

    #[cfg(test)]
    pub fn set_progress(&self, trace: TraceId, snapshot: vtr_progress::Snapshot) {
        let job = self
            .pending
            .iter()
            .find(|((id, _), _)| *id == trace)
            .unwrap()
            .1;
        *job.progress.lock().unwrap() = snapshot;
    }

    pub fn finish(&mut self, result: &LoadResult) {
        if let LoadResult::Opened {
            trace, generation, ..
        } = result
        {
            self.pending.remove(&(*trace, *generation));
        }
    }

    pub fn prepare(
        &mut self,
        request: LoadRequest,
    ) -> impl FnOnce() -> LoadResult + Send + 'static + use<> {
        let cancel = if let LoadRequest::Open {
            trace,
            generation,
            spec,
            ..
        } = &request
            && let Some(size) = input_size(spec)
        {
            let cancellation = Cancellation::default();
            cancellation
                .progress
                .lock()
                .expect("import progress lock")
                .input_bytes = size;
            let flag = cancellation.cancel.clone();
            let progress = cancellation.progress.clone();
            self.pending.insert((*trace, *generation), cancellation);
            Some((flag, progress))
        } else {
            None
        };
        move || match (request, cancel) {
            (
                LoadRequest::Open {
                    trace,
                    generation,
                    spec,
                    budget,
                },
                Some((cancel, progress)),
            ) => {
                #[cfg(not(target_family = "wasm"))]
                let path = match &spec {
                    OpenSpec::Path(path) => Some(path.clone()),
                    _ => None,
                };
                let result = spec.open_with(budget.as_ref(), |completed, total| {
                    ensure!(!cancel.load(Ordering::Relaxed), "open cancelled");
                    let mut status = progress.lock().expect("import progress lock");
                    status.phase = vtr_progress::Phase::Reading;
                    status.completed = completed;
                    status.total = total;
                    Ok(())
                });
                #[cfg(not(target_family = "wasm"))]
                let result = result.or_else(|error| {
                    if let Some(path) = path
                        && error.is::<volna_trace::session::KanataImportRequired>()
                    {
                        crate::native_import::kanata(&path, &cancel, progress)
                    } else {
                        Err(error)
                    }
                });
                LoadResult::Opened {
                    trace,
                    generation,
                    result,
                }
            }
            (request, _) => request.perform(),
        }
    }
}

#[derive(Default)]
struct Cancellation {
    cancel: Arc<AtomicBool>,
    progress: Arc<Mutex<vtr_progress::Snapshot>>,
}

impl Drop for Cancellation {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

fn input_size(spec: &OpenSpec) -> Option<u64> {
    match spec {
        #[cfg(not(target_family = "wasm"))]
        OpenSpec::Path(path) if is_import(&path.file_name()?.to_string_lossy()) => {
            Some(std::fs::metadata(path).map_or(0, |m| m.len()))
        }
        OpenSpec::Bytes { name, bytes } if is_import(name) => Some(bytes.len() as u64),
        _ => None,
    }
}

fn is_import(name: &str) -> bool {
    let path = std::path::Path::new(name);
    let path = if path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("gz"))
    {
        let Some(stem) = path.file_stem() else {
            return false;
        };
        std::path::Path::new(stem)
    } else {
        path
    };
    path.extension().is_some_and(|ext| {
        ["fst", "vcd", "kanata", "log"]
            .iter()
            .any(|suffix| ext.eq_ignore_ascii_case(suffix))
    })
}
