use std::{
    collections::{BTreeMap, HashMap},
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result, anyhow, ensure};
use reqwest::{
    Client, StatusCode, Url,
    header::{HeaderMap, HeaderValue, RETRY_AFTER},
};
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

pub enum ProfileSelector {
    Selected,
    Id(Uuid),
    Name(String),
}

pub struct Snapshot {
    pub profile_id: String,
    pub profile_name: String,
    pub quick_forge_level: i64,
    pub unlocked_slots: Option<i64>,
    pub jobs: BTreeMap<i64, ForgeJob>,
}

// The first two slots unlock at tier 2, followed by one per tier through tier 7.
const SLOT_UNLOCK_XP: [f64; 7] = [
    3_000.0, 3_000.0, 12_000.0, 37_000.0, 97_000.0, 197_000.0, 347_000.0,
];
pub const MAX_FORGE_SLOTS: i64 = SLOT_UNLOCK_XP.len() as i64;

#[derive(Deserialize)]
pub struct ForgeJob {
    pub id: String,
    pub slot: u32,
    #[serde(rename = "startTime")]
    pub start_ms: i64,
    #[serde(rename = "endTime", alias = "completionTime", alias = "finishTime")]
    pub api_finish_ms: Option<i64>,
}

#[derive(Deserialize)]
struct ProfilesResponse {
    success: bool,
    profiles: Option<Vec<Profile>>,
}

#[derive(Deserialize)]
struct Profile {
    profile_id: Option<Uuid>,
    cute_name: Option<String>,
    #[serde(default)]
    selected: bool,
    members: Option<HashMap<Uuid, Value>>,
}

#[derive(Deserialize)]
struct Member {
    forge: Forge,
    skill_tree: Option<SkillTree>,
    mining_core: Option<MiningCore>,
}

#[derive(Deserialize)]
struct Forge {
    forge_processes: ForgeProcesses,
}

#[derive(Deserialize)]
struct ForgeProcesses {
    forge_1: HashMap<String, ForgeJob>,
}

#[derive(Deserialize)]
struct SkillTree {
    #[serde(default)]
    nodes: HashMap<String, MiningNodes>,
    experience: Option<Value>,
    // Use the live nodes unless the response also supplies an explicit selection and its trees.
    selected_loadout: Option<MiningSelection>,
    loadouts: Option<MiningLoadouts>,
}

#[derive(Deserialize)]
struct MiningCore {
    nodes: Option<MiningNodes>,
    experience: Option<Value>,
    #[serde(alias = "selected_loadout")]
    selected_slot: Option<LoadoutId>,
    #[serde(alias = "loadouts")]
    slots: Option<HashMap<String, MiningLoadout>>,
}

#[derive(Deserialize)]
struct MiningSelection {
    mining: Option<LoadoutId>,
}

#[derive(Deserialize)]
struct MiningLoadouts {
    mining: Option<HashMap<String, MiningLoadout>>,
}

#[derive(Deserialize)]
struct MiningLoadout {
    nodes: MiningNodes,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum LoadoutId {
    Name(String),
    Number(u32),
}

type MiningNodes = HashMap<String, Value>;

impl Member {
    fn unlocked_slots(&self) -> Option<i64> {
        let xp = self
            .skill_tree
            .as_ref()
            .and_then(|tree| tree.experience.as_ref())
            .and_then(|experience| experience.get("mining"))
            .and_then(Value::as_f64)
            .or_else(|| self.mining_core.as_ref()?.experience.as_ref()?.as_f64())?;
        (xp >= 0.0).then(|| SLOT_UNLOCK_XP.partition_point(|&required| required <= xp) as i64)
    }

    fn quick_forge_level(&self) -> Result<i64> {
        let live = match self.skill_tree.as_ref() {
            Some(tree) => tree.active_mining_nodes()?,
            None => None,
        };
        let nodes = match (live, self.mining_core.as_ref()) {
            (None, Some(core)) => active_nodes(
                core.selected_slot.as_ref(),
                core.slots.as_ref(),
                core.nodes.as_ref(),
            )?,
            _ => live,
        };
        let Some(nodes) = nodes else { return Ok(0) };
        let toggle = nodes
            .get("toggle_quick_forge")
            .or_else(|| nodes.get("toggle_forge_time"));
        if let Some(toggle) = toggle
            && !toggle.as_bool().context("invalid Quick Forge toggle")?
        {
            return Ok(0);
        }
        match nodes.get("quick_forge").or_else(|| nodes.get("forge_time")) {
            Some(level) => level
                .as_i64()
                .filter(|level| *level >= 0)
                .context("invalid Quick Forge level"),
            None => Ok(0),
        }
    }
}

impl SkillTree {
    fn active_mining_nodes(&self) -> Result<Option<&MiningNodes>> {
        let live = self.nodes.get("mining");
        let selection = self
            .selected_loadout
            .as_ref()
            .and_then(|selection| selection.mining.as_ref());
        let saved = self
            .loadouts
            .as_ref()
            .and_then(|loadouts| loadouts.mining.as_ref());
        active_nodes(selection, saved, live)
    }
}

fn active_nodes<'a>(
    selection: Option<&LoadoutId>,
    saved: Option<&'a HashMap<String, MiningLoadout>>,
    live: Option<&'a MiningNodes>,
) -> Result<Option<&'a MiningNodes>> {
    if let (Some(selection), Some(saved)) = (selection, saved) {
        let entry = match selection {
            LoadoutId::Name(name) => saved.get(name),
            LoadoutId::Number(number) => saved.get(&number.to_string()),
        }
        .context("selected mining loadout is missing")?;
        return Ok(Some(&entry.nodes));
    }
    Ok(live)
}

impl ProfilesResponse {
    fn snapshot(self, player: Uuid, selector: &ProfileSelector) -> Result<Snapshot> {
        ensure!(self.success, "API reported failure");
        let profiles = self.profiles.context("profiles list is missing")?;
        let mut matches = profiles.into_iter().filter(|profile| match selector {
            ProfileSelector::Selected => profile.selected,
            ProfileSelector::Id(id) => profile.profile_id.as_ref() == Some(id),
            ProfileSelector::Name(name) => profile
                .cute_name
                .as_ref()
                .is_some_and(|candidate| candidate.eq_ignore_ascii_case(name)),
        });
        let profile = matches.next().context("requested profile is missing")?;
        ensure!(
            matches.next().is_none(),
            "profile selection is ambiguous; use a profile UUID"
        );

        let mut members = profile.members.context("profile members are missing")?;
        let tracked = members
            .remove(&player)
            .context("tracked player is missing from the profile")?;
        let member: Member = serde_json::from_value(tracked)
            .map_err(|_| anyhow!("forge or skill tree data is incomplete"))?;
        let quick_forge_level = member.quick_forge_level()?;
        let unlocked_slots = member.unlocked_slots();
        let mut jobs = BTreeMap::new();
        for mut job in member.forge.forge_processes.forge_1.into_values() {
            ensure!(
                !job.id.is_empty()
                    && job.id.len() <= 128
                    && job.id.bytes().all(|byte| byte.is_ascii_graphic())
                    && job.slot > 0
                    && job.start_ms > 0,
                "invalid Forge job"
            );
            job.api_finish_ms = job.api_finish_ms.filter(|finish| *finish >= job.start_ms);
            ensure!(
                jobs.insert(i64::from(job.slot), job).is_none(),
                "duplicate Forge slot"
            );
        }
        let id = profile.profile_id.context("profile UUID is missing")?;
        let name = profile
            .cute_name
            .filter(|name| !name.trim().is_empty())
            .context("profile name is missing")?;
        Ok(Snapshot {
            profile_id: id.simple().to_string(),
            profile_name: name,
            quick_forge_level,
            unlocked_slots,
            jobs,
        })
    }
}

pub struct Hypixel {
    client: Client,
    endpoint: Url,
    key: HeaderValue,
    player: Uuid,
    selector: ProfileSelector,
}

impl Hypixel {
    pub fn new(
        client: Client,
        endpoint: Url,
        key: HeaderValue,
        player: Uuid,
        selector: ProfileSelector,
    ) -> Self {
        Self {
            client,
            endpoint,
            key,
            player,
            selector,
        }
    }

    pub async fn poll(&self) -> (Result<Snapshot>, Duration) {
        let request = self
            .client
            .get(self.endpoint.clone())
            .header("API-Key", self.key.clone())
            .query(&[("uuid", self.player.simple().to_string())]);
        let Ok(response) = request.send().await else {
            return (Err(anyhow!("request did not complete")), Duration::ZERO);
        };
        let status = response.status();
        let headers = response.headers();
        let exhausted = status == StatusCode::TOO_MANY_REQUESTS
            || header(headers, "ratelimit-remaining").and_then(|value| value.parse::<u32>().ok())
                == Some(0);
        let retry = retry_after(headers);
        let delay = if exhausted {
            header(headers, "ratelimit-reset")
                .and_then(seconds)
                .max(retry)
                .unwrap_or(Duration::from_secs(60))
        } else {
            retry.unwrap_or_default()
        };
        if !status.is_success() {
            return (Err(anyhow!("HTTP {}", status.as_u16())), delay);
        }
        let snapshot = response
            .json::<ProfilesResponse>()
            .await
            .map_err(|_| anyhow!("invalid profile response"))
            .and_then(|body| body.snapshot(self.player, &self.selector));
        (snapshot, delay)
    }
}

pub fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name)?.to_str().ok().map(str::trim)
}

pub fn seconds(value: &str) -> Option<Duration> {
    let value: f64 = value.parse().ok()?;
    // Round up to milliseconds so fractional rate limits cannot expire early.
    let ms = (value * 1000.0).ceil();
    (ms.is_finite() && (0.0..i64::MAX as f64).contains(&ms))
        .then(|| Duration::from_millis(ms as u64))
}

pub fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    let value = header(headers, RETRY_AFTER.as_str())?;
    seconds(value).or_else(|| {
        let at = httpdate::parse_http_date(value).ok()?;
        Some(at.duration_since(SystemTime::now()).unwrap_or_default())
    })
}
