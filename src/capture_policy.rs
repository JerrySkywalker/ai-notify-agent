use std::{collections::BTreeMap, fs::OpenOptions};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::{
    Home,
    capture_catalog::{self, Capability, Client, Key, Source},
    config::{private_dir, read_json, write_json},
};

const FILE: &str = "capture-policy.v1.json";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Decision {
    pub capture: bool,
    pub notify: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub silent: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub details: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Delivery {
    Notify,
    Silent,
}

fn default_for(client: &str, source: Source, action: &str) -> Decision {
    Decision {
        capture: true,
        notify: capture_catalog::notification_available(client, source, action),
        silent: false,
        details: false,
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Rule {
    pub key: Key,
    pub decision: Decision,
}

#[derive(Default, Deserialize, Serialize)]
pub(crate) struct Policy {
    revision: u32,
    active: Vec<Rule>,
    previous: Option<Vec<Rule>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    detail_enrollments: Vec<(Key, i64)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    paused_codex_hook_groups: Vec<String>,
}

impl Policy {
    pub(crate) fn load(home: &Home) -> Result<Self> {
        read_json(&home.0.join(FILE)).map(|value| value.unwrap_or_default())
    }

    pub(crate) fn decision(&self, client: &str, source: Source, action: &str) -> Decision {
        self.active
            .iter()
            .find(|rule| {
                rule.key.client == client && rule.key.source == source && rule.key.action == action
            })
            .map_or_else(|| default_for(client, source, action), |rule| rule.decision)
    }

    pub(crate) fn codex_hook_group_paused(&self, client: &str) -> bool {
        self.paused_codex_hook_groups
            .iter()
            .any(|item| item == client)
    }

    pub(crate) fn details_since(&self, key: &Key) -> Option<i64> {
        self.detail_enrollments
            .iter()
            .find(|(enabled, _)| enabled == key)
            .map(|(_, at)| *at)
    }

    fn refresh_detail_enrollments(&mut self) {
        let applied_at = crate::queue::now();
        self.detail_enrollments = self
            .active
            .iter()
            .filter(|rule| rule.decision.details)
            .map(|rule| {
                (
                    rule.key.clone(),
                    self.details_since(&rule.key).unwrap_or(applied_at),
                )
            })
            .collect();
    }

    pub(crate) fn silent_completion(&self, client: &str) -> bool {
        self.active.iter().any(|rule| {
            rule.key.client == client && rule.key.action == "turn.completed" && rule.decision.silent
        })
    }

    pub(crate) fn delivery(&self, client: &str, decision: Decision) -> Option<Delivery> {
        if decision.silent || (decision.notify && self.silent_completion(client)) {
            Some(Delivery::Silent)
        } else if decision.notify {
            Some(Delivery::Notify)
        } else {
            None
        }
    }

    fn state(&self) -> State {
        State {
            revision: self.revision,
            rules: self.active.clone(),
            can_rollback: self.previous.is_some(),
        }
    }
}

#[derive(Serialize)]
pub struct State {
    revision: u32,
    rules: Vec<Rule>,
    can_rollback: bool,
}

#[derive(Serialize)]
pub struct Configuration {
    state: State,
    clients: &'static [Client],
    capabilities: Vec<Capability>,
}

pub fn configuration(home: &Home) -> Result<Configuration> {
    Ok(Configuration {
        state: Policy::load(home)?.state(),
        clients: capture_catalog::CLIENTS,
        capabilities: capture_catalog::catalog(),
    })
}

#[derive(Deserialize)]
pub struct Edit {
    revision: u32,
    rules: Vec<Rule>,
}

#[derive(Serialize)]
pub struct Change {
    key: Key,
    before: Decision,
    after: Decision,
}

fn normalize(edit: Edit, revision: u32) -> Result<Vec<Rule>> {
    ensure!(
        edit.revision == revision,
        "capture policy changed; reload the active rules before saving"
    );
    let catalog = capture_catalog::catalog();
    ensure!(edit.rules.len() <= catalog.len(), "too many capture rules");
    let mut indexed = BTreeMap::new();
    for rule in edit.rules {
        let capability = catalog
            .iter()
            .find(|item| item.key == rule.key && item.editable)
            .context("capture rule is not available for this source, client and action")?;
        ensure!(
            !(rule.decision.notify || rule.decision.silent)
                || (rule.decision.capture
                    && capability.notify
                    && !(rule.decision.notify && rule.decision.silent)),
            "Relay delivery requires an enabled action with a confirmed terminal source"
        );
        ensure!(
            !rule.decision.details || (rule.decision.capture && capability.details),
            "local details require an enabled source and action that provide them"
        );
        ensure!(
            indexed.insert(rule.key, rule.decision).is_none(),
            "duplicate capture rule"
        );
    }
    Ok(indexed
        .into_iter()
        .filter(|(key, decision)| *decision != default_for(&key.client, key.source, &key.action))
        .map(|(key, decision)| Rule { key, decision })
        .collect())
}

pub fn preview(home: &Home, edit: Edit) -> Result<Vec<Change>> {
    let policy = Policy::load(home)?;
    let next = Policy {
        active: normalize(edit, policy.revision)?,
        ..Policy::default()
    };
    let keys: std::collections::BTreeSet<_> = policy
        .active
        .iter()
        .chain(&next.active)
        .map(|rule| &rule.key)
        .collect();
    Ok(keys
        .into_iter()
        .filter_map(|key| {
            let before = policy.decision(&key.client, key.source, &key.action);
            let after = next.decision(&key.client, key.source, &key.action);
            (before != after).then(|| Change {
                key: key.clone(),
                before,
                after,
            })
        })
        .collect())
}

fn change(home: &Home, update: impl FnOnce(&mut Policy) -> Result<bool>) -> Result<State> {
    private_dir(&home.0)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(home.0.join("capture-policy.lock"))?;
    lock.try_lock()
        .context("another process is saving the capture policy; retry")?;
    let mut policy = Policy::load(home)?;
    if update(&mut policy)? {
        policy.refresh_detail_enrollments();
        policy.revision = policy
            .revision
            .checked_add(1)
            .context("capture policy revision overflow")?;
        write_json(&home.0.join(FILE), &policy)?;
    }
    Ok(policy.state())
}

pub(crate) fn set_codex_hook_group_paused(home: &Home, client: &str, paused: bool) -> Result<()> {
    change(home, |policy| {
        if policy.codex_hook_group_paused(client) == paused {
            return Ok(false);
        }
        if paused {
            policy.paused_codex_hook_groups.push(client.into());
        } else {
            policy
                .paused_codex_hook_groups
                .retain(|item| item != client);
        }
        Ok(true)
    })?;
    Ok(())
}

pub fn apply(home: &Home, edit: Edit) -> Result<State> {
    change(home, |policy| {
        let rules = normalize(edit, policy.revision)?;
        if policy.active == rules {
            return Ok(false);
        }
        policy.previous = Some(std::mem::replace(&mut policy.active, rules));
        Ok(true)
    })
}

pub fn rollback(home: &Home, revision: u32) -> Result<State> {
    change(home, |policy| {
        ensure!(
            revision == policy.revision,
            "capture policy changed; reload the active rules before rolling back"
        );
        let previous = policy
            .previous
            .take()
            .context("there is no saved capture policy to restore")?;
        policy.previous = Some(std::mem::replace(&mut policy.active, previous));
        Ok(true)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_revisions_and_persists_one_step_rollback() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home(temp.path().to_owned());
        let key = Key {
            client: "codex-cli".into(),
            source: Source::Hook,
            action: "tool.started".into(),
        };
        let edit = |revision, notify| Edit {
            revision,
            rules: vec![Rule {
                key: key.clone(),
                decision: Decision {
                    capture: false,
                    notify,
                    silent: false,
                    details: false,
                },
            }],
        };
        assert!(apply(&home, edit(0, true)).is_err());
        let pending = preview(&home, edit(0, false)).unwrap();
        assert_eq!(pending.len(), 1);
        assert!(pending[0].before.capture);
        assert!(!pending[0].after.capture);
        assert!(
            Policy::load(&home)
                .unwrap()
                .decision("codex-cli", Source::Hook, "tool.started")
                .capture
        );
        assert_eq!(apply(&home, edit(0, false)).unwrap().revision, 1);
        assert!(apply(&home, edit(0, false)).is_err());
        assert!(rollback(&home, 0).is_err());
        assert_eq!(rollback(&home, 1).unwrap().revision, 2);
        assert!(configuration(&home).unwrap().state.rules.is_empty());
    }
}
