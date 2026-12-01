//! Best-effort removal of a Session's runtime resources.
//!
//! Teardown removes exactly the resources recorded on one Session's
//! [`Resources`], so it can never touch another Session's Environment. It
//! removes containers first (newest first), then the private network. Cache
//! volumes are not recorded on [`Resources`]: they are workspace-scoped, carry
//! setup state across Sessions, and outlive `session.end` by design. Every
//! removal failure is ignored: `end` reports a consistent ended result even
//! when the runtime cannot clean up.

use crate::runtime::Runtime;

use super::registry::Resources;

/// Removes every Session-scoped resource recorded on `resources`, ignoring
/// individual failures.
pub(crate) async fn teardown(runtime: &Runtime, resources: &mut Resources) {
    let containers = std::mem::take(&mut resources.containers);
    for container in containers.iter().rev() {
        let _ = runtime.remove_container(container).await;
    }

    if let Some(network) = resources.network.take() {
        let _ = runtime.remove_network(&network).await;
    }
}
