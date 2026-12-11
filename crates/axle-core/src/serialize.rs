//! Text form of a tree: one line per kept node, a spatial map the model can read without an image.
//!
//! ```text
//! [0] Window:StandardWindow "Axle Fixture" @0,0,480,320
//!   [4] Button "Press Me" @20,80,120,32 act=Press
//!   [6] TextField "Name" ="hello" @20,130,200,22 focused settable
//! ```
//!
//! Indentation follows kept ancestors only, so pruned containers do not waste columns.

use std::fmt::Write as _;

use crate::node::{flatten, Flat, Node};

/// Longest label or value shown on a line, in chars.
pub const MAX_FIELD_CHARS: usize = 80;

/// Roles that carry no meaning on their own; they are pruned when they also carry no label,
/// value or action. Their children stay.
const GENERIC_ROLES: &[&str] = &[
    "AXGroup",
    "AXUnknown",
    "AXSplitGroup",
    "AXLayoutArea",
    "AXLayoutItem",
    "AXScrollArea",
];

#[derive(Clone, Copy, Debug)]
pub struct Options {
    /// Drop empty generic containers and zero-size leaves.
    pub prune: bool,
    /// Do not show nodes deeper than this (indices stay absolute).
    pub max_depth: Option<usize>,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            prune: true,
            max_depth: None,
        }
    }
}

/// One serialized node.
#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    pub index: usize,
    pub text: String,
    /// Other indices the line names (a folded list names its rows).
    pub also: Vec<usize>,
}

/// One line of app text: every control character and Unicode line break becomes `⏎` (tabs a
/// space), so a label can never start a fake node line; clipped to `n` characters.
pub fn clip(s: &str, n: usize) -> String {
    let mut out = String::with_capacity(s.len().min(n.saturating_mul(4)));
    let mut it = s.chars();
    for _ in 0..n {
        let Some(c) = it.next() else {
            return out;
        };
        out.push(match c {
            '\t' => ' ',
            c if c.is_control() || c == '\u{2028}' || c == '\u{2029}' => '⏎',
            c => c,
        });
    }
    if it.next().is_some() {
        out.push('…');
    }
    out
}

/// Break every `<ui-data` / `</ui-data` (any case) in app text so it can neither open nor close
/// a `<ui-data>` block: `<\ui-data`, `<\/ui-data`.
pub fn break_ui_data_tags(s: &str) -> std::borrow::Cow<'_, str> {
    let b = s.as_bytes();
    if !b.contains(&b'<') {
        return std::borrow::Cow::Borrowed(s);
    }
    let mut out: Option<String> = None;
    let mut last = 0;
    for i in 0..b.len() {
        if b[i] != b'<' {
            continue;
        }
        let rest = &b[i + 1..];
        let rest = rest.strip_prefix(b"/").unwrap_or(rest);
        if rest.len() >= 7 && rest[..7].eq_ignore_ascii_case(b"ui-data") {
            let buf = out.get_or_insert_with(|| String::with_capacity(s.len() + 8));
            buf.push_str(&s[last..=i]);
            buf.push('\\');
            last = i + 1;
        }
    }
    match out {
        Some(mut buf) => {
            buf.push_str(&s[last..]);
            std::borrow::Cow::Owned(buf)
        }
        None => std::borrow::Cow::Borrowed(s),
    }
}

fn write_quoted(out: &mut String, s: &str, max_chars: usize) {
    out.push('"');
    let mut it = s.chars();
    let mut count = 0usize;
    while count < max_chars {
        let Some(c) = it.next() else {
            out.push('"');
            return;
        };
        count += 1;
        match c {
            '"' => out.push_str("\\\""),
            '\t' => out.push(' '),
            c if c.is_control() || c == '\u{2028}' || c == '\u{2029}' => out.push('⏎'),
            c => out.push(c),
        }
    }
    if it.next().is_some() {
        out.push('…');
    }
    out.push('"');
}

pub(crate) fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len().min(MAX_FIELD_CHARS) + 4);
    write_quoted(&mut out, s, MAX_FIELD_CHARS);
    out
}

/// Append the line body for one node (without indentation or index) into `s`.
pub fn describe_into(s: &mut String, n: &Node) {
    s.push_str(n.role.trim_start_matches("AX"));
    if let Some(sr) = n.subrole.as_deref().filter(|s| !s.is_empty()) {
        s.push(':');
        s.push_str(sr.trim_start_matches("AX"));
    }
    if let Some(l) = n.label() {
        s.push(' ');
        write_quoted(s, l, MAX_FIELD_CHARS);
    }
    if let Some(v) = n.value.as_deref().filter(|v| !v.is_empty()) {
        s.push_str(" =");
        write_quoted(s, v, MAX_FIELD_CHARS);
    }
    if let Some(f) = n.frame {
        let _ = write!(
            s,
            " @{},{},{},{}",
            f.x.round() as i64,
            f.y.round() as i64,
            f.w.round() as i64,
            f.h.round() as i64
        );
    }
    let mut acts = n.meaningful_action_strs();
    if let Some(first) = acts.next() {
        s.push_str(" act=");
        s.push_str(first);
        for a in acts {
            s.push(',');
            s.push_str(a);
        }
    }
    if n.focused {
        s.push_str(" focused");
    }
    if n.selected {
        s.push_str(" selected");
    }
    if !n.enabled {
        s.push_str(" disabled");
    }
    if n.settable {
        s.push_str(" settable");
    }
}

/// The line body for one node, without indentation or index.
pub fn describe(n: &Node) -> String {
    let mut s = String::with_capacity(64);
    describe_into(&mut s, n);
    s
}

/// A node says nothing by itself: a generic container with no name, value or action, or a
/// zero-size leaf.
pub fn is_noise(n: &Node) -> bool {
    let silent = n.label().is_none()
        && n.value.as_deref().is_none_or(str::is_empty)
        && n.meaningful_action_strs().next().is_none()
        && !n.focused;
    let generic = GENERIC_ROLES.contains(&n.role.as_str());
    let invisible_leaf = n.children.is_empty() && n.frame.is_some_and(|f| f.is_empty());
    (generic && silent) || (invisible_leaf && silent)
}

/// Serialize the whole tree to lines. The root is always kept.
pub fn lines(root: &Node, opts: Options) -> Vec<Line> {
    let flat = flatten(root);
    lines_from_flat(&flat, opts)
}

pub fn lines_from_flat(flat: &[Flat<'_>], opts: Options) -> Vec<Line> {
    // shown_depth[i] = indentation of node i if kept, else that of its nearest kept ancestor + 0.
    let mut indent: Vec<usize> = vec![0; flat.len()];
    let mut kept: Vec<bool> = vec![false; flat.len()];
    let mut out = Vec::with_capacity(flat.len());
    for f in flat {
        let parent_indent = f.parent.map(|p| if kept[p] { indent[p] + 1 } else { indent[p] });
        let too_deep = opts.max_depth.is_some_and(|d| f.depth > d);
        let keep = f.index == 0 || (!too_deep && !(opts.prune && is_noise(f.node)));
        kept[f.index] = keep;
        let ind = parent_indent.unwrap_or(0);
        indent[f.index] = ind;
        if keep {
            let mut text = String::with_capacity(ind * 2 + 64);
            for _ in 0..ind {
                text.push_str("  ");
            }
            let _ = write!(text, "[{}] ", f.index);
            describe_into(&mut text, f.node);
            out.push(Line {
                index: f.index,
                text,
                also: vec![],
            });
        }
    }
    out
}

/// A list with more rows than this, in a pane at most a third of the window wide (a sidebar),
/// is folded on a first look.
pub const FOLD_ROWS: usize = 12;
/// Rows of a folded list still shown in full, from the top.
const FOLD_KEEP: usize = 3;
/// Trees with fewer lines than this are never folded.
const FOLD_MIN_LINES: usize = 60;
/// Rows a fold line names at most.
const FOLD_NAMES: usize = 40;
/// Longest row name on a fold line, in chars.
const FOLD_NAME_CHARS: usize = 30;
const LIST_ROLES: &[&str] = &["AXOutline", "AXList", "AXTable"];

/// A row's name: its first text, else its first label (an icon's name last).
fn row_name<'a>(flat: &[Flat<'a>], r: usize, end: usize) -> Option<&'a str> {
    let nodes = || (r..end).map(|j| flat[j].node);
    let some = |s: Option<&'a str>| s.filter(|s| !s.trim().is_empty());
    nodes()
        .find_map(|n| {
            some(if n.role == "AXStaticText" {
                n.value.as_deref().or(n.title.as_deref())
            } else {
                None
            })
        })
        .or_else(|| {
            nodes()
                .filter(|n| n.role != "AXImage")
                .find_map(|n| some(n.label()))
        })
        .or_else(|| nodes().find_map(|n| some(n.label())))
}

fn subtree_end(flat: &[Flat<'_>], i: usize) -> usize {
    (i + 1..flat.len())
        .find(|&j| flat[j].depth <= flat[i].depth)
        .unwrap_or(flat.len())
}

/// Fold long secondary lists for a first look: an outline, list or table at most a third of
/// the window wide with more than [`FOLD_ROWS`] rows (Finder's sidebar is ~90 lines of a
/// 132-node window). Its first rows, and any row that is selected or holds the focus, stay in
/// full; the rest become one line that names each row with its index and points to the full
/// lines. Short trees are left alone.
pub fn fold_secondary(flat: &[Flat<'_>], lines: Vec<Line>) -> Vec<Line> {
    let win_w = flat.first().and_then(|f| f.node.frame).map_or(0.0, |f| f.w);
    if lines.len() < FOLD_MIN_LINES || win_w <= 0.0 {
        return lines;
    }
    // (container end, folded rows as (row, row end)).
    let mut folds: Vec<(usize, Vec<(usize, usize)>)> = vec![];
    let mut hidden = vec![false; flat.len()];
    let mut i = 1;
    while i < flat.len() {
        let n = flat[i].node;
        let narrow = n.frame.is_some_and(|f| f.w > 0.0 && f.w <= win_w / 3.0 + 1.0);
        if !(narrow && LIST_ROLES.contains(&n.role.as_str())) {
            i += 1;
            continue;
        }
        let end = subtree_end(flat, i);
        let rows: Vec<usize> = (i + 1..end)
            .filter(|&j| {
                flat[j].parent == Some(i) && (flat[j].node.role == "AXRow" || n.role == "AXList")
            })
            .collect();
        if rows.len() > FOLD_ROWS {
            let mut folded = vec![];
            for &r in rows.iter().skip(FOLD_KEEP) {
                let re = subtree_end(flat, r);
                if (r..re).any(|j| flat[j].node.selected || flat[j].node.focused) {
                    continue;
                }
                hidden[r..re].iter_mut().for_each(|h| *h = true);
                folded.push((r, re));
            }
            if !folded.is_empty() {
                folds.push((end, folded));
            }
        }
        i = end;
    }
    if folds.is_empty() {
        return lines;
    }
    let mut out = Vec::with_capacity(lines.len());
    let mut placed = vec![false; folds.len()];
    for l in lines {
        if !hidden[l.index] {
            out.push(l);
            continue;
        }
        let Some(k) = folds
            .iter()
            .position(|(_, rows)| rows.iter().any(|&(r, re)| r <= l.index && l.index < re))
        else {
            continue;
        };
        if placed[k] {
            continue;
        }
        placed[k] = true;
        let rows = &folds[k].1;
        let indent: String = l.text.chars().take_while(|c| *c == ' ').collect();
        let names: Vec<String> = rows
            .iter()
            .take(FOLD_NAMES)
            .map(|&(r, re)| match row_name(flat, r, re) {
                Some(n) => format!("{} [{r}]", quote_short(n)),
                None => format!("[{r}]"),
            })
            .collect();
        let more = if rows.len() > FOLD_NAMES {
            format!(", and {} more", rows.len() - FOLD_NAMES)
        } else {
            String::new()
        };
        out.push(Line {
            index: rows[0].0,
            text: format!(
                "{indent}… {} more rows, folded: {}{more} · each in full: state mode=tree from={}",
                rows.len(),
                names.join(", "),
                rows[0].0
            ),
            also: rows.iter().take(FOLD_NAMES).map(|&(r, _)| r).collect(),
        });
    }
    out
}

fn quote_short(s: &str) -> String {
    let mut out = String::with_capacity(FOLD_NAME_CHARS + 4);
    write_quoted(&mut out, s.trim(), FOLD_NAME_CHARS);
    out
}

pub fn render(lines: &[Line]) -> String {
    let cap: usize = lines.iter().map(|l| l.text.len() + 1).sum();
    let mut s = String::with_capacity(cap);
    for l in lines {
        s.push_str(&l.text);
        s.push('\n');
    }
    s
}
