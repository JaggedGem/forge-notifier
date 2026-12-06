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
    hypixel::{header, retry_after, seconds},
    store::{Job, Store},
    timing::quick_forge_permille,
};

pub struct Discord<'a> {
    client: Client,
    webhook: Option<Url>,
    player: &'a str,
    mention_user_id: Option<NonZeroU64>,
    paused: bool,
}

impl<'a> Discord<'a> {
    pub fn new(
        client: Client,
        webhook: Option<Url>,
        player: &'a str,
        mention_user_id: Option<NonZeroU64>,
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
            paused: false,
        }
    }

    pub async fn next_attempt(&self, store: &mut Store, player_uuid: &str) -> Result<Option<i64>> {
        if self.paused {
            return Ok(None);
        }
        store
            .next_attempt(player_uuid, self.webhook.is_none())
            .await
    }

    pub async fn deliver(&mut self, store: &mut Store, player_uuid: &str, now: i64) -> Result<()> {
        let Some(job) = store
            .due_job(player_uuid, self.webhook.is_none(), now)
            .await?
        else {
            return Ok(());
        };
        let payload = Payload::for_job(&job, self.player, self.mention_user_id)?;
        let Some(webhook) = self.webhook.as_ref() else {
            writeln!(
                io::stdout().lock(),
                "{}",
                serde_json::to_string_pretty(&payload)?
            )?;
            store.previewed(job.id, now).await?;
            return Ok(());
        };

        let requested_at = Instant::now();
        let (outcome, rate_delay) = self.post(webhook, &payload).await;
        let now = time_after(now, requested_at.elapsed());
        if let Some(delay) = rate_delay {
            store.throttle_discord(time_after(now, delay)).await?;
        }
        match outcome {
            Outcome::Confirmed(message_id) => store.delivered(job.id, &message_id, now).await?,
            Outcome::Retry(reason) => {
                let backoff = Duration::from_secs((5 * (1 << job.attempts.min(6))).min(300));
                let after = backoff.max(rate_delay.unwrap_or_default());
                store.retry(job.id, time_after(now, after)).await?;
                eprintln!(
                    "Discord delivery for {} needs a retry ({reason}). Retrying in {:.1}s.",
                    job.item_id,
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
            return (Outcome::Retry("request did not complete"), None);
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
            return (Outcome::Retry("HTTP 429 rate limit"), Some(delay));
        }
        if status.is_server_error() || status == StatusCode::REQUEST_TIMEOUT {
            return (Outcome::Retry("transient HTTP response"), delay);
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
            _ => Outcome::Retry("Discord message confirmation was missing"),
        };
        (outcome, delay)
    }
}

enum Outcome {
    Confirmed(String),
    Retry(&'static str),
    Rejected(u16),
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
    name: &'static str,
    value: String,
    inline: bool,
}

impl Payload {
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

fn field(name: &'static str, value: String, inline: bool) -> Field {
    Field {
        name,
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
