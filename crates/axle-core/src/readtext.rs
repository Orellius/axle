//! Text of more than one element, for the `read` step: a heading's section, or a container
//! that has no text of its own (a web paragraph is a group of text runs and links). Pure.
//!
//! Page furniture stays out: an "edit" link next to a heading and its brackets are dropped, and
//! a figure's caption is its own line marked `caption: `, so the first line after a heading is
//! the first paragraph.

use std::collections::HashMap;

use crate::node::{Flat, Node};

const SECURE: &str = "AXSecureTextField";
/// Roles that hold a line of their own inside a block.
const LINE_ROLES: &[&str] = &["AXHeading", "AXListItem", "AXRow", "AXCell"];
/// Roles that flow inside a block rather than make one.
const INLINE: &[&str] = &["AXStaticText", "AXLink", "AXImage"];

/// The nearest ancestor of `j` (or `j`) that holds a line of its own, not above `stop`.
fn line_anchor(flat: &[Flat<'_>], mut j: usize, stop: usize) -> Option<usize> {
    loop {
        if LINE_ROLES.contains(&flat[j].node.role.as_str()) {
            return Some(j);
        }
        match flat[j].parent {
            Some(p) if flat[p].depth >= stop => j = p,
            _ => return None,
        }
    }
}

fn level(n: &Node) -> u32 {
    n.value
        .as_deref()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(6)
}

fn own_text(n: &Node) -> Option<&str> {
    if n.subrole.as_deref() == Some(SECURE) {
        return None;
    }
    match n.role.as_str() {
        "AXStaticText" => n.value.as_deref().or(n.title.as_deref()),
        "AXTextField" | "AXTextArea" | "AXComboBox" => n.value.as_deref(),
        _ => None,
    }
    .filter(|s| !s.is_empty())
}

/// A link that edits the page rather than reads as part of it: Wikipedia's "edit" beside each
/// heading ("edit", "edit source", "Edit section: …").
fn edit_link(n: &Node) -> bool {
    n.role == "AXLink"
        && [&n.title, &n.description, &n.value]
            .into_iter()
            .flatten()
            .any(|l| {
                let l = l.trim().trim_matches(['[', ']']).trim().to_lowercase();
                l == "edit" || l == "edit source" || l.starts_with("edit section")
            })
}

/// A bracket run beside an edit link (`[edit]`).
fn edit_bracket(flat: &[Flat<'_>], j: usize, t: &str) -> bool {
    matches!(t.trim(), "[" | "]" | "|")
        && flat[j]
            .parent
            .is_some_and(|p| flat[p].node.children.iter().any(edit_link))
}

fn has_image(n: &Node) -> bool {
    n.role == "AXImage" || n.children.iter().any(has_image)
}

fn has_text(n: &Node) -> bool {
    own_text(n).is_some() || n.children.iter().any(has_text)
}

/// Is `c` a figure's caption: a group holding text, beside an image (or a link around one) that
/// holds none, inside a small group with no loose text runs (Wikipedia: figure > a > img plus
/// figcaption). A paragraph with an inline icon has its runs loose beside the icon, so it is not
/// one; nor is a table cell beside an image cell.
fn is_caption(flat: &[Flat<'_>], c: usize) -> bool {
    let n = flat[c].node;
    let Some(p) = flat[c].parent else { return false };
    let fig = flat[p].node;
    n.role == "AXGroup"
        && fig.role == "AXGroup"
        && fig.children.len() <= 3
        && !has_image(n)
        && has_text(n)
        && fig.children.iter().any(|s| has_image(s) && !has_text(s))
        && fig.children.iter().all(|s| own_text(s).is_none())
}

/// The caption that holds `j`, at or below `block_depth`.
fn caption_of(
    flat: &[Flat<'_>],
    mut j: usize,
    block_depth: usize,
    memo: &mut HashMap<usize, bool>,
) -> Option<usize> {
    loop {
        if *memo.entry(j).or_insert_with(|| is_caption(flat, j)) {
            return Some(j);
        }
        match flat[j].parent {
            Some(p) if flat[p].depth >= block_depth => j = p,
            _ => return None,
        }
    }
}

/// The ancestor of `i` at `depth` (or `i` itself when it is that deep).
fn at_depth(flat: &[Flat<'_>], mut i: usize, depth: usize) -> usize {
    while flat[i].depth > depth {
        match flat[i].parent {
            Some(p) => i = p,
            None => break,
        }
    }
    i
}

/// Join the text of `range` (pre-order indices): runs inside one block are concatenated as the
/// app split them (web text runs carry their own spaces); a new block, list item, row or
/// heading starts a new line. Secure fields and edit links contribute nothing; a caption is a
/// line of its own that starts with `caption: `.
fn join(flat: &[Flat<'_>], range: impl Iterator<Item = usize>, block_depth: usize) -> String {
    let mut out = String::new();
    let mut block: Option<usize> = None;
    let mut anchor_prev: Option<Option<usize>> = None;
    let mut cap_prev: Option<usize> = None;
    let mut skip_depth: Option<usize> = None;
    let mut memo = HashMap::new();
    for j in range {
        if let Some(sd) = skip_depth {
            if flat[j].depth > sd {
                continue;
            }
            skip_depth = None;
        }
        let n = flat[j].node;
        if n.subrole.as_deref() == Some(SECURE) || edit_link(n) {
            skip_depth = Some(flat[j].depth);
            continue;
        }
        let Some(t) = own_text(n) else { continue };
        if edit_bracket(flat, j, t) {
            continue;
        }
        let cap = caption_of(flat, j, block_depth, &mut memo);
        let mut b = at_depth(flat, j, block_depth);
        if INLINE.contains(&flat[b].node.role.as_str()) {
            b = flat[b].parent.unwrap_or(b);
        }
        if let Some(c) = cap {
            b = c;
        }
        let anchor = line_anchor(flat, j, block_depth);
        let new_line = block.is_some_and(|x| x != b) || anchor_prev != Some(anchor) || cap != cap_prev;
        if new_line && !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        if cap.is_some() && (out.is_empty() || out.ends_with('\n')) {
            out.push_str("caption: ");
        }
        block = Some(b);
        anchor_prev = Some(anchor);
        cap_prev = cap;
        out.push_str(t);
    }
    out.lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The text `read` returns for element `i` when its own value is not the point:
/// - a heading: its section, from the heading to the next heading of the same or a higher
///   level (a smaller number), or the end of the tree. The heading's level is its AX value.
/// - an element with no text of its own: the text of everything inside it.
///
/// None when the element carries its own text (the caller reads that).
pub fn read_text(flat: &[Flat<'_>], i: usize) -> Option<String> {
    let n = flat.get(i)?.node;
    if n.role == "AXHeading" {
        let lv = level(n);
        // The section's blocks are the heading's siblings, or its wrapper's siblings when the
        // heading sits in a small wrapper with no text of its own (Wikipedia: div.mw-heading
        // holds the h2 and its edit link).
        let d0 = match flat[i].parent {
            Some(p)
                if flat[p].node.children.len() <= 3
                    && [
                        &flat[p].node.title,
                        &flat[p].node.value,
                        &flat[p].node.description,
                    ]
                    .iter()
                    .all(|t| t.is_none()) =>
            {
                flat[p].depth
            }
            _ => flat[i].depth,
        };
        let end = (i + 1..flat.len())
            .find(|&j| {
                flat[j].depth < d0 || (flat[j].node.role == "AXHeading" && level(flat[j].node) <= lv)
            })
            .unwrap_or(flat.len());
        let text = join(flat, i..end, d0);
        return Some(text);
    }
    let has_own = [&n.value, &n.title, &n.description]
        .iter()
        .any(|t| t.as_deref().is_some_and(|s| !s.trim().is_empty()));
    if has_own {
        return None;
    }
    let end = (i + 1..flat.len())
        .find(|&j| flat[j].depth <= flat[i].depth)
        .unwrap_or(flat.len());
    Some(join(flat, i + 1..end, flat[i].depth + 1))
}
