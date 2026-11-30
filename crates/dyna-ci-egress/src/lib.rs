#![forbid(unsafe_code)]

pub mod addr;
pub mod pacer;
pub mod proxy;

#[cfg(test)]
mod tests;

pub use addr::is_public;
pub use pacer::{BUSY_WINDOW, BURST, HOST_RATE_BYTES_PER_SEC};
pub use proxy::{
    BoxStream, DEFAULT_CLOSE_WAIT, DEFAULT_TUNNELS, DIAL_TIMEOUT, DialError, DialFuture, Dialer,
    Limits, MAX_REQUEST_BYTES, PublicDialer, REQUEST_TIMEOUT, TunnelStream, bind_slot_listeners,
    serve,
};
