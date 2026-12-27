use std::path::PathBuf;

pub use gettextrs::gettext;

const DOMAIN: &str = "crabplay-gnome";

/// Finds the translations installed beside the program
/// (`<prefix>/bin`, `<prefix>/share/locale`).
pub fn init() {
    let locales = std::env::current_exe()
        .ok()
        .and_then(|exe| Some(exe.parent()?.parent()?.join("share/locale")))
        .unwrap_or_else(|| PathBuf::from("/usr/share/locale"));
    // Without translations the texts stay English.
    let _ = gettextrs::bindtextdomain(DOMAIN, locales);
    let _ = gettextrs::bind_textdomain_codeset(DOMAIN, "UTF-8");
    let _ = gettextrs::textdomain(DOMAIN);
}

/// The translation of `template` with `value` for its `{}`.
pub fn gettext_with(template: &str, value: &str) -> String {
    gettext(template).replacen("{}", value, 1)
}

/// The translation for `n`, with that for its `{}`.
pub fn ngettext_with(one: &str, several: &str, n: u32) -> String {
    gettextrs::ngettext(one, several, n).replacen("{}", &n.to_string(), 1)
}
