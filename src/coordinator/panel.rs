//! Keeps the panel beside each lead up to date, and does what the person presses in it.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;

use super::Coordinator;
use super::drive::LONG;
use crate::panel::{APPROVE, Panel, QUESTION, REJECT, open_questions, view};
use crate::runner::{PanelEnd, Press};

/// How often the panel is compared with the state.
const LOOK: Duration = Duration::from_millis(500);
/// How long to wait before a Termic without panels is asked again. It may have been updated.
const UNSUPPORTED: Duration = Duration::from_secs(3600);

/// Why the last press did nothing, for as long as the same questions are open.
struct Note {
    text: String,
    questions: Vec<String>,
}

impl Coordinator {
    /// Runs for as long as the lead has an agent.
    pub(super) async fn keep_panel(self: &Arc<Self>, lead: &str) -> Result<()> {
        let mut failed = 0;
        while let Some(agent) = self.lead_agent(lead).await {
            let began = Instant::now();
            match self.show_panel(lead, &agent).await {
                Ok(PanelEnd::LetGo) => continue,
                Ok(PanelEnd::Unsupported) => {
                    tracing::info!("this Termic has no panels, so what needs you is only in the lead's chat");
                    tokio::time::sleep(UNSUPPORTED).await;
                }
                Err(e) => {
                    if began.elapsed() > self.pause() * LONG {
                        failed = 0;
                    }
                    if failed == 0 {
                        tracing::warn!("the panel of {lead} is gone, and will be back when it can: {e:#}");
                    }
                    failed += 1;
                    tokio::time::sleep(self.pause() * LONG.min(failed)).await;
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
        let (lists, shown) = watch::channel(self.panel(lead, &mut note).await);
        let (pressed, mut presses) = mpsc::channel(8);
        let mut session = std::pin::pin!(self.runner.panel(agent, shown, pressed));
        // Each on its own, because a merge takes a while.
        let mut answers = JoinSet::new();
        let mut look = tokio::time::interval(LOOK.min(Duration::from_millis(self.config.timing.tick_ms)));
        loop {
            tokio::select! {
                end = &mut session => {
                    // What the person approved is still done.
                    answers.detach_all();
                    return end;
                }
                Some(press) = presses.recv() => {
                    let (this, lead) = (self.clone(), lead.to_string());
                    answers.spawn(async move { this.pressed(&lead, press).await });
                }
                Some(answer) = answers.join_next() => {
                    note = match answer? {
                        Ok(()) => None,
                        Err(e) => Some(Note { text: format!("{e:#}"), questions: self.question_versions(lead).await }),
                    };
                    // Even if it is the same, because that frees the buttons.
                    lists.send_replace(self.panel(lead, &mut note).await);
                }
                _ = look.tick() => {
                    if self.lead_agent(lead).await.as_deref() != Some(agent) {
                        answers.detach_all();
                        return Ok(PanelEnd::LetGo);
                    }
                    let now = self.panel(lead, &mut note).await;
                    lists.send_if_modified(|shown| {
                        let changed = *shown != now;
                        *shown = now;
                        changed
                    });
                }
            }
        }
    }

    /// What the panel should show now. Drops a note that is out of date.
    async fn panel(&self, lead: &str, note: &mut Option<Note>) -> Panel {
        if note.is_some() {
            let now = self.question_versions(lead).await;
            note.take_if(|n| n.questions != now);
        }
        let problem = self.board_problem.lock().unwrap().as_ref().map(|p| p.why.clone());
        let text = note.as_ref().map(|n| n.text.clone());
        self.store.read(|s| view(s, lead, problem.as_deref(), text)).await
    }

    async fn question_versions(&self, lead: &str) -> Vec<String> {
        self.store.read(|s| open_questions(s, lead).map(|a| a.nonce.clone()).collect()).await
    }

    async fn pressed(self: &Arc<Self>, lead: &str, press: Press) -> Result<()> {
        let approved = match press.button.as_str() {
            APPROVE => true,
            REJECT => false,
            other => bail!("there is no button {other}"),
        };
        let current = self
            .store
            .read(|s| {
                let shown = |id: u32| press.item == format!("{QUESTION}{id}");
                open_questions(s, lead).find(|a| shown(a.id) && a.nonce == press.version).map(|a| a.id)
            })
            .await;
        let Some(id) = current else { bail!("That question changed or was answered elsewhere, so nothing was done.") };
        self.decide_outside_chat(id, Some(&press.version), approved).await.map(drop)
    }
}
