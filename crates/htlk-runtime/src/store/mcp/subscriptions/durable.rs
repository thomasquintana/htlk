//! Owner-indexed subscriptions. All intent, consumer, quota and operation
//! records are published together. Only the CAS winner can return Dispatch.
use super::*;
use crate::storage::codec::{digest, fields, number, optional, reference, require, text};
use McpSubscriptionClaim::{Dispatch, Retained};
use McpSubscriptionState::{Gap, Inactive, Uncertain};
use Value::{Array, Bool, Integer};

type Result<T> = std::result::Result<T, StoreError>;

impl Ledger<'_> {
    pub(super) async fn subscriptions(
        &self,
        after: Option<Digest>,
        maximum: usize,
        mut remaining: usize,
    ) -> Result<Vec<McpStoredSubscription>> {
        let mut page = vec![];
        for id in self.ids("subscription", after, maximum).await? {
            let r = self.subscription(id).await?.ok_or(StoreError::Corrupt)?;
            let Some(next) = remaining.checked_sub(r.uri.len() + 512) else {
                if page.is_empty() {
                    return Err(StoreError::Invalid);
                }
                break;
            };
            remaining = next;
            page.push(r);
        }
        Ok(page)
    }

    pub(super) async fn subscription(&self, id: Digest) -> Result<Option<McpStoredSubscription>> {
        let Some(raw) = self.get("subscription", &id.to_string()).await? else {
            return Ok(None);
        };
        let mut r = self.decode_subscription(id, &raw)?;
        self.verify_subscription(&r).await?;
        let epoch = self.session(r.session).await?;
        require((epoch.server, epoch.generation) == (r.server, r.generation))?;
        if epoch.closed || r.generation != self.owner.generation() {
            if r.state != Gap {
                r.state = Gap;
                r.gap_count += 1;
            }
        } else {
            require(r.state != Gap)?;
        }
        Ok(Some(r))
    }

    fn decode_subscription(&self, id: Digest, raw: &Value) -> Result<McpStoredSubscription> {
        let [
            tag,
            key,
            server,
            Value::Text(uri),
            session,
            Integer(generation @ 1..),
            Integer(revision @ 1..),
            Value::Text(state),
            Integer(consumers @ 0..=65536),
            Integer(gaps @ 0..),
            operation,
        ] = fields(raw)?
        else {
            return Err(StoreError::Corrupt);
        };
        require(tag == &text("htlk.subscription/0.1") && key == &reference(Some(id)))?;
        Ok(McpStoredSubscription {
            id,
            server: digest(server)?,
            uri: uri.clone(),
            session: digest(session)?,
            generation: *generation,
            revision: *revision,
            state: McpSubscriptionState::parse(state)?,
            desired_consumers: *consumers as usize,
            gap_count: *gaps as u64,
            operation: optional(operation, digest)?,
        })
    }

    async fn verify_subscription(&self, r: &McpStoredSubscription) -> Result<()> {
        let limits = self.store.limits();
        validate_keys(&r.uri, "stored", limits).map_err(StoreError::corrupt)?;
        require(subscription_id(self.owner, r.server, &r.uri, limits)? == r.id)?;
        require(r.generation <= self.owner.generation())?;
        if let Some(op) = r.operation {
            let (_, outcome) = self.observed_operation(r, op).await?;
            require(matches!(r.state, Gap | Uncertain) && outcome == "uncertain")?;
        } else {
            require(r.state != Uncertain)?;
        }
        Ok(())
    }

    async fn save_subscription(&mut self, r: &McpStoredSubscription) -> Result<()> {
        let value = Array(vec![
            text("htlk.subscription/0.1"),
            reference(Some(r.id)),
            reference(Some(r.server)),
            text(&r.uri),
            reference(Some(r.session)),
            Integer(r.generation),
            Integer(r.revision),
            text(r.state.as_str()),
            Integer(r.desired_consumers as i64),
            Integer(i64::try_from(r.gap_count).map_err(StoreError::corrupt)?),
            reference(r.operation),
        ]);
        self.set("subscription", &r.id.to_string(), value).await
    }

    async fn current_subscription(
        &self,
        id: Digest,
        session: Digest,
    ) -> Result<McpStoredSubscription> {
        let r = self.subscription(id).await?.ok_or(StoreError::Missing)?;
        if r.session != session || r.state == Gap {
            return Err(StoreError::Fenced);
        }
        Ok(r)
    }

    pub(super) async fn subscribe(
        mut self,
        i: &McpSubscriptionIntent,
        budget: McpSubscriptionLimits,
    ) -> Result<(Self, McpSubscriptionClaim)> {
        let mut usage = Inventory::read(&self).await?;
        let mut r = self.resource(i, &mut usage).await?;
        self.change_desire(&mut r, i, &mut usage).await?;
        usage.check(budget)?;
        if r.session != i.session || r.state == Gap {
            usage.save(&mut self).await?;
            return Ok((self, Retained(r)));
        }
        self.dispatch_subscription(r, usage, budget).await
    }

    async fn resource(
        &self,
        i: &McpSubscriptionIntent,
        usage: &mut Inventory,
    ) -> Result<McpStoredSubscription> {
        if self.open_session(i.session).await?.server != i.server {
            return Err(StoreError::Fenced);
        }
        let id = subscription_id(self.owner, i.server, &i.uri, self.store.limits())?;
        let r = match self.subscription(id).await? {
            Some(r) => r,
            None => {
                usage.add(0, i.uri.len() + 512)?;
                McpStoredSubscription {
                    id,
                    server: i.server,
                    uri: i.uri.clone(),
                    session: i.session,
                    generation: self.owner.generation(),
                    revision: 1,
                    state: Inactive,
                    desired_consumers: 0,
                    gap_count: 0,
                    operation: None,
                }
            },
        };
        Ok(r)
    }

    async fn change_desire(
        &mut self,
        r: &mut McpStoredSubscription,
        i: &McpSubscriptionIntent,
        usage: &mut Inventory,
    ) -> Result<()> {
        let subscriber = identity(
            "subscription-consumer",
            vec![reference(Some(r.id)), text(&i.subscriber)],
            self.store.limits(),
        )?
        .to_string();
        let old = self.get("subscriber", &subscriber).await?;
        if !r.update_consumer(old, i, usage)? {
            return Ok(());
        }
        self.set("subscriber", &subscriber, Bool(i.desired)).await?;
        self.save_subscription(r).await?;
        self.event("subscription_desire_changed", None, reference(Some(r.id)))
            .await
    }

    pub(super) async fn claim_subscription(
        self,
        id: Digest,
        session: Digest,
        budget: McpSubscriptionLimits,
    ) -> Result<(Self, McpSubscriptionClaim)> {
        let r = self.current_subscription(id, session).await?;
        let usage = Inventory::read(&self).await?;
        self.dispatch_subscription(r, usage, budget).await
    }

    pub(super) async fn restore_subscription(
        mut self,
        s: McpSubscriptionRestore,
        budget: McpSubscriptionLimits,
    ) -> Result<(Self, McpSubscriptionClaim)> {
        let mut r = self.subscription(s.id).await?.ok_or(StoreError::Missing)?;
        let epoch = self.restoration_epoch(s, &r).await?;
        let payload = Array(vec![
            reference(Some(s.id)),
            reference(Some(r.session)),
            reference(Some(s.session)),
            Integer(i64::try_from(r.gap_count).map_err(StoreError::corrupt)?),
        ]);
        r.session = s.session;
        r.generation = epoch.generation;
        r.state = Inactive;
        r.operation = None;
        r.bump()?;
        self.save_subscription(&r).await?;
        self.event("subscription_restoration_gap", None, payload)
            .await?;
        let usage = Inventory::read(&self).await?;
        self.dispatch_subscription(r, usage, budget).await
    }

    async fn restoration_epoch(
        &self,
        s: McpSubscriptionRestore,
        r: &McpStoredSubscription,
    ) -> Result<McpStoredSession> {
        let epoch = self.open_session(s.session).await?;
        if epoch.server != r.server {
            return Err(StoreError::Fenced);
        }
        if r.session != s.previous_session || s.session == s.previous_session || r.state != Gap {
            return Err(StoreError::Conflict);
        }
        if epoch.epoch <= self.session(r.session).await?.epoch {
            return Err(StoreError::Fenced);
        }
        Ok(epoch)
    }

    async fn dispatch_subscription(
        mut self,
        mut record: McpStoredSubscription,
        mut usage: Inventory,
        budget: McpSubscriptionLimits,
    ) -> Result<(Self, McpSubscriptionClaim)> {
        let Some(action) = intent::desired_action(&record) else {
            usage.save(&mut self).await?;
            return Ok((self, Retained(record)));
        };
        usage.add(2, 512)?;
        usage.check(budget)?;
        let (revision, id) =
            intent::operation_id(&record, self.owner, action, self.store.limits())?;
        let operation = McpSubscriptionOperation {
            id,
            subscription: record.id,
            session: record.session,
            generation: record.generation,
            action,
        };
        record.revision = revision;
        record.state = Uncertain;
        record.operation = Some(id);
        self.save_operation(&operation, McpSubscriptionOutcome::Uncertain)
            .await?;
        self.save_subscription(&record).await?;
        usage.save(&mut self).await?;
        self.event("subscription_intent", None, reference(Some(record.id)))
            .await?;
        Ok((self, Dispatch { record, operation }))
    }

    async fn save_operation(
        &mut self,
        op: &McpSubscriptionOperation,
        outcome: McpSubscriptionOutcome,
    ) -> Result<()> {
        self.set(
            "subscription-op",
            &op.id.to_string(),
            Array(vec![
                text("htlk.subscription-op/0.1"),
                reference(Some(op.id)),
                reference(Some(op.subscription)),
                reference(Some(op.session)),
                Integer(op.generation),
                text(op.action.as_str()),
                text(outcome.as_str()),
            ]),
        )
        .await
    }

    async fn observed_operation(
        &self,
        r: &McpStoredSubscription,
        id: Digest,
    ) -> Result<(McpSubscriptionAction, String)> {
        let value = self
            .get("subscription-op", &id.to_string())
            .await?
            .ok_or(StoreError::Missing)?;
        let [
            tag,
            key,
            subscription,
            session,
            generation,
            Value::Text(action),
            Value::Text(outcome),
        ] = fields(&value)?
        else {
            return Err(StoreError::Corrupt);
        };
        let binding = [tag, key, subscription, session, generation];
        require(
            binding
                == [
                    &text("htlk.subscription-op/0.1"),
                    &reference(Some(id)),
                    &reference(Some(r.id)),
                    &reference(Some(r.session)),
                    &Integer(r.generation),
                ],
        )?;
        require(matches!(
            outcome.as_str(),
            "uncertain" | "acknowledged" | "not_sent"
        ))?;
        Ok((McpSubscriptionAction::parse(action)?, outcome.clone()))
    }

    pub(super) async fn settle_subscription(
        mut self,
        op: &McpSubscriptionOperation,
        outcome: McpSubscriptionOutcome,
    ) -> Result<(Self, McpStoredSubscription)> {
        let mut r = self
            .current_subscription(op.subscription, op.session)
            .await?;
        if !self.pending_settlement(&r, op, outcome).await? {
            return Ok((self, r));
        }
        if let Some(state) = settlement::transition(op.action, outcome) {
            r.state = state;
            r.operation = None;
            r.bump()?;
            self.save_operation(op, outcome).await?;
            self.save_subscription(&r).await?;
        }
        let kind = format!("subscription_{}", outcome.as_str());
        self.event(&kind, None, reference(Some(r.id))).await?;
        Ok((self, r))
    }

    async fn pending_settlement(
        &self,
        r: &McpStoredSubscription,
        op: &McpSubscriptionOperation,
        outcome: McpSubscriptionOutcome,
    ) -> Result<bool> {
        if op.generation != r.generation {
            return Err(StoreError::Fenced);
        }
        let (action, saved) = self.observed_operation(r, op.id).await?;
        require(action == op.action)?;
        if saved != "uncertain" {
            if saved != outcome.as_str() {
                return Err(StoreError::IdempotencyConflict);
            }
            return Ok(false);
        }
        if r.operation != Some(op.id) || r.state != Uncertain {
            return Err(StoreError::Conflict);
        }
        Ok(true)
    }
}

impl McpStoredSubscription {
    fn update_consumer(
        &mut self,
        old: Option<Value>,
        i: &McpSubscriptionIntent,
        usage: &mut Inventory,
    ) -> Result<bool> {
        match old {
            Some(Bool(value)) if value == i.desired => return Ok(false),
            None => usage.add(1, i.subscriber.len() + 128)?,
            Some(Bool(false)) => {},
            Some(Bool(true)) => {
                self.desired_consumers = self
                    .desired_consumers
                    .checked_sub(1)
                    .ok_or(StoreError::Corrupt)?
            },
            _ => return Err(StoreError::Corrupt),
        }
        self.desired_consumers += usize::from(i.desired);
        self.bump()?;
        Ok(true)
    }

    fn bump(&mut self) -> Result<()> {
        self.revision = self.revision.checked_add(1).ok_or(StoreError::Corrupt)?;
        Ok(())
    }
}

// Cumulative totals include released consumers and all prior operations.
#[derive(Default)]
struct Inventory {
    counts: [i64; 3],
    bytes: i64,
    changed: bool,
}

impl Inventory {
    async fn read(tx: &Ledger<'_>) -> Result<Self> {
        let Some(raw) = tx.get("totals", "subscriptions").await? else {
            return Ok(Self::default());
        };
        let [resources, consumers, operations, bytes] = fields(&raw)?;
        Ok(Self {
            counts: [number(resources)?, number(consumers)?, number(operations)?],
            bytes: number(bytes)?,
            changed: false,
        })
    }

    fn add(&mut self, index: usize, bytes: usize) -> Result<()> {
        self.changed = true;
        self.counts[index] = self.counts[index]
            .checked_add(1)
            .ok_or(StoreError::Budget)?;
        self.bytes = self
            .bytes
            .checked_add(bytes as i64)
            .ok_or(StoreError::Budget)?;
        Ok(())
    }

    fn check(&self, budget: McpSubscriptionLimits) -> Result<()> {
        let [resources, consumers, operations] = self.counts;
        if resources > budget.resources as i64
            || consumers > budget.consumers as i64
            || operations > budget.operations as i64
            || self.bytes > budget.bytes as i64
        {
            return Err(StoreError::Budget);
        }
        Ok(())
    }

    async fn save(&self, tx: &mut Ledger<'_>) -> Result<()> {
        if self.changed {
            let [r, c, o] = self.counts;
            tx.set(
                "totals",
                "subscriptions",
                Array(vec![
                    Integer(r),
                    Integer(c),
                    Integer(o),
                    Integer(self.bytes),
                ]),
            )
            .await?;
        }
        Ok(())
    }
}
