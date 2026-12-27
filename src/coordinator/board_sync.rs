//! Brings Board up to date with the state: one queued change at a time, in order.

use super::{Coordinator, now};
use crate::board::{BoardError, Claim, LEASE, NewTask};
use crate::model::{BoardOp, HeldClaim, QueuedOp};

/// What a change taught us about Board.
enum Learned {
    Nothing,
    Id(String, String),
    Claimed(String, HeldClaim),
    LetGo(String),
}

impl Coordinator {
    /// Applies the queued changes. It stops at the first one that Board can't take now, and drops
    /// one that Board refuses, because repeating it wouldn't help.
    pub(super) async fn sync_board(&self) {
        let _one_at_a_time = self.syncing.lock().await;
        while let Some(QueuedOp { id, op }) = self.store.read(|s| s.board_ops.front().cloned()).await {
            let learned = match self.apply(&id, op.clone()).await {
                Ok(learned) => learned,
                Err(BoardError::Unavailable(why)) => {
                    let mut last = self.board_problem.lock().unwrap();
                    if last.as_ref() != Some(&why) {
                        tracing::warn!("Board can't be reached: {why}");
                        *last = Some(why);
                    }
                    return;
                }
                Err(e @ BoardError::Refused { .. }) => {
                    tracing::warn!("{e}, for {op:?}");
                    match op {
                        BoardOp::Complete { key, .. } | BoardOp::Block { key, .. } | BoardOp::Cancel { key, .. } => {
                            Learned::LetGo(key)
                        }
                        _ => Learned::Nothing,
                    }
                }
            };
            let saved = self
                .store
                .update(|s| {
                    s.board_ops.pop_front();
                    match learned {
                        Learned::Nothing => {}
                        Learned::Id(key, id) => drop(s.board_ids.insert(key, id)),
                        Learned::Claimed(key, claim) => drop(s.claims.insert(key, claim)),
                        Learned::LetGo(key) => drop(s.claims.remove(&key)),
                    }
                    Ok(())
                })
                .await;
            if let Err(e) = saved {
                tracing::error!("{e:#}");
                return;
            }
        }
        *self.board_problem.lock().unwrap() = None;
    }

    /// Board's id for one of our keys.
    async fn board_id(&self, key: &str) -> Result<String, BoardError> {
        self.store.read(|s| s.board_ids.get(key).cloned()).await.ok_or_else(|| BoardError::Refused {
            code: "unknown_key".into(),
            message: format!("Board has nothing for {key}"),
        })
    }

    async fn board_id_list(&self, keys: &[String]) -> Result<Vec<String>, BoardError> {
        let mut ids = vec![];
        for key in keys {
            ids.push(self.board_id(key).await?);
        }
        Ok(ids)
    }

    async fn apply(&self, op_id: &str, op: BoardOp) -> Result<Learned, BoardError> {
        let b = &self.board;
        match op {
            BoardOp::Thread { key, channel, text } => {
                Ok(Learned::Id(key, b.start_thread(op_id, &channel, super::LEAD, &text).await?))
            }
            BoardOp::Say { thread, who, to, text } => {
                let thread = self.board_id(&thread).await?;
                let text = match to {
                    Some(to) => format!("{} {text}", b.mention(&to).await?),
                    None => text,
                };
                b.reply(op_id, &thread, &who, &text).await?;
                Ok(Learned::Nothing)
            }
            BoardOp::Task { key, channel, who, step, text, needs } => {
                let needs = self.board_id_list(&needs).await?;
                let task = NewTask {
                    idempotency: op_id,
                    channel: &channel,
                    text: &text,
                    step: &step,
                    assignee: &who,
                    needs: &needs,
                };
                Ok(Learned::Id(key, b.create_task(&task).await?))
            }
            BoardOp::Needs { key, needs } => {
                b.set_needs(&self.board_id(&key).await?, &self.board_id_list(&needs).await?).await?;
                Ok(Learned::Nothing)
            }
            BoardOp::Claim { key, who } => {
                let claim = b.claim(&self.board_id(&key).await?, &who).await?;
                Ok(Learned::Claimed(key, HeldClaim { who, claim, renewed: now() }))
            }
            BoardOp::Complete { key, who, result } => {
                let id = self.board_id(&key).await?;
                let done = match self.held(&key).await {
                    Some(claim) => b.complete(&id, &who, &claim, &result).await,
                    None => Err(BoardError::Refused { code: "claim_not_held".into(), message: String::new() }),
                };
                match done {
                    Err(BoardError::Refused { .. }) if b.task_state(&id).await? != "completed" => {
                        // The lease ran out, or nobody held it. Take it for the agent and try once more.
                        let claim = b.claim(&id, &who).await?;
                        b.complete(&id, &who, &claim, &result).await?;
                    }
                    Err(e @ BoardError::Unavailable(_)) => return Err(e),
                    _ => {}
                }
                Ok(Learned::LetGo(key))
            }
            BoardOp::Block { key, who, question } => {
                let id = self.board_id(&key).await?;
                b.block(&id, &who, self.held(&key).await.as_ref(), &question).await?;
                Ok(Learned::LetGo(key))
            }
            BoardOp::Unblock { key } => {
                b.unblock(&self.board_id(&key).await?).await?;
                Ok(Learned::Nothing)
            }
            BoardOp::Cancel { key, reason } => {
                b.cancel(&self.board_id(&key).await?, &reason).await?;
                Ok(Learned::LetGo(key))
            }
        }
    }

    async fn held(&self, key: &str) -> Option<Claim> {
        self.store.read(|s| s.claims.get(key).map(|h| h.claim.clone())).await
    }

    /// Shows on Board that an agent is about to start on a task.
    pub(super) async fn take_task(&self, key: &str, who: &str) -> anyhow::Result<()> {
        if self.held(key).await.is_some() {
            // From an earlier attempt to start it.
            return Ok(());
        }
        let taken = match self.board_id(key).await {
            Ok(id) => self.board.claim(&id, who).await,
            Err(e) => Err(e),
        };
        match taken {
            Ok(claim) => {
                let held = HeldClaim { who: who.into(), claim, renewed: now() };
                self.store
                    .update(|s| {
                        s.claims.insert(key.into(), held);
                        Ok(())
                    })
                    .await
            }
            Err(e @ BoardError::Refused { .. }) => {
                // The plan says it is this agent's turn, so somebody changed the task by hand, or an
                // earlier claim got lost in a crash.
                tracing::warn!("Board won't show that {who} works on {key}: {e}");
                Ok(())
            }
            Err(e) => Err(e.into()),
        }
    }

    pub(super) async fn renew_claims(&self) -> anyhow::Result<()> {
        let due = now().saturating_sub(LEASE.as_millis() as u64 / 4);
        let old: Vec<_> = self
            .store
            .read(|s| s.claims.iter().filter(|(_, h)| h.renewed < due).map(|(k, h)| (k.clone(), h.clone())).collect())
            .await;
        for (key, held) in old {
            let renewed = match self.renew(&key, &held).await {
                Ok(claim) => Some(HeldClaim { claim, renewed: now(), ..held }),
                Err(BoardError::Unavailable(_)) => return Ok(()),
                Err(e) => {
                    // Somebody changed the task on Board by hand.
                    tracing::warn!("lost the claim on {key}: {e}");
                    None
                }
            };
            self.store
                .update(|s| {
                    if let Some(claim) = renewed {
                        // Unless the task was finished in the meantime.
                        s.claims.entry(key).and_modify(|c| *c = claim);
                    } else {
                        s.claims.remove(&key);
                    }
                    Ok(())
                })
                .await?;
        }
        Ok(())
    }

    async fn renew(&self, key: &str, held: &HeldClaim) -> Result<Claim, BoardError> {
        let id = self.board_id(key).await?;
        match self.board.renew(&id, &held.who, &held.claim).await {
            Ok(()) => Ok(held.claim.clone()),
            // The lease ran out while the coordinator was away.
            Err(BoardError::Refused { .. }) => self.board.claim(&id, &held.who).await,
            Err(e) => Err(e),
        }
    }
}
