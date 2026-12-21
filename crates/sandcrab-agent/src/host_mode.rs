//! Features provided by an embedding host.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostFeature {
    Isolation,
    Browser,
    Skills,
    Delegation,
    Memory,
    Knowledge,
    Compaction,
    Sessions,
    Approvals,
    Mcp,
}
const FEATURES: &[(HostFeature, &str)] = &[
    (HostFeature::Isolation, "isolation"),
    (HostFeature::Browser, "browser"),
    (HostFeature::Skills, "skills"),
    (HostFeature::Delegation, "delegation"),
    (HostFeature::Memory, "memory"),
    (HostFeature::Knowledge, "knowledge"),
    (HostFeature::Compaction, "compaction"),
    (HostFeature::Sessions, "sessions"),
    (HostFeature::Approvals, "approvals"),
    (HostFeature::Mcp, "mcp"),
];
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct HostOwned {
    pub isolation: bool,
    pub browser: bool,
    pub skills: bool,
    pub delegation: bool,
    pub memory: bool,
    pub knowledge: bool,
    pub compaction: bool,
    pub sessions: bool,
    pub approvals: bool,
    pub mcp: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum HostModeError {
    UnknownFeature {
        name: String,
        valid: Vec<&'static str>,
    },
    NoneCombined,
    IsolationStartupFlagOnly,
}
impl std::fmt::Display for HostModeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoneCombined => f.write_str("none must appear alone"),
            Self::IsolationStartupFlagOnly => {
                f.write_str("isolation is set only by `acp --host-sandbox`")
            }
            Self::UnknownFeature { name, valid } => write!(
                f,
                "unknown host feature {name:?} (valid features: {})",
                valid.join(", ")
            ),
        }
    }
}
impl std::error::Error for HostModeError {}
impl HostOwned {
    pub const NONE: Self = Self {
        isolation: false,
        browser: false,
        skills: false,
        delegation: false,
        memory: false,
        knowledge: false,
        compaction: false,
        sessions: false,
        approvals: false,
        mcp: false,
    };
    pub const HOST_SANDBOX: Self = Self {
        isolation: true,
        ..Self::NONE
    };
    pub fn contains(self, feature: HostFeature) -> bool {
        match feature {
            HostFeature::Isolation => self.isolation,
            HostFeature::Browser => self.browser,
            HostFeature::Skills => self.skills,
            HostFeature::Delegation => self.delegation,
            HostFeature::Memory => self.memory,
            HostFeature::Knowledge => self.knowledge,
            HostFeature::Compaction => self.compaction,
            HostFeature::Sessions => self.sessions,
            HostFeature::Approvals => self.approvals,
            HostFeature::Mcp => self.mcp,
        }
    }
    pub fn with(mut self, feature: HostFeature) -> Self {
        match feature {
            HostFeature::Isolation => self.isolation = true,
            HostFeature::Browser => self.browser = true,
            HostFeature::Skills => self.skills = true,
            HostFeature::Delegation => self.delegation = true,
            HostFeature::Memory => self.memory = true,
            HostFeature::Knowledge => self.knowledge = true,
            HostFeature::Compaction => self.compaction = true,
            HostFeature::Sessions => self.sessions = true,
            HostFeature::Approvals => self.approvals = true,
            HostFeature::Mcp => self.mcp = true,
        }
        self
    }

    pub fn all() -> Self {
        FEATURES
            .iter()
            .fold(Self::NONE, |set, (feature, _)| set.with(*feature))
    }
    pub fn union(self, other: Self) -> Self {
        FEATURES
            .iter()
            .filter(|(feature, _)| other.contains(*feature))
            .fold(self, |set, (feature, _)| set.with(*feature))
    }
    pub fn names(self) -> Vec<&'static str> {
        FEATURES
            .iter()
            .filter_map(|(f, name)| self.contains(*f).then_some(*name))
            .collect()
    }
    pub fn parse_names<S: AsRef<str>>(
        items: impl IntoIterator<Item = S>,
    ) -> Result<Self, HostModeError> {
        let mut set = Self::NONE;
        let mut items = items.into_iter().peekable();
        while let Some(item) = items.next() {
            let name = item.as_ref().trim();
            if name == "none" {
                return if set == Self::NONE && items.peek().is_none() {
                    Ok(set)
                } else {
                    Err(HostModeError::NoneCombined)
                };
            }
            let (feature, _) = FEATURES.iter().find(|(_, n)| *n == name).ok_or_else(|| {
                HostModeError::UnknownFeature {
                    name: name.into(),
                    valid: Self::all().names(),
                }
            })?;
            set = set.with(*feature);
        }
        Ok(set)
    }
    pub fn parse_startup_names<S: AsRef<str>>(
        items: impl IntoIterator<Item = S>,
    ) -> Result<Self, HostModeError> {
        let set = Self::parse_names(items)?;
        if set.isolation {
            Err(HostModeError::IsolationStartupFlagOnly)
        } else {
            Ok(set)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_and_wire_ownership() {
        let owned = HostOwned::parse_startup_names([" memory ", "browser", "memory"]).unwrap();
        assert_eq!(
            owned.union(HostOwned::HOST_SANDBOX).names(),
            ["isolation", "browser", "memory"]
        );
        assert!(HostOwned::parse_startup_names(["isolation"]).is_err());
        assert_eq!(
            HostOwned::parse_names(["isolation"]).unwrap(),
            HostOwned::HOST_SANDBOX
        );
        assert_eq!(HostOwned::parse_names(["none"]).unwrap(), HostOwned::NONE);
        assert!(HostOwned::parse_names(["none", "skills"]).is_err());
        assert!(HostOwned::parse_names(["missing"]).is_err());
        // One claim is not another: a host that owns memory is not given knowledge.
        let memory_only = HostOwned::parse_names(["memory"]).unwrap();
        assert!(memory_only.memory && !memory_only.knowledge);
        assert_eq!(
            HostOwned::all().names(),
            [
                "isolation",
                "browser",
                "skills",
                "delegation",
                "memory",
                "knowledge",
                "compaction",
                "sessions",
                "approvals",
                "mcp"
            ]
        );
    }
}
