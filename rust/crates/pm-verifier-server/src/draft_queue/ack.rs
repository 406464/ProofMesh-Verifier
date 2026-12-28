use super::*;

impl DraftQueue {
    pub fn lookup_resource_claim(
        &self,
        worker: &str,
        key: [u8; 32],
        now: u64,
    ) -> Option<(Request, ExecutionLease)> {
        self.active.values().find_map(|active| {
            (active.lease.worker_id == worker
                && active.lease.expires_at > now
                && !active.started
                && active.config_id.is_some()
                && active.ack == Some(key))
            .then(|| (active.job.payload.request.clone(), active.lease.clone()))
        })
    }

    #[cfg(test)]
    pub fn start(
        &mut self,
        request_id: &str,
        lease_id: &str,
        worker_id: &str,
        now: u64,
    ) -> Result<(), ApiError> {
        self.start_with_ack(request_id, lease_id, worker_id, now, None)
    }

    pub fn start_with_ack(
        &mut self,
        request_id: &str,
        lease_id: &str,
        worker_id: &str,
        now: u64,
        ack: Option<[u8; 32]>,
    ) -> Result<(), ApiError> {
        self.reap(now);
        let active = self
            .active
            .get_mut(request_id)
            .ok_or_else(|| ApiError::new(Code::CONFLICT, "stale_lease"))?;
        if (active.started && (ack.is_none() || active.ack != ack))
            || active.config_id.is_none()
            || active.lease.lease_id != lease_id
            || active.lease.worker_id != worker_id
            || active.lease.expires_at <= now
        {
            return Err(ApiError::new(Code::CONFLICT, "stale_lease"));
        }
        active.started = true;
        active.ack = ack;
        Ok(())
    }
}
