//! Native screen locker: `dwm-rs --lock`, spawned by the system popup's
//! Lock action (or by hand). A fullscreen override-redirect window grabs
//! keyboard and pointer, collects a password, and verifies it through PAM
//! (service `dwm-rs`, falling back to `login` when no service file exists
//! and PAM's `other` stack denies). No external locker is involved unless
//! `Config::lock_cmd` names one.
//!
//! Safety properties, mirroring slock: the prompt is only shown after
//! both grabs succeed (a failed grab aborts before mapping), input goes
//! nowhere else while grabbed, and a wrong password costs PAM's failure
//! delay before the next attempt.

use std::time::Duration;

use anyhow::{anyhow, Result};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    ConnectionExt, CreateWindowAux, EventMask, GrabMode, GrabStatus, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::bar::write_pixels;
use crate::config::DEFAULT_CONFIG;
use crate::font::{Canvas, FontSet, TextPlacement};
use crate::menu::{keymap, keysym_to_char};
use crate::present;
use crate::util::clamp_u16;

const XK_ESCAPE: u32 = 0xff1b;
const XK_RETURN: u32 = 0xff0d;
const XK_KP_ENTER: u32 = 0xff8d;
const XK_BACKSPACE: u32 = 0xff08;

const MAX_PASSWORD_CHARS: usize = 128;
const INVALID_COLOR: u32 = 0x00d0_5050;
const GRAB_ATTEMPTS: u32 = 50;

/// PAM services tried in order. `dwm-rs` relies on the standard fallback
/// to `/etc/pam.d/other` when no service file is installed; `login` exists
/// on every distribution and covers systems whose `other` stack denies.
const PAM_SERVICES: [&str; 2] = ["dwm-rs", "login"];

/// Password being typed. Kept in a plain buffer cleared after every
/// attempt; the locker process is short-lived and its memory is not
/// swapped-protected beyond what the kernel already does for PAM clients.
#[derive(Default)]
struct PasswordBuffer(String);

impl PasswordBuffer {
    fn push(&mut self, c: char) {
        if self.0.chars().count() < MAX_PASSWORD_CHARS {
            self.0.push(c);
        }
    }

    fn pop(&mut self) {
        self.0.pop();
    }

    fn clear(&mut self) {
        self.0.clear();
    }

    fn len_chars(&self) -> usize {
        self.0.chars().count()
    }

    fn as_str(&self) -> &str {
        &self.0
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// Current username from `$USER`, falling back to the passwd entry for
/// our uid. Empty when neither works — the caller refuses to lock then,
/// since a locker that can never verify would strand the user.
fn current_username() -> String {
    if let Ok(user) = std::env::var("USER") {
        if !user.is_empty() {
            return user;
        }
    }
    let uid = rustix::process::getuid().as_raw();
    let Ok(passwd) = std::fs::read_to_string("/etc/passwd") else {
        return String::new();
    };
    for line in passwd.lines() {
        let mut fields = line.split(':');
        let (Some(name), Some(uid_field)) = (fields.next(), fields.nth(1)) else {
            continue;
        };
        if uid_field.parse::<u32>() == Ok(uid) {
            return name.to_owned();
        }
    }
    String::new()
}

/// Verify a password through PAM. Each attempt goes through every
/// configured service until one accepts; failures take PAM's own delay,
/// which throttles guessing for free.
fn pam_verify(user: &str, password: &str) -> bool {
    for service in PAM_SERVICES {
        if let Ok(mut client) = pam::Client::with_password(service) {
            client.conversation_mut().set_credentials(user, password);
            if client.authenticate().is_ok() {
                return true;
            }
        }
    }
    false
}

pub fn run() -> Result<()> {
    let user = current_username();
    if user.is_empty() {
        return Err(anyhow!(
            "cannot determine username for PAM verification; refusing to lock"
        ));
    }

    let (conn, screen_num) = RustConnection::connect(None)?;
    let screen = conn
        .setup()
        .roots
        .get(screen_num)
        .cloned()
        .ok_or_else(|| anyhow!("X screen {screen_num} missing from connection setup"))?;
    let root = screen.root;
    let width = u32::from(screen.width_in_pixels);
    let height = u32::from(screen.height_in_pixels);
    let colors = DEFAULT_CONFIG.colors;
    let bg = colors.norm_bg & 0x00ff_ffff;

    // Grab first, prompt second: if another client (e.g. the system popup
    // still releasing its grabs) holds the keyboard, retry briefly. Never
    // show a password prompt without the grabs in place.
    let mut grabbed = false;
    for _ in 0..GRAB_ATTEMPTS {
        let keyboard = conn
            .grab_keyboard(
                false,
                root,
                x11rb::CURRENT_TIME,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|r| r.status == GrabStatus::SUCCESS);
        let pointer = keyboard
            && conn
                .grab_pointer(
                    false,
                    root,
                    EventMask::BUTTON_PRESS | EventMask::BUTTON_MOTION,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                    root,
                    x11rb::NONE,
                    x11rb::CURRENT_TIME,
                )
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some_and(|r| r.status == GrabStatus::SUCCESS);
        if pointer {
            grabbed = true;
            break;
        }
        if keyboard {
            let _ = conn.ungrab_keyboard(x11rb::CURRENT_TIME);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if !grabbed {
        return Err(anyhow!(
            "could not grab keyboard/pointer for the lock screen"
        ));
    }

    let font = FontSet::load_sized(DEFAULT_CONFIG.font, Some(16.0))?;
    let gc = conn.generate_id()?;
    conn.create_gc(gc, root, &x11rb::protocol::xproto::CreateGCAux::new())?;
    let window = conn.generate_id()?;
    conn.create_window(
        screen.root_depth,
        window,
        root,
        0,
        0,
        clamp_u16(width as i64),
        clamp_u16(height as i64),
        0,
        WindowClass::INPUT_OUTPUT,
        x11rb::COPY_FROM_PARENT,
        &CreateWindowAux::new()
            .background_pixel(bg)
            .override_redirect(1)
            .event_mask(EventMask::KEY_PRESS | EventMask::EXPOSURE),
    )?;
    conn.map_window(window)?;
    conn.flush()?;

    let mut map = keymap(&conn)?;
    let mut password = PasswordBuffer::default();
    let mut failed = false;
    let mut image = Some(x11rb::image::Image::allocate_native(
        clamp_u16(width as i64),
        clamp_u16(height as i64),
        screen.root_depth,
        conn.setup(),
    )?);
    let mut pixels = vec![bg; width as usize * height as usize];
    let draw = |conn: &RustConnection,
                image: &mut x11rb::image::Image,
                pixels: &mut Vec<u32>,
                password: &PasswordBuffer,
                failed: bool|
     -> Result<()> {
        FontSet::fill_rect(Canvas::new(pixels, width, height), 0, 0, width, height, bg);
        let line_h = (font.height + 8) as i32;
        let center_y = (height as i32) / 2;
        let draw_line = |pixels: &mut Vec<u32>, dy: i32, text: &str, fg: u32| {
            let tw = font.text_width(text);
            let x = ((width as i32 - tw as i32) / 2).max(0);
            font.draw_text_at(
                Canvas::new(pixels, width, height),
                TextPlacement {
                    x,
                    y: center_y + dy,
                    width: tw + 2,
                    lpad: 0,
                },
                text,
                fg,
            );
        };
        draw_line(pixels, -line_h * 2, "Locked", colors.sel_fg);
        if password.is_empty() {
            draw_line(pixels, -line_h, "Password:", colors.norm_fg);
        } else {
            let dots = "•".repeat(password.len_chars());
            draw_line(pixels, -line_h, &dots, colors.norm_fg);
        }
        if failed {
            draw_line(pixels, line_h, "Invalid password", INVALID_COLOR);
        }
        write_pixels(image, pixels.as_slice());
        present::put_image(conn, window, gc, screen.root_depth, image)
    };
    draw(
        &conn,
        image.as_mut().expect("locker image allocated"),
        &mut pixels,
        &password,
        failed,
    )?;

    loop {
        let event = match conn.wait_for_event() {
            Ok(event) => event,
            Err(_) => continue,
        };
        match event {
            Event::KeyPress(e) => {
                let sym = map.lookup(e.detail, 0).unwrap_or(0);
                match sym {
                    XK_ESCAPE => {
                        password.clear();
                        failed = false;
                    }
                    XK_BACKSPACE => {
                        password.pop();
                    }
                    XK_RETURN | XK_KP_ENTER => {
                        if pam_verify(&user, password.as_str()) {
                            break;
                        }
                        password.clear();
                        failed = true;
                    }
                    _ => {
                        // Character entry must honour Shift/Caps Lock
                        // (uppercase letters, shifted symbols); control
                        // keys above match at level 0.
                        let sym = map
                            .lookup_for_event(e.detail, u16::from(e.state))
                            .unwrap_or(0);
                        if let Some(c) = keysym_to_char(sym) {
                            password.push(c);
                            failed = false;
                        }
                    }
                }
                draw(
                    &conn,
                    image.as_mut().expect("locker image allocated"),
                    &mut pixels,
                    &password,
                    failed,
                )?;
            }
            Event::Expose(_) => {
                draw(
                    &conn,
                    image.as_mut().expect("locker image allocated"),
                    &mut pixels,
                    &password,
                    failed,
                )?;
            }
            Event::MappingNotify(_) => {
                if let Ok(new_map) = keymap(&conn) {
                    map = new_map;
                }
            }
            Event::UnmapNotify(e) if e.window == window => {
                // Nothing may unmap the lock window from under us; if it
                // happens anyway, put it back before touching anything else.
                conn.map_window(window).ok();
                draw(
                    &conn,
                    image.as_mut().expect("locker image allocated"),
                    &mut pixels,
                    &password,
                    failed,
                )?;
            }
            _ => {}
        }
    }

    conn.ungrab_keyboard(x11rb::CURRENT_TIME).ok();
    conn.ungrab_pointer(x11rb::CURRENT_TIME).ok();
    conn.destroy_window(window).ok();
    conn.flush().ok();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_buffer_edits_by_char_and_caps_length() {
        let mut pw = PasswordBuffer::default();
        assert!(pw.is_empty());
        pw.push('a');
        pw.push('é');
        assert_eq!(pw.len_chars(), 2);
        pw.pop();
        assert_eq!(pw.as_str(), "a");
        for _ in 0..(MAX_PASSWORD_CHARS + 10) {
            pw.push('x');
        }
        assert_eq!(pw.len_chars(), MAX_PASSWORD_CHARS);
        pw.clear();
        assert!(pw.is_empty());
    }

    #[test]
    fn username_resolution_finds_someone() {
        assert!(!current_username().is_empty());
    }

    #[test]
    fn pam_rejects_a_wrong_password() {
        // Exercises the real PAM path end to end: an incorrect password
        // must never verify. (A correct-password attempt cannot be tested
        // without knowing one; the failure path also covers the delay.)
        //
        // Opt-in only: every failed attempt counts toward the account's
        // pam_faillock tally on the machine running the test, so running
        // this unguarded on a developer machine can lock the developer
        // out (deny zone is typically 3 strikes). Set
        // DWMR_RUN_PAM_SELFTEST=1 to run it deliberately.
        if std::env::var_os("DWMR_RUN_PAM_SELFTEST").is_none() {
            return;
        }
        let user = current_username();
        if user.is_empty() {
            return;
        }
        assert!(!pam_verify(&user, "dwm-rs-locker-selftest-wrong-password"));
    }
}
