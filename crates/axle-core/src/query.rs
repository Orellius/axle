//! Find elements by text, role or identifier, and hit-test a point. Shared by the agent (query
//! targets inside `act`, `wait_for`) and the MCP's `find` tool, so both rank the same way.

use crate::node::{Flat, Node};

fn strip_ax(r: &str) -> &str {
    let l = r.trim();
    if l.len() > 2 && l.as_bytes()[..2].eq_ignore_ascii_case(b"ax") {
        &l[2..]
    } else {
        l
    }
}

fn trim_text(s: &str) -> &str {
    s.trim().trim_end_matches('…').trim_end_matches("...").trim()
}

/// Strip a leading `AX` and lowercase: `AXButton`, `axbutton`, `button` compare equal.
pub fn norm_role(r: &str) -> String {
    strip_ax(r).to_lowercase()
}

/// Normalize text for matching: trim, lowercase, drop a trailing ellipsis.
pub fn norm_text(s: &str) -> String {
    trim_text(s).to_lowercase()
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Spec<'a> {
    pub text: Option<&'a str>,
    pub role: Option<&'a str>,
    pub id: Option<&'a str>,
}

impl Spec<'_> {
    pub fn is_empty(&self) -> bool {
        self.text.is_none_or(|t| t.trim().is_empty()) && self.role.is_none() && self.id.is_none()
    }
}

fn role_matches(role: &str, want_lower: &str, want_ascii: bool) -> bool {
    let stripped = strip_ax(role);
    if want_ascii && stripped.is_ascii() {
        stripped.eq_ignore_ascii_case(want_lower)
    } else {
        stripped.to_lowercase() == want_lower
    }
}

fn role_ok(n: &Node, want_lower: &str, want_ascii: bool) -> bool {
    role_matches(&n.role, want_lower, want_ascii)
        || n.subrole
            .as_deref()
            .is_some_and(|s| role_matches(s, want_lower, want_ascii))
}

/// How well `n` matches already-normalized `want_lower`: 0 exact, 1 prefix, 2 substring; `None` no match.
fn text_rank(n: &Node, want_lower: &str, want_ascii: bool) -> Option<u8> {
    if want_lower.is_empty() {
        return Some(0);
    }
    // An unlabeled window button is known by its subrole: "close" finds AXCloseButton.
    let stem = n
        .label()
        .is_none()
        .then(|| {
            n.subrole
                .as_deref()
                .map(|s| s.trim_start_matches("AX").trim_end_matches("Button"))
        })
        .flatten()
        .filter(|s| !s.is_empty());
    let fields = [
        n.title.as_deref(),
        n.description.as_deref(),
        n.identifier.as_deref(),
        n.value.as_deref(),
        stem,
    ];
    let mut best: Option<u8> = None;
    let wb = want_lower.as_bytes();
    for f in fields.into_iter().flatten() {
        let trimmed = trim_text(f);
        let r = if want_ascii && trimmed.is_ascii() {
            let tb = trimmed.as_bytes();
            if tb.len() < wb.len() {
                continue;
            }
            if tb.eq_ignore_ascii_case(wb) {
                0
            } else if tb[..wb.len()].eq_ignore_ascii_case(wb) {
                1
            } else if tb.windows(wb.len()).any(|w| w.eq_ignore_ascii_case(wb)) {
                2
            } else {
                continue;
            }
        } else {
            let v = trimmed.to_lowercase();
            if v == want_lower {
                0
            } else if v.starts_with(want_lower) {
                1
            } else if v.contains(want_lower) {
                2
            } else {
                continue;
            }
        };
        if r == 0 {
            return Some(0);
        }
        best = Some(best.map_or(r, |b| b.min(r)));
    }
    best
}

/// Every match as (rank, index), best rank first, then tree order. For `find` listings.
pub fn rank_all(flat: &[Flat<'_>], spec: &Spec<'_>) -> Vec<(u8, usize)> {
    let mut v = matches(flat, spec);
    v.sort();
    v
}

/// Indices matching every given criterion, best text rank only, in tree order.
pub fn find(flat: &[Flat<'_>], spec: &Spec<'_>) -> Vec<usize> {
    let hits = matches(flat, spec);
    let Some(best) = hits.iter().map(|h| h.0).min() else {
        return vec![];
    };
    let best: Vec<usize> = hits.into_iter().filter(|h| h.0 == best).map(|h| h.1).collect();
    collapse_twins(flat, best)
}

/// One element exposed twice: a match nested inside another match with the same frame (Finder's
/// icon view puts an Image "a.txt" inside a Group "a.txt", same box). Keep the one with
/// actions; if both or neither have actions, the deeper one. Separate elements that share a
/// label are all kept.
fn collapse_twins(flat: &[Flat<'_>], hits: Vec<usize>) -> Vec<usize> {
    let same_box = |a: usize, b: usize| match (flat[a].node.frame, flat[b].node.frame) {
        (Some(x), Some(y)) => {
            (x.x - y.x).abs() < 1.0
                && (x.y - y.y).abs() < 1.0
                && (x.w - y.w).abs() < 1.0
                && (x.h - y.h).abs() < 1.0
        }
        _ => false,
    };
    let is_ancestor = |a: usize, mut d: usize| {
        while let Some(p) = flat[d].parent {
            if p == a {
                return true;
            }
            d = p;
        }
        false
    };
    let acts = |i: usize| !flat[i].node.actions.is_empty();
    let drop: Vec<usize> = hits
        .iter()
        .copied()
        .filter(|&h| {
            hits.iter().any(|&o| {
                o != h && same_box(h, o) && {
                    // h loses to a nested twin o: o below h unless h acts and o does not; o above
                    // h only when o acts and h does not.
                    (is_ancestor(h, o) && (acts(o) || !acts(h)))
                        || (is_ancestor(o, h) && acts(o) && !acts(h))
                }
            })
        })
        .collect();
    hits.into_iter().filter(|h| !drop.contains(h)).collect()
}

fn matches(flat: &[Flat<'_>], spec: &Spec<'_>) -> Vec<(u8, usize)> {
    if spec.is_empty() {
        return vec![];
    }
    let want_role = spec.role.map(|r| {
        let norm = norm_role(r);
        let ascii = norm.is_ascii();
        (norm, ascii)
    });
    let want_text = spec.text.map(|t| {
        let norm = norm_text(t);
        let ascii = norm.is_ascii();
        (norm, ascii)
    });
    let mut hits: Vec<(u8, usize)> = Vec::new();
    for f in flat {
        let n = f.node;
        if let Some((ref r, ascii)) = want_role {
            if !role_ok(n, r, ascii) {
                continue;
            }
        }
        if let Some(id) = spec.id {
            if n.identifier.as_deref() != Some(id) {
                continue;
            }
        }
        let rank = match want_text {
            Some((ref t, ascii)) => match text_rank(n, t, ascii) {
                Some(r) => r,
                None => continue,
            },
            None => 0,
        };
        hits.push((rank, f.index));
    }
    hits
}

/// The deepest node whose frame contains the window point (later siblings win on overlap,
/// as they draw on top).
pub fn hit(flat: &[Flat<'_>], x: f64, y: f64) -> Option<usize> {
    let within = |i: usize| {
        flat[i]
            .node
            .frame
            .is_some_and(|r| !r.is_empty() && x >= r.x && x < r.x + r.w && y >= r.y && y < r.y + r.h)
    };
    // A node shows only inside its ancestors' frames: a text view taller than its scroll area
    // does not own points below the area.
    // ok[i]: the point is inside node i and all its framed ancestors (frameless nodes pass
    // their parent's answer through).
    let mut ok = vec![false; flat.len()];
    let mut best: Option<(usize, usize)> = None;
    for f in flat {
        let parent = f.parent.is_none_or(|p| ok[p]);
        let framed = f.node.frame.is_some_and(|r| !r.is_empty());
        ok[f.index] = parent && (!framed || within(f.index));
        if parent && framed && within(f.index) && best.is_none_or(|(d, _)| f.depth >= d) {
            best = Some((f.depth, f.index));
        }
    }
    best.map(|b| b.1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::{flatten, Rect};

    fn n(role: &str, title: Option<&str>, value: Option<&str>, frame: (f64, f64, f64, f64)) -> Node {
        Node {
            role: role.into(),
            title: title.map(Into::into),
            value: value.map(Into::into),
            frame: Some(Rect::new(frame.0, frame.1, frame.2, frame.3)),
            enabled: true,
            ..Default::default()
        }
    }

    fn tree() -> Node {
        let mut root = n("AXWindow", Some("Doc"), None, (0.0, 0.0, 400.0, 300.0));
        let mut group = n("AXGroup", None, None, (0.0, 0.0, 400.0, 100.0));
        group
            .children
            .push(n("AXButton", Some("Save"), None, (10.0, 10.0, 60.0, 20.0)));
        group
            .children
            .push(n("AXButton", Some("Save As…"), None, (80.0, 10.0, 60.0, 20.0)));
        group
            .children
            .push(n("AXButton", Some("Don't Save"), None, (150.0, 10.0, 60.0, 20.0)));
        root.children.push(group);
        let mut field = n(
            "AXTextField",
            None,
            Some("hello world"),
            (10.0, 120.0, 200.0, 22.0),
        );
        field.identifier = Some("name".into());
        root.children.push(field);
        root
    }

    #[test]
    fn exact_beats_prefix_and_substring() {
        let t = tree();
        let f = flatten(&t);
        assert_eq!(
            find(
                &f,
                &Spec {
                    text: Some("save"),
                    ..Default::default()
                }
            ),
            vec![2]
        );
        assert_eq!(
            find(
                &f,
                &Spec {
                    text: Some("Save As"),
                    ..Default::default()
                }
            ),
            vec![3]
        );
        assert_eq!(
            find(
                &f,
                &Spec {
                    text: Some("ave"),
                    ..Default::default()
                }
            ),
            vec![2, 3, 4]
        );
        assert_eq!(
            rank_all(
                &f,
                &Spec {
                    text: Some("save"),
                    ..Default::default()
                }
            ),
            vec![(0, 2), (1, 3), (2, 4)]
        );
    }

    #[test]
    fn role_and_id_filter() {
        let t = tree();
        let f = flatten(&t);
        assert_eq!(
            find(
                &f,
                &Spec {
                    role: Some("button"),
                    ..Default::default()
                }
            ),
            vec![2, 3, 4]
        );
        assert_eq!(
            find(
                &f,
                &Spec {
                    role: Some("AXTextField"),
                    text: Some("world"),
                    ..Default::default()
                }
            ),
            vec![5]
        );
        assert_eq!(
            find(
                &f,
                &Spec {
                    id: Some("name"),
                    ..Default::default()
                }
            ),
            vec![5]
        );
        assert!(find(
            &f,
            &Spec {
                role: Some("button"),
                text: Some("world"),
                ..Default::default()
            }
        )
        .is_empty());
        assert!(find(&f, &Spec::default()).is_empty());
    }

    #[test]
    fn hit_picks_the_deepest() {
        let t = tree();
        let f = flatten(&t);
        assert_eq!(hit(&f, 20.0, 15.0), Some(2));
        assert_eq!(hit(&f, 300.0, 50.0), Some(1));
        assert_eq!(hit(&f, 300.0, 250.0), Some(0));
        assert_eq!(hit(&f, 500.0, 50.0), None);
    }

    #[test]
    fn an_unlabeled_window_button_matches_its_subrole() {
        let mut t = tree();
        let mut close = n("AXButton", None, None, (8.0, 8.0, 16.0, 16.0));
        close.subrole = Some("AXCloseButton".into());
        t.children.push(close);
        let f = flatten(&t);
        assert_eq!(
            find(
                &f,
                &Spec {
                    text: Some("close"),
                    ..Default::default()
                }
            ),
            vec![6]
        );
        assert_eq!(
            find(
                &f,
                &Spec {
                    text: Some("Close"),
                    role: Some("button"),
                    ..Default::default()
                }
            ),
            vec![6]
        );
        // A labeled button keeps its label: "Save" does not also match a subrole.
        assert!(find(
            &f,
            &Spec {
                text: Some("closebutton"),
                ..Default::default()
            }
        )
        .is_empty());
    }

    #[test]
    fn hit_respects_the_ancestors_frames() {
        // A scroll area 0..100 tall whose document is 600 tall; a sibling below at 120..200.
        let mut root = n("AXWindow", Some("W"), None, (0.0, 0.0, 400.0, 300.0));
        let mut area = n("AXScrollArea", None, None, (0.0, 0.0, 200.0, 100.0));
        area.children
            .push(n("AXTextArea", None, Some("long"), (0.0, 0.0, 200.0, 600.0)));
        root.children.push(area);
        root.children
            .push(n("AXGroup", Some("Canvas"), None, (0.0, 120.0, 400.0, 80.0)));
        let f = flatten(&root);
        assert_eq!(hit(&f, 50.0, 50.0), Some(2), "inside the area: the text view");
        assert_eq!(
            hit(&f, 50.0, 150.0),
            Some(3),
            "below the area: the canvas, not the clipped text view"
        );
    }

    #[test]
    fn role_normalization() {
        assert_eq!(norm_role("AXButton"), "button");
        assert_eq!(norm_role("button"), "button");
        assert_eq!(norm_role("CloseButton"), "closebutton");
        assert_eq!(norm_role("AX"), "ax");
    }
}
