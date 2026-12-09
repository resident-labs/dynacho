use std::future::Future;
use std::time::Duration;

use nacho_contracts::services;
use nacho_contracts::storage::{KvGetReq, KvGetRes};
use nacho_kernel::{Context, Payload};
use tokio::time::{Instant, Interval, MissedTickBehavior, interval_at};

use crate::stream_draft::StreamDraft;

const CANCEL_NS: &str = "loop_cancel";
const CANCEL_CHECK_INTERVAL: Duration = Duration::from_millis(200);

pub(crate) struct StopWatch<'a> {
    target: Option<(Context, &'a str)>,
    timer: Interval,
}

impl<'a> StopWatch<'a> {
    pub(crate) fn new(target: Option<(Context, &'a str)>) -> Self {
        let mut timer = interval_at(
            Instant::now() + CANCEL_CHECK_INTERVAL,
            CANCEL_CHECK_INTERVAL,
        );
        timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
        Self { target, timer }
    }

    pub(crate) async fn requested(&self) -> bool {
        match &self.target {
            Some((ctx, session_id)) => stop_requested(ctx, session_id).await,
            None => false,
        }
    }

    pub(crate) async fn wait<F: Future>(
        &mut self,
        io: F,
        draft: &mut StreamDraft,
    ) -> Option<F::Output> {
        tokio::pin!(io);
        loop {
            tokio::select! {
                biased;
                _ = self.timer.tick(), if self.target.is_some() => {
                    if let Some((ctx, session_id)) = &self.target
                        && stop_requested(ctx, session_id).await
                    {
                        return None;
                    }
                    draft.tick().await;
                }
                ready = &mut io => return Some(ready),
            }
        }
    }
}

async fn stop_requested(ctx: &Context, session_id: &str) -> bool {
    let req = KvGetReq {
        namespace: CANCEL_NS.to_owned(),
        key: session_id.to_owned(),
    };
    let Ok(payload) = Payload::json(&req) else {
        return false;
    };
    let Ok(out) = ctx.call_service(services::STORAGE, "kv_get", payload).await else {
        return false;
    };
    out.parse_json::<KvGetRes>()
        .is_ok_and(|res| res.value.is_some())
}
