//! Paging serialized lines under MCP tool result caps.
//!
//! Many MCP clients cap a tool result around 25k tokens (warning at 10k) and 50k chars.
//! Pages cut at line boundaries, keep absolute indices, and are budgeted by a conservative
//! token estimate: ASCII at 4 chars per token, every other char (Hebrew, symbols, `…`, `⏎`)
//! as a whole token.

use crate::serialize::Line;

/// Default page budget: safely under typical 10k-token client warning thresholds.
pub const DEFAULT_TOKEN_BUDGET: usize = 8_000;
/// Hard char cap per page, under the 50k-char threshold.
pub const MAX_PAGE_CHARS: usize = 40_000;

fn token_and_char_counts(s: &str) -> (usize, usize) {
    let (mut ascii, mut other) = (0usize, 0usize);
    for c in s.chars() {
        if c.is_ascii() {
            ascii += 1;
        } else {
            other += 1;
        }
    }
    (ascii.div_ceil(4) + other, ascii + other)
}

pub fn estimate_tokens(s: &str) -> usize {
    token_and_char_counts(s).0
}

#[derive(Clone, Debug, PartialEq)]
pub struct Page {
    /// 1-based.
    pub number: usize,
    pub of: usize,
    /// Range into the input lines.
    pub start: usize,
    pub end: usize,
    pub tokens: usize,
    pub chars: usize,
}

impl Page {
    pub fn first_index(&self, lines: &[Line]) -> Option<usize> {
        lines.get(self.start).map(|l| l.index)
    }
}

/// Split `lines` into pages of at most `token_budget` estimated tokens and [`MAX_PAGE_CHARS`]
/// chars each (a single oversized line still gets a page of its own). Always returns at least
/// one page.
pub fn paginate(lines: &[Line], token_budget: usize) -> Vec<Page> {
    let mut ranges = Vec::new();
    let (mut start, mut tokens, mut chars) = (0usize, 0usize, 0usize);
    for (i, l) in lines.iter().enumerate() {
        let (tok, ch) = token_and_char_counts(&l.text);
        let lt = tok + 1;
        let lc = ch + 1;
        if i > start && (tokens + lt > token_budget || chars + lc > MAX_PAGE_CHARS) {
            ranges.push((start, i, tokens, chars));
            start = i;
            tokens = 0;
            chars = 0;
        }
        tokens += lt;
        chars += lc;
    }
    ranges.push((start, lines.len(), tokens, chars));
    let of = ranges.len();
    ranges
        .into_iter()
        .enumerate()
        .map(|(n, (start, end, tokens, chars))| Page {
            number: n + 1,
            of,
            start,
            end,
            tokens,
            chars,
        })
        .collect()
}

/// The page holding the first line whose index is `>= from_index`.
pub fn page_for_index(pages: &[Page], lines: &[Line], from_index: usize) -> Option<usize> {
    let pos = lines.iter().position(|l| l.index >= from_index)?;
    pages.iter().position(|p| p.start <= pos && pos < p.end)
}
