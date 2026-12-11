//! Fresh-walk target resolution, element guards, and AX action helpers.

use axle_core::query::{self, Spec};
use axle_core::serialize::describe;
use axle_core::{flatten, resolve, Node, Resolved};
use axle_proto::{codes, Query, Target, TextTarget};
use serde_json::{json, Value};

use crate::ax::{self, Ax, Walk};
use crate::drawn;

use super::context::BatchContext;
use super::{fail, fail_data, ActResult, Done};

/// A resolved element on a fresh walk.
pub(super) struct ResolvedElement {
    pub(super) i: usize,
    pub(super) el: Ax,
    pub(super) node: Node,
    pub(super) resolved: Option<Resolved>,
}

pub(super) enum ResolvedTarget {
    Element(Box<ResolvedElement>),
    /// Window points.
    Point(f64, f64),
}

pub(super) fn spec(q: &Query) -> Spec<'_> {
    Spec {
        text: q.text.as_deref(),
        role: q.role.as_deref(),
        id: q.id.as_deref(),
    }
}

/// Resolve a query on a walk: unique, or the `nth` match.
pub(super) fn query_index(w: &Walk, q: &Query) -> ActResult<usize> {
    let flat = flatten(&w.root);
    let s = spec(q);
    if s.is_empty() {
        return Err(fail(codes::INVALID_PARAMS, "a query needs text, role or id"));
    }
    let hits = query::find(&flat, &s);
    let list = |hits: &[usize]| -> Vec<String> {
        hits.iter()
            .take(8)
            .map(|&i| format!("[{i}] {}", describe(flat[i].node)))
            .collect()
    };
    match (hits.len(), q.nth) {
        (0, _) => Err(fail_data(
            codes::QUERY,
            format!("nothing matches {}", show_query(q)),
            json!({"matches": 0}),
        )),
        (_, Some(n)) if n < hits.len() => Ok(hits[n]),
        (k, Some(n)) => Err(fail_data(
            codes::QUERY,
            format!("nth {n} but only {k} match {}", show_query(q)),
            json!({"candidates": list(&hits)}),
        )),
        (1, None) => Ok(hits[0]),
        (k, None) => Err(fail_data(
            codes::QUERY,
            format!(
                "{k} elements match {}; add role/id or nth: {}",
                show_query(q),
                list(&hits).join("; ")
            ),
            json!({"candidates": list(&hits)}),
        )),
    }
}

pub(super) fn show_query(q: &Query) -> String {
    let mut parts = Vec::new();
    if let Some(t) = &q.text {
        parts.push(format!("text={t:?}"));
    }
    if let Some(r) = &q.role {
        parts.push(format!("role={r}"));
    }
    if let Some(i) = &q.id {
        parts.push(format!("id={i}"));
    }
    format!("{{{}}}", parts.join(" "))
}

pub(super) fn el_at(w: &Walk, i: usize, resolved: Option<Resolved>) -> ResolvedElement {
    let flat = flatten(&w.root);
    ResolvedElement {
        i,
        el: w.elements[i].clone(),
        node: strip(flat[i].node),
        resolved,
    }
}

/// A node without its children (callers only need its own fields).
pub(super) fn strip(n: &Node) -> Node {
    Node {
        children: vec![],
        ..n.clone()
    }
}

pub(super) fn target(c: &BatchContext, w: &Walk, t: &Target) -> ActResult<ResolvedTarget> {
    match t {
        Target::Index { index, fingerprint } => {
            let flat = flatten(&w.root);
            match resolve(&flat, *index, fingerprint) {
                Ok(r) => {
                    let i = r.index();
                    Ok(ResolvedTarget::Element(Box::new(el_at(w, i, Some(r)))))
                }
                Err(e) => Err(fail_data(
                    codes::RESOLVE,
                    e.to_string(),
                    serde_json::to_value(&e).unwrap_or(Value::Null),
                )),
            }
        }
        Target::Query(q) => {
            let i = query_index(w, q)?;
            Ok(ResolvedTarget::Element(Box::new(el_at(w, i, None))))
        }
        Target::Point { x, y } => {
            inside(w, *x, *y)?;
            Ok(ResolvedTarget::Point(*x, *y))
        }
        Target::Text(tt) => {
            let h = text_hit(c, w, tt)?;
            Ok(ResolvedTarget::Point(h.x, h.y))
        }
    }
}

/// Resolve a text target on what is on screen now (decision 0003 §2).
pub(super) fn text_hit(c: &BatchContext, w: &Walk, tt: &TextTarget) -> ActResult<drawn::Hit> {
    if !ax::grants().screen_recording {
        return Err(fail(
            codes::CAPTURE,
            "a text target needs OCR, and Axle.app has no Screen Recording grant; run `axle doctor`",
        ));
    }
    let size = w.root.frame.map_or((0.0, 0.0), |f| (f.w, f.h));
    let regions = axle_core::custom::custom_regions(&w.root);
    let h = drawn::resolve(c.pid(), ax::window_id(&c.win), c.origin(), size, &regions, tt)
        .map_err(|m| fail(codes::QUERY, m))?;
    let f = h.line.frame;
    let wh = h.popup.map(|p| format!(" in pop-up {p}")).unwrap_or_default();
    let fz = if h.fuzzy {
        format!(
            " (close match for {:?}: OCR misread?)",
            axle_core::serialize::clip(&tt.text, 60)
        )
    } else {
        String::new()
    };
    c.notes.borrow_mut().push(format!(
        "ocr {:?} @{},{},{},{}{wh}{fz}",
        axle_core::serialize::clip(&h.line.text, 60),
        f.x,
        f.y,
        f.w,
        f.h
    ));
    Ok(h)
}

/// A point target must fall inside the window (window points run from 0,0 at its top-left).
pub(super) fn inside(w: &Walk, x: f64, y: f64) -> ActResult<()> {
    match w.root.frame {
        Some(f) if !f.is_empty() && (x < 0.0 || y < 0.0 || x >= f.w || y >= f.h) => Err(fail(
            codes::INVALID_PARAMS,
            format!("point {x:.0},{y:.0} is outside the window ({:.0}x{:.0}; window points start at 0,0 top-left)", f.w, f.h),
        )),
        _ => Ok(()),
    }
}

/// Like `target`, but a point becomes the element under it.
pub(super) fn element(c: &BatchContext, w: &Walk, t: &Target) -> ActResult<ResolvedElement> {
    match target(c, w, t)? {
        ResolvedTarget::Element(e) => Ok(*e),
        ResolvedTarget::Point(x, y) => {
            let flat = flatten(&w.root);
            let i = query::hit(&flat, x, y)
                .ok_or_else(|| fail(codes::QUERY, format!("no element at {x:.0},{y:.0}")))?;
            Ok(el_at(w, i, None))
        }
    }
}

pub(super) fn center(e: &ResolvedElement) -> ActResult<(f64, f64)> {
    match e.node.frame {
        Some(f) if !f.is_empty() => Ok(f.center()),
        _ => Err(fail(
            codes::NO_METHOD,
            format!("[{}] {} has no frame to click", e.i, describe(&e.node)),
        )),
    }
}

pub(super) fn is_secure(n: &Node) -> bool {
    n.role == "AXSecureTextField" || n.subrole.as_deref() == Some("AXSecureTextField")
}

pub(super) fn secure_guard(n: &Node) -> ActResult<()> {
    if is_secure(n) {
        Err(fail(
            codes::POLICY,
            "refused: secure text field (axle never types passwords)",
        ))
    } else {
        Ok(())
    }
}

/// The app's focused element is a secure field.
pub(super) fn focused_is_secure(c: &BatchContext) -> bool {
    ax::attr_elem(c.ae.0, "AXFocusedUIElement").is_some_and(|f| {
        ax::attr_str(f.0, "AXRole").as_deref() == Some("AXSecureTextField")
            || ax::attr_str(f.0, "AXSubrole").as_deref() == Some("AXSecureTextField")
    })
}

pub(super) fn ax_name(name: &str) -> String {
    if name.starts_with("AX") {
        name.to_string()
    } else {
        let mut c = name.chars();
        match c.next() {
            Some(f) => format!("AX{}{}", f.to_uppercase(), c.as_str()),
            None => String::new(),
        }
    }
}

pub(super) fn with(mut d: Done, e: &ResolvedElement) -> Done {
    d.index = Some(e.i);
    d.resolved = e.resolved.clone();
    d
}
