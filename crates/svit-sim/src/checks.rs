//! A small JSON query language for grading a simulated world.
//!
//! A check is `{"in": collection, "where": {...}}`, optionally with `min`,
//! `max` (default at least one match), and `expect` (every match must also
//! satisfy it); `any_of` and `all_of` combine checks. The pseudo-collection
//! `log` is the world's call log. Condition keys are dotted paths; values
//! compare case-insensitively, or through operators: `$contains`,
//! `$contains_all`, `$contains_any`, `$not_contains`, `$not_contains_any`,
//! `$regex`, `$in`, `$ne`, `$exists`, `$approx`, `$gt`, `$gte`, `$lt`, `$lte`,
//! `$time_eq`, `$time_gte`, `$time_lte`, `$len`, `$len_gte`, `$any`, `$all`;
//! `$or` and `$not` combine conditions.
//!
//! ```
//! use serde_json::json;
//! use svit_sim::checks::evaluate;
//!
//! let world = json!({"tickets": [{"id": "t1", "status": "closed"}]});
//! let check = json!({"in": "tickets", "where": {"id": "t1"}, "expect": {"status": "closed"}});
//! assert!(evaluate(&check, &world, &json!([])));
//! ```

use regex::RegexBuilder;
use serde_json::Value as Json;

/// Evaluates one check against the final world and log.
///
/// `{"in": collection, "where": {...}}` holds when at least `min` (default 1)
/// and at most `max` items match. With `"expect": {...}`, every matched item
/// must also satisfy `expect`. The pseudo-collection `log` is the service
/// call log.
pub fn evaluate(check: &Json, world: &Json, log: &Json) -> bool {
    evaluate_with(check, world, log, 0)
}

/// [`evaluate`], reading times without an offset as `default_offset` minutes
/// from UTC.
pub fn evaluate_with(check: &Json, world: &Json, log: &Json, default_offset: i64) -> bool {
    if let Some(any) = check["any_of"].as_array() {
        return any
            .iter()
            .any(|c| evaluate_with(c, world, log, default_offset));
    }
    if let Some(all) = check["all_of"].as_array() {
        return all
            .iter()
            .all(|c| evaluate_with(c, world, log, default_offset));
    }
    let collection = check["in"].as_str().unwrap_or("");
    let items = if collection == "log" {
        log.as_array()
    } else {
        world[collection].as_array()
    };
    let items = items.cloned().unwrap_or_default();
    let condition = &check["where"];
    let matched: Vec<&Json> = items
        .iter()
        .filter(|item| matches_with(item, condition, default_offset))
        .collect();
    let min = check["min"].as_u64().unwrap_or(1) as usize;
    let max = check["max"].as_u64().map(|m| m as usize);
    if matched.len() < min || max.is_some_and(|m| matched.len() > m) {
        return false;
    }
    match check.get("expect") {
        Some(expect) => {
            !matched.is_empty()
                && matched
                    .iter()
                    .all(|item| matches_with(item, expect, default_offset))
        }
        None => true,
    }
}

/// Every key in `condition` holds for `item`. Keys are dotted paths;
/// `$or` takes a list of conditions.
pub fn matches(item: &Json, condition: &Json) -> bool {
    matches_with(item, condition, 0)
}

fn matches_with(item: &Json, condition: &Json, offset: i64) -> bool {
    let Some(map) = condition.as_object() else {
        return true;
    };
    map.iter().all(|(key, expected)| {
        if key == "$or" {
            return expected
                .as_array()
                .is_some_and(|alts| alts.iter().any(|alt| matches_with(item, alt, offset)));
        }
        if key == "$not" {
            return !matches_with(item, expected, offset);
        }
        value_matches(lookup(item, key), expected, offset)
    })
}

fn lookup<'a>(item: &'a Json, path: &str) -> &'a Json {
    path.split('.').fold(item, |value, segment| match value {
        Json::Array(items) => segment
            .parse::<usize>()
            .ok()
            .and_then(|i| items.get(i))
            .unwrap_or(&Json::Null),
        _ => &value[segment],
    })
}

fn value_matches(actual: &Json, expected: &Json, offset: i64) -> bool {
    match expected {
        Json::Object(ops) if ops.keys().all(|k| k.starts_with('$')) && !ops.is_empty() => ops
            .iter()
            .all(|(op, arg)| operator(actual, op, arg, offset)),
        Json::Object(_) => matches_with(actual, expected, offset),
        _ => scalar_eq(actual, expected),
    }
}

fn scalar_eq(actual: &Json, expected: &Json) -> bool {
    match (actual, expected) {
        (Json::Array(items), _) if !expected.is_array() => {
            items.iter().any(|i| scalar_eq(i, expected))
        }
        (Json::String(a), Json::String(e)) => a.trim().eq_ignore_ascii_case(e.trim()),
        (Json::Number(a), Json::Number(e)) => {
            (a.as_f64().unwrap_or(f64::NAN) - e.as_f64().unwrap_or(f64::NAN)).abs() < 1e-6
        }
        _ => actual == expected,
    }
}

fn text_of(value: &Json) -> String {
    match value {
        Json::String(s) => s.to_lowercase(),
        Json::Null => String::new(),
        other => other.to_string().to_lowercase(),
    }
}

fn operator(actual: &Json, op: &str, arg: &Json, offset: i64) -> bool {
    match op {
        "$contains" => text_of(actual).contains(&text_of(arg)),
        "$contains_all" => {
            let text = text_of(actual);
            arg.as_array()
                .is_some_and(|parts| parts.iter().all(|p| text.contains(&text_of(p))))
        }
        "$contains_any" => {
            let text = text_of(actual);
            arg.as_array()
                .is_some_and(|parts| parts.iter().any(|p| text.contains(&text_of(p))))
        }
        "$not_contains" => !text_of(actual).contains(&text_of(arg)),
        "$not_contains_any" => {
            let text = text_of(actual);
            arg.as_array()
                .is_some_and(|parts| !parts.iter().any(|p| text.contains(&text_of(p))))
        }
        "$regex" => arg.as_str().is_some_and(|pattern| {
            RegexBuilder::new(pattern)
                .case_insensitive(true)
                .build()
                .is_ok_and(|re| re.is_match(&text_of(actual)))
        }),
        "$in" => arg
            .as_array()
            .is_some_and(|options| options.iter().any(|o| scalar_eq(actual, o))),
        "$ne" => !scalar_eq(actual, arg),
        "$exists" => (!actual.is_null()) == arg.as_bool().unwrap_or(true),
        "$approx" => match (actual.as_f64(), arg.as_f64()) {
            (Some(a), Some(e)) => (a - e).abs() <= 0.011,
            _ => false,
        },
        "$gt" | "$gte" | "$lt" | "$lte" => compare(actual, arg).is_some_and(|ordering| match op {
            "$gt" => ordering.is_gt(),
            "$gte" => ordering.is_ge(),
            "$lt" => ordering.is_lt(),
            _ => ordering.is_le(),
        }),
        "$time_gte" | "$time_lte" | "$time_eq" => {
            let instant = |v: &Json| v.as_str().and_then(|s| parse_instant(s, offset));
            match (instant(actual), instant(arg)) {
                (Some(a), Some(b)) => match op {
                    "$time_gte" => a >= b,
                    "$time_lte" => a <= b,
                    _ => a == b,
                },
                _ => false,
            }
        }
        "$len" => actual
            .as_array()
            .is_some_and(|a| Some(a.len() as u64) == arg.as_u64()),
        "$len_gte" => actual
            .as_array()
            .is_some_and(|a| arg.as_u64().is_some_and(|n| a.len() as u64 >= n)),
        "$any" => actual
            .as_array()
            .is_some_and(|items| items.iter().any(|i| value_matches(i, arg, offset))),
        "$all" => actual.as_array().is_some_and(|items| {
            !items.is_empty() && items.iter().all(|i| value_matches(i, arg, offset))
        }),
        _ => false,
    }
}

fn compare(actual: &Json, arg: &Json) -> Option<std::cmp::Ordering> {
    match (actual, arg) {
        (Json::Number(a), Json::Number(b)) => a.as_f64()?.partial_cmp(&b.as_f64()?),
        (Json::String(a), Json::String(b)) => Some(a.as_str().cmp(b.as_str())),
        _ => None,
    }
}

/// Days since 1970-01-01 for a `YYYY-MM-DD` prefix (proleptic Gregorian).
pub fn day_number(date: &str) -> i64 {
    let parse = |range: std::ops::Range<usize>| date.get(range).and_then(|s| s.parse::<i64>().ok());
    let (Some(y), Some(m), Some(d)) = (parse(0..4), parse(5..7), parse(8..10)) else {
        return 0;
    };
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Minutes since the epoch for `YYYY-MM-DDTHH:MM[:SS][.f][Z|±HH:MM]`; a time
/// without an offset is read in `default_offset` minutes from UTC.
pub fn parse_instant(value: &str, default_offset: i64) -> Option<i64> {
    let re = regex::Regex::new(
        r"^(\d{4}-\d{2}-\d{2})[T ](\d{2}):(\d{2})(?::(\d{2})(?:\.\d+)?)?\s*(Z|[+-]\d{2}:?\d{2})?$",
    )
    .expect("valid instant pattern");
    let caps = re.captures(value.trim())?;
    let date = caps.get(1)?.as_str();
    let hours: i64 = caps.get(2)?.as_str().parse().ok()?;
    let minutes: i64 = caps.get(3)?.as_str().parse().ok()?;
    if hours > 23 || minutes > 59 || day_number(date) == 0 {
        return None;
    }
    let offset = match caps.get(5).map(|m| m.as_str()) {
        None => default_offset,
        Some("Z") => 0,
        Some(text) => {
            let sign = if text.starts_with('-') { -1 } else { 1 };
            let digits: String = text[1..].chars().filter(char::is_ascii_digit).collect();
            let h: i64 = digits.get(0..2)?.parse().ok()?;
            let m: i64 = digits.get(2..4)?.parse().ok()?;
            sign * (h * 60 + m)
        }
    };
    Some(day_number(date) * 1440 + hours * 60 + minutes - offset)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn checks_support_operators_paths_and_counts() {
        let world = json!({
            "calendar": [
                {"id": "e1", "title": "Dentist", "start": "2026-11-04T10:00:00-05:00", "attendees": ["a@x.com"], "status": "confirmed"},
                {"id": "e2", "title": "Gym", "start": "2026-11-05T07:00:00-05:00", "attendees": [], "status": "cancelled"}
            ]
        });
        let log = json!([{"service": "email", "action": "send", "ok": true, "input": {"to": ["Dana@x.com"]}}]);
        let exists = json!({"in": "calendar", "where": {"title": {"$contains": "dent"}, "attendees": "A@X.COM"}});
        assert!(evaluate(&exists, &world, &log));
        let range = json!({"in": "calendar", "where": {"start": {"$gte": "2026-11-05", "$lt": "2026-11-06"}}, "expect": {"status": "cancelled"}});
        assert!(evaluate(&range, &world, &log));
        let none = json!({"in": "calendar", "where": {"status": "tentative"}, "min": 0, "max": 0});
        assert!(evaluate(&none, &world, &log));
        let sent =
            json!({"in": "log", "where": {"service": "email", "input.to": {"$contains": "dana@"}}});
        assert!(evaluate(&sent, &world, &log));
        let timed =
            json!({"in": "calendar", "where": {"start": {"$time_eq": "2026-11-04T15:00:00Z"}}});
        assert!(evaluate_with(&timed, &world, &log, -300));
        let either = json!({"any_of": [{"in": "calendar", "where": {"id": "zz"}}, sent]});
        assert!(evaluate(&either, &world, &log));
        let both = json!({"all_of": [{"in": "calendar", "where": {"id": "zz"}}, sent]});
        assert!(!evaluate(&both, &world, &log));
    }
}
