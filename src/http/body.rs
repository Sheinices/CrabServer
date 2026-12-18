use std::{
    pin::Pin,
    task::{Context, Poll},
};

use axum::{
    body::{Body, Bytes, HttpBody},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use http_body::{Frame, SizeHint};
use tokio::sync::OwnedSemaphorePermit;

/// Hold capacity through the last frame or client disconnect. Forward the
/// size hint so clients can still rely on Content-Length for fixed responses.
struct LimitedBody<T> {
    body: Body,
    _permit: T,
}

impl<T: Unpin> HttpBody for LimitedBody<T> {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        Pin::new(&mut self.body).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

pub(super) fn with_permit(response: Response, permit: impl Send + Unpin + 'static) -> Response {
    response.map(|body| {
        Body::new(LimitedBody {
            body,
            _permit: permit,
        })
    })
}

/// A durable write can finish on the database thread after a client disconnects.
/// Keep its owner alive until the same change is published to the running server.
/// Hold the permit in that task so cancelled clients cannot bypass concurrency limits.
pub(super) async fn command(
    handler: impl Future<Output = Response> + Send + 'static,
    permit: OwnedSemaphorePermit,
) -> Response {
    let task = tokio::spawn(async move { with_permit(handler.await, permit) });
    match task.await {
        Ok(response) => response,
        Err(error) => {
            tracing::error!(%error, "command failed");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tokio::sync::{Semaphore, oneshot};

    use super::*;

    #[test]
    fn permit_follows_the_body_including_cancelled_downloads() {
        let slots = Arc::new(Semaphore::new(1));
        let permit = slots.clone().try_acquire_owned().unwrap();
        let body = with_permit("sample".into_response(), permit).into_body();
        assert_eq!(body.size_hint().exact(), Some(6));
        assert_eq!(slots.available_permits(), 0);
        drop(body);
        assert_eq!(slots.available_permits(), 1);
    }

    #[tokio::test]
    async fn command_completes_after_the_http_request_is_cancelled() {
        let slots = Arc::new(Semaphore::new(1));
        let permit = slots.clone().try_acquire_owned().unwrap();
        let (committed, wait_commit) = oneshot::channel();
        let (resume, wait_resume) = oneshot::channel();
        let (published, wait_publish) = oneshot::channel();
        let operation = async move {
            committed.send(()).unwrap();
            wait_resume.await.unwrap();
            published.send(()).unwrap();
            StatusCode::OK.into_response()
        };
        let request = tokio::spawn(command(operation, permit));
        wait_commit.await.unwrap();
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
        assert_eq!(slots.available_permits(), 0);
        resume.send(()).unwrap();
        wait_publish.await.unwrap();
        assert_eq!(slots.available_permits(), 1);
    }
}
