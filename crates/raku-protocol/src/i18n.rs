//! Shared locale selection and translation access.

use serde::{Deserialize, Serialize};

/// The language preference Raku persists. `System` resolves to one of the
/// locales Raku deliberately ships today.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AppLanguage {
    System,
    English,
    SimplifiedChinese,
    Japanese,
}

impl AppLanguage {
    pub const ALL: [Self; 4] = [
        Self::System,
        Self::English,
        Self::SimplifiedChinese,
        Self::Japanese,
    ];

    pub fn locale(self) -> &'static str {
        match self.resolved() {
            Self::System => unreachable!("system language always resolves to a shipped locale"),
            Self::English => "en",
            Self::SimplifiedChinese => "zh-CN",
            Self::Japanese => "ja",
        }
    }

    /// Explicit language names are autonyms so the selector remains
    /// understandable even when the current locale is unfamiliar.
    pub fn label(self) -> String {
        match self {
            Self::System => translate("language.system"),
            Self::English => "English".to_owned(),
            Self::SimplifiedChinese => "简体中文".to_owned(),
            Self::Japanese => "日本語".to_owned(),
        }
    }

    pub fn resolved(self) -> Self {
        match self {
            Self::System => Self::from_system(),
            explicit => explicit,
        }
    }

    fn from_system() -> Self {
        Self::from_locale_id(&system_locale())
    }

    fn from_locale_id(locale: &str) -> Self {
        let locale = locale.replace('_', "-").to_ascii_lowercase();
        if locale == "zh-cn" || locale == "zh-sg" || locale.starts_with("zh-hans") {
            Self::SimplifiedChinese
        } else if locale == "ja" || locale.starts_with("ja-") {
            Self::Japanese
        } else {
            Self::English
        }
    }
}

impl Default for AppLanguage {
    fn default() -> Self {
        Self::System
    }
}

pub fn set_language(language: AppLanguage) {
    rust_i18n::set_locale(language.locale());
}

pub fn translate(key: &str) -> String {
    rust_i18n::t!(key).into_owned()
}

pub fn translate_cow(key: &'static str) -> std::borrow::Cow<'static, str> {
    rust_i18n::t!(key)
}

pub fn translate_with(key: &str, patterns: &[&str], values: &[String]) -> String {
    let template = rust_i18n::t!(key);
    rust_i18n::replace_patterns(&template, patterns, values)
}

pub fn uses_east_asian_date_format() -> bool {
    locale_uses_east_asian_date_format(&rust_i18n::locale())
}

fn locale_uses_east_asian_date_format(locale: &str) -> bool {
    matches!(locale, "zh-CN" | "ja")
}

fn system_locale() -> String {
    use objc2_foundation::NSLocale;

    NSLocale::preferredLanguages()
        .firstObject()
        .map(|locale| locale.to_string())
        .unwrap_or_else(|| "en".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_locale_ids_are_supported() {
        assert_eq!(AppLanguage::English.locale(), "en");
        assert_eq!(AppLanguage::SimplifiedChinese.locale(), "zh-CN");
        assert_eq!(AppLanguage::Japanese.locale(), "ja");
        let locales = rust_i18n::available_locales!();
        assert_eq!(locales.len(), 3);
        assert!(locales.iter().any(|locale| locale.as_ref() == "en"));
        assert!(locales.iter().any(|locale| locale.as_ref() == "zh-CN"));
        assert!(locales.iter().any(|locale| locale.as_ref() == "ja"));
    }

    #[test]
    fn language_names_are_autonyms() {
        assert_eq!(AppLanguage::English.label(), "English");
        assert_eq!(AppLanguage::SimplifiedChinese.label(), "简体中文");
        assert_eq!(AppLanguage::Japanese.label(), "日本語");
    }

    #[test]
    fn system_is_the_default_persisted_preference_and_resolves_to_a_shipped_locale() {
        assert_eq!(AppLanguage::default(), AppLanguage::System);
        assert_eq!(
            serde_json::to_string(&AppLanguage::System).unwrap(),
            r#""system""#
        );
        assert!(matches!(
            AppLanguage::System.locale(),
            "en" | "zh-CN" | "ja"
        ));
    }

    #[test]
    fn japanese_system_locales_are_detected() {
        assert_eq!(AppLanguage::from_locale_id("ja"), AppLanguage::Japanese);
        assert_eq!(AppLanguage::from_locale_id("ja_JP"), AppLanguage::Japanese);
    }

    #[test]
    fn japanese_and_simplified_chinese_use_east_asian_dates() {
        assert!(locale_uses_east_asian_date_format("ja"));
        assert!(locale_uses_east_asian_date_format("zh-CN"));
        assert!(!locale_uses_east_asian_date_format("en"));
    }

    #[test]
    fn simplified_chinese_system_locales_are_detected_without_enabling_traditional_chinese() {
        assert_eq!(
            AppLanguage::from_locale_id("zh-Hans-CN"),
            AppLanguage::SimplifiedChinese
        );
        assert_eq!(
            AppLanguage::from_locale_id("zh_SG"),
            AppLanguage::SimplifiedChinese
        );
        assert_eq!(
            AppLanguage::from_locale_id("zh-Hant-TW"),
            AppLanguage::English
        );
    }

    #[test]
    fn translations_are_complete_and_interpolate_naturally() {
        assert_eq!(
            &*rust_i18n::t!("settings.appearance", locale = "en"),
            "Appearance"
        );
        assert_eq!(
            &*rust_i18n::t!("settings.providers", locale = "en"),
            "Providers"
        );
        assert_eq!(
            &*rust_i18n::t!("settings.general", locale = "zh-CN"),
            "通用"
        );
        assert_eq!(
            &*rust_i18n::t!("session.rewound", locale = "zh-CN", turn = 3),
            "已回退到第 3 轮任务之前"
        );
        assert_eq!(&*rust_i18n::t!("settings.general", locale = "ja"), "一般");
        assert_eq!(
            &*rust_i18n::t!("session.rewound", locale = "ja", turn = 3),
            "タスクをターン 3 の前まで巻き戻しました"
        );
    }

    #[test]
    fn task_creation_copy_uses_task_terminology() {
        assert_eq!(&*rust_i18n::t!("menu.new_task", locale = "en"), "New Task");
        assert_eq!(
            &*rust_i18n::t!("command_palette.new_task", locale = "en"),
            "New task"
        );
        assert_eq!(
            &*rust_i18n::t!("providers.disabled_for_new_tasks", locale = "en"),
            "Disabled for new tasks"
        );
    }

    fn parse_top_level_locale_keys(contents: &str) -> std::collections::BTreeSet<String> {
        contents
            .lines()
            .filter(|line| !line.is_empty() && !line.starts_with([' ', '\t', '#', '_']))
            .filter_map(|line| line.split_once(':').map(|(key, _)| key.trim().to_owned()))
            .collect()
    }

    fn scan_tr_keys(directory: &std::path::Path, out: &mut Vec<(std::path::PathBuf, String)>) {
        let Ok(entries) = std::fs::read_dir(directory) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                scan_tr_keys(&path, out);
                continue;
            }
            if path.extension().and_then(|ext| ext.to_str()) != Some("rs") {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let bytes = text.as_bytes();
            for needle in [concat!("tr", "!("), concat!("tr_cow", "!(")] {
                let mut idx = 0;
                while let Some(pos) = text[idx..].find(needle) {
                    let start = idx + pos;
                    let preceded_by_non_call = start > 0
                        && (bytes[start - 1].is_ascii_alphanumeric()
                            || matches!(bytes[start - 1], b'_' | b'"' | b'\''));
                    idx = start + needle.len();
                    if preceded_by_non_call {
                        continue;
                    }
                    while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
                        idx += 1;
                    }
                    if bytes.get(idx) != Some(&b'"') {
                        continue;
                    }
                    idx += 1;
                    let key_start = idx;
                    while idx < bytes.len() && bytes[idx] != b'"' {
                        if bytes[idx] == b'\\' {
                            idx += 2;
                        } else {
                            idx += 1;
                        }
                    }
                    if idx < bytes.len() {
                        out.push((path.clone(), text[key_start..idx].to_owned()));
                        idx += 1;
                    }
                }
            }
        }
    }

    /// YAML reads an unquoted `Off`, `No`, or number as a non-string, which
    /// `rust_i18n` drops, leaving the raw key on screen.
    #[test]
    fn every_locale_key_resolves_to_text() {
        let unresolved: Vec<_> =
            parse_top_level_locale_keys(include_str!("../../../locales/app.yml"))
                .into_iter()
                .filter(|key| *rust_i18n::t!(key.as_str(), locale = "en") == **key)
                .collect();
        assert!(
            unresolved.is_empty(),
            "locale values that are not text (quote them): {unresolved:?}"
        );
    }

    #[test]
    fn locale_files_stay_in_sync_and_cover_every_tr_key() {
        let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let en = parse_top_level_locale_keys(
            &std::fs::read_to_string(repo_root.join("locales/app.yml")).unwrap(),
        );
        let zh = parse_top_level_locale_keys(
            &std::fs::read_to_string(repo_root.join("locales/zh-CN.yml")).unwrap(),
        );
        let ja = parse_top_level_locale_keys(
            &std::fs::read_to_string(repo_root.join("locales/ja.yml")).unwrap(),
        );

        let missing_zh: Vec<_> = en.difference(&zh).collect();
        let extra_zh: Vec<_> = zh.difference(&en).collect();
        let missing_ja: Vec<_> = en.difference(&ja).collect();
        let extra_ja: Vec<_> = ja.difference(&en).collect();
        assert!(
            missing_zh.is_empty()
                && extra_zh.is_empty()
                && missing_ja.is_empty()
                && extra_ja.is_empty(),
            "locale key mismatch: missing_zh={missing_zh:?}, extra_zh={extra_zh:?}, missing_ja={missing_ja:?}, extra_ja={extra_ja:?}"
        );

        let mut used = Vec::new();
        scan_tr_keys(&repo_root.join("src"), &mut used);
        scan_tr_keys(&repo_root.join("crates"), &mut used);
        let missing_keys: Vec<_> = used
            .into_iter()
            .filter(|(_, key)| !en.contains(key))
            .collect();
        assert!(
            missing_keys.is_empty(),
            "tr! keys missing from locales/app.yml: {missing_keys:?}"
        );
    }
}
