//! The AX tree model the agent produces and everything else consumes.
//!
//! Frames are in points, relative to the window's top-left corner, so a tree does not change
//! when its window moves. Indices are assigned by [`flatten`] on the full, unpruned pre-order
//! walk, so pruning and paging never renumber nodes.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    pub fn new(x: f64, y: f64, w: f64, h: f64) -> Self {
        Rect { x, y, w, h }
    }
    pub fn is_empty(&self) -> bool {
        self.w <= 0.0 || self.h <= 0.0
    }
    pub fn center(&self) -> (f64, f64) {
        (self.x + self.w / 2.0, self.y + self.h / 2.0)
    }
    /// Same rect within `tol` points on every edge.
    pub fn near(&self, o: &Rect, tol: f64) -> bool {
        (self.x - o.x).abs() <= tol
            && (self.y - o.y).abs() <= tol
            && (self.w - o.w).abs() <= tol
            && (self.h - o.h).abs() <= tol
    }
}

fn is_false(b: &bool) -> bool {
    !*b
}
fn is_true(b: &bool) -> bool {
    *b
}
fn yes() -> bool {
    true
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Node {
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subrole: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identifier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame: Option<Rect>,
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub focused: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub selected: bool,
    /// `AXValue` is settable.
    #[serde(default, skip_serializing_if = "is_false")]
    pub settable: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<Node>,
}

impl Node {
    pub fn new(role: &str) -> Self {
        Node {
            role: role.into(),
            enabled: true,
            ..Default::default()
        }
    }

    /// The stable name of a node: title, else description, else identifier. Never the value,
    /// because values change while the element stays the same (a label's text, a field's input).
    pub fn label(&self) -> Option<&str> {
        [&self.title, &self.description, &self.identifier]
            .into_iter()
            .flatten()
            .map(|s| s.as_str())
            .find(|s| !s.is_empty())
    }

    pub fn has_action(&self, a: &str) -> bool {
        self.actions.iter().any(|x| x == a)
    }

    /// Actions worth showing, as short labels (see [`action_label`]).
    pub fn meaningful_actions(&self) -> impl Iterator<Item = String> + '_ {
        self.meaningful_action_strs().map(str::to_string)
    }

    /// Actions worth showing, as borrowed short labels without allocating.
    pub fn meaningful_action_strs(&self) -> impl Iterator<Item = &str> + '_ {
        self.actions.iter().filter_map(|a| action_label_str(a))
    }

    /// The raw action name the label `want` stands for (`Press`, `AXPress`, or a custom
    /// action's name), case-insensitive.
    pub fn action_named(&self, want: &str) -> Option<&str> {
        let w = want.strip_prefix("AX").unwrap_or(want);
        self.actions.iter().map(|s| s.as_str()).find(|a| {
            action_label_str(a).is_some_and(|l| l.eq_ignore_ascii_case(w))
                || a.eq_ignore_ascii_case(want)
        })
    }

    pub fn count(&self) -> usize {
        1 + self.children.iter().map(Node::count).sum::<usize>()
    }
}

/// Toolbar customization actions every toolbar item carries; they say nothing.
const NOISE_ACTIONS: &[&str] = &[
    "AXScrollToVisible",
    "Move next",
    "Move previous",
    "Remove from toolbar",
];

/// Zero-allocation short label for an action name, or `None` for noise. Standard actions lose the
/// `AX` prefix; custom actions (`Name:Archive\nTarget:0x0\nSelector:(null)`) become their name.
pub fn action_label_str(a: &str) -> Option<&str> {
    let name = match a.strip_prefix("Name:") {
        Some(rest) => rest.lines().next().unwrap_or("").trim(),
        None => a.lines().next().unwrap_or("").trim(),
    };
    if name.is_empty() || NOISE_ACTIONS.contains(&name) {
        return None;
    }
    Some(name.strip_prefix("AX").unwrap_or(name))
}

/// Owned variant of [`action_label_str`].
pub fn action_label(a: &str) -> Option<String> {
    action_label_str(a).map(str::to_string)
}

/// One node of the pre-order walk with its absolute index.
#[derive(Clone, Debug)]
pub struct Flat<'a> {
    pub index: usize,
    pub depth: usize,
    pub parent: Option<usize>,
    pub node: &'a Node,
}

/// Pre-order walk of the whole tree, root = index 0. The only place indices are assigned.
pub fn flatten(root: &Node) -> Vec<Flat<'_>> {
    fn go<'a>(n: &'a Node, depth: usize, parent: Option<usize>, out: &mut Vec<Flat<'a>>) {
        let index = out.len();
        out.push(Flat {
            index,
            depth,
            parent,
            node: n,
        });
        for c in &n.children {
            go(c, depth + 1, Some(index), out);
        }
    }
    let mut out = Vec::with_capacity(root.count());
    go(root, 0, None, &mut out);
    out
}

/// Roles of the ancestors of `index`, root first.
pub fn ancestry(flat: &[Flat<'_>], index: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut p = flat[index].parent;
    while let Some(i) = p {
        out.push(flat[i].node.role.clone());
        p = flat[i].parent;
    }
    out.reverse();
    out
}
