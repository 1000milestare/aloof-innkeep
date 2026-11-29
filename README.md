# aloof-innkeep

[![Rust coverage](https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/1000milestare/aloof-innkeep/badges/rust-coverage.json)](https://github.com/1000milestare/aloof-innkeep/actions/workflows/ci.yml) [![Worker coverage](https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/1000milestare/aloof-innkeep/badges/worker-coverage.json)](https://github.com/1000milestare/aloof-innkeep/actions/workflows/ci.yml)

Syncs a vacation rental ICS calendar to Google Calendar and creates Seam smart lock codes for each booking. Optionally reads reminder emails and owner commands from a Cloudflare Email Worker to get per-reservation check-in/checkout times.

## How it works

1. **sync** — Fetches the Airbnb ICS feed, parses reservations, creates timed Google Calendar events (all-day → check-in/checkout with configurable times). Overrides default times with per-reservation times from reminder emails and owner commands, if any. For each booking it also creates a separate "Cleaning buffer" event from checkout for `CLEANING_BUFFER_HOURS` (default 3). The buffer blocks the slot for other booking platforms but is never used as a guest access window and never gets a lock code.
2. **create-codes** — Reads Google Calendar, finds bookable future events, extracts the guest's phone last-4, creates a time-bound Seam access code.
3. **audit** — Read-only comparison of ICS feed vs Google Calendar. Reports missing, extra, and time-mismatched events.
4. **cancel** — Removes the calendar event, its cleaning buffer, and the lock code for any Airbnb reservation that has dropped out of the ICS feed. Runs between `sync` and `create-codes` in a full run. Refuses to act on an empty feed or more than 5 cancellations in one run; only events carrying an Airbnb reservation ID are touched, and only the lock code named after that reservation is deleted.
5. **seam-audit** — Read-only comparison of every code on the lock against the calendar: missing codes, drifted PIN/window, and orphan codes (not started, no calendar event).

A full run does `sync`, `cancel`, then `create-codes`. Any command can be run alone.

## Setup

**Prerequisites:** Rust (latest stable), a Google Cloud service account with Calendar API access, optionally a Seam workspace and the Cloudflare mail Worker (see `worker/README.md`).

### Google Calendar

1. [Google Cloud Console](https://console.cloud.google.com/) → enable Calendar API → create a service account → download JSON key
2. Share your Google Calendar with the service account email (`Make changes to events`)

### Environment

Copy `.env.example` to `.env` and fill in:

```
# File path OR inline JSON (for CI/CD, paste the full JSON as the value)
GOOGLE_SERVICE_ACCOUNT_JSON=./service-account-key.json
GOOGLE_CALENDAR_ID=your-calendar-id@group.calendar.google.com
PROPERTY_CALENDAR_URL=https://www.airbnb.com/calendar/ical/...
CHECKIN_TIME=15:00
CHECKOUT_TIME=10:00
LOG_FILE=./innkeep.log
LOG_LEVEL=info

# Optional: Seam smart lock
SEAM_API_KEY=your-workspace-api-key
SEAM_DEVICE_ID=your-device-id

```


## Usage

```bash
cargo build --release

./target/release/aloof-innkeep              # full run: sync + create codes
./target/release/aloof-innkeep sync         # ICS → Google only
./target/release/aloof-innkeep create-codes # Google → Seam only
./target/release/aloof-innkeep audit        # read-only sync accuracy check
./target/release/aloof-innkeep seam-audit   # read-only lock code check
./target/release/aloof-innkeep cancel --dry-run  # preview cancellation cleanup
./target/release/aloof-innkeep --dry-run    # preview any of the above
```

### Scheduled runs (GitHub Actions)

The repo includes a GitHub Actions workflow (`.github/workflows/run.yml`) that runs the full sync every 3 hours (8x daily) on a cron schedule. The cleaning buffer length can be changed with the `CLEANING_BUFFER_HOURS` repository variable (default 3). It uses org-level secrets for all credentials. Manual runs are also supported via `workflow_dispatch`.

### Local cron

```cron
0 */3 * * * /path/to/aloof-innkeep >> /tmp/innkeep.log 2>&1
```

## Project structure

```
src/
├── main.rs               # Command dispatcher
├── models.rs             # Structs and config
├── ics.rs                # ICS fetch and parse
├── google.rs             # Google Calendar API
├── mail_parse.rs         # Reminder, owner command and cancellation parsing
├── seam.rs               # Seam smart lock API
├── event_filter.rs       # Phone extraction, event filtering
├── logger.rs             # Logging setup
└── commands/
    ├── sync.rs           # ICS → Google (with reminder and command time overrides)
    ├── create_codes.rs   # Google → Seam
    ├── audit.rs          # Read-only sync accuracy check
    ├── cancel.rs         # Remove events + codes for cancelled reservations
    └── seam_audit.rs     # Read-only lock code check
```
