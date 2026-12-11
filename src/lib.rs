//! A safe, pure-Rust port of the `kafudz/dwm-rs` window manager.
//!
//! The X11 protocol layer is provided by `x11rb`; this crate contains no
//! `unsafe` code at all. Window-manager policy (tags, layouts, focus) is kept
//! separate from protocol plumbing so it can be unit tested without a display.
//!
//! The systray, text rendering, multi-monitor, mouse, rules and
//! refresh-rate pacing areas are compiled in unconditionally; behaviour
//! is tuned at compile time in `config`, not via Cargo features.

#![deny(unsafe_code)]
#![allow(clippy::too_many_arguments)]

pub mod atom;
pub mod bar;
pub mod bluetooth;
pub mod calendar;
pub mod children;
pub mod client;
pub mod clock;
pub mod compositor;
pub mod config;
pub mod event;
pub mod font;
pub mod keys;
pub mod layout;
pub mod menu;
pub mod modules;
pub mod monitor;
pub mod network;
pub mod power;
pub mod present;
pub mod rules;
pub mod systray;
pub mod util;
pub mod wm;
