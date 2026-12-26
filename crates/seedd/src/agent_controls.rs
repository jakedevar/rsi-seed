// #9635: R2 `Controls(controller, target)` walk over `sessions.parent_id`.
// #9635: Kept free of `Daemon` dependencies so `agent_tools_s1` tests the exact
// #9635: production function directly against `Store::open_seed`.

use std::collections::HashSet;

use rsid_core::error::Result;
use rsid_store::store::Store;
use uuid::Uuid;

// #9635: Maximum `sessions.parent_id` hops walked by [`seed_controls`].
pub const MAX_CONTROL_DEPTH: usize = 8;

// #9635: Return `Ok(true)` iff `controller` exists, `target`'s ancestor chain reaches root
// #9635: within [`MAX_CONTROL_DEPTH`] hops with no cycles, and `controller == target` or
// #9635: `controller` appears in `Parent+(target)`. Missing rows, cycles anywhere in `target`'s
// #9635: ancestor chain, and chains beyond depth 8 fail closed with `Ok(false)`.
#[allow(dead_code)] // #9635: Consumed by S2-S6 R2 agent verbs and tested directly in `agent_tools_s1`.
pub fn seed_controls(store: &Store, controller: Uuid, target: Uuid) -> Result<bool> {
    if store.get_session(controller)?.is_none() {
        return Ok(false);
    }
    let mut visited = HashSet::with_capacity(MAX_CONTROL_DEPTH + 2);
    visited.insert(target);
    let mut current = target;
    let mut matched = controller == target;
    for _ in 0..=MAX_CONTROL_DEPTH {
        let Some(session) = store.get_session(current)? else {
            return Ok(false);
        };
        let Some(parent_id) = session.parent_id else {
            return Ok(matched);
        };
        if !visited.insert(parent_id) {
            // #9635: Any cycle in `sessions.parent_id` fails closed even if `controller` was seen earlier.
            return Ok(false);
        }
        if parent_id == controller {
            matched = true;
        }
        current = parent_id;
    }
    Ok(false)
}
