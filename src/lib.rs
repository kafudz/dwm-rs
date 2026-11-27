//! A safe, pure-Rust port of the `kafudz/dwm` window manager.
//!
//! The X11 protocol layer is provided by `x11rb`; this crate contains no
//! `unsafe` code at all. Window-manager policy (tags, layouts, focus) is kept
//! separate from protocol plumbing so it can be unit tested without a display.

#![deny(unsafe_code)]
#![allow(clippy::too_many_arguments)]

pub mod atom;
pub mod bar;
pub mod calendar;
pub mod client;
pub mod clock;
pub mod config;
pub mod event;
pub mod font;
pub mod keys;
pub mod layout;
pub mod menu;
pub mod monitor;
pub mod network;
pub mod rules;
// `wm.rs` reserves bar space through these helpers; omitting the module is a
// hard compile error, not a silent feature loss.
pub mod status_panel;
pub mod systray;
pub mod util;
pub mod wm;