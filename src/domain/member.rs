#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeamMember {
    pub redmine_user_id: u64,
    pub display_name: String,
    pub enabled: bool,
}
