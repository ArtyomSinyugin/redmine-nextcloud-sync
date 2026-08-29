#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadLevel {
    Free,
    Low,
    Normal,
    High,
}

impl LoadLevel {
    /// Stable machine-readable name used in `X-WORKLOAD-LEVEL`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Free => "FREE",
            Self::Low => "LOW",
            Self::Normal => "NORMAL",
            Self::High => "HIGH",
        }
    }
}

#[must_use]
pub const fn classify_load(active_issue_count: usize) -> LoadLevel {
    match active_issue_count {
        0 => LoadLevel::Free,
        1 => LoadLevel::Low,
        2 => LoadLevel::Normal,
        _ => LoadLevel::High,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_all_load_boundaries() {
        assert_eq!(classify_load(0), LoadLevel::Free);
        assert_eq!(classify_load(1), LoadLevel::Low);
        assert_eq!(classify_load(2), LoadLevel::Normal);
        assert_eq!(classify_load(3), LoadLevel::High);
        assert_eq!(classify_load(4), LoadLevel::High);
    }
}
