use std::{
    fs,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use reqwest::Url;
use serde_json::json;
use tokio::{
    sync::oneshot,
    task::JoinHandle,
    time::{MissedTickBehavior, interval},
};
use tracing::{error, info};

use crate::{
    error::ErrorChain,
    http_client::http_client_builder,
    metrics::{Metrics, MetricsSnapshot},
};

const REPORT_INTERVAL: Duration = Duration::from_mins(5);
/// Embed colors for the Mojang error rate of a report window.
const HEALTHY_COLOR: u32 = 0x002e_cc71;
const DEGRADED_COLOR: u32 = 0x00f3_9c12;
const FAILING_COLOR: u32 = 0x00e7_4c3c;
/// Error rates below this are healthy. Occasional transport errors and Mojang 429s stay
/// green at high traffic.
const DEGRADED_ERROR_RATE: f64 = 0.01;
/// Error rates at or above this mean many lookups fail.
const FAILING_ERROR_RATE: f64 = 0.10;

pub struct DiscordReporter {
    shutdown: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<()>>,
}

impl DiscordReporter {
    const fn disabled() -> Self {
        Self {
            shutdown: None,
            task: None,
        }
    }

    pub fn start(webhook: Option<Url>, metrics: Arc<Metrics>) -> Self {
        let Some(webhook) = webhook else {
            info!("DISCORD_WEBHOOK is not set; status reports are disabled");
            return Self::disabled();
        };

        let client = match http_client_builder(Duration::from_secs(15))
            .https_only(true)
            .build()
        {
            Ok(client) => client,
            Err(error) => {
                error!(error = %ErrorChain(&error), "could not create Discord HTTP client; status reports are disabled");
                return Self::disabled();
            }
        };

        let reporter = Self::spawn(client, webhook, metrics, REPORT_INTERVAL);
        info!("Discord status reporter started");
        reporter
    }

    /// Sends a report every `report_interval` until shutdown.
    fn spawn(
        client: reqwest::Client,
        webhook: Url,
        metrics: Arc<Metrics>,
        report_interval: Duration,
    ) -> Self {
        let (shutdown, mut shutdown_receiver) = oneshot::channel();
        let initial_snapshot = metrics.snapshot();
        let reporter_started_at = Instant::now();
        let task = tokio::spawn(async move {
            let mut ticker = interval(report_interval);
            ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
            ticker.tick().await;
            let mut last_successful_snapshot = initial_snapshot;
            let mut last_successful_report_at = reporter_started_at;

            loop {
                tokio::select! {
                    biased;
                    _ = &mut shutdown_receiver => break,
                    _ = ticker.tick() => {
                        let now = Instant::now();
                        let current_snapshot = metrics.snapshot();
                        let snapshot = current_snapshot.since(last_successful_snapshot);
                        let report_period = now.saturating_duration_since(last_successful_report_at);
                        let payload = match tokio::task::spawn_blocking(move || build_report(snapshot, report_period)).await {
                            Ok(payload) => payload,
                            Err(error) => {
                                error!(%error, "failed to build Discord status report");
                                continue;
                            }
                        };
                        // Shutdown must not wait for a slow Discord request.
                        let result = tokio::select! {
                            biased;
                            _ = &mut shutdown_receiver => break,
                            result = send_report(&client, &webhook, &payload) => result,
                        };
                        match result {
                            Ok(()) => {
                                last_successful_snapshot = current_snapshot;
                                last_successful_report_at = now;
                            }
                            Err(error) => {
                                // The webhook URL contains its secret token, so never log it.
                                let error = error.without_url();
                                error!(error = %ErrorChain(&error), "failed to send Discord status report");
                            }
                        }
                    },
                }
            }
        });
        Self {
            shutdown: Some(shutdown),
            task: Some(task),
        }
    }

    pub async fn shutdown(mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "The reporter may already have stopped and dropped its shutdown receiver."
            )]
            let _ = shutdown.send(());
        }
        if let Some(task) = self.task.take()
            && let Err(error) = task.await
        {
            error!(%error, "Discord status reporter stopped unexpectedly");
        }
    }
}

async fn send_report(
    client: &reqwest::Client,
    webhook: &Url,
    payload: &serde_json::Value,
) -> Result<(), reqwest::Error> {
    client
        .post(webhook.clone())
        .json(payload)
        .send()
        .await?
        .error_for_status()?;
    Ok(())
}

#[expect(
    clippy::cast_precision_loss,
    reason = "report percentages and rates are rounded for display"
)]
fn build_report(snapshot: MetricsSnapshot, report_period: Duration) -> serde_json::Value {
    let total_requests = snapshot
        .uuid_requests
        .saturating_add(snapshot.skin_requests);
    let total_cache_hits = snapshot
        .uuid_cache_hits
        .saturating_add(snapshot.skin_cache_hits);
    let total_cache_misses = snapshot
        .uuid_cache_misses
        .saturating_add(snapshot.skin_cache_misses);
    let total_cache_lookups = total_cache_hits.saturating_add(total_cache_misses);
    let cache_hit_rate = if total_cache_lookups == 0 {
        "N/A".to_owned()
    } else {
        format!(
            "{:.1}%",
            total_cache_hits as f64 / total_cache_lookups as f64 * 100.0
        )
    };
    let requests_per_minute = if report_period.is_zero() {
        0.0
    } else {
        total_requests as f64 / report_period.as_secs_f64() * 60.0
    };
    let error_rate = mojang_error_rate(snapshot);
    let color = error_rate_color(error_rate);
    let error_rate =
        error_rate.map_or_else(|| "N/A".to_owned(), |rate| format!("{:.1}%", rate * 100.0));
    let rss = process_rss_bytes().map_or_else(|| "Unavailable".to_owned(), format_bytes);
    let load_average = load_average().unwrap_or_else(|| "Unavailable".to_owned());
    let report_period = format_report_period(report_period);

    json!({
        "embeds": [{
            "title": "Mojang API Proxy - Status Report",
            "color": color,
            "fields": [
                {
                    "name": "Server",
                    "value": format!(
                        "**Uptime:** {}\n**RSS:** {rss}\n**Load Avg:** {load_average}",
                        format_duration(snapshot.uptime)
                    ),
                    "inline": false
                },
                {
                    "name": format!("Requests ({report_period})"),
                    "value": format!(
                        "**Total:** {}\n**UUID Lookups:** {}\n**Skin Lookups:** {}\n**Req/min:** {requests_per_minute:.1}",
                        format_number(total_requests),
                        format_number(snapshot.uuid_requests),
                        format_number(snapshot.skin_requests)
                    ),
                    "inline": true
                },
                {
                    "name": format!("Cache ({report_period})"),
                    "value": format!(
                        "**Hits:** {}\n**Misses:** {}\n**Hit Rate:** {cache_hit_rate}\n**UUID:** {} hit / {} miss\n**Skin:** {} hit / {} miss",
                        format_number(total_cache_hits),
                        format_number(total_cache_misses),
                        format_number(snapshot.uuid_cache_hits),
                        format_number(snapshot.uuid_cache_misses),
                        format_number(snapshot.skin_cache_hits),
                        format_number(snapshot.skin_cache_misses)
                    ),
                    "inline": true
                },
                {
                    "name": format!("Batching ({report_period})"),
                    "value": format!(
                        "**Batches:** {}\n**Usernames:** {}\n**Avg Size:** {}",
                        format_number(snapshot.batches_processed),
                        format_number(snapshot.usernames_batched),
                        average_batch_size(snapshot)
                    ),
                    "inline": true
                },
                {
                    "name": format!("Mojang Backend ({report_period})"),
                    "value": format!(
                        "**Requests:** {}\n**Errors:** {}\n**Rate-Limited Skips:** {}\n**Error Rate:** {error_rate}\n**Sent:** {}\n**Received:** {}",
                        format_number(snapshot.mojang_requests),
                        format_number(snapshot.mojang_errors),
                        format_number(snapshot.mojang_cooldown_rejections),
                        format_bytes(snapshot.bytes_sent_to_mojang),
                        format_bytes(snapshot.bytes_received_from_mojang)
                    ),
                    "inline": true
                },
                {
                    "name": format!("Rejected ({report_period})"),
                    "value": format_rejections(snapshot),
                    "inline": true
                }
            ],
            "timestamp": format_utc_timestamp(SystemTime::now()),
            "footer": { "text": format!("SRMojangAPI v{}", env!("CARGO_PKG_VERSION")) }
        }]
    })
}

/// Returns the share of Mojang lookups that failed in the window, or `None` without lookups.
///
/// Failures are Mojang errors plus lookups skipped because every route was rate-limited.
/// Lookups are Mojang requests plus those skips.
#[expect(
    clippy::cast_precision_loss,
    reason = "the error rate is rounded for display and compared with coarse thresholds"
)]
fn mojang_error_rate(snapshot: MetricsSnapshot) -> Option<f64> {
    let lookups = snapshot
        .mojang_requests
        .saturating_add(snapshot.mojang_cooldown_rejections);
    if lookups == 0 {
        return None;
    }

    let failures = snapshot
        .mojang_errors
        .saturating_add(snapshot.mojang_cooldown_rejections)
        .min(lookups);
    Some(failures as f64 / lookups as f64)
}

const fn error_rate_color(error_rate: Option<f64>) -> u32 {
    match error_rate {
        Some(rate) if rate >= FAILING_ERROR_RATE => FAILING_COLOR,
        Some(rate) if rate >= DEGRADED_ERROR_RATE => DEGRADED_COLOR,
        _ => HEALTHY_COLOR,
    }
}

/// Summarizes work rejected because the service or a client was over its limits.
fn format_rejections(snapshot: MetricsSnapshot) -> String {
    format!(
        "**Batch Queue Full:** {}\n**Skin Lookups Busy:** {}\n**Client Rate Limit:** {}",
        format_number(snapshot.batch_queue_rejections),
        format_number(snapshot.skin_lookup_rejections),
        format_number(snapshot.rate_limited_requests)
    )
}

#[expect(
    clippy::cast_precision_loss,
    reason = "report byte sizes are rounded to two decimal places for display"
)]
fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    match bytes {
        0..=1023 => format!("{bytes} B"),
        1024..=1_048_575 => format!("{:.2} KiB", bytes as f64 / KIB),
        _ => format!("{:.2} MiB", bytes as f64 / MIB),
    }
}

fn format_duration(duration: Duration) -> String {
    let seconds = duration.as_secs();
    let days = seconds / 86_400;
    let hours = seconds % 86_400 / 3_600;
    let minutes = seconds % 3_600 / 60;
    let seconds = seconds % 60;
    let mut parts = Vec::new();
    if days > 0 {
        parts.push(format!("{days}d"));
    }
    if hours > 0 {
        parts.push(format!("{hours}h"));
    }
    if minutes > 0 {
        parts.push(format!("{minutes}m"));
    }
    parts.push(format!("{seconds}s"));
    parts.join(" ")
}

/// Rounds the report period to the nearest minute, so timer jitter past five minutes still
/// reads as `5min`.
fn format_report_period(duration: Duration) -> String {
    let minutes = (duration.as_secs().saturating_add(30) / 60).max(1);
    format!("{minutes}min")
}

/// Formats `time` as an RFC 3339 UTC timestamp with whole seconds, such as
/// `2024-02-29T23:59:59Z`.
fn format_utc_timestamp(time: SystemTime) -> String {
    let seconds = time
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since_epoch| since_epoch.as_secs());
    // Converts days since 1970-01-01 to a civil date with Howard Hinnant's
    // `civil_from_days` algorithm, shifted so that years start on March 1.
    let days = seconds / 86_400 + 719_468;
    let era = days / 146_097;
    let day_of_era = days % 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = era * 400 + year_of_era + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        seconds % 86_400 / 3_600,
        seconds % 3_600 / 60,
        seconds % 60
    )
}

fn format_number(number: u64) -> String {
    let digits = number.to_string();
    let mut formatted = String::with_capacity(digits.len().saturating_add(digits.len() / 3));
    for (index, character) in digits.chars().enumerate() {
        if index > 0 && digits.len().saturating_sub(index).is_multiple_of(3) {
            formatted.push(',');
        }
        formatted.push(character);
    }
    formatted
}

#[expect(
    clippy::cast_precision_loss,
    reason = "the report rounds the average batch size to one decimal place"
)]
fn average_batch_size(snapshot: MetricsSnapshot) -> String {
    if snapshot.batches_processed == 0 {
        "N/A".to_owned()
    } else {
        format!(
            "{:.1}",
            snapshot.usernames_batched as f64 / snapshot.batches_processed as f64
        )
    }
}

fn process_rss_bytes() -> Option<u64> {
    #[expect(
        clippy::disallowed_methods,
        reason = "The reporter reads procfs on a Tokio blocking worker."
    )]
    let status = fs::read_to_string("/proc/self/status").ok()?;
    let kibibytes = status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))?
        .split_whitespace()
        .next()?
        .parse::<u64>()
        .ok()?;
    kibibytes.checked_mul(1024)
}

fn load_average() -> Option<String> {
    #[expect(
        clippy::disallowed_methods,
        reason = "The reporter reads procfs on a Tokio blocking worker."
    )]
    let load_average = fs::read_to_string("/proc/loadavg").ok()?;
    let values = load_average.split_whitespace().take(3).collect::<Vec<_>>();
    (values.len() == 3).then(|| values.join(" / "))
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{Arc, Mutex},
        time::{Duration, SystemTime},
    };

    use axum::{Json, Router, extract::State, http::StatusCode, routing::post};
    use reqwest::Url;
    use tokio::{sync::mpsc, task::JoinHandle};

    use super::{
        DEGRADED_COLOR, DiscordReporter, FAILING_COLOR, HEALTHY_COLOR, build_report, format_bytes,
        format_duration, format_number, format_report_period, format_utc_timestamp,
    };
    use crate::{
        http_client::http_client_builder,
        metrics::{Metrics, MetricsSnapshot},
    };

    fn field_value<'a>(report: &'a serde_json::Value, name: &str) -> &'a str {
        report["embeds"][0]["fields"]
            .as_array()
            .and_then(|fields| fields.iter().find(|field| field["name"] == name))
            .and_then(|field| field["value"].as_str())
            .unwrap_or_else(|| panic!("missing report field {name}"))
    }

    #[test]
    fn reports_window_counters_over_the_report_period() {
        let snapshot = MetricsSnapshot {
            uuid_requests: 1_200,
            skin_requests: 300,
            uuid_cache_hits: 3,
            uuid_cache_misses: 1,
            batches_processed: 4,
            usernames_batched: 10,
            mojang_requests: 49,
            mojang_errors: 2,
            mojang_cooldown_rejections: 1,
            batch_queue_rejections: 1_234,
            skin_lookup_rejections: 5,
            rate_limited_requests: 6,
            ..MetricsSnapshot::default()
        };

        let report = build_report(snapshot, Duration::from_mins(10));

        assert_eq!(
            field_value(&report, "Requests (10min)"),
            "**Total:** 1,500\n**UUID Lookups:** 1,200\n**Skin Lookups:** 300\n**Req/min:** 150.0"
        );
        assert!(field_value(&report, "Cache (10min)").contains("**Hit Rate:** 75.0%"));
        assert!(field_value(&report, "Batching (10min)").ends_with("**Avg Size:** 2.5"));
        assert!(
            field_value(&report, "Mojang Backend (10min)")
                .contains("**Errors:** 2\n**Rate-Limited Skips:** 1\n**Error Rate:** 6.0%\n")
        );
        assert_eq!(
            field_value(&report, "Rejected (10min)"),
            "**Batch Queue Full:** 1,234\n**Skin Lookups Busy:** 5\n**Client Rate Limit:** 6"
        );
        assert_eq!(report["embeds"][0]["color"], DEGRADED_COLOR);
    }

    #[test]
    fn colors_reports_by_mojang_error_rate() {
        for (requests, errors, skips, color, rate) in [
            // A few errors at high traffic stay healthy.
            (100_000, 50, 0, HEALTHY_COLOR, "0.1%"),
            (1_000, 10, 0, DEGRADED_COLOR, "1.0%"),
            (1_000, 99, 0, DEGRADED_COLOR, "9.9%"),
            (1_000, 100, 0, FAILING_COLOR, "10.0%"),
            // Skips count as failed lookups even without any Mojang request.
            (0, 0, 500, FAILING_COLOR, "100.0%"),
            (1, 1, 500, FAILING_COLOR, "100.0%"),
        ] {
            let snapshot = MetricsSnapshot {
                mojang_requests: requests,
                mojang_errors: errors,
                mojang_cooldown_rejections: skips,
                ..MetricsSnapshot::default()
            };

            let report = build_report(snapshot, Duration::from_mins(5));

            assert_eq!(report["embeds"][0]["color"], color, "{snapshot:?}");
            assert!(
                field_value(&report, "Mojang Backend (5min)")
                    .contains(&format!("**Error Rate:** {rate}\n")),
                "{snapshot:?}"
            );
        }
    }

    #[test]
    fn reports_empty_windows_without_rates() {
        let report = build_report(MetricsSnapshot::default(), Duration::from_mins(5));

        assert!(field_value(&report, "Cache (5min)").contains("**Hit Rate:** N/A"));
        assert!(field_value(&report, "Batching (5min)").ends_with("**Avg Size:** N/A"));
        assert!(field_value(&report, "Mojang Backend (5min)").contains("**Error Rate:** N/A"));
        assert_eq!(report["embeds"][0]["color"], HEALTHY_COLOR);
    }

    #[test]
    fn formats_report_values() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1_536), "1.50 KiB");
        assert_eq!(format_bytes(1_572_864), "1.50 MiB");
        assert_eq!(format_duration(Duration::from_secs(90_061)), "1d 1h 1m 1s");
        assert_eq!(format_report_period(Duration::from_secs(301)), "5min");
        assert_eq!(format_report_period(Duration::from_secs(330)), "6min");
        assert_eq!(format_report_period(Duration::from_secs(10)), "1min");
        assert_eq!(format_number(1_234_567), "1,234,567");
    }

    #[test]
    fn formats_utc_timestamps() {
        for (seconds, expected) in [
            (0, "1970-01-01T00:00:00Z"),
            (951_782_400, "2000-02-29T00:00:00Z"),
            (1_709_251_199, "2024-02-29T23:59:59Z"),
            (4_102_444_800, "2100-01-01T00:00:00Z"),
        ] {
            let time = SystemTime::UNIX_EPOCH + Duration::from_secs(seconds);
            assert_eq!(format_utc_timestamp(time), expected, "{seconds} seconds");
        }
    }

    /// Fails the first webhook call and accepts later ones, recording each report's request
    /// total. Every call also adds requests, so each report covers a different window.
    #[derive(Clone)]
    struct FakeWebhook {
        metrics: Arc<Metrics>,
        calls: Arc<Mutex<usize>>,
        totals: mpsc::UnboundedSender<String>,
    }

    async fn webhook(
        State(fake): State<FakeWebhook>,
        Json(report): Json<serde_json::Value>,
    ) -> StatusCode {
        let total = report["embeds"][0]["fields"][1]["value"]
            .as_str()
            .and_then(|value| value.lines().next())
            .unwrap_or_default()
            .to_owned();
        let call = {
            let mut calls = fake
                .calls
                .lock()
                .expect("call count should not be poisoned");
            *calls += 1;
            *calls
        };
        for _ in 0..call {
            fake.metrics.increment_uuid_requests();
        }
        drop(fake.totals.send(total));
        if call == 1 {
            StatusCode::INTERNAL_SERVER_ERROR
        } else {
            StatusCode::NO_CONTENT
        }
    }

    /// Serves a fake webhook and returns its URL.
    async fn serve_webhook(router: Router) -> (Url, JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("fake webhook should bind");
        let url = Url::parse(&format!(
            "http://{}/",
            listener
                .local_addr()
                .expect("fake webhook should have an address")
        ))
        .expect("fake webhook URL should parse");
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("fake webhook should run");
        });
        (url, server)
    }

    /// Starts a reporter that sends a report every 10 ms and waits up to a minute for each.
    fn start_reporter(url: Url, metrics: Arc<Metrics>) -> DiscordReporter {
        DiscordReporter::spawn(
            http_client_builder(Duration::from_mins(1))
                .build()
                .expect("test HTTP client should build"),
            url,
            metrics,
            Duration::from_millis(10),
        )
    }

    #[tokio::test]
    async fn keeps_counters_until_a_report_is_delivered() {
        let metrics = Arc::new(Metrics::default());
        let (totals, mut received) = mpsc::unbounded_channel();
        let fake = FakeWebhook {
            metrics: Arc::clone(&metrics),
            calls: Arc::new(Mutex::new(0)),
            totals,
        };
        let (url, server) =
            serve_webhook(Router::new().route("/", post(webhook)).with_state(fake)).await;

        let reporter = start_reporter(url, Arc::clone(&metrics));
        for _ in 0..3 {
            metrics.increment_uuid_requests();
        }

        let mut reports = Vec::new();
        for _ in 0..3 {
            let total = tokio::time::timeout(Duration::from_secs(5), received.recv())
                .await
                .expect("the reporter should keep sending reports")
                .expect("the fake webhook should stay up");
            reports.push(total);
        }
        reporter.shutdown().await;
        server.abort();

        // The second report still includes the 3 requests of the failed first report. After
        // it succeeds, the third report only covers the 2 requests added during that send.
        assert_eq!(
            reports,
            ["**Total:** 3", "**Total:** 4", "**Total:** 2"],
            "a failed send must not drop its counters"
        );
    }

    #[tokio::test]
    async fn shutdown_does_not_wait_for_a_slow_webhook() {
        let (started, mut sends) = mpsc::unbounded_channel();
        let never_answers = move || {
            started
                .send(())
                .expect("the test should still wait for the report");
            std::future::pending::<StatusCode>()
        };
        let (url, server) = serve_webhook(Router::new().route("/", post(never_answers))).await;
        let reporter = start_reporter(url, Arc::new(Metrics::default()));

        tokio::time::timeout(Duration::from_secs(5), sends.recv())
            .await
            .expect("the reporter should send a report")
            .expect("the fake webhook should stay up");
        tokio::time::timeout(Duration::from_secs(5), reporter.shutdown())
            .await
            .expect("shutdown should cancel the pending report");
        server.abort();
    }
}
