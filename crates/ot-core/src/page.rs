use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

const DEFAULT_MAX_BYTES: usize = 64 * 1024;
/// Room kept for `{"total":…,"items":[…],"next":…,"errors":[…]}` around the items.
const ENVELOPE_BYTES: usize = 1024;
/// Error messages kept per page; the rest are counted.
const MAX_ERRORS: usize = 3;

/// Byte cap of one page, from `OT_MAX_BYTES` (default 64 KiB).
#[must_use]
pub fn max_bytes() -> usize {
    std::env::var("OT_MAX_BYTES")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_MAX_BYTES)
}

/// Paging arguments shared by every list tool (flatten into the tool's args).
///
/// Field meanings are explained once, in the server instructions ([`crate::INSTRUCTIONS`]), not
/// per field: `//` comments below keep them out of every tool's schema.
#[derive(Debug, Default, Clone, Copy, Deserialize, JsonSchema)]
pub struct PageArgs {
    pub offset: Option<usize>,
    // 0 = no item limit (the byte cap still applies)
    pub limit: Option<usize>,
}

/// One page of a list result (fields explained in [`crate::INSTRUCTIONS`]).
#[derive(Debug, Serialize, JsonSchema)]
pub struct Page<T> {
    // Across all pages
    pub total: usize,
    pub items: Vec<T>,
    // `offset` of the next page; absent on the last one
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next: Option<usize>,
    // Inputs that could not be read or warnings (results may be incomplete)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub errors: Option<Vec<String>>,
}

/// Streaming collector: counts every item, keeps only the requested window.
///
/// The window ends at `limit` items or when the next item would pass the byte cap, whichever comes
/// first. The first item of a window is always kept (even if it alone passes the cap), so `next`
/// always moves forward.
#[derive(Debug)]
pub struct Window<T> {
    offset: usize,
    limit: usize,
    budget: usize,
    used: usize,
    full: bool,
    total: usize,
    items: Vec<T>,
    errors: Vec<String>,
    error_count: usize,
}

impl<T: Serialize> Window<T> {
    #[must_use]
    pub fn new(args: PageArgs, default_limit: usize) -> Self {
        Self::with_budget(args, default_limit, max_bytes())
    }

    #[must_use]
    pub fn with_budget(args: PageArgs, default_limit: usize, budget: usize) -> Self {
        let limit = match args.limit.unwrap_or(default_limit) {
            0 => usize::MAX,
            n => n,
        };
        Self {
            offset: args.offset.unwrap_or(0),
            limit,
            budget: budget.saturating_sub(ENVELOPE_BYTES).max(1),
            used: 0,
            full: false,
            total: 0,
            items: Vec::new(),
            errors: Vec::new(),
            error_count: 0,
        }
    }

    /// Whether the next `n` items would all be dropped (before `offset` or after a full window),
    /// so the caller can [`skip`](Self::skip) them instead of building them.
    #[must_use]
    pub fn drops_next(&self, n: usize) -> bool {
        self.full || self.total + n <= self.offset
    }

    /// Counts `n` items without keeping them. Only valid when [`drops_next`](Self::drops_next).
    pub fn skip(&mut self, n: usize) {
        debug_assert!(self.drops_next(n));
        self.total += n;
    }

    pub fn push(&mut self, item: T) {
        let index = self.total;
        self.total += 1;
        if self.full || index < self.offset {
            return;
        }
        let size = serde_json::to_vec(&item).map_or(0, |v| v.len() + 1);
        if !self.items.is_empty() && self.used + size > self.budget {
            self.full = true;
            return;
        }
        self.used += size;
        self.items.push(item);
        if self.items.len() >= self.limit {
            self.full = true;
        }
    }

    /// Records a non-fatal error (an unreadable path); the page reports the first few.
    pub fn error(&mut self, message: impl Into<String>) {
        self.error_count += 1;
        if self.errors.len() < MAX_ERRORS {
            self.errors.push(message.into());
        }
    }

    #[must_use]
    pub fn finish(mut self) -> Page<T> {
        let end = self.offset + self.items.len();
        if self.error_count > self.errors.len() {
            let more = self.error_count - self.errors.len();
            self.errors.push(format!("… and {more} more"));
        }
        Page {
            total: self.total,
            next: (end < self.total).then_some(end),
            items: self.items,
            errors: (!self.errors.is_empty()).then_some(self.errors),
        }
    }
}

impl<T: Serialize> Extend<T> for Window<T> {
    fn extend<I: IntoIterator<Item = T>>(&mut self, iter: I) {
        for item in iter {
            self.push(item);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `budget` is the room for items (the envelope reserve is added back).
    fn window(offset: usize, limit: usize, budget: usize) -> Window<String> {
        Window::with_budget(
            PageArgs {
                offset: Some(offset),
                limit: Some(limit),
            },
            100,
            budget + ENVELOPE_BYTES,
        )
    }

    fn page(offset: usize, limit: usize, budget: usize, n: usize) -> Page<String> {
        let mut w = window(offset, limit, budget);
        w.extend((0..n).map(|i| format!("item{i:03}")));
        w.finish()
    }

    #[test]
    fn limit_cuts_and_points_to_next() {
        let p = page(0, 3, 1 << 20, 10);
        assert_eq!((p.total, p.items.len(), p.next), (10, 3, Some(3)));
    }

    #[test]
    fn last_page_has_no_next() {
        let p = page(8, 3, 1 << 20, 10);
        assert_eq!(
            (p.items, p.next),
            (vec!["item008".into(), "item009".into()], None)
        );
    }

    #[test]
    fn budget_cuts_but_always_keeps_one() {
        let p = page(0, 0, 1, 5);
        assert_eq!((p.items.len(), p.next), (1, Some(1)));
        let p = page(0, 0, 25, 5); // each item is 10 bytes ("item000" + quotes + 1)
        assert_eq!((p.items.len(), p.next), (2, Some(2)));
    }

    #[test]
    fn offset_past_end_is_empty() {
        let p = page(50, 3, 1 << 20, 10);
        assert_eq!((p.total, p.items.len(), p.next), (10, 0, None));
    }

    #[test]
    fn skip_counts_without_items() {
        let mut w = window(5, 2, 1 << 20);
        assert!(w.drops_next(5));
        w.skip(5);
        assert!(!w.drops_next(1));
        w.extend(["a".to_owned(), "b".to_owned()]);
        assert!(w.drops_next(100));
        w.skip(100);
        let p = w.finish();
        assert_eq!(
            (p.total, p.items, p.next),
            (107, vec!["a".into(), "b".into()], Some(7))
        );
    }

    #[test]
    fn errors_are_capped_and_counted() {
        let mut w = window(0, 0, 1 << 20);
        (0..5).for_each(|i| w.error(format!("e{i}")));
        let p = w.finish();
        assert_eq!(p.errors.unwrap(), ["e0", "e1", "e2", "… and 2 more"]);
    }

    #[test]
    fn empty_fields_are_omitted_from_json() {
        let json = serde_json::to_string(&page(0, 0, 1 << 20, 1)).unwrap();
        assert_eq!(json, r#"{"total":1,"items":["item000"]}"#);
    }
}
