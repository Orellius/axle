//! Custom-drawn UI: where a window has no AX elements, finding text read by OCR, and which
//! screen tiles changed. Pure; the agent supplies trees, OCR lines and tile hashes.

use crate::node::{Node, Rect};

/// Grid cell size (points) for the coverage map.
pub const CELL: f64 = 32.0;
/// Smallest custom-drawn region reported (points, both sides).
pub const MIN_REGION: f64 = 64.0;
/// At most this many regions per window.
pub const MAX_REGIONS: usize = 8;

/// Roles that only contain others: they cover nothing unless they carry text.
const CONTAINERS: &[&str] = &[
    "AXGroup",
    "AXUnknown",
    "AXSplitGroup",
    "AXLayoutArea",
    "AXScrollArea",
    "AXWindow",
    "AXSplitter",
    "",
];

fn has_text(n: &Node) -> bool {
    [&n.title, &n.description, &n.value]
        .iter()
        .any(|t| t.as_deref().is_some_and(|s| !s.trim().is_empty()))
}

/// A grid of booleans over a `w`×`h` point area, `CELL` points per cell.
#[derive(Clone, Debug)]
pub struct Grid {
    pub cols: usize,
    pub rows: usize,
    pub cell: f64,
    pub on: Vec<bool>,
}

impl Grid {
    pub fn new(w: f64, h: f64, cell: f64) -> Grid {
        let cols = (w / cell).ceil().max(1.0) as usize;
        let rows = (h / cell).ceil().max(1.0) as usize;
        Grid {
            cols,
            rows,
            cell,
            on: vec![false; cols * rows],
        }
    }
    pub fn get(&self, c: usize, r: usize) -> bool {
        self.on[r * self.cols + c]
    }
    fn cell_rect(&self, c: usize, r: usize) -> Rect {
        Rect::new(c as f64 * self.cell, r as f64 * self.cell, self.cell, self.cell)
    }
}

fn overlap(a: &Rect, b: &Rect) -> f64 {
    let w = (a.x + a.w).min(b.x + b.w) - a.x.max(b.x);
    let h = (a.y + a.h).min(b.y + b.h) - a.y.max(b.y);
    if w > 0.0 && h > 0.0 {
        w * h
    } else {
        0.0
    }
}

/// Areas of the window that no AX element covers: custom-drawn panels, viewports, canvases.
/// `root` is a window walk with frames in window points (root at 0,0). A cell is covered when
/// a node that is not a bare container (or that carries text) overlaps a quarter of it.
/// Uncovered cells become rects greedily, largest first; small ones are dropped.
pub fn custom_regions(root: &Node) -> Vec<Rect> {
    let Some(win) = root.frame.filter(|f| !f.is_empty()) else {
        return vec![];
    };
    let mut covered = Grid::new(win.w, win.h, CELL);
    let mut stack: Vec<&Node> = root.children.iter().collect();
    while let Some(n) = stack.pop() {
        stack.extend(n.children.iter());
        let Some(f) = n.frame.filter(|f| !f.is_empty()) else {
            continue;
        };
        if CONTAINERS.contains(&n.role.as_str()) && !has_text(n) {
            continue;
        }
        let (c0, c1) = (
            (f.x / CELL).floor().max(0.0) as usize,
            (((f.x + f.w) / CELL).ceil() as usize).min(covered.cols),
        );
        let (r0, r1) = (
            (f.y / CELL).floor().max(0.0) as usize,
            (((f.y + f.h) / CELL).ceil() as usize).min(covered.rows),
        );
        for r in r0..r1 {
            for c in c0..c1 {
                if overlap(&f, &covered.cell_rect(c, r)) >= CELL * CELL * 0.25 {
                    covered.on[r * covered.cols + c] = true;
                }
            }
        }
    }
    let mut free = Grid {
        on: covered.on.iter().map(|c| !c).collect(),
        ..covered
    };
    let min_c = (MIN_REGION / CELL).ceil() as usize;
    let mut out = Vec::new();
    // A thin strip can be the largest rect left (a gap between panels): drop it and go on.
    let mut tries = 0;
    while out.len() < MAX_REGIONS && tries < 256 {
        tries += 1;
        let Some((c, r, w, h)) = largest_rect(&free) else {
            break;
        };
        for rr in r..r + h {
            for cc in c..c + w {
                free.on[rr * free.cols + cc] = false;
            }
        }
        if w < min_c || h < min_c {
            continue;
        }
        // Clip to the window (the last row and column may hang past it).
        let x = c as f64 * CELL;
        let y = r as f64 * CELL;
        out.push(Rect::new(
            x,
            y,
            (w as f64 * CELL).min(win.w - x),
            (h as f64 * CELL).min(win.h - y),
        ));
    }
    out.sort_by_key(|a| (a.y as i64, a.x as i64));
    out
}

/// The rest of a `size` window once the custom-drawn `regions` are taken out, as rects to OCR
/// one by one: free 32-pt cells greedily, largest first (at most 24 rects), each padded by
/// `pad` points (clipped to the window) so a line on a boundary is read whole on one side, and
/// cut into overlapping pieces no larger than `max` (one big mixed image makes Vision misread).
pub fn outside_regions(size: (f64, f64), regions: &[Rect], pad: f64, max: (f64, f64)) -> Vec<Rect> {
    let (ww, wh) = size;
    if ww <= 0.0 || wh <= 0.0 {
        return vec![];
    }
    let mut free = Grid::new(ww, wh, CELL);
    for r in 0..free.rows {
        for c in 0..free.cols {
            let cell = free.cell_rect(c, r);
            let (cx, cy) = cell.center();
            free.on[r * free.cols + c] = !regions
                .iter()
                .any(|g| cx >= g.x && cx < g.x + g.w && cy >= g.y && cy < g.y + g.h);
        }
    }
    let mut out = Vec::new();
    while out.len() < 24 {
        let Some((c, r, w, h)) = largest_rect(&free) else {
            break;
        };
        for rr in r..r + h {
            for cc in c..c + w {
                free.on[rr * free.cols + cc] = false;
            }
        }
        let x0 = (c as f64 * CELL - pad).max(0.0);
        let y0 = (r as f64 * CELL - pad).max(0.0);
        let x1 = ((c + w) as f64 * CELL + pad).min(ww);
        let y1 = ((r + h) as f64 * CELL + pad).min(wh);
        out.push(Rect::new(x0, y0, x1 - x0, y1 - y0));
    }
    let cut = |start: f64, len: f64, max: f64| -> Vec<(f64, f64)> {
        if len <= max {
            return vec![(start, len)];
        }
        let n = ((len - 40.0) / (max - 40.0)).ceil() as usize;
        let step = (len - max) / (n - 1) as f64;
        (0..n).map(|k| (start + (k as f64 * step).round(), max)).collect()
    };
    let mut pieces = Vec::new();
    for r in out {
        for (y, h) in cut(r.y, r.h, max.1) {
            for (x, w) in cut(r.x, r.w, max.0) {
                pieces.push(Rect::new(x, y, w, h));
            }
        }
    }
    pieces.sort_by_key(|a| (a.y as i64, a.x as i64));
    pieces
}

/// The largest all-true rectangle of the grid (column, row, width, height), by area.
pub fn largest_rect(g: &Grid) -> Option<(usize, usize, usize, usize)> {
    let mut heights = vec![0usize; g.cols];
    let mut best: Option<(usize, usize, usize, usize)> = None;
    let mut best_area = 0;
    for r in 0..g.rows {
        for (c, h) in heights.iter_mut().enumerate() {
            *h = if g.get(c, r) { *h + 1 } else { 0 };
        }
        // Largest rectangle in a histogram, with a stack of increasing heights.
        let mut st: Vec<usize> = Vec::new();
        for c in 0..=g.cols {
            let h = if c < g.cols { heights[c] } else { 0 };
            while let Some(&top) = st.last() {
                if heights[top] <= h {
                    break;
                }
                st.pop();
                let height = heights[top];
                let left = st.last().map_or(0, |&l| l + 1);
                let width = c - left;
                if height * width > best_area {
                    best_area = height * width;
                    best = Some((left, r + 1 - height, width, height));
                }
            }
            st.push(c);
        }
    }
    best
}

/// One OCR line as the matcher sees it: its text, its box and the box of each
/// whitespace-separated word (same count as `text.split_whitespace()`, or empty).
#[derive(Clone, Debug)]
pub struct TextLine {
    pub text: String,
    pub frame: Rect,
    pub words: Vec<Rect>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TextHit {
    pub line: usize,
    /// The matched words' box (the whole line's for a whole-line match).
    pub frame: Rect,
    pub whole: bool,
    /// Matched only by allowing an OCR misread (one edit in a word of 5+ letters, two in 9+).
    pub fuzzy: bool,
}

/// Levenshtein distance, capped: returns `cap + 1` once it is sure to exceed `cap`.
fn edits(a: &str, b: &str, cap: usize) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    if a.len().abs_diff(b.len()) > cap {
        return cap + 1;
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur: Vec<usize> = vec![0; b.len() + 1];
    for i in 1..=a.len() {
        cur[0] = i;
        let mut row_min = i;
        for j in 1..=b.len() {
            let v = (prev[j] + 1)
                .min(cur[j - 1] + 1)
                .min(prev[j - 1] + usize::from(a[i - 1] != b[j - 1]));
            cur[j] = v;
            row_min = row_min.min(v);
        }
        if row_min > cap {
            return cap + 1;
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

/// Word equality for OCR: exact, or (fuzzy) a misread or two in a long word.
fn word_eq(read: &str, want: &str) -> Option<bool> {
    if read == want {
        return Some(false);
    }
    let n = want.chars().count();
    let cap = if n >= 9 {
        2
    } else if n >= 5 {
        1
    } else {
        0
    };
    (cap > 0 && edits(read, want, cap) <= cap).then_some(true)
}

/// Do `w` (read) and `q` (wanted) match word for word; `Some(fuzzy)` if they do.
fn words_eq<S: AsRef<str>>(w: &[S], q: &[String]) -> Option<bool> {
    let mut fuzzy = false;
    for (a, b) in w.iter().zip(q) {
        fuzzy |= word_eq(a.as_ref(), b)?;
    }
    Some(fuzzy)
}

/// Lowercase, without punctuation at the ends (OCR adds bullets and icons as `•`, `©`, `&`).
fn norm_word(w: &str) -> String {
    w.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase()
}

fn words_of(s: &str) -> Vec<String> {
    s.split_whitespace()
        .map(norm_word)
        .filter(|w| !w.is_empty())
        .collect()
}

/// Lines whose text is the query (whole), then runs of words equal to the query's words
/// inside longer lines (partial); then the same allowing OCR misreads (fuzzy). Each group in
/// reading order. `pick` decides among them.
pub fn find_text(lines: &[TextLine], query: &str) -> Vec<TextHit> {
    let q = words_of(query);
    if q.is_empty() {
        return vec![];
    }
    // Tiers: exact whole, exact partial, fuzzy whole, fuzzy partial.
    let mut tiers: [Vec<TextHit>; 4] = Default::default();
    for (i, l) in lines.iter().enumerate() {
        let raw: Vec<&str> = l.text.split_whitespace().collect();
        let w: Vec<String> = raw.iter().map(|x| norm_word(x)).collect();
        let kept: Vec<&str> = w.iter().map(String::as_str).filter(|x| !x.is_empty()).collect();
        if kept.len() == q.len() {
            if let Some(fuzzy) = words_eq(&kept, &q) {
                tiers[if fuzzy { 2 } else { 0 }].push(TextHit {
                    line: i,
                    frame: l.frame,
                    whole: true,
                    fuzzy,
                });
                continue;
            }
        }
        if w.len() < q.len() {
            continue;
        }
        for s in 0..=(w.len() - q.len()) {
            if let Some(fuzzy) = words_eq(&w[s..s + q.len()], &q) {
                let frame = if l.words.len() == w.len() {
                    union(&l.words[s..s + q.len()])
                } else {
                    approx(l, &raw, s, q.len())
                };
                tiers[if fuzzy { 3 } else { 1 }].push(TextHit {
                    line: i,
                    frame,
                    whole: false,
                    fuzzy,
                });
            }
        }
    }
    tiers.into_iter().flatten().collect()
}

/// Which hit a text target means: `nth` indexes the whole list (as `find_text` orders it);
/// without it, the only exact whole line, else the only exact match, else the only fuzzy
/// one. `None` = ambiguous (or none).
pub fn pick(hits: &[TextHit], nth: Option<usize>) -> Option<usize> {
    if let Some(k) = nth {
        return (k < hits.len()).then_some(k);
    }
    let exact_whole = hits.iter().filter(|h| h.whole && !h.fuzzy).count();
    let exact = hits.iter().filter(|h| !h.fuzzy).count();
    if exact_whole == 1 || exact == 1 || (exact == 0 && hits.len() == 1) {
        Some(0)
    } else {
        None
    }
}

/// Drop lines read twice where chunks overlap: same words, boxes overlapping by half.
pub fn dedupe(lines: Vec<TextLine>) -> Vec<TextLine> {
    let mut out: Vec<(TextLine, Option<Vec<String>>)> = Vec::with_capacity(lines.len());
    for l in lines {
        let l_area = l.frame.w * l.frame.h;
        let mut l_words: Option<Vec<String>> = None;
        let mut dup = false;
        for (o, o_words) in &mut out {
            let min_area = l_area.min(o.frame.w * o.frame.h);
            if overlap(&o.frame, &l.frame) < 0.5 * min_area {
                continue;
            }
            let lw = l_words.get_or_insert_with(|| words_of(&l.text));
            let ow = o_words.get_or_insert_with(|| words_of(&o.text));
            if ow == lw {
                dup = true;
                break;
            }
        }
        if !dup {
            out.push((l, l_words));
        }
    }
    out.into_iter().map(|(l, _)| l).collect()
}

fn union(rs: &[Rect]) -> Rect {
    let x0 = rs.iter().map(|r| r.x).fold(f64::MAX, f64::min);
    let y0 = rs.iter().map(|r| r.y).fold(f64::MAX, f64::min);
    let x1 = rs.iter().map(|r| r.x + r.w).fold(f64::MIN, f64::max);
    let y1 = rs.iter().map(|r| r.y + r.h).fold(f64::MIN, f64::max);
    Rect::new(x0, y0, x1 - x0, y1 - y0)
}

/// Without word boxes: share the line's width by character counts.
fn approx(l: &TextLine, raw: &[&str], start: usize, n: usize) -> Rect {
    let total: usize = raw.iter().map(|w| w.chars().count() + 1).sum::<usize>().max(1);
    let before: usize = raw[..start].iter().map(|w| w.chars().count() + 1).sum();
    let span: usize = raw[start..start + n]
        .iter()
        .map(|w| w.chars().count() + 1)
        .sum::<usize>()
        - 1;
    let per = l.frame.w / total as f64;
    Rect::new(
        l.frame.x + before as f64 * per,
        l.frame.y,
        span as f64 * per,
        l.frame.h,
    )
}

/// Tiles (row-major indices over `cols` columns, `tile_pt` points each) whose center lies
/// inside one of `regions` (window points).
pub fn tiles_inside(regions: &[Rect], n: usize, cols: usize, tile_pt: f64) -> Vec<bool> {
    if cols == 0 {
        return vec![false; n];
    }
    (0..n)
        .map(|i| {
            let (x, y) = (
                (i % cols) as f64 * tile_pt + tile_pt / 2.0,
                (i / cols) as f64 * tile_pt + tile_pt / 2.0,
            );
            regions
                .iter()
                .any(|r| x >= r.x && x < r.x + r.w && y >= r.y && y < r.y + r.h)
        })
        .collect()
}

/// Nothing drawn in `region`: each row of its tiles hashes the same (blank space, or blank
/// space under a title bar of another shade). Text, icons and borders break a row. The outer
/// ring of the window's tiles is skipped: the window border and rounded corners are not
/// content. A region with no inner tiles counts as flat.
pub fn flat_region(region: &Rect, hashes: &[u64], cols: usize, tile_pt: f64) -> bool {
    let n = hashes.len();
    if cols == 0 {
        return false;
    }
    let rows = n.div_ceil(cols);
    if rows <= 2 || cols <= 2 {
        return true;
    }
    for r in 1..rows - 1 {
        let y = r as f64 * tile_pt + tile_pt * 0.5;
        if y < region.y || y >= region.y + region.h {
            continue;
        }
        let mut first: Option<u64> = None;
        let row_start = r * cols;
        for c in 1..cols - 1 {
            let i = row_start + c;
            if i >= n {
                break;
            }
            let x = c as f64 * tile_pt + tile_pt * 0.5;
            if x >= region.x && x < region.x + region.w {
                let h = hashes[i];
                if let Some(f) = first {
                    if f != h {
                        return false;
                    }
                } else {
                    first = Some(h);
                }
            }
        }
    }
    true
}

/// Indices of tiles whose hashes differ (`a` and `b` from the same capture size).
pub fn changed_tiles(a: &[u64], b: &[u64]) -> Vec<usize> {
    if a.len() != b.len() {
        return (0..b.len()).collect();
    }
    a.iter()
        .zip(b)
        .enumerate()
        .filter(|(_, (x, y))| x != y)
        .map(|(i, _)| i)
        .collect()
}

/// Bounding boxes (window points) of the 8-connected groups of `tiles`, on a grid of `cols`
/// columns of `tile_pt` points starting at `origin`, clipped to `within`.
pub fn tile_groups(
    tiles: &[usize],
    cols: usize,
    tile_pt: f64,
    origin: (f64, f64),
    within: Rect,
) -> Vec<Rect> {
    if cols == 0 || tiles.is_empty() {
        return vec![];
    }
    let set: std::collections::HashSet<usize> = tiles.iter().copied().collect();
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for &t in tiles {
        if !seen.insert(t) {
            continue;
        }
        let (mut c0, mut c1, mut r0, mut r1) = (t % cols, t % cols, t / cols, t / cols);
        let mut todo = vec![t];
        while let Some(u) = todo.pop() {
            let (c, r) = ((u % cols) as i64, (u / cols) as i64);
            c0 = c0.min(c as usize);
            c1 = c1.max(c as usize);
            r0 = r0.min(r as usize);
            r1 = r1.max(r as usize);
            for dr in -1..=1i64 {
                for dc in -1..=1i64 {
                    let (nc, nr) = (c + dc, r + dr);
                    if nc < 0 || nr < 0 || nc >= cols as i64 {
                        continue;
                    }
                    let v = nr as usize * cols + nc as usize;
                    if set.contains(&v) && seen.insert(v) {
                        todo.push(v);
                    }
                }
            }
        }
        let x = origin.0 + c0 as f64 * tile_pt;
        let y = origin.1 + r0 as f64 * tile_pt;
        let r = Rect::new(
            x,
            y,
            (c1 - c0 + 1) as f64 * tile_pt,
            (r1 - r0 + 1) as f64 * tile_pt,
        );
        let x0 = r.x.max(within.x);
        let y0 = r.y.max(within.y);
        let x1 = (r.x + r.w).min(within.x + within.w);
        let y1 = (r.y + r.h).min(within.y + within.h);
        if x1 > x0 && y1 > y0 {
            out.push(Rect::new(
                x0.round(),
                y0.round(),
                (x1 - x0).round(),
                (y1 - y0).round(),
            ));
        }
    }
    out.sort_by_key(|a| (a.y as i64, a.x as i64));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(role: &str, f: Rect, title: Option<&str>) -> Node {
        Node {
            role: role.into(),
            frame: Some(f),
            title: title.map(String::from),
            enabled: true,
            ..Default::default()
        }
    }

    #[test]
    fn uncovered_areas_become_regions() {
        // A 640×480 window: a toolbar of buttons on top, a text area on the right, and an
        // empty custom view (no AX) filling the rest.
        let mut root = node("AXWindow", Rect::new(0.0, 0.0, 640.0, 480.0), Some("w"));
        root.children.push(node(
            "AXButton",
            Rect::new(0.0, 0.0, 640.0, 40.0),
            Some("toolbar"),
        ));
        root.children
            .push(node("AXTextArea", Rect::new(480.0, 40.0, 160.0, 440.0), None));
        root.children
            .push(node("AXGroup", Rect::new(0.0, 40.0, 480.0, 440.0), None)); // empty container
        let r = custom_regions(&root);
        assert_eq!(r.len(), 1, "{r:?}");
        // Cells are 32 pt: the toolbar covers rows 0 and 1 (40 pt overlaps a quarter of row 1).
        assert_eq!(r[0], Rect::new(0.0, 64.0, 480.0, 416.0));
    }

    #[test]
    fn a_long_thin_gap_does_not_hide_a_smaller_block() {
        // 1000×200 window. AX covers everything but a 1000×32 strip (rows 0) and a 128×96
        // block lower left. The strip is the largest rect but too thin.
        let mut root = node("AXWindow", Rect::new(0.0, 0.0, 1000.0, 200.0), Some("w"));
        root.children
            .push(node("AXList", Rect::new(128.0, 32.0, 872.0, 168.0), Some("a")));
        root.children
            .push(node("AXList", Rect::new(0.0, 128.0, 128.0, 72.0), Some("b")));
        let r = custom_regions(&root);
        assert_eq!(r, vec![Rect::new(0.0, 32.0, 128.0, 96.0)], "{r:?}");
    }

    #[test]
    fn a_fully_covered_window_has_no_regions() {
        let mut root = node("AXWindow", Rect::new(0.0, 0.0, 300.0, 200.0), Some("w"));
        root.children
            .push(node("AXTextArea", Rect::new(0.0, 0.0, 300.0, 200.0), None));
        assert!(custom_regions(&root).is_empty());
    }

    #[test]
    fn two_separate_panels_are_two_regions() {
        let mut root = node("AXWindow", Rect::new(0.0, 0.0, 800.0, 400.0), Some("w"));
        // A vertical AX strip between two custom-drawn panels.
        root.children
            .push(node("AXList", Rect::new(384.0, 0.0, 64.0, 400.0), Some("strip")));
        let r = custom_regions(&root);
        assert_eq!(r.len(), 2, "{r:?}");
        assert_eq!(r[0].x, 0.0);
        assert!(r[1].x >= 448.0);
    }

    fn line(t: &str, x: f64, y: f64) -> TextLine {
        // Word boxes 10 pt per character, 5 pt gaps.
        let mut words = Vec::new();
        let mut cx = x;
        for w in t.split_whitespace() {
            let wd = w.chars().count() as f64 * 10.0;
            words.push(Rect::new(cx, y, wd, 12.0));
            cx += wd + 5.0;
        }
        TextLine {
            text: t.into(),
            frame: Rect::new(x, y, cx - 5.0 - x, 12.0),
            words,
        }
    }

    #[test]
    fn whole_lines_win_over_words_inside_lines() {
        let lines = vec![
            line("Explorer Properties Toolbox", 0.0, 0.0),
            line("Properties", 300.0, 100.0),
        ];
        let h = find_text(&lines, "properties");
        assert_eq!(h.len(), 2);
        assert!(h[0].whole && !h[1].whole);
        assert_eq!(h[0].line, 1);
        assert_eq!(
            pick(&h, None),
            Some(0),
            "the one whole line is picked without nth"
        );
        assert_eq!(pick(&h, Some(1)), Some(1), "nth reaches the word run too");
        assert_eq!(pick(&h, Some(2)), None);
    }

    #[test]
    fn two_whole_lines_or_two_word_runs_are_ambiguous() {
        let two = vec![line("Part", 0.0, 0.0), line("Part", 0.0, 40.0)];
        assert_eq!(pick(&find_text(&two, "part"), None), None);
        let runs = vec![line("a Part", 0.0, 0.0), line("b Part", 0.0, 40.0)];
        let h = find_text(&runs, "part");
        assert_eq!((h.len(), pick(&h, None)), (2, None));
        let one = vec![line("Transparency 0", 0.0, 0.0)];
        assert_eq!(
            pick(&find_text(&one, "transparency"), None),
            Some(0),
            "a single word run is enough"
        );
    }

    #[test]
    fn a_word_run_gets_its_own_box_and_bullets_are_ignored() {
        let lines = vec![
            line("• © Workspace", 0.0, 0.0),
            line("Explorer Properties Toolbox", 0.0, 50.0),
        ];
        let h = find_text(&lines, "Workspace");
        // "•" and "©" normalize to nothing, so this is a whole-line match.
        assert_eq!(
            h,
            vec![TextHit {
                line: 0,
                frame: lines[0].frame,
                whole: true,
                fuzzy: false
            }]
        );
        let h = find_text(&lines, "properties toolbox");
        assert_eq!(h.len(), 1);
        assert!(!h[0].whole);
        assert_eq!(h[0].frame, Rect::new(85.0, 50.0, 175.0, 12.0));
    }

    #[test]
    fn several_matches_come_back_in_reading_order() {
        let lines = vec![line("Part", 0.0, 0.0), line("Part", 0.0, 40.0)];
        assert_eq!(find_text(&lines, "part").len(), 2);
        assert!(find_text(&lines, "spike").is_empty());
        assert!(find_text(&lines, "  ").is_empty());
    }

    #[test]
    fn ocr_misreads_match_fuzzily_but_exact_wins() {
        let lines = vec![
            line("Transparency", 0.0, 0.0),
            line("Transparencv 0", 0.0, 50.0),
            line("Part", 0.0, 90.0),
        ];
        let h = find_text(&lines, "Transparency");
        assert_eq!(h.len(), 2);
        assert!(!h[0].fuzzy && h[1].fuzzy && !h[1].whole);
        assert_eq!(pick(&h, None), Some(0), "the exact one wins without nth");
        assert_eq!(pick(&h, Some(1)), Some(1));
        // Short words never match fuzzily: "Port" is not "Part".
        assert!(find_text(&[line("Port", 0.0, 0.0)], "Part").is_empty());
        // Only a fuzzy match: picked.
        let f = find_text(&[line("Transparencv", 0.0, 0.0)], "transparency");
        assert_eq!(pick(&f, None), Some(0));
        assert_eq!(edits("kitten", "sitting", 5), 3);
    }

    #[test]
    fn outside_regions_covers_the_rest_in_bounded_pieces() {
        // A Studio-like window: a viewport and a side panel are custom-drawn.
        let regions = [
            Rect::new(0.0, 160.0, 2208.0, 864.0),
            Rect::new(2208.0, 160.0, 332.0, 416.0),
        ];
        let parts = outside_regions((2540.0, 1282.0), &regions, 6.0, (1300.0, 600.0));
        assert!(
            parts.iter().all(|p| p.w <= 1300.0
                && p.h <= 600.0
                && p.x >= 0.0
                && p.y >= 0.0
                && p.x + p.w <= 2540.0
                && p.y + p.h <= 1282.0),
            "{parts:?}"
        );
        // Every point outside the regions is in some piece; the viewport's middle is in none.
        let inside = |x: f64, y: f64| {
            parts
                .iter()
                .any(|p| x >= p.x && x < p.x + p.w && y >= p.y && y < p.y + p.h)
        };
        for (x, y) in [(10.0, 10.0), (2300.0, 700.0), (1200.0, 1100.0), (2530.0, 1270.0)] {
            assert!(inside(x, y), "{x},{y} not covered: {parts:?}");
        }
        assert!(!inside(1000.0, 600.0));
        // No regions: the whole window, cut to size.
        let all = outside_regions((800.0, 600.0), &[], 6.0, (1300.0, 600.0));
        assert_eq!(all, vec![Rect::new(0.0, 0.0, 800.0, 600.0)]);
    }

    #[test]
    fn overlapping_chunks_do_not_double_a_line() {
        let a = line("SpikePart", 100.0, 100.0);
        let mut b = a.clone();
        b.frame.x += 1.0;
        let c = line("SpikePart", 100.0, 300.0);
        assert_eq!(dedupe(vec![a, b, c]).len(), 2);
    }

    #[test]
    fn changed_tiles_group_into_boxes() {
        let a = vec![0u64; 12];
        let mut b = a.clone();
        // 4 columns × 3 rows; change (0,0), (1,0) and (3,2).
        b[0] = 1;
        b[1] = 1;
        b[11] = 1;
        let t = changed_tiles(&a, &b);
        assert_eq!(t, vec![0, 1, 11]);
        let g = tile_groups(&t, 4, 16.0, (100.0, 50.0), Rect::new(0.0, 0.0, 1000.0, 1000.0));
        assert_eq!(
            g,
            vec![
                Rect::new(100.0, 50.0, 32.0, 16.0),
                Rect::new(148.0, 82.0, 16.0, 16.0)
            ]
        );
        assert_eq!(
            changed_tiles(&a, &a[..3]).len(),
            3,
            "a size change counts as all changed"
        );
    }
}
