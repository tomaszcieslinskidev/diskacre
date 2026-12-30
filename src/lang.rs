//! Languages of the interface.
//!
//! The code holds the English text and uses it as the key. Every other language
//! is a file in `src/lang` with lines `English = translation`. A part after `#`
//! in a key only tells apart words that English does not. `{0}` marks a value
//! and `|` separates plural forms.
use std::collections::HashMap;
use std::fmt::{Display, Write as _};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lang {
    English,
    Polish,
    French,
    German,
    Italian,
    Russian,
    Chinese,
}

/// Every language with its code and its own name.
pub const LANGUAGES: [(Lang, &str, &str); 7] = [
    (Lang::English, "en", "English"),
    (Lang::French, "fr", "Français"),
    (Lang::German, "de", "Deutsch"),
    (Lang::Italian, "it", "Italiano"),
    (Lang::Polish, "pl", "Polski"),
    (Lang::Russian, "ru", "Русский"),
    (Lang::Chinese, "zh-CN", "简体中文"),
];

// Tests check the Polish texts, which came first.
static CURRENT: AtomicU8 = AtomicU8::new(if cfg!(test) {
    Lang::Polish as u8
} else {
    Lang::English as u8
});

type Texts = HashMap<&'static str, &'static str>;

impl Lang {
    pub fn code(self) -> &'static str {
        let known = LANGUAGES.iter().find(|(lang, ..)| *lang == self);
        known.map_or("en", |(_, code, _)| code)
    }

    /// Finds a translation for a code such as `de-AT`. Traditional Chinese has
    /// none, and the simplified script would not do for its readers.
    pub fn from_code(code: &str) -> Option<Self> {
        let code = code.to_ascii_lowercase();
        let mut parts = code.split(['-', '_']);
        let language = parts.next()?;
        if language == "zh" && parts.any(|p| matches!(p, "hant" | "tw" | "hk" | "mo")) {
            return None;
        }
        LANGUAGES
            .iter()
            .find(|(_, known, _)| known.split('-').next() == Some(language))
            .map(|(lang, ..)| *lang)
    }

    /// First language preferred in Windows that has a translation.
    pub fn system() -> Self {
        crate::windows::preferred_languages()
            .iter()
            .find_map(|code| Self::from_code(code))
            .unwrap_or(Self::English)
    }

    fn texts(self) -> Option<&'static Texts> {
        static TEXTS: [OnceLock<Texts>; 7] = [const { OnceLock::new() }; 7];
        let source = match self {
            Self::English => return None,
            Self::Polish => include_str!("lang/pl.txt"),
            Self::French => include_str!("lang/fr.txt"),
            Self::German => include_str!("lang/de.txt"),
            Self::Italian => include_str!("lang/it.txt"),
            Self::Russian => include_str!("lang/ru.txt"),
            Self::Chinese => include_str!("lang/zh.txt"),
        };
        Some(TEXTS[self as usize].get_or_init(|| {
            source
                .lines()
                .filter_map(|line| line.split_once(" = "))
                .collect()
        }))
    }

    fn get(self, key: &'static str) -> &'static str {
        let translated = self.texts().and_then(|texts| texts.get(key).copied());
        translated.unwrap_or_else(|| key.split_once('#').map_or(key, |(text, _)| text))
    }

    /// Picks the form of a noun that follows `count`.
    fn plural(self, forms: &'static str, count: u64) -> &'static str {
        let form = match self {
            Self::Chinese => 0,
            Self::French => usize::from(count > 1),
            Self::Polish if count == 1 => 0,
            Self::Russian if count % 10 == 1 && count % 100 != 11 => 0,
            Self::Polish | Self::Russian => {
                let few = (2..=4).contains(&(count % 10)) && !(12..=14).contains(&(count % 100));
                if few { 1 } else { 2 }
            }
            _ => usize::from(count != 1),
        };
        forms.split('|').nth(form).unwrap_or(forms)
    }
}

pub fn current() -> Lang {
    let index = CURRENT.load(Ordering::Relaxed);
    let known = LANGUAGES.iter().find(|(lang, ..)| *lang as u8 == index);
    known.map_or(Lang::English, |(lang, ..)| *lang)
}

pub fn set(lang: Lang) {
    CURRENT.store(lang as u8, Ordering::Relaxed);
}

/// Text for a key kept in a table. Elsewhere use `tr!`.
pub fn get(key: &'static str) -> &'static str {
    current().get(key)
}

pub fn plural(key: &'static str, count: u64) -> &'static str {
    let lang = current();
    lang.plural(lang.get(key), count)
}

/// Puts the values in the places marked `{0}`, `{1}` and so on.
pub fn fill(text: &str, values: &[&dyn Display]) -> String {
    let mut out = String::with_capacity(text.len() + 16 * values.len());
    let mut rest = text;
    while let Some(at) = rest.find('{') {
        out.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        let mark = rest
            .split_once('}')
            .and_then(|(index, tail)| Some((values.get(index.parse::<usize>().ok()?)?, tail)));
        if let Some((value, tail)) = mark {
            let _ = write!(out, "{value}");
            rest = tail;
        } else {
            out.push('{');
        }
    }
    out.push_str(rest);
    out
}

/// Replaces the point of a formatted number with the local decimal mark.
pub fn decimal(number: String) -> String {
    match current() {
        Lang::English | Lang::Chinese => number,
        _ => number.replace('.', ","),
    }
}

/// Mark between groups of three digits. The space does not break lines.
pub fn thousands() -> char {
    match current() {
        Lang::English | Lang::Chinese => ',',
        Lang::German | Lang::Italian => '.',
        Lang::Polish if cfg!(test) => ' ',
        Lang::Polish | Lang::French | Lang::Russian => '\u{a0}',
    }
}

/// Label used inside a sentence. German keeps capital letters in nouns.
pub fn inside_sentence(label: &str) -> String {
    match current() {
        Lang::German => label.to_owned(),
        _ => label.to_lowercase(),
    }
}

/// Names of keys as they are printed on local keyboards.
pub fn keys(hint: &str) -> String {
    let names: &[(&str, &str)] = match current() {
        Lang::German => &[
            ("Ctrl", "Strg"),
            ("Shift", "Umschalt"),
            ("Delete", "Entf"),
            ("Backspace", "Rücktaste"),
            ("Enter", "Eingabe"),
            ("PgUp PgDn Home End", "Bild↑ Bild↓ Pos1 Ende"),
        ],
        Lang::French => &[
            ("Shift", "Maj"),
            ("Delete", "Suppr"),
            ("Backspace", "Retour arrière"),
            ("Enter", "Entrée"),
            ("PgUp PgDn Home End", "Pg.préc Pg.suiv Début Fin"),
        ],
        Lang::Italian => &[
            ("Shift", "Maiusc"),
            ("Delete", "Canc"),
            ("Enter", "Invio"),
            ("PgUp PgDn Home End", "Pag↑ Pag↓ Inizio Fine"),
        ],
        _ => &[],
    };
    let mut hint = hint.to_owned();
    for (from, to) in names {
        hint = hint.replace(from, to);
    }
    hint
}

/// Text in the language of the interface. With values it builds a `String`.
macro_rules! tr {
    ($key:literal $(,)?) => {
        $crate::lang::get($key)
    };
    ($key:literal, $($value:expr),+ $(,)?) => {
        $crate::lang::fill($crate::lang::get($key), &[$(&$value),+])
    };
}

/// Like `tr!`, with the plural form that fits the first argument.
macro_rules! trn {
    ($count:expr, $key:literal $(,)?) => {
        $crate::lang::plural($key, $count)
    };
    ($count:expr, $key:literal, $($value:expr),+ $(,)?) => {
        $crate::lang::fill($crate::lang::plural($key, $count), &[$(&$value),+])
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::path::Path;

    fn marks(text: &str) -> BTreeSet<&str> {
        text.split('{')
            .skip(1)
            .filter_map(|part| Some(part.split_once('}')?.0))
            .collect()
    }

    #[test]
    fn every_language_translates_every_text() {
        let polish = Lang::Polish.texts().unwrap();
        for (lang, code, _) in LANGUAGES {
            let Some(texts) = lang.texts() else { continue };
            let missing: Vec<_> = polish.keys().filter(|k| !texts.contains_key(*k)).collect();
            assert!(missing.is_empty(), "{code}: {missing:?}");
            assert_eq!(texts.len(), polish.len(), "{code}");
            for (key, text) in texts {
                assert!(!text.trim().is_empty(), "{code}: {key}");
                // The character list of file names holds a bar of its own.
                let forms: Vec<_> = if key.contains("< > |") {
                    vec![*text]
                } else {
                    text.split('|').collect()
                };
                let expected = match lang {
                    _ if !key.contains('|') || key.contains("< > |") => 1,
                    Lang::Chinese => 1,
                    Lang::Polish | Lang::Russian => 3,
                    _ => 2,
                };
                assert_eq!(forms.len(), expected, "{code}: {key}");
                for form in forms {
                    assert_eq!(marks(form), marks(key), "{code}: {key}");
                    // Headers of tables need the same columns everywhere.
                    if key.contains(';') {
                        let count = |s: &str| s.matches(';').count();
                        assert_eq!(count(form), count(key), "{code}: {key}");
                    }
                }
            }
        }
    }

    /// Reads the sources, so a new text cannot be left without a translation
    /// and an old one does not stay in the files.
    #[test]
    fn texts_in_the_code_match_the_files() {
        fn read(folder: &Path, out: &mut String) {
            for entry in std::fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    read(&path, out);
                } else if path.extension().is_some_and(|e| e == "rs") && !path.ends_with("lang.rs")
                {
                    out.push_str(&std::fs::read_to_string(&path).unwrap());
                }
            }
        }
        /// The string literal at the start of `code`, without its escapes.
        fn literal(code: &str) -> Option<String> {
            let mut text = String::new();
            let mut chars = code.trim_start().strip_prefix('"')?.chars();
            loop {
                match chars.next()? {
                    '"' => return Some(text),
                    '\\' => text.push(chars.next()?),
                    c => text.push(c),
                }
            }
        }
        let mut code = String::new();
        read(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut code,
        );
        let texts = Lang::Polish.texts().unwrap();
        let mut found = 0;
        for start in ["tr!(", "trn!("] {
            for (at, _) in code.match_indices(start) {
                // `include_str!(` ends the same way.
                if code[..at].ends_with(|c: char| c.is_alphanumeric()) {
                    continue;
                }
                let mut call = &code[at + start.len()..];
                if start == "trn!(" {
                    call = &call[call.find('"').unwrap()..];
                }
                if let Some(key) = literal(call) {
                    assert!(texts.contains_key(key.as_str()), "no translation: {key}");
                    found += 1;
                }
            }
        }
        assert!(found > 400, "{found}");
        for key in texts.keys() {
            let quoted = format!("\"{}\"", key.replace('\\', "\\\\").replace('"', "\\\""));
            assert!(code.contains(&quoted), "unused text: {key}");
        }
    }

    #[test]
    fn plural_forms_follow_each_language() {
        let form = |lang: Lang, n| lang.plural("a|b|c", n);
        for (n, polish, russian) in [
            (0, "c", "c"),
            (1, "a", "a"),
            (2, "b", "b"),
            (5, "c", "c"),
            (12, "c", "c"),
            (21, "c", "a"),
            (22, "b", "b"),
            (111, "c", "c"),
        ] {
            assert_eq!(form(Lang::Polish, n), polish, "{n}");
            assert_eq!(form(Lang::Russian, n), russian, "{n}");
        }
        assert_eq!(form(Lang::French, 0), "a");
        assert_eq!(form(Lang::English, 0), "b");
        assert_eq!(form(Lang::German, 1), "a");
        assert_eq!(form(Lang::Chinese, 9), "a");
    }

    #[test]
    fn system_codes_find_a_translation_or_none() {
        for (code, lang) in [
            ("en-GB", Some(Lang::English)),
            ("de-AT", Some(Lang::German)),
            ("pl", Some(Lang::Polish)),
            ("zh-Hans-CN", Some(Lang::Chinese)),
            ("zh-SG", Some(Lang::Chinese)),
            ("zh-TW", None),
            ("zh-Hant-HK", None),
            ("es-ES", None),
            ("", None),
        ] {
            assert_eq!(Lang::from_code(code), lang, "{code}");
        }
        for (lang, code, _) in LANGUAGES {
            assert_eq!(Lang::from_code(code), Some(lang));
            assert_eq!(lang.code(), code);
        }
        assert!(!crate::windows::preferred_languages().is_empty());
    }

    #[test]
    fn values_land_in_their_places() {
        assert_eq!(fill("{1} of {0}", &[&5, &"a{0}"]), "a{0} of 5");
        assert_eq!(fill("{ {7} x}", &[&1]), "{ {7} x}");
        assert_eq!(Lang::English.get("report#file"), "report");
        assert_eq!(Lang::English.get("not in the files"), "not in the files");
    }
}
