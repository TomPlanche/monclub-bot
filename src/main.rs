use clap::{Parser, Subcommand};
use monclub_bot::{client, config, logging};

/// `MonClub` session booking assistant.
///
/// All configuration is read from environment variables (or a .env file).
///
/// Required: EMAIL, PASSWORD, `CUSTOM_ID`, `BASE_URL`.
///
/// Optional: LATITUDE, LONGITUDE, `RETRY_DURATION` (default 300s), `RETRY_INTERVAL` (default 5s).
///
/// When called without a subcommand an interactive menu is shown.
#[derive(Debug, Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Book a session
    Book {
        /// Session ID to book directly, skipping the interactive picker
        session_id: Option<String>,
        /// Comma-separated labels from users.json to book for (e.g. "me,tom").
        /// Without it, you are prompted when extra users are configured.
        #[arg(long = "for", value_name = "LABELS")]
        book_for: Option<String>,
    },
    /// Schedule a booking to run at a specific time
    Prebook {
        /// Session ID to book directly, skipping the interactive picker
        session_id: Option<String>,
        /// When to book: HH:MM or "YYYY-MM-DD HH:MM" (local time)
        when: Option<String>,
        /// Comma-separated labels from users.json to book for (e.g. "me,tom").
        #[arg(long = "for", value_name = "LABELS")]
        book_for: Option<String>,
    },
    /// View and manage your upcoming bookings
    Manage {
        /// Comma-separated labels from users.json to cancel for (e.g. "me,tom").
        /// Applies to the cancel action; without it you are prompted when extra
        /// users are configured.
        #[arg(long = "for", value_name = "LABELS")]
        book_for: Option<String>,
    },
    /// List previous sessions and view their details
    Previous,
    /// Compare participants between two sessions
    Compare {
        /// First session ID
        session_id_a: Option<String>,
        /// Second session ID
        session_id_b: Option<String>,
    },
    /// Export upcoming bookings to an iCalendar (.ics) file
    Export {
        /// Where to write the file (defaults to monclub-sessions.ics)
        output: Option<String>,
        /// Comma-separated labels from users.json to export for (e.g. "me,tom").
        /// Without it, you are prompted when extra users are configured.
        #[arg(long = "for", value_name = "LABELS")]
        book_for: Option<String>,
    },
}

fn main() {
    let cli = Cli::parse();

    // Load .env before logging so RUST_LOG set there is picked up.
    dotenvy::dotenv().ok();

    let _guard = logging::init("monclub-bot", false);

    let config = config::Config::from_env();
    let mut client = client::MonClubClient::new(config);

    let result = if let Some(cmd) = cli.command {
        client.authenticate().and_then(|()| match cmd {
            Command::Book {
                session_id,
                book_for,
            } => client.run_book(session_id, book_for.as_deref()),
            Command::Prebook {
                session_id,
                when,
                book_for,
            } => client.run_prebook(session_id, when, book_for.as_deref()),
            Command::Manage { book_for } => client.run_manage_bookings(book_for.as_deref()),
            Command::Previous => client.run_previous_sessions(),
            Command::Compare {
                session_id_a,
                session_id_b,
            } => client.run_compare(session_id_a, session_id_b),
            Command::Export { output, book_for } => client.run_export(output, book_for.as_deref()),
        })
    } else {
        client.run()
    };

    if let Err(e) = result {
        eprintln!("Error: {e:#}");
        std::process::exit(1);
    }
}
