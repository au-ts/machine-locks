-- speed up cascading deletes on job cancellation
CREATE INDEX IF NOT EXISTS idx_tickets_job_id ON tickets(job_id);
