//! Diff between two trees of the same window: what the model needs after an action instead of
//! a fresh tree or a screenshot.
//!
//! Nodes are matched by a structural key: the path of `role:label#n` segments from the root,
//! where `n` counts earlier siblings with the same role and label. Values, frames and flags are
//! not part of the key, so a label whose text changes is "changed", not removed and re-added.

use std::collections::HashMap;
use std::fmt::Write as _;

use crate::node::{flatten, Flat, Node, Rect};
use crate::serialize::{clip, describe, lines_from_flat, quote, Options, MAX_FIELD_CHARS};

/// A frame-only change this small on every edge (points) is layout jitter: summarised, not listed.
/// No wider than a fingerprint's frame tolerance, so an index the model holds still resolves
/// after a move the diff did not list.
pub const JITTER_PT: f64 = crate::resolve::FRAME_TOLERANCE;
/// Most lines shown inside an added sheet, dialog or popover.
pub const MAX_EXPANDED_LINES: usize = 40;

#[derive(Clone, Debug, PartialEq)]
pub enum Field {
    Value {
        old: Option<String>,
        new: Option<String>,
    },
    Frame {
        old: Option<Rect>,
        new: Option<Rect>,
    },
    Flag {
        name: &'static str,
        now: bool,
    },
    Actions {
        old: Vec<String>,
        new: Vec<String>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum Change {
    /// Index in the new tree, plus how many descendants came with it.
    Added { index: usize, descendants: usize },
    /// Index in the old tree.
    Removed { index: usize, descendants: usize },
    Changed {
        old_index: usize,
        index: usize,
        fields: Vec<Field>,
    },
}

/// Containers whose label is not part of their diff key.
const UNKEYED_LABEL_ROLES: &[&str] = &["AXWindow", "AXSheet", "AXWebArea", "AXScrollArea", "AXBrowser"];

pub fn keys(flat: &[Flat<'_>]) -> Vec<String> {
    let mut keys: Vec<String> = Vec::with_capacity(flat.len());
    // (parent index, role, label) -> count so far
    let mut seen: HashMap<(Option<usize>, &str, &str), usize> = HashMap::with_capacity(flat.len());
    for f in flat {
        // The window and document containers change their title as the user navigates (a
        // browser page, a Finder folder); keying them by it would re-add the whole tree.
        let label = if f.parent.is_none() || UNKEYED_LABEL_ROLES.contains(&f.node.role.as_str()) {
            ""
        } else {
            f.node.label().unwrap_or("")
        };
        let n = seen.entry((f.parent, f.node.role.as_str(), label)).or_insert(0);
        let idx = *n;
        *n += 1;
        let parent_len = f.parent.map_or(0, |p| keys[p].len() + 1);
        let mut key = String::with_capacity(parent_len + f.node.role.len() + label.len() + 6);
        if let Some(p) = f.parent {
            key.push_str(&keys[p]);
            key.push('/');
        }
        let _ = write!(key, "{}:{}#{idx}", f.node.role, label);
        keys.push(key);
    }
    keys
}

fn fields(a: &Node, b: &Node) -> Vec<Field> {
    let mut out = Vec::new();
    if a.value != b.value {
        out.push(Field::Value {
            old: a.value.clone(),
            new: b.value.clone(),
        });
    }
    let frame_moved = match (a.frame, b.frame) {
        (Some(x), Some(y)) => !x.near(&y, 0.5),
        (x, y) => x.is_some() != y.is_some(),
    };
    if frame_moved {
        out.push(Field::Frame {
            old: a.frame,
            new: b.frame,
        });
    }
    for (name, x, y) in [
        ("focused", a.focused, b.focused),
        ("selected", a.selected, b.selected),
        ("enabled", a.enabled, b.enabled),
        ("settable", a.settable, b.settable),
    ] {
        if x != y {
            out.push(Field::Flag { name, now: y });
        }
    }
    if a.actions != b.actions {
        out.push(Field::Actions {
            old: a.actions.clone(),
            new: b.actions.clone(),
        });
    }
    out
}

/// Changes from `old` to `new`, in new-tree order (removals last, in old-tree order).
/// An added or removed subtree is reported once, at its top.
pub fn diff(old: &Node, new: &Node) -> Vec<Change> {
    let (fo, fnw) = (flatten(old), flatten(new));
    diff_flat(&fo, &fnw)
}

/// Like [`diff`], reusing already-flattened trees so callers avoid redundant tree walks.
pub fn diff_flat(fo: &[Flat<'_>], fnw: &[Flat<'_>]) -> Vec<Change> {
    let (ko, kn) = (keys(fo), keys(fnw));
    let mut old_by_key: HashMap<&str, usize> = HashMap::with_capacity(ko.len());
    for (i, k) in ko.iter().enumerate() {
        old_by_key.insert(k.as_str(), i);
    }
    let mut new_by_key: HashMap<&str, usize> = HashMap::with_capacity(kn.len());
    for (i, k) in kn.iter().enumerate() {
        new_by_key.insert(k.as_str(), i);
    }

    let mut out = Vec::new();
    for (i, k) in kn.iter().enumerate() {
        match old_by_key.get(k.as_str()) {
            Some(&oi) => {
                let fs = fields(fo[oi].node, fnw[i].node);
                if !fs.is_empty() {
                    out.push(Change::Changed {
                        old_index: oi,
                        index: i,
                        fields: fs,
                    });
                }
            }
            None => {
                let parent_new = fnw[i]
                    .parent
                    .is_none_or(|p| old_by_key.contains_key(kn[p].as_str()));
                if parent_new {
                    out.push(Change::Added {
                        index: i,
                        descendants: fnw[i].node.count() - 1,
                    });
                }
            }
        }
    }
    for (i, k) in ko.iter().enumerate() {
        if !new_by_key.contains_key(k.as_str()) {
            let parent_kept = fo[i]
                .parent
                .is_none_or(|p| new_by_key.contains_key(ko[p].as_str()));
            if parent_kept {
                out.push(Change::Removed {
                    index: i,
                    descendants: fo[i].node.count() - 1,
                });
            }
        }
    }
    out
}

fn opt_q(s: &Option<String>) -> String {
    match s {
        Some(v) => quote(v),
        None => "none".into(),
    }
}

/// The last `n` chars of `s` as one line, `…` in front when cut.
fn clip_tail(s: &str, n: usize) -> String {
    if n == 0 {
        return if s.is_empty() { String::new() } else { "…".into() };
    }
    let mut it = s.char_indices().rev();
    let Some((start, _)) = it.nth(n - 1) else {
        return clip(s, n);
    };
    if it.next().is_some() {
        format!("…{}", clip(&s[start..], n))
    } else {
        clip(s, n)
    }
}

fn q(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\\\""))
}

/// A value change. Short values print whole (`value "a" -> "b"`). When the two values clip to
/// the same text, show the part that changed: the new tail when text was appended (a log), else
/// a window around the first difference on both sides.
pub fn value_change(old: &Option<String>, new: &Option<String>) -> String {
    let (Some(a), Some(b)) = (old, new) else {
        return format!("value {} -> {}", opt_q(old), opt_q(new));
    };
    let (qa, qb) = (quote(a), quote(b));
    if qa != qb {
        return format!("value {qa} -> {qb}");
    }
    let (ca, cb): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    if cb.len() > ca.len() && b.starts_with(a.as_str()) {
        return format!(
            "value +{} chars at the end: {}",
            cb.len() - ca.len(),
            q(&clip_tail(b, MAX_FIELD_CHARS))
        );
    }
    if ca.len() > cb.len() && a.starts_with(b.as_str()) {
        return format!(
            "value -{} chars at the end, now ends {}",
            ca.len() - cb.len(),
            q(&clip_tail(b, MAX_FIELD_CHARS))
        );
    }
    let p = ca.iter().zip(&cb).take_while(|(x, y)| x == y).count();
    let max_q = ca.len().min(cb.len()) - p;
    let sfx = ca
        .iter()
        .rev()
        .zip(cb.iter().rev())
        .take(max_q)
        .take_while(|(x, y)| x == y)
        .count();
    const CTX: usize = 20;
    const MID: usize = 60;
    let side = |c: &[char]| -> String {
        let start = p.saturating_sub(CTX);
        let mid_end = c.len() - sfx;
        let mid: String = c[p..mid_end].iter().collect();
        let after: String = c[mid_end..(mid_end + CTX).min(c.len())].iter().collect();
        let before: String = c[start..p].iter().collect();
        let lead = if start > 0 { "…" } else { "" };
        let trail = if mid_end + CTX < c.len() { "…" } else { "" };
        q(&format!(
            "{lead}{}{}{}{trail}",
            clip(&before, CTX),
            clip(&mid, MID),
            clip(&after, CTX)
        ))
    };
    format!("value at char {p}: {} -> {}", side(&ca), side(&cb))
}

/// A sheet, dialog or popover: added, it is listed with what it holds, as the reader acts in it next.
fn expands(n: &Node) -> bool {
    matches!(n.role.as_str(), "AXSheet" | "AXPopover")
        || n.subrole.as_deref().is_some_and(|s| s.contains("Dialog"))
}

fn opt_r(r: &Option<Rect>) -> String {
    match r {
        Some(f) => format!("@{},{},{},{}", f.x.round(), f.y.round(), f.w.round(), f.h.round()),
        None => "none".into(),
    }
}

/// Text form: `+` added (new index), `- (was [i])` removed (old index), `~` changed (new index,
/// with `(was [i])` when its index moved).
pub fn render(changes: &[Change], old: &Node, new: &Node) -> String {
    render_shown(changes, old, new).0
}

/// `render`, plus the new indices the text names: added and changed lines (and the lines inside
/// an added sheet or dialog), and the first twelve of a folded "moved by" line (the rest of a
/// fold, and summarised jitter, are not shown to the reader).
pub fn render_shown(changes: &[Change], old: &Node, new: &Node) -> (String, Vec<usize>) {
    if changes.is_empty() {
        return ("no changes\n".into(), Vec::new());
    }
    let (fo, fnw) = (flatten(old), flatten(new));
    render_shown_flat(changes, &fo, &fnw)
}

/// Like [`render_shown`], reusing already-flattened trees.
pub fn render_shown_flat(changes: &[Change], fo: &[Flat<'_>], fnw: &[Flat<'_>]) -> (String, Vec<usize>) {
    let mut shown = Vec::new();
    if changes.is_empty() {
        return ("no changes\n".into(), shown);
    }
    // Frame-only changes of at most JITTER_PT on every edge: layout jitter, one summary line.
    let jitter = |c: &Change| -> bool {
        match c {
            Change::Changed { fields, .. } => {
                matches!(fields.as_slice(), [Field::Frame { old: Some(a), new: Some(b) }] if a.near(b, JITTER_PT))
            }
            _ => false,
        }
    };
    // Other frame-only changes that moved by one offset with their size kept (a scroll, a panel
    // that slid): one line per offset when three or more share it.
    let shift = |c: &Change| -> Option<(i64, i64)> {
        match c {
            Change::Changed { fields, .. } => match fields.as_slice() {
                [Field::Frame {
                    old: Some(a),
                    new: Some(b),
                }] if !a.near(b, JITTER_PT) && (a.w - b.w).abs() < 0.5 && (a.h - b.h).abs() < 0.5 => {
                    Some(((b.x - a.x).round() as i64, (b.y - a.y).round() as i64))
                }
                _ => None,
            },
            _ => None,
        }
    };
    let mut groups: std::collections::HashMap<(i64, i64), Vec<usize>> = std::collections::HashMap::new();
    for c in changes {
        if let (Some(k), Change::Changed { index, .. }) = (shift(c), c) {
            groups.entry(k).or_default().push(*index);
        }
    }
    groups.retain(|_, v| v.len() >= 3);
    let n_jitter = changes.iter().filter(|c| jitter(c)).count();
    let mut jitter_said = false;
    let mut expanded_lines: Option<Vec<crate::serialize::Line>> = None;
    let mut s = String::new();
    for c in changes {
        if jitter(c) {
            if !jitter_said {
                jitter_said = true;
                let _ = writeln!(s, "~ {n_jitter} element{} moved or resized by at most {JITTER_PT} pt (layout jitter; not listed)", if n_jitter == 1 { "" } else { "s" });
            }
            continue;
        }
        if let Some(k) = shift(c).filter(|k| groups.contains_key(k)) {
            let idx = &groups[&k];
            if let Change::Changed { index, .. } = c {
                if *index == idx[0] {
                    shown.extend(idx.iter().take(12));
                    let list: Vec<String> = idx.iter().take(12).map(|i| format!("[{i}]")).collect();
                    let more = if idx.len() > 12 {
                        format!(" and {} more", idx.len() - 12)
                    } else {
                        String::new()
                    };
                    let _ = writeln!(
                        s,
                        "~ {} elements moved by {},{} (same size; scrolled?): {}{more}",
                        idx.len(),
                        k.0,
                        k.1,
                        list.join(" ")
                    );
                }
            }
            continue;
        }
        match c {
            Change::Added { index, descendants } => {
                shown.push(*index);
                let _ = write!(s, "+ [{}] {}", index, describe(fnw[*index].node));
                if *descendants > 0 && expands(fnw[*index].node) {
                    let all =
                        expanded_lines.get_or_insert_with(|| lines_from_flat(fnw, Options::default()));
                    let end = index + descendants;
                    let inner: Vec<&crate::serialize::Line> = all
                        .iter()
                        .filter(|l| l.index > *index && l.index <= end)
                        .collect();
                    let base = all
                        .iter()
                        .find(|l| l.index == *index)
                        .map(|l| l.text.len() - l.text.trim_start().len())
                        .unwrap_or(0);
                    s.push('\n');
                    for l in inner.iter().take(MAX_EXPANDED_LINES) {
                        shown.push(l.index);
                        let body = l.text.get(base..).unwrap_or(l.text.trim_start());
                        let _ = writeln!(s, "  {body}");
                    }
                    if inner.len() > MAX_EXPANDED_LINES {
                        let _ = writeln!(
                            s,
                            "  … {} more lines inside (state mode=tree from={})",
                            inner.len() - MAX_EXPANDED_LINES,
                            inner[MAX_EXPANDED_LINES].index
                        );
                    }
                    continue;
                }
                if *descendants > 0 {
                    let _ = write!(s, " (+{descendants} inside)");
                }
            }
            Change::Removed { index, descendants } => {
                let _ = write!(s, "- (was [{}]) {}", index, describe(fo[*index].node));
                if *descendants > 0 {
                    let _ = write!(s, " (-{descendants} inside)");
                }
            }
            Change::Changed {
                index,
                old_index,
                fields,
            } => {
                shown.push(*index);
                let n = fnw[*index].node;
                let mut head = n.role.trim_start_matches("AX").to_string();
                if let Some(l) = n.label() {
                    let _ = write!(head, " {}", quote(l));
                }
                let was = if old_index != index {
                    format!(" (was [{old_index}])")
                } else {
                    String::new()
                };
                let _ = write!(s, "~ [{index}]{was} {head}");
                for f in fields {
                    match f {
                        Field::Value { old, new } => {
                            let _ = write!(s, " {}", value_change(old, new));
                        }
                        Field::Frame { old, new } => {
                            let _ = write!(s, " frame {} -> {}", opt_r(old), opt_r(new));
                        }
                        Field::Flag { name, now } => {
                            let _ = write!(s, " {}{}", if *now { "+" } else { "-" }, name);
                        }
                        Field::Actions { new, .. } => {
                            s.push_str(" act=");
                            for (ai, label) in new
                                .iter()
                                .filter_map(|x| crate::node::action_label_str(x))
                                .enumerate()
                            {
                                if ai > 0 {
                                    s.push(',');
                                }
                                s.push_str(label);
                            }
                        }
                    }
                }
            }
        }
        s.push('\n');
    }
    (s, shown)
}
