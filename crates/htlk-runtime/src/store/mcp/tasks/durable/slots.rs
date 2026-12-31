//! Charge retained bytes permanently. For active capacity each slot holds
//! a pending deadline, zero after release, or null while delivery is uncertain.
//! Only inspect deadline pages under pressure. No task payloads are involved.
use super::*;

const PAGE: usize = 128;

#[derive(Default)]
struct Usage {
    count: usize,
    reserved: usize,
    active: usize,
}

impl Usage {
    async fn read(tx: &Ledger<'_>) -> Result<Self> {
        let Some(raw) = tx.get("totals", "received").await? else {
            return Ok(Self::default());
        };
        let [count, reserved, active] = fields(&raw)?;
        let count = number(count)? as usize;
        let active = number(active)? as usize;
        require(active <= count)?;
        Ok(Self {
            count,
            reserved: number(reserved)? as usize,
            active,
        })
    }

    async fn save(&self, tx: &mut Ledger<'_>) -> Result<()> {
        tx.set(
            "totals",
            "received",
            Array(vec![
                Integer(self.count as i64),
                Integer(self.reserved as i64),
                Integer(self.active as i64),
            ]),
        )
        .await
    }

    async fn charge(
        &mut self,
        tx: &mut Ledger<'_>,
        b: McpReceivedTaskLimits,
        row: usize,
    ) -> Result<()> {
        if self.count >= b.records {
            return Err(StoreError::Budget);
        }
        self.reserved = self
            .reserved
            .checked_add(b.result_bytes)
            .ok_or(StoreError::Budget)?;
        let total = row
            .checked_mul(self.count + 1)
            .and_then(|bytes| bytes.checked_add(self.reserved));
        if total.is_none_or(|bytes| bytes > b.retained_bytes) {
            return Err(StoreError::Budget);
        }
        if self.active >= b.active {
            self.reap(tx, b.active).await?;
        }
        self.active += 1;
        self.count += 1;
        Ok(())
    }

    async fn reap(&mut self, tx: &mut Ledger<'_>, limit: usize) -> Result<()> {
        for start in (0..self.count).step_by(PAGE) {
            let mut slots = tx.slots(start).await?;
            let mut expired = 0;
            for slot in &mut slots {
                if matches!(slot,Integer(d) if *d>0 && *d<=tx.now) {
                    *slot = Integer(0);
                    expired += 1;
                }
            }
            if expired > 0 {
                self.active = self
                    .active
                    .checked_sub(expired)
                    .ok_or(StoreError::Corrupt)?;
                tx.save_slots(start, slots).await?;
            }
            if self.active < limit {
                return Ok(());
            }
        }
        Err(StoreError::Budget)
    }
}

impl Ledger<'_> {
    async fn slots(&self, index: usize) -> Result<Vec<Value>> {
        let raw = self
            .get("received-capacity", &(index / PAGE).to_string())
            .await?;
        let Some(Array(slots)) = raw else {
            return Err(StoreError::Corrupt);
        };
        require(slots.len() <= PAGE)?;
        Ok(slots)
    }

    async fn save_slots(&mut self, index: usize, slots: Vec<Value>) -> Result<()> {
        self.set(
            "received-capacity",
            &(index / PAGE).to_string(),
            Array(slots),
        )
        .await
    }

    pub(super) async fn reserve_task(
        &mut self,
        t: &McpReceivedTask,
        deadline: i64,
        b: McpReceivedTaskLimits,
        row: usize,
    ) -> Result<()> {
        let mut usage = Usage::read(self).await?;
        let index = usage.count;
        usage.charge(self, b, row).await?;
        let mut slots = if index.is_multiple_of(PAGE) {
            vec![]
        } else {
            self.slots(index).await?
        };
        require(slots.len() == index % PAGE)?;
        slots.push(Integer(deadline));
        self.save_slots(index, slots).await?;
        usage.save(self).await?;
        let binding = Array(vec![text(&t.task_id), Integer(index as i64)]);
        self.set("task-slot", &t.interaction_id.to_string(), binding)
            .await
    }

    pub(in crate::store::mcp) async fn update_task_slot(
        &mut self,
        r: &McpStoredInteraction,
    ) -> Result<()> {
        let Some(raw) = self.get("task-slot", &r.id.to_string()).await? else {
            return Ok(());
        };
        let [_, index] = fields(&raw)?;
        let index = number(index)? as usize;
        let mut slots = self.slots(index).await?;
        let old = slots.get_mut(index % PAGE).ok_or(StoreError::Corrupt)?;
        let next = slot(r);
        if *old == next || *old == Integer(0) {
            return Ok(());
        }
        if next == Integer(0) {
            self.release_slot().await?;
        }
        *old = next;
        self.save_slots(index, slots).await
    }

    async fn release_slot(&mut self) -> Result<()> {
        let mut usage = Usage::read(self).await?;
        usage.active = usage.active.checked_sub(1).ok_or(StoreError::Corrupt)?;
        usage.save(self).await
    }
}

fn slot(r: &McpStoredInteraction) -> Value {
    if r.outstanding {
        Null
    } else if matches!(r.state, McpWorkState::Pending | McpWorkState::Intent) {
        Integer(r.deadline_ms)
    } else {
        Integer(0)
    }
}
