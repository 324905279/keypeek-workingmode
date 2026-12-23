use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;
use std::thread;

pub struct GlobalHotkey {
    config_tx: Sender<String>,
    current: String,
}

impl GlobalHotkey {
    pub fn start(initial: String, toggle_requested: Arc<AtomicBool>) -> Self {
        let (config_tx, config_rx) = mpsc::channel();

        #[cfg(target_os = "windows")]
        thread::spawn(move || windows_hotkey_loop(config_rx, toggle_requested));

        #[cfg(target_os = "linux")]
        thread::spawn(move || {
            if std::env::var_os("WAYLAND_DISPLAY").is_some() {
                return;
            }
            x11_hotkey_loop(config_rx, toggle_requested);
        });

        #[cfg(not(any(target_os = "windows", target_os = "linux")))]
        let _ = (config_rx, toggle_requested);

        let _ = config_tx.send(initial.clone());
        Self {
            config_tx,
            current: initial,
        }
    }

    pub fn update(&mut self, hotkey: &str) {
        if self.current != hotkey {
            self.current = hotkey.to_string();
            if self.config_tx.send(self.current.clone()).is_err() {
                eprintln!("KeyPeek: global hotkey service is not available");
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ParsedHotkey {
    modifiers: u8,
    key: char,
}

fn parse_hotkey(value: &str) -> Result<ParsedHotkey, String> {
    let mut parts = value
        .split('+')
        .map(str::trim)
        .filter(|part| !part.is_empty());
    let mut modifiers = 0;
    let mut key = None;

    for part in &mut parts {
        let normalized = part.to_ascii_lowercase();
        let modifier = match normalized.as_str() {
            "ctrl" | "control" => Some(1),
            "alt" => Some(2),
            "shift" => Some(4),
            "win" | "meta" | "super" => Some(8),
            _ => None,
        };
        if let Some(modifier) = modifier {
            modifiers |= modifier;
        } else if key.is_none() && part.chars().count() == 1 {
            let candidate = part.chars().next().unwrap().to_ascii_uppercase();
            if candidate.is_ascii_alphanumeric() {
                key = Some(candidate);
            } else {
                return Err(format!("Unsupported hotkey key: {part}"));
            }
        } else {
            return Err(format!("Invalid hotkey: {value}"));
        }
    }

    let key = key.ok_or_else(|| "Hotkey must include a key, e.g. Ctrl+Alt+K".to_string())?;
    if modifiers == 0 {
        return Err("Hotkey must include at least one modifier".to_string());
    }

    Ok(ParsedHotkey { modifiers, key })
}

#[cfg(target_os = "windows")]
fn windows_hotkey_loop(config_rx: mpsc::Receiver<String>, toggle_requested: Arc<AtomicBool>) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        RegisterHotKey, UnregisterHotKey, MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN,
    };
    use windows::Win32::UI::WindowsAndMessaging::{PeekMessageW, MSG, PM_REMOVE, WM_HOTKEY};

    const HOTKEY_ID: i32 = 0x4B50;
    let mut current: Option<(u32, u32)> = None;
    let mut message = MSG::default();

    loop {
        while let Ok(value) = config_rx.try_recv() {
            if current.is_some() {
                unsafe {
                    let _ = UnregisterHotKey(None, HOTKEY_ID);
                }
                current = None;
            }

            match parse_hotkey(&value).and_then(|hotkey| {
                let key = windows_virtual_key(hotkey.key)?;
                let modifiers = windows_modifiers(hotkey.modifiers);
                let registered = unsafe { RegisterHotKey(None, HOTKEY_ID, modifiers, key) };
                if registered.is_ok() {
                    current = Some((modifiers.0, key));
                    Ok(())
                } else {
                    Err(format!(
                        "Could not register global hotkey {value}: {registered:?}"
                    ))
                }
            }) {
                Ok(()) => {}
                Err(error) => eprintln!("KeyPeek: {error}"),
            }
        }

        while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
            if message.message == WM_HOTKEY {
                toggle_requested.fetch_xor(true, Ordering::Relaxed);
            }
        }

        thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[cfg(target_os = "windows")]
fn windows_virtual_key(key: char) -> Result<u32, String> {
    if key.is_ascii_alphanumeric() {
        Ok(key as u32)
    } else {
        Err(format!("Unsupported Windows hotkey key: {key}"))
    }
}

#[cfg(target_os = "windows")]
fn windows_modifiers(
    modifiers: u8,
) -> windows::Win32::UI::Input::KeyboardAndMouse::HOT_KEY_MODIFIERS {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN,
    };
    let mut flags = HOT_KEY_MODIFIERS(0);
    if modifiers & 1 != 0 {
        flags |= MOD_CONTROL;
    }
    if modifiers & 2 != 0 {
        flags |= MOD_ALT;
    }
    if modifiers & 4 != 0 {
        flags |= MOD_SHIFT;
    }
    if modifiers & 8 != 0 {
        flags |= MOD_WIN;
    }
    flags
}

#[cfg(target_os = "linux")]
fn x11_hotkey_loop(config_rx: mpsc::Receiver<String>, toggle_requested: Arc<AtomicBool>) {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{ConnectionExt, GrabMode, ModMask};
    use x11rb::protocol::Event;

    let Ok((conn, screen_num)) = x11rb::connect(None) else {
        eprintln!("KeyPeek: could not connect to X11 for global hotkey");
        return;
    };
    let Some(screen) = conn.setup().roots.get(screen_num) else {
        eprintln!("KeyPeek: X11 screen is unavailable for global hotkey");
        return;
    };
    let root = screen.root;
    let setup = conn.setup();
    let count = setup
        .max_keycode
        .saturating_sub(setup.min_keycode)
        .saturating_add(1);
    let Ok(mapping) = conn.get_keyboard_mapping(setup.min_keycode, count) else {
        eprintln!("KeyPeek: could not read X11 keyboard map for global hotkey");
        return;
    };
    let Ok(mapping) = mapping.reply() else {
        eprintln!("KeyPeek: could not read X11 keyboard map for global hotkey");
        return;
    };

    let mut current: Option<(u8, u16)> = None;
    loop {
        while let Ok(value) = config_rx.try_recv() {
            if let Some((keycode, modifiers)) = current.take() {
                for lock in [
                    0,
                    u16::from(ModMask::LOCK),
                    u16::from(ModMask::M2),
                    u16::from(ModMask::LOCK) | u16::from(ModMask::M2),
                ] {
                    let _ = conn.ungrab_key(keycode, root, ModMask::from(modifiers | lock));
                }
                let _ = conn.flush();
            }

            match parse_hotkey(&value).and_then(|hotkey| {
                let symbol = hotkey.key.to_ascii_lowercase() as u32;
                let Some(index) = mapping
                    .keysyms
                    .iter()
                    .position(|candidate| *candidate == symbol)
                else {
                    return Err(format!(
                        "Key {0} is not available in the X11 keyboard map",
                        hotkey.key
                    ));
                };
                let per_keycode = mapping.keysyms_per_keycode as usize;
                if per_keycode == 0 {
                    return Err("Invalid X11 keyboard map".to_string());
                }
                let offset = u8::try_from(index / per_keycode)
                    .map_err(|_| "Invalid X11 keycode mapping".to_string())?;
                let keycode = setup
                    .min_keycode
                    .checked_add(offset)
                    .ok_or_else(|| "Invalid X11 keycode mapping".to_string())?;
                let modifiers = (if hotkey.modifiers & 1 != 0 {
                    u16::from(ModMask::CONTROL)
                } else {
                    0
                }) | (if hotkey.modifiers & 2 != 0 {
                    u16::from(ModMask::M1)
                } else {
                    0
                }) | (if hotkey.modifiers & 4 != 0 {
                    u16::from(ModMask::SHIFT)
                } else {
                    0
                }) | (if hotkey.modifiers & 8 != 0 {
                    u16::from(ModMask::M4)
                } else {
                    0
                });
                for lock in [
                    0,
                    u16::from(ModMask::LOCK),
                    u16::from(ModMask::M2),
                    u16::from(ModMask::LOCK) | u16::from(ModMask::M2),
                ] {
                    conn.grab_key(
                        false,
                        root,
                        ModMask::from(modifiers | lock),
                        keycode,
                        GrabMode::ASYNC,
                        GrabMode::ASYNC,
                    )
                    .map_err(|error| error.to_string())?
                    .check()
                    .map_err(|error| error.to_string())?;
                }
                conn.flush().map_err(|error| error.to_string())?;
                current = Some((keycode, modifiers));
                Ok(())
            }) {
                Ok(()) => {}
                Err(error) => eprintln!("KeyPeek: could not register global hotkey: {error}"),
            }
        }

        match conn.poll_for_event() {
            Ok(Some(Event::KeyPress(event))) => {
                if let Some((keycode, _)) = current {
                    if event.detail == keycode {
                        toggle_requested.fetch_xor(true, Ordering::Relaxed);
                    }
                }
            }
            Ok(Some(_)) => {}
            Ok(None) => thread::sleep(std::time::Duration::from_millis(20)),
            Err(error) => {
                eprintln!("KeyPeek: X11 global hotkey listener stopped: {error}");
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::parse_hotkey;

    #[test]
    fn parses_default_working_mode_hotkey() {
        assert_eq!(
            parse_hotkey("Ctrl+Alt+K").unwrap(),
            super::ParsedHotkey {
                modifiers: 3,
                key: 'K'
            }
        );
    }

    #[test]
    fn rejects_hotkeys_without_modifiers_or_key() {
        assert!(parse_hotkey("K").is_err());
        assert!(parse_hotkey("Ctrl+Alt").is_err());
    }
}
