use gateway_plugin_sdk::{
    PluginFault,
    call::{
        data::{QuotaFacts, QuotaWindowFacts},
        key_budgets::KeyBudget,
    },
};
use key_reset_follow::{
    cycle::{Sample, WEEK},
    engine::Engine,
    host::{Host, fault},
    model::{Pending, Phase, State},
};
use std::{collections::BTreeMap, sync::Mutex};
#[derive(Default)]
struct Storage {
    state: State,
    version: u64,
    resets: Vec<String>,
    refreshes: usize,
    time: i64,
    clock: i64,
    budget_delay: i64,
    reset_at: i64,
    fail_save_at: Option<u64>,
    lost_response: Option<String>,
    hang_reset: bool,
    missing_window: bool,
    changed_window: bool,
    fail_budget: Option<String>,
    weekly_used: BTreeMap<String, String>,
    used_percent: f64,
}
struct Fake(Mutex<Storage>);
impl Fake {
    fn new() -> Self {
        Self(Mutex::new(Storage {
            time: 1000000,
            reset_at: WEEK,
            used_percent: 10.0,
            ..Default::default()
        }))
    }

    fn window(&self, observed: i64, reset: i64) {
        let mut s = self.0.lock().unwrap();
        s.time = observed;
        s.reset_at = reset;
    }

    async fn check(&self, now: i64) {
        let mut engine = Engine::load(self).await.unwrap();
        engine.check("account-a", now).await.unwrap();
    }

    async fn drain(&self, now: i64) {
        let mut engine = Engine::load(self).await.unwrap();
        engine.drain(now).await.unwrap();
    }
}
impl Host for Fake {
    fn now_ms(&self) -> i64 {
        self.0.lock().unwrap().clock
    }
    async fn load(&self) -> Result<(State, Option<u64>), PluginFault> {
        let s = self.0.lock().unwrap();
        Ok((s.state.clone(), (s.version > 0).then_some(s.version)))
    }
    async fn save(&self, state: &State, version: Option<u64>) -> Result<u64, PluginFault> {
        let mut s = self.0.lock().unwrap();
        if version.unwrap_or(0) != s.version || s.fail_save_at == Some(s.version + 1) {
            return Err(fault("injected state failure"));
        }
        s.version += 1;
        s.state = state.clone();
        Ok(s.version)
    }
    async fn refresh(&self, account: &str) -> Result<QuotaFacts, PluginFault> {
        let mut s = self.0.lock().unwrap();
        s.refreshes += 1;
        Ok(QuotaFacts {
            schema_version: 1,
            account_id: account.into(),
            observed_at_ms: Some(s.time),
            windows: if s.missing_window {
                vec![]
            } else {
                vec![QuotaWindowFacts {
                    key: if s.changed_window {
                        "codex:604800s:secondary_window"
                    } else {
                        "codex:604800s"
                    }
                    .into(),
                    window_seconds: Some(604800),
                    used_percent: Some(s.used_percent),
                    reset_at_ms: Some(s.reset_at),
                }]
            },
        })
    }
    async fn budget(&self, key: &str) -> Result<KeyBudget, PluginFault> {
        let mut s = self.0.lock().unwrap();
        let delay = s.budget_delay;
        s.clock += delay;
        if s.fail_budget.as_deref() == Some(key) {
            return Err(fault("budget unavailable"));
        }
        Ok(KeyBudget {
            client_key_id: key.into(),
            daily_limit_usd: "0".into(),
            weekly_limit_usd: "60".into(),
            daily_used_usd: "0".into(),
            weekly_used_usd: s
                .weekly_used
                .get(key)
                .cloned()
                .unwrap_or_else(|| "12".into()),
            daily_resets_at_ms: None,
            weekly_resets_at_ms: Some(WEEK),
        })
    }
    async fn reset(&self, key: &str) -> Result<(), PluginFault> {
        let hang = self.0.lock().unwrap().hang_reset;
        if hang {
            std::future::pending::<()>().await;
        }
        let mut s = self.0.lock().unwrap();
        s.resets.push(key.into());
        s.weekly_used.insert(key.into(), "0".into());
        if s.lost_response.as_deref() == Some(key) {
            Err(fault("response lost after commit"))
        } else {
            Ok(())
        }
    }
}
async fn setup(h: &Fake) {
    let mut e = Engine::load(h).await.unwrap();
    e.add("key-a", "account-a", 1000000).await.unwrap();
    e.add("key-b", "account-a", 1000000).await.unwrap();
}

const EARLY_AT: i64 = WEEK / 2;

fn early_reset(h: &Fake) {
    h.window(EARLY_AT, EARLY_AT + WEEK);
}

#[tokio::test]
async fn old_window_cannot_reopen_a_completed_cycle() {
    let h = Fake::new();
    setup(&h).await;
    early_reset(&h);
    h.check(EARLY_AT).await;
    {
        let mut s = h.0.lock().unwrap();
        s.weekly_used.insert("key-a".into(), "7".into());
        s.reset_at = WEEK;
    }
    for now in [EARLY_AT + 300_000, EARLY_AT + 600_000] {
        h.0.lock().unwrap().time = now;
        let mut engine = Engine::load(&h).await.unwrap();
        engine.check("account-a", now).await.unwrap();
        let link = &engine.state.links["key-a"];
        assert_eq!(link.baseline.reset, EARLY_AT + WEEK);
        assert!(matches!(link.phase, Phase::Settling { candidate: None }));
    }
    let mut engine = Engine::load(&h).await.unwrap();
    let paused_at = EARLY_AT + 600_000;
    engine
        .action("key-b", "pause", false, paused_at)
        .await
        .unwrap();
    for observed in [paused_at - 1, paused_at] {
        h.window(observed, WEEK);
        let result = engine.action("key-b", "resume", false, paused_at).await;
        assert!(result.is_err());
        assert!(engine.state.links["key-b"].paused);
    }
    let now = EARLY_AT + 900_000;
    h.window(now, now + WEEK);
    h.check(now).await;
    let s = h.0.lock().unwrap();
    assert_eq!(s.resets, ["key-a", "key-b"]);
    assert_eq!(s.weekly_used["key-a"], "7");
}

#[tokio::test]
async fn invalid_samples_cannot_establish_or_resume_a_baseline() {
    let h = Fake::new();
    setup(&h).await;
    let mut engine = Engine::load(&h).await.unwrap();
    engine
        .action("key-a", "pause", false, 1_000_000)
        .await
        .unwrap();
    let before = serde_json::to_value(&engine.state).unwrap();
    for (now, observed, reset) in [
        (1_000_001, 999_999, WEEK),
        (2_000_000, 1_699_999, WEEK),
        (2_000_000, 2_000_000, 2_000_000),
        (2_000_000, 2_000_001, WEEK),
    ] {
        h.window(observed, reset);
        assert!(engine.add("key-c", "account-a", now).await.is_err());
        let result = engine.action("key-a", "resume", false, now).await;
        assert!(result.is_err());
        assert_eq!(serde_json::to_value(&engine.state).unwrap(), before);
    }
    assert!(h.0.lock().unwrap().resets.is_empty());
}

#[tokio::test]
async fn budget_read_can_expire_a_sample_before_intent_is_saved() {
    let h = Fake::new();
    setup(&h).await;
    early_reset(&h);
    let now = EARLY_AT + 299_000;
    {
        let mut s = h.0.lock().unwrap();
        s.clock = now;
        s.budget_delay = 2_000;
    }
    h.check(now).await;
    let s = h.0.lock().unwrap();
    assert_eq!(s.clock, now + 2_000);
    assert!(s.resets.is_empty());
    assert_eq!(s.state.accounts["account-a"].next_check, s.clock);
    for link in s.state.links.values() {
        assert!(link.pending.is_none());
        assert_eq!(link.baseline.reset, WEEK);
    }
}

#[tokio::test]
async fn normal_rollover_preserves_usage_and_tracks_the_next_early_reset() {
    let h = Fake::new();
    setup(&h).await;
    let now = WEEK + 300_000;
    {
        let mut s = h.0.lock().unwrap();
        s.time = now;
        s.reset_at = WEEK * 2;
        s.weekly_used.insert("key-a".into(), "7".into());
    }
    h.check(now).await;
    let mut engine = Engine::load(&h).await.unwrap();
    {
        let mut s = h.0.lock().unwrap();
        assert!(s.resets.is_empty());
        assert_eq!(s.weekly_used["key-a"], "7");
        for link in engine.state.links.values() {
            assert_eq!(link.baseline.reset, WEEK * 2);
            assert!(matches!(link.phase, Phase::Tracking));
            assert!(link.pending.is_none());
            assert_eq!(link.events.len(), 1);
        }
        s.time = now + 300_000;
        s.reset_at = s.time + WEEK;
    }
    engine.check("account-a", now + 300_000).await.unwrap();
    assert_eq!(h.0.lock().unwrap().resets, ["key-a", "key-b"]);
}

#[tokio::test]
async fn floating_rollover_and_drift_never_clear_usage() {
    let h = Fake::new();
    setup(&h).await;
    for now in [WEEK, WEEK + 300_000, WEEK * 2, WEEK * 2 + 300_000] {
        h.window(now, now + WEEK);
        let mut engine = Engine::load(&h).await.unwrap();
        engine.check("account-a", now).await.unwrap();
        let link = &engine.state.links["key-a"];
        assert!(matches!(link.phase, Phase::Settling { candidate: None }));
        assert!(link.pending.is_none());
        assert_eq!(link.events.len(), 1);
    }
    let s = h.0.lock().unwrap();
    assert!(s.resets.is_empty());
    assert_eq!(s.state.links["key-a"].baseline.reset, WEEK * 3);
}

#[tokio::test]
async fn expired_early_window_does_not_reset_or_replace_the_baseline() {
    let h = Fake::new();
    setup(&h).await;
    early_reset(&h);
    let now = EARLY_AT + WEEK;
    h.0.lock().unwrap().time = now;
    let mut engine = Engine::load(&h).await.unwrap();
    engine.check("account-a", now).await.unwrap();
    assert!(h.0.lock().unwrap().resets.is_empty());
    assert!(engine.state.accounts["account-a"].next_check > now);
    for link in engine.state.links.values() {
        assert_eq!(link.baseline.reset, WEEK);
        assert!(link.pending.is_none());
    }
}

#[tokio::test]
async fn queued_reset_requires_early_cycle_evidence() {
    let h = Fake::new();
    setup(&h).await;
    let now = WEEK + 300_000;
    {
        let mut s = h.0.lock().unwrap();
        s.state.links.get_mut("key-a").unwrap().pending = Some(Pending::Ready {
            sample: Sample {
                observed: now,
                reset: WEEK * 2,
                used: None,
            },
            reason: "提前重置".into(),
        });
    }
    h.drain(now).await;
    let s = h.0.lock().unwrap();
    assert!(s.resets.is_empty());
    assert_eq!(s.state.accounts["account-a"].next_check, now);
    assert!(s.state.links.values().all(|link| link.pending.is_none()));
}

#[tokio::test]
async fn shared_refresh_and_partial_unknown_do_not_repeat_success() {
    let h = Fake::new();
    setup(&h).await;
    assert!(h.0.lock().unwrap().resets.is_empty());
    early_reset(&h);
    h.0.lock().unwrap().lost_response = Some("key-b".into());
    let before = h.0.lock().unwrap().refreshes;
    h.check(EARLY_AT).await;
    assert_eq!(h.0.lock().unwrap().refreshes, before + 1);
    assert_eq!(
        h.0.lock().unwrap().state.accounts["account-a"].next_check,
        EARLY_AT + 300_000
    );
    assert!(matches!(
        h.0.lock().unwrap().state.links["key-a"].phase,
        Phase::Settling { candidate: None }
    ));
    assert_eq!(h.0.lock().unwrap().resets, vec!["key-a", "key-b"]);
    h.drain(EARLY_AT + 1000).await;
    h.0.lock().unwrap().time = EARLY_AT + 1000;
    h.check(EARLY_AT + 1000).await;
    assert_eq!(h.0.lock().unwrap().resets.len(), 2);
    assert!(matches!(
        h.0.lock().unwrap().state.links["key-b"].pending,
        Some(Pending::Unknown { .. })
    ));
}

#[tokio::test]
async fn completion_write_failure_cannot_repeat_reset() {
    let h = Fake::new();
    setup(&h).await;
    early_reset(&h);
    // check 保存待处理、保存意图后，故障发生于完成落盘。
    h.0.lock().unwrap().fail_save_at = Some(5);
    assert!(
        Engine::load(&h)
            .await
            .unwrap()
            .check("account-a", EARLY_AT)
            .await
            .is_err()
    );
    h.0.lock().unwrap().fail_save_at = None;
    h.drain(EARLY_AT + 1000).await;
    assert_eq!(h.0.lock().unwrap().resets, vec!["key-a", "key-b"]);
    assert!(matches!(
        h.0.lock().unwrap().state.links["key-a"].pending,
        Some(Pending::Unknown { .. })
    ));
}

#[tokio::test]
async fn failed_intent_write_does_not_call_reset() {
    let h = Fake::new();
    setup(&h).await;
    early_reset(&h);
    h.0.lock().unwrap().fail_save_at = Some(4);
    assert!(
        Engine::load(&h)
            .await
            .unwrap()
            .check("account-a", EARLY_AT)
            .await
            .is_err()
    );
    assert!(h.0.lock().unwrap().resets.is_empty());
}

#[tokio::test]
async fn concurrent_stale_state_cannot_claim_reset() {
    let h = Fake::new();
    setup(&h).await;
    early_reset(&h);
    let mut old = Engine::load(&h).await.unwrap();
    h.check(EARLY_AT).await;
    assert!(old.check("account-a", EARLY_AT).await.is_err());
    assert_eq!(h.0.lock().unwrap().resets.len(), 2);
}

#[tokio::test]
async fn termination_after_durable_intent_never_replays() {
    let h = Fake::new();
    setup(&h).await;
    early_reset(&h);
    h.0.lock().unwrap().hang_reset = true;
    let mut e = Engine::load(&h).await.unwrap();
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(10),
            e.check("account-a", EARLY_AT)
        )
        .await
        .is_err()
    );
    drop(e);
    h.0.lock().unwrap().hang_reset = false;
    h.drain(EARLY_AT + 1000).await;
    assert_eq!(h.0.lock().unwrap().resets, vec!["key-b"]);
    assert!(matches!(
        h.0.lock().unwrap().state.links["key-a"].pending,
        Some(Pending::Unknown { .. })
    ));
}

#[tokio::test]
async fn pause_resume_and_accounts_are_independent() {
    let h = Fake::new();
    setup(&h).await;
    Engine::load(&h)
        .await
        .unwrap()
        .add("key-c", "account-b", 1000000)
        .await
        .unwrap();
    Engine::load(&h)
        .await
        .unwrap()
        .action("key-a", "pause", false, 1000000)
        .await
        .unwrap();
    early_reset(&h);
    h.check(EARLY_AT).await;
    assert_eq!(h.0.lock().unwrap().resets, vec!["key-b"]);
    Engine::load(&h)
        .await
        .unwrap()
        .action("key-a", "resume", false, EARLY_AT + 1000)
        .await
        .unwrap();
    assert_eq!(h.0.lock().unwrap().resets, vec!["key-b"]);
    assert_eq!(
        h.0.lock().unwrap().state.links["key-c"].baseline.reset,
        WEEK
    );
}

#[tokio::test]
async fn missing_samples_keep_baseline_and_changed_identity_requires_confirmation() {
    let h = Fake::new();
    setup(&h).await;
    early_reset(&h);
    h.0.lock().unwrap().missing_window = true;
    h.check(EARLY_AT).await;
    assert_eq!(
        h.0.lock().unwrap().state.links["key-a"].baseline.reset,
        WEEK
    );
    assert!(h.0.lock().unwrap().resets.is_empty());
    {
        let mut s = h.0.lock().unwrap();
        s.missing_window = false;
        s.changed_window = true;
    }
    h.check(EARLY_AT + 1000).await;
    assert!(matches!(
        h.0.lock().unwrap().state.links["key-a"].pending,
        Some(Pending::Changed { .. })
    ));
    assert!(h.0.lock().unwrap().resets.is_empty());
}

#[tokio::test]
async fn budget_failure_leaves_other_keys_progressing_and_retries_only_unclaimed_key() {
    let h = Fake::new();
    setup(&h).await;
    early_reset(&h);
    h.0.lock().unwrap().fail_budget = Some("key-a".into());
    h.check(EARLY_AT).await;
    assert_eq!(h.0.lock().unwrap().resets, vec!["key-b"]);
    h.0.lock().unwrap().fail_budget = None;
    h.drain(EARLY_AT + 300_000).await;
    assert_eq!(h.0.lock().unwrap().resets, vec!["key-b", "key-a"]);
}

#[tokio::test]
async fn prolonged_outage_discards_queued_cycle_before_any_reset() {
    let h = Fake::new();
    setup(&h).await;
    early_reset(&h);
    h.0.lock().unwrap().fail_budget = Some("key-a".into());
    h.check(EARLY_AT).await;
    h.0.lock().unwrap().fail_budget = None;
    h.drain(WEEK * 3).await;
    assert_eq!(h.0.lock().unwrap().resets, vec!["key-b"]);
    assert!(h.0.lock().unwrap().state.links["key-a"].pending.is_none());
    h.window(WEEK * 3, WEEK * 4);
    h.check(WEEK * 3).await;
    assert_eq!(h.0.lock().unwrap().resets, ["key-b"]);
    assert_eq!(
        h.0.lock().unwrap().state.links["key-a"].baseline.reset,
        WEEK * 4
    );
}

#[tokio::test]
async fn rolling_unused_window_resets_once_and_records_one_event_per_key() {
    let h = Fake::new();
    setup(&h).await;
    let first = 2_000_000;
    let before = h.0.lock().unwrap().refreshes;
    h.window(first, first + WEEK);
    h.0.lock().unwrap().used_percent = 0.0;
    h.check(first).await;
    {
        let mut s = h.0.lock().unwrap();
        assert_eq!(s.resets, ["key-a", "key-b"]);
        assert_eq!(s.refreshes, before + 1);
        assert_eq!(s.state.accounts["account-a"].next_check, first + 300_000);
        s.weekly_used.insert("key-a".into(), "7".into());
    }
    let first_event = h.0.lock().unwrap().state.links["key-a"]
        .events
        .back()
        .unwrap()
        .at;
    for i in 1..=12 {
        let t = first + i * 300_000;
        h.window(t, t + WEEK);
        h.check(t).await;
        let s = h.0.lock().unwrap();
        assert_eq!(s.resets, ["key-a", "key-b"], "poll {i}");
        assert_eq!(s.weekly_used["key-a"], "7");
        for key in ["key-a", "key-b"] {
            let events = &s.state.links[key].events;
            assert_eq!(events.iter().filter(|e| e.reason == "提前重置").count(), 1);
            assert_eq!(events.back().unwrap().at, first_event);
            assert!(matches!(s.state.links[key].phase, Phase::Settling { .. }));
        }
    }
    let fixed_reset = h.0.lock().unwrap().reset_at;
    for i in 13..=15 {
        let t = first + i * 300_000;
        h.0.lock().unwrap().time = t;
        h.check(t).await;
    }
    {
        let s = h.0.lock().unwrap();
        assert_eq!(s.resets.len(), 2);
        assert_eq!(s.state.links["key-a"].baseline.reset, fixed_reset);
        assert!(matches!(s.state.links["key-a"].phase, Phase::Tracking));
    }
    let t = first + 20 * 300_000;
    {
        let mut s = h.0.lock().unwrap();
        s.time = t;
        s.reset_at = fixed_reset + 1_500_000;
        s.used_percent = 2.0;
    }
    h.check(t).await;
    let s = h.0.lock().unwrap();
    assert_eq!(s.resets.len(), 4);
    assert_eq!(
        s.state.links["key-a"]
            .events
            .iter()
            .filter(|e| e.reason == "提前重置")
            .count(),
        2
    );
}

#[tokio::test]
async fn small_forward_shifts_do_not_accumulate_into_a_second_reset() {
    let h = Fake::new();
    setup(&h).await;
    let first = 2_000_000;
    h.window(first, first + WEEK);
    h.0.lock().unwrap().used_percent = 0.0;
    h.check(first).await;
    for i in 1..=20 {
        let t = first + i * 300_000;
        h.window(t, first + WEEK + i * 60_000);
        h.check(t).await;
        let s = h.0.lock().unwrap();
        assert_eq!(s.resets.len(), 2, "poll {i}");
        assert!(matches!(
            s.state.links["key-a"].phase,
            Phase::Settling { .. }
        ));
        assert!(s.state.links["key-a"].pending.is_none());
    }
}

#[tokio::test]
async fn new_and_resumed_links_wait_for_a_floating_window_to_settle() {
    let h = Fake::new();
    let first = 2_000_000;
    h.window(first, first + WEEK);
    h.0.lock().unwrap().used_percent = 0.0;
    Engine::load(&h)
        .await
        .unwrap()
        .add("key-a", "account-a", first)
        .await
        .unwrap();
    assert!(matches!(
        h.0.lock().unwrap().state.links["key-a"].phase,
        Phase::Settling { .. }
    ));
    Engine::load(&h)
        .await
        .unwrap()
        .action("key-a", "pause", false, first)
        .await
        .unwrap();
    let resumed = first + 300_000;
    h.window(resumed, resumed + WEEK);
    Engine::load(&h)
        .await
        .unwrap()
        .action("key-a", "resume", false, resumed)
        .await
        .unwrap();
    for i in 2..=5 {
        let t = first + i * 300_000;
        h.window(t, t + WEEK);
        h.check(t).await;
    }
    let s = h.0.lock().unwrap();
    assert!(s.resets.is_empty());
    assert!(s.state.links["key-a"].pending.is_none());
}

#[tokio::test]
async fn unknown_reset_cannot_be_cleared_by_resuming() {
    let h = Fake::new();
    setup(&h).await;
    early_reset(&h);
    h.0.lock().unwrap().lost_response = Some("key-a".into());
    h.check(EARLY_AT).await;

    let refreshes = h.0.lock().unwrap().refreshes;
    let mut engine = Engine::load(&h).await.unwrap();
    engine.drain(EARLY_AT + 1000).await.unwrap();
    engine
        .action("key-a", "pause", false, EARLY_AT + 1000)
        .await
        .unwrap();
    let now = EARLY_AT + 2000;
    let result = engine.action("key-a", "resume", false, now).await;
    assert!(result.is_err());
    let s = h.0.lock().unwrap();
    let link = &s.state.links["key-a"];
    assert!(link.paused);
    assert!(matches!(link.pending, Some(Pending::Unknown { .. })));
    assert_eq!(s.resets, ["key-a", "key-b"]);
    assert_eq!(s.refreshes, refreshes);
}

#[tokio::test]
async fn stale_changed_window_does_not_latch_pending_while_settling() {
    for stale_time in [EARLY_AT + 1000, EARLY_AT + 300_000] {
        let h = Fake::new();
        setup(&h).await;
        early_reset(&h);
        let mut engine = Engine::load(&h).await.unwrap();
        engine.check("account-a", EARLY_AT).await.unwrap();
        h.0.lock().unwrap().time = EARLY_AT + 300_000;
        engine.check("account-a", EARLY_AT + 300_000).await.unwrap();
        let before = serde_json::to_value(&engine.state.links).unwrap();
        {
            let mut s = h.0.lock().unwrap();
            s.time = stale_time;
            s.changed_window = true;
        }
        engine.check("account-a", EARLY_AT + 400_000).await.unwrap();
        assert_eq!(serde_json::to_value(&engine.state.links).unwrap(), before);
        assert_eq!(engine.state.accounts["account-a"].failures, 1);
        {
            let mut s = h.0.lock().unwrap();
            s.time = EARLY_AT + 600_000;
            s.changed_window = false;
        }
        engine.check("account-a", EARLY_AT + 600_000).await.unwrap();
        assert!(matches!(engine.state.links["key-a"].phase, Phase::Tracking));
        assert_eq!(h.0.lock().unwrap().resets, ["key-a", "key-b"]);
    }
}

#[tokio::test]
async fn newer_resume_can_recover_a_corrected_window_without_consuming_shared_sample() {
    let h = Fake::new();
    setup(&h).await;
    let mut engine = Engine::load(&h).await.unwrap();
    engine
        .action("key-a", "pause", false, 1_000_000)
        .await
        .unwrap();
    h.window(2_000_000, WEEK - 300_000);
    engine
        .action("key-a", "resume", false, 2_000_000)
        .await
        .unwrap();
    assert_eq!(engine.state.links["key-a"].baseline.reset, WEEK - 300_000);
    assert!(engine.state.accounts["account-a"].sample.is_none());
    assert!(h.0.lock().unwrap().resets.is_empty());
    engine.check("account-a", 2_000_000).await.unwrap();
    assert!(matches!(
        engine.state.links["key-b"].pending,
        Some(Pending::Confirm { .. })
    ));
}

#[tokio::test]
async fn stale_link_sample_cannot_mutate_settling_after_resume() {
    let h = Fake::new();
    setup(&h).await;
    let mut engine = Engine::load(&h).await.unwrap();
    engine
        .action("key-a", "pause", false, 1_000_000)
        .await
        .unwrap();
    h.window(3_000_000, WEEK + 3_000_000);
    engine
        .action("key-a", "resume", false, 3_000_000)
        .await
        .unwrap();
    let before = serde_json::to_value(&engine.state.links["key-a"]).unwrap();
    // 样本仍在有效期内，只有恢复后的关联基线能识别这次倒退。
    h.window(2_900_000, WEEK + 3_300_000);
    engine.check("account-a", 3_000_001).await.unwrap();
    assert_eq!(
        serde_json::to_value(&engine.state.links["key-a"]).unwrap(),
        before
    );
    assert!(h.0.lock().unwrap().resets.is_empty());
}

#[tokio::test]
async fn resume_preserves_creation_time() {
    let h = Fake::new();
    setup(&h).await;
    let mut engine = Engine::load(&h).await.unwrap();
    let now = 2_000_000;
    h.0.lock().unwrap().time = now;
    engine.action("key-a", "pause", false, now).await.unwrap();
    engine.action("key-a", "resume", false, now).await.unwrap();
    let restored = Engine::load(&h).await.unwrap();
    assert_eq!(restored.state.links["key-a"].created_at, 1_000_000);
}
