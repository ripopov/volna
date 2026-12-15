//! The trace set seen from the app: adding a trace beside the open ones, closing one of
//! several, naming them, and what the panels and the sidebar do when the set changes.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Result;
use web_time::Instant;

use super::App;
use crate::Event;
use crate::document::TraceEdit;
use crate::trace::{Rescale, Retime, TraceId};
use volna_trace::session::{OpenSpec, Session};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TraceChip {
    pub trace: TraceId,
    pub name: String,
    pub source: String,
    pub format: Option<&'static str>,
    pub unit: Option<String>,
    pub signals: usize,
    pub loading: bool,
    pub closable: bool,
    pub renamed: bool,
}

impl TraceChip {
    #[must_use]
    pub fn detail(&self) -> String {
        match (self.format, &self.unit) {
            (Some(format), Some(unit)) => format!("{format} · {unit}"),
            _ => "opening…".into(),
        }
    }

    #[must_use]
    pub fn row_detail(&self) -> String {
        if self.loading {
            return self.detail();
        }
        let s = if self.signals == 1 { "" } else { "s" };
        format!("{} · {} signal{s}", self.detail(), self.signals)
    }

    #[must_use]
    pub fn tooltip(&self) -> String {
        format!("Trace {} · {} — {}", self.trace, self.name, self.source)
    }
}

impl App {
    #[must_use]
    pub fn trace_chips(&self) -> Vec<TraceChip> {
        let traces = self.doc.traces();
        let others = traces.len() > 1;
        traces
            .iter()
            .map(|slot| TraceChip {
                trace: slot.id,
                name: traces.name(slot.id).unwrap_or_default(),
                source: slot.source.clone(),
                format: slot.format(),
                unit: slot.unit().map(|u| u.label()),
                signals: slot.session().map_or(0, |s| s.info().signal_count),
                loading: matches!(slot.state(), crate::trace::SlotState::Loading),
                closable: !(others && slot.id == TraceId::A),
                renamed: slot.rename.is_some(),
            })
            .collect()
    }

    #[must_use]
    pub fn rows_revision(&self) -> (u64, u64) {
        let rows = self
            .panels
            .iter()
            .filter_map(|p| p.kind.waves())
            .map(super::super::wave::model::WaveModel::revision)
            .sum();
        (self.panels.revision(), rows)
    }

    pub fn members_on_waves(
        &self,
    ) -> std::collections::HashSet<crate::trace::Traced<volna_trace::data::Member>> {
        use volna_trace::data::Member;
        let rows = self
            .panels
            .iter()
            .filter_map(|p| p.kind.waves())
            .flat_map(|w| w.items().iter().map(|e| &e.row));
        let mut shown = std::collections::HashSet::new();
        for row in rows {
            if let Some(var) = row.signal().and_then(|s| s.source.var()) {
                shown.insert(var.map(Member::Var));
            } else if let Some(track) = row.lane_track()
                && let Some(h) = self.doc.hierarchy(track.trace)
                && let Some(id) = h.generators().iter().position(|g| g.track == track.item)
            {
                shown.insert(track.with(Member::Generator(id)));
            }
        }
        shown
    }

    #[must_use]
    pub fn trace_chip(&self, trace: TraceId) -> Option<TraceChip> {
        self.trace_chips().into_iter().find(|c| c.trace == trace)
    }

    pub fn add_resource(&mut self, spec: OpenSpec, uri: String) {
        self.add_trace(spec, Some(uri));
    }

    pub(crate) fn add_trace(&mut self, spec: OpenSpec, uri: Option<String>) {
        if self.doc.traces().is_empty() {
            match uri {
                Some(uri) => self.open_resource(spec, uri),
                None => self.open(spec),
            }
            return;
        }
        match self.doc.add_trace(spec) {
            Ok(id) => self.doc.set_uri(id, uri),
            Err(error) => self.events.push(Event::Notice(format!("{error:#}"))),
        }
        self.changed();
    }

    pub fn add_session(&mut self, session: Arc<dyn Session>) -> Result<TraceId> {
        let session = self.account_local_session(session)?;
        if !self.doc.is_loaded() {
            self.set_session(session);
            return Ok(TraceId::A);
        }
        let (trace, refined) = self.doc.add_session(session)?;
        self.trace_joined(trace, refined, Instant::now());
        Ok(trace)
    }

    pub(super) fn trace_visible(&mut self, trace: TraceId, refined: Option<u64>, now: Instant) {
        if let Some(factor) = refined {
            self.refine(factor, now);
        }
        self.scopes.add_trace(self.doc.traces(), trace);
        self.variables.rebuild(self.doc.traces());
        self.layout_changed();
    }

    pub(super) fn trace_joined(&mut self, trace: TraceId, refined: Option<u64>, now: Instant) {
        self.trace_visible(trace, refined, now);
        self.record_trace_step(format!("Add trace {trace}"), TraceEdit::Remove(trace), now);
    }

    fn record_trace_step(&mut self, label: String, inverse: TraceEdit, now: Instant) {
        if self.history.is_recording() && self.gesture_open() {
            let gesture = self.history.take_open();
            self.history.begin_command(self.panels.focused_id(), now);
            self.history
                .record(crate::history::Edit::Traces(inverse), Some(label));
            self.commit_step(now);
            self.history.resume_open(gesture);
            return;
        }
        let recording = self.history.is_recording();
        if !recording {
            self.begin_step(now);
        }
        self.doc.note_trace_edit(label, inverse);
        if !recording {
            self.end_step(now);
        }
    }

    fn refine(&mut self, factor: u64, now: Instant) {
        self.derived_editor = None;
        self.computations.clear();
        let by = Rescale::Finer(factor);
        self.history.retime(by);
        let Self { panels, doc, .. } = self;
        for panel in panels.iter_mut() {
            panel.kind.retime(by);
            if let Some(waves) = panel.kind.waves_mut() {
                waves.reload_rows(doc);
            }
            if let Some(table) = panel.kind.table_mut() {
                table.detach(doc);
                if let Err(error) = table.attach(doc, &HashMap::default()) {
                    table.state = crate::table::TableState::Failed(error.to_string());
                }
            }
            if let Some(pipeline) = panel.kind.pipeline_mut() {
                pipeline.refresh(doc);
            }
        }
        self.sync_analog_summaries();
        self.sync_group_summaries();
        self.workspace.scheduler.changed(now);
    }

    pub(super) fn remove_trace(&mut self, trace: TraceId) {
        let others = self.doc.traces().loaded().any(|(id, _)| id != trace);
        let Some(slot) = self.doc.traces().get(trace) else {
            return;
        };
        if slot.session().is_none() && others {
            self.doc.remove_trace(trace);
            self.scopes.remove_trace(self.doc.traces(), trace);
            self.layout_changed();
            self.workspace_trace_cancelled(trace);
            return;
        }
        if !others {
            self.close_trace();
            return;
        }
        if trace == TraceId::A {
            self.events.push(Event::Notice(
                "Trace A holds the workspace: close the other traces first, or close all.".into(),
            ));
            self.changed();
            return;
        }
        let label = format!("Close trace {trace}");
        for panel in self.panels.iter_mut() {
            panel.kind.forget_trace(&mut self.doc, trace, Some(&label));
        }
        let doomed: Vec<_> = self
            .panels
            .iter()
            .filter(|p| p.kind.shows_trace(trace))
            .map(|p| p.id)
            .collect();
        for id in doomed {
            if let Err(error) =
                self.restructure(Some(label.clone()), |panels| Ok(((), panels.close(id)?)))
            {
                self.events.push(Event::Notice(error.to_string()));
            }
        }
        self.collect_edits();
        self.sync_lane_tracks();
        self.sync_transaction_analysis();
        let Some(slot) = self.forget_trace(trace) else {
            return;
        };
        self.doc
            .note_trace_edit(label.clone(), TraceEdit::Restore(Box::new(slot)));
        self.history.name_step(label);
        self.layout_changed();
    }

    pub(crate) fn forget_trace(&mut self, trace: TraceId) -> Option<crate::trace::TraceSlot> {
        if self
            .derived_editor
            .as_ref()
            .is_some_and(|editor| editor.bindings.iter().any(|i| i.source.uses_trace(trace)))
        {
            self.derived_editor = None;
        }

        let Self { panels, doc, .. } = self;
        for panel in panels.iter_mut() {
            panel.kind.forget_trace(doc, trace, None);
        }
        for track in self.lane_tracks.1.iter().filter(|t| t.trace == trace) {
            self.doc.release_timeline(*track);
        }
        self.lane_tracks.1.retain(|t| t.trace != trace);
        let slot = self.doc.remove_trace(trace)?;
        self.scopes.remove_trace(self.doc.traces(), trace);
        self.variables.remove_trace(self.doc.traces(), trace);
        Some(slot)
    }

    pub(super) fn rename_trace(&mut self, trace: TraceId, name: Option<&str>) {
        if self.doc.rename_trace(trace, name) {
            self.layout_changed();
        }
    }

    pub(super) fn reveal_trace(&mut self, trace: TraceId) {
        let traces = self.doc.traces();
        if traces.session(trace).is_none() {
            return;
        }
        let node = if traces.is_combined() {
            crate::sidebar::TreeNode::trace(trace)
        } else {
            match self.scopes.visible.first() {
                Some((node, _)) => *node,
                None => return,
            }
        };
        self.scopes.select(node);
        self.variables
            .set_scope(self.doc.traces(), node.traced_scope());
        if let Some(row) = self.scopes.visible.iter().position(|(n, _)| *n == node) {
            self.events.push(Event::RevealScopeRow(row));
        }
        self.changed();
    }

    pub(super) fn apply_trace_edit(&mut self, edit: TraceEdit) -> Result<TraceEdit> {
        let inverse = match edit {
            TraceEdit::Remove(trace) => TraceEdit::Restore(Box::new(
                self.forget_trace(trace)
                    .ok_or_else(|| anyhow::anyhow!("trace {trace} is not open"))?,
            )),
            TraceEdit::Restore(slot) => {
                let trace = slot.id;
                if let Some(factor) = self.doc.restore_trace(*slot)? {
                    self.refine(factor, Instant::now());
                }
                self.scopes.add_trace(self.doc.traces(), trace);
                self.variables.rebuild(self.doc.traces());
                TraceEdit::Remove(trace)
            }
            TraceEdit::Rename(trace, name) => {
                TraceEdit::Rename(trace, self.doc.swap_trace_name(trace, name)?)
            }
        };
        self.layout_changed();
        Ok(inverse)
    }
}
