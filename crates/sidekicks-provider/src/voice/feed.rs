//! One reader's position in a recording or call. A reader holds no backlog of deltas.

use futures::future::BoxFuture;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_ipc::stream::feed::{Feed, SendGate};
use tokio::sync::watch;

pub(super) struct PictureFeed<T, F> {
    pub(super) picture: watch::Receiver<T>,
    pub(super) take: F,
    pub(super) ended: bool,
}

impl<T, F, E> Feed for PictureFeed<T, F>
where
    T: Send + Sync,
    F: FnMut(&T) -> Option<(E, bool)> + Send,
    E: Send,
{
    type Emission = E;

    fn next<'a>(
        &'a mut self,
        gate: &'a dyn SendGate,
    ) -> BoxFuture<'a, Result<Option<E>, HandlerError>> {
        Box::pin(async move {
            if self.ended || gate.ready().await.is_err() {
                return Ok(None);
            }
            loop {
                if let Some((frame, ended)) = (self.take)(&self.picture.borrow_and_update()) {
                    self.ended = ended;
                    return Ok(Some(frame));
                }
                if self.picture.changed().await.is_err() {
                    return Ok(None);
                }
            }
        })
    }
}
