//! Server-side pagination for the Historical Replay catalog.
//!
//! The list endpoint returns `runs` (unchanged key) plus a `pagination` object so existing
//! clients keep working while new clients can navigate pages. Only the requested page is
//! selected from PostgreSQL (`LIMIT`/`OFFSET`) and the total is a `COUNT(*)`.

/// Page size used when the client does not ask for one.
pub const DEFAULT_PAGE_SIZE: i64 = 25;
/// Page sizes the UI offers; any other value is rejected with a 400.
pub const PAGE_SIZE_OPTIONS: [i64; 4] = [10, 25, 50, 100];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageQuery {
    pub page: i64,
    pub page_size: i64,
}

impl PageQuery {
    pub fn offset(self) -> i64 {
        (self.page - 1) * self.page_size
    }
}

/// Validate the raw query parameters. Requests for pages past the end are allowed and simply
/// return an empty page with an accurate `total_items`, so the client can recover.
pub fn normalize_page_query(
    page: Option<i64>,
    page_size: Option<i64>,
) -> Result<PageQuery, &'static str> {
    let page_size = page_size.unwrap_or(DEFAULT_PAGE_SIZE);
    if !PAGE_SIZE_OPTIONS.contains(&page_size) {
        return Err("page_size must be one of 10, 25, 50, 100");
    }
    let page = page.unwrap_or(1);
    if page < 1 {
        return Err("page must be >= 1");
    }
    Ok(PageQuery { page, page_size })
}

/// `total_pages` is 0 when there is nothing to show, otherwise it is rounded up.
pub fn total_pages(total_items: i64, page_size: i64) -> i64 {
    if total_items <= 0 || page_size <= 0 {
        return 0;
    }
    (total_items + page_size - 1) / page_size
}

/// The last page that actually holds rows (at least 1, so an empty catalog still renders).
pub fn last_page(total_items: i64, page_size: i64) -> i64 {
    total_pages(total_items, page_size).max(1)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub struct PaginationMeta {
    pub page: i64,
    pub page_size: i64,
    pub total_items: i64,
    pub total_pages: i64,
}

pub fn pagination_meta(query: PageQuery, total_items: i64) -> PaginationMeta {
    PaginationMeta {
        page: query.page,
        page_size: query.page_size,
        total_items,
        total_pages: total_pages(total_items, query.page_size),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_to_first_page_of_twenty_five() {
        let q = normalize_page_query(None, None).unwrap();
        assert_eq!(
            q,
            PageQuery {
                page: 1,
                page_size: 25
            }
        );
        assert_eq!(q.offset(), 0);
    }

    #[test]
    fn accepts_every_offered_page_size() {
        for size in PAGE_SIZE_OPTIONS {
            let q = normalize_page_query(Some(3), Some(size)).unwrap();
            assert_eq!(q.page, 3);
            assert_eq!(q.offset(), (3 - 1) * size);
        }
    }

    #[test]
    fn rejects_unsupported_page_size_and_negative_page() {
        assert!(normalize_page_query(Some(1), Some(7)).is_err());
        assert!(normalize_page_query(Some(0), Some(25)).is_err());
        assert!(normalize_page_query(Some(-4), None).is_err());
    }

    #[test]
    fn total_pages_rounds_up_and_handles_empty() {
        assert_eq!(total_pages(0, 25), 0);
        assert_eq!(total_pages(1, 25), 1);
        assert_eq!(total_pages(25, 25), 1);
        assert_eq!(total_pages(26, 25), 2);
        assert_eq!(total_pages(147, 25), 6);
        assert_eq!(last_page(0, 25), 1);
    }

    #[test]
    fn meta_reports_requested_page_even_past_the_end() {
        let q = PageQuery {
            page: 9,
            page_size: 25,
        };
        let meta = pagination_meta(q, 147);
        assert_eq!(meta.page, 9);
        assert_eq!(meta.total_pages, 6);
        assert_eq!(meta.total_items, 147);
    }
}
