//! Brings Board up to date with the state: one queued change at a time, in order.

use super::Coordinator;
use crate::board::{BoardError, Claim, NewTask};
use crate::model::{BoardOp, HeldClaim, QueuedOp};

/// What a change taught us about Board.
#[derive(Default)]
struct Learned {
    id: Option<(String, String)>,
    claim: Option<(String, Option<HeldClaim>)>,
}

impl Learned {
    fn id(key: String, id: String) -> Learned {
        Learned { id: Some((key, id)), claim: None }
    }
    fn claimed(key: String, who: String, claim: Claim) -> Learned {
        Learned { id: None, claim: Some((key, Some(HeldClaim { who, claim, renewed: super::now() }))) }
    }
    fn let_go(key: String) -> Learned {
        Learned { id: None, claim: Some((key, None)) }
    }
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
                    let problem = format!("unreachable: {why}");
                    let mut last = self.board_problem.lock().unwrap();
                    if last.as_ref() != Some(&problem) {
                        tracing::warn!("Board is {problem}");
                        *last = Some(problem);
                    }
                    return;
                }
                Err(e @ BoardError::Refused { .. }) => {
                    tracing::warn!("{e}, for {op:?}");
                    Learned::default()
                }
            };
            let saved = self
                .store
                .update(|s| {
                    s.board_ops.pop_front();
                    if let Some((key, id)) = learned.id {
                        s.board_ids.insert(key, id);
                    }
                    match learned.claim {
                        Some((key, Some(claim))) => drop(s.claims.insert(key, claim)),
                        Some((key, None)) => drop(s.claims.remove(&key)),
                        None => {}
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
    pub(super) async fn board_id(&self, key: &str) -> Result<String, BoardError> {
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
                Ok(Learned::id(key, b.post(op_id, &channel, None, super::LEAD, &text).await?))
            }
            BoardOp::Say { thread, channel, who, to, text } => {
                let thread = self.board_id(&thread).await?;
                b.connect().await?;
                let text = to.map(|to| format!("{} ", b.mention(&to))).unwrap_or_default() + &text;
                b.post(op_id, &channel, Some(&thread), &who, &text).await?;
                Ok(Learned::default())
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
                Ok(Learned::id(key, b.create_task(&task).await?))
            }
            BoardOp::Needs { key, needs } => {
                b.set_needs(&self.board_id(&key).await?, &self.board_id_list(&needs).await?).await?;
                Ok(Learned::default())
            }
            BoardOp::Claim { key, who } => {
                let claim = b.claim(&self.board_id(&key).await?, &who).await?;
                Ok(Learned::claimed(key, who, claim))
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
                Ok(Learned::let_go(key))
            }
            BoardOp::Block { key, who, question } => {
                let id = self.board_id(&key).await?;
                b.block(&id, &who, self.held(&key).await.as_ref(), &question).await?;
                Ok(Learned::let_go(key))
            }
            BoardOp::Unblock { key } => {
                b.unblock(&self.board_id(&key).await?).await?;
                Ok(Learned::default())
            }
            BoardOp::Cancel { key, reason } => {
                b.cancel(&self.board_id(&key).await?, &reason).await?;
                Ok(Learned::let_go(key))
            }
        }
    }

    async fn held(&self, key: &str) -> Option<Claim> {
        self.store.read(|s| s.claims.get(key).map(|h| h.claim.clone())).await
    }
}
