//! Text formatting, `<ui-data>` escaping, tree/diff rendering, and step summaries.

use std::fmt::Write as _;

use axle_core::page::{page_for_index, paginate, DEFAULT_TOKEN_BUDGET};
use axle_core::serialize::{fold_secondary, lines_from_flat, render, Line, Options};
use axle_core::{diff, flatten, Flat, Rect};
use axle_proto::{Pixels, Popup, Snapshot, StepResult};

use crate::parse::{McpError, McpResult};
use crate::tools;

/// A diff longer than this (estimated tokens) is replaced by the tree in `auto`.
pub(crate) const DIFF_TOKEN_LIMIT: usize = 2_500;
/// A run's trailing view of a window never seen is cut to this many tokens.
pub(crate) const RUN_TRAIL_TOKENS: usize = 1_200;

pub(crate) use axle_core::serialize::break_ui_data_tags as break_tags;

/// App text printed outside `<ui-data>` (window titles, app names, notes, the agent's error
/// messages): one line, no tags, clipped. Newlines and other control characters become `⏎`.
pub(crate) fn outside(s: &str) -> String {
    const MAX: usize = 400;
    // Take at most MAX + 10 chars so a `<ui-data` tag straddling the clip boundary is still
    // broken before clipping, without scanning megabytes of text.
    let mut one = String::with_capacity(s.len().min(MAX + 10));
    let mut truncated = false;
    let mut it = s.chars();
    for _ in 0..(MAX + 10) {
        let Some(c) = it.next() else { break };
        one.push(if c.is_control() || c == '\u{2028}' || c == '\u{2029}' {
            '⏎'
        } else {
            c
        });
    }
    if it.next().is_some() {
        truncated = true;
    }
    let one = break_tags(&one);
    match one.char_indices().nth(MAX) {
        Some((cut, _)) => format!("{}…", &one[..cut]),
        None if truncated => format!("{one}…"),
        None => one.into_owned(),
    }
}

/// Wrap app-sourced text so the model treats it as data.
pub(crate) fn ui(app: &str, body: &str) -> String {
    let body = break_tags(body);
    let nl = if body.ends_with('\n') { "" } else { "\n" };
    format!(
        "<ui-data app=\"{}\">\n{body}{nl}</ui-data>\n",
        outside(app).replace('"', "'").replace('>', "›")
    )
}

pub(crate) fn header(s: &Snapshot) -> String {
    let f = s.window.frame;
    format!(
        "# {} (pid {}) · window {} {:?} {}x{} · mode {} · {} nodes{}",
        outside(&s.app.name),
        s.app.pid,
        s.window.cg_window_id,
        outside(&s.window.title),
        f.w.round(),
        f.h.round(),
        s.mode,
        s.root.count(),
        if s.truncated {
            " · TRUNCATED (max nodes/depth)"
        } else {
            ""
        }
    )
}

pub(crate) fn rect_list(rs: &[Rect]) -> String {
    rs.iter()
        .map(|r| format!("@{},{},{},{}", r.x.round(), r.y.round(), r.w.round(), r.h.round()))
        .collect::<Vec<_>>()
        .join(" ")
}

/// What changed on screen in the custom-drawn regions (never a bare "nothing changed").
pub(crate) fn pixels_line(p: &Pixels) -> String {
    let changed = match (p.changed.is_empty(), p.blank) {
        (true, false) => "no change in the custom-drawn regions".to_string(),
        (true, true) => "no change; the custom-drawn regions are blank, nothing drawn there".to_string(),
        (false, _) => format!("changed {}", rect_list(&p.changed)),
    };
    let masked = if p.masked.is_empty() {
        String::new()
    } else {
        format!(" · animated, not compared: {}", rect_list(&p.masked))
    };
    format!("pixels: {changed}{masked} ({} tiles, {} ms)\n", p.tiles, p.ms)
}

/// The app's open pop-ups (menus, drop-downs): where, and whether they have AX.
pub(crate) fn popup_line(ps: &[Popup]) -> Option<String> {
    if ps.is_empty() {
        return None;
    }
    let each: Vec<String> = ps
        .iter()
        .map(|p| {
            let f = p.frame;
            let ax = if p.ax_nodes == 0 {
                "no AX: read with state mode=ocr, click with {ocr}".to_string()
            } else {
                format!("{} AX elements", p.ax_nodes)
            };
            format!(
                "window {} @{},{},{},{} ({ax})",
                p.id,
                f.x.round(),
                f.y.round(),
                f.w.round(),
                f.h.round()
            )
        })
        .collect();
    Some(format!("pop-ups open: {}\n", each.join("; ")))
}

/// A custom-drawn window shows as few nodes, or one big unlabeled element.
pub(crate) fn opaque_hint(s: &Snapshot, flat: &[Flat<'_>], ls: &[Line]) -> Option<String> {
    let mut out = String::new();
    if !s.custom.is_empty() {
        let _ = writeln!(out, "custom-drawn (no AX): {}. Read them with state mode=ocr; click their text with {{ocr: \"text\"}}.", rect_list(&s.custom));
    }
    if let Some(l) = popup_line(&s.popups) {
        out.push_str(&l);
    }
    if !out.is_empty() {
        return Some(out.trim_end().to_string());
    }
    opaque_hint_old(s, flat, ls)
}

pub(crate) fn opaque_hint_old(s: &Snapshot, flat: &[Flat<'_>], ls: &[Line]) -> Option<String> {
    let win = s.window.frame.w * s.window.frame.h;
    if win <= 0.0 {
        return None;
    }
    let big = flat
        .iter()
        .skip(1)
        .filter(|f| f.node.children.is_empty() && f.node.label().is_none() && f.node.value.is_none())
        .find(|f| f.node.frame.is_some_and(|r| r.w * r.h > 0.4 * win));
    if let Some(b) = big {
        let r = b.node.frame.unwrap_or_default();
        return Some(format!(
            "note: [{}] is a large element with no text (@{},{},{},{}): likely custom-drawn. Read it with state mode=ocr, or zoom into it.",
            b.index,
            r.x.round(),
            r.y.round(),
            r.w.round(),
            r.h.round()
        ));
    }
    (ls.len() < 6).then(|| {
        "note: very few elements; the window may be custom-drawn. Try state mode=ocr or zoom."
            .to_string()
    })
}

/// How much of a tree a view prints.
#[derive(Clone, Copy)]
pub(crate) struct View {
    /// Fold long secondary lists (a sidebar): a first look, not an explicit `mode=tree`.
    fold: bool,
    budget: usize,
}

/// `state mode=tree`: everything, page by page.
pub(crate) const FULL: View = View {
    fold: false,
    budget: DEFAULT_TOKEN_BUDGET,
};
/// A first look (state auto, an act's view of a window not seen before, a diff too long).
pub(crate) const FIRST_LOOK: View = View {
    fold: true,
    budget: DEFAULT_TOKEN_BUDGET,
};
/// A run's trailing view of a window the model never saw: the script's result is the point.
pub(crate) const RUN_TRAIL: View = View {
    fold: true,
    budget: RUN_TRAIL_TOKENS,
};

/// One page of the tree as text, reusing an already-flattened tree.
pub(crate) fn tree_text_flat(
    s: &Snapshot,
    flat: &[Flat<'_>],
    page: Option<usize>,
    from: Option<usize>,
    view: View,
) -> McpResult<(String, Vec<usize>)> {
    let mut ls = lines_from_flat(flat, Options::default());
    let all = ls.len();
    if view.fold {
        ls = fold_secondary(flat, ls);
    }
    let folded = ls.len() < all;
    let pages = paginate(&ls, view.budget);
    let pi = match (from, page) {
        (Some(i), _) => page_for_index(&pages, &ls, i)
            .ok_or_else(|| McpError::invalid(format!("no element with index ≥ {i}")))?,
        (None, Some(p)) if p >= 1 && p <= pages.len() => p - 1,
        (None, Some(p)) => {
            return Err(McpError::invalid(format!(
                "page {p} is out of range 1..={}",
                pages.len()
            )))
        }
        (None, None) => 0,
    };
    let p = &pages[pi];
    let mut out = header(s);
    if p.of > 1 {
        let _ = write!(out, " · page {}/{}", p.number, p.of);
    }
    out.push('\n');
    out.push_str(&ui(&s.app.name, &render(&ls[p.start..p.end])));
    if p.number < p.of {
        // Page numbers of a folded or shorter view are not those of mode=tree; an index is.
        if folded || view.budget != DEFAULT_TOKEN_BUDGET {
            let _ = writeln!(out, "more: state mode=tree from={}", ls[p.end].index);
        } else {
            let _ = writeln!(
                out,
                "more: state mode=tree page={} (or from={})",
                p.number + 1,
                ls[p.end].index
            );
        }
    }
    if let Some(h) = opaque_hint(s, flat, &ls) {
        out.push_str(&h);
        out.push('\n');
    }
    Ok((
        out,
        ls[p.start..p.end]
            .iter()
            .flat_map(|l| std::iter::once(l.index).chain(l.also.iter().copied()))
            .collect(),
    ))
}

#[cfg(test)]
pub(crate) fn tree_text(
    s: &Snapshot,
    page: Option<usize>,
    from: Option<usize>,
    view: View,
) -> McpResult<(String, Vec<usize>)> {
    let flat = flatten(&s.root);
    tree_text_flat(s, &flat, page, from, view)
}

/// The diff as text, its token estimate, the indices it names (shown), and the changed
/// indices to refresh where the model already holds them: with nothing added or removed an
/// index still means the same element, so a scrolled one the fold did not list keeps a fresh
/// fingerprint.
pub(crate) fn diff_text_flat(
    old: &Snapshot,
    new: &Snapshot,
    new_flat: &[Flat<'_>],
) -> (String, usize, Vec<usize>, Vec<usize>) {
    let old_flat = flatten(&old.root);
    let changes = diff::diff_flat(&old_flat, new_flat);
    // Only what the text names counts as shown: a folded scroll lists a dozen indices.
    let (body, printed) = diff::render_shown_flat(&changes, &old_flat, new_flat);
    let tokens = axle_core::page::estimate_tokens(&body);
    let renumbered = changes
        .iter()
        .any(|c| matches!(c, diff::Change::Added { .. } | diff::Change::Removed { .. }));
    let mut out = format!(
        "{} · diff since your last look: {} change(s)\n",
        header(new),
        changes.len()
    );
    out.push_str(&ui(&new.app.name, &body));
    // Pop-ups are separate windows: no tree diff shows them opening or closing.
    if let Some(l) = popup_line(&new.popups) {
        out.push_str(&l);
    } else if !old.popups.is_empty() {
        out.push_str("pop-ups closed\n");
    }
    if renumbered {
        out.push_str("(elements were added or removed, so later indices shifted; indices you saw before still work: axle maps them)\n");
    }
    let refresh = if renumbered {
        vec![]
    } else {
        changes
            .iter()
            .filter_map(|c| {
                if let diff::Change::Changed { index, .. } = c {
                    Some(*index)
                } else {
                    None
                }
            })
            .collect()
    };
    (out, tokens, printed, refresh)
}

#[cfg(test)]
pub(crate) fn diff_text(old: &Snapshot, new: &Snapshot) -> (String, usize, Vec<usize>, Vec<usize>) {
    let new_flat = flatten(&new.root);
    diff_text_flat(old, new, &new_flat)
}

pub(crate) fn step_line(i: usize, s: &StepResult) -> String {
    let mut l = format!("{} {}", i + 1, s.op);
    if let Some(ix) = s.index {
        let _ = write!(l, " [{ix}]");
    }
    if s.ok {
        let _ = write!(l, " ok via {}", s.method.as_deref().unwrap_or("?"));
        if let Some(axle_core::Resolved::Moved { from, to }) = &s.resolved {
            let _ = write!(l, " (index {from} is now {to})");
        }
        if let Some(v) = &s.verification {
            let _ = write!(l, " {}", tools::format_verification_tag(v));
        }
    } else if let Some(e) = &s.error {
        let _ = write!(l, " FAILED (code {}): {}", e.code, outside(&e.message));
    }
    if !s.note.is_empty() {
        let _ = write!(l, " · {}", outside(&s.note));
    }
    let _ = writeln!(l, " · {} ms", s.ms);
    if s.ok {
        if let Some(detail) = s
            .verification
            .as_ref()
            .and_then(|v| tools::format_verification_detail(v, &outside))
        {
            l.push_str(&detail);
        }
    }
    l
}
