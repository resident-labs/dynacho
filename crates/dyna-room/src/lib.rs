#![forbid(unsafe_code)]

pub mod address;
pub mod checkin;
pub mod deliver;
pub mod render;
pub mod route;
pub mod settle;
pub mod tools;
pub mod tree;
pub mod types;
pub mod waiting;

#[cfg(test)]
mod parity_checkin_tests;
#[cfg(test)]
mod parity_room_tests;
#[cfg(test)]
mod parity_settle_tests;
#[cfg(test)]
mod tests;
