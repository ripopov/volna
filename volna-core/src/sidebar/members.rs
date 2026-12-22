//! Container members and bounded whole-trace search, with shared selection, presentation
//! metadata and keyboard behavior.

use std::collections::BTreeSet;

use super::Key;
use crate::geometry::Modifiers;
use crate::icons::IconName;
use crate::selection;
use crate::trace::{TraceId, TraceSet, Traced};
use volna_trace::data::{Direction, Hierarchy, Member, ScopeId, SignalShape};

const MAX_SEARCH_ROWS: usize = 5000;

#[must_use]
pub fn member_detail(h: &Hierarchy, member: Member) -> String {
    match member {
        Member::Var(id) => {
            let v = h.var(id);
            format!(
                "{}{}",
                if v.var_type == "parameter" {
                    "param "
                } else {
                    ""
                },
                v.shape.dims()
            )
        }
        Member::Generator(id) => {
            if h.is_log(member) {
                "logger".into()
            } else {
                h.generators()[id].kind.clone()
            }
        }
    }
}

#[must_use]
pub fn describe(h: &Hierarchy, member: Member) -> String {
    let detail = match member {
        Member::Var(id) => {
            let v = h.var(id);
            format!(
                "{} {} · {}{}",
                v.var_type,
                v.shape.dims(),
                match v.direction {
                    Direction::Input => "input",
                    Direction::Output => "output",
                    Direction::InOut => "inout",
                    Direction::None => "internal",
                },
                if v.enum_table.is_some() {
                    " · enum"
                } else {
                    ""
                }
            )
        }
        Member::Generator(_) => {
            if h.is_log(member) {
                "log stream".into()
            } else {
                "generator".into()
            }
        }
    };
    format!("{} — {}", h.member_path(member), detail)
}

#[derive(Default)]
pub struct MemberListModel {
    pub scope: Option<Traced<ScopeId>>,
    pub filter: String,
    pub rows: Vec<Traced<Member>>,
    pub search_everywhere: bool,
    pub truncated: bool,
    pub notice: Option<String>,
    pub selected: BTreeSet<usize>,
    pub anchor: Option<usize>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MemberKeyOutcome {
    pub changed: bool,
    pub activate: Option<Vec<Traced<Member>>>,
    pub reveal: Option<usize>,
    pub focus_filter: bool,
}

/// Byte range to highlight in the original name for a lowercased query.
#[must_use]
pub fn member_match(name: &str, lower: &str) -> Option<std::ops::Range<usize>> {
    if lower.is_empty() {
        return None;
    }
    if name.is_ascii() {
        let start = name
            .as_bytes()
            .windows(lower.len())
            .position(|w| w.eq_ignore_ascii_case(lower.as_bytes()))?;
        return Some(start..start + lower.len());
    }
    let start = name.to_lowercase().find(lower)?;
    let end = start + lower.len();
    // A lowercase character can span a different number of bytes than the original.
    let mut offset = 0;
    let mut first = None;
    for (index, ch) in name.char_indices() {
        offset += ch.to_lowercase().map(char::len_utf8).sum::<usize>();
        if offset > start {
            first.get_or_insert(index);
        }
        if offset >= end {
            return Some(first?..index + ch.len_utf8());
        }
    }
    None
}

impl MemberListModel {
    pub fn reset(&mut self, traces: &TraceSet) {
        self.scope = None;
        self.search_everywhere = false;
        self.filter.clear();
        self.rebuild(traces);
    }

    pub fn remove_trace(&mut self, traces: &TraceSet, trace: TraceId) {
        if self.scope.is_some_and(|s| s.trace == trace) {
            self.scope = None;
        }
        self.rebuild(traces);
    }

    pub fn rebuild(&mut self, traces: &TraceSet) {
        self.rows.clear();
        self.notice = None;
        self.selected.clear();
        self.anchor = None;
        self.truncated = false;
        let filter = self.filter.to_lowercase();
        let matches = |name: &str| filter.is_empty() || member_match(name, &filter).is_some();
        match self.scope.filter(|_| !self.search_everywhere) {
            Some(scope) => {
                let Some(h) = traces.session(scope.trace).map(|s| s.hierarchy()) else {
                    return;
                };
                let s = h.scope(scope.item);
                self.rows.extend(
                    s.vars
                        .iter()
                        .filter(|&v| matches(h.var_name(v)))
                        .map(|v| scope.with(Member::Var(v))),
                );
                self.rows.extend(
                    s.generators
                        .iter()
                        .filter(|&g| matches(&h.generators()[g].name))
                        .map(|g| scope.with(Member::Generator(g))),
                );
            }
            None if !filter.is_empty() => {
                for (trace, session) in traces.loaded() {
                    let h = session.hierarchy();
                    let members = (0..h.var_count())
                        .map(Member::Var)
                        .chain((0..h.generators().len()).map(Member::Generator));
                    let room = MAX_SEARCH_ROWS + 1 - self.rows.len();
                    self.rows.extend(
                        members
                            .filter(|&m| matches(h.member_name(m)))
                            .take(room)
                            .map(|m| Traced::new(trace, m)),
                    );
                    if self.rows.len() > MAX_SEARCH_ROWS {
                        break;
                    }
                }
                self.truncated = self.rows.len() > MAX_SEARCH_ROWS;
                self.rows.truncate(MAX_SEARCH_ROWS);
            }
            None => {}
        }
    }

    pub fn set_scope(&mut self, traces: &TraceSet, scope: Option<Traced<ScopeId>>) {
        self.scope = scope;
        self.search_everywhere = false;
        self.rebuild(traces);
    }

    pub fn set_filter(&mut self, traces: &TraceSet, text: &str) {
        if self.filter != text {
            text.clone_into(&mut self.filter);
            self.rebuild(traces);
        }
    }

    fn is_searching(&self) -> bool {
        !self.filter.is_empty()
    }

    #[must_use]
    pub fn show_scope(&self) -> bool {
        self.whole_trace() && self.is_searching()
    }

    #[must_use]
    pub fn show_direction(&self, traces: &TraceSet) -> bool {
        self.rows.iter().any(|m| {
            m.item.var().is_some_and(|v| {
                traces
                    .session(m.trace)
                    .is_some_and(|s| s.hierarchy().var(v).direction != Direction::None)
            })
        })
    }

    #[must_use]
    pub fn whole_trace(&self) -> bool {
        self.scope.is_none() || self.search_everywhere
    }

    #[must_use]
    pub fn count_label(&self, traces: &TraceSet) -> String {
        let count = self.rows.len();
        if self.whole_trace() {
            return match count {
                _ if self.filter.is_empty() => String::new(),
                _ if self.truncated => format!("{count}+ matches"),
                1 => "1 match".into(),
                _ => format!("{count} matches"),
            };
        }
        if self.is_searching()
            && let Some((h, id)) = self.scope_of(traces)
        {
            let scope = h.scope(id);
            return format!("{count} of {}", scope.vars.len() + scope.generators.len());
        }
        count.to_string()
    }

    fn scope_of<'a>(&self, traces: &'a TraceSet) -> Option<(&'a Hierarchy, ScopeId)> {
        let scope = self.scope?;
        Some((traces.session(scope.trace)?.hierarchy(), scope.item))
    }

    #[must_use]
    pub fn breadcrumb(&self, traces: &TraceSet) -> String {
        if self.whole_trace() {
            return "All scopes".into();
        }
        let Some((h, id)) = self.scope_of(traces) else {
            return String::new();
        };
        let s = h.scope(id);
        let letter = match self.scope {
            Some(scope) if traces.is_combined() => format!("{} · ", scope.trace),
            _ => String::new(),
        };
        format!(
            "{letter}{} · {}{}",
            h.scope_path(id).join("."),
            s.kind,
            if s.component.is_empty() {
                String::new()
            } else {
                format!(" · {}", s.component)
            }
        )
    }

    pub fn select(&mut self, ix: usize, modifiers: Modifiers) {
        if ix < self.rows.len() {
            selection::select(&mut self.selected, &mut self.anchor, ix, modifiers);
        }
    }

    #[must_use]
    pub fn placeholder(&self, traces: &TraceSet) -> Option<&'static str> {
        if traces.first_loaded().is_none() {
            Some("Open a trace to browse variables")
        } else if !self.rows.is_empty() {
            None
        } else if self.whole_trace() && !self.is_searching() {
            Some("Type a member name to search all scopes")
        } else if !self.whole_trace()
            && let Some(scope) = self.scope_of(traces).map(|(h, id)| h.scope(id))
            && scope.vars.is_empty()
            && scope.generators.is_empty()
        {
            Some(if scope.children.is_empty() {
                "No members in this scope"
            } else {
                "No members here. Expand the scope to browse its children."
            })
        } else {
            Some("No matching members")
        }
    }

    pub fn key(&mut self, key: &Key, modifiers: Modifiers) -> MemberKeyOutcome {
        let mut out = MemberKeyOutcome::default();
        match key {
            Key::Enter if !self.selected.is_empty() => {
                out.activate = Some(self.selected.iter().map(|&i| self.rows[i]).collect());
            }
            Key::Up if self.anchor == Some(0) && !modifiers.shift => {
                self.selected.clear();
                self.anchor = None;
                out.focus_filter = true;
                out.changed = true;
            }
            Key::Down | Key::Up => {
                if self.rows.is_empty() {
                    return out;
                }
                let down = *key == Key::Down;
                let cur = self.anchor.unwrap_or(if down { usize::MAX } else { 0 });
                let next = if down {
                    cur.wrapping_add(1).min(self.rows.len() - 1)
                } else {
                    cur.saturating_sub(1)
                };
                let next = if cur == usize::MAX { 0 } else { next };
                if modifiers.shift {
                    self.selected.insert(next);
                } else {
                    self.selected.clear();
                    self.selected.insert(next);
                }
                self.anchor = Some(next);
                out.reveal = Some(next);
                out.changed = true;
            }
            Key::Escape => {
                out.changed = !self.selected.is_empty();
                self.selected.clear();
                self.anchor = None;
                out.focus_filter = true;
            }
            Key::Char(text) if !text.is_empty() && !modifiers.platform && !modifiers.control => {
                out.focus_filter = true;
                out.changed = true;
            }
            _ => {}
        }
        out
    }
}

#[must_use]
pub fn shape_icon(shape: SignalShape) -> IconName {
    match shape {
        SignalShape::Bit => IconName::Activity,
        SignalShape::Vector { .. } => IconName::Binary,
        SignalShape::Real => IconName::Sigma,
        SignalShape::Text => IconName::Type,
        SignalShape::Event => IconName::Zap,
    }
}

#[cfg(test)]
mod tests {
    use super::member_match;

    #[test]
    fn mixed_case_queries_highlight_the_original_member_spelling() {
        for (name, filter, expected) in [
            ("CPU_Core0", "core", "Core"),
            ("Straße", "ße", "ße"),
            ("\u{212A}elvin", "kel", "\u{212A}el"),
            ("\u{212A}elvin", "elv", "elv"),
        ] {
            let highlight = member_match(name, filter).unwrap();
            assert_eq!(&name[highlight], expected);
        }
    }
}
