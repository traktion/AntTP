use std::pin::Pin;
use std::task::{Context, Poll};
use tokio_util::sync::CancellationToken;
use tonic::body::BoxBody;
use tonic::codegen::http::{Request, Response};
use tonic::codegen::Service;
use tonic::Status;
use tower_layer::Layer;

/// Ends the calls that are still running once `cut_off` is cancelled. Dropping the server would not,
/// as each connection runs in a task of its own.
#[derive(Clone)]
pub struct CutOffLayer {
    pub cut_off: CancellationToken,
}

impl<S> Layer<S> for CutOffLayer {
    type Service = CutOff<S>;

    fn layer(&self, inner: S) -> Self::Service {
        CutOff { inner, cut_off: self.cut_off.clone() }
    }
}

#[derive(Clone)]
pub struct CutOff<S> {
    inner: S,
    cut_off: CancellationToken,
}

impl<S> Service<Request<BoxBody>> for CutOff<S>
where
    S: Service<Request<BoxBody>, Response = Response<BoxBody>>,
    S::Future: Send + 'static,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: Request<BoxBody>) -> Self::Future {
        let cut_off = self.cut_off.clone();
        let call = self.inner.call(request);
        Box::pin(async move {
            cut_off.run_until_cancelled(call).await
                .unwrap_or_else(|| Ok(Status::unavailable("AntTP has stopped").into_http()))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Never answers.
    struct Stalled;

    impl Service<Request<BoxBody>> for Stalled {
        type Response = Response<BoxBody>;
        type Error = std::convert::Infallible;
        type Future = std::future::Pending<Result<Self::Response, Self::Error>>;
        fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> { Poll::Ready(Ok(())) }
        fn call(&mut self, _: Request<BoxBody>) -> Self::Future { std::future::pending() }
    }

    #[tokio::test]
    async fn test_running_call_ends_when_cut_off() {
        let cut_off = CancellationToken::new();
        let call = CutOffLayer { cut_off: cut_off.clone() }.layer(Stalled).call(Request::new(tonic::body::empty_body()));
        cut_off.cancel();
        let response = call.await.unwrap();
        assert_eq!(response.headers()["grpc-status"], (tonic::Code::Unavailable as i32).to_string().as_str());
    }
}
