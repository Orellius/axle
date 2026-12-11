//! Index safety (spike lesson 1): an index from an earlier walk can point at a different element
//! in the next one (it once pressed Minimize on the wrong window). Every index-based action
//! carries a fingerprint of what the caller saw, and is re-resolved against a fresh walk, in the
//! same request, right before acting. Zero or several matches means refuse.

use serde::{Deserialize, Serialize};

use crate::node::{ancestry, Flat, Node, Rect};

/// Frames may drift by sub-point layout rounding between walks.
pub const FRAME_TOLERANCE: f64 = 2.0;

/// Containers whose content moves when scrolled.
const SCROLLERS: &[&str] = &[
    "AXScrollArea",
    "AXTable",
    "AXOutline",
    "AXList",
    "AXBrowser",
    "AXWebArea",
];
/// Longest context string kept in a fingerprint.
const MAX_CONTEXT_CHARS: usize = 120;

/// Roles whose children are one record: an unlabeled control in such a parent is told apart
/// by its neighbours' text (a row checkbox whose name sits in the next cell).
const RECORD_ROLES: &[&str] = &["AXRow", "AXCell"];

/// Stable text only: labels, and the text of non-editable static text. Editable values and
/// control states (a counter, a checkbox value) change while the element stays the same.
fn collect_text(n: &Node, out: &mut String) {
    let static_text = (n.role == "AXStaticText" && !n.settable)
        .then_some(n.value.as_deref())
        .flatten();
    for t in [n.label(), static_text].into_iter().flatten() {
        if out.chars().count() >= MAX_CONTEXT_CHARS {
            return;
        }
        if !t.is_empty() {
            out.push_str(t);
            out.push('|');
        }
    }
    for c in &n.children {
        collect_text(c, out);
    }
}

/// For an unlabeled node, the text that tells it apart from look-alikes: its descendants'
/// stable text, else, inside a row or cell, its siblings'. Labeled nodes get none, so typing
/// into a named field does not make it stale.
fn context(flat: &[Flat<'_>], index: usize) -> Option<String> {
    let n = flat[index].node;
    if n.label().is_some() {
        return None;
    }
    let mut s = String::new();
    for c in &n.children {
        collect_text(c, &mut s);
    }
    if s.is_empty() {
        if let Some(p) = flat[index]
            .parent
            .filter(|&p| RECORD_ROLES.contains(&flat[p].node.role.as_str()))
        {
            for sib in flat[p].node.children.iter().filter(|c| !std::ptr::eq(*c, n)) {
                collect_text(sib, &mut s);
            }
        }
    }
    (!s.is_empty()).then(|| s.chars().take(MAX_CONTEXT_CHARS).collect())
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Fingerprint {
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subrole: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame: Option<Rect>,
    /// Ancestor roles, root first.
    pub ancestry: Vec<String>,
    /// Nearby text for unlabeled nodes (see `context`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
}

impl Fingerprint {
    pub fn of(flat: &[Flat<'_>], index: usize) -> Option<Fingerprint> {
        let f = flat.get(index)?;
        Some(Fingerprint {
            role: f.node.role.clone(),
            subrole: f.node.subrole.clone(),
            label: f.node.label().map(str::to_string),
            frame: f.node.frame,
            ancestry: ancestry(flat, index),
            context: context(flat, index),
        })
    }

    /// Like `matches`, for an element whose content scrolled: inside a scrolling container, a
    /// named element (label or nearby text) keeps its identity when its frame shifts, as long as
    /// its size is the same.
    pub fn matches_scrolled(&self, other: &Fingerprint) -> bool {
        self.role == other.role
            && self.subrole == other.subrole
            && self.label == other.label
            && self.ancestry == other.ancestry
            && self.context == other.context
            && (self.label.is_some() || self.context.is_some())
            && self.ancestry.iter().any(|r| SCROLLERS.contains(&r.as_str()))
            && match (&self.frame, &other.frame) {
                (Some(a), Some(b)) => {
                    (a.w - b.w).abs() <= FRAME_TOLERANCE && (a.h - b.h).abs() <= FRAME_TOLERANCE
                }
                (None, None) => true,
                _ => false,
            }
    }

    pub fn matches(&self, other: &Fingerprint) -> bool {
        self.role == other.role
            && self.subrole == other.subrole
            && self.label == other.label
            && self.ancestry == other.ancestry
            && self.context == other.context
            && match (&self.frame, &other.frame) {
                (Some(a), Some(b)) => a.near(b, FRAME_TOLERANCE),
                (None, None) => true,
                _ => false,
            }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Resolved {
    /// The index still names the same element.
    Same { index: usize },
    /// The element now has another index; it matched uniquely.
    Moved { from: usize, to: usize },
}

impl Resolved {
    pub fn index(&self) -> usize {
        match self {
            Resolved::Same { index } => *index,
            Resolved::Moved { to, .. } => *to,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ResolveError {
    /// Nothing in the fresh tree matches what the caller saw.
    Stale {
        index: usize,
        found: Option<Box<Fingerprint>>,
    },
    /// Several elements match; acting on any of them would be a guess.
    Ambiguous { index: usize, candidates: Vec<usize> },
}

impl std::fmt::Display for ResolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ResolveError::Stale { index, found } => match found {
                Some(fp) => write!(
                    f,
                    "index {index} is stale: it is now a {} {:?}; refresh the tree",
                    fp.role, fp.label
                ),
                None => write!(f, "index {index} is stale: no such element now; refresh the tree"),
            },
            ResolveError::Ambiguous { index, candidates } => {
                write!(
                    f,
                    "index {index} is ambiguous: {} elements match ({candidates:?}); refresh the tree",
                    candidates.len()
                )
            }
        }
    }
}

impl std::error::Error for ResolveError {}

fn ancestry_matches(flat: &[Flat<'_>], index: usize, want: &[String]) -> bool {
    if flat[index].depth != want.len() {
        return false;
    }
    let mut p = flat[index].parent;
    for expected in want.iter().rev() {
        let Some(i) = p else { return false };
        if flat[i].node.role != *expected {
            return false;
        }
        p = flat[i].parent;
    }
    p.is_none()
}

fn node_matches(flat: &[Flat<'_>], index: usize, seen: &Fingerprint, scrolled: bool) -> bool {
    let n = flat[index].node;
    if n.role != seen.role || n.subrole != seen.subrole || n.label() != seen.label.as_deref() {
        return false;
    }
    let frame_ok = match (&seen.frame, &n.frame) {
        (Some(a), Some(b)) if scrolled => {
            (a.w - b.w).abs() <= FRAME_TOLERANCE && (a.h - b.h).abs() <= FRAME_TOLERANCE
        }
        (Some(a), Some(b)) => a.near(b, FRAME_TOLERANCE),
        (None, None) => true,
        _ => false,
    };
    if !frame_ok || !ancestry_matches(flat, index, &seen.ancestry) {
        return false;
    }
    if seen.label.is_some() {
        // Labeled nodes always have `context == None`.
        seen.context.is_none()
    } else {
        context(flat, index) == seen.context
    }
}

/// Re-resolve `index` (from an earlier walk, with the fingerprint seen then) against `fresh`.
/// Acts only on a unique match: if several elements match, even when one of them sits at
/// `index`, the index alone cannot say which one the caller meant.
pub fn resolve(fresh: &[Flat<'_>], index: usize, seen: &Fingerprint) -> Result<Resolved, ResolveError> {
    let candidates: Vec<usize> = (0..fresh.len())
        .filter(|&i| node_matches(fresh, i, seen, false))
        .collect();
    // Nothing in place: the element may have scrolled (same size, inside a scroller).
    let candidates = if candidates.is_empty()
        && (seen.label.is_some() || seen.context.is_some())
        && seen.ancestry.iter().any(|r| SCROLLERS.contains(&r.as_str()))
    {
        (0..fresh.len())
            .filter(|&i| node_matches(fresh, i, seen, true))
            .collect()
    } else {
        candidates
    };
    match candidates.as_slice() {
        [i] if *i == index => Ok(Resolved::Same { index }),
        [to] => Ok(Resolved::Moved { from: index, to: *to }),
        [] => Err(ResolveError::Stale {
            index,
            found: Fingerprint::of(fresh, index).map(Box::new),
        }),
        _ => Err(ResolveError::Ambiguous { index, candidates }),
    }
}
