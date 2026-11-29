use std::collections::HashSet;
use std::fmt;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use chrono::{DateTime, Local, NaiveDateTime, NaiveTime, Utc};
use inquire::tabular::{ColumnAlignment, ColumnConfig};
use inquire::{Confirm, MultiSelect, Select, Text};
use reqwest::blocking::Client;
use reqwest::header::{ACCEPT, ACCEPT_LANGUAGE, CONTENT_TYPE, HeaderMap, HeaderValue, USER_AGENT};
use serde::Deserialize;
use serde_json::{Value, json};
use thiserror::Error;
use tracing::{info, warn};

use crate::config::{Account, Config, same_identity};
use crate::ical::{self, CalendarEvent};

#[derive(Debug, Deserialize)]
struct AuthResponse {
    token: Option<String>,
    #[serde(rename = "userId")]
    user_id: Option<String>,
    user: Option<AuthUser>,
}

impl AuthResponse {
    fn resolve_user_id(&self) -> Option<&str> {
        self.user_id
            .as_deref()
            .or_else(|| self.user.as_ref().map(|u| u.id.as_str()))
    }
}

#[derive(Debug, Deserialize)]
struct AuthUser {
    #[serde(rename = "_id")]
    id: String,
}

#[derive(Debug, Deserialize)]
pub struct Session {
    #[serde(rename = "_id")]
    pub id: String,
    #[serde(rename = "sessionName")]
    pub name: Option<String>,
    pub date: Option<String>,
    pub time: Option<String>,
    #[serde(rename = "yesParticipants", default)]
    pub yes_participants: Vec<String>,
    #[serde(rename = "totalQuantityFree")]
    pub total_capacity: Option<u32>,
}

impl fmt::Display for Session {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let date = self
            .date
            .as_deref()
            .and_then(|d| d.get(..10))
            .unwrap_or("?");
        let participants = match self.total_capacity {
            Some(cap) => format!("{}/{cap} booked", self.yes_participants.len()),
            None if !self.yes_participants.is_empty() => {
                format!("{} booked", self.yes_participants.len())
            }
            None => "?".to_string(),
        };
        write!(
            f,
            "{} | {} | {} | {}",
            self.name.as_deref().unwrap_or(&self.id),
            date,
            self.time.as_deref().unwrap_or("?"),
            participants,
        )
    }
}

impl Session {
    /// Chronological ordering key. `date` is an ISO timestamp, `time` a zero-padded `19H30`, so both sort correctly as plain strings. Entries missing a date sort last rather than silently jumping to the top.
    fn sort_key(&self) -> (bool, &str, &str) {
        (
            self.date.is_none(),
            self.date.as_deref().unwrap_or(""),
            self.time.as_deref().unwrap_or(""),
        )
    }

    /// A minimal `Session` carrying only its id, for booking by id without
    /// having fetched the full listing.
    pub fn from_id(id: String) -> Self {
        Self {
            id,
            name: None,
            date: None,
            time: None,
            yes_participants: vec![],
            total_capacity: None,
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct BookingSession {
    #[serde(rename = "sessionName")]
    pub name: Option<String>,
    pub date: Option<String>,
    pub time: Option<String>,
    #[serde(rename = "endTime")]
    pub end_time: Option<String>,
    // The `/bookings/user` endpoint always returns an empty `yesParticipants`;
    // the real participant list comes through `attendees` instead.
    #[serde(default)]
    pub attendees: Vec<SessionAttendee>,
    #[serde(rename = "totalQuantityFree")]
    pub total_capacity: Option<u32>,
    pub coachs: Option<Vec<SessionCoach>>,
    // Unlike `/sessions/withuser`, this endpoint leaves `place` unpopulated (an
    // id, or null) and carries the venue in these flat fields instead.
    pub address: Option<String>,
    #[serde(rename = "zipCode")]
    pub zip_code: Option<String>,
    pub city: Option<String>,
}

impl BookingSession {
    /// Names of the active (non-deleted) participants. Cancelled attendees stay
    /// in the payload with `deleted: true` and must not be listed.
    fn participant_names(&self) -> Vec<&str> {
        self.attendees
            .iter()
            .filter(|a| !a.deleted)
            .filter_map(|a| a.full_name.as_deref())
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .collect()
    }

    /// Number of active (non-deleted) participants for this booking's session.
    fn participant_count(&self) -> usize {
        self.attendees.iter().filter(|a| !a.deleted).count()
    }

    /// Names of the session's coaches. The API pads the list with blank entries,
    /// which are dropped.
    fn coach_names(&self) -> Vec<&str> {
        self.coachs
            .iter()
            .flatten()
            .filter_map(|c| c.full_name.as_deref())
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .collect()
    }

    /// The venue as one line, for a calendar entry's `LOCATION`. `None` when the
    /// booking carries no address at all.
    fn location(&self) -> Option<String> {
        let parts: Vec<&str> = [
            self.address.as_deref(),
            self.zip_code.as_deref(),
            self.city.as_deref(),
        ]
        .into_iter()
        .flatten()
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();

        (!parts.is_empty()).then(|| parts.join(", "))
    }

    /// See [`Session::sort_key`].
    fn sort_key(&self) -> (bool, &str, &str) {
        (
            self.date.is_none(),
            self.date.as_deref().unwrap_or(""),
            self.time.as_deref().unwrap_or(""),
        )
    }
}

#[derive(Debug, Deserialize)]
pub struct Booking {
    #[serde(rename = "_id")]
    pub id: String,
    #[serde(rename = "sessionId")]
    pub session_id: String,
    pub session: Vec<BookingSession>,
}

impl Booking {
    /// This booking as a calendar event, or `None` when the session's start
    /// instant can't be read: without it there is nothing to put on a calendar.
    ///
    /// `label` is the account the booking belongs to. It is only passed when one
    /// file holds several accounts' bookings, where it both prefixes the summary
    /// and keeps the UIDs distinct: two people booked on the same session would
    /// otherwise produce two events with the same UID, and a calendar app would
    /// keep just one of them.
    pub fn to_calendar_event(&self, label: Option<&str>) -> Option<CalendarEvent> {
        let session = self.session.first()?;
        let start = session.date.as_deref().and_then(parse_start_instant)?;
        let end =
            start + ical::session_duration(session.time.as_deref(), session.end_time.as_deref());

        let name = session.name.as_deref().unwrap_or("MonClub session");
        let (uid, summary) = match label {
            Some(label) => (
                format!("{}-{}@monclub-bot", self.session_id, uid_slug(label)),
                format!("[{label}] {name}"),
            ),
            None => (format!("{}@monclub-bot", self.session_id), name.to_string()),
        };

        Some(CalendarEvent {
            uid,
            start,
            end,
            summary,
            location: session.location(),
            description: Some(self.description_lines(session).join("\n")),
        })
    }

    /// The body of the calendar entry: who is coaching, who else is going, and
    /// the session id to trace the entry back to the API.
    ///
    /// Everything here comes from the booking listing itself, so exporting stays
    /// one request rather than one per session.
    fn description_lines(&self, session: &BookingSession) -> Vec<String> {
        let mut lines = Vec::new();

        if let Some(capacity) = session.total_capacity {
            lines.push(format!("{}/{capacity} booked", session.participant_count()));
        }

        let coaches = session.coach_names();
        if !coaches.is_empty() {
            let label = if coaches.len() > 1 {
                "Coaches"
            } else {
                "Coach"
            };
            lines.push(format!("{label}: {}", coaches.join(", ")));
        }

        let participants = session.participant_names();
        if !participants.is_empty() {
            lines.push(String::new());
            lines.push("Participants:".to_string());
            lines.extend(
                participants
                    .iter()
                    .enumerate()
                    .map(|(i, name)| format!("{}. {name}", i + 1)),
            );
        }

        lines.push(String::new());
        lines.push(format!("Session id: {}", self.session_id));

        lines
    }
}

/// Parse a session's `date` field, the start instant as an RFC 3339 UTC
/// timestamp (e.g. `2026-04-04T15:00:00.000Z`).
fn parse_start_instant(date: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(date)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

/// Reduce an account label to characters that are safe inside a calendar UID.
fn uid_slug(label: &str) -> String {
    label
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect()
}

#[derive(Debug, Deserialize)]
pub struct SessionPlace {
    pub name: Option<String>,
    pub address: Option<String>,
    #[serde(rename = "zipCode")]
    pub zip_code: Option<String>,
    pub city: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct SessionCoach {
    #[serde(rename = "fullName")]
    pub full_name: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct SessionDetail {
    #[serde(rename = "_id")]
    pub id: String,
    #[serde(rename = "sessionName")]
    pub name: Option<String>,
    pub date: Option<String>,
    pub time: Option<String>,
    #[serde(rename = "endTime")]
    pub end_time: Option<String>,
    pub place: Option<SessionPlace>,
    #[serde(rename = "totalQuantityFree")]
    pub total_capacity: Option<u32>,
    pub price: Option<f64>,
    pub description: Option<String>,
    pub info: Option<String>,
    pub level: Option<String>,
    pub coachs: Option<Vec<SessionCoach>>,
    #[serde(rename = "yesParticipants", default)]
    pub yes_participants: Vec<String>,
    /// Members queued for a full session: accepted by the booking endpoint, but
    /// waiting for someone to unbook rather than holding a spot.
    #[serde(rename = "maybeParticipants", default)]
    pub maybe_participants: Vec<String>,
    #[serde(default)]
    pub attendees: Vec<SessionAttendee>,
}

#[derive(Debug, Deserialize)]
pub struct SessionAttendee {
    #[serde(rename = "fullName")]
    pub full_name: Option<String>,
    #[serde(default)]
    pub deleted: bool,
}

impl SessionDetail {
    /// Whether `user_id` is queued on this session's waiting list rather than
    /// holding a confirmed spot.
    pub fn is_waitlisted(&self, user_id: &str) -> bool {
        self.maybe_participants.iter().any(|id| id == user_id)
    }

    /// Number of spots still free, or `None` when the session has no known
    /// capacity. The live API can report more participants than capacity, so the
    /// count saturates at zero rather than going negative.
    pub fn free_spots(&self) -> Option<u32> {
        let booked = u32::try_from(self.yes_participants.len()).unwrap_or(u32::MAX);
        self.total_capacity
            .map(|capacity| capacity.saturating_sub(booked))
    }

    pub fn display_lines(&self) -> Vec<String> {
        let mut lines = Vec::new();

        lines.push(format!(
            "Session: {}",
            self.name.as_deref().unwrap_or(&self.id)
        ));

        let date = self
            .date
            .as_deref()
            .and_then(|d| d.get(..10))
            .unwrap_or("?");
        let time = self.time.as_deref().unwrap_or("?");
        let end_time = self.end_time.as_deref().unwrap_or("?");
        lines.push(format!("Date: {date}  {time} - {end_time}"));

        if let Some(place) = &self.place {
            let name = place.name.as_deref().unwrap_or("");
            let address = place.address.as_deref().unwrap_or("");
            let zip = place.zip_code.as_deref().unwrap_or("");
            let city = place.city.as_deref().unwrap_or("");
            lines.push(format!("Location: {name}, {city} ({address}, {zip})"));
        }

        let current = self.yes_participants.len();
        let capacity = self
            .total_capacity
            .map_or_else(|| "?".to_string(), |c| c.to_string());
        lines.push(format!("Participants: {current}/{capacity}"));

        if let Some(price) = self.price {
            if price == 0.0 {
                lines.push("Price: free".to_string());
            } else {
                lines.push(format!("Price: {price}€"));
            }
        }

        if let Some(level) = &self.level
            && !level.is_empty()
            && level != "allLevels"
        {
            lines.push(format!("Level: {level}"));
        }

        if let Some(coachs) = &self.coachs {
            let names: Vec<&str> = coachs
                .iter()
                .filter_map(|c| c.full_name.as_deref())
                .collect();
            if !names.is_empty() {
                lines.push(format!("Coaches: {}", names.join(", ")));
            }
        }

        if let Some(desc) = &self.description
            && !desc.is_empty()
        {
            lines.push(format!("Description: {desc}"));
        }

        if let Some(info) = &self.info {
            let trimmed = info.trim();
            if !trimmed.is_empty() {
                lines.push(format!("Info: {trimmed}"));
            }
        }

        if !self.attendees.is_empty() {
            lines.push(String::new());
            lines.push("Participants:".to_string());
            for (i, attendee) in self.attendees.iter().enumerate() {
                let name = attendee.full_name.as_deref().unwrap_or("?");
                lines.push(format!("  {}. {name}", i + 1));
            }
        }

        lines
    }
}

impl fmt::Display for Booking {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = self.session.first();
        let date = s
            .and_then(|s| s.date.as_deref())
            .and_then(|d| d.get(..10))
            .unwrap_or("?");
        let participants = s.map_or_else(
            || "?".to_string(),
            |s| match s.total_capacity {
                Some(cap) => format!("{}/{cap} booked", s.participant_count()),
                None => format!("{} booked", s.participant_count()),
            },
        );
        write!(
            f,
            "{} | {} | {} | {}",
            s.and_then(|s| s.name.as_deref())
                .unwrap_or(&self.session_id),
            date,
            s.and_then(|s| s.time.as_deref()).unwrap_or("?"),
            participants,
        )
    }
}

#[derive(Debug)]
enum Action {
    Book,
    PreBook,
    ManageBookings,
    PreviousSessions,
    Compare,
    Export,
}

impl fmt::Display for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Action::Book => write!(f, "Book a session"),
            Action::PreBook => write!(f, "Schedule a booking for a specific time"),
            Action::ManageBookings => write!(f, "View / manage bookings"),
            Action::PreviousSessions => write!(f, "See previous sessions"),
            Action::Compare => write!(f, "Compare participants between two sessions"),
            Action::Export => write!(f, "Export next sessions to a calendar file"),
        }
    }
}

#[derive(Debug)]
pub struct SessionComparison {
    pub session_a: SessionDetail,
    pub session_b: SessionDetail,
    pub in_both: Vec<String>,
    pub only_in_a: Vec<String>,
    pub only_in_b: Vec<String>,
}

impl SessionComparison {
    pub fn display_lines(&self) -> Vec<String> {
        let label = |d: &SessionDetail| -> String {
            let date = d.date.as_deref().and_then(|s| s.get(..10)).unwrap_or("?");
            let time = d.time.as_deref().unwrap_or("?");
            format!("{} ({date} {time})", d.name.as_deref().unwrap_or(&d.id))
        };

        let mut lines = Vec::new();
        lines.push(format!("Session A: {}", label(&self.session_a)));
        lines.push(format!("Session B: {}", label(&self.session_b)));
        lines.push(String::new());

        lines.push(format!("In both ({}):", self.in_both.len()));
        if self.in_both.is_empty() {
            lines.push("  (none)".to_string());
        } else {
            for name in &self.in_both {
                lines.push(format!("  - {name}"));
            }
        }

        lines.push(String::new());
        lines.push(format!("Only in A ({}):", self.only_in_a.len()));
        if self.only_in_a.is_empty() {
            lines.push("  (none)".to_string());
        } else {
            for name in &self.only_in_a {
                lines.push(format!("  - {name}"));
            }
        }

        lines.push(String::new());
        lines.push(format!("Only in B ({}):", self.only_in_b.len()));
        if self.only_in_b.is_empty() {
            lines.push("  (none)".to_string());
        } else {
            for name in &self.only_in_b {
                lines.push(format!("  - {name}"));
            }
        }

        lines
    }
}

#[derive(Debug)]
enum BookingAction {
    ViewInfo,
    Cancel,
}

impl fmt::Display for BookingAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BookingAction::ViewInfo => write!(f, "View info"),
            BookingAction::Cancel => write!(f, "Cancel reservation"),
        }
    }
}

/// Display wrapper so accounts can be listed in the interactive multi-select.
struct AccountChoice(Account);

impl fmt::Display for AccountChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.0.label, self.0.email)
    }
}

#[derive(Debug, Error)]
pub enum BookError {
    #[error("slot not open yet: {0}")]
    SlotNotOpen(String),
    /// The endpoint answered 200 but declined the booking (e.g. the member has
    /// reached their reservation limit: `status: "noCredits"`). Retrying will
    /// not help, so this is distinct from `SlotNotOpen`.
    #[error("booking rejected ({status}): {message}")]
    Rejected { status: String, message: String },
    /// The request was accepted but only parked the member on the session's
    /// waiting list (`maybeParticipants`) instead of confirming a spot, which is
    /// what a full session does. The spot is *not* booked. Unlike `Rejected`
    /// this clears on its own when somebody unbooks, so it is worth retrying.
    #[error("not confirmed: the session is full, you are on the waiting list")]
    WaitingList,
    #[error(transparent)]
    Request(#[from] reqwest::Error),
}

/// Whether `user_id` sits in a `maybeParticipants` list anywhere in `body`.
///
/// A session records its waiting list in `maybeParticipants`, alongside the
/// confirmed `yesParticipants`. The booking endpoint has been seen to echo the
/// session back under several shapes, so all of them are checked: the list at
/// the top level, and under `session`/`sessions` as either one object or an
/// array of them.
fn is_waitlisted(body: &Value, user_id: &str) -> bool {
    fn lists_user(session: &Value, user_id: &str) -> bool {
        session
            .get("maybeParticipants")
            .and_then(Value::as_array)
            .is_some_and(|ids| ids.iter().any(|id| id.as_str() == Some(user_id)))
    }

    std::iter::once(body)
        .chain(body.get("session"))
        .chain(body.get("sessions"))
        .flat_map(|v| v.as_array().map_or_else(|| vec![v], |a| a.iter().collect()))
        .any(|session| lists_user(session, user_id))
}

/// Interpret a 200 response body from the booking endpoint.
///
/// The endpoint answers 200 for both outcomes, so success is decided by the
/// `status` field, not the HTTP code:
/// - a confirmed booking either omits `status` (returning a booking record with
///   an `_id`) or sets `status: "success"`;
/// - a soft rejection sets a non-`success` `status` and a `message` (e.g.
///   `status: "noCredits"` when the member has hit their reservation limit).
///
/// Only an explicit non-`success` status is treated as a failure, so an
/// unrecognised body without a `status` is accepted rather than dropped.
///
/// A body that puts `user_id` on the session's waiting list is *not* a
/// confirmed booking, and is reported as [`BookError::WaitingList`] whatever the
/// `status` says.
fn interpret_book_response(body: Value, user_id: Option<&str>) -> Result<Value, BookError> {
    if let Some(user_id) = user_id
        && is_waitlisted(&body, user_id)
    {
        return Err(BookError::WaitingList);
    }

    match body.get("status").and_then(Value::as_str) {
        Some(status) if !status.eq_ignore_ascii_case("success") => {
            let message = body
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or(status)
                .to_string();
            Err(BookError::Rejected {
                status: status.to_string(),
                message,
            })
        }
        _ => Ok(body),
    }
}

/// Parse a human-readable time string into a local `DateTime`.
///
/// Accepted formats:
/// - `HH:MM`           - today at that time; tomorrow if the time has already passed today
/// - `YYYY-MM-DD HH:MM` - an explicit date/time
pub fn parse_when(s: &str) -> Result<DateTime<Local>> {
    let s = s.trim();

    if let Ok(dt) = NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M") {
        return dt
            .and_local_timezone(Local)
            .single()
            .ok_or_else(|| anyhow!("Ambiguous or invalid local time: {s}"));
    }

    if let Ok(t) = NaiveTime::parse_from_str(s, "%H:%M") {
        let now = Local::now();
        let today = now.date_naive().and_time(t);
        let candidate = today
            .and_local_timezone(Local)
            .single()
            .ok_or_else(|| anyhow!("Ambiguous or invalid local time: {s}"))?;

        if candidate > now {
            return Ok(candidate);
        }

        // Time already passed today: schedule for tomorrow
        let tomorrow = now
            .date_naive()
            .succ_opt()
            .ok_or_else(|| anyhow!("Date overflow"))?
            .and_time(t);
        return tomorrow
            .and_local_timezone(Local)
            .single()
            .ok_or_else(|| anyhow!("Ambiguous or invalid local time: {s}"));
    }

    Err(anyhow!(
        "Unrecognised time format '{s}'. Use HH:MM or YYYY-MM-DD HH:MM"
    ))
}

fn deserialize_array<T: serde::de::DeserializeOwned>(raw: Value) -> Result<Vec<T>> {
    match raw {
        Value::Array(_) => Ok(serde_json::from_value(raw)?),
        _ => Ok(vec![]),
    }
}

/// Build `n` left-aligned tabular columns separated by " | " for `Select`.
fn left_columns(n: usize) -> Vec<ColumnConfig> {
    (0..n)
        .map(|i| {
            if i + 1 < n {
                ColumnConfig::new_with_separator(" | ", ColumnAlignment::Left)
            } else {
                ColumnConfig::new(ColumnAlignment::Left)
            }
        })
        .collect()
}

pub struct MonClubClient {
    config: Config,
    /// The account this client authenticates as and acts on behalf of.
    account: Account,
    http: Client,
    token: Option<String>,
    user_id: Option<String>,
}

impl fmt::Debug for MonClubClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MonClubClient")
            .field("account", &self.account.label)
            .field("user_id", &self.user_id)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .finish_non_exhaustive()
    }
}

impl MonClubClient {
    /// Build a client for the primary account (`EMAIL`/`PASSWORD`/`CUSTOM_ID`).
    pub fn new(config: Config) -> Self {
        let account = config.primary_account();
        Self::with_account(config, account)
    }

    /// Build a client that authenticates as `account`, sharing the rest of the
    /// runtime config (base url, coordinates, retry settings).
    pub fn with_account(config: Config, account: Account) -> Self {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
        headers.insert(ACCEPT_LANGUAGE, HeaderValue::from_static("fr"));
        headers.insert(USER_AGENT, HeaderValue::from_static("okhttp/4.12.0"));

        let http = Client::builder()
            .default_headers(headers)
            .timeout(Duration::from_secs(15))
            .build()
            .expect("Failed to build HTTP client");

        Self {
            config,
            account,
            http,
            token: None,
            user_id: None,
        }
    }

    /// The label of the account this client acts as.
    pub fn account_label(&self) -> &str {
        &self.account.label
    }

    fn token(&self) -> &str {
        self.token.as_deref().unwrap_or_default()
    }

    fn user_id(&self) -> &str {
        self.user_id.as_deref().unwrap_or_default()
    }

    fn endpoint(&self, path: &str) -> String {
        format!("{}{}", self.config.base_url, path)
    }

    pub fn authenticate(&mut self) -> Result<()> {
        info!("Step 1 - email probe...");
        self.http
            .post(self.endpoint("/users/custom/authenticate/email/v2"))
            .query(&[("withCoachAuthentication", "true")])
            .json(&json!({"email": self.account.email}))
            .send()?
            .error_for_status()?;

        info!("Step 2 - full authentication...");
        let data: AuthResponse = self
            .http
            .post(self.endpoint("/users/custom/authenticate/v2"))
            .json(&json!({
                "credentials": {
                    "email":    self.account.email,
                    "password": self.account.password,
                },
                "customId": self.account.custom_id,
                "deviceInfo": {
                    "os":      "Android 14",
                    "model":   "Phone (2)",
                    "brand":   "Nothing",
                    "version": "3.6.0",
                },
                "coachAuthentication": false,
            }))
            .send()?
            .error_for_status()?
            .json()?;

        self.user_id = data.resolve_user_id().map(String::from);
        self.token = data.token.filter(|t| !t.is_empty());

        if self.token.is_none() {
            return Err(anyhow!("auth succeeded but response contained no token"));
        }

        info!("Authenticated. userId={:?}", self.user_id);
        Ok(())
    }

    pub fn list_sessions(&self) -> Result<Vec<Session>> {
        let coords = match (self.config.longitude, self.config.latitude) {
            (Some(lon), Some(lat)) => json!([lon, lat]),
            _ => json!(null),
        };

        let raw: Value = self
            .http
            .post(self.endpoint("/nearfilters/favorite/myclub"))
            .header("authorization", self.token())
            .query(&[
                ("customId", self.account.custom_id.as_str()),
                ("userId", self.user_id()),
            ])
            .json(&json!({
                "filters": {
                    "tagName":     "myclub",
                    "coordinates": coords,
                    "price":       null,
                    "discipline":  null,
                    "date":        null,
                    "time":        null,
                    "level":       null,
                    "type":        null,
                    "category":    null,
                    "pinnedSlots": null,
                    "categoryId":  null,
                    "group":       null,
                },
                "coordinates": coords,
            }))
            .send()?
            .error_for_status()?
            .json()?;

        let mut sessions: Vec<Session> = deserialize_array(raw)?;
        sessions.sort_by(|a, b| a.sort_key().cmp(&b.sort_key()));
        Ok(sessions)
    }

    /// Fetch the user's bookings for a given temporality.
    ///
    /// `temporality` is `fromToday` for upcoming bookings, `beforeToday` for
    /// past ones.
    fn fetch_bookings(&self, temporality: &str) -> Result<Vec<Booking>> {
        let raw: Value = self
            .http
            .get(self.endpoint(&format!("/bookings/user/{}", self.user_id())))
            .header("authorization", self.token())
            .query(&[("category", "ondemand"), ("temporality", temporality)])
            .send()?
            .error_for_status()?
            .json()?;

        let mut bookings: Vec<Booking> = deserialize_array(raw)?;
        // The API returns bookings in no particular order; the pickers and the Discord listings all read better chronologically.
        bookings.sort_by(|a, b| {
            a.session
                .first()
                .map(BookingSession::sort_key)
                .cmp(&b.session.first().map(BookingSession::sort_key))
        });
        Ok(bookings)
    }

    pub fn list_bookings(&self) -> Result<Vec<Booking>> {
        self.fetch_bookings("fromToday")
    }

    pub fn list_previous_bookings(&self) -> Result<Vec<Booking>> {
        self.fetch_bookings("beforeToday")
    }

    /// This account's upcoming bookings as calendar events.
    ///
    /// `label` names the account in the summary and UID; pass it only when the
    /// events are merged with another account's (see
    /// [`Booking::to_calendar_event`]). Bookings whose start instant can't be
    /// read are skipped rather than failing the whole export.
    pub fn booking_events(&self, label: Option<&str>) -> Result<Vec<CalendarEvent>> {
        Ok(self
            .list_bookings()?
            .iter()
            .filter_map(|booking| booking.to_calendar_event(label))
            .collect())
    }

    /// Sessions available to book: the full listing minus the ones the user has
    /// already booked, so the booking picker never offers a duplicate.
    fn bookable_sessions(&self) -> Result<Vec<Session>> {
        let booked_ids: HashSet<String> = self
            .list_bookings()?
            .into_iter()
            .map(|b| b.session_id)
            .collect();

        Ok(self
            .list_sessions()?
            .into_iter()
            .filter(|s| !booked_ids.contains(&s.id))
            .collect())
    }

    fn find_target_session(&self) -> Result<Option<Session>> {
        let sessions = self.bookable_sessions()?;
        info!("{} sessions available to book", sessions.len());

        if sessions.is_empty() {
            return Ok(None);
        }

        let session = Select::new("Select a session to book:", sessions)
            .with_tabular_columns(left_columns(4))
            .prompt()?;

        Ok(Some(session))
    }

    /// Send a presence request to the shared book/cancel endpoint.
    ///
    /// `/sessions/book/licenseeFromClub` handles both booking and cancelling;
    /// the `isPresent` field on the `participant` distinguishes them. The raw
    /// response is returned so callers can apply their own status handling
    /// (booking treats `409` specially; cancellation does not).
    fn post_presence(
        &self,
        participant: &Value,
        session_id: &str,
    ) -> reqwest::Result<reqwest::blocking::Response> {
        self.http
            .post(self.endpoint("/sessions/book/licenseeFromClub"))
            .header("authorization", self.token())
            .json(&json!({
                "participant": participant,
                "sessionId":   session_id,
                "customId":    self.account.custom_id,
            }))
            .send()
    }

    pub fn book_session(&self, session: &Session) -> Result<Value, BookError> {
        info!("Booking '{}' (id={})...", session, session.id);

        let resp = self.post_presence(
            &json!({
                "userId":      self.user_id,
                "isPresent":   "yes",
                "coordinates": null,
            }),
            &session.id,
        )?;

        if resp.status() == reqwest::StatusCode::CONFLICT {
            return Err(BookError::SlotNotOpen(resp.text().unwrap_or_default()));
        }

        let body: Value = resp.error_for_status()?.json()?;

        let user_id = self.user_id.as_deref();
        let outcome = interpret_book_response(body, user_id);

        match &outcome {
            Err(BookError::Rejected { status, message }) => {
                warn!("Booking not confirmed (status={status}): {message}");
                outcome
            }
            Err(_) => outcome,
            // The captured success shape is a bare booking record, which says
            // nothing about whether the spot is confirmed, so re-read the
            // session: a full one parks the member in `maybeParticipants`
            // instead of `yesParticipants`. Best-effort: if the check itself
            // fails, the booking stands as reported rather than being lost.
            Ok(_) => match (user_id, self.get_session(&session.id)) {
                (Some(user_id), Ok(detail)) if detail.is_waitlisted(user_id) => {
                    warn!("Booking not confirmed: on the waiting list (session is full)");
                    Err(BookError::WaitingList)
                }
                _ => outcome,
            },
        }
    }

    pub fn get_session(&self, session_id: &str) -> Result<SessionDetail> {
        let raw: Value = self
            .http
            .post(self.endpoint("/sessions/withuser"))
            .header("authorization", self.token())
            .json(&json!({
                "sessionId": session_id,
                "userId":    self.user_id,
            }))
            .send()?
            .error_for_status()?
            .json()?;

        let session = raw.get("session").cloned().unwrap_or(raw);

        Ok(serde_json::from_value(session)?)
    }

    pub fn cancel_booking(&self, booking: &Booking) -> Result<Value> {
        info!("Cancelling '{}' (bookingId={})...", booking, booking.id);

        Ok(self
            .post_presence(
                &json!({
                    "userId":      self.user_id,
                    "isPresent":   "no",
                    "coordinates": null,
                    "bookingId":   booking.id,
                }),
                &booking.session_id,
            )?
            .error_for_status()?
            .json()?)
    }

    /// Cancel this account's booking for `session_id`, looking up the booking
    /// id from the account's own upcoming bookings.
    ///
    /// Returns the cancelled `bookingId`, or `None` when the account has no
    /// booking for that session. Used to cancel on behalf of accounts whose
    /// `bookingId` the caller does not already hold.
    pub fn cancel_session_booking(&self, session_id: &str) -> Result<Option<String>> {
        let Some(booking) = self
            .list_bookings()?
            .into_iter()
            .find(|b| b.session_id == session_id)
        else {
            return Ok(None);
        };

        let booking_id = booking.id.clone();
        self.cancel_booking(&booking)?;
        Ok(Some(booking_id))
    }

    /// Book `session`, retrying while the server answers `409` (slot not open
    /// yet) until the configured deadline. Returns an error (rather than exiting
    /// the process) on expiry or any other failure, so multi-account callers can
    /// report one account's outcome and continue with the next. Shared by the
    /// direct-id, interactive and pre-book flows.
    fn book_with_retry(&self, session: &Session) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(self.config.retry_duration);
        let mut attempt = 0u32;

        loop {
            attempt += 1;
            info!("Attempt {attempt} - booking session '{}'...", session.id);

            match self.book_session(session) {
                Ok(_) => {
                    println!("Booking confirmed!");
                    return Ok(());
                }
                Err(BookError::SlotNotOpen(body)) => {
                    warn!("409 slot not open yet: {body}");
                    if Instant::now() >= deadline {
                        return Err(anyhow!("Booking window expired."));
                    }
                    println!(
                        "Slot not open yet. Retrying in {}s...",
                        self.config.retry_interval
                    );
                    thread::sleep(Duration::from_secs(self.config.retry_interval));
                }
                Err(e) => return Err(anyhow!("Booking failed: {e}")),
            }
        }
    }

    /// Build and authenticate a client for `account`, sharing this client's
    /// runtime config.
    fn authed_client_for(&self, account: &Account) -> Result<MonClubClient> {
        let mut client = MonClubClient::with_account(self.config.clone(), account.clone());
        client.authenticate()?;
        Ok(client)
    }

    /// Resolve which accounts a book/cancel action targets.
    ///
    /// Precedence: an explicit `--for` list (comma-separated labels) wins. With
    /// no flag, prompt to multi-select only when extra users are configured in
    /// `users.json`; when only the primary account exists, target it silently so
    /// single-user setups keep their current behaviour.
    fn resolve_targets(&self, for_arg: Option<&str>, prompt: &str) -> Result<Vec<Account>> {
        let config = &self.config;

        if let Some(spec) = for_arg {
            let mut targets: Vec<Account> = Vec::new();
            for label in spec.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                let account = config.account_for_label(label).ok_or_else(|| {
                    anyhow!(
                        "Unknown --for label '{label}' (not in users.json or the primary account)"
                    )
                })?;
                // De-duplicate: two labels (e.g. "me" and a users.json entry for
                // yourself) can point at the same MonClub identity.
                if !targets.iter().any(|a| same_identity(a, &account)) {
                    targets.push(account);
                }
            }
            if targets.is_empty() {
                return Err(anyhow!("--for was provided but empty"));
            }
            return Ok(targets);
        }

        // Distinct identities only, so the same person is never offered twice.
        // One identity (the common case) needs no prompt.
        let accounts = config.distinct_accounts();
        if accounts.len() <= 1 {
            return Ok(accounts);
        }

        // The primary "me" entry sorts first in `distinct_accounts`, so
        // preselect it as the default booking target.
        let choices: Vec<AccountChoice> = accounts.into_iter().map(AccountChoice).collect();

        let selected = MultiSelect::new(prompt, choices)
            .with_default(&[0])
            .prompt()?;

        if selected.is_empty() {
            return Err(anyhow!("No account selected."));
        }

        Ok(selected.into_iter().map(|c| c.0).collect())
    }

    /// Book `session` for each target account, reusing this (already
    /// authenticated) client when the target is its own account. Reports each
    /// account's outcome without aborting the others.
    fn book_for_all(&self, session: &Session, targets: &[Account]) {
        let multi = targets.len() > 1;

        for account in targets {
            if multi {
                println!("--- {} ---", account.label);
            }

            let result = if same_identity(account, &self.account) {
                self.book_with_retry(session)
            } else {
                match self.authed_client_for(account) {
                    Ok(client) => client.book_with_retry(session),
                    Err(e) => Err(anyhow!("authentication failed: {e}")),
                }
            };

            if let Err(e) = result {
                if multi {
                    eprintln!("{}: {e}", account.label);
                } else {
                    eprintln!("{e}");
                }
            }
        }
    }

    /// Cancel each target account's booking for `session_id`, reusing this
    /// client for its own account. Reports each account's outcome.
    fn cancel_for_all(&self, session_id: &str, targets: &[Account]) {
        let multi = targets.len() > 1;

        for account in targets {
            if multi {
                println!("--- {} ---", account.label);
            }

            let outcome = if same_identity(account, &self.account) {
                self.cancel_session_booking(session_id)
            } else {
                match self.authed_client_for(account) {
                    Ok(client) => client.cancel_session_booking(session_id),
                    Err(e) => Err(anyhow!("authentication failed: {e}")),
                }
            };

            match outcome {
                Ok(Some(id)) => println!("Cancelled booking {id} for {}.", account.label),
                Ok(None) => println!("No booking for {} on this session.", account.label),
                Err(e) => eprintln!("{}: {e}", account.label),
            }
        }
    }

    /// Resolve the session to book: the provided id, or an interactive pick
    /// (waiting for a matching session to appear, then confirming). Returns
    /// `None` when the user declines the confirmation.
    fn resolve_book_session(&self, session_id: Option<String>) -> Result<Option<Session>> {
        if let Some(id) = session_id {
            return Ok(Some(Session::from_id(id)));
        }

        let deadline = Instant::now() + Duration::from_secs(self.config.retry_duration);
        let session = loop {
            info!("Searching for target session...");
            if let Some(session) = self.find_target_session()? {
                break session;
            }
            if Instant::now() >= deadline {
                return Err(anyhow!("Session not found after retries."));
            }
            println!(
                "No matching session yet. Retrying in {}s...",
                self.config.retry_interval
            );
            thread::sleep(Duration::from_secs(self.config.retry_interval));
        };

        let confirmed = Confirm::new(&format!("Book '{session}'?"))
            .with_default(true)
            .prompt()?;

        if !confirmed {
            println!("Booking cancelled.");
            return Ok(None);
        }

        Ok(Some(session))
    }

    pub fn run_book(&self, session_id: Option<String>, for_arg: Option<&str>) -> Result<()> {
        let targets = self.resolve_targets(for_arg, "Book for whom?")?;

        let Some(session) = self.resolve_book_session(session_id)? else {
            return Ok(());
        };

        self.book_for_all(&session, &targets);
        Ok(())
    }

    pub fn run_prebook(
        &self,
        session_id: Option<String>,
        when: Option<String>,
        for_arg: Option<&str>,
    ) -> Result<()> {
        // Step 1: choose who to book for.
        let targets = self.resolve_targets(for_arg, "Book for whom?")?;

        // Step 2: pick a session (or use the provided ID directly)
        let session = match session_id {
            Some(id) => Session::from_id(id),
            None => {
                if let Some(s) = self.find_target_session()? {
                    s
                } else {
                    let id = Text::new("No sessions found. Enter session ID manually:").prompt()?;
                    Session::from_id(id)
                }
            }
        };

        // Step 3: resolve target time
        let when_str = match when {
            Some(w) => w,
            None => Text::new("When to book? (HH:MM or YYYY-MM-DD HH:MM, local time):").prompt()?,
        };
        let target = parse_when(&when_str)?;
        let now = Local::now();

        if target <= now {
            return Err(anyhow!("Target time is already in the past"));
        }

        let wait = (target - now)
            .to_std()
            .map_err(|e| anyhow!("Duration error: {e}"))?;

        println!(
            "Will book '{}' at {}. Waiting...",
            session,
            target.format("%Y-%m-%d %H:%M:%S")
        );
        thread::sleep(wait);
        println!("Target time reached. Booking now...");

        // Step 4: book for every target once the slot opens
        self.book_for_all(&session, &targets);
        Ok(())
    }

    pub fn run_manage_bookings(&self, for_arg: Option<&str>) -> Result<()> {
        let bookings = self.list_bookings()?;

        if bookings.is_empty() {
            println!("No upcoming bookings found.");
            return Ok(());
        }

        let booking = Select::new("Select a booking:", bookings)
            .with_tabular_columns(left_columns(4))
            .prompt()?;

        let booking_action = Select::new(
            &format!("What would you like to do with '{booking}'?"),
            vec![BookingAction::ViewInfo, BookingAction::Cancel],
        )
        .prompt()?;

        match booking_action {
            BookingAction::ViewInfo => {
                let detail = self.get_session(&booking.session_id)?;
                for line in detail.display_lines() {
                    println!("{line}");
                }
            }
            BookingAction::Cancel => {
                // Choose who to cancel for (prompts only when extra users exist).
                let targets = self.resolve_targets(for_arg, "Cancel for whom?")?;

                let prompt = if targets.len() > 1 {
                    let labels: Vec<&str> = targets.iter().map(|a| a.label.as_str()).collect();
                    format!("Cancel '{booking}' for {}?", labels.join(", "))
                } else {
                    format!("Cancel '{booking}'?")
                };

                let confirmed = Confirm::new(&prompt).with_default(false).prompt()?;

                if !confirmed {
                    println!("Cancellation aborted.");
                    return Ok(());
                }

                self.cancel_for_all(&booking.session_id, &targets);
            }
        }

        Ok(())
    }

    pub fn run_previous_sessions(&self) -> Result<()> {
        let mut bookings = self.list_previous_bookings()?;
        // Past sessions read best most-recent-first, the reverse of the chronological order `list_previous_bookings` hands back.
        bookings.reverse();

        if bookings.is_empty() {
            println!("No previous sessions found.");
            return Ok(());
        }

        let booking = Select::new("Select a previous session:", bookings)
            .with_tabular_columns(left_columns(4))
            .prompt()?;

        let detail = self.get_session(&booking.session_id)?;
        for line in detail.display_lines() {
            println!("{line}");
        }

        Ok(())
    }

    /// Gather every target account's upcoming bookings as calendar events,
    /// reusing this (already authenticated) client for its own account.
    ///
    /// Follows [`book_for_all`](Self::book_for_all): one account's failure is
    /// reported and the rest still export, rather than losing the whole file.
    fn export_events(&self, targets: &[Account]) -> Vec<CalendarEvent> {
        // The label only earns its place in the summary when the file mixes
        // several people's sessions.
        let multi = targets.len() > 1;
        let mut events = Vec::new();

        for account in targets {
            let label = multi.then_some(account.label.as_str());

            let result = if same_identity(account, &self.account) {
                self.booking_events(label)
            } else {
                match self.authed_client_for(account) {
                    Ok(client) => client.booking_events(label),
                    Err(e) => Err(anyhow!("authentication failed: {e}")),
                }
            };

            match result {
                Ok(mut account_events) => events.append(&mut account_events),
                Err(e) => eprintln!("{}: {e}", account.label),
            }
        }

        events
    }

    /// Write upcoming bookings to `output` as an iCalendar (`.ics`) file, ready
    /// to import into a calendar app.
    pub fn run_export(&self, output: Option<String>, for_arg: Option<&str>) -> Result<()> {
        let targets = self.resolve_targets(for_arg, "Export whose sessions?")?;
        let path = output.unwrap_or_else(|| ical::DEFAULT_FILE_NAME.to_string());

        let events = self.export_events(&targets);

        if events.is_empty() {
            println!("No upcoming bookings to export.");
            return Ok(());
        }

        let calendar = ical::build_calendar(ical::CALENDAR_NAME, &events, Utc::now());
        std::fs::write(&path, calendar)
            .map_err(|e| anyhow!("Failed to write calendar file '{path}': {e}"))?;

        println!("Exported {} session(s) to {path}.", events.len());
        Ok(())
    }

    pub fn compare_sessions(
        &self,
        session_id_a: &str,
        session_id_b: &str,
    ) -> Result<SessionComparison> {
        let a = self.get_session(session_id_a)?;
        let b = self.get_session(session_id_b)?;

        let names_a: HashSet<String> = a
            .attendees
            .iter()
            .filter_map(|att| att.full_name.clone())
            .collect();
        let names_b: HashSet<String> = b
            .attendees
            .iter()
            .filter_map(|att| att.full_name.clone())
            .collect();

        let mut in_both: Vec<String> = names_a.intersection(&names_b).cloned().collect();
        let mut only_in_a: Vec<String> = names_a.difference(&names_b).cloned().collect();
        let mut only_in_b: Vec<String> = names_b.difference(&names_a).cloned().collect();

        in_both.sort();
        only_in_a.sort();
        only_in_b.sort();

        Ok(SessionComparison {
            session_a: a,
            session_b: b,
            in_both,
            only_in_a,
            only_in_b,
        })
    }

    /// Build a session list with booked sessions sorted first.
    fn sessions_booked_first(&self) -> Result<Vec<Session>> {
        let mut sessions = self.list_sessions()?;
        let booked_ids: HashSet<String> = self
            .list_bookings()?
            .into_iter()
            .map(|b| b.session_id)
            .collect();
        sessions.sort_by_key(|s| !booked_ids.contains(&s.id));
        Ok(sessions)
    }

    pub fn run_compare(
        &self,
        session_id_a: Option<String>,
        session_id_b: Option<String>,
    ) -> Result<()> {
        let id_a = if let Some(id) = session_id_a {
            id
        } else {
            let sessions = self.sessions_booked_first()?;
            if sessions.is_empty() {
                return Err(anyhow!("No sessions available"));
            }
            let s = Select::new("Select session A:", sessions)
                .with_tabular_columns(left_columns(3))
                .prompt()?;
            s.id
        };

        let id_b = if let Some(id) = session_id_b {
            id
        } else {
            let sessions = self
                .sessions_booked_first()?
                .into_iter()
                .filter(|s| s.id != id_a)
                .collect::<Vec<_>>();
            if sessions.is_empty() {
                return Err(anyhow!("No other sessions available"));
            }
            let s = Select::new("Select session B:", sessions)
                .with_tabular_columns(left_columns(3))
                .prompt()?;
            s.id
        };

        let comparison = self.compare_sessions(&id_a, &id_b)?;
        for line in comparison.display_lines() {
            println!("{line}");
        }

        Ok(())
    }

    pub fn run(&mut self) -> Result<()> {
        self.authenticate()?;

        let action = Select::new(
            "What would you like to do?",
            vec![
                Action::Book,
                Action::PreBook,
                Action::ManageBookings,
                Action::PreviousSessions,
                Action::Compare,
                Action::Export,
            ],
        )
        .prompt()?;

        match action {
            Action::Book => self.run_book(None, None),
            Action::PreBook => self.run_prebook(None, None, None),
            Action::ManageBookings => self.run_manage_bookings(None),
            Action::PreviousSessions => self.run_previous_sessions(),
            Action::Compare => self.run_compare(None, None),
            Action::Export => {
                let path = Text::new("Write the calendar file to:")
                    .with_default(ical::DEFAULT_FILE_NAME)
                    .prompt()?;
                self.run_export(Some(path), None)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: &str = "deadbeef0000000000000001";

    #[test]
    fn accepts_booking_record_with_id() {
        // The captured success shape: a booking record with `_id`, no `status`.
        let body = json!({"_id": "deadbeef", "isPresent": "yes"});
        assert!(interpret_book_response(body, Some(ME)).is_ok());
    }

    #[test]
    fn accepts_status_success() {
        // The observed success shape from the live API: `status: "success"`,
        // with no `_id`. This must not be treated as a failure.
        let body = json!({"status": "success", "message": "success"});
        assert!(interpret_book_response(body, Some(ME)).is_ok());
    }

    #[test]
    fn accepts_body_without_status() {
        // No explicit failure status -> accepted rather than dropped.
        let body = json!({"foo": "bar"});
        assert!(interpret_book_response(body, Some(ME)).is_ok());
    }

    #[test]
    fn reports_waiting_list_as_unconfirmed() {
        // Queued on a full session: accepted, but no spot held.
        let body = json!({
            "status": "success",
            "session": {"maybeParticipants": ["other", ME], "yesParticipants": []}
        });
        assert!(matches!(
            interpret_book_response(body, Some(ME)),
            Err(BookError::WaitingList)
        ));
    }

    #[test]
    fn detects_waiting_list_in_every_echoed_shape() {
        // Top-level list, and `session`/`sessions` as object or array.
        for body in [
            json!({"maybeParticipants": [ME]}),
            json!({"session": {"maybeParticipants": [ME]}}),
            json!({"session": [{"maybeParticipants": [ME]}]}),
            json!({"sessions": [{"maybeParticipants": ["other"]}, {"maybeParticipants": [ME]}]}),
        ] {
            assert!(
                matches!(
                    interpret_book_response(body.clone(), Some(ME)),
                    Err(BookError::WaitingList)
                ),
                "missed waiting list in {body}"
            );
        }
    }

    #[test]
    fn confirmed_participant_is_not_waitlisted() {
        // Somebody else queued, and we hold a real spot: a genuine success.
        let body = json!({
            "_id": "booking",
            "session": {"maybeParticipants": ["other"], "yesParticipants": [ME]}
        });
        assert!(interpret_book_response(body, Some(ME)).is_ok());
    }

    #[test]
    fn rejects_no_credits_despite_200() {
        // 200 OK but the member has hit their reservation limit.
        let body = json!({
            "status": "noCredits",
            "message": "L\u{2019}adh\u{e9}rent a atteint la limite de ses r\u{e9}servations autoris\u{e9}es."
        });
        match interpret_book_response(body, Some(ME)) {
            Err(BookError::Rejected { status, message }) => {
                assert_eq!(status, "noCredits");
                assert!(message.contains("limite"));
            }
            other => panic!("expected Rejected, got {other:?}"),
        }
    }

    fn account(label: &str, email: &str) -> Account {
        Account {
            label: label.to_string(),
            email: email.to_string(),
            password: "p".to_string(),
            custom_id: "club1".to_string(),
            discord_id: None,
        }
    }

    fn client_with(users: Vec<Account>) -> MonClubClient {
        let config = Config {
            email: "owner@x.com".to_string(),
            password: "p".to_string(),
            custom_id: "club1".to_string(),
            base_url: "https://example.invalid".to_string(),
            latitude: None,
            longitude: None,
            retry_duration: 1,
            retry_interval: 1,
            discord_token: None,
            discord_owner_id: Some(1),
            new_sessions_channel_id: None,
            new_sessions_poll_interval: 60,
            booking_window_hours: 144,
            watch_poll_interval: 60,
            watches_file: std::path::PathBuf::from("watches.json"),
            users,
        };
        MonClubClient::new(config)
    }

    #[test]
    fn resolve_targets_for_flag_resolves_labels() {
        let client = client_with(vec![account("tom", "tom@x.com")]);
        let targets = client.resolve_targets(Some("tom"), "x").unwrap();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].label, "tom");
    }

    #[test]
    fn resolve_targets_for_flag_multiple_and_dedup() {
        let client = client_with(vec![account("tom", "tom@x.com")]);
        // "me" is the primary label; the repeated "tom" is de-duplicated.
        let targets = client.resolve_targets(Some("me, tom, tom"), "x").unwrap();
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].label, "me");
        assert_eq!(targets[1].label, "tom");
    }

    #[test]
    fn resolve_targets_for_flag_unknown_label_errors() {
        let client = client_with(vec![account("tom", "tom@x.com")]);
        assert!(client.resolve_targets(Some("ghost"), "x").is_err());
    }

    #[test]
    fn resolve_targets_single_account_skips_prompt() {
        // No extra users and no flag -> primary account, without prompting.
        let client = client_with(vec![]);
        let targets = client.resolve_targets(None, "x").unwrap();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].label, "me");
    }

    #[test]
    fn resolve_targets_duplicate_self_entry_skips_prompt() {
        // A users.json entry that is really the primary account (same email)
        // collapses to one identity -> no prompt, books as "me".
        let client = client_with(vec![account("tom", "owner@x.com")]);
        let targets = client.resolve_targets(None, "x").unwrap();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].label, "me");
    }

    #[test]
    fn resolve_targets_for_flag_collapses_same_identity() {
        // "me" and a users.json alias for the same email -> a single target.
        let client = client_with(vec![account("tom", "owner@x.com")]);
        let targets = client.resolve_targets(Some("me,tom"), "x").unwrap();
        assert_eq!(targets.len(), 1);
    }

    fn session(name: &str, date: Option<&str>, time: Option<&str>) -> Session {
        Session {
            id: format!("id-{name}"),
            name: Some(name.to_string()),
            date: date.map(str::to_string),
            time: time.map(str::to_string),
            yes_participants: vec![],
            total_capacity: None,
        }
    }

    /// The ordering `list_sessions` and `fetch_bookings` apply to their results.
    fn sorted_names(mut sessions: Vec<Session>) -> Vec<String> {
        sessions.sort_by(|a, b| a.sort_key().cmp(&b.sort_key()));
        sessions
            .into_iter()
            .map(|s| s.name.unwrap_or_default())
            .collect()
    }

    #[test]
    fn sorts_sessions_chronologically() {
        // The API returns no particular order; the picker must show the soonest session first.
        let names = sorted_names(vec![
            session("wed", Some("2026-07-22T00:00:00.000Z"), Some("19H30")),
            session("mon", Some("2026-07-20T00:00:00.000Z"), Some("20H00")),
            session("thu", Some("2026-07-23T00:00:00.000Z"), Some("19H30")),
        ]);
        assert_eq!(names, ["mon", "wed", "thu"]);
    }

    #[test]
    fn breaks_same_day_ties_by_time() {
        // Two sessions on one day sort by start time, not by arrival order.
        let names = sorted_names(vec![
            session("evening", Some("2026-07-20T00:00:00.000Z"), Some("20H00")),
            session("morning", Some("2026-07-20T00:00:00.000Z"), Some("08H00")),
        ]);
        assert_eq!(names, ["morning", "evening"]);
    }

    #[test]
    fn sorts_dateless_sessions_last() {
        // A missing date must not sort as an empty string and jump to the top.
        let names = sorted_names(vec![
            session("undated", None, None),
            session("dated", Some("2026-07-20T00:00:00.000Z"), Some("20H00")),
        ]);
        assert_eq!(names, ["dated", "undated"]);
    }

    #[test]
    fn session_display_labels_count_as_booked() {
        // "17/24" alone reads equally well as remaining slots; the suffix pins it to slots taken.
        let mut s = session("beach", Some("2026-07-22T00:00:00.000Z"), Some("19H30"));
        s.total_capacity = Some(24);
        s.yes_participants = (0..17).map(|i| i.to_string()).collect();
        assert_eq!(s.to_string(), "beach | 2026-07-22 | 19H30 | 17/24 booked");
    }

    #[test]
    fn session_display_keeps_overbooked_count() {
        // The live API does return counts above capacity; render them as-is rather than clamping or flipping to a negative remainder.
        let mut s = session("loisir", Some("2026-07-20T00:00:00.000Z"), Some("20H00"));
        s.total_capacity = Some(36);
        s.yes_participants = (0..37).map(|i| i.to_string()).collect();
        assert!(s.to_string().ends_with("37/36 booked"));
    }

    #[test]
    fn booking_display_ignores_deleted_attendees() {
        // `/bookings/user` returns cancelled attendees with `deleted: true`; they must not inflate the booked count.
        let attendee = |deleted: bool| SessionAttendee {
            full_name: Some("someone".to_string()),
            deleted,
        };
        let booking = Booking {
            id: "b1".to_string(),
            session_id: "s1".to_string(),
            session: vec![BookingSession {
                attendees: vec![attendee(false), attendee(true), attendee(false)],
                total_capacity: Some(24),
                ..booking_session()
            }],
        };
        assert_eq!(
            booking.to_string(),
            "beach | 2026-07-23 | 19H30 | 2/24 booked"
        );
    }

    /// A booked session as `/bookings/user` returns it: the start instant in
    /// UTC, wall-clock start/end, and a flat address.
    fn booking_session() -> BookingSession {
        BookingSession {
            name: Some("beach".to_string()),
            date: Some("2026-07-23T00:00:00.000Z".to_string()),
            time: Some("19H30".to_string()),
            end_time: Some("21H00".to_string()),
            attendees: vec![],
            total_capacity: Some(24),
            coachs: None,
            address: Some("1 rue Lacretelle".to_string()),
            zip_code: Some("75015".to_string()),
            city: Some("Paris 15".to_string()),
        }
    }

    fn booking_with(session: BookingSession) -> Booking {
        Booking {
            id: "b1".to_string(),
            session_id: "s1".to_string(),
            session: vec![session],
        }
    }

    #[test]
    fn maps_a_booking_to_a_calendar_event() {
        let event = booking_with(booking_session())
            .to_calendar_event(None)
            .expect("start instant is readable");

        assert_eq!(event.uid, "s1@monclub-bot");
        assert_eq!(event.summary, "beach");
        // The start comes from the UTC instant, the end from the wall-clock
        // length (19H30 -> 21H00 is 90 minutes), so the local offset cancels out.
        assert_eq!(event.start.to_rfc3339(), "2026-07-23T00:00:00+00:00");
        assert_eq!(event.end.to_rfc3339(), "2026-07-23T01:30:00+00:00");
        assert_eq!(
            event.location.as_deref(),
            Some("1 rue Lacretelle, 75015, Paris 15")
        );
    }

    #[test]
    fn labels_events_when_a_file_mixes_accounts() {
        // Without the label two people booked on one session would collide on
        // the same UID, and a calendar app would keep only one of them.
        let event = booking_with(booking_session())
            .to_calendar_event(Some("Tom P"))
            .expect("start instant is readable");

        assert_eq!(event.uid, "s1-tom-p@monclub-bot");
        assert_eq!(event.summary, "[Tom P] beach");
    }

    #[test]
    fn skips_a_booking_without_a_readable_start() {
        // No date at all, and a date the API never returns: neither can be placed
        // on a calendar, so they are dropped rather than exported at epoch.
        for date in [None, Some("2026-07-23".to_string())] {
            let session = BookingSession {
                date,
                ..booking_session()
            };
            assert!(booking_with(session).to_calendar_event(None).is_none());
        }

        // A booking whose `session` array came back empty has nothing to export.
        let empty = Booking {
            id: "b1".to_string(),
            session_id: "s1".to_string(),
            session: vec![],
        };
        assert!(empty.to_calendar_event(None).is_none());
    }

    #[test]
    fn lists_the_coaches_and_participants_in_the_description() {
        let coach = |name: &str| SessionCoach {
            full_name: Some(name.to_string()),
        };
        let attendee = |name: &str, deleted: bool| SessionAttendee {
            full_name: Some(name.to_string()),
            deleted,
        };

        let session = BookingSession {
            // The API pads the coach list with blank entries.
            coachs: Some(vec![coach("Jean Dupont"), coach(""), coach("Marie Curie")]),
            // A cancelled attendee stays in the payload as `deleted`.
            attendees: vec![
                attendee("Alice Martin", false),
                attendee("Bob Cancelled", true),
                attendee("Chloe Durand", false),
            ],
            ..booking_session()
        };

        let description = booking_with(session)
            .to_calendar_event(None)
            .unwrap()
            .description
            .expect("description is always set");

        assert_eq!(
            description,
            "2/24 booked\n\
             Coaches: Jean Dupont, Marie Curie\n\
             \n\
             Participants:\n\
             1. Alice Martin\n\
             2. Chloe Durand\n\
             \n\
             Session id: s1"
        );
    }

    #[test]
    fn reads_the_export_fields_off_a_real_bookings_payload() {
        // The shape `/bookings/user` actually returns, so the serde renames stay
        // honest: `place` is a bare id here (the venue lives in the flat
        // address fields), and the coach list is padded with a blank entry.
        let payload = json!([{
            "_id": "booking1",
            "sessionId": "session1",
            "session": [{
                "sessionName": "Cool & Mixte - Dimanche",
                "date": "2025-12-14T08:00:00.000Z",
                "time": "09H00",
                "endTime": "15H00",
                "place": "deadbeef0000000000000178",
                "address": "Centre Sportif Micheline Ostermeyer",
                "zipCode": "75018",
                "city": "Paris 18",
                "totalQuantityFree": 21,
                "coachs": [
                    {"coachId": "c1", "fullName": "Jean Dupont", "email": "j@x.com", "phone": ""},
                    {"fullName": "", "email": "", "phone": ""}
                ],
                "attendees": [
                    {"userId": "u1", "memberNumber": 1159, "fullName": "Alice Martin", "deleted": false},
                    {"userId": "u2", "memberNumber": 248, "fullName": "Bob Cancelled", "deleted": true}
                ]
            }]
        }]);

        let bookings: Vec<Booking> = deserialize_array(payload).expect("payload deserializes");
        let event = bookings[0]
            .to_calendar_event(None)
            .expect("start instant is readable");

        assert_eq!(event.summary, "Cool & Mixte - Dimanche");
        assert_eq!(
            event.location.as_deref(),
            Some("Centre Sportif Micheline Ostermeyer, 75018, Paris 18")
        );
        // 09H00 to 15H00 is six hours, whatever the exporting machine's timezone.
        assert_eq!(event.end - event.start, chrono::TimeDelta::hours(6));

        let description = event.description.unwrap();
        assert!(description.contains("1/21 booked"));
        assert!(description.contains("Coach: Jean Dupont"));
        assert!(description.contains("1. Alice Martin"));
        assert!(!description.contains("Bob Cancelled"));
    }

    #[test]
    fn names_a_single_coach_in_the_singular() {
        let session = BookingSession {
            coachs: Some(vec![SessionCoach {
                full_name: Some("Jean Dupont".to_string()),
            }]),
            ..booking_session()
        };

        let description = booking_with(session)
            .to_calendar_event(None)
            .unwrap()
            .description
            .unwrap();

        assert!(description.contains("Coach: Jean Dupont"));
    }

    #[test]
    fn drops_the_coach_and_participant_sections_when_empty() {
        // Sessions do come back with no coach and an empty attendees list; the
        // headings must not be left dangling over nothing.
        let description = booking_with(booking_session())
            .to_calendar_event(None)
            .unwrap()
            .description
            .unwrap();

        assert_eq!(description, "0/24 booked\n\nSession id: s1");
    }

    #[test]
    fn omits_the_location_when_no_address_is_returned() {
        // Some bookings come back with blank address fields.
        let session = BookingSession {
            address: Some(String::new()),
            zip_code: None,
            city: None,
            ..booking_session()
        };
        assert!(
            booking_with(session)
                .to_calendar_event(None)
                .unwrap()
                .location
                .is_none()
        );
    }

    #[test]
    fn booking_without_session_still_renders() {
        // A booking whose `session` array came back empty falls back to the session id rather than panicking on `first()`.
        let booking = Booking {
            id: "b1".to_string(),
            session_id: "s1".to_string(),
            session: vec![],
        };
        assert_eq!(booking.to_string(), "s1 | ? | ? | ?");
    }

    fn detail(capacity: Option<u32>, booked: usize) -> SessionDetail {
        serde_json::from_value(json!({
            "_id": "s1",
            "totalQuantityFree": capacity,
            "yesParticipants": vec!["x"; booked],
        }))
        .expect("valid session detail")
    }

    #[test]
    fn counts_free_spots() {
        assert_eq!(detail(Some(24), 20).free_spots(), Some(4));
        assert_eq!(detail(Some(24), 24).free_spots(), Some(0));
    }

    #[test]
    fn saturates_free_spots_when_overbooked() {
        // The live API can list more participants than capacity.
        assert_eq!(detail(Some(24), 30).free_spots(), Some(0));
    }

    #[test]
    fn has_no_free_spot_count_without_capacity() {
        assert_eq!(detail(None, 3).free_spots(), None);
    }
}
