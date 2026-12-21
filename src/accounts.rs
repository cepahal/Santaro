//! Several logins for one CLI. Each account is a home folder (Codex: CODEX_HOME,
//! Claude: CLAUDE_CONFIG_DIR) with its own quota. Santaro picks the account
//! with the most headroom, cools down only an account that hits its limit, and
//! treats the backend as available while any account is.

use crate::{
    config::{Account, Backend, BackendConfig},
    db::Db,
    observed::{self, Observed},
};
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

/// The environment variable that points a CLI at an account's home.
pub fn home_var(model: Backend) -> Option<&'static str> {
    match model {
        Backend::Codex => Some("CODEX_HOME"),
        Backend::Claude => Some("CLAUDE_CONFIG_DIR"),
        Backend::Agy | Backend::Ollama | Backend::Opencode => None,
    }
}

/// The quota key for one account, kept apart from the backend's own row.
pub fn key(model: Backend, account: &Account) -> String {
    format!("{}@{}", model.name(), account.name)
}

/// One account's standing: its latest quota reading and whether it is cooling down.
#[derive(Clone)]
pub struct Standing {
    pub reading: Option<Observed>,
    pub cooldown_until: Option<i64>,
}

impl Standing {
    /// The tighter of the live five-hour and weekly readings, 0 when unknown.
    pub fn used_pct(&self, time: i64) -> f64 {
        let Some(reading) = &self.reading else {
            return 0.0;
        };
        let live = |pct: Option<f64>, reset: Option<i64>| {
            pct.filter(|_| reset.is_none_or(|reset| reset > time))
                .unwrap_or(0.0)
        };
        live(reading.five_pct, reading.five_reset)
            .max(live(reading.weekly_pct, reading.weekly_reset))
    }
}

#[derive(Default)]
pub struct Accounts {
    readings: Mutex<HashMap<String, (Instant, Option<Observed>)>>,
}

impl Accounts {
    /// Codex writes its rate limits into every rollout under the account's home.
    fn reading(&self, model: Backend, account: &Account) -> Option<Observed> {
        if model != Backend::Codex {
            return None;
        }
        let key = key(model, account);
        if let Ok(cache) = self.readings.lock()
            && let Some((at, reading)) = cache.get(&key)
            && at.elapsed() < Duration::from_secs(15)
        {
            return reading.clone();
        }
        let reading =
            observed::codex_latest(&account.home.join("sessions")).map(|(_, reading)| reading);
        if let Ok(mut cache) = self.readings.lock() {
            cache.insert(key, (Instant::now(), reading.clone()));
        }
        reading
    }

    pub fn standings<'a>(
        &self,
        db: &Db,
        model: Backend,
        config: &'a BackendConfig,
        time: i64,
    ) -> Vec<(&'a Account, Standing)> {
        config
            .accounts
            .iter()
            .map(|account| {
                let cooldown = db.cooldown(&key(model, account)).unwrap_or(0);
                (
                    account,
                    Standing {
                        reading: self.reading(model, account),
                        cooldown_until: (cooldown > time).then_some(cooldown),
                    },
                )
            })
            .collect()
    }

    /// The available account with the most headroom.
    pub fn choose<'a>(
        &self,
        db: &Db,
        model: Backend,
        config: &'a BackendConfig,
        time: i64,
    ) -> Option<&'a Account> {
        self.standings(db, model, config, time)
            .into_iter()
            .filter(|(_, standing)| standing.cooldown_until.is_none())
            .min_by(|(_, a), (_, b)| a.used_pct(time).total_cmp(&b.used_pct(time)))
            .map(|(account, _)| account)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_tighter_live_window() {
        let standing = Standing {
            reading: Some(Observed {
                five_pct: Some(20.0),
                five_reset: Some(200),
                weekly_pct: Some(90.0),
                weekly_reset: Some(50),
            }),
            cooldown_until: None,
        };
        // The weekly window reset at 50, so only the five-hour reading counts.
        assert_eq!(standing.used_pct(100), 20.0);
        assert_eq!(standing.used_pct(10), 90.0);
    }
}
