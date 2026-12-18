-- 0008_scan_batch: scan_job 跨重启批次号（可空 36 字符 UUID 字符串）
-- 旧任务行保持 NULL，不猜测批次；普通索引供按批次关联查询。

ALTER TABLE scan_job ADD COLUMN batch_id CHAR(36) NULL;
CREATE INDEX idx_scan_job_batch_id ON scan_job (batch_id);
