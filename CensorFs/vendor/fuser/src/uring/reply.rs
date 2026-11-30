//! Reply channel for FUSE-over-io_uring entries.

use std::fmt;
use std::io;
use std::io::IoSlice;
use std::sync::Arc;

use super::queue::UringEntry;
use crate::reply::ReplySender;

/// Sends a reply back into the ring entry it belongs to.
#[derive(Clone)]
pub(crate) struct UringReplySender(pub(crate) Arc<UringEntry>);

impl fmt::Debug for UringReplySender {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("UringReplySender").field(&self.0).finish()
    }
}

impl ReplySender for UringReplySender {
    fn send(&self, bufs: &[IoSlice<'_>]) -> io::Result<()> {
        self.0.commit(bufs)
    }
}
