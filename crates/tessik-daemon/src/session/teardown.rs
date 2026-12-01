//! Best-effort removal of a Session's runtime resources.
//!
//! Teardown removes exactly the resources recorded on one Session's
//! [`Resources`], so it can never touch another Session's Environment. It
//! removes containers first (newest first), then the private network, then
//! volumes (newest first). Every removal failure is ignored: `end` reports a
//! consistent ended result even when the runtime cannot clean up.

use crate::runtime::Runtime;

use super::registry::Resources;

/// Removes everything recorded on `resources`, ignoring individual failures.
pub(crate) async fn teardown(runtime: &Runtime, resources: &mut Resources) {
    let containers = std::mem::take(&mut resources.containers);
    for container in containers.iter().rev() {
        let _ = runtime.remove_container(container).await;
    }

    if let Some(network) = resources.network.take() {
        let _ = runtime.remove_network(&network).await;
    }

    let volumes = std::mem::take(&mut resources.volumes);
    for volume in volumes.iter().rev() {
        let _ = runtime.remove_volume(volume).await;
    }
}
