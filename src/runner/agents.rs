//! Every Herdr agent on this machine, Switchboard's or not: list, read, prompt, and, for named
//! ones, status from per-pane subscriptions plus snapshot reconciliation. An agent without a
//! name goes by its pane id. New agents are picked up
//! without a restart; whether they notify is the bridge's decision. A stream that ends means
//! events may be lost: resubscribe and reconcile. There is no key path here.

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::time::Instant;

use super::backend::{self, Facts, Read, Server, snapshot_facts};
#[cfg(test)]
use crate::herdr::check_agent_target;
use crate::herdr::types::{AgentStatus, Event, SessionSnapshot, Subscription};
use crate::herdr::{Client, HerdrError};
use crate::proto::conn::Backoff;
use crate::proto::{AgentPromptOutcome, AgentSummary};

/// Every agent, each with its session id when it is one of `sessions` (agent name to id).
pub async fn list(
    herdr: &Client,
    sessions: &HashMap<String, String>,
) -> Result<Vec<AgentSummary>, HerdrError> {
    let snap = herdr.session_snapshot().await?;
    Ok(summaries(snapshot_facts(None, snap), sessions))
}

/// The hub's view of each agent; `herdr_session` is left for the caller.
pub fn summaries(facts: Vec<Facts>, sessions: &HashMap<String, String>) -> Vec<AgentSummary> {
    facts
        .into_iter()
        .map(|a| {
            let name = a.local_name();
            let session_id = sessions.get(&name).cloned();
            AgentSummary {
                space: a.space,
                space_id: a.space_id,
                own_name: a.own_name,
                // A session is renamed in the hub; its agent's own name never changes.
                can_rename: a.can_rename && session_id.is_none(),
                // A session is stopped in the hub, which also handles its worktree.
                can_close: a.can_close && session_id.is_none(),
                session_id,
                herdr_session: None,
                agent_status: status_str(a.status),
                error: a.error,
                name,
                pane_id: a.target,
                kind: a.kind,
                title: a.title,
            }
        })
        .collect()
}

/// The last `lines`, or the visible screen; history reads are refused while at a dialog.
pub async fn read(
    server: &Server,
    agent: &str,
    lines: u32,
    visible: bool,
) -> backend::Result<String> {
    let what = if visible {
        Read::Visible
    } else {
        Read::Recent(lines)
    };
    server.read(agent, what).await.map(|r| r.text)
}

/// The visible screen with its colours; none when the server can't give it.
pub async fn screen_ansi(server: &Server, agent: &str) -> Option<String> {
    server.read_ansi(agent).await
}

/// The server refuses a prompt to an agent at a dialog; the screen says what it is waiting for.
pub async fn prompt(
    server: &Server,
    agent: &str,
    text: &str,
) -> backend::Result<AgentPromptOutcome> {
    match server.prompt(agent, text).await {
        Ok(_) => Ok(AgentPromptOutcome::Sent),
        Err(e) if e.is_blocked() => Ok(AgentPromptOutcome::Blocked {
            screen: read(server, agent, 0, true).await.unwrap_or_default(),
        }),
        Err(e) if e.is_not_found() => Ok(AgentPromptOutcome::NotFound),
        Err(e) => Err(e),
    }
}

pub fn status_str(status: AgentStatus) -> String {
    serde_json::to_value(status)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| "unknown".into())
}

/// How often a snapshot is taken, which is also the longest a new agent goes unnoticed.
pub const RECONCILE: Duration = Duration::from_secs(5);

/// Pane id to agent name for every named live agent.
pub fn named_panes(snap: &SessionSnapshot) -> BTreeMap<String, String> {
    snap.agents
        .iter()
        .filter_map(|a| Some((a.pane_id.clone(), a.name.clone()?)))
        .collect()
}

fn statuses(snap: &SessionSnapshot) -> Vec<(String, AgentStatus)> {
    snap.agents
        .iter()
        .filter_map(|a| Some((a.name.clone()?, a.agent_status)))
        .collect()
}

pub async fn watch(herdr: Client, tx: mpsc::Sender<(String, AgentStatus)>) {
    watch_every(herdr, tx, RECONCILE).await
}

pub async fn watch_every(
    herdr: Client,
    tx: mpsc::Sender<(String, AgentStatus)>,
    reconcile_every: Duration,
) {
    let mut backoff = Backoff::default();
    while !tx.is_closed() {
        match follow(&herdr, &tx, reconcile_every).await {
            Ok(()) => {
                backoff.reset();
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            Err(e) => {
                tracing::warn!(error = %e, "herdr watch failed");
                tokio::time::sleep(backoff.next_delay()).await;
            }
        }
    }
}

/// One subscription. Returns when the set of named panes changes or the stream ends.
async fn follow(
    herdr: &Client,
    tx: &mpsc::Sender<(String, AgentStatus)>,
    reconcile_every: Duration,
) -> Result<(), HerdrError> {
    let panes = named_panes(&herdr.session_snapshot().await?);
    let mut subs = Subscription::lifecycle();
    subs.extend(panes.keys().map(|p| Subscription::PaneAgentStatusChanged {
        pane_id: p.clone(),
        agent_status: None,
    }));
    let mut stream = herdr.subscribe(subs).await?;
    // Snapshot after the subscription is acknowledged, so nothing falls in between.
    if !reconcile(herdr, &panes, tx).await? {
        return Ok(());
    }
    let mut tick = tokio::time::interval_at(Instant::now() + reconcile_every, reconcile_every);
    loop {
        tokio::select! {
            ev = stream.next() => match ev {
                None => return Ok(()),
                Some(Ok(Event::AgentStatusChanged { pane_id, agent_status, .. })) => {
                    if let Some(name) = panes.get(&pane_id) {
                        let _ = tx.send((name.clone(), agent_status)).await;
                    }
                }
                Some(Ok(Event::Other(_))) => {}
                // A pane or agent came or went: check whether the named set changed.
                Some(Ok(_)) => {
                    if !reconcile(herdr, &panes, tx).await? {
                        return Ok(());
                    }
                }
                Some(Err(e)) => tracing::warn!(error = %e, "bad herdr event"),
            },
            _ = tick.tick() => {
                if !reconcile(herdr, &panes, tx).await? {
                    return Ok(());
                }
            }
        }
    }
}

/// Sends current statuses; false when the named panes no longer match the subscription.
async fn reconcile(
    herdr: &Client,
    panes: &BTreeMap<String, String>,
    tx: &mpsc::Sender<(String, AgentStatus)>,
) -> Result<bool, HerdrError> {
    let snap = herdr.session_snapshot().await?;
    for status in statuses(&snap) {
        let _ = tx.send(status).await;
    }
    Ok(named_panes(&snap) == *panes)
}

#[cfg(test)]
#[path = "agents_tests.rs"]
mod tests;
