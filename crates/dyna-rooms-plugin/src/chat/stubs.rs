use std::future::Future;
use std::pin::Pin;

use serde_json::Value;

use crate::host::{Host, HostError, HostFuture};

struct Join2<A: Future, B: Future> {
    a: Option<Pin<Box<A>>>,
    b: Option<Pin<Box<B>>>,
    out_a: Option<A::Output>,
    out_b: Option<B::Output>,
}

impl<A: Future, B: Future> Unpin for Join2<A, B> {}

impl<A: Future, B: Future> Future for Join2<A, B> {
    type Output = (A::Output, B::Output);

    fn poll(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        if let Some(fut) = self.a.as_mut()
            && let std::task::Poll::Ready(val) = fut.as_mut().poll(cx)
        {
            self.out_a = Some(val);
            self.a = None;
        }
        if let Some(fut) = self.b.as_mut()
            && let std::task::Poll::Ready(val) = fut.as_mut().poll(cx)
        {
            self.out_b = Some(val);
            self.b = None;
        }
        if self.out_a.is_some()
            && self.out_b.is_some()
            && let (Some(a), Some(b)) = (self.out_a.take(), self.out_b.take())
        {
            return std::task::Poll::Ready((a, b));
        }
        std::task::Poll::Pending
    }
}

pub(crate) async fn join2<A: Future, B: Future>(a: A, b: B) -> (A::Output, B::Output) {
    Join2 {
        a: Some(Box::pin(a)),
        b: Some(Box::pin(b)),
        out_a: None,
        out_b: None,
    }
    .await
}

pub(crate) trait CallBytes {
    fn call_bytes<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Vec<u8>,
    ) -> HostFuture<'a, Result<Vec<u8>, HostError>>;
}

impl<H: Host + ?Sized> CallBytes for H {
    fn call_bytes<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Vec<u8>,
    ) -> HostFuture<'a, Result<Vec<u8>, HostError>> {
        Box::pin(async move {
            let input: Value = serde_json::from_slice(&input)
                .map_err(|error| HostError::new("deserialize", error.to_string()))?;
            let output = self.call(service, method, input).await?;
            serde_json::to_vec(&output)
                .map_err(|error| HostError::new("serialize", error.to_string()))
        })
    }
}

pub(crate) mod state {
    use crate::host::{Host, HostError};

    #[derive(Default)]
    pub(crate) struct StudioState {
        pub selected_session_id: Option<String>,
    }

    pub(crate) async fn load<H: Host>(_host: &H) -> Result<StudioState, HostError> {
        Ok(StudioState::default())
    }
}

pub(crate) mod runtime {
    use crate::host::HostError;

    pub(crate) fn unavailable(error: &HostError) -> bool {
        error.code == "unknown"
            || error.code == "service_not_found"
            || error.message.contains("not found")
    }
}
