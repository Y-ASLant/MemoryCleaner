// Check the v2 catalog directly so the runtime fallback cannot hide missing entries.
fn placeholders(text: &str) -> Vec<&str> {
    let mut names: Vec<_> = text
        .split("%{")
        .skip(1)
        .map(|token| token.split_once('}').expect("unclosed placeholder").0)
        .collect();
    names.sort_unstable();
    names
}

#[test]
fn all_translations_have_the_same_parameters() {
    let catalog = include_str!("../locales/zh-CN.yml");
    let mut keys = std::collections::HashSet::new();
    let mut lines = catalog.lines().peekable();
    while let Some(key) = lines.next() {
        if key.is_empty() || key.starts_with(['#', '_']) {
            continue;
        }
        assert!(
            key.ends_with(':') && keys.insert(key),
            "invalid or duplicate key {key}"
        );
        let mut values = std::collections::HashMap::new();
        while lines.peek().is_some_and(|line| line.starts_with("  ")) {
            let (locale, value) = lines.next().unwrap().trim().split_once(": ").unwrap();
            assert!(
                !value.trim_matches('"').trim().is_empty(),
                "empty {locale} for {key}"
            );
            assert!(
                values.insert(locale, value).is_none(),
                "duplicate {locale} for {key}"
            );
        }
        for locale in ["zh-CN", "zh-TW", "en"] {
            assert!(values.contains_key(locale), "missing {locale} for {key}");
            assert_eq!(
                placeholders(values[locale]),
                placeholders(values["zh-CN"]),
                "{key} {locale}"
            );
        }
    }
    assert!(keys.contains("settings.language_tw:"));
}
