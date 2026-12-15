//! Recording data: signal values, complete histories and the hierarchy model.

pub mod activity;
pub mod history;
pub mod loaded_tracks;
pub mod pipeline;
pub mod sizes;
pub mod source;
pub mod transactions;
pub mod value;
pub mod value_view;
pub mod vtr_source;
mod vtr_transactions;
mod vtr_values;

pub use activity::{
    AUTOMATIC_ACTIVITY_MEMORY, ActivityBuildInfo, ActivityIndex, ActivityLoadPolicy,
    ActivityMemoryRequired,
};
pub use history::SignalHistory;
pub use sizes::{ScopeSize, ScopeSizes};
pub use source::{
    Direction, Hierarchy, HierarchyBuilder, Scope, ScopeId, ScopeView, SignalRef, TraceInfo, VarId,
    Variable, VariableView,
};
pub use source::{Generator, GeneratorId, Member};
pub use value::{Bit, SignalShape, ValueKind, WaveValue};

pub(crate) mod hierarchy_columns;
