use dyna_session_contracts::{SESSION_INBOX, SESSION_TREE};
use nacho_contracts::services;

pub const ID: &str = "dyna.subscriptions";
pub const VERSION: &str = "0.1.0";
pub const SERVICE: &str = "service.dyna_subscriptions";
pub const ROOMS_SERVICE: &str = "service.dyna_rooms";
pub const PROVIDES: [&str; 1] = [SERVICE];
pub const REQUIRES: [&str; 4] = [services::STORAGE, services::TIMER, SESSION_INBOX, SESSION_TREE];

pub const TOPIC_TICK: &str = "dyna.subscriptions.tick";
pub const TOPIC_GITHUB_POLL: &str = "dyna.subscriptions.github_poll";
pub const TOPIC_FIRED: &str = "dyna.subscription.fired";
pub const TOPIC_SESSION_CLOSED: &str = "dyna.session.closed";
pub const TOPIC_ROOM_REPOS_UPDATED: &str = "dyna.room.repos_updated";
pub const TOPIC_GITHUB_CREATED: &str = "dyna.github.created";

pub const TIMER_ID: &str = "dyna.subscriptions.next";
pub const GITHUB_POLL_TIMER_ID: &str = "dyna.subscriptions.github_poll";
pub const GITHUB_POLL_INTERVAL_MS: u64 = 60_000;
pub const MIN_TIMER_DELAY_MS: u64 = 50;
pub const MAX_TIMER_DELAY_MS: u64 = 86_400_000;
pub const MIN_EVERY_MS: i64 = 60_000;

pub const STATE_VALUE_LIMIT_BYTES: usize = 64 * 1024;
pub const FIRE_PAYLOAD_LIMIT_BYTES: usize = 1024 * 1024;
pub const FEED_TEXT_LIMIT_BYTES: usize = 64 * 1024;
pub const FEED_DATA_LIMIT_BYTES: usize = 64 * 1024;
pub const FEED_RATE_LIMIT_PER_MIN: usize = 60;
pub const FEED_RATE_WINDOW_MS: i64 = 60_000;
