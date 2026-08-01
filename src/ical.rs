//! Minimal iCalendar (RFC 5545) writer, enough to hand booked sessions to a
//! calendar app.
//!
//! Hand-written rather than pulled in as a dependency: the export needs a single
//! `VEVENT` shape with a handful of fields, and the fiddly parts of the format
//! (text escaping, 75-octet line folding, CRLF endings) are a few lines each.

use chrono::{DateTime, NaiveTime, TimeDelta, Utc};

/// Product identifier announced by the generated calendar.
const PRODID: &str = "-//monclub-bot//MonClub sessions//EN";

/// Content lines are folded at 75 octets (RFC 5545 3.1). Continuation lines
/// carry a leading space, which counts towards the limit.
const LINE_LIMIT: usize = 75;

/// Assumed length of a session whose end time is missing or unreadable.
const DEFAULT_DURATION: TimeDelta = TimeDelta::hours(1);

/// Calendar name suggested to the importing app, and the file name both
/// interfaces default to.
pub const CALENDAR_NAME: &str = "MonClub sessions";
pub const DEFAULT_FILE_NAME: &str = "monclub-sessions.ics";

/// One exported session: a `VEVENT` with the fields a calendar app shows.
#[derive(Debug)]
pub struct CalendarEvent {
    /// Stable identifier, so re-importing updates the entry instead of
    /// duplicating it.
    pub uid: String,
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub summary: String,
    pub location: Option<String>,
    pub description: Option<String>,
}

/// Parse a wall-clock time as the API writes it: `19H30`, and the `19h30` /
/// `19:30` variants, tolerating a missing minutes part.
fn parse_wall_time(s: &str) -> Option<NaiveTime> {
    let (hours, minutes) = s.trim().split_once(['H', 'h', ':'])?;
    let hours: u32 = hours.trim().parse().ok()?;
    let minutes: u32 = match minutes.trim() {
        "" => 0,
        m => m.parse().ok()?,
    };
    NaiveTime::from_hms_opt(hours, minutes, 0)
}

/// How long a session lasts, from its wall-clock start and end (`19H30`,
/// `21H00`).
///
/// The session's start *instant* comes from its UTC `date`, so only the length
/// is needed here — and taking it as the difference between the two wall-clock
/// strings keeps the export correct whatever timezone the exporting machine sits
/// in: both ends share the same UTC offset, so it cancels out. An end that
/// precedes the start is read as crossing midnight; equal times fall back to the
/// default, since a zero-length session is far more likely to be bad data than a
/// real 24-hour one.
pub fn session_duration(start: Option<&str>, end: Option<&str>) -> TimeDelta {
    let parsed = start
        .and_then(parse_wall_time)
        .zip(end.and_then(parse_wall_time));

    let Some((start, end)) = parsed else {
        return DEFAULT_DURATION;
    };

    match end - start {
        d if d > TimeDelta::zero() => d,
        d if d < TimeDelta::zero() => d + TimeDelta::days(1),
        _ => DEFAULT_DURATION,
    }
}

/// Escape a value for a text-typed property (RFC 5545 3.3.11).
fn escape_text(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            ';' => out.push_str("\\;"),
            ',' => out.push_str("\\,"),
            '\n' => out.push_str("\\n"),
            // A bare CR has no meaning inside a property value; CRLF pairs lose
            // their CR here and become the `\n` above.
            '\r' => {}
            _ => out.push(c),
        }
    }
    out
}

/// Append a content line, folded to `LINE_LIMIT` octets and CRLF-terminated.
///
/// Folding counts bytes, but never splits a UTF-8 character: an accented session
/// name that straddles the boundary would otherwise be corrupted.
fn push_line(out: &mut String, line: &str) {
    let mut rest = line;
    let mut first = true;

    loop {
        // A continuation line spends one octet on its leading space.
        let budget = if first { LINE_LIMIT } else { LINE_LIMIT - 1 };

        if !first {
            out.push(' ');
        }

        if rest.len() <= budget {
            out.push_str(rest);
            out.push_str("\r\n");
            return;
        }

        let mut split = budget;
        while !rest.is_char_boundary(split) {
            split -= 1;
        }
        // A character longer than the whole budget cannot be folded; emit the
        // over-long line rather than looping forever on a zero-width split.
        if split == 0 {
            out.push_str(rest);
            out.push_str("\r\n");
            return;
        }

        let (head, tail) = rest.split_at(split);
        out.push_str(head);
        out.push_str("\r\n");
        rest = tail;
        first = false;
    }
}

/// Append a text-typed property, escaping its value.
fn push_text(out: &mut String, name: &str, value: &str) {
    push_line(out, &format!("{name}:{}", escape_text(value)));
}

/// Format an instant as a UTC date-time value (RFC 5545 3.3.5).
fn format_utc(instant: DateTime<Utc>) -> String {
    instant.format("%Y%m%dT%H%M%SZ").to_string()
}

/// Render `events` as an iCalendar document named `name`.
///
/// `stamp` is the generation time recorded on every event (`DTSTAMP`); it is a
/// parameter rather than `Utc::now()` so the output is reproducible in tests.
/// Events are emitted chronologically, so a file merging several accounts reads
/// in order rather than grouped by whoever was fetched first.
pub fn build_calendar(name: &str, events: &[CalendarEvent], stamp: DateTime<Utc>) -> String {
    let mut ordered: Vec<&CalendarEvent> = events.iter().collect();
    ordered.sort_by(|a, b| (a.start, &a.uid).cmp(&(b.start, &b.uid)));

    let mut out = String::new();
    push_line(&mut out, "BEGIN:VCALENDAR");
    push_line(&mut out, "VERSION:2.0");
    push_line(&mut out, &format!("PRODID:{PRODID}"));
    push_line(&mut out, "CALSCALE:GREGORIAN");
    push_line(&mut out, "METHOD:PUBLISH");
    push_text(&mut out, "X-WR-CALNAME", name);

    let stamp = format_utc(stamp);

    for event in ordered {
        push_line(&mut out, "BEGIN:VEVENT");
        push_text(&mut out, "UID", &event.uid);
        push_line(&mut out, &format!("DTSTAMP:{stamp}"));
        push_line(&mut out, &format!("DTSTART:{}", format_utc(event.start)));
        push_line(&mut out, &format!("DTEND:{}", format_utc(event.end)));
        push_text(&mut out, "SUMMARY", &event.summary);
        if let Some(location) = &event.location {
            push_text(&mut out, "LOCATION", location);
        }
        if let Some(description) = &event.description {
            push_text(&mut out, "DESCRIPTION", description);
        }
        push_line(&mut out, "END:VEVENT");
    }

    push_line(&mut out, "END:VCALENDAR");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stamp() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-08-01T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn event() -> CalendarEvent {
        CalendarEvent {
            uid: "session1@monclub-bot".to_string(),
            start: DateTime::parse_from_rfc3339("2026-04-04T15:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            end: DateTime::parse_from_rfc3339("2026-04-04T17:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            summary: "Jeu libre".to_string(),
            location: None,
            description: None,
        }
    }

    #[test]
    fn parses_the_api_time_format_and_its_variants() {
        let at = |h, m| NaiveTime::from_hms_opt(h, m, 0);
        assert_eq!(parse_wall_time("19H30"), at(19, 30));
        assert_eq!(parse_wall_time("09h00"), at(9, 0));
        assert_eq!(parse_wall_time("9:05"), at(9, 5));
        // Minutes omitted entirely still names an hour.
        assert_eq!(parse_wall_time("20H"), at(20, 0));
        assert_eq!(parse_wall_time("noon"), None);
        assert_eq!(parse_wall_time("25H00"), None);
    }

    #[test]
    fn measures_the_session_length_from_wall_clock_times() {
        assert_eq!(
            session_duration(Some("17H00"), Some("19H00")),
            TimeDelta::hours(2)
        );
        assert_eq!(
            session_duration(Some("14H00"), Some("15H30")),
            TimeDelta::minutes(90)
        );
    }

    #[test]
    fn reads_an_end_before_the_start_as_crossing_midnight() {
        assert_eq!(
            session_duration(Some("22H30"), Some("00H30")),
            TimeDelta::hours(2)
        );
    }

    #[test]
    fn falls_back_to_the_default_length_without_a_usable_end() {
        // The bookings endpoint does return sessions with no `endTime`.
        assert_eq!(session_duration(Some("17H00"), None), DEFAULT_DURATION);
        assert_eq!(
            session_duration(Some("17H00"), Some("unknown")),
            DEFAULT_DURATION
        );
        // Equal times: bad data rather than a genuine 24-hour session.
        assert_eq!(
            session_duration(Some("17H00"), Some("17H00")),
            DEFAULT_DURATION
        );
    }

    #[test]
    fn escapes_the_characters_that_delimit_properties() {
        assert_eq!(
            escape_text("Loisir; Samedi, 17h\nSalle A\\B"),
            "Loisir\\; Samedi\\, 17h\\nSalle A\\\\B"
        );
    }

    #[test]
    fn folds_long_lines_with_a_leading_space() {
        let mut out = String::new();
        push_line(&mut out, &format!("SUMMARY:{}", "a".repeat(100)));

        let lines: Vec<&str> = out.trim_end_matches("\r\n").split("\r\n").collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].len(), LINE_LIMIT);
        assert!(lines[1].starts_with(' '));
        // Unfolding (drop the CRLF + leading space) restores the original.
        assert_eq!(
            out.replace("\r\n ", "").trim_end(),
            format!("SUMMARY:{}", "a".repeat(100))
        );
    }

    #[test]
    fn folds_without_splitting_a_multibyte_character() {
        // "é" is two octets; a naive byte split at the limit would cut it in half.
        let value = format!("{}é{}", "a".repeat(LINE_LIMIT - 9), "b".repeat(20));
        let mut out = String::new();
        push_line(&mut out, &format!("SUMMARY:{value}"));

        assert!(out.contains('é'), "the accented character survived folding");
        assert_eq!(
            out.replace("\r\n ", "").trim_end(),
            format!("SUMMARY:{value}")
        );
    }

    #[test]
    fn wraps_events_in_a_calendar_envelope() {
        let ics = build_calendar(CALENDAR_NAME, &[event()], stamp());

        assert!(ics.starts_with("BEGIN:VCALENDAR\r\n"));
        assert!(ics.ends_with("END:VCALENDAR\r\n"));
        assert!(ics.contains("VERSION:2.0\r\n"));
        assert!(ics.contains("UID:session1@monclub-bot\r\n"));
        assert!(ics.contains("DTSTAMP:20260801T120000Z\r\n"));
        assert!(ics.contains("DTSTART:20260404T150000Z\r\n"));
        assert!(ics.contains("DTEND:20260404T170000Z\r\n"));
        assert!(ics.contains("SUMMARY:Jeu libre\r\n"));
        // Optional properties stay out when unset.
        assert!(!ics.contains("LOCATION"));
        assert!(!ics.contains("DESCRIPTION"));
    }

    #[test]
    fn emits_events_chronologically() {
        // Merging several accounts' bookings hands over events out of order.
        let later = CalendarEvent {
            uid: "session2@monclub-bot".to_string(),
            start: DateTime::parse_from_rfc3339("2026-04-11T15:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            summary: "Later".to_string(),
            ..event()
        };
        let ics = build_calendar(CALENDAR_NAME, &[later, event()], stamp());

        let first = ics.find("SUMMARY:Jeu libre").expect("first event present");
        let second = ics.find("SUMMARY:Later").expect("second event present");
        assert!(first < second, "events must be emitted in start order");
    }

    #[test]
    fn every_line_ends_with_crlf() {
        let mut e = event();
        e.location = Some("1 rue Lacretelle, 75015, Paris 15".to_string());
        e.description = Some("17/24 booked".to_string());

        let ics = build_calendar(CALENDAR_NAME, &[e], stamp());
        assert!(!ics.contains('\n') || ics.matches('\n').count() == ics.matches("\r\n").count());
    }
}
