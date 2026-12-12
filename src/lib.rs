//! dwm-rs is a dynamic window manager for X11 written in safe Rust.
//!
//! The X11 protocol layer is provided by `x11rb`; this crate contains no
//! `unsafe` code at all. Window-manager policy (tags, layouts, focus) is kept
//! separate from protocol plumbing so it can be unit tested without a display.
//!
//! Behaviour is tuned at compile time in `config` (`src/config.rs`):
//! keybindings, colours, fonts, rules and layouts all live there.

#![deny(unsafe_code)]
#![allow(clippy::too_many_arguments)]
// Narrowing casts audited with clippy::cast_possible_truncation: u16/i16
// targets go through util::clamp_u16/clamp_i16; the remaining casts
// (usize/u64/float → int) operate on lengths and coordinates bounded by
// construction (X11 u16 geometry fields, clamped layout math, const
// lengths), so they cannot truncate in practice.
#![allow(clippy::cast_possible_truncation)]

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
