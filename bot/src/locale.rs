#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Locale {
    #[default]
    En,
    Ru,
    Uk,
    Ar,
    Es,
    Fa,
    Hi,
    Id,
    Pt,
    Vi,
}

impl Locale {
    pub const ALL: [Self; 10] = [
        Self::En,
        Self::Ru,
        Self::Uk,
        Self::Ar,
        Self::Es,
        Self::Fa,
        Self::Hi,
        Self::Id,
        Self::Pt,
        Self::Vi,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::Ru => "ru",
            Self::Uk => "uk",
            Self::Ar => "ar",
            Self::Es => "es",
            Self::Fa => "fa",
            Self::Hi => "hi",
            Self::Id => "id",
            Self::Pt => "pt",
            Self::Vi => "vi",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        let code = raw.trim();
        Self::ALL.into_iter().find(|locale| locale.as_str().eq_ignore_ascii_case(code))
    }

    pub fn from_code(code: Option<&str>) -> Self {
        code.and_then(|tag| tag.split(['-', '_']).next())
            .and_then(Self::parse)
            .unwrap_or_default()
    }

    pub fn toggle(self) -> Self {
        Self::ALL
            .into_iter()
            .skip_while(|locale| *locale != self)
            .nth(1)
            .unwrap_or_default()
    }
}

impl From<&str> for Locale {
    fn from(raw: &str) -> Self {
        Self::parse(raw).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::Locale;

    #[test]
    fn telegram_language_tags_use_the_primary_language() {
        for (code, locale) in [
            (Some("ru-RU"), Locale::Ru),
            (Some("uk-UA"), Locale::Uk),
            (Some("ar-EG"), Locale::Ar),
            (Some("es-419"), Locale::Es),
            (Some("fa-IR"), Locale::Fa),
            (Some("hi-IN"), Locale::Hi),
            (Some("id-ID"), Locale::Id),
            (Some("pt-BR"), Locale::Pt),
            (Some("vi-VN"), Locale::Vi),
            (Some("arbitrary"), Locale::En),
            (Some("fr-FR"), Locale::En),
            (None, Locale::En),
        ] {
            assert_eq!(Locale::from_code(code), locale, "{code:?}");
        }
    }
}
