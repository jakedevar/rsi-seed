//! #9216: heat holds only what makes heat; a launch that builds nothing skips the thermal hold.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LaunchBuild {
    pub build_free: bool,
    pub builds: bool,
}

impl LaunchBuild {
    pub const BUILDING: Self = Self {
        build_free: false,
        builds: true,
    };

    #[must_use]
    pub const fn new(build_free: bool, review: bool) -> Self {
        Self {
            build_free,
            builds: !build_free && !review,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::LaunchBuild;

    #[test]
    fn only_a_worker_that_is_neither_build_free_nor_a_review_builds() {
        assert_eq!(LaunchBuild::new(false, false), LaunchBuild::BUILDING);
        assert!(!LaunchBuild::new(true, false).builds);
        assert!(!LaunchBuild::new(false, true).builds);
        assert!(!LaunchBuild::new(true, true).builds);
    }

    #[test]
    fn a_build_free_launch_keeps_its_build_free_flag() {
        assert!(LaunchBuild::new(true, false).build_free);
        assert!(LaunchBuild::new(true, true).build_free);
        assert!(!LaunchBuild::new(false, true).build_free);
    }
}
