//! Languages of speech and the models that know them.
//!
//! Russian and English live in one model, and it is always loaded. The other languages have models of their own,
//! about 35 MB each; such a model is unpacked (and, if needed, downloaded) when its language is picked for the first time.

use std::path::Path;

use crate::platform;

/// The model that is always loaded.
pub const MAIN_MODEL: &str = "en-ru-uk";
/// Languages told apart automatically.
pub const AUTO: [&str; 2] = ["ru", "en"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Language {
    /// BCP 47 code: the interface gets the name of the language from it.
    pub code: &'static str,
    /// Name of the model file without the extension.
    pub model: &'static str,
    /// The code inside the model.
    own: &'static str,
}

const fn l(model: &'static str, code: &'static str) -> Language {
    Language { code, model, own: code }
}

const fn named(model: &'static str, code: &'static str, own: &'static str) -> Language {
    Language { code, model, own }
}

pub const ALL: &[Language] = &[
    l(MAIN_MODEL, "ru"), l(MAIN_MODEL, "en"), l(MAIN_MODEL, "uk"),
    l("am", "am"),
    l("ar", "ar"),
    l("be", "be"),
    l("bg-sr-hr-bs-sl-mk", "bg"), l("bg-sr-hr-bs-sl-mk", "sr"), named("bg-sr-hr-bs-sl-mk", "sr-Latn", "sr_latn"),
    l("bg-sr-hr-bs-sl-mk", "hr"), l("bg-sr-hr-bs-sl-mk", "bs"), l("bg-sr-hr-bs-sl-mk", "sl"), l("bg-sr-hr-bs-sl-mk", "mk"),
    l("bn", "bn"),
    l("el", "el"),
    l("en-es-it-pt", "es"), l("en-es-it-pt", "it"), l("en-es-it-pt", "pt"),
    l("en-km", "km"),
    l("fa", "fa"),
    l("fr-de", "fr"), l("fr-de", "de"),
    l("gu-bn-pa-si-or-as", "gu"), l("gu-bn-pa-si-or-as", "pa"), l("gu-bn-pa-si-or-as", "si"),
    l("gu-bn-pa-si-or-as", "or"), l("gu-bn-pa-si-or-as", "as"),
    l("he", "he"),
    l("hi-mr-ur", "hi"), l("hi-mr-ur", "mr"), l("hi-mr-ur", "ur"),
    l("hu-fi-et", "hu"), l("hu-fi-et", "fi"), l("hu-fi-et", "et"),
    l("id-ms", "id"), l("id-ms", "ms"),
    l("ja", "ja"),
    l("ka-hy", "ka"), l("ka-hy", "hy"),
    l("kk-ky", "kk"), l("kk-ky", "ky"),
    l("ko", "ko"),
    named("ku", "kmr", "ku-Kurmanji"), named("ku", "ckb", "ku-Sorani"),
    l("lt-lv", "lt"), l("lt-lv", "lv"),
    l("mn", "mn"),
    l("my", "my"),
    l("nl-sv-no-da-is-af", "nl"), l("nl-sv-no-da-is-af", "sv"), named("nl-sv-no-da-is-af", "nb", "no-Bokmål"),
    named("nl-sv-no-da-is-af", "nn", "no-Nynorsk"), l("nl-sv-no-da-is-af", "da"), l("nl-sv-no-da-is-af", "is"), l("nl-sv-no-da-is-af", "af"),
    l("pl-cs-sk", "pl"), l("pl-cs-sk", "cs"), l("pl-cs-sk", "sk"),
    l("ro-sq", "ro"), l("ro-sq", "sq"),
    l("ta-te-kn-ml", "ta"), l("ta-te-kn-ml", "te"), l("ta-te-kn-ml", "kn"), l("ta-te-kn-ml", "ml"),
    l("tg", "tg"),
    l("th-lo", "th"), l("th-lo", "lo"),
    l("tk", "tk"),
    l("tr-az", "tr"), l("tr-az", "az"),
    l("tt-ba", "tt"), l("tt-ba", "ba"),
    named("uz", "uz", "uz-Latn"), l("uz", "uz-Cyrl"),
    l("vi", "vi"),
    l("yue", "yue"),
    l("zh", "zh-Hans"), l("zh", "zh-Hant"),
];

pub fn find(code: &str) -> Option<&'static Language> {
    ALL.iter().find(|l| l.code.eq_ignore_ascii_case(code))
}

/// The code by which the model itself calls the language.
pub fn own_code(code: &str) -> &str {
    find(code).map_or(code, |l| l.own)
}

fn is_ready(models_dir: &Path, model: &str) -> bool {
    models_dir.join(format!("{model}.tzf")).is_file() || models_dir.join(format!("{model}.tzf.gz")).is_file()
}

/// The list for the interface: codes and whether the model is already on this computer.
pub fn to_json(models_dir: &Path) -> String {
    let items: Vec<String> = ALL
        .iter()
        .map(|l| format!("{{\"code\":\"{}\",\"ready\":{}}}", l.code, is_ready(models_dir, l.model)))
        .collect();
    format!("{{\"items\":[{}]}}", items.join(","))
}

/// Makes sure the file of a model is in place. The work is done by `prepare.ps1`, the same script that
/// prepares the program for the first run.
pub fn prepare_model(models_dir: &Path, model: &str) -> Result<(), String> {
    let file = models_dir.join(format!("{model}.tzf"));
    if file.is_file() {
        return Ok(());
    }
    let failed = |why: &str| format!("Could not get the model for this language: {why}");
    let script = models_dir.ancestors().nth(2).map(|root| root.join("prepare.ps1")).filter(|p| p.is_file());
    let Some(script) = script else {
        return Err(failed(&file.to_string_lossy()));
    };
    let out = platform::command("powershell")
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(script)
        .args(["-Language", model])
        .output()
        .map_err(|e| failed(&e.to_string()))?;
    if file.is_file() {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&out.stderr);
    Err(failed(said.lines().find(|l| !l.trim().is_empty()).unwrap_or("prepare.ps1").trim()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn languages_are_unique_and_known_by_their_codes() {
        for (i, l) in ALL.iter().enumerate() {
            assert!(ALL[..i].iter().all(|o| o.code != l.code), "{} is listed twice", l.code);
        }
        assert_eq!(find("DE").map(|l| (l.code, l.model)), Some(("de", "fr-de")));
        assert_eq!(own_code("nb"), "no-Bokmål");
        assert_eq!(own_code("ru"), "ru");
        assert!(find("xx").is_none());
        assert!(AUTO.iter().all(|c| find(c).is_some_and(|l| l.model == MAIN_MODEL)));
    }

    #[test]
    fn missing_model_is_a_clear_error() {
        let e = prepare_model(Path::new("no-such-folder"), "fr-de").unwrap_err();
        assert!(e.starts_with("Could not get the model for this language: "), "{e}");
    }
}
