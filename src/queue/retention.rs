use super::*;

impl QueueState {
    /// Expire settled jobs after `retention_secs`, or keep the latest
    /// `max_retained` settled jobs when zero. Return IDs for sidecar cleanup.
    /// Server admission may separately evict a result at the hard limit.
    pub fn prune_completed(
        &mut self,
        now: u64,
        retention_secs: u64,
        max_retained: usize,
    ) -> Vec<String> {
        self.prune_completed_with_grace(now, retention_secs, max_retained, 0)
    }

    /// Count-only pruning must count fresh results toward the target, but
    /// cannot remove them even when the target is exceeded.
    pub fn prune_completed_with_grace(
        &mut self,
        now: u64,
        retention_secs: u64,
        max_retained: usize,
        min_query_grace_secs: u64,
    ) -> Vec<String> {
        let mut candidates: Vec<_> = self
            .jobs
            .values()
            .filter_map(|job| {
                let finished_at = job.settled_at()?;
                (now.saturating_sub(finished_at) >= retention_secs)
                    .then(|| (finished_at, job.enqueue_seq, job.request.request_id.clone()))
            })
            .collect();
        candidates.sort_unstable();
        if retention_secs == 0 {
            candidates.truncate(candidates.len().saturating_sub(max_retained));
        }

        candidates.retain(|(at, _, _)| now.saturating_sub(*at) >= min_query_grace_secs);
        let mut pruned = Vec::with_capacity(candidates.len());
        for (_, _, request_id) in candidates {
            self.remove_settled(&request_id);
            pruned.push(request_id);
        }
        pruned
    }

    fn remove_settled(&mut self, id: &str) {
        self.jobs.remove(id);
        self.receipts.remove(id);
    }

    /// After retention pruning, make room for one new server request in the
    /// same transaction. Fresh terminal records stay queryable for at least
    /// `min_query_grace_secs`, while older terminal records can be evicted
    /// under pressure. Existing IDs must reach the usual replay/conflict
    /// checks. Valid snapshots never exceed either limit and every receipt
    /// belongs to a completed job, so at most one removal is needed.
    pub fn evict_for_admission(
        &mut self,
        request_id: &str,
        now: u64,
        min_query_grace_secs: u64,
    ) -> Result<Option<String>, QueueError> {
        let receipts_full = self.receipts.len() >= MAX_QUEUE_RECEIPTS;
        if (self.jobs.len() < MAX_QUEUE_JOBS && !receipts_full)
            || self.jobs.contains_key(request_id)
        {
            return Ok(None);
        }
        let (_, id) = self
            .jobs
            .iter()
            .filter(|(_, job)| !receipts_full || job.state == JobState::Completed)
            .filter_map(|(id, job)| {
                let settled_at = job.settled_at()?;
                (now.saturating_sub(settled_at) >= min_query_grace_secs).then_some((settled_at, id))
            })
            .min()
            .ok_or(QueueError::CapacityExceeded(if receipts_full {
                "receipts"
            } else {
                "jobs"
            }))?;
        let id = id.clone();
        self.remove_settled(&id);
        Ok(Some(id))
    }
}
