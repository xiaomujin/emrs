-- 0008_scan_batch down：移除批次索引与可空 batch_id，保留扫描任务旧行。
DROP INDEX idx_scan_job_batch_id ON scan_job;
ALTER TABLE scan_job DROP COLUMN batch_id;
