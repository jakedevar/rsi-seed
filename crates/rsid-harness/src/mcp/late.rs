//! Tools a server lists after launch (#7517): registered behind the tools the
//! launch registered, so nothing already advertised moves.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, RwLock};

/// Most tools the re-lists of one launch may add.
pub const MAX_LATE_TOOLS: usize = 64;

/// The tools added after launch, in the order they were added. `T` is the
/// registry's tool type.
pub struct LateTools<T: ?Sized> {
    inner: RwLock<Inner<T>>,
}

struct Inner<T: ?Sized> {
    order: Vec<String>,
    tools: HashMap<String, Arc<T>>,
}

impl<T: ?Sized> Default for LateTools<T> {
    fn default() -> Self {
        Self {
            inner: RwLock::new(Inner {
                order: Vec::new(),
                tools: HashMap::new(),
            }),
        }
    }
}

impl<T: ?Sized> LateTools<T> {
    /// Add `tool` under `name` after every tool added before it. Refused
    /// (`false`) for a name already added and past [`MAX_LATE_TOOLS`].
    pub fn add(&self, name: &str, tool: Arc<T>) -> bool {
        let mut inner = self.inner.write().expect("late tools lock");
        if inner.order.len() >= MAX_LATE_TOOLS || inner.tools.contains_key(name) {
            return false;
        }
        inner.order.push(name.to_string());
        inner.tools.insert(name.to_string(), tool);
        true
    }

    #[must_use]
    pub fn get(&self, name: &str) -> Option<Arc<T>> {
        let inner = self.inner.read().expect("late tools lock");
        inner.tools.get(name).cloned()
    }

    /// `registered` followed by the late tools: the registration order a late
    /// tool never disturbs. Borrowed while there is none.
    #[must_use]
    pub fn after<'a>(&self, registered: &'a [String]) -> Cow<'a, [String]> {
        let inner = self.inner.read().expect("late tools lock");
        if inner.order.is_empty() {
            return Cow::Borrowed(registered);
        }
        Cow::Owned(registered.iter().chain(&inner.order).cloned().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_tools_follow_the_registered_ones_in_the_order_added() {
        let late: LateTools<str> = LateTools::default();
        let registered = vec!["read_file".to_string(), "tool_search".to_string()];
        assert!(matches!(late.after(&registered), Cow::Borrowed(_)));
        assert!(late.add("mcp__docs__b", Arc::from("b")));
        assert!(late.add("mcp__docs__a", Arc::from("a")));
        assert!(!late.add("mcp__docs__b", Arc::from("again")));
        assert_eq!(late.get("mcp__docs__b").as_deref(), Some("b"));
        assert_eq!(late.get("read_file"), None);
        assert_eq!(
            late.after(&registered).as_ref(),
            ["read_file", "tool_search", "mcp__docs__b", "mcp__docs__a"]
        );
        for n in 0..MAX_LATE_TOOLS {
            late.add(&format!("mcp__docs__t{n}"), Arc::from("t"));
        }
        assert!(!late.add("mcp__docs__one_too_many", Arc::from("t")));
        assert_eq!(late.after(&[]).len(), MAX_LATE_TOOLS);
    }
}
