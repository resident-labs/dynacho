use crate::types::{Delivery, DeliveryState};

pub const INPUT_BATCH_WINDOW_MS: i64 = 60_000;

pub fn batch_deadline_ms(
    last_turn_ended_ms: i64,
    last_turn_ended_seq: u64,
    now_ms: i64,
    deliveries: &[Delivery],
) -> Option<i64> {
    if last_turn_ended_ms <= 0 {
        return None;
    }
    let deadline = last_turn_ended_ms.saturating_add(INPUT_BATCH_WINDOW_MS);
    if now_ms >= deadline {
        return None;
    }
    let mut has_pending_wake = false;
    for d in deliveries {
        if d.state != DeliveryState::Pending || !d.wake {
            continue;
        }
        if d.is_immediate() || d.seq <= last_turn_ended_seq {
            return None;
        }
        has_pending_wake = true;
    }
    has_pending_wake.then_some(deadline)
}
