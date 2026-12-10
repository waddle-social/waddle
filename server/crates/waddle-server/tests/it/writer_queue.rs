//! Deterministic ordering of write commands queued behind a held writer.

/// Poll `request` once, which sends a write command to the owner thread's
/// mailbox, then let it finish in the background. Commands queued this way
/// behind a held writer are served in the order they were queued, with no
/// dependence on timing.
pub async fn queued<Fut>(request: Fut) -> tokio::task::JoinHandle<Fut::Output>
where
    Fut: std::future::Future + Send + 'static,
    Fut::Output: Send + 'static,
{
    let mut request = Box::pin(request);
    let first = std::future::poll_fn(|cx| {
        std::task::Poll::Ready(std::future::Future::poll(request.as_mut(), cx))
    })
    .await;
    match first {
        std::task::Poll::Ready(output) => tokio::spawn(async move { output }),
        std::task::Poll::Pending => tokio::spawn(request),
    }
}
