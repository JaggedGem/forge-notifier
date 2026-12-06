use std::{
    collections::VecDeque,
    num::NonZeroU64,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Router,
    body::to_bytes,
    extract::{Request, State},
    http::{HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use reqwest::Url;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{net::TcpListener, task::JoinHandle};
use uuid::Uuid;

use crate::{
    discord::{Discord, Payload},
    http_client,
    hypixel::{Hypixel, ProfileSelector, Snapshot},
    store::Store,
    timing::{Durations, quick_forge_permille},
};

const PLAYER: &str = "0123456789abcdef0123456789abcdef";
const APPLE: &str = "11111111111111111111111111111111";
const LEMON: &str = "22222222222222222222222222222222";
const START: i64 = 1796543770454;
const FINISH: i64 = 1796558890454;

struct RequestLog {
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Option<Value>,
}

#[derive(Default)]
struct MockState {
    requests: Vec<RequestLog>,
    responses: VecDeque<Response>,
}

struct Mock {
    base: Url,
    state: Arc<Mutex<MockState>>,
    server: JoinHandle<()>,
}

impl Mock {
    async fn start(responses: Vec<Response>) -> Self {
        let state = Arc::new(Mutex::new(MockState {
            requests: Vec::new(),
            responses: responses.into(),
        }));
        let app = Router::new()
            .fallback(mock_handler)
            .with_state(state.clone());
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let base = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            base,
            state,
            server,
        }
    }

    fn hypixel(&self, selector: ProfileSelector) -> Hypixel {
        Hypixel::new(
            http_client().unwrap(),
            self.base.join("v2/skyblock/profiles").unwrap(),
            "test-key".parse().unwrap(),
            Uuid::parse_str(PLAYER).unwrap(),
            selector,
        )
    }

    fn discord(&self, mention_user_id: Option<NonZeroU64>) -> Discord<'static> {
        let url = self
            .base
            .join("api/webhooks/test/secret?wait=false&thread_id=42")
            .unwrap();
        Discord::new(
            http_client().unwrap(),
            Some(url),
            "TestPlayer",
            mention_user_id,
            Duration::from_secs(180),
        )
    }
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn mock_handler(State(state): State<Arc<Mutex<MockState>>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let body = to_bytes(body, 64 * 1024).await.unwrap();
    let mut state = state.lock().unwrap();
    state.requests.push(RequestLog {
        method: parts.method,
        uri: parts.uri,
        headers: parts.headers,
        body: serde_json::from_slice(&body).ok(),
    });
    state
        .responses
        .pop_front()
        .expect("unexpected HTTP request")
}

fn response(status: StatusCode, body: Value, headers: &[(&str, &str)]) -> Response {
    let mut response = (status, axum::Json(body)).into_response();
    for &(name, value) in headers {
        response.headers_mut().insert(
            name.parse::<axum::http::HeaderName>().unwrap(),
            value.parse().unwrap(),
        );
    }
    response
}

fn plate(slot: u32, start: i64) -> Value {
    json!({"id": "GOLDEN_PLATE", "slot": slot, "startTime": start})
}

fn member(jobs: Value, level: i64) -> Value {
    json!({
        "skill_tree": {"nodes": {"mining": {"quick_forge": level}}},
        "forge": {"forge_processes": {"forge_1": jobs}}
    })
}

fn profile(id: &str, name: &str, selected: bool, tracked: Value) -> Value {
    json!({"profile_id": id, "cute_name": name, "selected": selected, "members": { (PLAYER): tracked }})
}

fn profiles(profiles: Vec<Value>) -> Value {
    json!({"success": true, "profiles": profiles})
}

fn apple(tracked: Value) -> Response {
    response(
        StatusCode::OK,
        profiles(vec![profile(APPLE, "Apple", true, tracked)]),
        &[],
    )
}

async fn snapshot(hypixel: &Hypixel) -> Snapshot {
    hypixel.poll().await.0.unwrap()
}

fn test_db() -> (TempDir, std::path::PathBuf) {
    let directory = tempfile::tempdir().unwrap();
    let db = directory.path().join("forge.sqlite3");
    (directory, db)
}

#[test]
fn golden_plate_and_quick_forge_levels() {
    let recipe = Durations::load()
        .unwrap()
        .get("GOLDEN_PLATE")
        .unwrap()
        .recipe;
    assert_eq!(recipe.base_ms(), 21_600_000);
    assert_eq!(recipe.adjusted_ms(20), 15_120_000);
    assert_eq!(START + recipe.adjusted_ms(20), FINISH);
    assert_eq!(
        [0, 1, 10, 19, 20, 21].map(quick_forge_permille),
        [0, 105, 150, 195, 300, 300]
    );
}

#[tokio::test]
async fn selects_profiles_and_uses_player_member_and_active_quick_forge() {
    let mut selected = member(json!({"wrong-key": plate(1, START)}), 20);
    selected["skill_tree"]["selected_loadout"] = json!({"mining": 2});
    selected["skill_tree"]["loadouts"] = json!({"mining": {
        "1": {"nodes": {"quick_forge": 20}},
        "2": {"nodes": {"quick_forge": 19, "toggle_quick_forge": false}}
    }});
    let mut lemon = profile(LEMON, "Lemon", true, selected);
    lemon["members"]["33333333333333333333333333333333"] =
        member(json!({"1": plate(3, START)}), 20);
    let mut old_tree = member(json!({}), 0);
    old_tree.as_object_mut().unwrap().remove("skill_tree");
    old_tree["mining_core"] = json!({"nodes": {"quick_forge": 18}, "selected_slot": 3, "slots": {
        "3": {"nodes": {"quick_forge": 11}}
    }});
    let body = profiles(vec![profile(APPLE, "Apple", false, old_tree), lemon]);
    let mock = Mock::start(vec![
        response(StatusCode::OK, body.clone(), &[]),
        response(StatusCode::OK, body.clone(), &[]),
        response(StatusCode::OK, body, &[]),
    ])
    .await;

    let selected = snapshot(&mock.hypixel(ProfileSelector::Selected)).await;
    assert_eq!(selected.profile_id, LEMON);
    assert_eq!(selected.quick_forge_level, 0);
    assert_eq!(selected.jobs.keys().copied().collect::<Vec<_>>(), [1]);
    let named = snapshot(&mock.hypixel(ProfileSelector::Name("aPpLe".into()))).await;
    assert_eq!(named.profile_id, APPLE);
    assert_eq!(named.quick_forge_level, 11);
    let uuid = Uuid::parse_str("11111111-1111-1111-1111-111111111111").unwrap();
    assert_eq!(
        snapshot(&mock.hypixel(ProfileSelector::Id(uuid)))
            .await
            .profile_name,
        "Apple"
    );

    for request in &mock.state.lock().unwrap().requests {
        assert_eq!(request.method, Method::GET);
        assert_eq!(request.uri.path(), "/v2/skyblock/profiles");
        assert_eq!(request.uri.query().unwrap(), format!("uuid={PLAYER}"));
        assert_eq!(request.headers["api-key"], "test-key");
    }
}

#[tokio::test]
async fn incomplete_polls_preserve_jobs_and_rate_limit_headers_apply() {
    let mut incomplete = member(json!({"1": {"slot": 1, "id": "GOLDEN_PLATE"}}), 20);
    incomplete["forge"]["forge_processes"]["forge_1"]["2"] = plate(2, START);
    let mock = Mock::start(vec![
        apple(member(json!({"1": plate(1, START)}), 20)),
        apple(incomplete),
        response(
            StatusCode::TOO_MANY_REQUESTS,
            json!({"success": false}),
            &[("ratelimit-reset", "70"), ("retry-after", "90")],
        ),
        response(
            StatusCode::OK,
            profiles(vec![profile(
                APPLE,
                "Apple",
                true,
                member(json!({"1": plate(1, START)}), 2),
            )]),
            &[("ratelimit-remaining", "0"), ("ratelimit-reset", "85")],
        ),
    ])
    .await;
    let hypixel = mock.hypixel(ProfileSelector::Selected);
    let durations = Durations::load().unwrap();
    let (_dir, db) = test_db();
    let mut store = Store::open(&db).await.unwrap();
    store
        .observe(PLAYER, &snapshot(&hypixel).await, &durations, START + 1)
        .await
        .unwrap();

    assert!(hypixel.poll().await.0.is_err());
    let (limited, delay) = hypixel.poll().await;
    assert!(limited.is_err());
    assert_eq!(delay, Duration::from_secs(90));
    assert!(
        store
            .due_job(PLAYER, false, FINISH)
            .await
            .unwrap()
            .is_none()
    );

    let (complete, delay) = hypixel.poll().await;
    assert_eq!(delay, Duration::from_secs(85));
    store
        .observe(PLAYER, &complete.unwrap(), &durations, FINISH)
        .await
        .unwrap();
    let job = store.due_job(PLAYER, false, FINISH).await.unwrap().unwrap();
    assert_eq!(job.quick_forge_level, 20);
    assert_eq!(job.finish_ms(), Some(FINISH));
}

#[tokio::test]
async fn ignores_early_disappearance_and_detects_slot_reuse_after_a_gap() {
    let replacement_start = FINISH - 1000;
    let mock = Mock::start(vec![
        apple(member(
            json!({"1": plate(1, START), "2": plate(2, START)}),
            20,
        )),
        apple(member(json!({"1": plate(1, START)}), 20)),
        apple(member(json!({"1": plate(1, replacement_start)}), 20)),
        apple(member(json!({"1": plate(1, replacement_start)}), 20)),
    ])
    .await;
    let hypixel = mock.hypixel(ProfileSelector::Selected);
    let durations = Durations::load().unwrap();
    let (_dir, db) = test_db();
    let mut store = Store::open(&db).await.unwrap();
    for now in [START + 1, FINISH - 2000, FINISH + 1] {
        store
            .observe(PLAYER, &snapshot(&hypixel).await, &durations, now)
            .await
            .unwrap();
        assert!(store.due_job(PLAYER, false, now).await.unwrap().is_none());
    }
    let next_finish = replacement_start + (FINISH - START);
    store
        .observe(PLAYER, &snapshot(&hypixel).await, &durations, next_finish)
        .await
        .unwrap();
    let replacement = store
        .due_job(PLAYER, false, next_finish)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(replacement.slot, 1);
    assert_eq!(replacement.start_ms, replacement_start);
    store
        .delivered(replacement.id, "1001", next_finish)
        .await
        .unwrap();
    assert!(
        store
            .due_job(PLAYER, false, next_finish)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn skips_old_jobs_and_recovers_a_due_job_after_restart() {
    let mock = Mock::start(vec![
        apple(member(
            json!({"1": plate(1, START), "2": plate(2, START - 30_000_000)}),
            20,
        )),
        apple(member(json!({}), 0)),
        response(StatusCode::OK, json!({"id": "1001"}), &[]),
        apple(member(json!({}), 0)),
    ])
    .await;
    let hypixel = mock.hypixel(ProfileSelector::Selected);
    let durations = Durations::load().unwrap();
    let (_dir, db) = test_db();
    let mut store = Store::open(&db).await.unwrap();
    store
        .observe(PLAYER, &snapshot(&hypixel).await, &durations, START + 1)
        .await
        .unwrap();
    assert!(
        store
            .due_job(PLAYER, false, START + 1)
            .await
            .unwrap()
            .is_none()
    );
    drop(store);

    let mut store = Store::open(&db).await.unwrap();
    store
        .observe(PLAYER, &snapshot(&hypixel).await, &durations, FINISH + 1)
        .await
        .unwrap();
    mock.discord(None)
        .deliver(&mut store, PLAYER, FINISH + 1)
        .await
        .unwrap();
    drop(store);

    let mut store = Store::open(&db).await.unwrap();
    store
        .observe(PLAYER, &snapshot(&hypixel).await, &durations, FINISH + 2)
        .await
        .unwrap();
    assert!(
        store
            .due_job(PLAYER, false, FINISH + 2)
            .await
            .unwrap()
            .is_none()
    );
    let mock_state = mock.state.lock().unwrap();
    let post = &mock_state.requests[2];
    assert_eq!(post.method, Method::POST);
    assert_eq!(post.uri.query().unwrap(), "thread_id=42&wait=true");
    let payload = post.body.as_ref().unwrap();
    assert!(payload.get("content").is_none());
    assert_eq!(payload["allowed_mentions"], json!({"parse": []}));
    assert_eq!(
        payload["embeds"][0]["title"],
        "Forge slot 1 is ready to claim"
    );
    assert!(
        payload["embeds"][0]["description"]
            .as_str()
            .unwrap()
            .contains("estimated")
    );
    assert_eq!(
        payload["embeds"][0]["fields"][4]["value"],
        "<t:1796558890:F>"
    );
    assert_eq!(payload["embeds"][0]["fields"][6]["value"], "4h 12m");
}

#[tokio::test]
async fn prefers_api_completion_and_waits_for_known_recipe() {
    let mut timed = plate(1, START);
    timed["completionTime"] = json!(START + 5_000);
    let mut unknown = plate(2, START);
    unknown["id"] = json!("NEW_ITEM");
    unknown["endTime"] = json!(START + 5_000);
    let mock = Mock::start(vec![
        apple(member(json!({"1": timed, "2": unknown}), 20)),
        apple(member(json!({"1": plate(1, START), "2": unknown}), 0)),
        apple(member(json!({"2": unknown}), 0)),
    ])
    .await;
    let hypixel = mock.hypixel(ProfileSelector::Selected);
    let durations = Durations::load().unwrap();
    let (_dir, db) = test_db();
    let mut store = Store::open(&db).await.unwrap();
    store
        .observe(PLAYER, &snapshot(&hypixel).await, &durations, START + 1)
        .await
        .unwrap();
    let now = START + 5_000;
    store
        .observe(PLAYER, &snapshot(&hypixel).await, &durations, now)
        .await
        .unwrap();
    let job = store.due_job(PLAYER, false, now).await.unwrap().unwrap();
    assert_eq!(job.finish_ms(), Some(now));
    let payload = serde_json::to_value(Payload::for_job(&job, PLAYER, None).unwrap()).unwrap();
    assert_eq!(
        payload["embeds"][0]["fields"][4]["name"],
        "Finish time (Hypixel API)"
    );
    store.delivered(job.id, "1001", now).await.unwrap();
    assert!(store.due_job(PLAYER, false, now).await.unwrap().is_none());

    let updated = serde_json::from_value(json!({"version": 2, "items": {
        "NEW_ITEM": {"name": "New Item", "base_seconds": 30}
    }}))
    .unwrap();
    store
        .observe(PLAYER, &snapshot(&hypixel).await, &updated, now + 1)
        .await
        .unwrap();
    let backfilled = store
        .due_job(PLAYER, false, now + 1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(backfilled.item_id, "NEW_ITEM");
    assert_eq!(backfilled.quick_forge_level, 20);
    assert_eq!(backfilled.finish_ms(), Some(now));
}

#[tokio::test]
async fn retries_webhook_rate_limits_and_transient_or_unconfirmed_responses() {
    let mock = Mock::start(vec![
        apple(member(json!({"1": plate(1, START)}), 20)),
        apple(member(json!({"1": plate(1, START)}), 20)),
        response(
            StatusCode::TOO_MANY_REQUESTS,
            json!({"retry_after": 9.125}),
            &[("retry-after", "7")],
        ),
        response(StatusCode::BAD_GATEWAY, json!({}), &[]),
        StatusCode::NO_CONTENT.into_response(),
        response(StatusCode::OK, json!({"id": "1001"}), &[]),
    ])
    .await;
    let hypixel = mock.hypixel(ProfileSelector::Selected);
    let durations = Durations::load().unwrap();
    let (_dir, db) = test_db();
    let mut store = Store::open(&db).await.unwrap();
    for now in [START + 1, FINISH] {
        store
            .observe(PLAYER, &snapshot(&hypixel).await, &durations, now)
            .await
            .unwrap();
    }
    let mention_user_id = "123456789012345678".parse().unwrap();
    let mut discord = mock.discord(Some(mention_user_id));
    discord.deliver(&mut store, PLAYER, FINISH).await.unwrap();
    let second = discord
        .next_attempt(&mut store, PLAYER)
        .await
        .unwrap()
        .unwrap();
    assert!(second >= FINISH + 9_125);
    assert!(
        store
            .due_job(PLAYER, false, second - 1)
            .await
            .unwrap()
            .is_none()
    );
    drop(store);

    let mut store = Store::open(&db).await.unwrap();
    let mut discord = mock.discord(Some(mention_user_id));
    assert_eq!(
        discord.next_attempt(&mut store, PLAYER).await.unwrap(),
        Some(second)
    );
    discord.deliver(&mut store, PLAYER, second).await.unwrap();
    let third = discord
        .next_attempt(&mut store, PLAYER)
        .await
        .unwrap()
        .unwrap();
    assert!(third >= second + 10_000);
    discord.deliver(&mut store, PLAYER, third).await.unwrap();
    let fourth = discord
        .next_attempt(&mut store, PLAYER)
        .await
        .unwrap()
        .unwrap();
    assert!(fourth >= third + 20_000);
    discord.deliver(&mut store, PLAYER, fourth).await.unwrap();
    assert!(
        discord
            .next_attempt(&mut store, PLAYER)
            .await
            .unwrap()
            .is_none()
    );
    let state = mock.state.lock().unwrap();
    assert_eq!(state.requests.len(), 6);
    let first = state.requests[2].body.as_ref().unwrap();
    let retried = state.requests[3].body.as_ref().unwrap();
    assert_eq!(first, retried);
    assert_eq!(first["content"], "<@123456789012345678>");
    assert_eq!(
        first["allowed_mentions"],
        json!({"users": ["123456789012345678"]})
    );
    for request in &state.requests[4..] {
        let payload = request.body.as_ref().unwrap();
        assert!(payload.get("content").is_none());
        assert_eq!(payload["allowed_mentions"], json!({"parse": []}));
    }
    for request in &state.requests[2..] {
        assert_eq!(request.body.as_ref().unwrap()["embeds"], first["embeds"]);
        assert_eq!(request.uri.query(), Some("thread_id=42&wait=true"));
    }
}

#[tokio::test]
async fn startup_summarizes_all_slots_with_saved_timing_and_retries_without_a_mention() {
    let mut jobs = json!({
        "1": plate(1, START),
        "3": plate(3, START - 30_000_000),
        "4": {"id": "NEW_ITEM", "slot": 4, "startTime": START}
    });
    jobs["3"]["endTime"] = json!(START - 10_000_000);
    let mut current = member(jobs.clone(), 0);
    current["skill_tree"]["experience"] = json!({"mining": 97_000.0});
    let mock = Mock::start(vec![
        apple(member(jobs, 20)),
        response(StatusCode::SERVICE_UNAVAILABLE, json!({}), &[]),
        apple(current),
        response(StatusCode::BAD_GATEWAY, json!({}), &[]),
        response(StatusCode::OK, json!({"id": "1001"}), &[]),
    ])
    .await;
    let hypixel = mock.hypixel(ProfileSelector::Selected);
    let durations = Durations::load().unwrap();
    let (_dir, db) = test_db();
    let mut store = Store::open(&db).await.unwrap();
    store
        .observe(PLAYER, &snapshot(&hypixel).await, &durations, START + 1)
        .await
        .unwrap();
    let mut discord = mock.discord(Some("123456789012345678".parse().unwrap()));
    assert!(hypixel.poll().await.0.is_err());
    assert_eq!(
        discord.next_attempt(&mut store, PLAYER).await.unwrap(),
        None
    );

    let current = snapshot(&hypixel).await;
    let now = FINISH - 1;
    store
        .observe(PLAYER, &current, &durations, now)
        .await
        .unwrap();
    let jobs = store.snapshot_jobs(PLAYER, &current).await.unwrap();
    discord.queue_startup(&current, &jobs, now);
    assert_eq!(
        discord.next_attempt(&mut store, PLAYER).await.unwrap(),
        Some(now)
    );
    discord.deliver(&mut store, PLAYER, now).await.unwrap();
    let retry_at = discord
        .next_attempt(&mut store, PLAYER)
        .await
        .unwrap()
        .unwrap();
    assert!(retry_at >= now + 5_000);
    discord.deliver(&mut store, PLAYER, retry_at).await.unwrap();
    assert_eq!(
        discord.next_attempt(&mut store, PLAYER).await.unwrap(),
        None
    );

    let state = mock.state.lock().unwrap();
    assert_eq!(state.requests.len(), 5);
    let payload = state.requests[3].body.as_ref().unwrap();
    assert_eq!(payload, state.requests[4].body.as_ref().unwrap());
    assert!(payload.get("content").is_none());
    assert_eq!(payload["allowed_mentions"], json!({"parse": []}));
    let embed = &payload["embeds"][0];
    assert_eq!(embed["title"], "Forge status at startup");
    assert!(
        embed["description"]
            .as_str()
            .unwrap()
            .contains("**TestPlayer** · Apple")
    );
    let slots = embed["fields"].as_array().unwrap();
    assert_eq!(slots.len(), 7);
    for (slot, field) in slots.iter().enumerate() {
        assert_eq!(field["name"], format!("Slot {}", slot + 1));
    }
    assert_eq!(
        slots[0]["value"],
        "Forging · **Golden Plate**\nEstimated finish <t:1796558890:F> (<t:1796558890:R>)"
    );
    assert_eq!(slots[1]["value"], "Empty");
    assert!(
        slots[2]["value"]
            .as_str()
            .unwrap()
            .starts_with("Ready to claim · **Golden Plate**")
    );
    assert_eq!(slots[3]["value"], "**NEW\\_ITEM**\nFinish time unavailable");
    assert_eq!(slots[4]["value"], "Empty");
    assert_eq!(slots[5]["value"], "Locked");
    assert_eq!(slots[6]["value"], "Locked");
}

#[tokio::test]
async fn completion_alerts_mention_at_most_once_per_cooldown_across_restarts() {
    let member = member(
        json!({"1": plate(1, START), "2": plate(2, START), "3": plate(3, START)}),
        20,
    );
    let mock = Mock::start(vec![
        apple(member.clone()),
        apple(member),
        response(StatusCode::OK, json!({"id": "1001"}), &[]),
        response(StatusCode::OK, json!({"id": "1002"}), &[]),
        response(StatusCode::OK, json!({"id": "1003"}), &[]),
    ])
    .await;
    let hypixel = mock.hypixel(ProfileSelector::Selected);
    let durations = Durations::load().unwrap();
    let (_dir, db) = test_db();
    let mut store = Store::open(&db).await.unwrap();
    for now in [START + 1, FINISH] {
        store
            .observe(PLAYER, &snapshot(&hypixel).await, &durations, now)
            .await
            .unwrap();
    }
    let mention_user_id = Some("123456789012345678".parse().unwrap());
    mock.discord(mention_user_id)
        .deliver(&mut store, PLAYER, FINISH)
        .await
        .unwrap();
    drop(store);

    let mut store = Store::open(&db).await.unwrap();
    let mut discord = mock.discord(mention_user_id);
    let soon = FINISH + 1_000;
    assert!(
        discord
            .next_attempt(&mut store, PLAYER)
            .await
            .unwrap()
            .unwrap()
            <= soon
    );
    discord.deliver(&mut store, PLAYER, soon).await.unwrap();
    discord
        .deliver(&mut store, PLAYER, FINISH + 196_000)
        .await
        .unwrap();
    assert_eq!(
        discord.next_attempt(&mut store, PLAYER).await.unwrap(),
        None
    );

    let state = mock.state.lock().unwrap();
    assert_eq!(state.requests.len(), 5);
    for (index, request) in state.requests[2..].iter().enumerate() {
        let payload = request.body.as_ref().unwrap();
        assert_eq!(
            payload["embeds"][0]["title"],
            format!("Forge slot {} is ready to claim", index + 1)
        );
        if index == 1 {
            assert!(payload.get("content").is_none());
            assert_eq!(payload["allowed_mentions"], json!({"parse": []}));
        } else {
            assert_eq!(payload["content"], "<@123456789012345678>");
            assert_eq!(
                payload["allowed_mentions"],
                json!({"users": ["123456789012345678"]})
            );
        }
    }
}
