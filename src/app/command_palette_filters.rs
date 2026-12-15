//! Parse once per query edit. The unmodified input remains the cache key.
use super::*;
use crate::persistence::MessageSearchFilters;
use chrono::{Days, NaiveDate};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum HistoryDate {
    #[default]
    Any,
    Today,
    LastSeven,
    Older,
    Before(NaiveDate),
}

impl HistoryDate {
    pub const OPTIONS: [Self; 4] = [Self::Any, Self::Today, Self::LastSeven, Self::Older];

    pub fn label(self) -> String {
        match self {
            Self::Any => tr!("session_search.any_date"),
            Self::Today => tr!("session_search.today"),
            Self::LastSeven => tr!("session_search.last_seven"),
            Self::Older => tr!("session_search.older_week"),
            Self::Before(day) => format!("< {day}"),
        }
    }

    fn token(self) -> Option<String> {
        match self {
            Self::Any => None,
            Self::Today => Some("date:today".into()),
            Self::LastSeven => Some("date:7d".into()),
            Self::Older => Some("date:older".into()),
            Self::Before(day) => Some(format!("before:{day}")),
        }
    }

    fn parse(token: &str) -> Option<Self> {
        match token {
            "date:today" => Some(Self::Today),
            "date:7d" => Some(Self::LastSeven),
            "date:older" => Some(Self::Older),
            _ => {
                let value = token
                    .strip_prefix("before:")
                    .filter(|value| value.len() == 10)?;
                NaiveDate::parse_from_str(value, "%Y-%m-%d")
                    .ok()
                    .map(Self::Before)
            }
        }
    }

    // Use local calendar dates instead of multiples of 24 hours across DST.
    fn bounds(self, today: NaiveDate) -> Option<(Option<i64>, Option<i64>)> {
        let midnight = |day: NaiveDate| {
            day.and_hms_opt(0, 0, 0)?
                .and_local_timezone(Local)
                .earliest()
                .map(|t| t.timestamp())
        };
        let week_start = today - Days::new(6);
        Some(match self {
            Self::Any => (None, None),
            Self::Today => (Some(midnight(today)?), Some(midnight(today.succ_opt()?)?)),
            Self::LastSeven => (
                Some(midnight(week_start)?),
                Some(midnight(today.succ_opt()?)?),
            ),
            Self::Older => (None, Some(midnight(week_start)?)),
            Self::Before(day) => (None, Some(midnight(day)?)),
        })
    }
}

#[derive(Default, Debug, PartialEq)]
pub(super) struct HistoryQuery {
    pub text: String,
    pub project: Option<String>,
    pub exact_project: bool,
    pub date: HistoryDate,
    pub since: Option<i64>,
    pub before: Option<i64>,
    pub saved: bool,
}

impl HistoryQuery {
    pub fn parse(input: &str) -> Self {
        let mut result = Self::default();
        let mut words = Vec::new();
        let mut rest = input.trim_start();
        while !rest.is_empty() {
            if let Some(value) = rest.strip_prefix("project:").filter(|s| s.starts_with('"')) {
                let mut names = serde_json::Deserializer::from_str(value).into_iter::<String>();
                if let Some(Ok(name)) = names.next()
                    && !name.is_empty()
                {
                    let tail = &value[names.byte_offset()..];
                    if tail.is_empty() || tail.starts_with(char::is_whitespace) {
                        result.project = Some(name);
                        result.exact_project = true;
                        rest = tail.trim_start();
                        continue;
                    }
                }
            }
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            let token = &rest[..end];
            rest = rest[end..].trim_start();
            if token == "is:saved" {
                result.saved = true;
            } else if let Some(name) = token.strip_prefix("project:")
                && !name.is_empty()
                && !name.starts_with('"')
            {
                result.project = Some(name.to_owned());
                result.exact_project = false;
            } else if let Some(date) = HistoryDate::parse(token)
                && let Some((since, before)) = date.bounds(Local::now().date_naive())
            {
                result.date = date;
                result.since = since;
                result.before = before;
            } else {
                words.push(token);
            }
        }
        result.text = words.join(" ");
        result
    }

    pub fn matches_project(&self, name: &str) -> bool {
        self.project.as_ref().is_none_or(|needle| {
            let name = name.to_lowercase();
            let needle = needle.to_lowercase();
            if self.exact_project {
                name == needle
            } else {
                name.contains(&needle)
            }
        })
    }

    /// The controls and typed operators use a single query, including when the
    /// user edits a filter after typing the other two by hand.
    pub fn with_filter(&self, change: HistoryFilter) -> String {
        let exact = |name: &str| format!("project:{}", serde_json::Value::String(name.to_owned()));
        let mut project = self.project.as_ref().map(|name| {
            if self.exact_project {
                exact(name)
            } else {
                format!("project:{name}")
            }
        });
        let mut date = self.date;
        let mut saved = self.saved;
        match change {
            HistoryFilter::Project(name) => project = name.map(|name| exact(&name)),
            HistoryFilter::Date(value) => date = value,
            HistoryFilter::Saved => saved = !saved,
        }
        let mut tokens = Vec::new();
        tokens.extend(project);
        tokens.extend(date.token());
        if saved {
            tokens.push("is:saved".to_owned());
        }
        tokens.push(self.text.clone());
        tokens.join(" ")
    }

    pub fn filtered(&self) -> bool {
        self.project.is_some() || self.date != HistoryDate::Any || self.saved
    }

    pub fn filters(
        &self,
        projects: &[Project],
        bookmarks: &HashMap<Uuid, Uuid>,
    ) -> MessageSearchFilters {
        MessageSearchFilters {
            projects: self.project.as_ref().map(|_| {
                projects
                    .iter()
                    .filter(|project| self.matches_project(&project.display_name()))
                    .map(|project| project.id)
                    .collect()
            }),
            since: self.since,
            before: self.before,
            bookmarks: self.saved.then(|| bookmarks.keys().copied().collect()),
            offset: 0,
        }
    }
}

#[derive(Clone)]
pub(super) enum HistoryFilter {
    Project(Option<String>),
    Date(HistoryDate),
    Saved,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combines_scopes_without_changing_literal_terms() {
        let q = HistoryQuery::parse("修复 project:\"Raku App\" is:saved before:2026-12-16  滚动");
        assert_eq!(q.text, "修复 滚动");
        assert!(q.saved);
        assert_eq!(
            DateTime::from_timestamp(q.before.unwrap(), 0)
                .unwrap()
                .with_timezone(&Local)
                .format("%F %T")
                .to_string(),
            "2026-12-16 00:00:00"
        );
        let projects = [
            Project::from_path("/tmp/Raku App".into()),
            Project::from_path("/tmp/another".into()),
        ];
        let filters = q.filters(&projects, &HashMap::new());
        assert_eq!(filters.projects, Some(vec![projects[0].id]));
        assert_eq!(filters.bookmarks, Some(vec![]));
        assert_eq!(
            HistoryQuery::parse("project:不存在")
                .filters(&projects, &HashMap::new())
                .projects,
            Some(vec![])
        );
    }

    #[test]
    fn sidebar_controls_preserve_search_terms_and_other_scopes() {
        let q = HistoryQuery::parse("变化 project:RaKu before:2026-01-01 is:saved");
        assert!(q.matches_project("Raku Notes"));
        let name = r#"Raku "Docs" \ Path"#;
        let q = HistoryQuery::parse(&q.with_filter(HistoryFilter::Project(Some(name.into()))));
        assert!(q.matches_project(&name.to_lowercase()));
        assert!(!q.matches_project(&format!("{name} Copy")));
        assert_eq!(q.project.as_deref(), Some(name));
        assert!(q.saved);
        assert_eq!(q.date.token().as_deref(), Some("before:2026-01-01"));
        let q = HistoryQuery::parse(&q.with_filter(HistoryFilter::Saved));
        assert!(!q.saved);
        assert!(q.matches_project(name));
        let q = HistoryQuery::parse(&q.with_filter(HistoryFilter::Date(HistoryDate::Any)));
        assert!(q.before.is_none());
        assert_eq!(q.with_filter(HistoryFilter::Project(None)), "变化");
    }

    #[test]
    fn local_date_presets_share_a_cutoff_and_round_trip_through_the_picker() {
        let today = NaiveDate::from_ymd_opt(2026, 1, 3).unwrap();
        let stamp = |day: &str| HistoryQuery::parse(&format!("before:{day}")).before;
        let tomorrow = stamp("2026-01-04");
        let week_start = stamp("2025-12-28");
        assert_eq!(
            HistoryDate::Today.bounds(today),
            Some((stamp("2026-01-03"), tomorrow))
        );
        assert_eq!(
            HistoryDate::LastSeven.bounds(today),
            Some((week_start, tomorrow))
        );
        assert_eq!(HistoryDate::Older.bounds(today), Some((None, week_start)));
        let mut query = HistoryQuery::parse("变化 project:raku is:saved before:2000-01-01");
        for date in HistoryDate::OPTIONS {
            query = HistoryQuery::parse(&query.with_filter(HistoryFilter::Date(date)));
            assert_eq!(query.date, date);
            assert_eq!(query.text, "变化");
            assert!(query.saved && query.matches_project("Raku"));
            let filters = query.filters(&[], &HashMap::new());
            assert_eq!(
                (filters.since, filters.before),
                date.bounds(Local::now().date_naive()).unwrap()
            );
        }
    }

    #[test]
    fn invalid_scopes_and_non_filter_text_remain_searchable() {
        let query = "before:2026-02-29 project: is:other xproject:foo provider:pi";
        assert_eq!(HistoryQuery::parse(query).text, query);
        assert_eq!(
            HistoryQuery::parse("project:RAF").project.as_deref(),
            Some("RAF")
        );
    }
}
