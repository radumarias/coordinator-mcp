//! Keeps the panel beside each lead up to date, and does what the person presses in it.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;

use super::Coordinator;
use crate::model::State;
use crate::panel::{APPROVE, Panel, REJECT, nothing, questions, view};
use crate::runner::{PanelEnd, Press};

/// How long to wait before a Termic without panels is asked again. It may have been updated.
const UNSUPPORTED: Duration = Duration::from_secs(3600);

/// Why the last press did nothing, for as long as the same questions are open.
struct Note {
    text: String,
    questions: Vec<String>,
}

/// Which questions are open, and how they are worded.
fn versions(s: &State, lead: &str) -> Vec<String> {
    questions(s, lead).map(|a| a.nonce.clone()).collect()
}

impl Coordinator {
    /// Runs for as long as the lead has an agent.
    pub(super) async fn keep_panel(self: &Arc<Self>, lead: &str) -> Result<()> {
        let mut failed = 0;
        let mut said_closed = false;
        let mut changes = self.store.changes();
        while let Some(agent) = self.lead_agent(lead).await {
            let began = Instant::now();
            match self.show_panel(lead, &agent).await {
                Ok(PanelEnd::LetGo) => continue,
                Ok(PanelEnd::Unsupported) => {
                    tracing::info!("this Termic has no panels, so what needs you is only in the lead's chat");
                    tokio::time::sleep(UNSUPPORTED).await;
                }
                Err(e) => {
                    if began.elapsed() > self.back_off(u32::MAX) {
                        failed = 0;
                    }
                    let closed = matches!(self.runner.find(&agent).await, Ok(None));
                    if closed && !said_closed {
                        tracing::info!("the tab of lead {lead} is closed. `coord lead` opens a new one");
                    } else if !closed && failed == 0 {
                        tracing::warn!("the panel of {lead} is gone, and will be back when it can: {e:#}");
                    }
                    said_closed = closed;
                    failed += 1;
                    let another = async {
                        while self.lead_agent(lead).await.as_ref() == Some(&agent) && changes.changed().await.is_ok() {}
                    };
                    let _ = tokio::time::timeout(self.back_off(failed), another).await;
                }
            }
        }
        Ok(())
    }

    async fn lead_agent(&self, lead: &str) -> Option<String> {
        self.store.read(|s| Some(s.lead(lead).ok()?.agent.as_ref()?.id.clone())).await
    }

    /// Until the panel ends, or another agent leads.
    async fn show_panel(self: &Arc<Self>, lead: &str, agent: &str) -> Result<PanelEnd> {
        let mut note = None;
        let mut changes = self.store.changes();
        let (lists, shown) = watch::channel(self.panel(lead, &mut note).await);
        let (pressed, mut presses) = mpsc::channel(8);
        let mut session = std::pin::pin!(self.runner.panel(agent, shown, pressed));
        // Each on its own, because a merge takes a while.
        let mut answers = JoinSet::new();
        let end = loop {
            tokio::select! {
                end = &mut session => break Some(end),
                Some(press) = presses.recv() => {
                    let (this, lead) = (self.clone(), lead.to_string());
                    answers.spawn(async move { this.pressed(&lead, press).await });
                }
                Some(answer) = answers.join_next() => {
                    note = match answer.map_err(Into::into).flatten() {
                        Ok(()) => None,
                        Err(e) => {
                            let questions = self.store.read(|s| versions(s, lead)).await;
                            Some(Note { text: format!("{e:#}"), questions })
                        }
                    };
                    // Even if it is the same, because that frees the buttons.
                    lists.send_replace(self.panel(lead, &mut note).await);
                }
                _ = changes.changed() => {
                    if self.lead_agent(lead).await.as_deref() != Some(agent) {
                        break None;
                    }
                    let now = self.panel(lead, &mut note).await;
                    if *lists.borrow() != now {
                        lists.send_replace(now);
                    }
                }
            }
        };
        // What the person approved is still done.
        answers.detach_all();
        if let Some(end) = end {
            return end;
        }
        // What it showed would stay in Termic, and list the same agents as the next lead's.
        lists.send_replace(nothing());
        drop(lists);
        session.await
    }

    /// What the panel should show now. Drops a note about questions that are gone.
    async fn panel(&self, lead: &str, note: &mut Option<Note>) -> Panel {
        let trouble = self.board_trouble();
        self.store
            .read(|s| {
                note.take_if(|n| n.questions != versions(s, lead));
                view(s, lead, trouble, note.as_ref().map(|n| n.text.clone()))
            })
            .await
    }

    async fn pressed(self: &Arc<Self>, lead: &str, press: Press) -> Result<()> {
        let approved = match press.button.as_str() {
            APPROVE => true,
            REJECT => false,
            other => bail!("there is no button {other}"),
        };
        let current = |s: &State| questions(s, lead).find(|a| a.nonce == press.version).map(|a| a.id);
        let current = self.store.read(current).await;
        let Some(id) = current else { bail!("That question changed or was answered elsewhere, so nothing was done.") };
        self.decide_outside_chat(id, Some(press.version), approved).await.map(drop)
    }
}
