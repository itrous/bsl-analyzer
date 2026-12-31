use crate::state::SharedState;
use crate::tools::response::{structured, trim_items_to_budget};
use chrono::{Datelike, NaiveDate, NaiveDateTime, NaiveTime, Timelike};
use rmcp::model::CallToolResult;
use rmcp::ErrorData as McpError;
use serde_json::{json, Value};

const DEFAULT_LIMIT: u32 = 100;
const MAX_LIMIT: u32 = 1000;

const VALID_LEVELS: &[&str] = &[
    "Информация",
    "Предупреждение",
    "Ошибка",
    "Примечание",
    "Information",
    "Warning",
    "Error",
    "Note",
];

/// Owned filter set forwarded from the `event_log` tool. All dimensions are optional; the
/// 1C side treats an absent filter as "no restriction". `contains`/`metadata` are best-effort
/// (see [`event_log`] docs) — the platform's `Отбор` structure does not cover a free-text
/// substring, so the extension applies `contains` as a post-read row filter.
#[derive(Debug, Default)]
pub struct EventLogQuery {
    pub date_from: Option<String>,
    pub date_to: Option<String>,
    pub level: Option<String>,
    pub user: Option<String>,
    pub event: Option<String>,
    pub metadata: Option<String>,
    pub contains: Option<String>,
    pub limit: Option<u32>,
    pub connection: Option<String>,
}

fn validate_level(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if VALID_LEVELS.iter().any(|allowed| stdx::case::eq_ignore_case(trimmed, allowed)) {
        Ok(trimmed.to_string())
    } else {
        Err(format!(
            "Неизвестный уровень журнала регистрации `level`: {raw:?}; допустимые значения: \
             Информация, Предупреждение, Ошибка, Примечание (Information, Warning, Error, Note)"
        ))
    }
}

fn is_ascii_digits(bytes: &[u8]) -> bool {
    bytes.iter().all(u8::is_ascii_digit)
}

/// Parses an ISO-8601 local date (`YYYY-MM-DD`) or date-time (`YYYY-MM-DDTHH:MM[:SS]` or space
/// separator) without a timezone offset, rejecting single-digit components like `2026-7-5`.
/// A date-only `date_to` expands to `23:59:59` so the bound stays inclusive for the whole day.
fn parse_iso_bound(
    raw: &str,
    field: &str,
    end_of_day: bool,
) -> Result<(NaiveDateTime, String), String> {
    let invalid = || {
        format!(
            "Неверный формат даты `{field}`: {raw:?}; ожидается ISO-8601 YYYY-MM-DD или \
             YYYY-MM-DDTHH:MM:SS (без часового пояса)"
        )
    };
    let s = raw.trim();
    let bytes = s.as_bytes();

    if bytes.len() < 10
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !is_ascii_digits(&bytes[0..4])
        || !is_ascii_digits(&bytes[5..7])
        || !is_ascii_digits(&bytes[8..10])
    {
        return Err(invalid());
    }

    let date = NaiveDate::parse_from_str(&s[0..10], "%Y-%m-%d").map_err(|_| invalid())?;
    if date.year() < 1 {
        return Err(invalid());
    }

    let time = match bytes.len() {
        10 => {
            if end_of_day {
                NaiveTime::from_hms_opt(23, 59, 59).expect("valid end-of-day time")
            } else {
                NaiveTime::MIN
            }
        }
        16 => {
            if !matches!(bytes[10], b'T' | b't' | b' ')
                || bytes[13] != b':'
                || !is_ascii_digits(&bytes[11..13])
                || !is_ascii_digits(&bytes[14..16])
            {
                return Err(invalid());
            }
            NaiveTime::parse_from_str(&s[11..16], "%H:%M").map_err(|_| invalid())?
        }
        19 => {
            if !matches!(bytes[10], b'T' | b't' | b' ')
                || bytes[13] != b':'
                || bytes[16] != b':'
                || !is_ascii_digits(&bytes[11..13])
                || !is_ascii_digits(&bytes[14..16])
                || !is_ascii_digits(&bytes[17..19])
            {
                return Err(invalid());
            }
            let parsed =
                NaiveTime::parse_from_str(&s[11..19], "%H:%M:%S").map_err(|_| invalid())?;
            if parsed.nanosecond() >= 1_000_000_000 {
                return Err(invalid());
            }
            parsed
        }
        _ => return Err(invalid()),
    };

    let dt = NaiveDateTime::new(date, time);
    let formatted = dt.format("%Y-%m-%dT%H:%M:%S").to_string();
    Ok((dt, formatted))
}

fn non_blank(value: Option<String>) -> Option<String> {
    value.filter(|s| !s.trim().is_empty())
}

fn build_request(query: EventLogQuery) -> Result<onec_client::EventLogRequest, String> {
    if query.limit == Some(0) {
        return Err("Параметр `limit` должен быть не меньше 1".to_string());
    }

    let level = non_blank(query.level).as_deref().map(validate_level).transpose()?;
    let from = non_blank(query.date_from)
        .as_deref()
        .map(|raw| parse_iso_bound(raw, "date_from", false))
        .transpose()?;
    let to = non_blank(query.date_to)
        .as_deref()
        .map(|raw| parse_iso_bound(raw, "date_to", true))
        .transpose()?;

    if let (Some((from_dt, _)), Some((to_dt, _))) = (&from, &to) {
        if from_dt > to_dt {
            return Err(format!(
                "Неверный период: `date_from` ({}) позже `date_to` ({})",
                from_dt.format("%Y-%m-%dT%H:%M:%S"),
                to_dt.format("%Y-%m-%dT%H:%M:%S")
            ));
        }
    }

    Ok(onec_client::EventLogRequest {
        date_from: from.map(|(_, formatted)| formatted),
        date_to: to.map(|(_, formatted)| formatted),
        level,
        user: non_blank(query.user),
        event: non_blank(query.event),
        metadata: non_blank(query.metadata),
        contains: non_blank(query.contains),
        limit: query.limit.unwrap_or(DEFAULT_LIMIT).min(MAX_LIMIT),
    })
}

/// Reads the 1C event log (журнал регистрации) via the `BSL_Analyzer` extension.
///
/// Records come back newest-first, capped by `limit`. `contains` is a case-insensitive
/// substring filter the extension applies to the comment/data columns after the read, since
/// the platform's `Отбор` structure has no free-text dimension. Requires `--onec-url` and a
/// connecting user that holds the `EventLog` right.
pub async fn event_log(
    state: &SharedState,
    query: EventLogQuery,
    max_output_tokens: usize,
) -> Result<CallToolResult, McpError> {
    let connection = non_blank(query.connection.clone());
    let request = build_request(query).map_err(|e| McpError::invalid_params(e, None))?;

    let selected = state
        .onec_connection(connection.as_deref())
        .map_err(|e| McpError::invalid_params(e, None))?;
    let client = selected
        .http_client()
        .ok_or_else(|| McpError::invalid_params("This 1C connection has no HTTP backend", None))?;

    let result = client.event_log(&request).await.map_err(|e| {
        McpError::internal_error(format!("Ошибка чтения журнала регистрации в 1С: {e}"), None)
    })?;

    Ok(structured(event_log_body(result, max_output_tokens)))
}

/// Shape the platform's answer into the response body, bounding it by the output budget on
/// top of the record-count `limit`. Records arrive newest-first, so a budget trim drops the
/// oldest tail; `total` stays the honest count the platform reported and `returned` says how
/// many records actually survived into `rows`.
fn event_log_body(result: onec_client::EventLogResult, max_output_tokens: usize) -> Value {
    let mut rows: Vec<Value> = result.rows.into_iter().map(Value::Array).collect();
    let read = rows.len();
    let budget_exhausted = trim_items_to_budget(&mut rows, max_output_tokens);
    // `trim_items_to_budget` also flags a single kept record that is itself over budget, where
    // nothing was actually dropped. `truncated` means "records are missing", so it follows the
    // real drop, while `budget_exhausted` keeps meaning "the response exceeds the budget".
    let dropped = rows.len() < read;

    let mut body = json!({
        "columns": result.columns,
        "returned": rows.len(),
        "rows": rows,
        "total": result.total,
        "truncated": result.truncated || dropped,
    });
    if budget_exhausted {
        body["budget_exhausted"] = json!(true);
        // When the record cap also fired, say so: raising `max_output_tokens` alone stops at
        // `limit`, so the agent must lift both to reach deeper records.
        body["budget_hint"] = json!(if !dropped {
            "the single returned record is itself larger than max_output_tokens; nothing was dropped, but the response exceeds the budget"
        } else if result.truncated {
            "records truncated by both max_output_tokens and the `limit` cap; narrow the filters (date range/level/event/metadata), or raise BOTH max_output_tokens and limit"
        } else {
            "records truncated to fit max_output_tokens; narrow the filters (date range/level/event/metadata) or raise the budget"
        });
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limit_defaults_and_clamps() {
        assert_eq!(build_request(EventLogQuery::default()).unwrap().limit, DEFAULT_LIMIT);
        assert_eq!(
            build_request(EventLogQuery { limit: Some(5), ..Default::default() }).unwrap().limit,
            5
        );
        assert_eq!(
            build_request(EventLogQuery { limit: Some(99_999), ..Default::default() })
                .unwrap()
                .limit,
            MAX_LIMIT
        );
        let zero = build_request(EventLogQuery { limit: Some(0), ..Default::default() });
        assert!(zero.is_err(), "limit: 0 must be rejected, not silently replaced by default");
    }

    #[test]
    fn filters_pass_through() {
        let req = build_request(EventLogQuery {
            level: Some("Ошибка".into()),
            user: Some("Администратор".into()),
            contains: Some("оштрафован".into()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(req.level.as_deref(), Some("Ошибка"));
        assert_eq!(req.user.as_deref(), Some("Администратор"));
        assert_eq!(req.contains.as_deref(), Some("оштрафован"));
    }

    #[test]
    fn omitted_filters_are_not_serialized() {
        let req = build_request(EventLogQuery {
            level: Some("Ошибка".into()),
            limit: Some(10),
            ..Default::default()
        })
        .unwrap();
        let body = serde_json::to_value(&req).unwrap();
        assert_eq!(body["level"], "Ошибка");
        assert_eq!(body["limit"], 10);
        assert!(body.get("date_from").is_none(), "absent filter must be omitted: {body}");
        assert!(body.get("user").is_none());
    }

    #[test]
    fn rejects_unknown_level_and_accepts_all_documented_levels_case_insensitively() {
        for ok in [
            "Информация",
            "предупреждение",
            "ОШИБКА",
            "Примечание",
            "information",
            "Warning",
            "ERROR",
            " note ",
        ] {
            assert!(
                build_request(EventLogQuery { level: Some(ok.into()), ..Default::default() })
                    .is_ok(),
                "expected valid level: {ok:?}"
            );
        }
        for bad in ["Критично", "Fatal"] {
            assert!(
                build_request(EventLogQuery { level: Some(bad.into()), ..Default::default() })
                    .is_err(),
                "expected invalid level to fail: {bad:?}"
            );
        }
    }

    #[test]
    fn blank_optional_filters_are_treated_as_omitted() {
        let req = build_request(EventLogQuery {
            date_from: Some("".into()),
            date_to: Some("   ".into()),
            level: Some("".into()),
            user: Some("   ".into()),
            event: Some("".into()),
            metadata: Some("".into()),
            contains: Some("   ".into()),
            ..Default::default()
        })
        .unwrap();
        let body = serde_json::to_value(&req).unwrap();
        assert_eq!(body, json!({"limit": DEFAULT_LIMIT}));
    }

    #[test]
    fn validates_iso_dates_expands_date_only_date_to_and_checks_order() {
        let same_day = build_request(EventLogQuery {
            date_from: Some("2026-07-05".into()),
            date_to: Some("2026-07-05".into()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(same_day.date_from.as_deref(), Some("2026-07-05T00:00:00"));
        assert_eq!(same_day.date_to.as_deref(), Some("2026-07-05T23:59:59"));

        let with_time = build_request(EventLogQuery {
            date_from: Some("2026-07-05 10:15".into()),
            date_to: Some("2026-07-05T14:30:45".into()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(with_time.date_from.as_deref(), Some("2026-07-05T10:15:00"));
        assert_eq!(with_time.date_to.as_deref(), Some("2026-07-05T14:30:45"));

        for bad in [
            "вчера",
            "2026-7-5",
            "2026-02-30",
            "2026-07-05T25:00:00",
            "2026-07-05T14:30:60",
            "2026-07-05T14:30:00Z",
            "2026-07-05T14:30:00+03:00",
            "0000-01-01",
        ] {
            assert!(
                build_request(EventLogQuery { date_from: Some(bad.into()), ..Default::default() })
                    .is_err(),
                "date_from={bad:?} must be rejected"
            );
            assert!(
                build_request(EventLogQuery { date_to: Some(bad.into()), ..Default::default() })
                    .is_err(),
                "date_to={bad:?} must be rejected"
            );
        }

        let inverted = build_request(EventLogQuery {
            date_from: Some("2026-08-01".into()),
            date_to: Some("2026-07-01".into()),
            ..Default::default()
        });
        assert!(inverted.is_err(), "date_from > date_to must be rejected");
    }

    #[tokio::test]
    async fn errors_without_onec_client() {
        let state = SharedState::shared(bsl_platform::ProcessPlatform::instance());
        let result = event_log(&state, EventLogQuery::default(), 6000).await;
        assert!(result.is_err(), "should fail without onec client");
    }

    #[tokio::test]
    async fn invalid_params_are_rejected_before_reaching_onec() {
        let state = SharedState::shared(bsl_platform::ProcessPlatform::instance());
        let err = event_log(
            &state,
            EventLogQuery { level: Some("Критично".into()), ..Default::default() },
            6000,
        )
        .await
        .unwrap_err();
        assert!(
            err.message.contains("Критично"),
            "invalid level should fail before connection check: {err:?}"
        );
    }

    fn sample_result(rows: usize, truncated: bool) -> onec_client::EventLogResult {
        onec_client::EventLogResult {
            columns: vec!["Дата".into(), "Событие".into(), "Комментарий".into()],
            rows: (0..rows)
                .map(|i| {
                    vec![
                        json!(format!("2026-07-25T00:00:{i:02}")),
                        json!("_$Data$_.Post"),
                        json!("x".repeat(200)),
                    ]
                })
                .collect(),
            total: rows as u32,
            truncated,
        }
    }

    #[test]
    fn body_keeps_every_record_within_budget() {
        let body = event_log_body(sample_result(3, false), 6000);
        assert_eq!(body["rows"].as_array().unwrap().len(), 3);
        assert_eq!(body["returned"], 3);
        assert_eq!(body["truncated"], false);
        assert!(body.get("budget_exhausted").is_none(), "nothing to flag: {body}");
    }

    #[test]
    fn body_trims_over_budget_records_and_flags_them() {
        let body = event_log_body(sample_result(100, false), 100);
        let rows = body["rows"].as_array().unwrap();
        assert!(rows.len() < 100, "over-budget records must be dropped: {}", rows.len());
        assert_eq!(body["returned"], rows.len());
        assert_eq!(body["total"], 100, "total stays the honest platform count");
        assert_eq!(body["truncated"], true);
        assert_eq!(body["budget_exhausted"], true);
        let hint = body["budget_hint"].as_str().unwrap();
        assert!(!hint.contains("BOTH"), "the limit cap did not fire: {hint}");
    }

    #[test]
    fn one_oversized_record_is_delivered_whole_without_claiming_records_are_missing() {
        let body = event_log_body(sample_result(1, false), 1);
        assert_eq!(body["returned"], 1, "the only record is still delivered");
        assert_eq!(body["truncated"], false, "nothing was dropped: {body}");
        assert_eq!(body["budget_exhausted"], true, "but the response does exceed the budget");
        let hint = body["budget_hint"].as_str().unwrap();
        assert!(hint.contains("nothing was dropped"), "hint must not claim a loss: {hint}");
    }

    #[test]
    fn body_says_raising_the_budget_alone_will_not_help_when_limit_also_capped() {
        let body = event_log_body(sample_result(100, true), 100);
        let hint = body["budget_hint"].as_str().unwrap();
        assert!(hint.contains("BOTH max_output_tokens and limit"), "hint must name both: {hint}");
    }
}
