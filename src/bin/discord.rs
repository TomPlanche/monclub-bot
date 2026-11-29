use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Local, Utc};
use monclub_bot::client::{
    BookError, Booking, MonClubClient, Session, SessionComparison, SessionDetail, parse_when,
};
use monclub_bot::config::{Account, Config, same_identity};
use monclub_bot::ical::{self, CalendarEvent};
use monclub_bot::logging;
use monclub_bot::watches::{Watch, WatchKind, WatchStore};
use poise::serenity_prelude::{self as serenity, AutocompleteChoice};
use tracing::info;

struct Data {
    config: Config,
    owner_id: Option<serenity::UserId>,
    /// Pending `/notify`, `/notifyspot` and `/watchbook` watches, saved to disk.
    watches: Arc<WatchStore>,
}

type Error = Box<dyn std::error::Error + Send + Sync>;
type Context<'a> = poise::Context<'a, Data, Error>;

fn is_owner(ctx: &Context<'_>) -> bool {
    match ctx.data().owner_id {
        None => true,
        Some(owner_id) => ctx.author().id == owner_id,
    }
}

/// Reject a command with an "Unauthorized." reply unless the caller is the owner.
macro_rules! ensure_owner {
    ($ctx:expr) => {
        if !is_owner(&$ctx) {
            $ctx.say("Unauthorized.").await?;
            return Ok(());
        }
    };
}

/// Build an authenticated client on the blocking pool and run `f` against it.
///
/// Every command repeats the same three steps (new client, authenticate,
/// call); this centralises them and folds the join error into the result.
async fn with_client<T, F>(config: Config, f: F) -> anyhow::Result<T>
where
    T: Send + 'static,
    F: FnOnce(&MonClubClient) -> anyhow::Result<T> + Send + 'static,
{
    tokio::task::spawn_blocking(move || {
        let mut client = MonClubClient::new(config);
        client.authenticate()?;
        f(&client)
    })
    .await?
}

/// Like [`with_client`], but authenticates as a specific `account` rather than
/// the primary one. Used to book/cancel on behalf of other linked users.
async fn with_account<T, F>(config: Config, account: Account, f: F) -> anyhow::Result<T>
where
    T: Send + 'static,
    F: FnOnce(&MonClubClient) -> anyhow::Result<T> + Send + 'static,
{
    tokio::task::spawn_blocking(move || {
        let mut client = MonClubClient::with_account(config, account);
        client.authenticate()?;
        f(&client)
    })
    .await?
}

/// Extract a Discord user id from a mention token like `<@123>` or `<@!123>`.
fn parse_mention(token: &str) -> Option<u64> {
    let inner = token.strip_prefix("<@")?.strip_suffix('>')?;
    let inner = inner.strip_prefix('!').unwrap_or(inner);
    inner.parse().ok()
}

/// Whether a token means "every configured account": `@everyone`, `everyone`,
/// or `all` (case-insensitive).
fn is_everyone(token: &str) -> bool {
    let t = token.trim_start_matches('@');
    t.eq_ignore_ascii_case("everyone") || t.eq_ignore_ascii_case("all")
}

/// Resolve the optional `users` argument to the accounts a command should act
/// on.
///
/// When `users` is absent or blank, targets the caller's own linked account,
/// falling back to the primary account when the caller is not explicitly
/// linked. `@everyone` (or `everyone`/`all`) targets every configured account.
/// Otherwise each whitespace-separated token is resolved as a Discord mention
/// (`<@id>`), a raw Discord id, or an account label. Duplicates (same
/// `MonClub` identity) are removed. Returns an error naming any unresolved token.
fn resolve_targets(ctx: &Context<'_>, users: Option<&str>) -> Result<Vec<Account>, String> {
    let config = &ctx.data().config;

    let tokens: Vec<&str> = users
        .map(|s| s.split_whitespace().collect())
        .unwrap_or_default();

    if tokens.is_empty() {
        let caller = ctx.author().id.get();
        let account = config
            .account_for_discord(caller)
            .unwrap_or_else(|| config.primary_account());
        return Ok(vec![account]);
    }

    // `@everyone` expands to every distinct configured account.
    if tokens.iter().any(|t| is_everyone(t)) {
        return Ok(config.distinct_accounts());
    }

    let mut resolved: Vec<Account> = Vec::new();
    let mut unresolved: Vec<String> = Vec::new();

    for token in tokens {
        let account = parse_mention(token)
            .or_else(|| token.parse::<u64>().ok())
            .and_then(|id| config.account_for_discord(id))
            .or_else(|| config.account_for_label(token));

        match account {
            // De-duplicate when the same person is named twice.
            Some(a) if !resolved.iter().any(|r| same_identity(r, &a)) => resolved.push(a),
            Some(_) => {}
            None => unresolved.push(token.to_string()),
        }
    }

    if !unresolved.is_empty() {
        return Err(format!(
            "No linked MonClub account for: {}",
            unresolved.join(", ")
        ));
    }

    Ok(resolved)
}

/// Render an optional ping prefix for background messages, so the person who
/// asked for the booking is notified rather than just the channel.
fn mention_prefix(mention: Option<serenity::UserId>) -> String {
    mention.map_or_else(String::new, |id| format!("<@{id}> "))
}

/// Retry booking `session_id` in the background until the slot opens or the
/// deadline passes, posting the outcome to `channel_id` (pinging `mention` when
/// set). Retry pacing comes from `config`.
async fn retry_book(
    http: Arc<serenity::Http>,
    channel_id: serenity::ChannelId,
    mention: Option<serenity::UserId>,
    config: Config,
    account: Account,
    session_id: String,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(config.retry_duration);
    let retry_interval = config.retry_interval;
    let label = account.label.clone();
    let ping = mention_prefix(mention);

    loop {
        let sid = session_id.clone();
        let result = with_account(config.clone(), account.clone(), move |c| {
            Ok(c.book_session(&Session::from_id(sid)))
        })
        .await;

        match result {
            Ok(Ok(_)) => {
                let _ = channel_id
                    .say(&http, format!("{ping}Booked `{session_id}` for {label}."))
                    .await;
                return;
            }
            Ok(Err(BookError::SlotNotOpen(_))) => {
                if tokio::time::Instant::now() >= deadline {
                    let _ = channel_id
                        .say(&http, format!("{ping}Booking window expired for {label}."))
                        .await;
                    return;
                }
                tokio::time::sleep(Duration::from_secs(retry_interval)).await;
            }
            // Full: queued on the waiting list, no spot held. Waiting for a
            // cancellation is `/watchbook`'s job, not this short retry burst.
            Ok(Err(BookError::WaitingList)) => {
                let _ = channel_id
                    .say(
                        &http,
                        format!(
                            "{ping}`{session_id}` is full: {label} only made the waiting list, \
                             with no spot held. Use `/watchbook` to grab one automatically if \
                             somebody unbooks."
                        ),
                    )
                    .await;
                return;
            }
            // A rejection (e.g. no credits) won't clear by retrying: stop and
            // report its message.
            Ok(Err(e @ BookError::Rejected { .. })) => {
                let _ = channel_id
                    .say(&http, format!("{ping}Booking failed for {label}: {e}"))
                    .await;
                return;
            }
            _ => {
                let _ = channel_id
                    .say(
                        &http,
                        format!("{ping}Booking failed for {label} with an unexpected error."),
                    )
                    .await;
                return;
            }
        }
    }
}

/// Whether a soft rejection from the booking endpoint is permanent, i.e. no
/// amount of waiting will make it succeed.
///
/// The endpoint answers 200 with a `status` for several distinct situations,
/// and a *full* session is one of them: that one clears as soon as somebody
/// unbooks, which is exactly what `/watchbook` waits for. Only statuses known to
/// be about the member rather than the session are treated as permanent, so an
/// unrecognised status is retried rather than silently abandoning the watch.
fn is_permanent_rejection(status: &str) -> bool {
    const PERMANENT: [&str; 3] = ["nocredits", "nocredit", "nomembership"];

    let normalised: String = status
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();

    PERMANENT.contains(&normalised.as_str())
}

/// Stop a watch after this many failures in a row rather than hammering a
/// broken endpoint for days.
const MAX_CONSECUTIVE_ERRORS: u32 = 5;

/// Post a watch update, logging rather than silently dropping a failed send: a
/// watch runs unattended for days, with no reply slot to fall back on.
async fn post_watch_update(http: &serenity::Http, channel_id: serenity::ChannelId, msg: String) {
    if let Err(e) = channel_id.say(http, msg).await {
        tracing::warn!("Failed to post watch message: {e}");
    }
}

/// One account's `/watchbook` task: wait for the booking window, then keep
/// trying until the booking lands or the session starts.
struct WatchBook {
    http: Arc<serenity::Http>,
    channel_id: serenity::ChannelId,
    /// Who to ping with the outcome.
    mention: serenity::UserId,
    config: Config,
    account: Account,
    session_id: String,
    /// The session's display name, for readable messages.
    label: String,
    /// How long until the booking window opens; zero when it already has.
    wait: Duration,
    /// Give up at this instant: the session's start, after which booking is moot.
    until: DateTime<Local>,
}

/// Book as soon as the session can be booked, waiting through both reasons it
/// currently can't: the window not being open yet, and the session being full.
///
/// Attempts the booking rather than reading the session's free capacity: a spot
/// freed by someone unbooking goes to whoever asks for it first, so asking is
/// both the detection and the claim. Attempts are paced by `retry_interval`
/// while the window is opening (a burst, bounded by `retry_duration`) and by the
/// much slower `watch_poll_interval` afterwards, when what we're waiting for is
/// a cancellation that may never come.
async fn watch_and_book(w: WatchBook) {
    let WatchBook {
        http,
        channel_id,
        mention,
        config,
        account,
        session_id,
        label,
        wait,
        until,
    } = w;

    let who = account.label.clone();
    let ping = mention_prefix(Some(mention));

    if !wait.is_zero() {
        tokio::time::sleep(wait).await;
    }

    // Right after the window opens the API may still answer 409, so poll fast
    // for `retry_duration`; past that, settle into the slow watch.
    let burst_until = tokio::time::Instant::now() + Duration::from_secs(config.retry_duration);
    let poll = Duration::from_secs(config.watch_poll_interval.max(1));
    let burst = Duration::from_secs(config.retry_interval.max(1));

    // Report a "still full" status once rather than on every poll.
    let mut announced_wait = false;
    let mut consecutive_errors = 0_u32;

    loop {
        if Local::now() >= until {
            let msg = format!("{ping}Stopped watching `{label}` for {who}: the session started.");
            post_watch_update(&http, channel_id, msg).await;
            return;
        }

        let sid = session_id.clone();
        let result = with_account(config.clone(), account.clone(), move |c| {
            Ok(c.book_session(&Session::from_id(sid)))
        })
        .await;

        // Set when the attempt failed for a reason worth waiting out.
        let mut waiting_reason: Option<String> = None;

        let delay = match result {
            Ok(Ok(_)) => {
                let msg = format!("{ping}Booked `{label}` for {who}.");
                post_watch_update(&http, channel_id, msg).await;
                return;
            }
            // Window not open yet.
            Ok(Err(BookError::SlotNotOpen(_))) => {
                consecutive_errors = 0;
                if tokio::time::Instant::now() < burst_until {
                    burst
                } else {
                    poll
                }
            }
            // Declined for a reason that waiting can't fix (e.g. no credits).
            Ok(Err(BookError::Rejected { status, message })) if is_permanent_rejection(&status) => {
                let msg = format!("{ping}Booking failed for {who}: {message} (`{status}`).");
                post_watch_update(&http, channel_id, msg).await;
                return;
            }
            // Full: the request was accepted but only queued us on the waiting
            // list, so there is still no spot. Exactly what this watch is for.
            Ok(Err(BookError::WaitingList)) => {
                consecutive_errors = 0;
                waiting_reason = Some(format!(
                    "`{label}` is full for {who}, so that attempt only made the waiting list."
                ));
                poll
            }
            // Declined for some other reason, quite possibly another way of
            // saying "full", which clears when somebody unbooks. Keep watching,
            // and surface the real status so an unexpected one is visible rather
            // than silent.
            Ok(Err(BookError::Rejected { status, message })) => {
                consecutive_errors = 0;
                waiting_reason = Some(format!(
                    "Can't book `{label}` for {who} yet: {message} (`{status}`)."
                ));
                poll
            }
            // Network or task failure: transient, so keep watching unless they
            // pile up.
            Ok(Err(BookError::Request(e))) => {
                consecutive_errors += 1;
                tracing::warn!("watchbook request failed for {who}: {e}");
                poll
            }
            Err(e) => {
                consecutive_errors += 1;
                tracing::warn!("watchbook attempt failed for {who}: {e}");
                poll
            }
        };

        // Say why we're still waiting once, not on every poll.
        if let Some(reason) = waiting_reason
            && !announced_wait
        {
            announced_wait = true;
            let secs = poll.as_secs();
            let msg = format!(
                "{ping}{reason} Retrying every {secs}s until the session starts, and I'll take a \
                 real spot the moment one frees up."
            );
            post_watch_update(&http, channel_id, msg).await;
        }

        if consecutive_errors >= MAX_CONSECUTIVE_ERRORS {
            let msg = format!(
                "{ping}Gave up watching `{label}` for {who} after {MAX_CONSECUTIVE_ERRORS} \
                 consecutive errors."
            );
            post_watch_update(&http, channel_id, msg).await;
            return;
        }

        tokio::time::sleep(delay).await;
    }
}

/// Spawn one background task per target that waits `wait`, then books
/// `session_id` with the usual retry behaviour, reporting into the invoking
/// channel. Used by `/prebook` to fire at a clock time.
fn spawn_scheduled_bookings(
    ctx: &Context<'_>,
    session_id: &str,
    targets: Vec<Account>,
    wait: Duration,
    mention: Option<serenity::UserId>,
) {
    for account in targets {
        let http = ctx.serenity_context().http.clone();
        let channel_id = ctx.channel_id();
        let config = ctx.data().config.clone();
        let session_id = session_id.to_string();

        tokio::spawn(async move {
            if !wait.is_zero() {
                tokio::time::sleep(wait).await;
            }
            retry_book(http, channel_id, mention, config, account, session_id).await;
        });
    }
}

/// Poll for newly available sessions and announce them in `channel_id`.
///
/// Runs forever on its own task. The first poll seeds the set of known session
/// ids without posting, so the channel isn't flooded with the entire current
/// listing at startup; only sessions that appear in a later poll are announced.
async fn watch_new_sessions(
    http: Arc<serenity::Http>,
    channel_id: serenity::ChannelId,
    config: Config,
    poll_interval: u64,
) {
    use std::collections::HashSet;

    let interval = Duration::from_secs(poll_interval.max(1));
    let mut known: Option<HashSet<String>> = None;

    if let Err(e) = channel_id.say(&http, "Looking for new sessions...").await {
        tracing::warn!("Failed to post watcher start message: {e}");
    }

    loop {
        let sessions = with_client(config.clone(), MonClubClient::list_sessions).await;

        match sessions {
            Ok(sessions) => {
                let current: HashSet<String> = sessions.iter().map(|s| s.id.clone()).collect();

                match &known {
                    // First successful poll: remember what's already there and
                    // stay quiet.
                    None => {
                        info!(count = current.len(), "Seeded new-session watcher");
                        known = Some(current);
                    }
                    Some(previous) => {
                        // `list_sessions` already returns sessions in
                        // chronological order, and `filter` preserves it.
                        let fresh = sessions.iter().filter(|s| !previous.contains(&s.id));

                        for s in fresh {
                            let msg = format!(
                                "New session available: {} (`{}`)",
                                format_session(s),
                                s.id
                            );
                            if let Err(e) = channel_id.say(&http, msg).await {
                                tracing::warn!("Failed to post new session: {e}");
                            }
                        }

                        known = Some(current);
                    }
                }
            }
            Err(e) => tracing::warn!("New-session watcher poll failed: {e}"),
        }

        tokio::time::sleep(interval).await;
    }
}

/// Parse a session `date` field into a local `DateTime`.
///
/// The API returns the session's start instant as an RFC 3339 UTC timestamp
/// (e.g. `2026-03-22T08:00:00.000Z`), so the local start time is derived from
/// that instant rather than the separate French `time` string (`09H00`).
fn parse_session_start(date: &str) -> Option<DateTime<Local>> {
    DateTime::parse_from_rfc3339(date)
        .ok()
        .map(|dt| dt.with_timezone(&Local))
}

/// Run a saved watch on its own task, and remove its record from `store` when
/// the task ends, whatever the outcome. A record whose task never ends (the bot
/// stops first) stays in the file and is started again at the next startup.
fn spawn_tracked<F>(store: Arc<WatchStore>, watch_id: u64, task: F)
where
    F: Future<Output = ()> + Send + 'static,
{
    tokio::spawn(async move {
        task.await;
        store.remove(watch_id);
    });
}

/// Wait until `wait` elapses, then ping `user_id` in `channel_id` to say the
/// session is now bookable. Spawned by `/notify`, and again at startup for a
/// saved `/notify` watch.
async fn alert_when_bookable(
    http: Arc<serenity::Http>,
    channel_id: serenity::ChannelId,
    user_id: serenity::UserId,
    session_id: String,
    label: String,
    wait: Duration,
) {
    tokio::time::sleep(wait).await;

    let msg = format!(
        "<@{user_id}> `{label}` (`{session_id}`) is now bookable: the booking window just \
         opened. Book it in the app.",
    );
    if let Err(e) = channel_id.say(&http, msg).await {
        tracing::warn!("Failed to post booking-window alert: {e}");
    }
}

/// One `/notifyspot` alert: watch a full session until a spot frees up.
struct SpotAlert {
    http: Arc<serenity::Http>,
    channel_id: serenity::ChannelId,
    /// Who to ping when a spot frees up.
    user_id: serenity::UserId,
    config: Config,
    session_id: String,
    /// The session's display name, for readable messages.
    label: String,
    /// Give up at this instant: the session's start, after which a spot is moot.
    until: DateTime<Local>,
}

/// Poll a full session every `watch_poll_interval` seconds and ping once when it
/// has a free spot. Alert only: unlike `/watchbook`, nothing is booked, so the
/// spot goes to whoever books it first.
///
/// Reads the session's free capacity instead of attempting a booking, since an
/// attempt on a full session would put the member on its waiting list.
async fn alert_when_spot_frees(a: SpotAlert) {
    let SpotAlert {
        http,
        channel_id,
        user_id,
        config,
        session_id,
        label,
        until,
    } = a;

    let poll = Duration::from_secs(config.watch_poll_interval.max(1));
    let ping = mention_prefix(Some(user_id));
    let mut consecutive_errors = 0_u32;

    loop {
        if Local::now() >= until {
            let msg = format!(
                "{ping}Stopped watching `{label}`: the session started and no spot freed up."
            );
            post_watch_update(&http, channel_id, msg).await;
            return;
        }

        let sid = session_id.clone();
        match with_client(config.clone(), move |c| c.get_session(&sid)).await {
            Ok(detail) => {
                consecutive_errors = 0;
                if let Some(free) = detail.free_spots()
                    && free > 0
                {
                    let msg = format!(
                        "{ping}A spot just freed up in `{label}` (`{session_id}`): {free} free \
                         now. Book it with `/book` or in the app before somebody else does."
                    );
                    post_watch_update(&http, channel_id, msg).await;
                    return;
                }
            }
            Err(e) => {
                consecutive_errors += 1;
                tracing::warn!("notifyspot poll failed for `{session_id}`: {e}");
            }
        }

        if consecutive_errors >= MAX_CONSECUTIVE_ERRORS {
            let msg = format!(
                "{ping}Gave up watching `{label}` after {MAX_CONSECUTIVE_ERRORS} consecutive \
                 errors."
            );
            post_watch_update(&http, channel_id, msg).await;
            return;
        }

        tokio::time::sleep(poll).await;
    }
}

fn format_session(s: &Session) -> String {
    let date = s.date.as_deref().and_then(|d| d.get(..10)).unwrap_or("?");
    format!(
        "{} | {} | {}",
        s.name.as_deref().unwrap_or(&s.id),
        date,
        s.time.as_deref().unwrap_or("?"),
    )
}

fn format_booking(b: &Booking) -> String {
    let s = b.session.first();
    let date = s
        .and_then(|s| s.date.as_deref())
        .and_then(|d| d.get(..10))
        .unwrap_or("?");
    format!(
        "{} | {} | {}",
        s.and_then(|s| s.name.as_deref()).unwrap_or(&b.session_id),
        date,
        s.and_then(|s| s.time.as_deref()).unwrap_or("?"),
    )
}

/// Send `lines` as one or more messages, splitting at Discord's 2000-character limit.
/// After `ctx.defer()`, the first call fills the deferred reply slot; subsequent calls
/// produce follow-up messages automatically.
async fn send_chunked(ctx: Context<'_>, lines: &[String]) -> Result<(), Error> {
    const LIMIT: usize = 1900; // stay safely under the 2000-char hard cap

    let mut chunk = String::new();
    for line in lines {
        let needed = if chunk.is_empty() {
            line.len()
        } else {
            1 + line.len()
        };
        if !chunk.is_empty() && chunk.len() + needed > LIMIT {
            ctx.say(std::mem::take(&mut chunk)).await?;
        }
        if !chunk.is_empty() {
            chunk.push('\n');
        }
        chunk.push_str(line);
    }
    if !chunk.is_empty() {
        ctx.say(chunk).await?;
    }
    Ok(())
}

async fn autocomplete_session(ctx: Context<'_>, partial: &str) -> Vec<AutocompleteChoice> {
    let config = ctx.data().config.clone();
    let partial = partial.to_lowercase();

    let sessions = with_client(config, MonClubClient::list_sessions)
        .await
        .unwrap_or_default();

    sessions
        .into_iter()
        .filter(|s| {
            partial.is_empty()
                || s.name
                    .as_deref()
                    .unwrap_or("")
                    .to_lowercase()
                    .contains(&partial)
        })
        .map(|s| AutocompleteChoice::new(format_session(&s), s.id))
        .take(25)
        .collect()
}

async fn autocomplete_booking(ctx: Context<'_>, partial: &str) -> Vec<AutocompleteChoice> {
    let config = ctx.data().config.clone();
    let partial = partial.to_lowercase();

    let bookings = with_client(config, MonClubClient::list_bookings)
        .await
        .unwrap_or_default();

    bookings
        .into_iter()
        .filter(|b| {
            partial.is_empty()
                || b.session
                    .first()
                    .and_then(|s| s.name.as_deref())
                    .unwrap_or("")
                    .to_lowercase()
                    .contains(&partial)
        })
        .map(|b| {
            // Encode both IDs in the value: "booking_id:session_id"
            let value = format!("{}:{}", b.id, b.session_id);
            AutocompleteChoice::new(format_booking(&b), value)
        })
        .take(25)
        .collect()
}

fn format_session_detail(d: &SessionDetail) -> Vec<String> {
    d.display_lines()
        .into_iter()
        .map(|line| {
            let mut parts = line.splitn(2, ": ");
            match (parts.next(), parts.next()) {
                (Some(key), Some(val)) => format!("**{key}:** {val}"),
                _ => line,
            }
        })
        .collect()
}

/// Show detailed info about one of your bookings
#[poise::command(slash_command)]
async fn booking(
    ctx: Context<'_>,
    #[description = "Booking to inspect"]
    #[autocomplete = "autocomplete_booking"]
    booking: String,
) -> Result<(), Error> {
    ensure_owner!(ctx);

    ctx.defer().await?;

    // Value format: "booking_id:session_id"
    let (_booking_id, session_id) = booking
        .split_once(':')
        .ok_or("Invalid booking value. Use the autocomplete dropdown")?;

    let sid = session_id.to_string();
    let config = ctx.data().config.clone();

    let detail = with_client(config, move |c| c.get_session(&sid)).await?;

    let lines = format_session_detail(&detail);
    send_chunked(ctx, &lines).await
}

/// List upcoming bookings, optionally for other linked users
#[poise::command(slash_command)]
async fn bookings(
    ctx: Context<'_>,
    #[description = "People to list for (mentions, labels, or @everyone); defaults to you"]
    users: Option<String>,
) -> Result<(), Error> {
    ensure_owner!(ctx);

    ctx.defer().await?;

    let targets = match resolve_targets(&ctx, users.as_deref()) {
        Ok(t) => t,
        Err(e) => {
            ctx.say(e).await?;
            return Ok(());
        }
    };

    // With a single target, list the bookings directly; with several, group
    // each account's bookings under a header so it's clear who has what.
    let multi = targets.len() > 1;
    let mut lines: Vec<String> = Vec::new();

    for account in targets {
        let config = ctx.data().config.clone();
        let label = account.label.clone();

        let bookings = with_account(config, account, MonClubClient::list_bookings).await;

        if multi {
            lines.push(format!("**{label}**"));
        }

        match bookings {
            Ok(bookings) if bookings.is_empty() => {
                lines.push(if multi {
                    "- No upcoming bookings.".to_string()
                } else {
                    "No upcoming bookings.".to_string()
                });
            }
            Ok(bookings) => {
                lines.extend(
                    bookings
                        .iter()
                        .map(|b| format!("- {} (`{}`)", format_booking(b), b.id)),
                );
            }
            Err(e) => lines.push(format!("- Failed to list bookings: {e}")),
        }
    }

    send_chunked(ctx, &lines).await
}

/// List available sessions
#[poise::command(slash_command)]
async fn list(
    ctx: Context<'_>,
    #[description = "Maximum number of sessions to show, ordered by date"]
    #[min = 1]
    limit: Option<u64>,
) -> Result<(), Error> {
    ensure_owner!(ctx);

    ctx.defer().await?;

    let config = ctx.data().config.clone();

    let mut sessions = with_client(config, MonClubClient::list_sessions).await?;

    if sessions.is_empty() {
        ctx.say("No sessions available.").await?;
        return Ok(());
    }

    sessions.sort_by(|a, b| a.date.cmp(&b.date));

    let iter = sessions.iter();
    let lines: Vec<String> = match limit {
        Some(n) => iter
            .take(usize::try_from(n).unwrap_or(usize::MAX))
            .map(|s| format!("- {} (`{}`)", format_session(s), s.id))
            .collect(),
        None => iter
            .map(|s| format!("- {} (`{}`)", format_session(s), s.id))
            .collect(),
    };

    send_chunked(ctx, &lines).await
}

/// Book `session_id` for a group of accounts atomically: if any account fails,
/// the bookings that already succeeded are cancelled (rolled back), so the group
/// is all-or-nothing. Used when booking for more than one person (e.g.
/// `@everyone`). No background retry here: a slot that isn't open yet counts as
/// a failure for the group (use `/prebook` to schedule instead).
async fn book_group_atomic(
    ctx: &Context<'_>,
    session_id: &str,
    targets: &[Account],
) -> Result<(), Error> {
    let mut booked: Vec<Account> = Vec::new();
    let mut failures: Vec<String> = Vec::new();

    for account in targets {
        let config = ctx.data().config.clone();
        let sid = session_id.to_string();
        let result = with_account(config, account.clone(), move |c| {
            Ok(c.book_session(&Session::from_id(sid)))
        })
        .await;

        match result {
            Ok(Ok(_)) => booked.push(account.clone()),
            Ok(Err(BookError::SlotNotOpen(_))) => {
                failures.push(format!("{} (slot not open yet)", account.label));
            }
            Ok(Err(e)) => failures.push(format!("{} ({e})", account.label)),
            Err(e) => failures.push(format!("{} ({e})", account.label)),
        }
    }

    if failures.is_empty() {
        let labels: Vec<&str> = booked.iter().map(|a| a.label.as_str()).collect();
        ctx.say(format!("Booked `{session_id}` for: {}", labels.join(", ")))
            .await?;
        return Ok(());
    }

    // At least one failed: roll back everyone who was booked in this group.
    let mut rolled_back: Vec<String> = Vec::new();
    let mut rollback_errors: Vec<String> = Vec::new();

    for account in &booked {
        let config = ctx.data().config.clone();
        let sid = session_id.to_string();
        let result = with_account(config, account.clone(), move |c| {
            c.cancel_session_booking(&sid)
        })
        .await;

        match result {
            // Cancelled, or nothing to cancel: either way it is rolled back.
            Ok(_) => rolled_back.push(account.label.clone()),
            Err(e) => rollback_errors.push(format!("{} ({e})", account.label)),
        }
    }

    let mut lines = vec![format!(
        "Booking failed for: {}. Rolled back the whole group.",
        failures.join(", ")
    )];
    if !rolled_back.is_empty() {
        lines.push(format!("Cancelled: {}", rolled_back.join(", ")));
    }
    if !rollback_errors.is_empty() {
        lines.push(format!(
            "WARNING: rollback failed for: {}. Please cancel manually.",
            rollback_errors.join(", ")
        ));
    }

    ctx.say(lines.join("\n")).await?;
    Ok(())
}

/// Book a session, optionally for other linked users
#[poise::command(slash_command)]
async fn book(
    ctx: Context<'_>,
    #[description = "Session to book"]
    #[autocomplete = "autocomplete_session"]
    session_id: String,
    #[description = "People to book for (mentions, labels, or @everyone); defaults to you"]
    users: Option<String>,
) -> Result<(), Error> {
    ensure_owner!(ctx);

    ctx.defer().await?;

    let targets = match resolve_targets(&ctx, users.as_deref()) {
        Ok(t) => t,
        Err(e) => {
            ctx.say(e).await?;
            return Ok(());
        }
    };

    // Booking for several people is atomic (all-or-nothing with rollback). A
    // single target keeps the immediate + background-retry behaviour below.
    if targets.len() > 1 {
        return book_group_atomic(&ctx, &session_id, &targets).await;
    }

    let mut booked: Vec<String> = Vec::new();
    let mut retrying: Vec<String> = Vec::new();
    let mut waitlisted: Vec<String> = Vec::new();
    let mut failed: Vec<String> = Vec::new();

    for account in targets {
        let config = ctx.data().config.clone();
        let label = account.label.clone();
        let sid = session_id.clone();

        // Handle authenticate errors and BookError separately.
        let book_result = with_account(config, account.clone(), move |c| {
            Ok(c.book_session(&Session::from_id(sid)))
        })
        .await;

        match book_result {
            Ok(Ok(_)) => booked.push(label),
            Ok(Err(BookError::SlotNotOpen(_))) => {
                let http = ctx.serenity_context().http.clone();
                let channel_id = ctx.channel_id();
                let config = ctx.data().config.clone();

                tokio::spawn(retry_book(
                    http,
                    channel_id,
                    None,
                    config,
                    account,
                    session_id.clone(),
                ));
                retrying.push(label);
            }
            // The session is full: queued, but no spot held.
            Ok(Err(BookError::WaitingList)) => waitlisted.push(label),
            // A rejection (e.g. no credits) won't be fixed by retrying, so
            // report it with its message rather than scheduling a retry.
            Ok(Err(e @ BookError::Rejected { .. })) => failed.push(format!("{label} ({e})")),
            Ok(Err(BookError::Request(e))) => failed.push(format!("{label} ({e})")),
            Err(e) => failed.push(format!("{label} ({e})")),
        }
    }

    let mut lines: Vec<String> = Vec::new();
    if !booked.is_empty() {
        lines.push(format!("Booked `{session_id}` for: {}", booked.join(", ")));
    }
    if !retrying.is_empty() {
        let retry_duration = ctx.data().config.retry_duration;
        let retry_interval = ctx.data().config.retry_interval;
        lines.push(format!(
            "Slot not open yet for: {}. Retrying every {retry_interval}s for up to {retry_duration}s...",
            retrying.join(", ")
        ));
    }
    if !waitlisted.is_empty() {
        lines.push(format!(
            "`{session_id}` is full: {} only made the waiting list, with no spot held. Use \
             `/watchbook` to grab one automatically if somebody unbooks.",
            waitlisted.join(", ")
        ));
    }
    if !failed.is_empty() {
        lines.push(format!("Booking failed for: {}", failed.join(", ")));
    }

    ctx.say(lines.join("\n")).await?;
    Ok(())
}

/// Book a session at a scheduled time, optionally for other linked users
#[poise::command(slash_command)]
async fn prebook(
    ctx: Context<'_>,
    #[description = "Session to book"]
    #[autocomplete = "autocomplete_session"]
    session_id: String,
    #[description = "When to book: HH:MM or YYYY-MM-DD HH:MM (local time)"] when: String,
    #[description = "People to book for (mentions or labels); defaults to you"] users: Option<
        String,
    >,
) -> Result<(), Error> {
    ensure_owner!(ctx);

    let target = match parse_when(&when) {
        Ok(t) => t,
        Err(e) => {
            ctx.say(format!("Invalid time: {e}")).await?;
            return Ok(());
        }
    };

    let now = Local::now();
    if target <= now {
        ctx.say("That time is already in the past.").await?;
        return Ok(());
    }

    let wait = match (target - now).to_std() {
        Ok(d) => d,
        Err(e) => {
            ctx.say(format!("Duration error: {e}")).await?;
            return Ok(());
        }
    };

    let targets = match resolve_targets(&ctx, users.as_deref()) {
        Ok(t) => t,
        Err(e) => {
            ctx.say(e).await?;
            return Ok(());
        }
    };

    let labels: Vec<&str> = targets.iter().map(|a| a.label.as_str()).collect();
    ctx.say(format!(
        "Scheduled: will book `{session_id}` for {} at `{}`. I'll post here when done.",
        labels.join(", "),
        target.format("%Y-%m-%d %H:%M:%S")
    ))
    .await?;

    spawn_scheduled_bookings(&ctx, &session_id, targets, wait, None);

    Ok(())
}

/// Cancel a booking, optionally for other linked users
#[poise::command(slash_command)]
async fn cancel(
    ctx: Context<'_>,
    #[description = "Booking to cancel"]
    #[autocomplete = "autocomplete_booking"]
    booking: String,
    #[description = "People to cancel for (mentions or labels); defaults to you"] users: Option<
        String,
    >,
) -> Result<(), Error> {
    ensure_owner!(ctx);

    ctx.defer().await?;

    // Value format: "booking_id:session_id". Each target account may hold its
    // own booking for this session, so we cancel by session id per account
    // rather than reusing the caller's booking id.
    let (_booking_id, session_id) = booking
        .split_once(':')
        .ok_or("Invalid booking value. Use the autocomplete dropdown")?;
    let session_id = session_id.to_string();

    let targets = match resolve_targets(&ctx, users.as_deref()) {
        Ok(t) => t,
        Err(e) => {
            ctx.say(e).await?;
            return Ok(());
        }
    };

    let mut cancelled: Vec<String> = Vec::new();
    let mut not_found: Vec<String> = Vec::new();
    let mut failed: Vec<String> = Vec::new();

    for account in targets {
        let config = ctx.data().config.clone();
        let label = account.label.clone();
        let sid = session_id.clone();

        let result = with_account(config, account, move |c| c.cancel_session_booking(&sid)).await;

        match result {
            Ok(Some(_)) => cancelled.push(label),
            Ok(None) => not_found.push(label),
            Err(e) => failed.push(format!("{label} ({e})")),
        }
    }

    let mut lines: Vec<String> = Vec::new();
    if !cancelled.is_empty() {
        lines.push(format!("Cancelled for: {}", cancelled.join(", ")));
    }
    if !not_found.is_empty() {
        lines.push(format!("No booking found for: {}", not_found.join(", ")));
    }
    if !failed.is_empty() {
        lines.push(format!("Cancellation failed for: {}", failed.join(", ")));
    }
    if lines.is_empty() {
        lines.push("Nothing to cancel.".to_string());
    }

    ctx.say(lines.join("\n")).await?;
    Ok(())
}

/// Export upcoming bookings as a calendar file you can import
///
/// Replies with a `.ics` attachment holding one event per upcoming booking,
/// which any calendar app (Apple Calendar, Google Calendar, Outlook) can import.
/// With several targets the events are merged into one file, each summary
/// prefixed with the account it belongs to.
#[poise::command(slash_command)]
async fn export(
    ctx: Context<'_>,
    #[description = "People to export for (mentions, labels, or @everyone); defaults to you"]
    users: Option<String>,
) -> Result<(), Error> {
    ensure_owner!(ctx);

    ctx.defer().await?;

    let targets = match resolve_targets(&ctx, users.as_deref()) {
        Ok(t) => t,
        Err(e) => {
            ctx.say(e).await?;
            return Ok(());
        }
    };

    // The account label only earns a place in each summary when the file mixes
    // several people's sessions.
    let multi = targets.len() > 1;
    let mut events: Vec<CalendarEvent> = Vec::new();
    let mut failed: Vec<String> = Vec::new();

    for account in targets {
        let config = ctx.data().config.clone();
        let label = account.label.clone();
        let event_label = multi.then(|| label.clone());

        let result = with_account(config, account, move |c| {
            c.booking_events(event_label.as_deref())
        })
        .await;

        match result {
            Ok(mut account_events) => events.append(&mut account_events),
            Err(e) => failed.push(format!("{label} ({e})")),
        }
    }

    if events.is_empty() {
        let mut lines = vec!["No upcoming bookings to export.".to_string()];
        if !failed.is_empty() {
            lines.push(format!("Export failed for: {}", failed.join(", ")));
        }
        ctx.say(lines.join("\n")).await?;
        return Ok(());
    }

    let calendar = ical::build_calendar(ical::CALENDAR_NAME, &events, Utc::now());
    let attachment =
        serenity::CreateAttachment::bytes(calendar.into_bytes(), ical::DEFAULT_FILE_NAME);

    let mut lines = vec![format!(
        "{} upcoming session(s). Import this into your calendar app.",
        events.len()
    )];
    if !failed.is_empty() {
        lines.push(format!("Export failed for: {}", failed.join(", ")));
    }

    ctx.send(
        poise::CreateReply::default()
            .content(lines.join("\n"))
            .attachment(attachment),
    )
    .await?;

    Ok(())
}

fn format_comparison(c: &SessionComparison) -> Vec<String> {
    c.display_lines()
        .into_iter()
        .map(|line| {
            // Bold "Session A:", "Session B:", "In both (...):", etc.
            let mut parts = line.splitn(2, ": ");
            match (parts.next(), parts.next()) {
                (Some(key), Some(val)) if !val.is_empty() => format!("**{key}:** {val}"),
                _ => line,
            }
        })
        .collect()
}

/// Compare participants between two sessions
#[poise::command(slash_command)]
async fn compare(
    ctx: Context<'_>,
    #[description = "First session"]
    #[autocomplete = "autocomplete_session"]
    session_a: String,
    #[description = "Second session"]
    #[autocomplete = "autocomplete_session"]
    session_b: String,
) -> Result<(), Error> {
    ensure_owner!(ctx);

    ctx.defer().await?;

    let config = ctx.data().config.clone();

    let comparison =
        with_client(config, move |c| c.compare_sessions(&session_a, &session_b)).await?;

    let lines = format_comparison(&comparison);
    send_chunked(ctx, &lines).await
}

/// A session's display label, start instant, and the moment its booking window
/// opens.
struct SessionWindow {
    label: String,
    start: DateTime<Local>,
    open_at: DateTime<Local>,
}

/// Fetch `session_id` and work out its label, start, and booking window opening
/// (`start - booking_window_hours`). Shared by `/notify` and `/watchbook`.
///
/// The inner `Err(label)` means the session's start instant couldn't be parsed,
/// so its window is unknowable; the label is still returned for the reply.
async fn session_booking_window(
    ctx: &Context<'_>,
    session_id: &str,
) -> anyhow::Result<Result<SessionWindow, String>> {
    let config = ctx.data().config.clone();
    let sid = session_id.to_string();
    let detail = with_client(config, move |c| c.get_session(&sid)).await?;

    let label = detail
        .name
        .clone()
        .unwrap_or_else(|| session_id.to_string());
    let window = chrono::Duration::hours(ctx.data().config.booking_window_hours);

    let Some(start) = detail.date.as_deref().and_then(parse_session_start) else {
        return Ok(Err(label));
    };

    Ok(Ok(SessionWindow {
        label,
        start,
        open_at: start - window,
    }))
}

/// Get pinged here when a session becomes bookable (crosses its booking window)
#[poise::command(slash_command)]
async fn notify(
    ctx: Context<'_>,
    #[description = "Session to watch"]
    #[autocomplete = "autocomplete_session"]
    session_id: String,
) -> Result<(), Error> {
    ensure_owner!(ctx);

    ctx.defer().await?;

    let window = match session_booking_window(&ctx, &session_id).await? {
        Ok(w) => w,
        Err(label) => {
            ctx.say(format!(
                "Couldn't read the start time for `{label}`, so I can't work out its booking \
                 window."
            ))
            .await?;
            return Ok(());
        }
    };
    let SessionWindow {
        label,
        start,
        open_at,
    } = window;

    let now = Local::now();

    // Already inside the window (or the session is in the past): nothing to wait for.
    let Ok(wait) = (open_at - now).to_std() else {
        ctx.say(format!(
            "`{label}` is already bookable: you can book it in the app now."
        ))
        .await?;
        return Ok(());
    };

    ctx.say(format!(
        "Watching `{label}`. I'll ping you here when it opens for booking on `{}` ({}h before the session starts).",
        open_at.format("%Y-%m-%d %H:%M"),
        ctx.data().config.booking_window_hours,
    ))
    .await?;

    let store = ctx.data().watches.clone();
    let watch_id = store.add(Watch {
        id: 0,
        kind: WatchKind::Notify {
            open_at: open_at.to_utc(),
        },
        channel_id: ctx.channel_id().get(),
        user_id: ctx.author().id.get(),
        session_id: session_id.clone(),
        label: label.clone(),
        start: start.to_utc(),
    });

    spawn_tracked(
        store,
        watch_id,
        alert_when_bookable(
            ctx.serenity_context().http.clone(),
            ctx.channel_id(),
            ctx.author().id,
            session_id,
            label,
            wait,
        ),
    );

    Ok(())
}

/// Get pinged here when a spot frees up in a full session (alert only)
///
/// Checks the session every `WATCH_POLL_INTERVAL` seconds until it starts and
/// pings once when somebody unbooks. It does not book: use `/watchbook` to take
/// the spot automatically.
#[poise::command(slash_command)]
async fn notifyspot(
    ctx: Context<'_>,
    #[description = "Full session to watch"]
    #[autocomplete = "autocomplete_session"]
    session_id: String,
) -> Result<(), Error> {
    ensure_owner!(ctx);

    ctx.defer().await?;

    let config = ctx.data().config.clone();
    let sid = session_id.clone();
    let detail = with_client(config, move |c| c.get_session(&sid)).await?;

    let label = detail.name.clone().unwrap_or_else(|| session_id.clone());

    let Some(start) = detail.date.as_deref().and_then(parse_session_start) else {
        ctx.say(format!(
            "Couldn't read the start time for `{label}`, so I can't tell when to stop watching."
        ))
        .await?;
        return Ok(());
    };

    if start <= Local::now() {
        ctx.say(format!("`{label}` has already started.")).await?;
        return Ok(());
    }

    match detail.free_spots() {
        None => {
            ctx.say(format!(
                "Couldn't read the capacity of `{label}`, so I can't tell when a spot frees up."
            ))
            .await?;
            return Ok(());
        }
        Some(free) if free > 0 => {
            ctx.say(format!(
                "`{label}` is not full: it has {free} free spot(s), so there is nothing to wait \
                 for. Use `/notify` instead if its booking window is not open yet."
            ))
            .await?;
            return Ok(());
        }
        Some(_) => {}
    }

    let poll = ctx.data().config.watch_poll_interval;
    ctx.say(format!(
        "Watching `{label}`. It is full now. I'll check every {poll}s until it starts and ping you \
         here when a spot frees up. I won't book it for you: use `/watchbook` for that."
    ))
    .await?;

    let store = ctx.data().watches.clone();
    let watch_id = store.add(Watch {
        id: 0,
        kind: WatchKind::NotifySpot,
        channel_id: ctx.channel_id().get(),
        user_id: ctx.author().id.get(),
        session_id: session_id.clone(),
        label: label.clone(),
        start: start.to_utc(),
    });

    spawn_tracked(
        store,
        watch_id,
        alert_when_spot_frees(SpotAlert {
            http: ctx.serenity_context().http.clone(),
            channel_id: ctx.channel_id(),
            user_id: ctx.author().id,
            config: ctx.data().config.clone(),
            session_id,
            label,
            until: start,
        }),
    );

    Ok(())
}

/// Watch a session and book it as soon as it can be booked
///
/// `/notify` + `/book`: waits for the booking window to open **and** for a spot
/// to be free, then books and pings here with the outcome. A session that is
/// already open but full is retried every `WATCH_POLL_INTERVAL` seconds until it
/// starts, so a cancellation by someone else is claimed automatically. Unlike
/// `/book` for several people this is not atomic: each account is watched
/// independently, so one failure doesn't roll the others back. Pending watches
/// are saved to `WATCHES_FILE` and started again when the bot restarts.
#[poise::command(slash_command)]
async fn watchbook(
    ctx: Context<'_>,
    #[description = "Session to watch and book"]
    #[autocomplete = "autocomplete_session"]
    session_id: String,
    #[description = "People to book for (mentions, labels, or @everyone); defaults to you"]
    users: Option<String>,
) -> Result<(), Error> {
    ensure_owner!(ctx);

    ctx.defer().await?;

    let targets = match resolve_targets(&ctx, users.as_deref()) {
        Ok(t) => t,
        Err(e) => {
            ctx.say(e).await?;
            return Ok(());
        }
    };

    let window = match session_booking_window(&ctx, &session_id).await? {
        Ok(w) => w,
        Err(label) => {
            ctx.say(format!(
                "Couldn't read the start time for `{label}`, so I can't work out its booking \
                 window."
            ))
            .await?;
            return Ok(());
        }
    };
    let SessionWindow {
        label,
        start,
        open_at,
    } = window;

    let now = Local::now();
    if start <= now {
        ctx.say(format!("`{label}` has already started.")).await?;
        return Ok(());
    }

    let labels: Vec<&str> = targets.iter().map(|a| a.label.as_str()).collect();
    let labels = labels.join(", ");

    // A window that already opened means there is nothing to wait for: attempt
    // immediately, and let the watch loop handle a full session.
    let wait = (open_at - now).to_std().unwrap_or(Duration::ZERO);
    let poll = ctx.data().config.watch_poll_interval;

    if wait.is_zero() {
        ctx.say(format!(
            "Watching `{label}` for {labels}. It's already in its booking window, so I'm trying \
             now and then every {poll}s until it starts. If it's full, I'll grab a spot as \
             soon as one frees up."
        ))
        .await?;
    } else {
        ctx.say(format!(
            "Watching `{label}` for {labels}. I'll book it when its window opens on `{}` ({}h \
             before the session starts), then keep retrying every {poll}s until it starts if it's \
             full. I'll post the result here.",
            open_at.format("%Y-%m-%d %H:%M"),
            ctx.data().config.booking_window_hours,
        ))
        .await?;
    }

    let store = ctx.data().watches.clone();

    for account in targets {
        let watch_id = store.add(Watch {
            id: 0,
            kind: WatchKind::WatchBook {
                account: account.label.clone(),
                open_at: open_at.to_utc(),
            },
            channel_id: ctx.channel_id().get(),
            user_id: ctx.author().id.get(),
            session_id: session_id.clone(),
            label: label.clone(),
            start: start.to_utc(),
        });

        spawn_tracked(
            store.clone(),
            watch_id,
            watch_and_book(WatchBook {
                http: ctx.serenity_context().http.clone(),
                channel_id: ctx.channel_id(),
                mention: ctx.author().id,
                config: ctx.data().config.clone(),
                account,
                session_id: session_id.clone(),
                label: label.clone(),
                wait,
                until: start,
            }),
        );
    }

    Ok(())
}

/// Start again every watch saved in `store` by an earlier run of the bot.
///
/// A watch whose session already started is dropped. A `/notify` watch whose
/// window opened while the bot was down pings at once. A `/watchbook` watch
/// whose account label is no longer in the config is dropped, with a message in
/// its channel.
async fn restore_watches(http: Arc<serenity::Http>, config: &Config, store: &Arc<WatchStore>) {
    let saved = store.watches();
    let now = Local::now();
    let mut restored = 0_usize;

    for w in saved {
        let start = w.start.with_timezone(&Local);
        if start <= now {
            info!(session = %w.session_id, "Dropping saved watch: the session started");
            store.remove(w.id);
            continue;
        }

        let channel_id = serenity::ChannelId::new(w.channel_id);
        let user_id = serenity::UserId::new(w.user_id);
        let wait_until = |open_at: DateTime<Utc>| {
            (open_at.with_timezone(&Local) - now)
                .to_std()
                .unwrap_or(Duration::ZERO)
        };

        match w.kind {
            WatchKind::Notify { open_at } => spawn_tracked(
                store.clone(),
                w.id,
                alert_when_bookable(
                    http.clone(),
                    channel_id,
                    user_id,
                    w.session_id,
                    w.label,
                    wait_until(open_at),
                ),
            ),
            WatchKind::NotifySpot => spawn_tracked(
                store.clone(),
                w.id,
                alert_when_spot_frees(SpotAlert {
                    http: http.clone(),
                    channel_id,
                    user_id,
                    config: config.clone(),
                    session_id: w.session_id,
                    label: w.label,
                    until: start,
                }),
            ),
            WatchKind::WatchBook { account, open_at } => {
                let Some(found) = config.account_for_label(&account) else {
                    let msg = format!(
                        "<@{user_id}> Stopped watching `{}` after a restart: no linked account \
                         is labelled `{account}` any more.",
                        w.label
                    );
                    post_watch_update(&http, channel_id, msg).await;
                    store.remove(w.id);
                    continue;
                };

                spawn_tracked(
                    store.clone(),
                    w.id,
                    watch_and_book(WatchBook {
                        http: http.clone(),
                        channel_id,
                        mention: user_id,
                        config: config.clone(),
                        account: found,
                        session_id: w.session_id,
                        label: w.label,
                        wait: wait_until(open_at),
                        until: start,
                    }),
                );
            }
        }

        restored += 1;
    }

    info!(restored, "Restored saved watches");
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

#[tokio::main]
async fn main() {
    // Load .env before logging so RUST_LOG set there is picked up.
    dotenvy::dotenv().ok();

    // Keep the guard alive for the entire process: dropping it flushes the log writer.
    let _guard = logging::init("monclub-discord", true);

    let config = Config::from_env();

    let token = config
        .discord_token
        .clone()
        .expect("DISCORD_TOKEN must be set to run the Discord bot");

    let owner_id = config.discord_owner_id.map(serenity::UserId::new);

    // Fail fast on an unreadable file rather than overwrite the watches it holds.
    let watches = Arc::new(
        WatchStore::open(&config.watches_file).expect("Failed to load the saved watches file"),
    );

    let intents = serenity::GatewayIntents::non_privileged();

    let framework = poise::Framework::builder()
        .options(poise::FrameworkOptions {
            commands: vec![
                bookings(),
                list(),
                book(),
                prebook(),
                cancel(),
                booking(),
                compare(),
                notify(),
                notifyspot(),
                watchbook(),
                export(),
            ],
            ..Default::default()
        })
        .setup(move |ctx, _ready, framework| {
            Box::pin(async move {
                poise::builtins::register_globally(ctx, &framework.options().commands).await?;
                info!("Discord bot ready. Commands registered globally.");

                // Spawn the new-session watcher when a target channel is set.
                if let Some(channel_id) = config.new_sessions_channel_id {
                    let http = ctx.http.clone();
                    let channel = serenity::ChannelId::new(channel_id);
                    let poll_interval = config.new_sessions_poll_interval;
                    let watcher_config = config.clone();
                    info!(channel_id, poll_interval, "Starting new-session watcher");
                    tokio::spawn(watch_new_sessions(
                        http,
                        channel,
                        watcher_config,
                        poll_interval,
                    ));
                }

                restore_watches(ctx.http.clone(), &config, &watches).await;

                Ok(Data {
                    config,
                    owner_id,
                    watches,
                })
            })
        })
        .build();

    let mut client = serenity::ClientBuilder::new(token, intents)
        .framework(framework)
        .await
        .expect("Failed to create Discord client");

    client.start().await.expect("Discord client error");
}

#[cfg(test)]
mod tests {
    use super::{is_everyone, is_permanent_rejection, parse_mention, parse_session_start};

    #[test]
    fn parses_plain_and_nickname_mentions() {
        assert_eq!(
            parse_mention("<@123456789012345678>"),
            Some(123_456_789_012_345_678)
        );
        assert_eq!(parse_mention("<@!123>"), Some(123));
    }

    #[test]
    fn rejects_non_mentions() {
        assert_eq!(parse_mention("tom"), None);
        assert_eq!(parse_mention("<@abc>"), None);
        assert_eq!(parse_mention("123"), None); // raw ids are handled separately
    }

    #[test]
    fn recognises_everyone_tokens() {
        assert!(is_everyone("@everyone"));
        assert!(is_everyone("everyone"));
        assert!(is_everyone("all"));
        assert!(is_everyone("ALL"));
        assert!(!is_everyone("tom"));
        assert!(!is_everyone("@tom"));
    }

    #[test]
    fn computes_booking_window_open_time() {
        use chrono::{Duration, SecondsFormat, Utc};

        // The `date` field is the session's start instant in UTC.
        let start = parse_session_start("2026-03-22T08:00:00.000Z").expect("parses");
        // 144h before the start is 6 days earlier, at the same instant.
        let open = (start - Duration::hours(144)).with_timezone(&Utc);
        assert_eq!(
            open.to_rfc3339_opts(SecondsFormat::Secs, true),
            "2026-03-16T08:00:00Z"
        );
    }

    #[test]
    fn treats_member_side_rejections_as_permanent() {
        // Normalisation covers the casing/punctuation variants the API uses.
        assert!(is_permanent_rejection("noCredits"));
        assert!(is_permanent_rejection("no_credits"));
        assert!(is_permanent_rejection("NO CREDIT"));
        assert!(is_permanent_rejection("noMembership"));
    }

    #[test]
    fn treats_full_and_unknown_rejections_as_retryable() {
        // A full session clears when someone unbooks, so the watch must go on.
        assert!(!is_permanent_rejection("full"));
        assert!(!is_permanent_rejection("sessionFull"));
        assert!(!is_permanent_rejection("complet"));
        // An unrecognised status keeps watching rather than silently stopping.
        assert!(!is_permanent_rejection("somethingNew"));
        assert!(!is_permanent_rejection(""));
    }

    #[test]
    fn rejects_unparseable_session_date() {
        assert!(parse_session_start("not-a-date").is_none());
        assert!(parse_session_start("2026-03-22").is_none());
    }
}
