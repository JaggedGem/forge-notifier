# forge-notifier

`forge-notifier` polls one Hypixel SkyBlock player and sends one Discord webhook embed per Forge job that becomes ready. Each embed shows the slot, item, player, profile, start and finish times, original and adjusted durations, and speed bonuses. Discord renders the timestamps in each recipient’s time zone.

## Run it

Install Rust 1.94 or newer, a C compiler, and CMake. Cargo builds the bundled SQLite library. Copy the example configuration, then fill in the Hypixel API key, Minecraft UUID, and Discord webhook URL.

```bash
cp .env.example .env
cargo run --locked -- --dry-run
cargo run --release --locked
```

Dry-run mode polls Hypixel and prints each eligible embed as JSON. It requires a Hypixel key and player UUID. By default it uses `forge-notifier-dry-run.sqlite3`, while normal mode uses `forge-notifier.sqlite3`. A preview leaves the job eligible for live delivery if both modes use the same `DATABASE_PATH`. Use Ctrl-C to stop the process.

| Setting | Purpose |
| --- | --- |
| `HYPIXEL_API_KEY` | Application key from the Hypixel Developer Dashboard. |
| `PLAYER_UUID` | Minecraft UUID, with or without dashes. |
| `DISCORD_WEBHOOK_URL` | Discord webhook URL. Optional in dry-run mode. |
| `SKYBLOCK_PROFILE_UUID` | Track a specific profile UUID. |
| `SKYBLOCK_PROFILE_NAME` | Track a profile by its in-game name, matched case-insensitively. |
| `PLAYER_NAME` | Optional display name for the embed. Defaults to the player UUID. |
| `POLL_INTERVAL_SECONDS` | Seconds between profile requests. Defaults to `60`. Hypixel rate limits can extend this delay. |
| `DATABASE_PATH` | Optional path to the SQLite state file. |

Set at most one profile selector. When both are empty, the notifier follows the profile marked `selected`. A profile UUID disambiguates profiles that share a name. Environment variables take precedence over `.env`. Keep `.env` and the webhook URL private. [Hypixel Public API](https://api.hypixel.net/)

## Timing

The notifier reads Quick Forge from the active mining skill tree, including an explicit mining loadout selection and perk toggle where supplied. Levels 1–19 reduce the duration by `10 + 0.5 × level` percent. Level 20 and above use 30%. A missing or disabled perk gives 0%. Golden Plate takes 6 hours at base speed and 4 hours 12 minutes with level 20. [Heart of the Mountain perk rules](https://hypixelskyblock.minecraft.wiki/w/Heart_of_the_Mountain#Quick_Forge) · [Forge recipes](https://hypixelskyblock.minecraft.wiki/w/Forging)

The SQLite row saves the recipe and effective Quick Forge level at first observation. In-game Quick Forge changes can apply retroactively, so a loadout change can make the saved estimate differ from the game timer. The published Forge payload shape gives `startTime`, so finish times are normally estimates. An explicit job-level `endTime`, `completionTime`, or `finishTime` in Unix milliseconds takes precedence when present. Estimates use Quick Forge alone because Cole’s Molten Forge and Gemstone Gauntlet’s Kinetic reductions require additional job-specific data. [Forge speed modifiers](https://hypixelskyblock.minecraft.wiki/w/Forging#Mechanics) · [SkyCrypt’s profile types](https://github.com/SkyCryptWebsite/SkyCrypt-Types/blob/main/profile.go)

Update [data/forge-durations.json](data/forge-durations.json) when recipes change. Each entry maps a Hypixel item ID to its display name and unmodified duration in whole seconds. Increment `version` and rebuild after editing it. The initial 116 recipes come from SkyCrypt’s `FORGE` table, with the upstream blob SHA recorded in the JSON. An unknown item ID is logged when first seen. Its alert can be scheduled after a table update supplies its duration, using the Quick Forge level saved when the job was first observed. [SkyCrypt mining constants](https://github.com/SkyCryptWebsite/SkyCrypt-Backend/blob/dev/src/constants/mining.go)

## Tracking and delivery

- The first complete snapshot for each player and profile skips jobs whose timers have already elapsed. The notifier identifies future alerts by profile UUID, player UUID, slot, item ID, and start time.
- The notifier queues a newly due alert after a complete Forge snapshot. Failed requests and missing or malformed Forge data preserve saved jobs. An explicit empty `forge_1` object is a valid empty snapshot.
- After a restart, a complete snapshot can recover alerts for jobs tracked before downtime. A job seen missing before its deadline can only become eligible after it reappears. A newer job’s start time can reveal early slot reuse across a poll gap. Already queued Discord alerts can still be sent during a Hypixel outage.
- Discord confirms each post through `wait=true`. The notifier stores the returned message ID and delivery time in SQLite. It retries `429`, network failures, timeouts, `5xx`, and missing confirmations using backoff. A permanent Discord rejection leaves alerts queued until you correct the webhook and restart the process. [Discord webhook confirmation](https://docs.discord.com/developers/resources/webhook#execute-webhook) · [Discord rate limits](https://docs.discord.com/developers/topics/rate-limits)
- A duplicate is possible if Discord accepts a post and the client loses the confirmation or stops before SQLite records it. Keep the same database across restarts to retain deduplication and retry state. The notifier locks the database against a second notifier process using the same file.

Run `cargo test --locked` to check the timing regression, profile selection, restart and slot reuse behavior, and delivery retries against local mock HTTP servers.
