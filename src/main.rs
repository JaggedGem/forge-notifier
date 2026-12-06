mod discord;
mod hypixel;
mod store;
mod timing;

use std::{
    env,
    num::{NonZeroU32, NonZeroU64},
    path::PathBuf,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail, ensure};
use discord::Discord;
use hypixel::{Hypixel, ProfileSelector};
use reqwest::{Client, Url, header::HeaderValue};
use store::Store;
use timing::Durations;
use tokio::time::{Instant, sleep_until};
use uuid::Uuid;

const PROFILES_URL: &str = "https://api.hypixel.net/v2/skyblock/profiles";
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);

struct Config {
    api_key: HeaderValue,
    player_uuid: Uuid,
    player_name: Option<String>,
    profile: ProfileSelector,
    webhook: Option<Url>,
    mention_user_id: Option<NonZeroU64>,
    mention_cooldown: Duration,
    interval: Duration,
    database: PathBuf,
}

impl Config {
    fn load(dry_run: bool) -> Result<Self> {
        match dotenvy::dotenv() {
            Ok(_) => (),
            Err(dotenvy::Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(_) => bail!("could not load .env"),
        }

        let mut api_key = HeaderValue::from_str(&required("HYPIXEL_API_KEY")?)
            .map_err(|_| anyhow::anyhow!("HYPIXEL_API_KEY is not a valid HTTP header value"))?;
        api_key.set_sensitive(true);
        let player_uuid = Uuid::parse_str(&required("PLAYER_UUID")?)
            .map_err(|_| anyhow::anyhow!("PLAYER_UUID must be a Minecraft UUID"))?;
        let profile = match (
            setting("SKYBLOCK_PROFILE_UUID"),
            setting("SKYBLOCK_PROFILE_NAME"),
        ) {
            (Some(_), Some(_)) => bail!("set only one SkyBlock profile selector"),
            (Some(id), None) => ProfileSelector::Id(
                Uuid::parse_str(&id)
                    .map_err(|_| anyhow::anyhow!("SKYBLOCK_PROFILE_UUID must be a UUID"))?,
            ),
            (None, Some(name)) => ProfileSelector::Name(name),
            (None, None) => ProfileSelector::Selected,
        };
        let seconds = setting("POLL_INTERVAL_SECONDS")
            .map_or(Ok(60), |value| value.parse::<u32>())
            .map_err(|_| anyhow::anyhow!("POLL_INTERVAL_SECONDS must be a positive integer"))?;
        ensure!(
            seconds > 0,
            "POLL_INTERVAL_SECONDS must be a positive integer"
        );
        let mention_user_id = setting("DISCORD_MENTION_USER_ID")
            .map(|value| value.parse::<NonZeroU64>())
            .transpose()
            .map_err(|_| {
                anyhow::anyhow!("DISCORD_MENTION_USER_ID must be a numeric Discord user ID")
            })?;
        let mention_cooldown_polls = setting("DISCORD_MENTION_COOLDOWN_POLLS")
            .map(|value| value.parse::<NonZeroU32>())
            .transpose()
            .map_err(|_| {
                anyhow::anyhow!("DISCORD_MENTION_COOLDOWN_POLLS must be a positive integer")
            })?
            .map_or(3, NonZeroU32::get);

        let webhook = if dry_run {
            None
        } else {
            let url = Url::parse(&required("DISCORD_WEBHOOK_URL")?)
                .map_err(|_| anyhow::anyhow!("DISCORD_WEBHOOK_URL must be a valid HTTPS URL"))?;
            ensure!(
                url.scheme() == "https"
                    && url.host().is_some()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.fragment().is_none(),
                "DISCORD_WEBHOOK_URL must be an HTTPS URL without credentials or a fragment"
            );
            Some(url)
        };
        let default_database = if dry_run {
            "forge-notifier-dry-run.sqlite3"
        } else {
            "forge-notifier.sqlite3"
        };
        let interval = Duration::from_secs(u64::from(seconds));
        Ok(Self {
            api_key,
            player_uuid,
            player_name: setting("PLAYER_NAME"),
            profile,
            webhook,
            mention_user_id,
            mention_cooldown: interval.saturating_mul(mention_cooldown_polls),
            interval,
            database: setting("DATABASE_PATH")
                .unwrap_or_else(|| default_database.to_owned())
                .into(),
        })
    }
}

fn setting(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn required(name: &str) -> Result<String> {
    setting(name).with_context(|| format!("set {name} in the environment or .env"))
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

fn http_client() -> Result<Client> {
    Ok(Client::builder()
        .timeout(HTTP_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .build()?)
}

#[tokio::main]
async fn main() -> Result<()> {
    let dry_run = match env::args().skip(1).collect::<Vec<_>>().as_slice() {
        [] => false,
        [arg] if arg == "--dry-run" => true,
        [arg] if arg == "--help" || arg == "-h" => {
            println!(
                "Usage: forge-notifier [--dry-run]\n\nConfiguration is read from the environment or .env."
            );
            return Ok(());
        }
        _ => bail!("usage: forge-notifier [--dry-run]"),
    };
    let config = Config::load(dry_run)?;
    let client = http_client()?;
    let mut store = Store::open(&config.database).await?;
    let durations = Durations::load()?;
    let hypixel = Hypixel::new(
        client.clone(),
        Url::parse(PROFILES_URL)?,
        config.api_key,
        config.player_uuid,
        config.profile,
    );
    let player_uuid = config.player_uuid.simple().to_string();
    let player = config.player_name.as_deref().unwrap_or(&player_uuid);
    let mut discord = Discord::new(
        client,
        config.webhook,
        player,
        config.mention_user_id,
        config.mention_cooldown,
    );

    let shutdown = tokio::signal::ctrl_c();
    tokio::pin!(shutdown);
    let mut next_poll = Instant::now();
    let mut first_snapshot = true;
    loop {
        if next_poll <= Instant::now() {
            let (snapshot, rate_delay) = tokio::select! {
                biased;
                signal = &mut shutdown => return Ok(signal?),
                result = hypixel.poll() => result,
            };
            match snapshot {
                Ok(snapshot) => {
                    let now = now_ms();
                    store
                        .observe(&player_uuid, &snapshot, &durations, now)
                        .await?;
                    if first_snapshot {
                        let jobs = store.snapshot_jobs(&player_uuid, &snapshot).await?;
                        discord.queue_startup(&snapshot, &jobs, now);
                        first_snapshot = false;
                    }
                }
                Err(reason) => eprintln!("Hypixel poll failed ({reason}). Keeping tracked jobs."),
            }
            next_poll = Instant::now() + config.interval.max(rate_delay);
        }

        let now = now_ms();
        let delivery_at = discord.next_attempt(&mut store, &player_uuid).await?;
        if delivery_at.is_some_and(|at| at <= now) {
            // Finish and record an in-flight delivery even if Ctrl-C arrives during the request.
            discord.deliver(&mut store, &player_uuid, now).await?;
            tokio::select! {
                biased;
                signal = &mut shutdown => return Ok(signal?),
                () = std::future::ready(()) => (),
            }
            continue;
        }
        let wake = delivery_at.map_or(next_poll, |at| {
            next_poll.min(Instant::now() + Duration::from_millis(at.saturating_sub(now) as u64))
        });
        tokio::select! {
            signal = &mut shutdown => return Ok(signal?),
            () = sleep_until(wake) => (),
        }
    }
}

#[cfg(test)]
mod tests;
