use std::{
    io::{self, Write},
    num::NonZeroU64,
    time::Duration,
};

use anyhow::{Context, Result};
use reqwest::{Client, StatusCode, Url};
use serde::{Deserialize, Serialize};
use tokio::time::Instant;

use crate::{
    HTTP_TIMEOUT,
    hypixel::{MAX_FORGE_SLOTS, Snapshot, header, retry_after, seconds},
    store::{Job, Store},
    timing::quick_forge_permille,
};

pub struct Discord<'a> {
    client: Client,
    webhook: Option<Url>,
    player: &'a str,
    mention_user_id: Option<NonZeroU64>,
    mention_cooldown: Duration,
    startup: Option<Startup>,
    paused: bool,
}

struct Startup {
    payload: Payload,
    retry_at_ms: i64,
    attempts: u32,
}

enum Delivery {
    Startup(Startup),
    Job(Job),
}

impl<'a> Discord<'a> {
    pub fn new(
        client: Client,
        webhook: Option<Url>,
        player: &'a str,
        mention_user_id: Option<NonZeroU64>,
        mention_cooldown: Duration,
    ) -> Self {
        let webhook = webhook.map(|mut url| {
            let pairs: Vec<_> = url
                .query_pairs()
                .into_owned()
                .filter(|(key, _)| key != "wait")
                .collect();
            url.query_pairs_mut()
                .clear()
                .extend_pairs(pairs)
                .append_pair("wait", "true");
            url
        });
        Self {
            client,
            webhook,
            player,
            mention_user_id,
            mention_cooldown,
            startup: None,
            paused: false,
        }
    }

    pub fn queue_startup(&mut self, snapshot: &Snapshot, jobs: &[Job], now: i64) {
        self.startup = Some(Startup {
            payload: Payload::for_startup(snapshot, jobs, self.player, now),
            retry_at_ms: now,
            attempts: 0,
        });
    }

    pub async fn next_attempt(&self, store: &mut Store, player_uuid: &str) -> Result<Option<i64>> {
        if self.paused {
            return Ok(None);
        }
        let dry_run = self.webhook.is_none();
        let job = store.next_job_attempt(player_uuid, dry_run).await?;
        let next = job
            .into_iter()
            .chain(self.startup.as_ref().map(|status| status.retry_at_ms))
            .min();
        if let Some(next) = next
            && !dry_run
        {
            return Ok(Some(next.max(store.discord_resume_ms().await?)));
        }
        Ok(next)
    }

    pub async fn deliver(&mut self, store: &mut Store, player_uuid: &str, now: i64) -> Result<()> {
        if self.paused || (self.webhook.is_some() && store.discord_resume_ms().await? > now) {
            return Ok(());
        }
        let dry_run = self.webhook.is_none();
        let delivery =
            if let Some(status) = self.startup.take_if(|status| status.retry_at_ms <= now) {
                Delivery::Startup(status)
            } else if let Some(job) = store.due_job(player_uuid, dry_run, now).await? {
                Delivery::Job(job)
            } else {
                return Ok(());
            };

        // Reserve before sending because Discord may accept a mention even if confirmation is lost.
        let reservation = if dry_run {
            time_after(now, self.mention_cooldown)
        } else {
            time_after(now, self.mention_cooldown.saturating_add(HTTP_TIMEOUT))
        };
        let mut mention = None;
        let job_payload;
        let (payload, attempts) = match &delivery {
            Delivery::Startup(status) => (&status.payload, status.attempts),
            Delivery::Job(job) => {
                if let Some(id) = self.mention_user_id
                    && store
                        .reserve_mention(&id.to_string(), dry_run, now, reservation)
                        .await?
                {
                    mention = Some(id);
                }
                job_payload = Payload::for_job(job, self.player, mention)?;
                (&job_payload, job.attempts)
            }
        };
        let Some(webhook) = self.webhook.as_ref() else {
            writeln!(
                io::stdout().lock(),
                "{}",
                serde_json::to_string_pretty(payload)?
            )?;
            if let Delivery::Job(job) = delivery {
                store.previewed(job.id, now).await?;
            }
            return Ok(());
        };

        let requested_at = Instant::now();
        let (outcome, rate_delay) = self.post(webhook, payload).await;
        let now = time_after(now, requested_at.elapsed());
        if let Some(delay) = rate_delay {
            store.throttle_discord(time_after(now, delay)).await?;
        }
        if let Some(id) = mention {
            let resume = if matches!(
                outcome,
                Outcome::Rejected(_)
                    | Outcome::Retry {
                        rate_limited: true,
                        ..
                    }
            ) {
                now
            } else {
                time_after(now, self.mention_cooldown)
            };
            store
                .settle_mention(&id.to_string(), reservation, resume)
                .await?;
        }
        match outcome {
            Outcome::Confirmed(message_id) => {
                if let Delivery::Job(job) = delivery {
                    store.delivered(job.id, &message_id, now).await?;
                }
            }
            Outcome::Retry { reason, .. } => {
                let backoff = Duration::from_secs((5 * (1 << attempts.min(6))).min(300));
                let after = backoff.max(rate_delay.unwrap_or_default());
                let retry_at_ms = time_after(now, after);
                let label = match delivery {
                    Delivery::Startup(mut status) => {
                        status.attempts = attempts.saturating_add(1);
                        status.retry_at_ms = retry_at_ms;
                        self.startup = Some(status);
                        "startup Forge status".to_owned()
                    }
                    Delivery::Job(job) => {
                        store.retry(job.id, retry_at_ms).await?;
                        job.item_id
                    }
                };
                eprintln!(
                    "Discord delivery for {label} needs a retry ({reason}). Retrying in {:.1}s.",
                    after.as_secs_f64()
                );
            }
            Outcome::Rejected(status) => {
                self.paused = true;
                eprintln!(
                    "Discord rejected delivery (HTTP {status}). Alerts remain queued. Restart after correcting the webhook."
                );
            }
        }
        Ok(())
    }

    async fn post(&self, webhook: &Url, payload: &Payload) -> (Outcome, Option<Duration>) {
        let Ok(response) = self.client.post(webhook.clone()).json(payload).send().await else {
            return (Outcome::retry("request did not complete"), None);
        };
        let status = response.status();
        let headers = response.headers();
        let reset_after = if header(headers, "x-ratelimit-remaining") == Some("0")
            || status == StatusCode::TOO_MANY_REQUESTS
        {
            header(headers, "x-ratelimit-reset-after").and_then(seconds)
        } else {
            None
        };
        let delay = retry_after(headers).max(reset_after);

        if status == StatusCode::TOO_MANY_REQUESTS {
            #[derive(Deserialize)]
            struct Limit {
                retry_after: Option<f64>,
            }
            let body = response
                .json::<Limit>()
                .await
                .ok()
                .and_then(|body| body.retry_after)
                .and_then(|value| seconds(&value.to_string()));
            let delay = delay.max(body).unwrap_or(Duration::from_secs(5));
            return (
                Outcome::Retry {
                    reason: "HTTP 429 rate limit",
                    rate_limited: true,
                },
                Some(delay),
            );
        }
        if status.is_server_error() || status == StatusCode::REQUEST_TIMEOUT {
            return (Outcome::retry("transient HTTP response"), delay);
        }
        if !status.is_success() {
            return (Outcome::Rejected(status.as_u16()), delay);
        }

        #[derive(Deserialize)]
        struct Confirmation {
            id: String,
        }
        let outcome = match response.json::<Confirmation>().await {
            Ok(message) if message.id.parse::<u64>().is_ok_and(|id| id > 0) => {
                Outcome::Confirmed(message.id)
            }
            _ => Outcome::retry("Discord message confirmation was missing"),
        };
        (outcome, delay)
    }
}

enum Outcome {
    Confirmed(String),
    Retry {
        reason: &'static str,
        rate_limited: bool,
    },
    Rejected(u16),
}

impl Outcome {
    fn retry(reason: &'static str) -> Self {
        Self::Retry {
            reason,
            rate_limited: false,
        }
    }
}

fn time_after(now: i64, duration: Duration) -> i64 {
    now.saturating_add(i64::try_from(duration.as_nanos().div_ceil(1_000_000)).unwrap_or(i64::MAX))
}

#[derive(Serialize)]
pub struct Payload {
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<String>,
    embeds: [Embed; 1],
    allowed_mentions: AllowedMentions,
}

#[derive(Serialize)]
#[serde(untagged)]
enum AllowedMentions {
    Disabled { parse: [&'static str; 0] },
    User { users: [String; 1] },
}

#[derive(Serialize)]
struct Embed {
    title: String,
    description: String,
    fields: Vec<Field>,
}

#[derive(Serialize)]
struct Field {
    name: String,
    value: String,
    inline: bool,
}

impl Payload {
    fn for_startup(snapshot: &Snapshot, jobs: &[Job], player: &str, now: i64) -> Self {
        let minimum_unlocked = snapshot
            .jobs
            .last_key_value()
            .map_or(0, |(&slot, _)| slot.max(2));
        let unlocked = snapshot
            .unlocked_slots
            .unwrap_or_default()
            .max(minimum_unlocked);
        let extra = snapshot
            .jobs
            .keys()
            .copied()
            .filter(|&slot| slot > MAX_FORGE_SLOTS);
        let fields = (1..=MAX_FORGE_SLOTS)
            .chain(extra)
            .map(|slot| {
                let status = match jobs.iter().find(|job| job.slot == slot) {
                    Some(job) => {
                        let reported_finish = snapshot
                            .jobs
                            .get(&slot)
                            .and_then(|observed| observed.api_finish_ms);
                        startup_job_status(job, reported_finish, now)
                    }
                    None if slot <= unlocked => "Empty".to_owned(),
                    None if snapshot.unlocked_slots.is_some() => "Locked".to_owned(),
                    None => "Availability unknown".to_owned(),
                };
                field(format!("Slot {slot}"), status, false)
            })
            .collect();
        Self {
            content: None,
            embeds: [Embed {
                title: "Forge status at startup".to_owned(),
                description: format!(
                    "**{}** · {}\nChecked {}",
                    discord_text(player),
                    discord_text(&snapshot.profile_name),
                    timestamp(now)
                ),
                fields,
            }],
            allowed_mentions: AllowedMentions::Disabled { parse: [] },
        }
    }

    pub fn for_job(job: &Job, player: &str, mention_user_id: Option<NonZeroU64>) -> Result<Self> {
        let recipe = &job
            .recipe
            .as_ref()
            .context("queued Forge job needs a recipe")?
            .recipe;
        let finish = job
            .finish_ms()
            .context("queued Forge job needs a finish time")?;
        let (finish_label, readiness) = if job.api_finish_ms.is_some() {
            (
                "Finish time (Hypixel API)",
                "The finish time reported by Hypixel has passed.",
            )
        } else {
            (
                "Finish time (estimated)",
                "Readiness is inferred from the estimated Forge timer.",
            )
        };
        let level = job.quick_forge_level;
        let reduction = quick_forge_permille(level);
        let bonus = if reduction == 0 {
            "None".to_owned()
        } else {
            format!(
                "Quick Forge level {level} ({}% shorter)",
                reduction as f64 / 10.0
            )
        };
        let bonuses = if job.api_finish_ms.is_some() {
            format!(
                "At first observation: {bonus}. The API supplies the finish time without a bonus breakdown."
            )
        } else {
            bonus
        };

        let (content, allowed_mentions) = match mention_user_id {
            Some(id) => (
                Some(format!("<@{id}>")),
                AllowedMentions::User {
                    users: [id.to_string()],
                },
            ),
            None => (None, AllowedMentions::Disabled { parse: [] }),
        };
        Ok(Self {
            content,
            embeds: [Embed {
                title: format!("Forge slot {} is ready to claim", job.slot),
                description: format!("**{}**\n{readiness}", discord_text(&recipe.name)),
                fields: vec![
                    field("Player", discord_text(player), true),
                    field("Profile", discord_text(&job.profile_name), true),
                    field("Item ID", discord_text(&job.item_id), true),
                    field("Start time", timestamp(job.start_ms), true),
                    field(finish_label, timestamp(finish), true),
                    field("Base duration", duration_text(recipe.base_ms()), true),
                    field(
                        "Adjusted duration",
                        duration_text(finish - job.start_ms),
                        true,
                    ),
                    field("Speed bonuses", bonuses, false),
                ],
            }],
            allowed_mentions,
        })
    }
}

fn startup_job_status(job: &Job, reported_finish_ms: Option<i64>, now: i64) -> String {
    let item = discord_text(
        job.recipe
            .as_ref()
            .map_or(&job.item_id, |saved| &saved.recipe.name),
    );
    let reported = reported_finish_ms.or(job.api_finish_ms);
    let Some(finish) = reported.or_else(|| job.finish_ms()) else {
        return format!("**{item}**\nFinish time unavailable");
    };
    let status = match (finish <= now, reported.is_some()) {
        (true, true) => "Ready to claim",
        (true, false) => "Ready to claim (estimated)",
        _ => "Forging",
    };
    let finish_label = if reported.is_some() {
        "Finish"
    } else {
        "Estimated finish"
    };
    format!(
        "{status} · **{item}**\n{finish_label} {} (<t:{}:R>)",
        timestamp(finish),
        finish / 1000
    )
}

fn field(name: impl Into<String>, value: String, inline: bool) -> Field {
    Field {
        name: name.into(),
        value,
        inline,
    }
}

fn timestamp(ms: i64) -> String {
    format!("<t:{}:F>", ms / 1000)
}

fn discord_text(value: &str) -> String {
    // The cap also leaves space for Markdown escapes and keeps fields under Discord's limit.
    let mut output = String::new();
    for character in value.chars().take(256) {
        if "\\`*_{}[]()<>|~".contains(character) {
            output.push('\\');
        }
        output.push(if character.is_control() {
            ' '
        } else {
            character
        });
    }
    output
}

fn duration_text(mut ms: i64) -> String {
    let mut parts = Vec::new();
    for (unit, size) in [
        ("d", 86_400_000),
        ("h", 3_600_000),
        ("m", 60_000),
        ("s", 1000),
        ("ms", 1),
    ] {
        if ms >= size {
            parts.push(format!("{}{unit}", ms / size));
            ms %= size;
        }
    }
    if parts.is_empty() {
        "0s".to_owned()
    } else {
        parts.join(" ")
    }
}
