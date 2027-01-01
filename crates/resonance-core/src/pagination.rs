use serde::{Deserialize, Serialize};

/// Standardized paginated collection response returned by REST API v1 list endpoints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaginatedResponse<T> {
    pub items: Vec<T>,
    pub total: u64,
    pub limit: i64,
    pub offset: i64,
    pub has_more: bool,
}

impl<T> Default for PaginatedResponse<T> {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            total: 0,
            limit: 0,
            offset: 0,
            has_more: false,
        }
    }
}

impl<T> PaginatedResponse<T> {
    pub fn new(items: Vec<T>, total: u64, limit: i64, offset: i64) -> Self {
        let clamped_offset = offset.max(0);
        let clamped_limit = limit.max(0);
        let has_more = (clamped_offset as u64).saturating_add(items.len() as u64) < total;
        Self {
            items,
            total,
            limit: clamped_limit,
            offset: clamped_offset,
            has_more,
        }
    }

    pub fn from_vec(
        all: Vec<T>,
        limit: Option<i64>,
        offset: Option<i64>,
        default_limit: i64,
        max_limit: i64,
    ) -> Self {
        let total = all.len() as u64;
        let resolved_limit = limit.unwrap_or(default_limit).clamp(1, max_limit);
        let resolved_offset = offset.unwrap_or(0).max(0);
        let start = (resolved_offset as usize).min(all.len());
        let items: Vec<T> = all
            .into_iter()
            .skip(start)
            .take(resolved_limit as usize)
            .collect();
        Self::new(items, total, resolved_limit, resolved_offset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paginated_response_computes_has_more_and_slices_safely() {
        let all: Vec<i32> = (0..25).collect();
        let p1 = PaginatedResponse::from_vec(all.clone(), Some(10), Some(0), 20, 100);
        assert_eq!(p1.items, (0..10).collect::<Vec<_>>());
        assert_eq!(p1.total, 25);
        assert_eq!(p1.limit, 10);
        assert_eq!(p1.offset, 0);
        assert!(p1.has_more);

        let p3 = PaginatedResponse::from_vec(all.clone(), Some(10), Some(20), 20, 100);
        assert_eq!(p3.items, (20..25).collect::<Vec<_>>());
        assert_eq!(p3.total, 25);
        assert!(!p3.has_more);

        let beyond = PaginatedResponse::from_vec(all, Some(10), Some(100), 20, 100);
        assert!(beyond.items.is_empty());
        assert_eq!(beyond.total, 25);
        assert!(!beyond.has_more);
    }
}
