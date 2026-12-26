use std::collections::BTreeMap;

include!(concat!(env!("OUT_DIR"), "/locales_gen.rs"));

#[derive(Debug, Clone)]
pub struct LocaleInfo {
    pub code: &'static str,
    pub name: &'static str,
}

#[derive(Debug, Clone)]
pub struct I18n {
    active_code: String,
    catalogs: BTreeMap<String, BTreeMap<String, String>>,
}

fn flatten_toml(prefix: &str, value: &toml::Value, out: &mut BTreeMap<String, String>) {
    match value {
        toml::Value::Table(table) => {
            for (k, v) in table {
                if prefix.is_empty() && k == "meta" {
                    continue;
                }
                let next = if prefix.is_empty() {
                    k.clone()
                } else {
                    format!("{prefix}.{k}")
                };
                flatten_toml(&next, v, out);
            }
        }
        toml::Value::String(s) => {
            out.insert(prefix.to_string(), s.clone());
        }
        other => {
            out.insert(prefix.to_string(), other.to_string());
        }
    }
}

fn parse_locale_content(content: &str) -> BTreeMap<String, String> {
    let value: toml::Value =
        toml::from_str(content).expect("embedded locale TOML was validated in build.rs");
    let mut map = BTreeMap::new();
    flatten_toml("", &value, &mut map);
    map
}

impl I18n {
    pub fn available_locales() -> Vec<LocaleInfo> {
        EMBEDDED_LOCALES
            .iter()
            .map(|l| LocaleInfo {
                code: l.code,
                name: l.name,
            })
            .collect()
    }

    pub fn new(preferred_code: Option<&str>) -> Self {
        let mut catalogs = BTreeMap::new();
        for loc in EMBEDDED_LOCALES {
            catalogs.insert(loc.code.to_string(), parse_locale_content(loc.content));
        }

        let resolved = preferred_code
            .and_then(|c| Self::match_code(c, &catalogs))
            .or_else(|| {
                let sys = detect_system_locale();
                sys.as_deref().and_then(|c| Self::match_code(c, &catalogs))
            })
            .unwrap_or_else(|| "en".to_string());

        Self {
            active_code: resolved,
            catalogs,
        }
    }

    fn match_code(
        raw: &str,
        catalogs: &BTreeMap<String, BTreeMap<String, String>>,
    ) -> Option<String> {
        let cleaned = raw
            .trim()
            .split('.')
            .next()
            .unwrap_or("")
            .replace('_', "-")
            .to_ascii_lowercase();
        if cleaned.is_empty() {
            return None;
        }
        if catalogs.contains_key(&cleaned) {
            return Some(cleaned);
        }
        let base = cleaned.split('-').next().unwrap_or("");
        if catalogs.contains_key(base) {
            return Some(base.to_string());
        }
        None
    }

    pub fn active_code(&self) -> &str {
        &self.active_code
    }

    pub fn set_language(&mut self, code: &str) -> bool {
        if let Some(matched) = Self::match_code(code, &self.catalogs) {
            self.active_code = matched;
            true
        } else {
            false
        }
    }

    pub fn t<'a>(&'a self, key: &'a str) -> &'a str {
        if let Some(val) = self
            .catalogs
            .get(&self.active_code)
            .and_then(|m| m.get(key))
        {
            return val.as_str();
        }
        if let Some(val) = self.catalogs.get("en").and_then(|m| m.get(key)) {
            return val.as_str();
        }
        key
    }

    pub fn fmt(&self, key: &str, args: &[(&str, &str)]) -> String {
        let template = self.t(key);
        let mut out = String::with_capacity(template.len() + 32);
        let mut rest = template;
        while let Some(open) = rest.find('{') {
            out.push_str(&rest[..open]);
            let after = &rest[open + 1..];
            if let Some(close) = after.find('}') {
                let name = &after[..close];
                if let Some((_, val)) = args.iter().find(|(k, _)| *k == name) {
                    out.push_str(val);
                    rest = &after[close + 1..];
                } else {
                    out.push('{');
                    rest = after;
                }
            } else {
                out.push_str(&rest[open..]);
                return out;
            }
        }
        out.push_str(rest);
        out
    }

    pub fn keys_for(&self, code: &str) -> Option<Vec<&str>> {
        self.catalogs
            .get(code)
            .map(|m| m.keys().map(|s| s.as_str()).collect())
    }
}

pub fn detect_system_locale() -> Option<String> {
    for var in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(val) = std::env::var(var)
            && !val.trim().is_empty()
            && !val.eq_ignore_ascii_case("C")
            && !val.eq_ignore_ascii_case("POSIX")
        {
            return Some(val);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn embedded_locales_include_en_and_ru() {
        let codes: Vec<_> = I18n::available_locales().into_iter().map(|l| l.code).collect();
        assert!(codes.contains(&"en"), "en locale missing");
        assert!(codes.contains(&"ru"), "ru locale missing");
    }

    #[test]
    fn all_locales_match_english_keys_and_placeholders() {
        let i18n = I18n::new(Some("en"));
        let en_map = i18n.catalogs.get("en").expect("en catalog");
        let en_keys: BTreeSet<&String> = en_map.keys().collect();

        for (code, map) in &i18n.catalogs {
            if code == "en" {
                continue;
            }
            let keys: BTreeSet<&String> = map.keys().collect();
            let missing: Vec<_> = en_keys.difference(&keys).copied().collect();
            let extra: Vec<_> = keys.difference(&en_keys).copied().collect();
            assert!(
                missing.is_empty(),
                "locale '{code}' is missing keys from en.toml: {missing:?}"
            );
            assert!(
                extra.is_empty(),
                "locale '{code}' has unknown keys not in en.toml: {extra:?}"
            );

            for (key, en_val) in en_map {
                let loc_val = &map[key];
                let en_ph = extract_placeholders(en_val);
                let loc_ph = extract_placeholders(loc_val);
                assert_eq!(
                    en_ph, loc_ph,
                    "placeholder mismatch in locale '{code}' key '{key}': en={en_ph:?}, {code}={loc_ph:?}"
                );
            }
        }
    }

    fn extract_placeholders(s: &str) -> BTreeSet<String> {
        let mut set = BTreeSet::new();
        let mut rest = s;
        while let Some(start) = rest.find('{') {
            let after = &rest[start + 1..];
            if let Some(end) = after.find('}') {
                set.insert(after[..end].to_string());
                rest = &after[end + 1..];
            } else {
                break;
            }
        }
        set
    }

    #[test]
    fn formatting_and_fallback_work() {
        let mut i18n = I18n::new(Some("ru_RU.UTF-8"));
        assert_eq!(i18n.active_code(), "ru");
        let msg = i18n.fmt(
            "dialog.erase.body",
            &[("chip", "W25Q128.V"), ("size", "16 MB"), ("voltage", "3.3 V")],
        );
        assert!(msg.contains("W25Q128.V"));
        assert!(msg.contains("16 MB"));
        assert!(msg.contains("3.3 V"));
        assert_eq!(i18n.t("no.such.key"), "no.such.key");

        assert!(i18n.set_language("en"));
        assert_eq!(i18n.t("actions.read"), "Read");
        assert!(!i18n.set_language("zz"));

        // Single-pass fmt must not expand placeholders embedded inside argument values.
        let nested = i18n.fmt(
            "dialog.batch.body",
            &[
                ("chip", "W25Q128.V"),
                ("size", "16 MB"),
                ("voltage", "1.8 V"),
                ("file", "dump_{size}.bin"),
                ("file_size", "4 kB"),
            ],
        );
        assert!(nested.contains("dump_{size}.bin"));
    }
}
