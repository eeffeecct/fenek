//! Interface language: English, or Russian if it is among the languages of Windows.
//!
//! The page translates itself (`web/lang.js`); only the system dialogs and startup errors need this module.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, Ordering};

const AS_IN_SYSTEM: u8 = 0;
const ENGLISH: u8 = 1;
const RUSSIAN: u8 = 2;
/// What the person picked in the settings.
static CHOSEN: AtomicU8 = AtomicU8::new(AS_IN_SYSTEM);

/// "ru" if Windows is displayed in Russian or has a Russian keyboard, otherwise "en".
pub fn system() -> &'static str {
    static LANG: OnceLock<&'static str> = OnceLock::new();
    LANG.get_or_init(|| if system_has_russian() { "ru" } else { "en" })
}

/// Remembers the language of the page.
pub fn choose(code: &str) {
    CHOSEN.store(if code == "ru" { RUSSIAN } else { ENGLISH }, Ordering::Relaxed);
}

/// Language of the interface: "en" or "ru".
pub fn current() -> &'static str {
    match CHOSEN.load(Ordering::Relaxed) {
        RUSSIAN => "ru",
        AS_IN_SYSTEM => system(),
        _ => "en",
    }
}

/// Picks one of two texts.
pub fn tr(en: &'static str, ru: &'static str) -> &'static str {
    if current() == "ru" { ru } else { en }
}

#[cfg(windows)]
fn system_has_russian() -> bool {
    use windows_sys::Win32::Globalization::GetUserDefaultUILanguage;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetKeyboardLayoutList;

    /// The low ten bits of a language identifier are the language without the country.
    const LANG_RUSSIAN: usize = 0x19;
    let is_russian = |id: usize| id & 0x3FF == LANG_RUSSIAN;

    let mut layouts = [std::ptr::null_mut(); 32];
    // SAFETY: the buffer and its length match, the second function takes no arguments.
    let (n, ui) = unsafe { (GetKeyboardLayoutList(layouts.len() as i32, layouts.as_mut_ptr()), GetUserDefaultUILanguage()) };
    is_russian(ui as usize) || layouts.iter().take(n.max(0) as usize).any(|&l| is_russian(l as usize))
}

#[cfg(not(windows))]
fn system_has_russian() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_win_over_system() {
        choose("ru");
        assert_eq!(tr("Text", "Текст"), "Текст");
        choose("en");
        assert_eq!(tr("Text", "Текст"), "Text");
        CHOSEN.store(AS_IN_SYSTEM, Ordering::Relaxed);
        assert_eq!(tr("en", "ru"), system());
    }

    /// Every text the page asks to translate must be in the dictionary.
    #[test]
    fn page_texts_are_translated() {
        let dictionary = include_str!("../web/lang.js");
        for page in [
            include_str!("../web/app.js"),
            include_str!("../web/mic.js"),
            include_str!("../web/notes.js"),
            include_str!("../web/player.js"),
            include_str!("../web/sidebar.js"),
            include_str!("../web/transcript.js"),
            include_str!("../web/ui.js"),
            include_str!("../web/util.js"),
        ] {
            for (at, _) in page.match_indices("t('") {
                if page[..at].ends_with(|c: char| c.is_alphanumeric() || c == '_' || c == '$' || c == '.') {
                    continue;
                }
                let key = page[at + 3..].split('\'').next().unwrap();
                assert!(dictionary.contains(&format!("  '{key}': '")), "no translation for {key:?}");
            }
        }
    }
}
