#![deny(unsafe_code)]
#![allow(clippy::too_many_arguments)]
#![allow(clippy::type_complexity)]

pub mod atoms;
pub mod bar;
pub mod client;
pub mod config;
pub mod event;
pub mod keys;
pub mod layout;
pub mod monitor;
pub mod rules;
pub mod util;
pub mod wm;

#[cfg(feature = "systray")]
#[allow(unsafe_code)]
pub mod systray;b mod systray;