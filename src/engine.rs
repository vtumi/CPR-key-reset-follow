use crate::{
    cycle::{self, Decision, Sample},
    host::{Host, fault},
    model::{Link, Pending, Phase, State},
};
use gateway_plugin_sdk::PluginFault;

const EARLY_RESET: &str = "提前重置";

pub struct Engine<'a, H> {
    pub host: &'a H,
    pub state: State,
    pub version: Option<u64>,
}
impl<'a, H: Host> Engine<'a, H> {
    pub async fn load(host: &'a H) -> Result<Self, PluginFault> {
        let (state, version) = host.load().await?;
        Ok(Self {
            host,
            state,
            version,
        })
    }
    pub async fn save(&mut self) -> Result<(), PluginFault> {
        self.version = Some(self.host.save(&self.state, self.version).await?);
        Ok(())
    }
    async fn fresh(&self, account: &str, now: i64) -> Result<Sample, PluginFault> {
        let facts = self.host.refresh(account).await?;
        if facts.account_id != account {
            return Err(fault("上游返回了其他账号的样本"));
        }
        let sample = cycle::sample(&facts).map_err(fault)?;
        if !sample.is_current(now.max(self.host.now_ms())) {
            return Err(fault("额度样本时间无效或窗口已结束，无法建立基线"));
        }
        // 建立基线不能倒退；账号缓存可能尚未包含新增或恢复关联的观测。
        let latest = self
            .state
            .accounts
            .get(account)
            .and_then(|a| a.sample.as_ref())
            .map(|s| s.observed)
            .into_iter()
            .chain(
                self.state
                    .links
                    .values()
                    .filter(|l| l.account_id == account)
                    .map(|l| l.baseline.observed),
            )
            .max();
        if latest.is_some_and(|observed| sample.observed < observed) {
            return Err(fault("上游仍返回旧样本，无法重新建立基线"));
        }
        // 不消耗账号共享样本，其他关联仍须独立处理本次周期变化。
        Ok(sample)
    }
    pub async fn add(&mut self, key: &str, account: &str, now: i64) -> Result<(), PluginFault> {
        if self.state.links.contains_key(key) {
            return Err(fault("该密钥已有关联"));
        }
        self.host.budget(key).await?;
        let baseline = self.fresh(account, now).await?;
        let phase = Phase::for_baseline(&baseline);
        self.state.accounts.entry(account.into()).or_default();
        self.state.links.insert(
            key.into(),
            Link {
                key_id: key.into(),
                account_id: account.into(),
                created_at: now,
                baseline,
                paused: false,
                pending: None,
                events: Default::default(),
                retry_at: 0,
                phase,
            },
        );
        self.state
            .links
            .get_mut(key)
            .unwrap()
            .event(now, "建立基线，不清零");
        self.save().await
    }
    pub async fn check(&mut self, account_id: &str, now: i64) -> Result<(), PluginFault> {
        let facts = self.host.refresh(account_id).await;
        let now = now.max(self.host.now_ms());
        if let Ok(facts) = &facts {
            let changed = facts.windows.iter().any(|w| {
                w.key.starts_with("codex:604800s")
                    && (w.key != "codex:604800s" || w.window_seconds != Some(604800))
            });
            // 窗口异常也必须先检查账号观测时间，不能让旧响应锁住等待固定的关联。
            let newer = facts.observed_at_ms.is_some_and(|observed| {
                cycle::recent(observed, now)
                    && self
                        .state
                        .accounts
                        .get(account_id)
                        .and_then(|a| a.sample.as_ref())
                        .is_none_or(|previous| observed > previous.observed)
            });
            if facts.account_id == account_id && newer && changed {
                for link in self
                    .state
                    .links
                    .values_mut()
                    .filter(|l| l.account_id == account_id && !l.paused && l.pending.is_none())
                {
                    if facts
                        .observed_at_ms
                        .is_some_and(|t| t > link.baseline.observed)
                    {
                        link.pending = Some(Pending::Changed {
                            windows: facts.windows.clone(),
                        });
                    }
                }
            }
        }
        let result = facts.and_then(|facts| {
            if facts.account_id != account_id {
                return Err(fault("账号样本不匹配"));
            }
            let sample = cycle::sample(&facts).map_err(fault)?;
            // 旧窗口可能带有新的观测时间，不能据此补清零或覆盖当前基线。
            if !sample.is_current(now) {
                return Err(fault("额度样本时间无效或窗口已结束"));
            }
            Ok(sample)
        });
        let account = self.state.accounts.entry(account_id.into()).or_default();
        let sample = match result {
            Ok(s)
                if account
                    .sample
                    .as_ref()
                    .is_none_or(|prev| s.observed > prev.observed) =>
            {
                s
            }
            result => {
                account.failure_since.get_or_insert(now);
                account.failures = account.failures.saturating_add(1);
                account.next_check =
                    now + (30_000_i64.saturating_mul(1 << account.failures.min(6))).min(900_000);
                // 不透传可能包含代理地址或上游响应正文的错误详情。
                account.error = Some(match result {
                    Ok(_) => "上游仍返回旧样本".into(),
                    Err(e) => format!("无法刷新账号额度（{:?}）", e.code),
                });
                return self.save().await;
            }
        };
        account.sample = Some(sample.clone());
        account.next_check = now + 300_000;
        account.failure_since = None;
        account.failures = 0;
        account.error = None;
        for link in self
            .state
            .links
            .values_mut()
            .filter(|l| l.account_id == account_id && !l.paused && l.pending.is_none())
        {
            let decision = cycle::classify(&link.baseline, &sample);
            match (decision, &mut link.phase) {
                // 新增或恢复的基线可能比账号共享样本更新，旧观测不能推进等待阶段。
                (Decision::Stale, _) => continue,
                (Decision::AdvanceBaseline, phase) => {
                    link.baseline = sample.clone();
                    *phase = Phase::for_baseline(&sample);
                }
                // 窗口固定前，结束时间漂移不能作为再次清零的依据。
                (_, Phase::Settling { candidate }) => {
                    // 上游可能连续返回上一周期，不能用它重新固定已处理的基线。
                    if sample.reset < link.baseline.reset || cycle::floating(&sample) {
                        *candidate = None;
                    } else if let Some(first) = candidate {
                        let shift = i128::from(sample.reset) - i128::from(first.reset);
                        if shift.abs() > 1_000 {
                            *candidate = Some(sample.clone());
                        } else if sample.observed - first.observed >= cycle::SETTLE_INTERVAL {
                            link.baseline = sample.clone();
                            link.phase = Phase::Tracking;
                        }
                    } else {
                        *candidate = Some(sample.clone());
                    }
                }
                (Decision::Same, Phase::Tracking) => link.baseline.observed = sample.observed,
                (Decision::Early, Phase::Tracking) => {
                    link.pending = Some(Pending::Ready {
                        sample: sample.clone(),
                        reason: EARLY_RESET.into(),
                    });
                }
                (Decision::Unexplained, Phase::Tracking) => {
                    link.pending = Some(Pending::Confirm {
                        sample: sample.clone(),
                        reason: decision,
                    });
                }
            }
        }
        self.save().await?;
        self.drain(now).await
    }
    pub async fn drain(&mut self, now: i64) -> Result<(), PluginFault> {
        let keys: Vec<_> = self
            .state
            .links
            .iter()
            .filter(|(_, l)| {
                !l.paused && l.retry_at <= now && matches!(l.pending, Some(Pending::Ready { .. }))
            })
            .take(8)
            .map(|(k, _)| k.clone())
            .collect();
        for key in keys {
            self.execute(&key, now).await?;
        }
        Ok(())
    }
    async fn cancel_queued(&mut self, key: &str, now: i64) -> Result<(), PluginFault> {
        let link = self.state.links.get_mut(key).unwrap();
        link.pending = None;
        link.retry_at = 0;
        link.event(now, "取消排队，等待重新检查当前周期");
        self.state
            .accounts
            .entry(link.account_id.clone())
            .or_default()
            .next_check = now;
        self.save().await
    }
    pub async fn execute(&mut self, key: &str, now: i64) -> Result<(), PluginFault> {
        let now = now.max(self.host.now_ms());
        let Some(link) = self.state.links.get(key) else {
            return Ok(());
        };
        let Some(Pending::Ready { sample, reason }) = link.pending.clone() else {
            return Ok(());
        };
        // 排队时的判断可能失效，执行前必须重新核对基线。
        if reason != EARLY_RESET
            || !matches!(link.phase, Phase::Tracking)
            || cycle::classify(&link.baseline, &sample) != Decision::Early
            || !sample.is_current(now)
        {
            return self.cancel_queued(key, now).await;
        }
        let budget = self.host.budget(key).await;
        // 等待预算期间也可能越过有效期，写入不可重试的意图前必须重新取时。
        let now = now.max(self.host.now_ms());
        if !sample.is_current(now) {
            return self.cancel_queued(key, now).await;
        }
        let before = match budget {
            Ok(b) => b,
            Err(_) => {
                self.state.links.get_mut(key).unwrap().retry_at = now + 300_000;
                self.state
                    .links
                    .get_mut(key)
                    .unwrap()
                    .event(now, "读取预算失败，尚未调用清零");
                return self.save().await;
            }
        };
        // 未完成意图就是未知结果，重启无需猜测调用是否曾发送。
        self.state.links.get_mut(key).unwrap().pending = Some(Pending::Unknown {
            sample: sample.clone(),
            reason: reason.clone(),
            before,
            error: None,
        });
        self.save().await?;
        let result = self.host.reset(key).await;
        let link = self.state.links.get_mut(key).unwrap();
        match result {
            Ok(()) => {
                link.baseline = sample;
                link.phase = Phase::Settling { candidate: None };
                link.pending = None;
                link.event(now, reason);
            }
            Err(e) => {
                if let Some(Pending::Unknown { error, .. }) = &mut link.pending {
                    *error = Some(format!("{:?}", e.code));
                }
                link.event(now, "结果未知，已停止自动重试");
            }
        }
        self.save().await
    }
    pub async fn action(
        &mut self,
        key: &str,
        action: &str,
        acknowledge: bool,
        now: i64,
    ) -> Result<(), PluginFault> {
        let link = self
            .state
            .links
            .get(key)
            .cloned()
            .ok_or_else(|| fault("关联不存在，请刷新页面"))?;
        match action {
            "pause" => {
                self.state.links.get_mut(key).unwrap().paused = true;
            }
            "delete" if acknowledge => {
                self.state.links.remove(key);
                self.state
                    .accounts
                    .retain(|id, _| self.state.links.values().any(|l| &l.account_id == id));
            }
            "resume" => {
                if !link.paused {
                    return Err(fault("关联未暂停"));
                }
                // 清零结果未知时不允许借由禁用/启用清除保护标记，避免重复清零。
                if matches!(link.pending, Some(Pending::Unknown { .. })) {
                    return Err(fault("清零结果未知，禁止重新启用此关联以免重复清零"));
                }
                let fresh = self.fresh(&link.account_id, now).await?;
                let settling = matches!(link.phase, Phase::Settling { .. });
                if settling && fresh.reset < link.baseline.reset {
                    return Err(fault("额度窗口早于当前基线，暂时无法启用关联"));
                }
                let l = self.state.links.get_mut(key).unwrap();
                l.phase = Phase::for_baseline(&fresh);
                l.baseline = fresh;
                l.pending = None;
                l.paused = false;
                l.event(now, "启用关联并重新建立基线，未清零");
            }
            _ => return Err(fault("无效操作或缺少删除确认")),
        }
        self.save().await
    }
}
